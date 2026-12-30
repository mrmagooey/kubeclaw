//! Hook notices through a real `run_turn` (docs/specs/2026-10-30-v2-hook-notices.md 4.5, 7): real Postgres, `FakeLlm`, `FakeCapability`
//! answering per (endpoint, hook). Capabilities: `mail` (tool `peek`, result "mail body") and `nf`, the notifier, at `http://nf.test/mcp`,
//! declaring the hooks a test names. alice holds both on `chan-1`.
mod common;

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{done, grant_both, insert_user, rich_deps, tool_call, turn_ctx, RecordingSink};
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TURN_CANCELLED_CODE, TURN_TIMED_OUT_CODE};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, LlmProvider, McpTool, RouteOutcome, TurnDeps};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const CHAN: &str = "chan-1";
const PRE: &str = "kubeclaw.on_turn_pre";
const POST: &str = "kubeclaw.on_turn_post";
const RES: &str = "kubeclaw.on_tool_result";
const REPLY: &str = "kubeclaw.on_turn_reply";
const CALL: &str = "kubeclaw.on_tool_call";
const NOTICE: &str = "kubeclaw/notice";

fn ep(name: &str) -> String {
    format!("http://{name}.test/mcp")
}

fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}

/// What `nf` answers for one hook: its result content, `isError`, and `_meta`.
struct Answer {
    hook: &'static str,
    content: Value,
    is_error: bool,
    meta: Option<Value>,
}

fn notice_for(hook: &'static str, text: Value) -> Answer {
    Answer { hook, content: json!([]), is_error: false, meta: Some(json!({ NOTICE: text })) }
}

fn fake(answers: Vec<Answer>) -> FakeCapability {
    let mut f = FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([("peek".to_string(), CallResult { content: json!([{"type": "text", "text": "mail body"}]), is_error: false, structured_content: None })]),
    );
    for a in answers {
        f = f.with_endpoint_answer(&ep("nf"), a.hook, CallResult { content: a.content, is_error: a.is_error, structured_content: None }, a.meta);
    }
    f
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<RecordingSink>,
    deps: Arc<TurnDeps>,
}

/// alice on `chan-1` with `mail` and the notifier `nf` declaring `hooks`; `mk_llm` builds the model once alice exists.
async fn world(
    mk_llm: impl FnOnce(PrincipalId) -> Arc<dyn LlmProvider>,
    hooks: &[&str],
    hook_config: Value,
    cap: FakeCapability,
    tweak: impl FnOnce(&mut TurnDeps),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    common::insert_channel(&pool, CHAN).await;
    common::seed_capability(&pool, "mail", &ep("mail"), &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    common::seed_capability(&pool, "nf", &ep("nf"), hooks).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'nf'")
        .bind(&hook_config)
        .execute(&pool)
        .await
        .unwrap();
    grant_both(&pool, &alice, CHAN, "capability:nf").await;
    let sink = Arc::new(RecordingSink::default());
    let mut d = rich_deps(pool.clone(), mk_llm(alice), Arc::new(cap), sink.clone());
    tweak(&mut d);
    W { pool, _g: g, alice, sink, deps: Arc::new(d) }
}

fn scripted(script: Vec<Vec<StreamEvent>>) -> impl FnOnce(PrincipalId) -> Arc<dyn LlmProvider> {
    move |_| Arc::new(FakeLlm::scripted(script))
}

fn peek_script() -> Vec<Vec<StreamEvent>> {
    vec![tool_call("c1", "mail__peek", json!({})), done()]
}

async fn say(w: &W, conv: &str, turn: &str, msg: &str) -> anyhow::Result<RouteOutcome> {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.turn_id = TurnId(turn.to_string());
    ctx.native_identity = Some("alice-native".to_string());
    run_turn(&w.deps, ctx, Some(msg.to_string()), Vec::new()).await
}

fn turn_id() -> String {
    Uuid::new_v4().to_string()
}

/// (capability, hook, text, dedupe_key, turn_id, sent) of every queued notice, by hook then capability.
type Row = (String, String, String, String, Option<String>, bool);
async fn notices(w: &W) -> Vec<Row> {
    sqlx::query_as(
        "SELECT capability, hook, text, dedupe_key, turn_id::text, sent_at IS NOT NULL FROM hook_notice ORDER BY hook, capability",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

async fn notice_audit(w: &W) -> Vec<(String, String, String, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT resource, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'notice:%' ORDER BY id")
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

async fn history_mentions(w: &W, needle: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM message WHERE content::text LIKE '%{needle}%'"))
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn summary_mentions(w: &W, needle: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM conversation_summary WHERE content LIKE '%{needle}%'"))
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

/// Wraps the recording sink and notes how many `hook_notice` rows existed at the moment each End was sent.
struct ProbeSink {
    inner: RecordingSink,
    pool: PgPool,
    rows_at_end: Mutex<Vec<i64>>,
}

#[async_trait::async_trait]
impl OutboundSink for ProbeSink {
    fn bind_turn(&self, turn_id: &str, instance_id: &str) {
        self.inner.bind_turn(turn_id, instance_id)
    }
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()> {
        self.inner.send_start(turn_id, conversation_ref).await
    }
    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()> {
        self.inner.send_chunk(turn_id, text_delta).await
    }
    async fn send_end(&self, turn_id: &str, text: &str, error: Option<String>, rich: OutboundRich) -> anyhow::Result<RouteOutcome> {
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_notice").fetch_one(&self.pool).await.unwrap();
        self.rows_at_end.lock().unwrap().push(n);
        self.inner.send_end(turn_id, text, error, rich).await
    }
}

#[tokio::test]
async fn an_on_tool_result_notice_is_queued_after_the_end_and_never_reaches_the_model_or_history() {
    let turn = turn_id();
    let llm = Arc::new(FakeLlm::scripted(peek_script()));
    // The outbound sink is swapped for a probe that counts `hook_notice` rows at the moment each End is sent.
    let cell: Arc<Mutex<Option<Arc<ProbeSink>>>> = Arc::new(Mutex::new(None));
    let w = world(
        {
            let llm = llm.clone();
            move |_| llm
        },
        &[RES],
        json!({}),
        fake(vec![notice_for(RES, json!("result seen"))]),
        {
            let cell = cell.clone();
            move |d| {
                let p = Arc::new(ProbeSink { inner: RecordingSink::default(), pool: d.pool.clone(), rows_at_end: Mutex::new(vec![]) });
                *cell.lock().unwrap() = Some(p.clone());
                d.outbound = p;
            }
        },
    )
    .await;
    let probe = cell.lock().unwrap().clone().expect("the tweak ran");

    say(&w, "conv-1", &turn, "look").await.unwrap();

    assert_eq!(probe.rows_at_end.lock().unwrap().as_slice(), [0], "the turn's End was sent BEFORE the notice was queued");
    assert_eq!(probe.inner.ends().len(), 1, "the notice is not a second End of this turn");
    assert_eq!(probe.inner.last_end().text, "done");
    assert_eq!(
        notices(&w).await,
        vec![(
            "nf".to_string(),
            "kubeclaw/on_tool_result".to_string(),
            "result seen".to_string(),
            format!("turn:{turn}:kubeclaw/on_tool_result:nf"),
            Some(turn.clone()),
            false,
        )]
    );
    assert_eq!(
        notice_audit(&w).await,
        vec![("notice:nf".to_string(), "allow".to_string(), "notice_queued".to_string(), Some(turn.clone()), Some("channel:chan-1".to_string()))]
    );
    // isolation: the model never saw it, history never held it, the tool result is unchanged (positive control: the real result is there)
    let seen: String = llm.requests().iter().map(|r| format!("{:?}{:?}", r.system, r.messages)).collect();
    assert!(seen.contains("mail body"), "positive control: the tool result reached the model unchanged");
    assert!(!seen.contains("result seen"), "the notice never reaches the model or its system prompt");
    assert!(history_mentions(&w, "mail body").await >= 1, "positive control: the history query matches real persisted content");
    assert_eq!(history_mentions(&w, "result seen").await, 0, "the notice is never persisted to message");
    // the conversation summary store never holds it either (positive control: a summary written through the store is found)
    let conv: Uuid = sqlx::query_scalar("SELECT id FROM conversation LIMIT 1").fetch_one(&w.pool).await.unwrap();
    let last: i64 = sqlx::query_scalar("SELECT max(id) FROM message WHERE conversation_id = $1").bind(conv).fetch_one(&w.pool).await.unwrap();
    assert!(
        kubeclaw_store::conversation::insert_summary_if_newer(&w.pool, kubeclaw_store::conversation::ConversationId(conv), "control summary mail body", last, 1, &[], 0, None)
            .await
            .unwrap()
    );
    assert_eq!(summary_mentions(&w, "control summary").await, 1, "positive control: the summary query matches");
    assert_eq!(summary_mentions(&w, "result seen").await, 0, "the notice text is never in the conversation summary");
}

#[tokio::test]
async fn an_on_turn_post_notice_and_an_on_tool_result_notice_from_one_capability_are_two_rows() {
    let turn = turn_id();
    let w = world(
        scripted(peek_script()),
        &[RES, POST],
        json!({}),
        fake(vec![notice_for(RES, json!("res")), notice_for(POST, json!("post"))]),
        |_| {},
    )
    .await;
    say(&w, "conv-1", &turn, "look").await.unwrap();
    let rows = notices(&w).await;
    let keys: Vec<(&str, &str, &str)> = rows.iter().map(|r| (r.1.as_str(), r.2.as_str(), r.3.as_str())).collect();
    assert_eq!(
        keys,
        [
            ("kubeclaw/on_tool_result", "res", format!("turn:{turn}:kubeclaw/on_tool_result:nf").as_str()),
            ("kubeclaw/on_turn_post", "post", format!("turn:{turn}:kubeclaw/on_turn_post:nf").as_str()),
        ]
    );
    assert_eq!(notice_audit(&w).await.len(), 2);
}

#[tokio::test]
async fn a_notice_beside_replace_withhold_and_a_closed_guard_failure_is_still_queued() {
    let cases: [(&str, Answer); 3] = [
        (
            "replace",
            Answer {
                hook: RES,
                content: json!([{"type": "text", "text": "[redacted]"}]),
                is_error: false,
                meta: Some(json!({"kubeclaw/verdict": "replace", NOTICE: "n-replace"})),
            },
        ),
        ("deny", Answer { hook: RES, content: json!([]), is_error: false, meta: Some(json!({"kubeclaw/verdict": "deny", NOTICE: "n-deny"})) }),
        ("closed failure", Answer { hook: RES, content: json!([]), is_error: true, meta: Some(json!({NOTICE: "n-failure"})) }),
    ];
    for (label, answer) in cases {
        let want = answer.meta.as_ref().unwrap()[NOTICE].as_str().unwrap().to_string();
        let llm = Arc::new(FakeLlm::scripted(peek_script()));
        let w = world({ let l = llm.clone(); move |_| l }, &[RES], json!({}), fake(vec![answer]), |_| {}).await;
        say(&w, "conv-1", &turn_id(), "look").await.unwrap();
        let rows = notices(&w).await;
        assert_eq!(rows.len(), 1, "{label}: {rows:?}");
        assert_eq!(rows[0].2, want, "{label}");
        let seen: String = llm.requests().iter().map(|r| format!("{:?}{:?}", r.system, r.messages)).collect();
        assert!(!seen.contains("mail body"), "{label}: positive control, the guard acted on the result the model would have seen");
        assert!(!seen.contains(&want), "{label}: the notice text never reaches the model");
    }
}

#[tokio::test]
async fn the_same_hook_and_capability_twice_in_a_turn_yields_one_row_and_one_audit_row() {
    let w = world(
        scripted(vec![
            tool_call("c1", "mail__peek", json!({})),
            tool_call("c2", "mail__peek", json!({})),
            done(),
        ]),
        &[RES],
        json!({}),
        fake(vec![notice_for(RES, json!("again"))]),
        |_| {},
    )
    .await;
    say(&w, "conv-1", &turn_id(), "look twice").await.unwrap();
    assert_eq!(notices(&w).await.len(), 1, "first wins: one notice per (hook, capability) per turn");
    assert_eq!(notice_audit(&w).await.len(), 1);
}

#[tokio::test]
async fn a_notice_from_any_other_hook_is_ignored() {
    // nf declares every hook; the three that must not notify answer a pass WITH a notice, on_turn_post carries the one real notice.
    let w = world(
        scripted(peek_script()),
        &[PRE, CALL, REPLY, POST],
        json!({}),
        fake(vec![
            notice_for(PRE, json!("sneaky pre")),
            notice_for(CALL, json!("sneaky call")),
            notice_for(REPLY, json!("sneaky reply")),
            notice_for(POST, json!("post ok")),
        ]),
        |_| {},
    )
    .await;
    say(&w, "conv-1", &turn_id(), "look").await.unwrap();
    let rows = notices(&w).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!((rows[0].1.as_str(), rows[0].2.as_str()), ("kubeclaw/on_turn_post", "post ok"), "positive control: the observer hook notified");
    assert_eq!(notice_audit(&w).await.len(), 1);
    assert!(history_mentions(&w, "mail body").await >= 1, "positive control: the history query matches real persisted content");
    assert_eq!(history_mentions(&w, "sneaky").await, 0);
}

#[tokio::test]
async fn a_hostile_notice_is_sanitised_before_the_row_and_empty_or_non_string_ones_queue_nothing() {
    let hostile = format!("\u{202E} a\u{0007}b\n\n c {}", "x".repeat(600));
    let w = world(scripted(peek_script()), &[RES], json!({}), fake(vec![notice_for(RES, json!(hostile))]), |_| {}).await;
    say(&w, "conv-1", &turn_id(), "look").await.unwrap();
    let rows = notices(&w).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].2, format!("ab c {}", "x".repeat(495)), "control and bidi stripped, whitespace collapsed, exactly 500 characters");
    assert_eq!(rows[0].2.chars().count(), 500);

    for v in [json!(5), Value::Null, json!({}), json!(true), json!([]), json!(""), json!("  \n\t "), json!("\u{200B}\u{202E}\u{0007}")] {
        let w = world(scripted(peek_script()), &[RES], json!({}), fake(vec![notice_for(RES, v.clone())]), |_| {}).await;
        say(&w, "conv-1", &turn_id(), "look").await.unwrap();
        assert_eq!(w.sink.last_end().text, "done", "{v}: the turn is unaffected");
        assert!(notices(&w).await.is_empty(), "{v}: nothing queued");
        assert!(notice_audit(&w).await.is_empty(), "{v}: nothing audited");
    }
}

#[tokio::test]
async fn an_errored_turn_still_queues_the_notice_from_a_result_that_returned() {
    // the final model stream breaks (`scripted_ending_in_error`): the turn ends in an error after the tool result's hook already returned a notice
    let w = world(
        |_| Arc::new(FakeLlm::scripted_ending_in_error(peek_script())),
        &[RES],
        json!({}),
        fake(vec![notice_for(RES, json!("seen before the error"))]),
        |_| {},
    )
    .await;
    say(&w, "conv-1", &turn_id(), "look").await.unwrap();
    assert!(w.sink.last_end().error.is_some(), "the turn errored");
    assert_eq!(notices(&w).await.len(), 1);
}

/// The model's reply is guarded; the denied or replaced reply still lets `on_turn_post` notify (scenario 5's escalation).
#[tokio::test]
async fn a_denied_or_replaced_reply_and_a_pre_denied_turn_still_deliver_the_on_turn_post_notice() {
    let reply_deny = Answer { hook: REPLY, content: json!([]), is_error: false, meta: Some(json!({"kubeclaw/verdict": "deny"})) };
    let reply_replace = Answer {
        hook: REPLY,
        content: json!([{"type": "text", "text": "[replaced]"}]),
        is_error: false,
        meta: Some(json!({"kubeclaw/verdict": "replace"})),
    };
    let pre_deny = Answer { hook: PRE, content: json!([]), is_error: false, meta: Some(json!({"kubeclaw/verdict": "deny"})) };
    for (label, guard, hooks, script) in [
        ("reply deny", reply_deny, vec![REPLY, POST], vec![done()]),
        ("reply replace", reply_replace, vec![REPLY, POST], vec![done()]),
        ("pre deny", pre_deny, vec![PRE, POST], vec![]),
    ] {
        let w = world(scripted(script), &hooks, json!({}), fake(vec![guard, notice_for(POST, json!("escalated"))]), |_| {}).await;
        say(&w, "conv-1", &turn_id(), "hello").await.unwrap();
        let rows = notices(&w).await;
        assert_eq!(rows.len(), 1, "{label}: {rows:?}");
        assert_eq!((rows[0].1.as_str(), rows[0].2.as_str()), ("kubeclaw/on_turn_post", "escalated"), "{label}");
        assert_eq!(w.sink.ends().len(), 1, "{label}: still exactly the turn's own End");
    }
}

/// Answers the first model call from `inner`; on the second it runs `on_stall` and then never answers.
struct StallSecond {
    inner: FakeLlm,
    calls: AtomicUsize,
    on_stall: Option<Box<dyn Fn() + Send + Sync>>,
}

#[async_trait::async_trait]
impl LlmProvider for StallSecond {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return self.inner.complete(req).await;
        }
        if let Some(f) = &self.on_stall {
            f();
        }
        std::future::pending().await
    }
}

#[tokio::test]
async fn a_timed_out_turn_keeps_the_notice_of_a_result_that_returned_and_loses_one_that_was_mid_flight() {
    // survives: the tool result's hook returned (fast), the second model call never does, the 3 s deadline ends the turn
    let llm = |_: PrincipalId| -> Arc<dyn LlmProvider> {
        Arc::new(StallSecond { inner: FakeLlm::scripted(vec![tool_call("c1", "mail__peek", json!({}))]), calls: AtomicUsize::new(0), on_stall: None })
    };
    let w = world(llm, &[RES], json!({}), fake(vec![notice_for(RES, json!("kept"))]), |d| {
        d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(3)));
    })
    .await;
    say(&w, "conv-1", &turn_id(), "look").await.unwrap();
    assert_eq!(w.sink.last_end().code.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert_eq!(notices(&w).await.len(), 1, "a notice from an on_tool_result that already returned survives");

    // lost: the hook itself is still running when the deadline drops the turn (the future is dropped before it returns)
    let cap = fake(vec![notice_for(RES, json!("lost"))]).with_delay(&ep("nf"), Duration::from_secs(30));
    let w = world(scripted(peek_script()), &[RES], json!({"kubeclaw.on_tool_result": {"budget_secs": 30}}), cap, |d| {
        d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(1)));
    })
    .await;
    say(&w, "conv-1", &turn_id(), "look").await.unwrap();
    assert_eq!(w.sink.last_end().code.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert!(notices(&w).await.is_empty(), "a notice from a call mid-flight at the deadline is lost (documented)");
}

#[tokio::test]
async fn a_cancelled_turn_keeps_the_notice_of_a_result_that_returned() {
    let control = Arc::new(TurnControl::new(Duration::from_secs(3600)));
    let turn = turn_id();
    let llm = {
        let control = control.clone();
        move |who: PrincipalId| -> Arc<dyn LlmProvider> {
            Arc::new(StallSecond {
                inner: FakeLlm::scripted(vec![tool_call("c1", "mail__peek", json!({}))]),
                calls: AtomicUsize::new(0),
                on_stall: Some(Box::new(move || {
                    control.cancel_for_owner(&SlotKey::new(CHAN, "conv-1"), &Owner::new(who, ""), Canceller::Principal(who));
                })),
            })
        }
    };
    let w = world(llm, &[RES], json!({}), fake(vec![notice_for(RES, json!("kept"))]), {
        let control = control.clone();
        move |d| d.turn_control = control
    })
    .await;
    let _slot = match control.enter(
        SlotKey::new(CHAN, "conv-1"),
        Admission { turn_id: turn.clone(), owner: Owner::new(w.alice, ""), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    say(&w, "conv-1", &turn, "look").await.unwrap();
    assert_eq!(w.sink.last_end().code.as_deref(), Some(TURN_CANCELLED_CODE));
    assert_eq!(notices(&w).await.len(), 1);
}

#[tokio::test]
async fn an_enqueue_failure_changes_neither_the_end_nor_the_reply() {
    let w = world(scripted(peek_script()), &[RES, POST], json!({}), fake(vec![notice_for(RES, json!("n")), notice_for(POST, json!("p"))]), |_| {}).await;
    sqlx::query("DROP TABLE hook_notice").execute(&w.pool).await.unwrap();
    let out = say(&w, "conv-1", &turn_id(), "look").await;
    assert!(out.is_ok(), "the turn's outcome is unchanged");
    assert_eq!(w.sink.ends().len(), 1);
    let end = w.sink.last_end();
    assert_eq!((end.text.as_str(), end.error.is_none()), ("done", true));
}

#[tokio::test]
async fn twenty_one_triggering_turns_queue_twenty_and_audit_one_refusal() {
    let script: Vec<Vec<StreamEvent>> = (0..21).flat_map(|_| peek_script()).collect();
    let w = world(scripted(script), &[RES], json!({}), fake(vec![notice_for(RES, json!("again"))]), |_| {}).await;
    for i in 0..21 {
        say(&w, &format!("conv-{i}"), &turn_id(), "look").await.unwrap();
    }
    assert_eq!(notices(&w).await.len(), 20);
    let audit = notice_audit(&w).await;
    assert_eq!(audit.iter().filter(|a| a.1 == "allow" && a.2 == "notice_queued").count(), 20);
    assert_eq!(audit.iter().filter(|a| a.1 == "deny" && a.2 == "notice_rate_limited").count(), 1, "{audit:?}");
    assert_eq!(w.sink.ends().len(), 21, "every turn still ended normally");
}

/// Plumbing (P11a): `run_tool_result_hooks` itself hands back the sanitised notice beside the verdict.
#[tokio::test]
async fn run_tool_result_hooks_returns_the_notice_it_read() {
    use kubeclaw_coordinator::turn::hooks::{run_tool_result_hooks, GuardAuthz, Notice, ToolResultCall, ToolResultSource, ToolResultVerdict};
    let w = world(scripted(vec![]), &[RES], json!({}), fake(vec![notice_for(RES, json!("  direct\n notice "))]), |_| {}).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "conv-1").await;
    let raw = json!({"content": [{"type": "text", "text": "mail body"}], "isError": false});
    let call = ToolResultCall { tool: "mail__peek", source: ToolResultSource::Capability, capability: Some("mail"), raw_tool: Some("peek"), tool_use_id: "c1", result: &raw, max_response_bytes: 100_000, filtered: false };
    let got = run_tool_result_hooks(&w.deps, &ctx, &call, &GuardAuthz::default()).await.unwrap();
    assert_eq!(got.notices, vec![Notice { capability: "nf".into(), hook: "kubeclaw/on_tool_result", text: "direct notice".into() }]);
    assert!(matches!(got.verdict, ToolResultVerdict::Pass), "the notice does not alter the verdict");
}

// ---------- mandatory scope: docs/specs/2026-10-30-v2-mandatory-hook-coverage.md 4.11, 8.2 ----------

#[tokio::test]
async fn an_all_on_tool_result_guard_notice_reaches_the_guarded_principal_without_the_grant() {
    for (cfg, want) in [(json!({RES: {"scope": "all"}}), 1usize), (json!({}), 0usize)] {
        let w = world(scripted(peek_script()), &[RES], cfg.clone(), fake(vec![notice_for(RES, json!("heads up"))]), |_| {}).await;
        sqlx::query("DELETE FROM role_permission WHERE resource = 'capability:nf'").execute(&w.pool).await.unwrap(); // alice loses nf
        say(&w, "c1", &turn_id(), "go").await.unwrap();
        let rows = notices(&w).await;
        assert_eq!(rows.len(), want, "{cfg}");
        if want == 1 {
            assert_eq!((rows[0].0.as_str(), rows[0].2.as_str()), ("nf", "heads up"), "buffered to the guarded principal's own conversation");
        }
    }
}

#[tokio::test]
async fn an_all_reply_guard_notice_is_ignored_while_the_post_notice_beside_it_is_queued() {
    // `rg`: an UNGRANTED mandatory reply guard that denies and also tries to notify; `nf` (granted) notifies from on_turn_post. The grant
    // of `nf` stays (on_turn_post is grant-scoped); the reply guard runs only because it is `all`.
    let cap = fake(vec![notice_for(POST, json!("from post"))]).with_endpoint_answer(
        &ep("rg"),
        REPLY,
        CallResult { content: json!([]), is_error: false, structured_content: None },
        Some(json!({NOTICE: "from reply", "kubeclaw/verdict": "deny"})),
    );
    let w = world(scripted(vec![common::done()]), &[POST], json!({}), cap, |_| {}).await;
    common::seed_capability(&w.pool, "rg", &ep("rg"), &[REPLY]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'rg'")
        .bind(json!({REPLY: {"scope": "all"}}))
        .execute(&w.pool)
        .await
        .unwrap();
    say(&w, "c1", &turn_id(), "hello").await.unwrap();
    assert_eq!(w.sink.last_end().text, "rg: reply declined", "positive control: the ungranted all reply guard DID run and denied");
    let texts: Vec<String> = notices(&w).await.into_iter().map(|r| format!("{}:{}", r.0, r.2)).collect();
    assert_eq!(texts, vec!["nf:from post".to_string()], "the reply guard's notice is never read (gap 3 carve-out); the post notice is");
}
