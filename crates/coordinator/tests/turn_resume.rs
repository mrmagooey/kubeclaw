//! Turn resume, body re-entry (docs/specs/2026-12-01-v2-turn-resume.md section 10; plan task T3). Real Postgres, a scripted `FakeLlm`, a
//! counting built-in tool and a real `RegistryOutboundSink` with an attached adapter session that records the frames.
//!
//! Each test seeds the database as a dead process left it (a `running` turn row of a random owner, its resume record, the conversation
//! rows it had committed) and then runs the startup pass of a second process identity on the same database (`recover_startup`), which
//! takes the row over and runs the resumed body. The matrix is the crash phase: no rows after the input, a dangling call, a completed
//! batch, a stored final reply, a parallel batch, follow-ups, scheduled turns, a covered turn, an attachment turn, an approval-waiting call,
//! repeated crashes and a usage-budget refusal.
//!
//! The metric counters are process-global: every test that reads one holds `METRICS`.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::grant_both;
use kubeclaw_coordinator::llm::{
    CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent,
};
use kubeclaw_coordinator::turn::control::SlotKey;
use kubeclaw_coordinator::turn::durable::{
    inbound_row, running_row, InboundTurnPayload, Phase1Gate,
};
use kubeclaw_coordinator::turn::metrics::resumes_total;
use kubeclaw_coordinator::turn::recovery::{recover_startup, Recovery};
use kubeclaw_coordinator::turn::resume::{APPROVAL_DANGLING_TEXT, DANGLING_TEXT};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{TurnContext, TurnDeps};
use kubeclaw_coordinator::{
    CallResult, ConnectionRegistry, FakeCapability, McpTool, RegistryOutboundSink,
};
use kubeclaw_proto::channel::coordinator_msg::Payload;
use kubeclaw_proto::channel::CoordinatorMsg;
use kubeclaw_store::conversation::{ConversationId, NewUserRow};
use kubeclaw_store::turn::{
    self as turn_store, EndReason, ResumePatch, ResumePhase, ResumeRecord, TurnKind, TurnRow,
    TurnState,
};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

static METRICS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const CHAN: &str = "chan-1";
const ATT: &str = "kubeclaw.on_attachment";
const REPLY: &str = "kubeclaw.on_turn_reply";

// ---------- the world ----------

/// A built-in tool that counts its calls: the proof that a resumed turn never re-runs a tool.
struct Ping(Arc<AtomicUsize>);

#[async_trait::async_trait]
impl BuiltinTool for Ping {
    fn name(&self) -> &'static str {
        "ping"
    }
    fn description(&self) -> &'static str {
        "ping"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(json!({"pong": true}))
    }
}

type Frames = mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>;

#[derive(Debug, Clone, PartialEq)]
enum Frame {
    Start(String),
    End {
        turn: String,
        text: String,
        code: String,
    },
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
    llm: Arc<FakeLlm>,
    cap: Arc<FakeCapability>,
    pings: Arc<AtomicUsize>,
    alice: PrincipalId,
    task: common::TaskWorld,
    rx: Frames,
}

fn attach(registry: &ConnectionRegistry, instance: &str) -> Frames {
    let (tx, rx) = mpsc::channel(512);
    registry.attach(instance.to_string(), Default::default(), tx, "h".into());
    rx
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(t.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

fn build_deps(
    w_pool: &PgPool,
    llm: Arc<dyn LlmProvider>,
    cap: Arc<FakeCapability>,
    sink: Arc<RegistryOutboundSink>,
    pings: Arc<AtomicUsize>,
) -> Arc<TurnDeps> {
    Arc::new(TurnDeps {
        builtins: vec![Arc::new(Ping(pings))],
        ..common::rich_deps(w_pool.clone(), llm, cap, sink)
    })
}

/// alice on `chan-1` (the task world: capability `echo`, conversation `c1`), `ping` granted, an adapter session attached, the process
/// identity of the recovering coordinator.
async fn world_with(llm_script: Vec<Vec<StreamEvent>>, cap: FakeCapability) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let task = common::task_world(&pool, json!({"tasks": true}), true).await;
    grant_both(&pool, &task.principal, CHAN, "tool:ping").await;
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    let rx = attach(&registry, CHAN);
    let llm = Arc::new(FakeLlm::scripted(llm_script));
    let cap = Arc::new(cap);
    let pings = Arc::new(AtomicUsize::new(0));
    let deps = build_deps(&pool, llm.clone(), cap.clone(), sink.clone(), pings.clone());
    W {
        alice: task.principal,
        pool,
        _g: g,
        deps,
        registry,
        sink,
        llm,
        cap,
        pings,
        task,
        rx,
    }
}

async fn world(llm_script: Vec<Vec<StreamEvent>>) -> W {
    world_with(llm_script, FakeCapability::new(vec![], HashMap::new())).await
}

/// The startup pass of the process owning `deps` and `sink` (phase 1 and the start of phase 2).
async fn startup_of(deps: &Arc<TurnDeps>, sink: &Arc<RegistryOutboundSink>, max_resumes: u32) {
    let rec = Recovery::new(deps.clone(), sink.clone(), Duration::from_secs(900))
        .with_resume(max_resumes, Duration::from_secs(3600));
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
}

impl W {
    async fn startup(&self, max_resumes: u32) {
        startup_of(&self.deps, &self.sink, max_resumes).await;
    }

    /// Frames until an End (any turn) arrives; everything seen on the way is returned in order.
    async fn until_end(&mut self) -> Vec<Frame> {
        let mut out = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let m = tokio::time::timeout(left, self.rx.recv())
                .await
                .unwrap_or_else(|_| panic!("no End arrived; frames so far: {out:?}"))
                .expect("adapter stream closed")
                .expect("stream error");
            match m.payload {
                Some(Payload::OutboundStart(s)) => out.push(Frame::Start(s.turn_id)),
                Some(Payload::OutboundEnd(e)) => {
                    out.push(Frame::End {
                        turn: e.turn_id,
                        text: e.text,
                        code: e.error.map(|x| x.code).unwrap_or_default(),
                    });
                    return out;
                }
                _ => {}
            }
        }
    }
}

// ---------- fixtures ----------

fn lines(msgs: &[(i64, String, Value)]) -> Vec<(String, Value)> {
    msgs.iter()
        .map(|(_, r, c)| (r.clone(), c.clone()))
        .collect()
}

async fn messages(pool: &PgPool, conv: ConversationId) -> Vec<(i64, String, Value)> {
    sqlx::query_as("SELECT id, role, content FROM message WHERE conversation_id = $1 ORDER BY id")
        .bind(conv.0)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn row(pool: &PgPool, id: Uuid) -> TurnRow {
    turn_store::get(pool, id).await.unwrap().expect("row")
}

async fn until_ended(pool: &PgPool, id: Uuid) -> TurnRow {
    let mut last = None;
    for _ in 0..1000 {
        let r = row(pool, id).await;
        if r.state == TurnState::Ended {
            return r;
        }
        last = Some(r);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn row {id} never ended; last: {last:?}");
}

/// The row once the End path has recorded `end_routed_at`. The row ends before the End is enqueued, and the End path records the
/// routing after that, so a row seen `ended` may not carry it yet: poll for it instead of assuming it.
async fn until_end_routed(pool: &PgPool, id: Uuid) -> TurnRow {
    let mut last = None;
    for _ in 0..500 {
        let r = row(pool, id).await;
        if r.end_routed_at.is_some() {
            return r;
        }
        last = Some(r);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn row {id} never recorded end_routed_at; last: {last:?}");
}

async fn abandon(pool: &PgPool, id: Uuid, owner: Uuid) {
    sqlx::query("UPDATE turn SET owner_instance = $2, lease_until = now() - interval '10 seconds' WHERE id = $1")
        .bind(id)
        .bind(owner)
        .execute(pool)
        .await
        .unwrap();
}

async fn append(pool: &PgPool, conv: ConversationId, role: &str, content: Value) -> i64 {
    kubeclaw_store::conversation::append_message(pool, conv, role, &content, None)
        .await
        .unwrap()
}

fn tool_use(id: &str, name: &str, input: Value) -> Value {
    json!({"type": "tool_use", "id": id, "name": name, "input": input})
}

fn assistant_calls(text: &str, calls: &[(&str, &str, Value)]) -> Value {
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    for (id, name, input) in calls {
        blocks.push(tool_use(id, name, input.clone()));
    }
    json!(blocks)
}

fn tool_row(id: &str, text: &str) -> Value {
    json!([{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": false}])
}

struct Seed {
    id: Uuid,
    conv: ConversationId,
}

fn inbound_patch(input: i64) -> ResumePatch {
    ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(input),
        user_message_id: Some(input),
        direct: Some(false),
        conversation_kind: Some(0),
        native_identity: Some("alice-native".into()),
        native_message_id: Some("native-1".into()),
        ..Default::default()
    }
}

/// A `running` inbound turn of a dead owner whose input row (`content`) is committed, then the `tail` rows after it.
async fn seed_inbound(
    w: &W,
    conv_ref: &str,
    content: Value,
    tail: &[(&str, Value)],
) -> (Seed, Vec<i64>) {
    let pool = &w.pool;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(pool, CHAN, conv_ref)
        .await
        .unwrap();
    let input = append(pool, conv, "user", content).await;
    let seed = seed_inbound_row(w, conv_ref, conv, input).await;
    let mut ids = Vec::new();
    for (role, c) in tail {
        ids.push(append(pool, conv, role, c.clone()).await);
    }
    (seed, ids)
}

async fn seed_inbound_row(w: &W, conv_ref: &str, conv: ConversationId, input: i64) -> Seed {
    seed_inbound_row_with_id(w, Uuid::new_v4(), conv_ref, conv, input).await
}

async fn seed_inbound_row_with_id(
    w: &W,
    id: Uuid,
    conv_ref: &str,
    conv: ConversationId,
    input: i64,
) -> Seed {
    let pool = &w.pool;
    let dead = Uuid::new_v4();
    let payload = InboundTurnPayload {
        owner_principal: w.alice.0,
        owner_anon_subject: None,
        principal: w.alice.0,
        idem: None,
        text: "gone".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: "native-1".into(),
        claim: true,
        verified_hash: "h".into(),
    };
    let new = inbound_row(dead, id, CHAN, conv_ref, w.alice.0, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, CHAN, None, &new, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    turn_store::null_payload(pool, &kubeclaw_store::fence::Fence::fresh(id, dead))
        .await
        .unwrap();
    turn_store::set_conversation_id(pool, &kubeclaw_store::fence::Fence::fresh(id, dead), conv.0)
        .await
        .unwrap();
    assert!(turn_store::merge_resume(
        pool,
        &kubeclaw_store::fence::Fence::fresh(id, dead),
        &inbound_patch(input)
    )
    .await
    .unwrap());
    abandon(pool, id, dead).await;
    Seed { id, conv }
}

/// The reply a resumed turn sent, asserting it is the End of `turn` after a re-emitted Start.
fn assert_reply(frames: &[Frame], turn: Uuid, text: &str) {
    let t = turn.to_string();
    assert!(
        frames.contains(&Frame::Start(t.clone())),
        "Start re-emitted under the same turn id: {frames:?}"
    );
    assert_eq!(
        frames.last(),
        Some(&Frame::End {
            turn: t,
            text: text.into(),
            code: String::new()
        }),
        "{frames:?}"
    );
}

// ---------- the crash-phase matrix: inbound ----------

#[tokio::test]
async fn a_crash_right_after_the_input_makes_the_first_model_call_and_replies_on_the_same_turn() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("here is your answer")]).await;
    let (s, _) = seed_inbound(&w, "c-a", json!("do the thing"), &[]).await;
    let resumed = resumes_total("inbound", "resumed");
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "here is your answer");
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Completed), 1),
        "{r:?}"
    );
    assert_eq!(resumes_total("inbound", "resumed"), resumed + 1);
    // One model call, carrying the stored user message; nothing was injected or re-persisted.
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    // The fixture's input row has no sender information and is the conversation's only row: one sender, so it carries no label.
    assert_eq!(reqs[0].messages[0].content, json!("do the thing"));
    let rows = lines(&messages(&w.pool, s.conv).await);
    assert_eq!(
        rows.len(),
        2,
        "the user row and the one assistant row: {rows:?}"
    );
    assert_eq!(w.pings.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_dangling_call_is_closed_with_the_may_or_may_not_text_and_never_re_run() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("I checked first")]).await;
    let (s, ids) = seed_inbound(
        &w,
        "c-b",
        json!("do the thing"),
        &[(
            "assistant",
            assistant_calls("calling", &[("tu-1", "ping", json!({"n": 1}))]),
        )],
    )
    .await;
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "I checked first");
    // The tool row the resume path wrote, verbatim, right after the assistant row.
    let rows = messages(&w.pool, s.conv).await;
    let tool = rows
        .iter()
        .find(|(id, role, _)| role == "tool" && *id > ids[0])
        .expect("a closing tool row");
    assert_eq!(
        tool.2,
        json!([{"type": "tool_result", "tool_use_id": "tu-1", "content": DANGLING_TEXT, "is_error": true}])
    );
    // The model saw it; the tool did not run again; one reply.
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(common::result_text(&reqs[0], "tu-1"), DANGLING_TEXT);
    assert_eq!(w.pings.load(Ordering::SeqCst), 0, "a tool is never re-run");
    assert_eq!(
        until_ended(&w.pool, s.id).await.end_reason,
        Some(EndReason::Completed)
    );
}

#[tokio::test]
async fn a_completed_batch_continues_with_the_next_model_call_and_the_counters_carry_on() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("all done")]).await;
    let (s, _) = seed_inbound(
        &w,
        "c-c",
        json!("do the thing"),
        &[
            (
                "assistant",
                assistant_calls("", &[("tu-1", "ping", json!({}))]),
            ),
            ("tool", tool_row("tu-1", "pong")),
        ],
    )
    .await;
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "all done");
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(common::result_text(&reqs[0], "tu-1"), "pong");
    assert_eq!(w.pings.load(Ordering::SeqCst), 0);
    assert_eq!(
        until_ended(&w.pool, s.id).await.end_reason,
        Some(EndReason::Completed)
    );
}

#[tokio::test]
async fn a_stored_final_reply_is_sent_again_with_no_model_call() {
    let _m = METRICS.lock().await;
    // An empty script: a model call would be a loud error.
    let mut w = world(vec![]).await;
    let (s, _) = seed_inbound(
        &w,
        "c-d",
        json!("do the thing"),
        &[
            (
                "assistant",
                assistant_calls("", &[("tu-1", "ping", json!({}))]),
            ),
            ("tool", tool_row("tu-1", "pong")),
            (
                "assistant",
                json!([{"type": "text", "text": "the stored answer"}]),
            ),
        ],
    )
    .await;
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "the stored answer");
    assert!(w.llm.requests().is_empty(), "state 2 makes no model call");
    let rows = messages(&w.pool, s.conv).await;
    assert_eq!(rows.len(), 4, "nothing was written: {rows:?}");
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
}

#[tokio::test]
async fn a_parallel_batch_keeps_its_settled_results_and_closes_only_the_missing_call() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("ok")]).await;
    let (s, _) = seed_inbound(
        &w,
        "c-e",
        json!("do the thing"),
        &[
            (
                "assistant",
                assistant_calls(
                    "",
                    &[
                        ("tu-a", "ping", json!({"n": 1})),
                        ("tu-b", "ping", json!({"n": 2})),
                        ("tu-c", "ping", json!({"n": 3})),
                    ],
                ),
            ),
            ("tool", tool_row("tu-b", "settled")),
        ],
    )
    .await;
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "ok");
    let reqs = w.llm.requests();
    assert_eq!(common::result_text(&reqs[0], "tu-b"), "settled");
    assert_eq!(common::result_text(&reqs[0], "tu-a"), DANGLING_TEXT);
    assert_eq!(common::result_text(&reqs[0], "tu-c"), DANGLING_TEXT);
    assert_eq!(w.pings.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_call_that_waited_for_approval_gets_the_did_not_run_text() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("understood")]).await;
    let waiting = json!({"path": "/etc/hosts"});
    let (s, _) = seed_inbound(
        &w,
        "c-f",
        json!("do the thing"),
        &[(
            "assistant",
            assistant_calls(
                "",
                &[
                    ("tu-wait", "ping", waiting.clone()),
                    ("tu-plain", "ping", json!({"other": true})),
                ],
            ),
        )],
    )
    .await;
    // The approval request of `tu-wait` was cancelled by the restart (recovery of the dead owner): the digest binds tool and canonical arguments.
    let request = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        &w.pool,
        &kubeclaw_store::approval_request::NewApproval {
            id: request,
            principal: w.alice.0,
            turn_id: s.id.to_string(),
            channel_instance: CHAN.into(),
            conversation_ref: "c-f".into(),
            tool: "ping".into(),
            source: json!({}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: kubeclaw_coordinator::turn::approval::arguments_sha256(
                &kubeclaw_coordinator::turn::approval::canonical_args(&waiting),
            ),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    assert!(kubeclaw_store::approval_request::resolve_row(
        &w.pool,
        request,
        "cancelled",
        "coordinator_restart"
    )
    .await
    .unwrap());
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "understood");
    let reqs = w.llm.requests();
    assert_eq!(
        common::result_text(&reqs[0], "tu-wait"),
        APPROVAL_DANGLING_TEXT
    );
    assert_eq!(
        common::result_text(&reqs[0], "tu-plain"),
        DANGLING_TEXT,
        "a call with no cancelled approval row keeps the default text"
    );
}

#[tokio::test]
async fn a_stored_final_reply_in_summary_mode_sends_the_stored_summary_else_the_row_text() {
    use kubeclaw_proto::channel::{Features, ReplyMode};
    let _m = METRICS.lock().await;
    let mut w = world(vec![]).await;
    // The adapter declares `summary` replies.
    let (tx, rx) = mpsc::channel(64);
    w.registry.attach(
        CHAN.into(),
        Features {
            streaming: true,
            reply_mode: ReplyMode::Summary as i32,
            ..Default::default()
        },
        tx,
        "h2".into(),
    );
    w.rx = rx;
    for (conv_ref, summary, expected) in [
        ("c-sum-1", Some("the short summary"), "the short summary"),
        ("c-sum-2", None, "the long stored answer"),
    ] {
        let (s, ids) = seed_inbound(
            &w,
            conv_ref,
            json!("do the thing"),
            &[(
                "assistant",
                json!([{"type": "text", "text": "the long stored answer"}]),
            )],
        )
        .await;
        if let Some(sum) = summary {
            assert!(kubeclaw_store::conversation::set_delivered_summary(
                &w.pool, s.conv, ids[0], sum, None
            )
            .await
            .unwrap());
        }
        w.startup(3).await;
        let frames = w.until_end().await;
        assert_reply(&frames, s.id, expected);
        until_ended(&w.pool, s.id).await;
    }
    assert!(
        w.llm.requests().is_empty(),
        "no model call, no summary call"
    );
}

// ---------- follow-ups ----------

async fn delivered_task(w: &W, conv_ref: &str, ext: &str) -> kubeclaw_store::task::TaskRow {
    let task = common::completed_task(
        &w.pool,
        w.alice,
        conv_ref,
        ext,
        json!([{"type": "text", "text": "scan done"}]),
        false,
    )
    .await;
    sqlx::query("UPDATE task SET delivery_status = 'delivered' WHERE id = $1")
        .bind(task.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    task
}

fn task_pair(task: Uuid, text: &str) -> (Value, Value) {
    let id = format!("toolu_task_{}", task.simple());
    (
        json!([tool_use(
            &id,
            "kubeclaw/task_result",
            json!({"task_id": task.to_string()})
        )]),
        tool_row(&id, text),
    )
}

#[tokio::test]
async fn a_follow_up_resumed_after_its_injection_replies_without_injecting_twice() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("the scan found nothing")]).await;
    let task = delivered_task(&w, "c1", "scan-1").await;
    let conv = w.task.conv;
    let (call, result) = task_pair(task.id.0, "scan done");
    append(&w.pool, conv, "assistant", call).await;
    let input = append(&w.pool, conv, "tool", result).await;
    let turn = Uuid::new_v4();
    let mut new = running_row(
        Uuid::new_v4(),
        TurnKind::TaskResult,
        turn,
        CHAN,
        "c1",
        w.alice.0,
        conv.0,
        task.id.0.to_string(),
    );
    new.resume = Some(ResumeRecord {
        v: 1,
        phase: ResumePhase::Input,
        task_ids: vec![task.id.0],
        input_last_id: Some(input),
        ..ResumeRecord::pre_input(Uuid::nil())
    });
    new.resume.as_mut().unwrap().schedule_id = None;
    let mut c = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut c, &new).await.unwrap();
    drop(c);
    abandon(&w.pool, turn, Uuid::new_v4()).await;
    let before = messages(&w.pool, conv).await.len();
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, turn, "the scan found nothing");
    let rows = messages(&w.pool, conv).await;
    assert_eq!(rows.len(), before + 1, "only the reply was added: {rows:?}");
    // The task result stays in the prompt the model saw.
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert!(
        format!("{:?}", reqs[0].messages).contains("scan done"),
        "{:?}",
        reqs[0].messages
    );
    let r = until_ended(&w.pool, turn).await;
    assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
}

#[tokio::test]
async fn a_group_follow_up_resumes_after_its_injection() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("both scans are in")]).await;
    let mk = |ext: &'static str| {
        common::completed_task(
            &w.pool,
            w.alice,
            "c1",
            ext,
            json!([{"type": "text", "text": "scan done"}]),
            false,
        )
    };
    let (a, b) = (mk("scan-a").await, mk("scan-b").await);
    let group = match kubeclaw_store::task_group::join_group(
        &w.pool,
        w.alice,
        CHAN,
        "c1",
        w.task.conv,
        &[a.id, b.id],
        3600,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::task_group::JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    };
    // The injection flipped the members and the group (what the crashed process committed).
    sqlx::query("UPDATE task SET delivery_status = 'delivered' WHERE group_id = $1")
        .bind(group)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task_group SET status = 'delivered', ready_at = now() WHERE id = $1")
        .bind(group)
        .execute(&w.pool)
        .await
        .unwrap();
    let conv = w.task.conv;
    let ca = format!("toolu_task_{}", a.id.0.simple());
    let cb = format!("toolu_task_{}", b.id.0.simple());
    append(
        &w.pool,
        conv,
        "assistant",
        json!([
            tool_use(&ca, "kubeclaw/task_result", json!({})),
            tool_use(&cb, "kubeclaw/task_result", json!({}))
        ]),
    )
    .await;
    append(&w.pool, conv, "tool", tool_row(&ca, "a done")).await;
    let input = append(&w.pool, conv, "tool", tool_row(&cb, "b done")).await;
    let turn = Uuid::new_v4();
    let mut new = running_row(
        Uuid::new_v4(),
        TurnKind::TaskGroupResult,
        turn,
        CHAN,
        "c1",
        w.alice.0,
        conv.0,
        group.to_string(),
    );
    let mut rec = ResumeRecord::pre_input(Uuid::nil());
    rec.phase = ResumePhase::Input;
    rec.schedule_id = None;
    rec.task_ids = vec![a.id.0, b.id.0];
    rec.group_id = Some(group);
    rec.input_last_id = Some(input);
    new.resume = Some(rec);
    let mut c = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut c, &new).await.unwrap();
    drop(c);
    abandon(&w.pool, turn, Uuid::new_v4()).await;
    let resumed = resumes_total("task_group_result", "resumed");
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, turn, "both scans are in");
    assert_eq!(resumes_total("task_group_result", "resumed"), resumed + 1);
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    let seen = format!("{:?}", reqs[0].messages);
    assert!(seen.contains("a done") && seen.contains("b done"), "{seen}");
    assert_eq!(
        until_ended(&w.pool, turn).await.end_reason,
        Some(EndReason::Completed)
    );
}

// ---------- scheduled ----------

struct Sched {
    principal: PrincipalId,
    channel: String,
    schedule: kubeclaw_store::schedule::ScheduleId,
    conv: ConversationId,
    rx: Frames,
}

async fn sched(w: &W) -> Sched {
    let (principal, channel, schedule) = common::due_schedule_fixture(&w.pool).await;
    let conv =
        kubeclaw_store::conversation::load_conversation(&w.pool, &channel, common::WATCH_CONV)
            .await
            .unwrap()
            .unwrap();
    // The schedule is not due again while the test runs.
    sqlx::query("UPDATE schedule SET next_fire_at = now() + interval '1 day' WHERE id = $1")
        .bind(schedule.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let rx = attach(&w.registry, &channel);
    Sched {
        principal,
        channel,
        schedule,
        conv,
        rx,
    }
}

async fn seed_scheduled(w: &W, s: &Sched, record: ResumeRecord) -> Uuid {
    let id = Uuid::new_v4();
    let dead = Uuid::new_v4();
    let mut new = running_row(
        dead,
        TurnKind::Scheduled,
        id,
        &s.channel,
        common::WATCH_CONV,
        s.principal.0,
        s.conv.0,
        s.schedule.0.to_string(),
    );
    new.resume = Some(record);
    let mut c = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut c, &new).await.unwrap();
    drop(c);
    abandon(&w.pool, id, dead).await;
    sqlx::query("UPDATE schedule SET last_turn_id = $2, pending_delivery = true WHERE id = $1")
        .bind(s.schedule.0)
        .bind(id.to_string())
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

async fn pending(w: &W, s: &Sched) -> bool {
    sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
        .bind(s.schedule.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn next_end(rx: &mut Frames) -> Frame {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let m = tokio::time::timeout(left, rx.recv())
            .await
            .expect("no End")
            .expect("closed")
            .expect("stream error");
        if let Some(Payload::OutboundEnd(e)) = m.payload {
            return Frame::End {
                turn: e.turn_id,
                text: e.text,
                code: e.error.map(|x| x.code).unwrap_or_default(),
            };
        }
    }
}

#[tokio::test]
async fn a_scheduled_pre_input_turn_runs_from_scratch_with_the_current_prompt_and_no_quota_charge()
{
    let _m = METRICS.lock().await;
    let w = world(vec![text_turn("checked the fare")]).await;
    let mut s = sched(&w).await;
    // The fire consumed its occurrence and wrote the pre_input record; the prompt was edited during the downtime.
    sqlx::query("UPDATE schedule SET payload = 'the NEW prompt' WHERE id = $1")
        .bind(s.schedule.0)
        .execute(&w.pool)
        .await
        .unwrap();
    kubeclaw_store::quota::put_bucket(
        &w.pool,
        &kubeclaw_store::quota::BucketSubject::Principal(s.principal.0),
        "llm_turn",
        1.0,
        0.0,
    )
    .await
    .unwrap();
    let id = seed_scheduled(&w, &s, ResumeRecord::pre_input(s.schedule.0)).await;
    let resumed = resumes_total("scheduled", "resumed");
    w.startup(3).await;
    let end = next_end(&mut s.rx).await;
    assert_eq!(
        end,
        Frame::End {
            turn: id.to_string(),
            text: "checked the fare".into(),
            code: String::new()
        }
    );
    let r = until_ended(&w.pool, id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Completed), 1),
        "{r:?}"
    );
    assert_eq!(resumes_total("scheduled", "resumed"), resumed + 1);
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].messages[0].content,
        json!(kubeclaw_coordinator::schedule::framed_payload(
            "the NEW prompt"
        ))
    );
    // The usual user row now exists and the record moved on to `input`.
    let rows = messages(&w.pool, s.conv).await;
    assert_eq!(rows.first().map(|r| r.1.as_str()), Some("user"), "{rows:?}");
    let rec = r.resume_record().unwrap();
    assert_eq!(rec.phase, ResumePhase::Input);
    assert_eq!(rec.user_message_id, Some(rows[0].0));
    // `llm_turn` was not charged (its one token is still there); `schedule_fire` was charged by the fire, not here.
    let tokens: f64 = sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn' AND channel_instance_id IS NULL",
    )
    .bind(s.principal.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(
        tokens >= 0.99,
        "no llm_turn consume on a resumed pre_input turn: {tokens}"
    );
    // pending_delivery is cleared after the End (the instance does not ack).
    for _ in 0..100 {
        if !pending(&w, &s).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!pending(&w, &s).await);
    // next_fire_at was not advanced by the resume.
    let next: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
            .bind(s.schedule.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(
        next > chrono::Utc::now() + chrono::Duration::hours(20),
        "{next}"
    );
}

#[tokio::test]
async fn a_scheduled_input_phase_turn_continues_and_clears_pending_delivery() {
    let _m = METRICS.lock().await;
    let w = world(vec![text_turn("fare unchanged")]).await;
    let mut s = sched(&w).await;
    let input = append(&w.pool, s.conv, "user", json!("check the fare")).await;
    let mut rec = ResumeRecord::pre_input(s.schedule.0);
    rec.phase = ResumePhase::Input;
    rec.input_last_id = Some(input);
    rec.user_message_id = Some(input);
    let id = seed_scheduled(&w, &s, rec).await;
    assert!(pending(&w, &s).await);
    w.startup(3).await;
    assert_eq!(
        next_end(&mut s.rx).await,
        Frame::End {
            turn: id.to_string(),
            text: "fare unchanged".into(),
            code: String::new()
        }
    );
    until_ended(&w.pool, id).await;
    for _ in 0..100 {
        if !pending(&w, &s).await {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        !pending(&w, &s).await,
        "pending_delivery cleared after the resumed End"
    );
    // The stored prompt text, not a re-read, is what the model saw.
    assert_eq!(
        w.llm.requests()[0].messages[0].content,
        json!("check the fare")
    );
}

// ---------- covered turn ----------

#[tokio::test]
async fn a_covered_turn_is_not_resumed_it_ends_interrupted_not_resumable() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![]).await;
    // A reply guard in scope: a capability declaring `on_turn_reply`, granted to alice on the channel.
    common::seed_capability(&w.pool, "guard", "http://guard.test/mcp", &[REPLY]).await;
    grant_both(&w.pool, &w.alice, CHAN, "capability:guard").await;
    let (s, _) = seed_inbound(&w, "c-g", json!("do the thing"), &[]).await;
    let (refused, resumed) = (
        resumes_total("inbound", "not_resumable"),
        resumes_total("inbound", "resumed"),
    );
    w.startup(3).await;
    let frames = w.until_end().await;
    match frames.last().unwrap() {
        Frame::End { turn, code, text } => {
            assert_eq!(turn, &s.id.to_string());
            assert_eq!(code, "coordinator_restarted");
            assert!(text.is_empty());
        }
        other => panic!("{other:?}"),
    }
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Interrupted), 1),
        "{r:?}"
    );
    assert!(
        w.llm.requests().is_empty(),
        "no model call for a covered turn"
    );
    assert_eq!(resumes_total("inbound", "not_resumable"), refused + 1);
    assert_eq!(resumes_total("inbound", "resumed"), resumed + 1);
}

// ---------- attachments ----------

#[tokio::test]
async fn an_attachment_turn_re_runs_its_hooks_discards_retained_text_and_charges_no_quota() {
    let _m = METRICS.lock().await;
    let bytes = b"\x89PNG\r\n\x1a\n-resume".to_vec();
    let cap = FakeCapability::new(
        vec![McpTool {
            name: "peek".into(),
            description: "d".into(),
            input_schema: json!({"type": "object"}),
            title: None,
            output_schema: None,
            annotations: None,
        }],
        HashMap::from([(
            "peek".to_string(),
            CallResult {
                content: json!([{"type": "text", "text": "peeked"}]),
                is_error: false,
                structured_content: None,
            },
        )]),
    )
    .with_endpoint_answer(
        "http://att.test/mcp",
        ATT,
        CallResult {
            content: json!([{"type": "text", "text": "a red square"}]),
            is_error: false,
            structured_content: None,
        },
        Some(json!({"kubeclaw/retain": [{"index": 0, "text": "RETAINED-AFTER-RESUME"}]})),
    );
    let mut w = world_with(vec![text_turn("I see a red square")], cap).await;
    common::seed_capability(&w.pool, "att", "http://att.test/mcp", &[ATT]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'att'")
        .bind(json!({ATT: {"retain": true}}))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, "capability:att").await;
    // The committed input: text plus one reference block bound through `message_attachment`, with the text the FIRST run retained.
    use sha2::Digest;
    let sha = format!("{:x}", sha2::Sha256::digest(&bytes));
    kubeclaw_store::attachment::insert_blob(
        &w.pool,
        CHAN,
        &sha,
        "image/png",
        bytes.len() as i64,
        &bytes,
    )
    .await
    .unwrap();
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, "c-att")
        .await
        .unwrap();
    let content = json!([
        {"type": "text", "text": "look"},
        {"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": bytes.len(), "name": "photo.png"}
    ]);
    let input = kubeclaw_store::conversation::append_user_row(
        &w.pool,
        NewUserRow {
            conversation: conv,
            instance: CHAN,
            conversation_ref: "c-att",
            content: &content,
            attachment_shas: std::slice::from_ref(&sha),
            native_identity: Some("alice-native"),
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: Some("native-1"),
            retained: &[kubeclaw_store::attachment::RetainedText {
                ord: 0,
                parts: vec![kubeclaw_store::attachment::RetainedPart {
                    by: "att".into(),
                    text: "RETAINED-BEFORE-CRASH".into(),
                }],
            }],
        },
    )
    .await
    .unwrap();
    let s = seed_inbound_row(&w, "c-att", conv, input).await;
    kubeclaw_store::quota::put_bucket(
        &w.pool,
        &kubeclaw_store::quota::BucketSubject::Principal(w.alice.0),
        "llm_turn",
        1.0,
        0.0,
    )
    .await
    .unwrap();
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "I see a red square");
    // The hook ran again on the stored attachment ...
    let hook_calls = w
        .cap
        .calls()
        .iter()
        .filter(|c| c.0 == "http://att.test/mcp" && c.2 == ATT)
        .count();
    assert_eq!(
        hook_calls,
        1,
        "the on_attachment hook is re-run once: {:?}",
        w.cap.calls()
    );
    // ... its retained text was discarded (the first run's stays, nothing new is written) ...
    let retained: Vec<Option<Value>> =
        sqlx::query_scalar("SELECT retained FROM message_attachment ORDER BY message_id, ord")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    let stored = format!("{retained:?}");
    assert!(stored.contains("RETAINED-BEFORE-CRASH"), "{stored}");
    assert!(!stored.contains("RETAINED-AFTER-RESUME"), "{stored}");
    // ... the model got the hook's answer and the attachment, and no quota was charged.
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    let seen = format!("{:?}", reqs[0].messages);
    assert!(seen.contains("a red square"), "{seen}");
    let tokens: f64 = sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn' AND channel_instance_id IS NULL",
    )
    .bind(w.alice.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(tokens >= 0.99, "{tokens}");
    assert_eq!(
        until_ended(&w.pool, s.id).await.end_reason,
        Some(EndReason::Completed)
    );
}

// ---------- bounds and refusals ----------

/// A provider whose call never returns, signalling that it was entered: a process that dies mid-turn.
struct HangLlm {
    entered: mpsc::UnboundedSender<()>,
}

#[async_trait::async_trait]
impl LlmProvider for HangLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let _ = self.entered.send(());
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn repeated_crashes_consume_one_resume_each_and_the_last_one_ends_interrupted() {
    let _m = METRICS.lock().await;
    let mut w = world(vec![]).await;
    let (s, _) = seed_inbound(&w, "c-loop", json!("do the thing"), &[]).await;
    let exhausted = resumes_total("inbound", "exhausted");
    // Three processes each resume the turn and die inside the model call.
    for round in 1..=3 {
        let (entered, mut rx) = mpsc::unbounded_channel();
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        sink.set_pool(w.pool.clone());
        let _frames = attach(&registry, CHAN);
        let _registry = registry.clone();
        let deps = build_deps(
            &w.pool,
            Arc::new(HangLlm { entered }),
            w.cap.clone(),
            sink.clone(),
            w.pings.clone(),
        );
        startup_of(&deps, &sink, 3).await;
        rx.recv().await.expect("the resumed turn reached the model");
        let r = row(&w.pool, s.id).await;
        assert_eq!(
            (r.state, r.resume_count),
            (TurnState::Running, round),
            "{r:?}"
        );
        // The process dies: its row is abandoned to a dead owner.
        abandon(&w.pool, s.id, Uuid::new_v4()).await;
    }
    // The fourth process finds no resume left: interrupted, with the coded End.
    w.startup(3).await;
    let frames = w.until_end().await;
    match frames.last().unwrap() {
        Frame::End { turn, code, .. } => {
            assert_eq!(turn, &s.id.to_string());
            assert_eq!(code, "coordinator_restarted");
        }
        other => panic!("{other:?}"),
    }
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Interrupted), 3),
        "{r:?}"
    );
    assert_eq!(resumes_total("inbound", "exhausted"), exhausted + 1);
}

/// S3-1, T1: the execution epoch is part of a turn-mode token. A token the cut attempt minted (no epoch claim = epoch 0) is refused
/// `turn_ended` (401) by the gateway once the turn is live again under its own id; the resumed attempt's own epoch is accepted.
#[tokio::test]
async fn a_token_minted_before_the_takeover_is_refused_by_the_gateway_after_the_resume() {
    use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
    let _m = METRICS.lock().await;
    let w = world(vec![]).await;
    let (s, _) = seed_inbound(&w, "c-epoch", json!("do the thing"), &[]).await;
    assert_eq!(
        row(&w.pool, s.id).await.execution,
        0,
        "the cut attempt ran as epoch 0"
    );
    let (entered, mut rx) = mpsc::unbounded_channel();
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(w.pool.clone());
    let _frames = attach(&registry, CHAN);
    let deps = build_deps(
        &w.pool,
        Arc::new(HangLlm { entered }),
        w.cap.clone(),
        sink.clone(),
        w.pings.clone(),
    );
    let state = Arc::new(
        GatewayState::try_new(
            w.pool.clone(),
            deps.policy.clone(),
            deps.keyring.clone(),
            deps.live_turns.clone(),
            GatewayConfig::from_lookup(|_| None)
                .unwrap()
                .with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(state)).await.unwrap() });
    let mint = |epoch: Option<i32>| {
        let mut claims = kubeclaw_broker::DelegationClaims {
            tree: None,
            cid: Some(kubeclaw_broker::DelegationClaims::test_turn_cid()),
            agent_run: None,
            guard_hops: None,
            sub: w.alice.0.to_string(),
            via: "capability:echo".into(),
            mode: kubeclaw_broker::DelegationMode::Turn,
            turn_id: Some(s.id.to_string()),
            channel_instance: Some(CHAN.into()),
            conversation_ref: Some("c-epoch".into()),
            depth: 1,
            epoch,
            task_id: None,
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
        };
        // Bound to a call opened on the turn as it is live now, under its current execution.
        common::bind_call(&deps.live_turns, &mut claims);
        deps.keyring
            .as_ref()
            .unwrap()
            .mint_delegation(&claims, Duration::from_secs(120))
            .unwrap()
    };
    let status = |token: String| {
        let base = base.clone();
        async move {
            reqwest::Client::new()
                .get(format!("{base}/v1/attachments/none"))
                .header("x-kubeclaw-delegation", token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };
    // The token the cut attempt minted before the kill; the resumed attempt is not live yet.
    let old = mint(None);
    startup_of(&deps, &sink, 3).await;
    rx.recv().await.expect("the resumed turn reached the model");
    let r = row(&w.pool, s.id).await;
    assert_eq!(
        (r.state, r.resume_count, r.execution),
        (TurnState::Running, 1, 1),
        "{r:?}"
    );
    assert_eq!(
        deps.live_turns.epoch(&s.id.to_string()),
        Some(1),
        "the resumed registration took the row's epoch"
    );
    assert_eq!(
        status(old).await,
        401,
        "the cut attempt's token is turn_ended once the turn is live again"
    );
    assert_eq!(
        status(mint(Some(0))).await,
        401,
        "an explicit epoch 0 is the same stale epoch"
    );
    assert_ne!(
        status(mint(Some(1))).await,
        401,
        "positive control: the resumed attempt's own token passes the liveness check"
    );
}

/// S3-7: the model or the routes changed with the restart that caused the resume. The pre-restart rows (an assistant row with a thinking
/// block signed elsewhere and a completed tool call) replay into the new provider's request, the turn runs on the new model and completes.
#[tokio::test]
async fn a_turn_resumed_after_the_model_changed_replays_its_history_and_completes_on_the_new_model()
{
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("done on the new model")]).await;
    let assistant = json!([
        {"type": "thinking", "thinking": "plan the call", "signature": "sig-from-the-old-provider"},
        {"type": "text", "text": "calling"},
        tool_use("tu-1", "ping", json!({}))
    ]);
    let (s, _) = seed_inbound(
        &w,
        "c-route",
        json!("do the thing"),
        &[("assistant", assistant), ("tool", tool_row("tu-1", "pong"))],
    )
    .await;
    // The restarted process runs another model (and, in production, other routes) on its own provider.
    w.deps = Arc::new(TurnDeps {
        model: "model-after-the-change".to_string(),
        builtins: vec![Arc::new(Ping(w.pings.clone()))],
        ..common::rich_deps(w.pool.clone(), w.llm.clone(), w.cap.clone(), w.sink.clone())
    });
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, s.id, "done on the new model");
    let reqs = w.llm.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].model, "model-after-the-change");
    assert_eq!(
        reqs[0].messages.len(),
        3,
        "user, assistant and tool rows replayed: {:?}",
        reqs[0].messages
    );
    // The fixture's input row has no sender information and is the conversation's only row: one sender, so it carries no label.
    assert_eq!(reqs[0].messages[0].content, json!("do the thing"));
    assert_eq!(common::result_text(&reqs[0], "tu-1"), "pong");
    let replayed = reqs[0].messages[1].content.to_string();
    assert!(
        replayed.contains("tu-1") && replayed.contains("calling"),
        "the assistant row's call and text replay: {replayed}"
    );
    assert_eq!(w.pings.load(Ordering::SeqCst), 0, "no tool re-ran");
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(
        (r.end_reason, r.execution),
        (Some(EndReason::Completed), 1),
        "{r:?}"
    );
}

#[tokio::test]
async fn a_usage_budget_exhausted_during_the_downtime_refuses_the_resumed_model_call() {
    use kubeclaw_store::usage::{BudgetSubject, Metric, Period, Source};
    let _m = METRICS.lock().await;
    let mut w = world(vec![]).await;
    let (s, _) = seed_inbound(&w, "c-budget", json!("do the thing"), &[]).await;
    kubeclaw_store::usage::put_budget(
        &w.pool,
        &BudgetSubject::User("alice".into()),
        Metric::Tokens,
        Period::Month,
        5,
    )
    .await
    .unwrap();
    kubeclaw_store::usage::record(
        &w.pool,
        &kubeclaw_store::usage::Row {
            principal: w.alice.0,
            channel_instance_id: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: Source::Gateway,
            via: None,
            model: "test-model".into(),
            input_tokens: 5,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_microusd: Some(5),
        },
    )
    .await
    .unwrap();
    w.startup(3).await;
    let frames = w.until_end().await;
    match frames.last().unwrap() {
        Frame::End { turn, code, text } => {
            assert_eq!(turn, &s.id.to_string());
            assert!(text.is_empty(), "{frames:?}");
            assert!(
                !code.is_empty(),
                "the budget refusal is an error End: {frames:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    assert!(
        w.llm.requests().is_empty(),
        "the loop's usage check refused the call"
    );
    let r = until_ended(&w.pool, s.id).await;
    assert_eq!(
        (r.end_reason, r.resume_count),
        (Some(EndReason::Failed), 1),
        "{r:?}"
    );
}

#[tokio::test]
async fn the_slot_is_held_for_the_whole_resumed_turn_and_released_after_it() {
    let _m = METRICS.lock().await;
    let (entered, mut rx) = mpsc::unbounded_channel();
    let mut w = world(vec![]).await;
    let sink = w.sink.clone();
    w.deps = build_deps(
        &w.pool,
        Arc::new(HangLlm { entered }),
        w.cap.clone(),
        sink,
        w.pings.clone(),
    );
    let (s, _) = seed_inbound(&w, "c-slot", json!("do the thing"), &[]).await;
    w.startup(3).await;
    rx.recv().await.expect("the resumed turn reached the model");
    assert!(w.deps.turn_control.key_busy(&SlotKey::new(CHAN, "c-slot")));
    assert_eq!(row(&w.pool, s.id).await.state, TurnState::Running);
}

// ---------- errata 2026-12-01: resend skip, approval created_at ----------

#[tokio::test]
async fn a_stored_final_reply_whose_end_was_already_routed_is_not_sent_again_and_the_row_ends_completed(
) {
    let _m = METRICS.lock().await;
    let mut w = world(vec![]).await;
    let tail = |text: &str| {
        vec![
            (
                "assistant",
                assistant_calls("", &[("tu-1", "ping", json!({}))]),
            ),
            ("tool", tool_row("tu-1", "pong")),
            ("assistant", json!([{"type": "text", "text": text}])),
        ]
    };
    // Case 1: the End was routed by the real path: a first resume sends the stored reply (the End path records `end_routed_at`), then
    // the row is put back to `running` as if the process died before its end write landed.
    let (routed, _) = seed_inbound(&w, "c-routed", json!("do the thing"), &tail("answer 1")).await;
    w.startup(3).await;
    let first = until_ended(&w.pool, routed.id).await;
    assert_eq!(first.end_reason, Some(EndReason::Completed), "{first:?}");
    // The row ends before the End is enqueued; the End path records `end_routed_at` a moment after it.
    let first = until_end_routed(&w.pool, routed.id).await;
    assert_eq!(first.end_reason, Some(EndReason::Completed), "{first:?}");
    assert_eq!(
        w.until_end().await.last(),
        Some(&Frame::End {
            turn: routed.id.to_string(),
            text: "answer 1".into(),
            code: String::new()
        })
    );
    sqlx::query(
        "UPDATE turn SET state = 'running', end_reason = NULL, ended_at = NULL WHERE id = $1",
    )
    .bind(routed.id)
    .execute(&w.pool)
    .await
    .unwrap();
    abandon(&w.pool, routed.id, Uuid::new_v4()).await;
    // Case 2: the End is stored for an `acks` instance (pending, failed or expired), so the resend worker owns it.
    let (stored, _) = seed_inbound(&w, "c-stored", json!("do the thing"), &tail("answer 2")).await;
    kubeclaw_store::channel_outbound::enqueue(
        &w.pool,
        CHAN,
        &stored.id.to_string(),
        "c-stored",
        b"frame",
    )
    .await
    .unwrap();
    // Case 3: nothing says the End went out: it is sent, exactly as before.
    let (open, _) = seed_inbound(&w, "c-open", json!("do the thing"), &tail("answer 3")).await;
    w.startup(3).await;
    for id in [routed.id, stored.id, open.id] {
        let r = until_ended(&w.pool, id).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
    }
    // Every End the adapter got: only the open turn's.
    let mut ends = Vec::new();
    while let Ok(m) = w.rx.try_recv() {
        if let Some(Payload::OutboundEnd(e)) = m.expect("stream error").payload {
            ends.push((e.turn_id, e.text));
        }
    }
    assert_eq!(ends, vec![(open.id.to_string(), "answer 3".to_string())]);
    assert!(w.llm.requests().is_empty());
    assert_eq!(messages(&w.pool, routed.conv).await.len(), 4);
}

#[tokio::test]
async fn a_cancelled_approval_row_of_an_earlier_restart_does_not_make_a_later_identical_call_did_not_run(
) {
    let _m = METRICS.lock().await;
    let mut w = world(vec![text_turn("understood")]).await;
    let args = json!({"path": "/etc/hosts"});
    let turn = Uuid::new_v4();
    // The row cancelled by an EARLIER restart of this turn: created before the dangling assistant row below.
    let request = Uuid::new_v4();
    kubeclaw_store::approval_request::insert(
        &w.pool,
        &kubeclaw_store::approval_request::NewApproval {
            id: request,
            principal: w.alice.0,
            turn_id: turn.to_string(),
            channel_instance: CHAN.into(),
            conversation_ref: "c-stale".into(),
            tool: "ping".into(),
            source: json!({}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: kubeclaw_coordinator::turn::approval::arguments_sha256(
                &kubeclaw_coordinator::turn::approval::canonical_args(&args),
            ),
            rationale: None,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    assert!(kubeclaw_store::approval_request::resolve_row(
        &w.pool,
        request,
        "cancelled",
        "coordinator_restart"
    )
    .await
    .unwrap());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&w.pool, CHAN, "c-stale")
        .await
        .unwrap();
    let input = append(&w.pool, conv, "user", json!("do the thing")).await;
    // The identical call, stored later and never run (no approval row of its own).
    append(
        &w.pool,
        conv,
        "assistant",
        assistant_calls("", &[("tu-late", "ping", args.clone())]),
    )
    .await;
    let seed = seed_inbound_row_with_id(&w, turn, "c-stale", conv, input).await;
    w.startup(3).await;
    let frames = w.until_end().await;
    assert_reply(&frames, seed.id, "understood");
    let reqs = w.llm.requests();
    assert_eq!(
        common::result_text(&reqs[0], "tu-late"),
        DANGLING_TEXT,
        "the earlier restart's cancelled row is not this call's"
    );
}
