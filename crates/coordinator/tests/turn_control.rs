//! G5a (docs/specs/2026-10-05-v2-turn-control.md §4.4, §12.2): cancellation, the deadline and
//! history cleanup, driven through `run_turn` with the real `TurnControl`. Waits are `Notify`s
//! and drop order; every `timeout` below is a HANG GUARD around an event, never the trigger.

mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use common::{
    done, gated, grant_both, insert_channel, insert_tool, insert_user, result_text, rich_deps,
    tool_call, turn_ctx, RecordingSink,
};
use kubeclaw_coordinator::ids::ConversationId;
use kubeclaw_coordinator::jobs::{
    JobResult, JobRunner, ToolInvocation, ToolManifestRow, WorkspaceAttachment,
};
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::turn::control::{
    Admission, CancelReport, Canceller, Entered, Owner, SlotGuard, SlotKey, TurnControl,
};
use kubeclaw_coordinator::turn::{
    reconcile_unanswered_tool_uses, run_turn, TurnContext, TurnDeps, TOOL_CALL_INTERRUPTED_MESSAGE,
    TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE, TURN_TIMED_OUT_CODE, TURN_TIMED_OUT_MESSAGE,
};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::conversation::{append_message, load_context, Role};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::Notify;

const CHAN: &str = "chan-tc";
const HANG_GUARD: Duration = Duration::from_secs(30);

/// alice + a verified channel + a registry tool `slow_job`, granted through grants ∩ ceiling.
async fn setup(pool: &PgPool, conversation: &str) -> (PrincipalId, TurnContext) {
    let alice = insert_user(pool, "alice").await;
    insert_channel(pool, CHAN).await;
    insert_tool(pool, "slow_job").await;
    grant_both(pool, &alice, CHAN, "tool:slow_job").await;
    let ctx = turn_ctx(pool, alice, CHAN, conversation).await;
    (alice, ctx)
}

fn owner(p: PrincipalId) -> Owner {
    Owner::new(p, "")
}

/// Admits `ctx`'s turn on an idle conversation, as the channel service does.
fn admit(deps: &TurnDeps, ctx: &TurnContext, who: PrincipalId) -> SlotGuard {
    match deps.turn_control.enter(
        SlotKey::new(&ctx.channel_instance, &ctx.conversation_ref),
        Admission {
            turn_id: ctx.turn_id.0.clone(),
            owner: owner(who),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    }
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// A tool Job that never finishes: it announces itself, then waits forever holding a flag
/// that records the moment its future is DROPPED (what the real `K8sJobRunner`'s
/// `JobCleanupGuard` keys its reap on).
struct BlockingJobs {
    started: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl JobRunner for BlockingJobs {
    async fn run(
        &self,
        _tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        let _flag = DropFlag(self.dropped.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}

// A STALLED LLM is `common::gated()` with no permit ever added: `started.recv()` is "the turn
// reached the LLM" and nothing completes (one shared fake, no per-file copies).

/// `(tool_use_id, text, is_error)` of every `tool` row, in order.
async fn tool_results(pool: &PgPool, conversation: ConversationId) -> Vec<(String, String, bool)> {
    load_context(pool, conversation)
        .await
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.role == Role::Tool)
        .map(|m| {
            let b = &m.content[0];
            (
                b["tool_use_id"].as_str().unwrap().to_string(),
                b["content"].as_str().unwrap().to_string(),
                b["is_error"].as_bool().unwrap(),
            )
        })
        .collect()
}

#[tokio::test]
async fn cancelling_a_turn_blocked_in_a_tool_reaps_the_job_cleans_the_history_and_ends_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-1").await;
    let conversation = ctx.conversation;
    let turn_id = ctx.turn_id.0.clone();
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "slow_job", json!({})),
        done(),
    ]));
    let started = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let mut deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(BlockingJobs {
        started: started.clone(),
        dropped: dropped.clone(),
    });
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });

    tokio::time::timeout(HANG_GUARD, started.notified())
        .await
        .expect("the tool never started");
    assert!(
        deps.live_turns.is_live(&turn_id),
        "positive control: the turn is live (gateway tokens valid) before the cancel"
    );
    assert!(!dropped.load(Ordering::SeqCst));
    let key = SlotKey::new(CHAN, "conv-1");
    assert_eq!(
        deps.turn_control
            .cancel_for_owner(&key, &owner(alice), Canceller::Principal(alice)),
        CancelReport {
            running: true,
            queued: 0
        }
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .expect("hang guard")
        .unwrap()
        .expect("run_turn");

    assert!(
        dropped.load(Ordering::SeqCst),
        "the tool future (and with it the Job's cleanup guard) was dropped"
    );
    assert!(
        !deps.live_turns.is_live(&turn_id),
        "the turn's gateway tokens died with its live guard"
    );
    let ends = sink.ends();
    assert_eq!(ends.len(), 1, "exactly one OutboundEnd");
    assert_eq!(ends[0].turn_id, turn_id);
    assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    assert_eq!(ends[0].error.as_deref(), Some(TURN_CANCELLED_MESSAGE));
    assert!(ends[0].rich == Default::default());
    assert_eq!(
        tool_results(&pool, conversation).await,
        vec![(
            "c1".to_string(),
            TOOL_CALL_INTERRUPTED_MESSAGE.to_string(),
            true
        )],
        "the unanswered tool_use got a synthetic, erroring result"
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM authz_audit WHERE resource = $1 AND verb = 'invoke' AND principal = $2",
    )
    .bind(format!("turn:{turn_id}"))
    .bind(alice.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(audit, 1, "the cancel names its canceller");
    assert!(
        deps.turn_control.snapshot().is_empty(),
        "the slot is free again"
    );

    // The wedge control: the history holds an assistant `tool_use`, yet the NEXT turn in the same
    // conversation works, and the provider is shown that tool_use PAIRED with the synthetic result.
    let llm2 = Arc::new(FakeLlm::scripted(vec![done()]));
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = rich_deps(
        pool.clone(),
        llm2.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink2.clone(),
    );
    let ctx2 = turn_ctx(&pool, alice, CHAN, "conv-1").await;
    run_turn(&deps2, ctx2, Some("again".into()), vec![])
        .await
        .unwrap();
    assert_eq!(sink2.last_end().text, "done");
    assert_eq!(
        result_text(&llm2.requests()[0], "c1"),
        TOOL_CALL_INTERRUPTED_MESSAGE,
        "the next prompt carries the tool_use paired with the interrupted result"
    );
}

#[tokio::test]
async fn an_uncancelled_tool_turn_ends_normally_and_a_cancel_after_its_end_reports_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-1").await;
    let conversation = ctx.conversation;
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(vec![
        tool_call("c1", "slow_job", json!({})),
        done(),
    ]));
    let mut deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(
        HashMap::from([(
            "slow_job".to_string(),
            JobResult::Ok(json!({"content": [{"type": "text", "text": "ran"}], "isError": false})),
        )]),
    ));
    let deps = Arc::new(deps);
    // Positive control for the absence assertion below: in THIS harness a cancel of a turn that has
    // not ended DOES report `running` (a probe turn on another key).
    let probe_key = SlotKey::new(CHAN, "conv-probe");
    let _probe = match deps.turn_control.enter(
        probe_key.clone(),
        Admission {
            turn_id: "probe-turn".into(),
            owner: owner(alice),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("idle key"),
    };
    assert!(
        deps.turn_control
            .cancel_for_owner(&probe_key, &owner(alice), Canceller::Principal(alice))
            .running,
        "positive control: a live turn is cancellable here"
    );
    let guard = admit(&deps, &ctx, alice);
    run_turn(&deps, ctx, Some("go".into()), vec![])
        .await
        .unwrap();

    let ends = sink.ends();
    assert_eq!(ends.len(), 1);
    assert!(
        ends[0].code.is_none() && ends[0].error.is_none(),
        "a normal End"
    );
    assert_eq!(ends[0].text, "done");
    assert_eq!(
        tool_results(&pool, conversation).await,
        vec![("c1".to_string(), "ran".to_string(), false)],
        "no synthetic result for a turn that was not interrupted"
    );
    // The turn has ended (its guard is still held here): a late cancel reports nothing and
    // adds no second End.
    let key = SlotKey::new(CHAN, "conv-1");
    assert_eq!(
        deps.turn_control
            .cancel_for_owner(&key, &owner(alice), Canceller::Principal(alice)),
        CancelReport::default()
    );
    assert_eq!(sink.ends().len(), 1);
    drop(guard);
}

#[tokio::test]
async fn cancelling_a_turn_stalled_in_the_llm_persists_nothing_for_that_call_and_ends_it() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-1").await;
    let conversation = ctx.conversation;
    let sink = Arc::new(RecordingSink::default());
    let (llm, mut started, _never_released) = gated();
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });
    tokio::time::timeout(HANG_GUARD, started.recv())
        .await
        .expect("never reached the LLM")
        .expect("the gate is open");
    let key = SlotKey::new(CHAN, "conv-1");
    assert!(
        deps.turn_control
            .cancel_for_owner(&key, &owner(alice), Canceller::Principal(alice))
            .running
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ends = sink.ends();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    // Nothing was persisted for the interrupted call: only the user's message is in the history.
    let roles: Vec<Role> = load_context(&pool, conversation)
        .await
        .unwrap()
        .messages
        .iter()
        .map(|m| m.role)
        .collect();
    assert_eq!(
        roles,
        vec![Role::User],
        "no assistant row, no synthetic row, no blob"
    );

    // Positive control: the next turn in the SAME conversation runs. (The history-wedge control,
    // which needs a persisted tool_use, is the mid-tool test above.)
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![done()])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink2.clone(),
    );
    let ctx2 = turn_ctx(&pool, alice, CHAN, "conv-1").await;
    run_turn(&deps2, ctx2, Some("again".into()), vec![])
        .await
        .unwrap();
    assert_eq!(sink2.last_end().text, "done");
}

/// #49: the REAL provider against the REAL fake-llm, held open by a `DELAY_MS` directive (no
/// cluster tool Job needed). A cancel during the delay ends the turn promptly, far inside the
/// delay, with the cancelled End and nothing persisted for the interrupted call.
#[tokio::test]
async fn cancelling_a_turn_held_open_by_fake_llm_delay_ms_ends_it() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-1").await;
    let conversation = ctx.conversation;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, fake_llm::app()).await.unwrap() });
    let llm = Arc::new(
        kubeclaw_coordinator::llm::AnthropicProvider::new(url)
            .with_keyring(kubeclaw_broker::KeyRing::generate("k1")),
    );
    let sink = Arc::new(RecordingSink::default());
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    ));
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let started = std::time::Instant::now();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("DELAY_MS:600000 hold".into()), vec![]).await
    });
    // Let the request reach the fake and start its delay. The turn has no signal to await, but it stores the user message first: wait
    // (bounded) for that row, so a slow runner cannot cancel the turn before it has written it, then give the request time to start.
    tokio::time::timeout(Duration::from_secs(60), async {
        while load_context(&pool, conversation)
            .await
            .unwrap()
            .messages
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn never stored the user message");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let key = SlotKey::new(CHAN, "conv-1");
    assert!(
        deps.turn_control
            .cancel_for_owner(&key, &owner(alice), Canceller::Principal(alice))
            .running,
        "positive control: the turn is still live (held by the delay) when cancelled"
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .expect("the cancel did not end the delayed turn")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < HANG_GUARD);
    let ends = sink.ends();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    let roles: Vec<Role> = load_context(&pool, conversation)
        .await
        .unwrap()
        .messages
        .iter()
        .map(|m| m.role)
        .collect();
    assert_eq!(roles, vec![Role::User]);
}

#[tokio::test]
async fn a_turn_that_exceeds_the_deadline_ends_turn_timed_out_and_a_turn_under_a_long_deadline_does_not(
) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-slow").await;
    let turn_id = ctx.turn_id.0.clone();
    let sink = Arc::new(RecordingSink::default());
    let (llm, _started, _never_released) = gated();
    let mut deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    // The deadline is the only thing that can end this stalled turn; the hang guard only bounds the test.
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_millis(300)));
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    tokio::time::timeout(HANG_GUARD, run_turn(&deps, ctx, Some("go".into()), vec![]))
        .await
        .expect("the deadline must fire on its own")
        .unwrap();
    drop(guard);
    let ends = sink.ends();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].turn_id, turn_id);
    assert_eq!(ends[0].code.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert_eq!(ends[0].error.as_deref(), Some(TURN_TIMED_OUT_MESSAGE));
    // A deadline stop writes a log line, not a cancel audit row. Positive control for the query:
    // the same lookup DOES find a row once a cancel is audited for another turn.
    let rows = |id: &str| {
        let q =
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM authz_audit WHERE resource = $1")
                .bind(format!("turn:{id}"));
        let pool = pool.clone();
        async move { q.fetch_one(&pool).await.unwrap() }
    };
    kubeclaw_coordinator::turn::audit_turn_cancel(&pool, "control-turn", &Canceller::Admin(alice))
        .await;
    assert_eq!(
        rows("control-turn").await,
        1,
        "positive control: the audit query finds a row"
    );
    assert_eq!(rows(&turn_id).await, 0);

    // Positive control with a CONTROLLED clock: under a long deadline the same kind of turn
    // finishes normally (no timing race: the deadline is far beyond any test run).
    let sink2 = Arc::new(RecordingSink::default());
    let mut deps2 = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![done()])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink2.clone(),
    );
    deps2.turn_control = Arc::new(TurnControl::new(Duration::from_secs(3600)));
    let ctx2 = turn_ctx(&pool, alice, CHAN, "conv-fast").await;
    let g2 = admit(&deps2, &ctx2, alice);
    run_turn(&deps2, ctx2, Some("hi".into()), vec![])
        .await
        .unwrap();
    drop(g2);
    assert!(sink2.last_end().code.is_none() && sink2.last_end().error.is_none());
}

// ---------- reconcile: the cleanup ordering cases (spec §4.4) ----------

fn assistant(ids: &[&str]) -> Value {
    Value::Array(
        ids.iter()
            .map(|id| json!({"type": "tool_use", "id": id, "name": "slow_job", "input": {}}))
            .collect(),
    )
}

fn tool_row(id: &str, text: &str) -> Value {
    json!([{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": false}])
}

/// The ids of every assistant row of `conv` (what a turn that wrote them would have tracked).
async fn rows(pool: &PgPool, conv: ConversationId) -> Vec<i64> {
    load_context(pool, conv)
        .await
        .unwrap()
        .messages
        .iter()
        .filter(|m| m.role == Role::Assistant)
        .map(|m| m.id)
        .collect()
}

async fn seeded(
    pool: &PgPool,
    alice: PrincipalId,
    name: &str,
    rows: &[(&str, Value)],
) -> ConversationId {
    let conv = turn_ctx(pool, alice, CHAN, name).await.conversation;
    for (role, content) in rows {
        append_message(pool, conv, role, content, None)
            .await
            .unwrap();
    }
    conv
}

#[tokio::test]
async fn reconcile_closes_exactly_the_unanswered_tool_uses_in_order_and_is_idempotent() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, _ctx) = setup(&pool, "unused").await;
    let synthetic = |id: &str| {
        (
            id.to_string(),
            TOOL_CALL_INTERRUPTED_MESSAGE.to_string(),
            true,
        )
    };

    // (a) no assistant row yet (the body died before the assistant row): nothing to do.
    let a = seeded(&pool, alice, "case-a", &[("user", json!("hi"))]).await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, a, &rows(&pool, a).await)
            .await
            .unwrap(),
        0
    );

    // (b) an assistant row with text only.
    let b = seeded(
        &pool,
        alice,
        "case-b",
        &[
            ("user", json!("hi")),
            ("assistant", json!([{"type": "text", "text": "ok"}])),
        ],
    )
    .await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, b, &rows(&pool, b).await)
            .await
            .unwrap(),
        0
    );

    // (c) three tool_uses, the first already answered (partially persisted results).
    let c = seeded(
        &pool,
        alice,
        "case-c",
        &[
            ("user", json!("go")),
            ("assistant", assistant(&["c1", "c2", "c3"])),
            ("tool", tool_row("c1", "real")),
        ],
    )
    .await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, c, &rows(&pool, c).await)
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        tool_results(&pool, c).await,
        vec![
            ("c1".to_string(), "real".to_string(), false),
            synthetic("c2"),
            synthetic("c3"),
        ],
        "c1 keeps its real result; c2, c3 get synthetic ones in tool_use order"
    );
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, c, &rows(&pool, c).await)
            .await
            .unwrap(),
        0,
        "a second pass adds nothing"
    );

    // (d) everything answered.
    let d = seeded(
        &pool,
        alice,
        "case-d",
        &[
            ("assistant", assistant(&["d1"])),
            ("tool", tool_row("d1", "real")),
        ],
    )
    .await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, d, &rows(&pool, d).await)
            .await
            .unwrap(),
        0
    );

    // (e) none answered.
    let e = seeded(
        &pool,
        alice,
        "case-e",
        &[("assistant", assistant(&["e1", "e2", "e3"]))],
    )
    .await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, e, &rows(&pool, e).await)
            .await
            .unwrap(),
        3
    );
    assert_eq!(tool_results(&pool, e).await.len(), 3);

    // After reconcile EVERY assistant tool_use of the loaded history is paired with a tool_result
    // (the property the Anthropic API needs), for each case that had tool_uses.
    for (conv, ids) in [
        (c, vec!["c1", "c2", "c3"]),
        (d, vec!["d1"]),
        (e, vec!["e1", "e2", "e3"]),
    ] {
        let answered: Vec<String> = tool_results(&pool, conv)
            .await
            .into_iter()
            .map(|r| r.0)
            .collect();
        for id in ids {
            assert!(answered.iter().any(|a| a == id), "{id} must be paired");
        }
    }

    // Scoped to the turn's OWN rows: a foreign assistant row with an unanswered tool_use (another
    // turn on the same conversation) is never touched, while the same row IS closed when owned.
    let f = seeded(&pool, alice, "case-f", &[("assistant", assistant(&["f1"]))]).await;
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, f, &[]).await.unwrap(),
        0,
        "not this turn's row: untouched"
    );
    assert!(tool_results(&pool, f).await.is_empty());
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, f, &rows(&pool, f).await)
            .await
            .unwrap(),
        1,
        "positive control: the same row, owned, is closed"
    );
    // A real result for an id never gets a second (synthetic) one, even if reconcile is handed the row again.
    assert_eq!(
        reconcile_unanswered_tool_uses(&pool, f, &rows(&pool, f).await)
            .await
            .unwrap(),
        0
    );

    // A failed READ is an error, never `Ok(0)` (a failed measurement must not look like "nothing to do").
    let c_rows = rows(&pool, c).await;
    pool.close().await;
    assert!(
        reconcile_unanswered_tool_uses(&pool, c, &c_rows)
            .await
            .is_err(),
        "a closed pool must surface as Err"
    );
}

// ---------- ordering: reconcile before End, on_turn_post after it, cancel-vs-completion ----------

/// Records what the history looked like AT the moment the End went out.
struct SnapshotSink {
    inner: Arc<RecordingSink>,
    pool: PgPool,
    conversation: ConversationId,
    at_end: std::sync::Mutex<Option<Vec<(String, String, bool)>>>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::turn::OutboundSink for SnapshotSink {
    fn bind_turn(&self, t: &str, i: &str) {
        self.inner.bind_turn(t, i)
    }
    async fn send_start(&self, t: &str, c: &str) -> anyhow::Result<()> {
        self.inner.send_start(t, c).await
    }
    async fn send_chunk(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.inner.send_chunk(t, d).await
    }
    async fn send_end(
        &self,
        t: &str,
        text: &str,
        error: Option<String>,
        rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.inner.send_end(t, text, error, rich).await
    }
    async fn send_end_coded(
        &self,
        t: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        *self.at_end.lock().unwrap() = Some(tool_results(&self.pool, self.conversation).await);
        self.inner.send_end_coded(t, code, message).await
    }
    async fn send_end_coded_with_failures(
        &self,
        t: &str,
        code: &str,
        message: &str,
        tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        *self.at_end.lock().unwrap() = Some(tool_results(&self.pool, self.conversation).await);
        self.inner.send_end_coded_with_failures(t, code, message, tool_failures).await
    }
}

#[tokio::test]
async fn the_history_is_already_closed_when_the_cancelled_end_goes_out() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-1").await;
    let recording = Arc::new(RecordingSink::default());
    let sink = Arc::new(SnapshotSink {
        inner: recording.clone(),
        pool: pool.clone(),
        conversation: ctx.conversation,
        at_end: Default::default(),
    });
    let started = Arc::new(Notify::new());
    let mut deps = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "slow_job", json!({})),
            done(),
        ])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(BlockingJobs {
        started: started.clone(),
        dropped: Default::default(),
    });
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });
    tokio::time::timeout(HANG_GUARD, started.notified())
        .await
        .expect("tool never started");
    assert!(
        deps.turn_control
            .cancel_for_owner(
                &SlotKey::new(CHAN, "conv-1"),
                &owner(alice),
                Canceller::Principal(alice)
            )
            .running
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();
    assert_eq!(
        recording.ends().len(),
        1,
        "positive control: the End was sent"
    );
    assert_eq!(
        sink.at_end
            .lock()
            .unwrap()
            .clone()
            .expect("the coded End snapshot"),
        vec![(
            "c1".to_string(),
            TOOL_CALL_INTERRUPTED_MESSAGE.to_string(),
            true
        )],
        "the synthetic result existed BEFORE the End went out"
    );
}

/// An `on_turn_post` hook capability that records how many Ends had been sent when it ran.
struct HookProbe {
    sink: Arc<RecordingSink>,
    post_saw_ends: std::sync::Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::CapabilityClient for HookProbe {
    async fn list_tools(
        &self,
        _e: &str,
        _t: &str,
    ) -> anyhow::Result<Vec<kubeclaw_coordinator::McpTool>> {
        Ok(vec![])
    }
    async fn call_tool(
        &self,
        _e: &str,
        _t: &str,
        tool: &str,
        _a: Value,
        _d: Option<&str>,
        _c: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<kubeclaw_coordinator::CallResult> {
        if tool == "kubeclaw/on_turn_post" {
            self.post_saw_ends
                .lock()
                .unwrap()
                .push(self.sink.ends().len());
        }
        Ok(kubeclaw_coordinator::CallResult {
            content: json!([{"type": "text", "text": "r"}]),
            is_error: false, structured_content: None,
        })
    }
}

async fn hook_setup(pool: &PgPool, conversation: &str) -> (PrincipalId, TurnContext) {
    let (alice, ctx) = setup(pool, conversation).await;
    common::seed_capability(
        pool,
        "hooky",
        "http://hooky:8080/mcp",
        &["kubeclaw/on_turn_post"],
    )
    .await;
    grant_both(pool, &alice, CHAN, "capability:hooky").await;
    (alice, ctx)
}

#[tokio::test]
async fn on_turn_post_runs_once_after_a_cancel_end_and_after_a_deadline_end() {
    // --- cancel ---
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = hook_setup(&pool, "conv-1").await;
    let sink = Arc::new(RecordingSink::default());
    let probe = Arc::new(HookProbe {
        sink: sink.clone(),
        post_saw_ends: Default::default(),
    });
    let started = Arc::new(Notify::new());
    let mut deps = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "slow_job", json!({})),
            done(),
        ])),
        probe.clone(),
        sink.clone(),
    );
    deps.jobs = Arc::new(BlockingJobs {
        started: started.clone(),
        dropped: Default::default(),
    });
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });
    tokio::time::timeout(HANG_GUARD, started.notified())
        .await
        .expect("tool never started");
    assert!(
        deps.turn_control
            .cancel_for_owner(
                &SlotKey::new(CHAN, "conv-1"),
                &owner(alice),
                Canceller::Principal(alice)
            )
            .running
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();
    assert_eq!(sink.ends()[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    assert_eq!(
        *probe.post_saw_ends.lock().unwrap(),
        vec![1],
        "on_turn_post ran exactly once, and the cancel End had already been sent"
    );

    // --- deadline ---
    let (pool, _g2) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = hook_setup(&pool, "conv-slow").await;
    let sink = Arc::new(RecordingSink::default());
    let probe = Arc::new(HookProbe {
        sink: sink.clone(),
        post_saw_ends: Default::default(),
    });
    let (llm, _started, _never) = gated();
    let mut deps = rich_deps(pool.clone(), llm, probe.clone(), sink.clone());
    deps.turn_control = Arc::new(TurnControl::new(Duration::from_millis(300)));
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    tokio::time::timeout(HANG_GUARD, run_turn(&deps, ctx, Some("go".into()), vec![]))
        .await
        .expect("the deadline must fire on its own")
        .unwrap();
    drop(guard);
    assert_eq!(sink.ends()[0].code.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert_eq!(*probe.post_saw_ends.lock().unwrap(), vec![1]);
}

/// An LLM whose (only) completion records a cancel of its own turn immediately before
/// returning a normal `done` reply: the cancel is recorded, the body then FINISHES.
struct CancelThenFinish {
    inner: FakeLlm,
    control: Arc<TurnControl>,
    cancel: Option<(SlotKey, PrincipalId)>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for CancelThenFinish {
    async fn complete(
        &self,
        req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        if let Some((key, who)) = &self.cancel {
            assert!(
                self.control
                    .cancel_for_owner(key, &owner(*who), Canceller::Principal(*who))
                    .running
            );
            // Hand control back before returning, so the turn's race sees the recorded cancel while the body is still awaiting the model.
            // Without this the body goes on to its first database write within the same poll, and the cancel then drops that write in
            // flight: the statement may still commit on the server (an assistant row appears), and a dropped `BEGIN` leaves the pooled
            // connection inside an open transaction that swallows later writes, the cancel's audit row among them.
            tokio::task::yield_now().await;
        }
        self.inner.complete(req).await
    }
}

#[tokio::test]
async fn a_cancel_recorded_while_the_body_finishes_still_ends_cancelled_and_without_one_it_ends_done(
) {
    for cancel in [false, true] {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let (alice, ctx) = setup(&pool, "conv-1").await;
        let turn_id = ctx.turn_id.0.clone();
        let conversation = ctx.conversation;
        let sink = Arc::new(RecordingSink::default());
        let control = Arc::new(TurnControl::new(Duration::from_secs(3600)));
        let llm = Arc::new(CancelThenFinish {
            inner: FakeLlm::scripted(vec![done()]),
            control: control.clone(),
            cancel: cancel.then(|| (SlotKey::new(CHAN, "conv-1"), alice)),
        });
        let mut deps = rich_deps(
            pool.clone(),
            llm,
            Arc::new(FakeCapability::new(vec![], HashMap::new())),
            sink.clone(),
        );
        deps.turn_control = control;
        let deps = Arc::new(deps);
        let guard = admit(&deps, &ctx, alice);
        run_turn(&deps, ctx, Some("go".into()), vec![])
            .await
            .unwrap();
        drop(guard);
        let ends = sink.ends();
        assert_eq!(ends.len(), 1, "cancel={cancel}");
        let audit: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM authz_audit WHERE resource = $1")
            .bind(format!("turn:{turn_id}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        if cancel {
            assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
            // R7: the canceller was told "cancelled", so the End is the fixed cancelled text with
            // NO reply body. Here the cancel is recorded inside the LLM call, so the body is
            // dropped at its first database await, before it persists any assistant row: history
            // keeps only the user message and no synthetic rows are written (nothing is unanswered).
            assert_eq!(ends[0].error.as_deref(), Some(TURN_CANCELLED_MESSAGE));
            assert!(
                ends[0].text.is_empty(),
                "no reply text rides a cancelled End"
            );
            let roles: Vec<Role> = load_context(&pool, conversation)
                .await
                .unwrap()
                .messages
                .iter()
                .map(|m| m.role)
                .collect();
            assert_eq!(
                roles,
                vec![Role::User],
                "a body cancelled before it persisted a reply leaves only the user message"
            );
            assert!(tool_results(&pool, conversation).await.is_empty());
            assert_eq!(audit, 1, "the recorded cancel is audited");
        } else {
            assert!(
                ends[0].code.is_none() && ends[0].text == "done",
                "positive control"
            );
            assert_eq!(audit, 0);
        }
    }
}

/// A tool Job that panics: the turn body dies after the assistant `tool_use` was persisted.
struct PanickingJobs;

#[async_trait::async_trait]
impl JobRunner for PanickingJobs {
    async fn run(
        &self,
        _tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        panic!("synthetic tool panic");
    }
}

// G5a final fix C: a body PANIC (not a cancel) after a tool_use was persisted must not wedge the
// conversation: `run_turn` reconciles the turn's own rows on the unwind path, then lets the panic
// continue to the channel's recovery handler.
#[tokio::test]
async fn a_panicking_tool_after_a_persisted_tool_use_leaves_a_paired_history() {
    use futures::FutureExt;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-panic").await;
    let conversation = ctx.conversation;
    let mut deps = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "slow_job", json!({})),
            done(),
        ])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = Arc::new(PanickingJobs);
    let deps = Arc::new(deps);
    let _slot = admit(&deps, &ctx, alice);
    let outcome = std::panic::AssertUnwindSafe(run_turn(&deps, ctx, Some("go".into()), vec![]))
        .catch_unwind()
        .await;
    assert!(
        outcome.is_err(),
        "the panic still propagates to the channel's recovery handler"
    );

    assert_eq!(
        tool_results(&pool, conversation).await,
        vec![(
            "c1".to_string(),
            TOOL_CALL_INTERRUPTED_MESSAGE.to_string(),
            true
        )],
        "the orphan tool_use was closed on the panic path"
    );
    // The wedge control: the next turn's prompt carries the pair.
    let llm2 = Arc::new(FakeLlm::scripted(vec![done()]));
    let sink2 = Arc::new(RecordingSink::default());
    let deps2 = rich_deps(
        pool.clone(),
        llm2.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink2.clone(),
    );
    let ctx2 = turn_ctx(&pool, alice, CHAN, "conv-panic").await;
    run_turn(&deps2, ctx2, Some("again".into()), vec![])
        .await
        .unwrap();
    assert_eq!(
        result_text(&llm2.requests()[0], "c1"),
        TOOL_CALL_INTERRUPTED_MESSAGE
    );
}

// G5a final fix D: an assistant INSERT dropped in flight can commit AFTER the cleanup read, so it
// is in no turn's trail and nothing reconciled it. The next turn must still not be wedged: at its
// start, any unanswered tool_use in the loaded history (its owner is dead, the slot guarantees no
// other turn is running) is closed, persisted, before the prompt is built.
#[tokio::test]
async fn an_orphan_tool_use_in_no_trail_is_closed_when_the_next_turn_starts() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    let conv = seeded(
        &pool,
        alice,
        "conv-orphan",
        &[
            ("user", json!("earlier")),
            ("assistant", assistant(&["c1", "c2"])),
            ("tool", tool_row("c1", "real result")),
        ],
    )
    .await;
    let llm = Arc::new(FakeLlm::scripted(vec![done()]));
    let sink = Arc::new(RecordingSink::default());
    let deps = rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    let ctx = turn_ctx(&pool, alice, CHAN, "conv-orphan").await;
    assert_eq!(ctx.conversation, conv);
    run_turn(&deps, ctx, Some("next".into()), vec![])
        .await
        .unwrap();
    assert_eq!(sink.last_end().text, "done");
    let req = &llm.requests()[0];
    assert_eq!(
        result_text(req, "c1"),
        "real result",
        "a real result is untouched"
    );
    assert_eq!(
        result_text(req, "c2"),
        TOOL_CALL_INTERRUPTED_MESSAGE,
        "the orphan is paired in the prompt"
    );
    assert_eq!(
        tool_results(&pool, conv).await.len(),
        2,
        "exactly one synthetic row was persisted (idempotent heal)"
    );
}

/// The first tool call completes with a real result; the SECOND blocks forever (announcing itself).
struct FirstOkThenBlock {
    calls: std::sync::atomic::AtomicUsize,
    second_started: Arc<Notify>,
}

#[async_trait::async_trait]
impl JobRunner for FirstOkThenBlock {
    async fn run(
        &self,
        _tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Ok(JobResult::Ok(
                json!({"content": [{"type": "text", "text": "real one"}], "isError": false}),
            ));
        }
        self.second_started.notify_one();
        std::future::pending().await
    }
}

// The trail must record EVERY assistant row the turn wrote (G5a task 3 review): with two tool
// iterations the cancel lands in the second; only its unanswered tool_use gets a synthetic result,
// and the first iteration's real result is untouched.
#[tokio::test]
async fn a_cancel_in_the_second_tool_iteration_closes_only_the_second_and_keeps_the_first() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (alice, ctx) = setup(&pool, "conv-two").await;
    let conversation = ctx.conversation;
    let second_started = Arc::new(Notify::new());
    let mut deps = rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "slow_job", json!({})),
            tool_call("c2", "slow_job", json!({})),
            done(),
        ])),
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        Arc::new(RecordingSink::default()),
    );
    deps.jobs = Arc::new(FirstOkThenBlock {
        calls: Default::default(),
        second_started: second_started.clone(),
    });
    let deps = Arc::new(deps);
    let guard = admit(&deps, &ctx, alice);
    let d = deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), vec![]).await
    });
    tokio::time::timeout(HANG_GUARD, second_started.notified())
        .await
        .expect("the second tool never started");
    assert_eq!(
        deps.turn_control.cancel_for_owner(
            &SlotKey::new(CHAN, "conv-two"),
            &owner(alice),
            Canceller::Principal(alice)
        ),
        CancelReport {
            running: true,
            queued: 0
        }
    );
    tokio::time::timeout(HANG_GUARD, run)
        .await
        .expect("hang guard")
        .unwrap()
        .unwrap();
    let results = tool_results(&pool, conversation).await;
    assert_eq!(
        results.len(),
        2,
        "one real and one synthetic result: {results:?}"
    );
    assert_eq!(results[0].0, "c1");
    assert!(
        !results[0].2,
        "the first iteration's real result is not an error"
    );
    assert_ne!(results[0].1, TOOL_CALL_INTERRUPTED_MESSAGE);
    assert_eq!(
        results[1],
        (
            "c2".to_string(),
            TOOL_CALL_INTERRUPTED_MESSAGE.to_string(),
            true
        )
    );
}
