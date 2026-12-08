//! Typed tool failures through a real `run_turn` (docs/specs/2026-10-30-v2-typed-tool-failures.md 4-7): real Postgres,
//! `FakeLlm`, `FakeCapability`, `FakeJobRunner`. Principal `alice` on `chan-1` is granted capability `mail` (tools `peek`, free
//! schema; `strict`, schema `{x: string}` required), registry tools `reg`, `victim` and `slow`, and the builtin `revoker`.

mod common;

use std::collections::HashMap;
use std::sync::Arc;

use common::{done, grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, turn_ctx, EndRecord, RecordingSink};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::health::{system_clock, CapabilityHealth, Observation};
use kubeclaw_coordinator::capability::ErrorClass;
use kubeclaw_coordinator::turn::tools::visible_tool_list_with_health;
use kubeclaw_coordinator::CapabilityClient;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta, ToolError};
use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, FakeJobRunner, McpTool, RouteOutcome, TurnContext, TurnDeps};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::Duration;

use kubeclaw_coordinator::jobs::{JobRunner, ToolInvocation, ToolManifestRow, WorkspaceAttachment};
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::{TURN_CANCELLED_CODE, TURN_TIMED_OUT_CODE};
use kubeclaw_coordinator::{ConnectionRegistry, OutboundSink, RegistryOutboundSink, TurnId};
use kubeclaw_proto::channel::{coordinator_msg::Payload, CoordinatorMsg, Features, OutboundEnd};
use tokio::sync::{mpsc, Notify};

const HANG: Duration = Duration::from_secs(30);

const CHAN: &str = "chan-1";

/// A builtin that revokes the grant on `tool:victim` mid-batch, so the NEXT call to `victim` fails re-authorization.
struct Revoker(PgPool);
#[async_trait::async_trait]
impl BuiltinTool for Revoker {
    fn name(&self) -> &'static str {
        "revoker"
    }
    fn description(&self) -> &'static str {
        "revokes tool:victim"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        sqlx::query("DELETE FROM role_permission WHERE resource = 'tool:victim'").execute(&self.0).await?;
        Ok(json!({"revoked": true}))
    }
}

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: args }
}
fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End { stop_reason: "tool_use".into() });
    v
}
fn peek_tool() -> McpTool {
    McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
}
fn strict_tool() -> McpTool {
    McpTool {
        name: "strict".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["x"], "properties": {"x": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    }
}
fn ok_job() -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": "job-ok"}], "isError": false}))
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<RecordingSink>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
}

async fn world(script: Vec<Vec<StreamEvent>>, cap: FakeCapability, canned: HashMap<String, JobResult>) -> W {
    world_with(script, cap, canned, |_| {}).await
}

async fn world_with(
    script: Vec<Vec<StreamEvent>>,
    cap: FakeCapability,
    canned: HashMap<String, JobResult>,
    tweak: impl FnOnce(&mut TurnDeps),
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    for t in ["reg", "victim", "slow"] {
        insert_tool(&pool, t).await;
    }
    for res in ["tool:reg", "tool:victim", "tool:slow", "tool:revoker"] {
        grant_both(&pool, &alice, CHAN, res).await;
    }
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut d = rich_deps(pool.clone(), llm.clone(), Arc::new(cap), sink.clone());
    d.jobs = Arc::new(FakeJobRunner::new(canned));
    d.builtins = vec![Arc::new(Revoker(pool.clone()))];
    tweak(&mut d);
    W { pool, _g: g, alice, sink, llm, deps: Arc::new(d) }
}

async fn run_conv(w: &W, conv: &str) -> anyhow::Result<RouteOutcome> {
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await
}
async fn run(w: &W) -> anyhow::Result<RouteOutcome> {
    run_conv(w, "c1").await
}

/// `(tool, code)` of every failure entry on an End.
fn pairs(e: &EndRecord) -> Vec<(String, String)> {
    e.rich.tool_failures.iter().map(|f| (f.tool.clone(), f.code.clone())).collect()
}
fn p(tool: &str, code: &str) -> (String, String) {
    (tool.to_string(), code.to_string())
}

#[tokio::test]
async fn five_kinds_of_failed_call_reach_the_end_in_call_order_with_their_codes() {
    let cap = FakeCapability::new(vec![peek_tool(), strict_tool()], HashMap::new());
    cap.set_call_error(Some((ErrorClass::ConnectRefused, None)));
    let canned = HashMap::from([
        ("reg".to_string(), JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() }),
        ("victim".to_string(), ok_job()),
    ]);
    let script = vec![
        batch(vec![
            call("c1", "reg", json!({})),
            call("c2", "mail__peek", json!({})),
            call("c3", "revoker", json!({})),
            call("c4", "victim", json!({})),
            call("c5", "nope__tool", json!({})),
            call("c6", "mail__strict", json!({})),
        ]),
        done(),
    ];
    let w = world(script, cap, canned).await;
    run(&w).await.unwrap();
    let end = w.sink.last_end();
    assert_eq!(end.error, None, "the turn completes");
    assert_eq!(end.text, "done", "the answer text still arrives");
    assert_eq!(
        pairs(&end),
        vec![
            p("reg", "tool_error"),
            p("mail__peek", "capability_unavailable"),
            p("victim", "not_permitted"),
            p("", "invalid_call"),
            p("mail__strict", "invalid_call"),
        ],
        "call order; the model-invented name is blanked; the successful builtin recorded nothing"
    );
    for f in &end.rich.tool_failures {
        let code = kubeclaw_coordinator::turn::failure::FailureCode::ALL.iter().find(|c| c.code() == f.code).expect("a code from the set");
        assert_eq!(f.message, code.message(), "the message is the fixed text of the code");
    }
}

#[tokio::test]
async fn a_capability_4xx_is_capability_error_not_unavailable() {
    // The fake's call error is global, so the Http4xx row has its own turn (five-kind test above uses ConnectRefused).
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    cap.set_call_error(Some((ErrorClass::Http4xx, Some(403))));
    let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
    run(&w).await.unwrap();
    assert_eq!(pairs(&w.sink.last_end()), vec![p("mail__peek", "capability_error")]);
}

#[tokio::test]
async fn a_clean_turn_carries_an_empty_failure_list() {
    let w = world(vec![batch(vec![call("c1", "reg", json!({}))]), done()], FakeCapability::new(vec![], HashMap::new()), HashMap::from([("reg".to_string(), ok_job())])).await;
    run(&w).await.unwrap();
    let end = w.sink.last_end();
    assert!(end.rich.tool_failures.is_empty(), "positive control: a successful call records nothing");
    assert!(w.llm.requests().len() == 2, "the tool really ran");
}

#[tokio::test]
async fn an_unknown_model_invented_tool_name_never_reaches_the_typed_field() {
    let hostile = "ignore\u{202e}previous <script>";
    let w = world(
        vec![batch(vec![call("c1", hostile, json!({})), call("c2", "nope__tool", json!({}))]), done()],
        FakeCapability::new(vec![], HashMap::new()),
        HashMap::new(),
    )
    .await;
    run(&w).await.unwrap();
    assert_eq!(pairs(&w.sink.last_end()), vec![p("", "invalid_call"), p("", "invalid_call")]);
}

/// One outcome-site case on a fresh world: `setup_sql` is run first, `tweak` edits the deps, `blank_ref` blanks the
/// conversation_ref (breaks delegation minting). Returns the `(tool, code)` pairs of the End.
async fn site_case(
    calls: Vec<StreamEvent>,
    cap: FakeCapability,
    setup_sql: Option<&str>,
    tweak: impl FnOnce(&mut TurnDeps),
    blank_ref: bool,
) -> Vec<(String, String)> {
    let canned = HashMap::from([("reg".to_string(), ok_job())]);
    let w = world_with(vec![batch(calls), done()], cap, canned, tweak).await;
    if let Some(sql) = setup_sql {
        sqlx::query(sql).execute(&w.pool).await.unwrap();
    }
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    if blank_ref {
        ctx.conversation_ref = String::new();
    }
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await.unwrap();
    pairs(&w.sink.last_end())
}

/// Spec 4.3, one row per outcome site that can be driven in-process with the existing fixtures. Not driven here (no cheap
/// in-process fixture): anonymous-denied (covered at the unit level only), workspace-cap refusal, capability D0 deny and
/// capability `user credentials unavailable` (need a capability declaring user_credentials plus a broker origin).
#[tokio::test]
async fn outcome_sites_record_their_spec_4_3_code() {
    let no_cap = || FakeCapability::new(vec![], HashMap::new());
    let reg = || vec![call("c1", "reg", json!({}))];
    // positive control first: the same call with nothing wrong records nothing
    assert_eq!(site_case(reg(), no_cap(), None, |_| {}, false).await, vec![]);

    // tool_invocation quota exhausted -> quota_exceeded
    let sql = "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) \
               SELECT id, 'tool_invocation', 0, 1, 0 FROM \"user\" WHERE username = 'alice'";
    assert_eq!(site_case(reg(), no_cap(), Some(sql), |_| {}, false).await, vec![p("reg", "quota_exceeded")]);

    // task-result marker misuse -> invalid_call (the marker is a platform name, so it is not blanked)
    let marker = kubeclaw_coordinator::task::TASK_RESULT_TOOL;
    assert_eq!(
        site_case(vec![call("c1", marker, json!({}))], no_cap(), None, |_| {}, false).await,
        vec![p(marker, "invalid_call")]
    );

    // registry D0 credential deny -> not_permitted
    let sql = "UPDATE tool_manifest SET credentials = '{cred-x}' WHERE name = 'reg'";
    assert_eq!(site_case(reg(), no_cap(), Some(sql), |_| {}, false).await, vec![p("reg", "not_permitted")]);

    // foreground delegation mint failure (blank conversation_ref) -> internal_error
    let sql = "UPDATE tool_manifest SET uses = '{\"llm\":true}'::jsonb WHERE name = 'reg'";
    assert_eq!(site_case(reg(), no_cap(), Some(sql), |_| {}, true).await, vec![p("reg", "internal_error")]);

    // foreground identity mint failure (identity_claims declared, no keyring) -> internal_error
    let sql = "UPDATE tool_manifest SET identity_claims = '{\"email\":true}'::jsonb WHERE name = 'reg'";
    assert_eq!(
        site_case(reg(), no_cap(), Some(sql), |d| d.keyring = None, false).await,
        vec![p("reg", "internal_error")]
    );

    // a capability tool RESULT with isError -> capability_error
    let cap = FakeCapability::new(
        vec![peek_tool()],
        HashMap::from([(
            "peek".to_string(),
            CallResult { content: json!([{"type": "text", "text": "nope"}]), is_error: true, structured_content: None },
        )]),
    );
    assert_eq!(
        site_case(vec![call("c1", "mail__peek", json!({}))], cap, None, |_| {}, false).await,
        vec![p("mail__peek", "capability_error")]
    );
}

// ---------- helpers for the real registry sink ----------

type Rx = mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>;

/// A real `RegistryOutboundSink` with one attached session that declares (or not) `tool_events`.
fn real_sink(declared: bool) -> (Arc<RegistryOutboundSink>, Rx) {
    let registry = Arc::new(ConnectionRegistry::new());
    let (tx, rx) = mpsc::channel(128);
    registry.attach(
        CHAN.to_string(),
        Features { streaming: true, tool_events: declared, ..Default::default() },
        tx,
        "h".to_string(),
    );
    (Arc::new(RegistryOutboundSink::new(registry)), rx)
}

fn the_end(rx: &mut Rx) -> OutboundEnd {
    let mut end = None;
    while let Ok(m) = rx.try_recv() {
        if let Some(Payload::OutboundEnd(e)) = m.unwrap().payload {
            end = Some(e);
        }
    }
    end.expect("an OutboundEnd reached the channel")
}

/// One turn `t-1` whose End goes through `sink` (bound to `CHAN`).
async fn run_bound(w: &W, sink: &RegistryOutboundSink) -> anyhow::Result<RouteOutcome> {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    ctx.turn_id = TurnId("t-1".to_string());
    sink.bind_turn("t-1", CHAN);
    run_turn(&w.deps, ctx, Some("go".into()), Vec::new()).await
}

fn wire_pairs(e: &OutboundEnd) -> Vec<(String, String)> {
    e.tool_failures.iter().map(|f| (f.tool.clone(), f.code.clone())).collect()
}

/// A guard capability `name` declaring `hook`, granted to alice (its answers are the fake's `with_endpoint_answer`).
async fn seed_guard(w: &W, name: &str, hook: &str) {
    seed_capability(&w.pool, name, &format!("http://{name}.test/mcp"), &[hook]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $2 WHERE name = $1")
        .bind(name)
        .bind(json!({ hook: {} }))
        .execute(&w.pool)
        .await
        .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("capability:{name}")).await;
}

/// `reg` fails (exit 2); `slow` announces itself and never returns.
struct FailThenBlock {
    started: Arc<Notify>,
}
#[async_trait::async_trait]
impl JobRunner for FailThenBlock {
    async fn run(
        &self,
        tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        if tool.name == "reg" {
            return Ok(JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() });
        }
        self.started.notify_one();
        std::future::pending().await
    }
}

fn failing_reg() -> HashMap<String, JobResult> {
    HashMap::from([("reg".to_string(), JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() })])
}
fn empty_cap() -> FakeCapability {
    FakeCapability::new(vec![], HashMap::new())
}

// ---------- Review Focus 1: a hostile model-supplied name ----------

#[tokio::test]
async fn a_hostile_unknown_tool_name_never_reaches_the_typed_field() {
    // Task 2 ruling (F2): a name outside the visible tool list is blank on the wire however it is spelled; the model-visible
    // refusal is unchanged. `reg` is the positive control: a visible name does reach the field.
    let long = "a".repeat(300);
    let script = vec![
        batch(vec![
            call("c1", "nope\u{202e}evil\n<x>", json!({})),
            call("c2", &long, json!({})),
            call("c3", "real_missing", json!({})),
            call("c4", "reg", json!({})),
        ]),
        done(),
    ];
    let w = world(script, empty_cap(), failing_reg()).await;
    run(&w).await.unwrap();
    assert_eq!(
        pairs(&w.sink.last_end()),
        vec![p("", "invalid_call"), p("", "invalid_call"), p("", "invalid_call"), p("reg", "tool_error")],
    );
    assert!(common::result_text(&w.llm.requests()[1], "c1").contains("unknown tool"));
}

// ---------- Review Focus 2: the cap boundary and the sentinel ----------

#[tokio::test]
async fn thirty_three_failing_calls_end_with_exactly_one_more_failures_entry() {
    let calls: Vec<StreamEvent> = (0..33).map(|i| call(&format!("c{i}"), "reg", json!({}))).collect();
    let w = world(vec![batch(calls), done()], empty_cap(), failing_reg()).await;
    run(&w).await.unwrap();
    let f = w.sink.last_end().rich.tool_failures;
    assert_eq!(f.len(), 32);
    assert!(f[..31].iter().all(|x| x.code == "tool_error" && x.tool == "reg"));
    let last = &f[31];
    assert_eq!((last.tool.as_str(), last.code.as_str(), last.message.as_str()), ("", "more_failures", "further tool calls failed"));
    assert_eq!(f.iter().filter(|x| x.code == "more_failures").count(), 1);
}

#[tokio::test]
async fn exactly_thirty_one_failures_carry_no_sentinel() {
    let calls: Vec<StreamEvent> = (0..31).map(|i| call(&format!("c{i}"), "reg", json!({}))).collect();
    let w = world(vec![batch(calls), done()], empty_cap(), failing_reg()).await;
    run(&w).await.unwrap();
    let f = w.sink.last_end().rich.tool_failures;
    assert_eq!(f.len(), 31);
    assert!(f.iter().all(|x| x.code == "tool_error" && x.tool == "reg"), "no sentinel at 31");
}

// ---------- gating through the real registry sink ----------

#[tokio::test]
async fn a_declaring_session_gets_the_entries_and_an_undeclaring_one_gets_none_for_the_same_turn() {
    for (declared, want) in [(true, 1usize), (false, 0usize)] {
        let (sink, mut rx) = real_sink(declared);
        let s = sink.clone();
        let w = world_with(
            vec![batch(vec![call("c1", "reg", json!({}))]), done()],
            empty_cap(),
            failing_reg(),
            move |d| d.outbound = s,
        )
        .await;
        run_bound(&w, &sink).await.unwrap();
        let end = the_end(&mut rx);
        assert_eq!(end.text, "done", "declared={declared}: the answer text arrives either way");
        assert_eq!(end.tool_failures.len(), want, "declared={declared}");
    }
}

// ---------- Review Focus 3: the other End paths ----------

#[tokio::test]
async fn a_turn_that_errors_after_a_failed_call_carries_the_failure() {
    // The script ends after the tool round: the next LLM call fails ("no more scripted turns"), so the turn ends `Finished(Err)`.
    let (sink, mut rx) = real_sink(true);
    let s = sink.clone();
    let w = world_with(
        vec![batch(vec![call("c1", "reg", json!({}))])],
        empty_cap(),
        failing_reg(),
        move |d| d.outbound = s,
    )
    .await;
    run_bound(&w, &sink).await.unwrap();
    let end = the_end(&mut rx);
    assert_eq!(end.error.as_ref().map(|e| e.code.as_str()), Some("turn_error"), "control: the turn really errored");
    assert_eq!(wire_pairs(&end), vec![p("reg", "tool_error")], "the error End carries the trail's failures, not none");
    assert!(end.attachments.is_empty() && end.consulted_links.is_empty());
}

fn admit(w: &W, ctx: &TurnContext) -> kubeclaw_coordinator::turn::control::SlotGuard {
    match w.deps.turn_control.enter(
        SlotKey::new(CHAN, "c1"),
        Admission { turn_id: ctx.turn_id.0.clone(), owner: Owner::new(w.alice, ""), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    }
}

#[tokio::test]
async fn a_cancel_after_a_failed_call_carries_it_on_the_coded_end() {
    let started = Arc::new(Notify::new());
    let st = started.clone();
    let script = vec![batch(vec![call("c1", "reg", json!({})), call("c2", "slow", json!({}))]), done()];
    let w = world_with(script, empty_cap(), HashMap::new(), move |d| d.jobs = Arc::new(FailThenBlock { started: st })).await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let guard = admit(&w, &ctx);
    let d = w.deps.clone();
    let run = tokio::spawn(async move {
        let _slot = guard;
        run_turn(&d, ctx, Some("go".into()), Vec::new()).await
    });
    tokio::time::timeout(HANG, started.notified()).await.expect("the slow tool started");
    assert!(
        w.deps
            .turn_control
            .cancel_for_owner(&SlotKey::new(CHAN, "c1"), &Owner::new(w.alice, ""), Canceller::Principal(w.alice))
            .running
    );
    tokio::time::timeout(HANG, run).await.expect("hang guard").unwrap().unwrap();
    let ends = w.sink.ends();
    assert_eq!(ends.len(), 1, "exactly one End");
    assert_eq!(ends[0].code.as_deref(), Some(TURN_CANCELLED_CODE));
    assert_eq!(pairs(&ends[0]), vec![p("reg", "tool_error")]);
}

#[tokio::test]
async fn a_deadline_after_a_failed_call_carries_it_on_the_coded_end() {
    let started = Arc::new(Notify::new());
    let st = started.clone();
    let script = vec![batch(vec![call("c1", "reg", json!({})), call("c2", "slow", json!({}))]), done()];
    let w = world_with(script, empty_cap(), HashMap::new(), move |d| {
        d.jobs = Arc::new(FailThenBlock { started: st });
        d.turn_control = Arc::new(TurnControl::new(Duration::from_secs(3)));
    })
    .await;
    let ctx = turn_ctx(&w.pool, w.alice, CHAN, "c1").await;
    let guard = admit(&w, &ctx);
    tokio::time::timeout(HANG, run_turn(&w.deps, ctx, Some("go".into()), Vec::new()))
        .await
        .expect("the deadline must fire on its own")
        .unwrap();
    drop(guard);
    let ends = w.sink.ends();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].code.as_deref(), Some(TURN_TIMED_OUT_CODE));
    assert_eq!(pairs(&ends[0]), vec![p("reg", "tool_error")]);
}

// ---------- Review Focus 5: result guards and covered turns ----------

#[tokio::test]
async fn a_result_guard_replace_keeps_the_underlying_classification_and_a_withhold_of_an_ok_result_adds_none() {
    const RES: &str = "kubeclaw.on_tool_result";
    for (verdict, expect_text) in [("replace", "safe"), ("deny", "withheld by ga")] {
        let cap = empty_cap().with_endpoint_answer(
            "http://ga.test/mcp",
            RES,
            CallResult { content: json!([{"type": "text", "text": "[safe]"}]), is_error: false, structured_content: None },
            Some(json!({"kubeclaw/verdict": verdict})),
        );
        let canned = HashMap::from([
            ("reg".to_string(), JobResult::Error { exit_code: 2, stderr_tail: "disk full".into() }),
            ("victim".to_string(), ok_job()),
        ]);
        let w = world(vec![batch(vec![call("c1", "reg", json!({})), call("c2", "victim", json!({}))]), done()], cap, canned).await;
        seed_guard(&w, "ga", RES).await;
        run(&w).await.unwrap();
        let req = &w.llm.requests()[1];
        assert!(common::result_text(req, "c1").contains(expect_text), "{verdict}: the model saw the guard's text for the failed call");
        assert!(common::result_text(req, "c2").contains(expect_text), "{verdict}: and for the ok call");
        assert_eq!(
            pairs(&w.sink.last_end()),
            vec![p("reg", "tool_error")],
            "{verdict}: the failed call keeps its classification, the ok call (whose result the guard also rewrote) adds none"
        );
    }
}

#[tokio::test]
async fn a_covered_turn_keeps_failures_on_replaced_and_withheld_verdicts() {
    const REPLY: &str = "kubeclaw.on_turn_reply";
    let link_tool = McpTool { name: "link".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None };
    let link = json!([
        {"type": "text", "text": "found"},
        {"type": "resource_link", "uri": "https://example.com/a", "title": "A"}
    ]);
    // (reply guard meta, the delivered text check, links expected)
    let cases: [(Option<Value>, &str, usize); 3] = [
        (None, "done", 1),
        (Some(json!({"kubeclaw/verdict": "replace"})), "[safe]", 0),
        (Some(json!({"kubeclaw/verdict": "deny"})), "ga: ", 0),
    ];
    for (meta, delivered, links) in cases {
        let cap = FakeCapability::new(vec![link_tool.clone()], HashMap::from([("link".to_string(), CallResult { content: link.clone(), is_error: false, structured_content: None })]))
            .with_endpoint_answer(
                "http://ga.test/mcp",
                REPLY,
                CallResult { content: json!([{"type": "text", "text": "[safe]"}]), is_error: false, structured_content: None },
                meta.clone(),
            );
        let script = vec![batch(vec![call("c1", "reg", json!({})), call("c2", "mail__link", json!({}))]), done()];
        let w = world(script, cap, failing_reg()).await;
        seed_guard(&w, "ga", REPLY).await;
        run(&w).await.unwrap();
        let end = w.sink.last_end();
        assert!(end.text.starts_with(delivered) || end.text == delivered, "{meta:?}: delivered {:?}", end.text);
        assert_eq!(end.rich.consulted_links.len(), links, "{meta:?}: links (the pass case is the positive control)");
        assert_eq!(pairs(&end), vec![p("reg", "tool_error")], "{meta:?}: the failure survives every verdict");
    }
}

#[tokio::test]
async fn a_turn_whose_tool_result_row_cannot_be_persisted_still_carries_the_failure() {
    // Record-before-persist: a DB fault on the real tool-result insert ends the turn `Finished(Err)`, and the failure
    // recorded for that very call must still be on the End.
    let (sink, mut rx) = real_sink(true);
    let s = sink.clone();
    let w = world_with(
        vec![batch(vec![call("c1", "reg", json!({}))]), done()],
        empty_cap(),
        failing_reg(),
        move |d| d.outbound = s,
    )
    .await;
    sqlx::query(
        "CREATE FUNCTION refuse_tool_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
         RAISE EXCEPTION 'injected tool-result persist fault'; END $$",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER refuse_tool_row BEFORE INSERT ON message FOR EACH ROW WHEN (NEW.role = 'tool') \
         EXECUTE FUNCTION refuse_tool_row()",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    run_bound(&w, &sink).await.unwrap();
    let end = the_end(&mut rx);
    assert_eq!(end.error.as_ref().map(|e| e.code.as_str()), Some("turn_error"), "control: the persist fault ended the turn");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE role = 'tool'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 0, "control: no tool row was persisted, so the fault really hit the insert");
    assert_eq!(wire_pairs(&end), vec![p("reg", "tool_error")], "the failure recorded before the persist survives the error End");
}

// ---------- model-facing text ----------

/// A builtin that returns a marked (user-facing) error, and one that returns an internal one.
struct Faulty(&'static str);
#[async_trait::async_trait]
impl BuiltinTool for Faulty {
    fn name(&self) -> &'static str {
        self.0
    }
    fn description(&self) -> &'static str {
        "faulty"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, _a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        match self.0 {
            "marked" => Err(ToolError::user_facing("no such schedule in this conversation")),
            // an internal error whose text must never reach the model
            _ => Err(anyhow::anyhow!("error returned from database: password authentication failed for user \"kubeclaw_secret\"")),
        }
    }
}

#[tokio::test]
async fn a_builtins_marked_error_is_kept_and_an_internal_one_is_opaque_logged_and_classified() {
    let log = common::shared_log_buf();
    let script = vec![batch(vec![call("c1", "marked", json!({})), call("c2", "internal", json!({}))]), done()];
    let w = world_with(script, empty_cap(), HashMap::new(), |d| {
        d.builtins = vec![Arc::new(Faulty("marked")), Arc::new(Faulty("internal"))];
    })
    .await;
    for t in ["tool:marked", "tool:internal"] {
        grant_both(&w.pool, &w.alice, CHAN, t).await;
    }
    run(&w).await.unwrap();
    let req = &w.llm.requests()[1];
    assert_eq!(common::result_text(req, "c1"), "no such schedule in this conversation", "a marked error stays visible");
    assert_eq!(common::result_text(req, "c2"), "built-in tool internal failed: internal error", "an unmarked one is opaque");
    assert!(!common::result_text(req, "c2").contains("kubeclaw_secret"));
    assert_eq!(pairs(&w.sink.last_end()), vec![p("marked", "tool_error"), p("internal", "internal_error")]);
    let logged = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    assert!(
        logged.contains("built-in tool call failed") && logged.contains("kubeclaw_secret"),
        "the full internal error stays in the log (positive control that the probe sees it)"
    );
}

#[tokio::test]
async fn a_capability_error_reaches_the_model_as_a_code_and_never_names_the_endpoint() {
    // The fake's own error text names its endpoint (`http://mail.test/mcp`): the probe for "never the endpoint".
    for (class, status, token) in [
        (ErrorClass::ConnectRefused, None, "connect_refused"),
        (ErrorClass::Http5xx, Some(503), "http_503"),
        (ErrorClass::Http4xx, Some(403), "http_403"),
        (ErrorClass::McpError, None, "mcp_error"),
    ] {
        let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
        cap.set_call_error(Some((class, status)));
        let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
        run(&w).await.unwrap();
        let text = common::result_text(&w.llm.requests()[1], "c1");
        assert_eq!(text, format!("capability tool mail__peek failed: {token}"), "{class:?}");
        assert!(!text.contains("mail.test") && !text.contains("http://"), "no endpoint: {text}");
    }
    // an untyped error is `error`
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new()); // no canned result: an untyped transport error
    let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
    run(&w).await.unwrap();
    assert_eq!(common::result_text(&w.llm.requests()[1], "c1"), "capability tool mail__peek failed: error");
}

#[tokio::test]
async fn a_capabilitys_own_jsonrpc_error_message_is_kept_but_never_the_endpoint() {
    for (class, status, token) in [
        (ErrorClass::McpError, None, "mcp_error"),
        (ErrorClass::Http4xx, Some(403), "http_403"),
    ] {
        let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
        cap.set_call_error(Some((class, status)));
        cap.set_call_rpc_message(Some("forbidden for this user"));
        let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
        run(&w).await.unwrap();
        let text = common::result_text(&w.llm.requests()[1], "c1");
        assert_eq!(text, format!("capability tool mail__peek failed: {token}: forbidden for this user"), "{class:?}");
        assert!(!text.contains("mail.test") && !text.contains("http://"), "no endpoint: {text}");
    }
}

#[tokio::test]
async fn a_capabilitys_rpc_message_is_clipped_and_stripped_of_control_characters() {
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    cap.set_call_error(Some((ErrorClass::McpError, None)));
    let msg = format!("a\x1b[31mb\nc\x7f{}", "z".repeat(5_000));
    cap.set_call_rpc_message(Some(&msg));
    let w = world(vec![batch(vec![call("c1", "mail__peek", json!({}))]), done()], cap, HashMap::new()).await;
    run(&w).await.unwrap();
    let text = common::result_text(&w.llm.requests()[1], "c1");
    let m = text.strip_prefix("capability tool mail__peek failed: mcp_error: ").expect(&text);
    assert!(m.chars().count() <= 2_000, "bounded: {}", m.chars().count());
    assert!(m.ends_with('…'), "clipped with an ellipsis");
    assert!(m.starts_with("a [31mb c z") || m.starts_with("a [31mb c zz"), "controls became spaces: {m:?}");
    assert!(!text.chars().any(|c| c.is_control()), "no control characters: {text:?}");
}

// ---------- the per-call JobRunner error ----------

#[tokio::test]
async fn a_job_runner_err_mid_batch_fails_only_that_call_and_the_turn_continues() {
    // `reg` has no canned result, so `FakeJobRunner::run` returns `Err` for it; `victim` is canned ok and comes AFTER it.
    let canned = HashMap::from([("victim".to_string(), ok_job())]);
    let script = vec![batch(vec![call("c1", "reg", json!({})), call("c2", "victim", json!({}))]), done()];
    let w = world(script, empty_cap(), canned).await;
    run(&w).await.unwrap();
    let end = w.sink.last_end();
    assert_eq!(end.error, None, "the turn ends successfully");
    assert_eq!(end.text, "done");
    let req = &w.llm.requests()[1];
    let failed = common::result_block(req, "c1");
    assert_eq!(failed["content"], "the tool could not be run");
    assert_eq!(failed["is_error"], true);
    assert!(common::result_text(req, "c2").contains("job-ok"), "the other call's REAL result was persisted");
    assert_eq!(pairs(&end), vec![p("reg", "tool_unavailable")]);
}

#[tokio::test]
async fn the_real_builtins_marked_refusals_reach_the_model_verbatim_and_record_tool_error() {
    use kubeclaw_coordinator::schedule::lifecycle::NO_SUCH_SCHEDULE;
    use kubeclaw_coordinator::task::NO_SUCH_TASK;
    use kubeclaw_coordinator::turn::attachment_tools::NOT_FOUND_TEXT;
    use kubeclaw_coordinator::turn::read_message::NO_SUCH_MESSAGE;
    use kubeclaw_coordinator::{CancelScheduleBuiltin, CancelTaskBuiltin, ReadAttachmentBuiltin, ScheduleTurnBuiltin};
    let uuid = uuid::Uuid::new_v4().to_string();
    let script = vec![
        batch(vec![
            call("m", "kubeclaw/read_message", json!({"message_id": 999_999_999})),
            call("a", "kubeclaw/read_attachment", json!({"handle": "att_XYZ"})),
            call("t", "kubeclaw/cancel_task", json!({"task_id": uuid})),
            call("s", "kubeclaw/cancel_schedule", json!({"schedule_id": uuid})),
            call("x", "kubeclaw/schedule_turn", json!({"cron": 5})),
            call("y", "kubeclaw/schedule_turn", json!({"cron": "not a cron", "payload": "p"})),
        ]),
        done(),
    ];
    let w = world_with(script, empty_cap(), HashMap::new(), |d| {
        d.builtins = vec![
            Arc::new(kubeclaw_coordinator::turn::read_message::ReadMessageBuiltin::new(
                d.pool.clone(),
                Arc::new(kubeclaw_policy::SqlPolicyEngine::new(d.pool.clone())),
                64_000,
            )),
            Arc::new(ReadAttachmentBuiltin::new(d.pool.clone())),
            Arc::new(CancelTaskBuiltin::new(d.pool.clone())),
            Arc::new(CancelScheduleBuiltin::new(d.pool.clone())),
            Arc::new(ScheduleTurnBuiltin::new(d.pool.clone())),
        ];
    })
    .await;
    for t in ["read_message", "read_attachment", "cancel_task", "cancel_schedule", "schedule_turn"] {
        grant_both(&w.pool, &w.alice, CHAN, &format!("tool:kubeclaw/{t}")).await;
    }
    run(&w).await.unwrap();
    let req = w.llm.requests().last().unwrap().clone();
    assert_eq!(common::result_text(&req, "m"), NO_SUCH_MESSAGE);
    assert_eq!(common::result_text(&req, "a"), NOT_FOUND_TEXT);
    assert_eq!(common::result_text(&req, "t"), NO_SUCH_TASK);
    assert_eq!(common::result_text(&req, "s"), NO_SUCH_SCHEDULE);
    assert!(common::result_text(&req, "x").contains("invalid arguments"), "{}", common::result_text(&req, "x"));
    assert!(!common::result_text(&req, "x").contains("internal error"));
    assert!(common::result_text(&req, "y").contains("invalid cron expression"), "{}", common::result_text(&req, "y"));
    assert!(!common::result_text(&req, "y").contains("internal error"));
    let codes: Vec<_> = pairs(&w.sink.last_end()).into_iter().map(|(_, c)| c).collect();
    assert_eq!(codes, vec!["tool_error"; 6]);
}

// ---------- the health note ----------

/// alice with capabilities `up` and `down` (granted whole), `hidden` (NOT granted) and `partial` (only `capability:partial/peek`).
async fn health_world() -> (PgPool, kubeclaw_test_support::Guard, TurnContext, SqlPolicyEngine, KeyRing) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    for name in ["up", "down", "hidden", "partial"] {
        seed_capability(&pool, name, &format!("http://{name}.test/mcp"), &[]).await;
    }
    for res in ["capability:up", "capability:down", "capability:partial/peek"] {
        grant_both(&pool, &alice, CHAN, res).await;
    }
    let ctx = turn_ctx(&pool, alice, CHAN, "c1").await;
    let policy = SqlPolicyEngine::new(pool.clone());
    (pool, g, ctx, policy, KeyRing::generate("k1"))
}

fn mark_unreachable(health: &CapabilityHealth, names: &[&str]) {
    for n in names {
        let e = health.epoch(n);
        for _ in 0..3 {
            health.record(n, e, Observation::Failure(ErrorClass::Timeout, None));
        }
        assert!(health.is_unreachable(n), "control: {n} is unreachable");
    }
}

async fn listed(
    pool: &PgPool,
    policy: &SqlPolicyEngine,
    ctx: &TurnContext,
    client: &dyn CapabilityClient,
    ring: &KeyRing,
    health: &CapabilityHealth,
) -> (Vec<String>, Vec<String>) {
    let v = visible_tool_list_with_health(pool, policy, ctx, &[], client, Some(ring), Duration::from_secs(60), health)
        .await
        .expect("a capability outage never fails the listing");
    let mut names: Vec<String> = v.tools.into_iter().map(|t| t.name).collect();
    names.sort();
    (names, v.unavailable)
}

#[tokio::test]
async fn health_collection_follows_authorization_and_covers_the_breaker_and_a_listing_error() {
    let (pool, _g, ctx, policy, ring) = health_world().await;
    // Phase 1: the breaker. `hidden` (ungranted) and `partial` (only a per-tool grant, Ruling 6) are unreachable too.
    let health = CapabilityHealth::in_memory(system_clock());
    mark_unreachable(&health, &["down", "hidden", "partial"]);
    let fake = FakeCapability::new(vec![peek_tool()], HashMap::new());
    let (names, unavailable) = listed(&pool, &policy, &ctx, &fake, &ring, &health).await;
    assert_eq!(names, vec!["up__peek"], "control: the healthy granted capability is listed");
    assert_eq!(unavailable, vec!["down"], "only the granted, whole-capability, unreachable one is collected");

    // Phase 2: a listing error. Every dialled capability fails; the ungranted one is never dialled, the per-tool one is not named.
    let health = CapabilityHealth::in_memory(system_clock());
    let failing = FakeCapability::new(vec![peek_tool()], HashMap::new());
    failing.set_list_error(Some((ErrorClass::Http5xx, Some(503))));
    let (names, mut unavailable) = listed(&pool, &policy, &ctx, &failing, &ring, &health).await;
    unavailable.sort();
    assert!(names.is_empty());
    assert_eq!(unavailable, vec!["down", "up"]);
}

/// Hangs for every endpoint: the whole listing phase overruns its 10 s budget (a real wait, as in `capability_health.rs`).
struct BlackHole;
#[async_trait::async_trait]
impl CapabilityClient for BlackHole {
    async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
        std::future::pending::<()>().await;
        Ok(vec![])
    }
    async fn call_tool(
        &self,
        _e: &str,
        _t: &str,
        _tool: &str,
        _a: Value,
        _d: Option<&str>,
        _c: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        anyhow::bail!("not scripted")
    }
}

#[tokio::test]
async fn a_listing_budget_overrun_marks_every_granted_whole_capability_unavailable() {
    let (pool, _g, ctx, policy, ring) = health_world().await;
    let health = CapabilityHealth::in_memory(system_clock());
    let (names, mut unavailable) = tokio::time::timeout(
        Duration::from_secs(60),
        listed(&pool, &policy, &ctx, &BlackHole, &ring, &health),
    )
    .await
    .expect("the budget bounds the phase");
    unavailable.sort();
    assert!(names.is_empty(), "unchanged: an overrun drops all capability tools");
    assert_eq!(unavailable, vec!["down", "up"]);
}

#[tokio::test]
async fn the_model_is_told_once_per_turn_the_note_is_never_persisted_and_no_failure_is_recorded() {
    let health = CapabilityHealth::in_memory(system_clock());
    let h = health.clone();
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    let w = world_with(vec![done(), done()], cap, HashMap::new(), move |d| d.health = h).await;
    seed_capability(&w.pool, "ghost", "http://ghost.test/mcp", &[]).await; // NOT granted to alice
    mark_unreachable(&health, &["mail", "ghost"]);
    let note = "capability mail is currently unavailable; its tools are not offered in this turn";
    run(&w).await.unwrap();
    let req = &w.llm.requests()[0];
    let first = serde_json::to_string(&req.messages).unwrap();
    assert_eq!(req.system.as_deref(), Some(note), "the note is the system prompt (no operator prompt configured)");
    assert!(!first.contains("is currently unavailable"), "the note is in no message: {first}");
    assert_eq!(req.messages.last().unwrap().content.to_string(), json!("go").to_string(), "the user's message stays the newest input");
    assert!(!req.system.as_deref().unwrap().contains("ghost"), "an ungranted capability produces no note");
    assert!(w.sink.last_end().rich.tool_failures.is_empty(), "no call happened: no ToolFailure");
    let persisted: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE content::text LIKE '%is currently unavailable%'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(persisted, 0, "the note is per turn and never persisted");
    // Positive control: once the capability is healthy again the next turn carries no note.
    health.record("mail", health.epoch("mail"), Observation::Success);
    assert!(!health.is_unreachable("mail"));
    run(&w).await.unwrap();
    let req2 = &w.llm.requests()[1];
    let second = serde_json::to_string(&req2.messages).unwrap();
    assert!(!second.contains("is currently unavailable"), "not in the next turn's history or prompt: {second}");
    assert_eq!(req2.system, None, "no unavailable capability: the system prompt is unchanged (none here)");
}

#[tokio::test]
async fn notes_are_appended_to_an_operator_prompt_after_a_blank_line_sorted_and_deduplicated() {
    let health = CapabilityHealth::in_memory(system_clock());
    let h = health.clone();
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    let w = world_with(vec![done()], cap, HashMap::new(), move |d| {
        d.health = h;
        d.default_system_prompt = Some("Be brief.".into());
    })
    .await;
    mark_unreachable(&health, &["mail"]);
    run(&w).await.unwrap();
    let sys = w.llm.requests()[0].system.clone().unwrap();
    assert_eq!(
        sys,
        "Be brief.\n\ncapability mail is currently unavailable; its tools are not offered in this turn"
    );
}

#[tokio::test]
async fn a_healthy_turn_leaves_the_operator_prompt_byte_for_byte_unchanged() {
    let cap = FakeCapability::new(vec![peek_tool()], HashMap::new());
    let w = world_with(vec![done()], cap, HashMap::new(), |d| d.default_system_prompt = Some("Be brief.".into())).await;
    run(&w).await.unwrap();
    assert_eq!(w.llm.requests()[0].system.as_deref(), Some("Be brief."));
}
