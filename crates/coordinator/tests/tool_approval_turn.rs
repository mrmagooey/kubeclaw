//! Tool approval in the turn loop (docs/specs/2026-10-22-v2-tool-approval.md 4.1, 4.3, 4.6, 5): a gated call is held
//! until the turn's owner answers through the registry, or refused fail-closed. Real `run_turn`, real Postgres, a
//! recording sink that stands in for the channel (prompts arrive through `send_ephemeral_reply`).

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{
    done, grant_both, insert_background_tool, insert_tool, insert_user, result_text, rich_deps, shared_log_buf,
    task_world, turn_ctx,
};
use kubeclaw_coordinator::jobs::JobResult;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::approval::{
    arguments_sha256, canonical_args, render_prompt, render_prompt_asked, ApprovalEvent, ApprovalState, ApprovalView, Decision, Resolution, Surface, DEFAULT_APPROVAL_MAX_ARGS_BYTES,
};
use kubeclaw_coordinator::turn::control::{Admission, Canceller, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{OutboundRich, TurnKind, TURN_CANCELLED_CODE};
use kubeclaw_coordinator::{
    run_turn, CallResult, FakeCapability, FakeJobRunner, LlmProvider, McpTool, OutboundSink, RouteOutcome, TurnContext,
    TurnDeps,
};
use kubeclaw_proto::channel::{ApprovalRequest, ApprovalResolved};
use kubeclaw_store::approval_request::{ApprovalRow, Check, Decider, LiveOutcome};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;

const HANG: Duration = Duration::from_secs(30);
const CHAN: &str = "chan-1";
const NATIVE: &str = "alice-native";

/// Records every ephemeral prompt and every terminal End; `outcome` is what `send_ephemeral_reply` answers.
struct Sink {
    prompts: Mutex<Vec<(String, String, String, String)>>,
    outcome: Mutex<RouteOutcome>,
    ends: Mutex<Vec<(String, Option<String>)>>,
    /// The typed failure codes of every `send_end`, in order.
    failures: Mutex<Vec<Vec<String>>>,
    /// Whether the session declared `Features.approvals` (default off: prompts arrive as text).
    approvals: std::sync::atomic::AtomicBool,
    /// What `send_approval_request` answers.
    request_outcome: Mutex<RouteOutcome>,
    /// Every approval frame: `(running turn id, fresh turn id, frame)`.
    requests: Mutex<Vec<(String, String, ApprovalRequest)>>,
    resolved: Mutex<Vec<ApprovalResolved>>,
}

impl Sink {
    fn new() -> Arc<Self> {
        Arc::new(Sink {
            prompts: Default::default(),
            outcome: Mutex::new(RouteOutcome::Delivered),
            ends: Default::default(),
            failures: Default::default(),
            approvals: Default::default(),
            request_outcome: Mutex::new(RouteOutcome::Delivered),
            requests: Default::default(),
            resolved: Default::default(),
        })
    }
    fn set_outcome(&self, o: RouteOutcome) {
        *self.outcome.lock().unwrap() = o;
    }
    fn last_failure_codes(&self) -> Vec<String> {
        self.failures.lock().unwrap().last().cloned().expect("the turn never reached send_end")
    }
    fn prompts(&self) -> Vec<(String, String, String, String)> {
        self.prompts.lock().unwrap().clone()
    }
}

#[async_trait::async_trait]
impl OutboundSink for Sink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, t: &str, _text: &str, _e: Option<String>, r: OutboundRich) -> anyhow::Result<RouteOutcome> {
        self.failures.lock().unwrap().push(r.tool_failures.iter().map(|f| f.code.clone()).collect());
        self.ends.lock().unwrap().push((t.to_string(), None));
        Ok(RouteOutcome::Delivered)
    }
    async fn send_end_coded(&self, t: &str, code: &str, _m: &str) -> anyhow::Result<RouteOutcome> {
        self.ends.lock().unwrap().push((t.to_string(), Some(code.to_string())));
        Ok(RouteOutcome::Delivered)
    }
    async fn send_ephemeral_reply(&self, running: &str, fresh: &str, conv: &str, text: &str) -> RouteOutcome {
        self.prompts
            .lock()
            .unwrap()
            .push((running.into(), fresh.into(), conv.into(), text.into()));
        self.outcome.lock().unwrap().clone()
    }
    fn approvals_enabled(&self, _running: &str) -> bool {
        self.approvals.load(std::sync::atomic::Ordering::SeqCst)
    }
    async fn send_approval_request(&self, running: &str, fresh: &str, msg: ApprovalRequest) -> RouteOutcome {
        self.requests.lock().unwrap().push((running.into(), fresh.into(), msg));
        self.request_outcome.lock().unwrap().clone()
    }
    async fn send_approval_resolved(&self, _running: &str, msg: ApprovalResolved) {
        self.resolved.lock().unwrap().push(msg);
    }
}

struct Ping;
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
        Ok(json!({"pong": true}))
    }
}

/// Stands in for `kubeclaw/link_device`: records the arguments of every call that reaches the tool.
struct LinkProbe(Arc<Mutex<Vec<Value>>>);
#[async_trait::async_trait]
impl BuiltinTool for LinkProbe {
    fn name(&self) -> &'static str {
        kubeclaw_coordinator::identity_link::LINK_DEVICE_TOOL
    }
    fn description(&self) -> &'static str {
        "link"
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, _c: &TurnContext, a: Value, _m: CallMeta) -> anyhow::Result<Value> {
        self.0.lock().unwrap().push(a);
        Ok(json!({"code": "LINK-TEST"}))
    }
}

/// Runs the inner provider, but first runs `hook` on its `at`-th call (used to change state between the visible list
/// and the dispatch of a tool call).
struct HookLlm {
    inner: Arc<FakeLlm>,
    calls: std::sync::atomic::AtomicUsize,
    at: usize,
    pool: PgPool,
    revoke_user: String,
}

#[async_trait::async_trait]
impl LlmProvider for HookLlm {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if n == self.at {
            sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
                .bind(&self.revoke_user)
                .execute(&self.pool)
                .await?;
        }
        self.inner.complete(req).await
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    cap: Arc<FakeCapability>,
    jobs: Arc<FakeJobRunner>,
    llm: Arc<FakeLlm>,
    deps: Arc<TurnDeps>,
    /// The arguments of every `kubeclaw/link_device` call that ran.
    link_calls: Arc<Mutex<Vec<Value>>>,
}

fn send_tool() -> McpTool {
    McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    }
}

fn call(id: &str, name: &str, args: Value) -> StreamEvent {
    StreamEvent::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

/// One assistant message making all `calls`.
fn batch(calls: Vec<StreamEvent>) -> Vec<StreamEvent> {
    let mut v = calls;
    v.push(StreamEvent::End {
        stop_reason: "tool_use".into(),
    });
    v
}

fn send_args() -> Value {
    json!({"to": "a", "body": "é"})
}

/// alice on `chan-1` with: capability `mail` (`send` gated, `peek` not), registry tools `reg_gated` (requires_approval),
/// `bg_gated` (background + requires_approval) and `plain`, and the builtin `ping`; all granted (grants ∩ ceiling).
async fn world_with(script: Vec<Vec<StreamEvent>>, timeout: Duration, llm: Option<Arc<dyn LlmProvider>>) -> W {
    world_built(script, timeout, llm, DEFAULT_APPROVAL_MAX_ARGS_BYTES).await
}

async fn world_built(
    script: Vec<Vec<StreamEvent>>,
    timeout: Duration,
    llm: Option<Arc<dyn LlmProvider>>,
    ceiling: usize,
) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    common::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'")
        .execute(&pool)
        .await
        .unwrap();
    insert_tool(&pool, "reg_gated").await;
    insert_tool(&pool, "plain").await;
    insert_background_tool(&pool, "bg_gated", 3600, json!({})).await;
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name IN ('reg_gated', 'bg_gated')")
        .execute(&pool)
        .await
        .unwrap();
    for res in ["capability:mail", "tool:reg_gated", "tool:plain", "tool:bg_gated", "tool:ping", "tool:kubeclaw/link_device"] {
        grant_both(&pool, &t.principal, CHAN, res).await;
    }
    let mut results = HashMap::new();
    let ok = |s: &str| CallResult {
        content: json!([{"type": "text", "text": s}]),
        is_error: false, structured_content: None,
    };
    results.insert("send".to_string(), ok("mail-sent"));
    results.insert("peek".to_string(), ok("peeked"));
    let peek = McpTool {
        name: "peek".into(),
        ..send_tool()
    };
    let cap = Arc::new(FakeCapability::new(vec![send_tool(), peek], results));
    let mut canned = HashMap::new();
    for n in ["reg_gated", "plain"] {
        canned.insert(
            n.to_string(),
            JobResult::Ok(json!({"content": [{"type": "text", "text": format!("{n}-out")}], "isError": false})),
        );
    }
    let jobs = Arc::new(FakeJobRunner::new(canned));
    let sink = Sink::new();
    let fake_llm = Arc::new(FakeLlm::scripted(script));
    let provider: Arc<dyn LlmProvider> = llm.unwrap_or_else(|| fake_llm.clone());
    let mut d = rich_deps(pool.clone(), provider, cap.clone(), sink.clone());
    d.jobs = jobs.clone();
    let link_calls = Arc::new(Mutex::new(Vec::new()));
    d.builtins = vec![Arc::new(Ping), Arc::new(LinkProbe(link_calls.clone()))];
    d.turn_control = Arc::new(TurnControl::default().with_approval_timeout(timeout).with_approval_max_args_bytes(ceiling));
    W {
        pool,
        _g: g,
        alice: t.principal,
        sink,
        cap,
        jobs,
        llm: fake_llm,
        deps: Arc::new(d),
        link_calls,
    }
}

async fn world(script: Vec<Vec<StreamEvent>>) -> W {
    world_with(script, Duration::from_secs(60), None).await
}

/// `world` with the `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` ceiling set to `ceiling`.
async fn world_with_ceiling(script: Vec<Vec<StreamEvent>>, ceiling: usize) -> W {
    world_built(script, Duration::from_secs(60), None, ceiling).await
}

fn owner(w: &W) -> Owner {
    Owner::new(w.alice, NATIVE)
}

fn key(conv: &str) -> SlotKey {
    SlotKey::new(CHAN, conv)
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    turn_id: String,
    conv: String,
}

/// Admits and spawns one turn (kind `kind`) in conversation `conv`; the slot is held for the turn's life.
async fn spawn_turn(w: &W, kind: TurnKind, conv: &str) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = kind;
    ctx.native_identity = Some(NATIVE.to_string());
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission {
            turn_id: turn_id.clone(),
            owner: owner(w),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running {
        handle,
        turn_id,
        conv: conv.to_string(),
    }
}

/// Waits (bounded) for the `n`-th prompt and returns `(code, full text)`.
async fn prompt(w: &W, n: usize) -> (String, String) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(p) = w.sink.prompts().get(n - 1) {
                let text = p.3.clone();
                let code = text.split("/approve ").nth(1).unwrap()[..6].to_string();
                return (code, text);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("prompt {n} never arrived"))
}

async fn decide(w: &W, conv: &str, code: &str, d: Decision) -> Result<(), kubeclaw_coordinator::turn::approval::NoMatch> {
    common::decide_code(&w.deps, &key(conv), &owner(w), code, d).await
}

/// Joins the turn and asserts nothing is left pending (test 15, applied to every test).
async fn finish(w: &W, r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
    assert!(
        !w.deps.turn_control.approvals().pending(&key(&r.conv)),
        "no pending approval may outlive its turn"
    );
}

type AuditRow = (String, String, String, String, Option<String>, Option<String>);

async fn approval_audit(pool: &PgPool) -> Vec<AuditRow> {
    sqlx::query_as(
        "SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn reasons(rows: &[AuditRow]) -> Vec<&str> {
    rows.iter().map(|r| r.3.as_str()).collect()
}

/// How many times the capability's `send` tool was actually called (`calls()` is `(endpoint, token, tool)`).
fn sends(w: &W) -> usize {
    w.cap.calls().iter().filter(|(_, _, t)| t == "send").count()
}

fn text_of(w: &W, req_idx: usize, id: &str) -> String {
    result_text(&w.llm.requests()[req_idx], id)
}

fn is_error_of(w: &W, req_idx: usize, id: &str) -> bool {
    common::result_block(&w.llm.requests()[req_idx], id)["is_error"].as_bool().unwrap_or(false)
}

const DECLINED: &str = "The user declined this tool call.";
const EXPIRED: &str = "This tool call was not approved before the approval request expired.";
const NO_USER: &str = "This tool requires approval but no user is present to approve it.";
const TOO_LARGE: &str = "This tool call needs approval but its arguments are too large to review.";
const NOT_DELIVERED: &str = "The approval request could not be delivered to the user, so the tool call was not run.";

#[tokio::test]
async fn approve_runs_the_tool_with_the_approved_args_and_audits() {
    let log = shared_log_buf();
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    let (running, fresh, conv, _) = w.sink.prompts()[0].clone();
    assert_eq!((running.as_str(), conv.as_str()), (r.turn_id.as_str(), "c1"));
    assert_ne!(fresh, r.turn_id, "the prompt rides a fresh turn id");
    // The prompt is the renderer's output for exactly the arguments the model sent.
    let canon = canonical_args(&send_args());
    // Full-text equality, with the (clock-dependent) HH:MM:SS expiry token normalised on both sides.
    let norm = |t: &str| {
        let at = t.find("expires at ").expect("expiry line") + "expires at ".len();
        format!("{}XX:XX:XX{}", &t[..at], &t[at + 8..])
    };
    assert_eq!(norm(&text), norm(&render_prompt("mail__send", &canon, &code, chrono::Utc::now(), 60)));
    assert!(sends(&w) == 0, "nothing ran before the decision");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;

    assert_eq!(sends(&w), 1);
    let seen: Vec<Value> = w.cap.arguments().into_iter().map(|(_, a)| a).collect();
    assert_eq!(seen, vec![send_args()], "dispatched args equal the model's value");
    assert!(text_of(&w, 1, "c1").contains("mail-sent"), "the model got the tool output");
    let rows = approval_audit(&w.pool).await;
    assert_eq!(rows.len(), 1);
    let (res, verb, verdict, reason, turn, via) = rows[0].clone();
    assert_eq!((res.as_str(), verb.as_str(), verdict.as_str(), reason.as_str()), ("approval:mail__send", "invoke", "allow", "approved"));
    assert_eq!(turn.as_deref(), Some(w.sink.prompts()[0].0.as_str()));
    assert_eq!(via.as_deref(), Some("channel:chan-1"));
    // Neither the code nor the arguments reach the logs (INFO and above are captured).
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(!logs.contains(&code) && !logs.contains("\"to\":\"a\""), "code/args leaked into logs");
}

#[tokio::test]
async fn deny_refuses_with_the_declined_text_and_does_not_call() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Deny).await, Ok(()));
    finish(&w, r).await;
    assert!(sends(&w) == 0);
    assert_eq!(text_of(&w, 1, "c1"), DECLINED);
    assert!(is_error_of(&w, 1, "c1"));
    let rows = approval_audit(&w.pool).await;
    assert_eq!((reasons(&rows), rows[0].2.as_str()), (vec!["declined"], "deny"));
    assert_eq!(w.sink.last_failure_codes(), ["approval_declined"]);
}

#[tokio::test]
async fn timeout_expires() {
    let w = world_with(
        vec![batch(vec![call("c1", "mail__send", send_args())]), done()],
        Duration::from_millis(200),
        None,
    )
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await; // the turn ends on its own: the wait is bounded by the timeout
    assert!(sends(&w) == 0);
    assert_eq!(text_of(&w, 1, "c1"), EXPIRED);
    assert!(is_error_of(&w, 1, "c1"));
    let rows = approval_audit(&w.pool).await;
    assert_eq!((reasons(&rows), rows[0].2.as_str()), (vec!["expired"], "deny"));
    assert!(!w.deps.turn_control.approvals().pending(&key("c1")));
}

#[tokio::test]
async fn wrong_owner_then_right_owner() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    let other = Owner::new(insert_user(&w.pool, "mallory").await, "mallory-native");
    assert!(common::decide_code(&w.deps, &key("c1"), &other, &code, Decision::Approve).await.is_err());
    assert!(w.deps.turn_control.approvals().pending(&key("c1")), "the entry survives a wrong owner");
    assert!(!r.handle.is_finished(), "the turn is still waiting");
    assert!(sends(&w) == 0);
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert!(sends(&w) > 0, "the right owner's approval ran the tool");
}

#[tokio::test]
async fn second_decide_is_no_match_after_approval() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    assert!(decide(&w, "c1", &code, Decision::Approve).await.is_err());
    assert!(decide(&w, "c1", &code, Decision::Deny).await.is_err());
    finish(&w, r).await;
    assert_eq!(sends(&w), 1);
}

#[tokio::test]
async fn cancel_while_pending() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    let report = w.deps.turn_control.cancel_for_owner(&key("c1"), &owner(&w), Canceller::Principal(w.alice));
    assert!(report.running);
    let turn_id = r.turn_id.clone();
    finish(&w, r).await;
    assert!(decide(&w, "c1", &code, Decision::Approve).await.is_err(), "a later /approve gets the no-match path");
    assert!(sends(&w) == 0);
    assert!(w.sink.ends.lock().unwrap().iter().any(|(t, c)| *t == turn_id && c.as_deref() == Some(TURN_CANCELLED_CODE)));
    assert!(approval_audit(&w.pool).await.is_empty(), "a cancel writes no approval row");
}

/// R8 fix wave I3: the row is decided `approved` (by any replica) and the turn is cancelled before its gate read the decision (the gate
/// polls its row, so the cancel wins). The tool does not run; the row stays `approved`; the audit log says `approved_not_run`, once.
#[tokio::test]
async fn an_approval_the_gate_never_read_is_recorded_as_approved_not_run_and_the_tool_does_not_run() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let _ = prompt(&w, 1).await;
    let id: uuid::Uuid = sqlx::query_scalar("SELECT id FROM approval_request").fetch_one(&w.pool).await.unwrap();
    assert!(kubeclaw_store::approval_request::resolve_row(&w.pool, id, "approved", "channel").await.unwrap());
    let report = w.deps.turn_control.cancel_for_owner(&key("c1"), &owner(&w), Canceller::Principal(w.alice));
    assert!(report.running);
    finish(&w, r).await;
    let got = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let a = approval_audit(&w.pool).await;
            if !a.is_empty() {
                return a;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("no approved_not_run audit row");
    assert_eq!(reasons(&got), vec!["approved_not_run"]);
    assert_eq!(got[0].2, "deny", "the call did not run");
    assert_eq!(rows(&w.pool).await, vec![("approved".to_string(), Some("channel".to_string()))], "the row records the decision");
    assert_eq!(sends(&w), 0, "the tool did not run");
}

#[tokio::test]
async fn scheduled_and_task_result_turns_auto_deny() {
    for kind in [TurnKind::Scheduled, TurnKind::TaskResult] {
        let w = world(vec![
            batch(vec![call("c1", "mail__send", send_args()), call("c2", "bg_gated", json!({}))]),
            done(),
        ])
        .await;
        let r = spawn_turn(&w, kind, "c1").await;
        finish(&w, r).await;
        assert_eq!(text_of(&w, 1, "c1"), NO_USER, "{kind:?}");
        assert_eq!(text_of(&w, 1, "c2"), NO_USER, "{kind:?}: the background tool is gated too");
        assert!(w.sink.prompts().is_empty(), "{kind:?}: no prompt for a turn with no user");
        assert!(sends(&w) == 0);
        assert!(w.jobs.started().is_empty(), "{kind:?}: no Job was started");
        let rows = approval_audit(&w.pool).await;
        assert_eq!(reasons(&rows), vec!["no_user", "no_user"], "{kind:?}");
        assert_eq!(w.sink.last_failure_codes(), ["approval_declined", "approval_declined"], "{kind:?}");
    }
}

#[tokio::test]
async fn flagged_background_tool_starts_only_after_inbound_approval() {
    let w = world(vec![batch(vec![call("c1", "bg_gated", json!({"x": 1}))]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert!(w.jobs.started().is_empty(), "nothing starts before the decision");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.started().len(), 1, "exactly one Job after approval");
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["approved"]);
}

#[tokio::test]
async fn oversized_args_refused_without_a_prompt() {
    // canonical `{"a":"<n x>"}` is n + 8 bytes: 4001 is refused, 4000 is prompted.
    let big = json!({"to": "x".repeat(3992)});
    let edge = json!({"a": "y".repeat(3992)});
    assert_eq!((canonical_args(&big).len(), canonical_args(&edge).len()), (4001, 4000));
    let w = world(vec![
        batch(vec![call("c1", "mail__send", big), call("c2", "reg_gated", edge)]),
        done(),
    ])
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("reg_gated"), "only the 4000-byte call was prompted");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 1);
    assert_eq!(text_of(&w, 1, "c1"), TOO_LARGE);
    assert!(text_of(&w, 1, "c2").contains("reg_gated-out"));
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["args_too_large", "approved"]);
    assert_eq!(w.sink.last_failure_codes(), ["invalid_call"], "only the oversized call failed (Ruling 4)");
}

#[tokio::test]
async fn a_raised_ceiling_prompts_up_to_it_and_refuses_one_byte_over() {
    // canonical `{"a":"<n x>"}` is n + 8 bytes
    let at = json!({"a": "y".repeat(7992)});
    let over = json!({"to": "x".repeat(7992)});
    assert_eq!((canonical_args(&at).len(), canonical_args(&over).len()), (8000, 8001));
    let w = world_with_ceiling(
        vec![batch(vec![call("c1", "mail__send", over), call("c2", "reg_gated", at.clone())]), done()],
        8000,
    )
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("reg_gated") && text.contains(&"y".repeat(7992)), "the 8000-byte call is prompted with its full arguments");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 1, "no prompt for the call over the ceiling");
    assert_eq!(text_of(&w, 1, "c1"), TOO_LARGE);
    assert!(text_of(&w, 1, "c2").contains("reg_gated-out"), "the approved call ran");
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["args_too_large", "approved"]);
    assert_eq!(w.sink.last_failure_codes(), ["invalid_call"]);
}

#[tokio::test]
async fn the_ceiling_counts_bytes_not_characters() {
    // 2667 three-byte characters: 8001 bytes of string, 8009 canonical
    let multi = json!({"a": "€".repeat(2667)});
    assert!(canonical_args(&multi).len() > 8000);
    assert!(canonical_args(&multi).chars().count() < 8000);
    let w = world_with_ceiling(vec![batch(vec![call("c1", "reg_gated", multi)]), done()], 8000).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert!(w.sink.prompts().is_empty());
    assert_eq!(text_of(&w, 1, "c1"), TOO_LARGE);
}

#[tokio::test]
async fn the_default_ceiling_still_refuses_what_a_raised_one_allows() {
    let mid = json!({"a": "y".repeat(5992)}); // 6000 canonical bytes
    let w = world(vec![batch(vec![call("c1", "reg_gated", mid)]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert!(w.sink.prompts().is_empty(), "default 4000: no prompt");
    assert_eq!(text_of(&w, 1, "c1"), TOO_LARGE);
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["args_too_large"]);
}

#[tokio::test]
async fn prompt_failed_for_every_non_delivered_outcome() {
    let outcomes = [
        RouteOutcome::Dropped,
        RouteOutcome::Deduped,
        RouteOutcome::Buffered,
        RouteOutcome::UnknownInstance,
    ];
    let mut script = Vec::new();
    for i in 0..outcomes.len() {
        script.push(batch(vec![call(&format!("c{i}"), "mail__send", send_args())]));
        script.push(done());
    }
    let w = world_with(script, Duration::from_secs(60), None).await; // a wait would last the full 60 s
    let started = std::time::Instant::now();
    for (i, o) in outcomes.iter().enumerate() {
        w.sink.set_outcome(o.clone());
        let r = spawn_turn(&w, TurnKind::Inbound, &format!("conv-{i}")).await;
        finish(&w, r).await;
        assert_eq!(text_of(&w, 2 * i + 1, &format!("c{i}")), NOT_DELIVERED, "{o:?}");
    }
    assert!(started.elapsed() < Duration::from_secs(30), "no outcome waited for a decision");
    assert!(sends(&w) == 0);
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["prompt_failed"; 4]);
}

#[tokio::test]
async fn repeat_declined_does_not_prompt_again() {
    let w = world(vec![
        batch(vec![
            call("c1", "mail__send", send_args()),
            call("c2", "mail__send", send_args()),
            call("c3", "reg_gated", json!({})),
        ]),
        done(),
        batch(vec![call("c4", "mail__send", send_args())]),
        done(),
    ])
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Deny).await, Ok(()));
    let (code2, text2) = prompt(&w, 2).await; // the different flagged tool still prompts
    assert!(text2.contains("reg_gated"));
    assert_eq!(decide(&w, "c1", &code2, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 2, "the repeat of the declined tool was not prompted");
    assert_eq!(text_of(&w, 1, "c1"), DECLINED);
    assert_eq!(text_of(&w, 1, "c2"), DECLINED, "the same text as the first refusal");
    assert!(text_of(&w, 1, "c3").contains("reg_gated-out"));
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["declined", "repeat_declined", "approved"]);

    // A following turn prompts again.
    let r2 = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code3, _) = prompt(&w, 3).await;
    assert_eq!(decide(&w, "c1", &code3, Decision::Deny).await, Ok(()));
    finish(&w, r2).await;
    assert_eq!(w.sink.prompts().len(), 3);
}

#[tokio::test]
async fn audit_insert_failure_on_approved_leaves_it_pending_and_does_not_run_the_tool() {
    let w = world_with(vec![batch(vec![call("c1", "mail__send", send_args())]), done()], Duration::from_secs(2), None).await;
    // Only approval rows fail: a trigger in this test's own database (the fixture is per test).
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_approval_rows() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'no approval rows'; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER refuse_approval_rows BEFORE INSERT ON authz_audit FOR EACH ROW \
         WHEN (NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_approval_rows();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    // The decision and its audit row are one transaction: the failed audit write fails the decision (the chat failure text), the row
    // stays pending, and the deadline ends the wait without running the tool.
    assert!(decide(&w, "c1", &code, Decision::Approve).await.is_err());
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), EXPIRED);
    assert!(is_error_of(&w, 1, "c1"));
    assert!(sends(&w) == 0, "the tool did not run");
}

#[tokio::test]
async fn quota_authz_and_schema_refusals_never_prompt() {
    let script = vec![
        batch(vec![call("c1", "mail__send", json!({}))]), // schema: `to` is required
        done(),
        batch(vec![call("c2", "mail__send", send_args())]), // quota exhausted
        done(),
        batch(vec![call("c3", "mail__send", send_args())]), // grant revoked after the listing
        done(),
    ];
    // The revoke hook is armed at the 5th LLM call (the 3rd turn's first); the user id is known only after seeding, so
    // build the world with a placeholder provider, then swap in the hook provider.
    let mut w = world(script.clone()).await;
    let hook = Arc::new(HookLlm {
        inner: Arc::new(FakeLlm::scripted(script)),
        calls: Default::default(),
        at: 5,
        pool: w.pool.clone(),
        revoke_user: w.alice.0.to_string(),
    });
    let mut d = rich_deps(w.pool.clone(), hook.clone(), w.cap.clone(), w.sink.clone());
    d.jobs = w.jobs.clone();
    d.turn_control = w.deps.turn_control.clone();
    w.deps = Arc::new(d);

    let r = spawn_turn(&w, TurnKind::Inbound, "k1").await;
    finish(&w, r).await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 0, 1, 0)")
        .bind(w.alice.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let r = spawn_turn(&w, TurnKind::Inbound, "k2").await;
    finish(&w, r).await;
    sqlx::query("DELETE FROM quota_bucket WHERE principal = $1").bind(w.alice.0).execute(&w.pool).await.unwrap();
    let r = spawn_turn(&w, TurnKind::Inbound, "k3").await;
    finish(&w, r).await;

    // Positive controls: each call really was refused for its OWN reason (not silently dropped).
    let reqs = hook.inner.requests();
    let block = |i: usize, id: &str| common::result_block(&reqs[i], id);
    assert_eq!(block(1, "c1")["is_error"], true);
    assert!(result_text(&reqs[1], "c1").contains("to"), "schema refusal names the argument");
    assert!(result_text(&reqs[3], "c2").starts_with("quota exceeded for tool_invocation"));
    assert!(result_text(&reqs[5], "c3").contains("no longer authorized"));
    assert!(w.sink.prompts().is_empty(), "no refusal reached the approval prompt");
    assert!(sends(&w) == 0);
    assert!(approval_audit(&w.pool).await.is_empty());
}

#[tokio::test]
async fn builtin_and_ungated_capability_tool_never_prompt() {
    let w = world(vec![
        batch(vec![
            call("c1", "ping", json!({})),
            call("c2", "mail__peek", json!({"to": "a"})),
            call("c3", "plain", json!({})),
        ]),
        done(),
    ])
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert!(w.sink.prompts().is_empty());
    assert!(text_of(&w, 1, "c1").contains("pong"));
    assert!(text_of(&w, 1, "c2").contains("peeked"));
    assert!(text_of(&w, 1, "c3").contains("plain-out"));
    assert!(approval_audit(&w.pool).await.is_empty());
}

#[tokio::test]
async fn no_pending_state_leaks() {
    // Every other test joins through `finish`, which asserts this; here the registry is also empty after each outcome.
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    assert!(!w.deps.turn_control.approvals().pending(&key("c1")));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert!(w.deps.turn_control.approvals().pending(&key("c1")), "positive control: it is pending while waiting");
    assert_eq!(decide(&w, "c1", &code, Decision::Deny).await, Ok(()));
    finish(&w, r).await;
    assert!(!w.deps.turn_control.approvals().pending(&key("c1")));
}

#[tokio::test]
async fn unmatched_approval_tools_item_warns_once_per_listing() {
    use kubeclaw_coordinator::capability::health::CapabilityHealth;
    use kubeclaw_coordinator::turn::tools::visible_tool_list;
    let log = shared_log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    common::insert_channel(&pool, CHAN).await;
    for name in ["logcap", "starcap"] {
        common::seed_capability(&pool, name, "http://x.test/mcp", &[]).await;
        grant_both(&pool, &alice, CHAN, &format!("capability:{name}")).await;
    }
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"ghostitem\", \"send\"]'::jsonb WHERE name = 'logcap'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"*\"]'::jsonb WHERE name = 'starcap'")
        .execute(&pool)
        .await
        .unwrap();
    let ctx = turn_ctx(&pool, alice, CHAN, "c1").await;
    let policy = kubeclaw_policy::SqlPolicyEngine::new(pool.clone());
    let keyring = kubeclaw_broker::KeyRing::generate("t");
    let fake = FakeCapability::new(vec![send_tool()], HashMap::new());
    for _ in 0..2 {
        visible_tool_list(&pool, &policy, &ctx, &[], &fake, Some(&keyring), Duration::from_secs(60), &CapabilityHealth::disabled())
            .await
            .unwrap();
    }
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    let warns: Vec<&str> = logs.lines().filter(|l| l.contains("approval_tools item matches no tool")).collect();
    let for_logcap: Vec<_> = warns.iter().filter(|l| l.contains("logcap") && l.contains("ghostitem")).collect();
    assert_eq!(for_logcap.len(), 2, "one WARN per listing for the unmatched item: {warns:?}");
    assert!(warns.iter().all(|l| l.contains("WARN")));
    assert!(!warns.iter().any(|l| l.contains("starcap") || l.contains("item=send") || l.contains("item=\"send\"")), "{warns:?}");
}

fn tool_image(name: &str) -> String {
    format!("registry.example/{name}@sha256:{}", "0".repeat(64))
}

/// One profile `scan` binding `tool` to `image`; `requires_approval` is omitted when `None`.
fn bind_one(w: &W, tool: &str, image: &str, requires_approval: Option<bool>) {
    let mut profile = json!({"name": "scan", "tools": [{"name": tool, "image": image}]});
    if let Some(r) = requires_approval {
        profile["requires_approval"] = json!(r);
    }
    w.jobs.set_egress_profiles(profiles(json!({"profiles": [profile]})));
}

fn profiles(json: Value) -> Arc<kubeclaw_coordinator::egress::EgressProfiles> {
    Arc::new(kubeclaw_coordinator::egress::EgressProfiles::parse(&json.to_string()).unwrap())
}

/// Review Focus 4: an unflagged registry tool bound to a `requires_approval` profile is held for /approve.
#[tokio::test]
async fn a_profile_requires_approval_gates_an_unflagged_registry_tool() {
    let w = world(vec![batch(vec![call("c1", "plain", json!({"x": 1}))]), done()]).await;
    bind_one(&w, "plain", &tool_image("plain"), Some(true));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("plain"), "{text}");
    assert!(w.jobs.received().is_empty(), "nothing runs before the decision");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 1, "exactly one Job after approval");
    assert!(text_of(&w, 1, "c1").contains("plain-out"));
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["approved"]);
}

#[tokio::test]
async fn a_profile_without_requires_approval_leaves_an_unflagged_tool_ungated() {
    let w = world(vec![batch(vec![call("c1", "plain", json!({}))]), done()]).await;
    bind_one(&w, "plain", &tool_image("plain"), Some(false));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert!(w.sink.prompts().is_empty(), "no prompt");
    assert_eq!(w.jobs.received().len(), 1);
    assert!(approval_audit(&w.pool).await.is_empty());
}

/// A scheduled turn has no user: the profile gate auto-denies exactly like the manifest gate (ruling 10).
#[tokio::test]
async fn a_profile_gated_tool_auto_denies_on_a_turn_with_no_user() {
    let w = world(vec![batch(vec![call("c1", "plain", json!({}))]), done()]).await;
    bind_one(&w, "plain", &tool_image("plain"), Some(true));
    let r = spawn_turn(&w, TurnKind::Scheduled, "c1").await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), NO_USER);
    assert!(w.jobs.received().is_empty());
}

/// Review Focus 1: a bound name with a different registered image fails closed BEFORE any prompt, with the P9 text.
#[tokio::test]
async fn an_image_mismatch_fails_before_any_prompt_and_runs_nothing() {
    let log = shared_log_buf();
    // `reg_gated` is flagged requires_approval, so without the new check it WOULD prompt: the mismatch pre-empts it.
    let w = world(vec![
        batch(vec![call("c1", "reg_gated", json!({})), call("c2", "plain", json!({}))]),
        done(),
    ])
    .await;
    w.jobs.set_egress_profiles(profiles(json!({"profiles": [
        {"name": "scan", "tools": [{"name": "reg_gated", "image": "registry.example/other@sha256:11"}]},
        {"name": "scan2", "tools": [{"name": "plain", "image": "registry.example/plain-v2@sha256:22"}]}
    ]})));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let turn = format!("turn_id={} ", r.turn_id);
    finish(&w, r).await;
    assert_eq!(
        text_of(&w, 1, "c1"),
        "tool 'reg_gated' is bound to egress profile 'scan' but its registered image differs from the operator's binding"
    );
    assert_eq!(
        text_of(&w, 1, "c2"),
        "tool 'plain' is bound to egress profile 'scan2' but its registered image differs from the operator's binding"
    );
    assert!(is_error_of(&w, 1, "c1") && is_error_of(&w, 1, "c2"));
    assert_eq!(w.sink.last_failure_codes(), ["not_permitted", "not_permitted"]);
    assert!(w.sink.prompts().is_empty(), "no approval prompt for a mismatched image");
    assert!(w.jobs.received().is_empty(), "no Job ran");
    assert!(approval_audit(&w.pool).await.is_empty(), "a mismatch is not an approval decision");
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    // The log buffer is process-global (another test refuses `plain` for a mismatch too), so count per turn and tool: exactly one
    // WARN for each refused call.
    for tool in ["reg_gated", "plain"] {
        let msg = "egress profile image mismatch: tool call refused";
        let needle = format!("tool={tool} ");
        let n = logs.lines().filter(|l| l.contains(msg) && l.contains(&needle) && l.contains(&turn)).count();
        assert_eq!(n, 1, "WARN lines for {tool}");
    }
    // Positive control: the same world with the matching image runs `plain` (ungated); `reg_gated` is tested below.
    let ok = world(vec![batch(vec![call("c1", "plain", json!({}))]), done()]).await;
    ok.jobs.set_egress_profiles(profiles(json!({"profiles": [
        {"name": "scan2", "tools": [{"name": "plain", "image": tool_image("plain")}]}
    ]})));
    let r = spawn_turn(&ok, TurnKind::Inbound, "c1").await;
    finish(&ok, r).await;
    assert_eq!(ok.jobs.received().len(), 1, "a matching image runs");
    assert!(ok.sink.last_failure_codes().is_empty(), "positive control: a matched image records no failure");
}

/// Review Focus 1: a mismatched BACKGROUND tool creates no task row, no start and no prompt.
#[tokio::test]
async fn a_mismatched_background_tool_creates_no_task_and_no_prompt() {
    let w = world(vec![batch(vec![call("c1", "bg_gated", json!({"x": 1}))]), done()]).await;
    bind_one(&w, "bg_gated", "registry.example/not-it@sha256:33", None);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert!(text_of(&w, 1, "c1").starts_with("tool 'bg_gated' is bound to egress profile 'scan' but"));
    assert!(w.sink.prompts().is_empty());
    assert!(w.jobs.started().is_empty(), "no background Job was started");
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'job'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(tasks, 0, "no task row was queued");
}

/// Positive control for the mismatch test's zero-prompt assertion: the MATCHED image prompts exactly once.
#[tokio::test]
async fn a_matched_image_on_a_gated_tool_prompts_exactly_once() {
    let w = world(vec![batch(vec![call("c1", "reg_gated", json!({}))]), done()]).await;
    bind_one(&w, "reg_gated", &tool_image("reg_gated"), Some(true));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("reg_gated"), "{text}");
    assert_eq!(w.sink.prompts().len(), 1, "exactly one approval prompt");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 1);
}

/// A changed profiles file (the reload loop installs it into the handle the runner reads) applies to the next call without a restart:
/// a binding that gained `requires_approval` prompts, a removed binding runs unprofiled and ungated, a binding moved to another image
/// refuses the next call with the P9 text before any Job.
#[tokio::test]
async fn a_reloaded_profile_applies_to_the_next_call() {
    let w = world(vec![
        batch(vec![call("c1", "plain", json!({}))]),
        done(),
        batch(vec![call("c2", "plain", json!({}))]),
        done(),
        batch(vec![call("c3", "plain", json!({}))]),
        done(),
    ])
    .await;
    bind_one(&w, "plain", &tool_image("plain"), Some(true));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 1);
    // The binding is removed: the next call runs without a prompt.
    w.jobs.set_egress_profiles(profiles(json!({"profiles": []})));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 1, "no second prompt");
    assert_eq!(w.jobs.received().len(), 2);
    // The binding moves to another image: the next call is refused with the P9 text and runs nothing.
    bind_one(&w, "plain", "registry.example/plain-v2@sha256:22", None);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 2, "no Job for the mismatched image");
    assert_eq!(
        text_of(&w, 5, "c3"),
        "tool 'plain' is bound to egress profile 'scan' but its registered image differs from the operator's binding"
    );
    assert_eq!(w.sink.prompts().len(), 1);
}

const UNBOUND_PLAIN: &str =
    "tool 'plain' has network: profile but no egress profile binds it; the operator must bind it before the tool can run";

async fn declare_network(w: &W, tool: &str, requires_approval: bool) {
    sqlx::query("UPDATE tool_manifest SET network = 'profile', requires_approval = $2 WHERE name = $1")
        .bind(tool)
        .bind(requires_approval)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A tool that declares `network: "profile"` with no binding is refused at admission with the model-visible reason: no prompt (even
/// for a flagged tool), no Job, no audit row, one WARN. Once a binding names it, the next call prompts (the manifest flag) and runs.
#[tokio::test]
async fn a_tool_that_declares_network_profile_is_refused_before_any_prompt_until_it_is_bound() {
    let log = shared_log_buf();
    let w = world(vec![
        batch(vec![call("c1", "plain", json!({}))]),
        done(),
        batch(vec![call("c2", "plain", json!({}))]),
        done(),
    ])
    .await;
    declare_network(&w, "plain", true).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let turn = format!("turn_id={}", r.turn_id);
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), UNBOUND_PLAIN);
    assert!(is_error_of(&w, 1, "c1"));
    assert_eq!(w.sink.last_failure_codes(), ["tool_unavailable"]);
    assert!(w.sink.prompts().is_empty(), "no approval prompt for a call that cannot run");
    assert!(w.jobs.received().is_empty(), "no Job ran");
    assert!(approval_audit(&w.pool).await.is_empty(), "a missing binding is not an approval decision");
    let logs = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    let msg = "a tool that declares network: profile has no egress profile binding: tool call refused";
    // The log buffer is process-global: count this turn's lines only.
    let n = logs
        .lines()
        .filter(|l| l.contains(msg) && l.contains("WARN"))
        .filter(|l| l.split_whitespace().any(|f| f == turn) && l.split_whitespace().any(|f| f == "tool=plain"))
        .count();
    assert_eq!(n, 1, "one WARN for the refused call");
    // The operator binds it: the next call is gated by the manifest flag only, and runs after approval.
    bind_one(&w, "plain", &tool_image("plain"), Some(false));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 1, "exactly one prompt");
    assert_eq!(w.jobs.received().len(), 1, "the bound call runs");
}

/// A reload that removes the binding of a declaring tool refuses its next call before any prompt or Job (an undeclared tool would run
/// unprofiled instead, `a_reloaded_profile_applies_to_the_next_call`).
#[tokio::test]
async fn a_reload_that_removes_a_declaring_tools_binding_refuses_the_next_call() {
    let w = world(vec![
        batch(vec![call("c1", "plain", json!({}))]),
        done(),
        batch(vec![call("c2", "plain", json!({}))]),
        done(),
    ])
    .await;
    declare_network(&w, "plain", false).await;
    bind_one(&w, "plain", &tool_image("plain"), Some(false));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 1, "bound: the call runs");
    assert!(w.sink.last_failure_codes().is_empty());
    w.jobs.set_egress_profiles(profiles(json!({"profiles": []})));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 3, "c2"), UNBOUND_PLAIN);
    assert_eq!(w.sink.last_failure_codes(), ["tool_unavailable"]);
    assert!(w.sink.prompts().is_empty(), "no prompt");
    assert_eq!(w.jobs.received().len(), 1, "no Job for the refused call");
}

/// A declaring BACKGROUND tool with no binding creates no task row, no start and no prompt.
#[tokio::test]
async fn a_declaring_background_tool_without_a_binding_creates_no_task() {
    let w = world(vec![batch(vec![call("c1", "bg_gated", json!({"x": 1}))]), done()]).await;
    declare_network(&w, "bg_gated", true).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(
        text_of(&w, 1, "c1"),
        "tool 'bg_gated' has network: profile but no egress profile binds it; the operator must bind it before the tool can run"
    );
    assert!(w.sink.prompts().is_empty());
    assert!(w.jobs.started().is_empty(), "no background Job was started");
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'job'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(tasks, 0, "no task row was queued");
}

/// At startup and after each applied reload the coordinator names every declaring tool that no binding names, once each; a bound one
/// and an undeclared one are not named.
#[tokio::test]
async fn a_declaring_tool_without_a_binding_is_named_at_load() {
    let log = shared_log_buf();
    let w = world(vec![]).await;
    declare_network(&w, "plain", false).await;
    let line = "tool 'plain' declares network: profile but no egress profile binds it; its calls are refused until one does";
    let count = |needle: &str| {
        String::from_utf8_lossy(&log.lock().unwrap()).lines().filter(|l| l.contains(needle) && l.contains("WARN")).count()
    };
    let before = count(line);
    kubeclaw_coordinator::egress_reload::log_unbound_declared(&w.pool, &kubeclaw_coordinator::egress::EgressProfiles::default()).await;
    assert_eq!(count(line), before + 1, "one line for the unbound declaring tool");
    assert_eq!(count("tool 'reg_gated' declares network: profile"), 0, "an undeclared tool is never named");
    let bound = profiles(json!({"profiles": [{"name": "scan", "tools": [{"name": "plain", "image": tool_image("plain")}]}]}));
    kubeclaw_coordinator::egress_reload::log_unbound_declared(&w.pool, &bound).await;
    assert_eq!(count(line), before + 1, "a bound tool is not named");
}

const CHANGED_PLAIN: &str =
    "the operator's egress profile for 'reg_gated' changed while this call was being started; call the tool again";

/// Admission/spawn consistency, end to end: a call admitted (and approved) under one profile version reaches the runner with that gate;
/// a reload while its approval is pending changes the profile, so the runner refuses it with the changed text and runs nothing.
#[tokio::test]
async fn a_reload_during_a_pending_approval_refuses_the_call_at_spawn() {
    let w = world(vec![batch(vec![call("c1", "reg_gated", json!({}))]), done()]).await;
    bind_one(&w, "reg_gated", &tool_image("reg_gated"), Some(false));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    // The reload lands while the (manifest) approval is pending: the profile now forces approval, so its gate differs.
    bind_one(&w, "reg_gated", &tool_image("reg_gated"), Some(true));
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert!(w.jobs.received().is_empty(), "no Job ran");
    assert_eq!(text_of(&w, 1, "c1"), format!("tool exited 1: {CHANGED_PLAIN}"));
    // Control: the same reload to an EQUAL file runs the call.
    let ok = world(vec![batch(vec![call("c1", "reg_gated", json!({}))]), done()]).await;
    bind_one(&ok, "reg_gated", &tool_image("reg_gated"), Some(false));
    let r = spawn_turn(&ok, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&ok, 1).await;
    bind_one(&ok, "reg_gated", &tool_image("reg_gated"), Some(false));
    assert_eq!(decide(&ok, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&ok, r).await;
    assert_eq!(ok.jobs.received().len(), 1, "an unchanged profile runs the call");
}

/// The same for a background tool: the start is refused by the runner and no background Job is started.
#[tokio::test]
async fn a_reload_during_a_pending_approval_refuses_a_background_start() {
    let w = world(vec![batch(vec![call("c1", "bg_gated", json!({"x": 1}))]), done()]).await;
    bind_one(&w, "bg_gated", &tool_image("bg_gated"), None);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    w.jobs.set_egress_profiles(profiles(json!({"profiles": []})));
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert!(w.jobs.started().is_empty(), "no background Job was started");
}

/// A binding that lists the old and the new image of a rollout binds a tool registered with either: the profile applies (here its
/// forced approval prompts), and an image outside the list still fails closed.
#[tokio::test]
async fn an_images_binding_admits_both_images_of_a_rollout() {
    let w = world(vec![batch(vec![call("c1", "plain", json!({}))]), done()]).await;
    w.jobs.set_egress_profiles(profiles(json!({"profiles": [{"name": "scan", "requires_approval": true, "tools": [
        {"name": "plain", "images": ["registry.example/plain-old@sha256:11", tool_image("plain")]}
    ]}]})));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("plain"), "{text}");
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.received().len(), 1, "the second listed image runs under the profile");
    let other = world(vec![batch(vec![call("c1", "plain", json!({}))]), done()]).await;
    other.jobs.set_egress_profiles(profiles(json!({"profiles": [{"name": "scan", "tools": [
        {"name": "plain", "images": ["registry.example/plain-old@sha256:11", "registry.example/plain-new@sha256:22"]}
    ]}]})));
    let r = spawn_turn(&other, TurnKind::Inbound, "c1").await;
    finish(&other, r).await;
    assert!(other.jobs.received().is_empty(), "an unlisted image runs nothing");
    assert!(text_of(&other, 1, "c1").starts_with("tool 'plain' is bound to egress profile 'scan' but"));
}

/// Positive control for the background mismatch test's zero-task assertion: a MATCHED bg tool queues one task row.
#[tokio::test]
async fn a_matched_background_tool_queues_exactly_one_task_row() {
    let w = world(vec![batch(vec![call("c1", "bg_gated", json!({"x": 1}))]), done()]).await;
    bind_one(&w, "bg_gated", &tool_image("bg_gated"), None);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(w.jobs.started().len(), 1, "the background Job started");
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'job'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(tasks, 1, "exactly one task row was queued");
}


// ---- Stored approval rows and structured frames (docs/specs/2026-11-20-v2-structured-approvals.md 4.3) ----

fn features_on(w: &W) {
    w.sink.approvals.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Waits (bounded) for the `n`-th approval frame.
async fn request(w: &W, n: usize) -> ApprovalRequest {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if let Some(r) = w.sink.requests.lock().unwrap().get(n - 1) {
                return r.2.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("approval frame {n} never arrived"))
}

fn approval_id(req: &ApprovalRequest) -> uuid::Uuid {
    uuid::Uuid::parse_str(&req.approval.as_ref().expect("frame carries the approval").id).unwrap()
}

/// Waits until the entry is published (visible to the API).
async fn published(w: &W, id: uuid::Uuid) {
    tokio::time::timeout(Duration::from_secs(30), async {
        while w.deps.turn_control.approvals().get(id).is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the approval was never published");
}

/// An API decision as the user API makes it: the row's conditional write, owner check and digest.
async fn decide_api(w: &W, req: &ApprovalRequest, d: Decision) -> LiveOutcome {
    let sha = req.approval.as_ref().unwrap().arguments_sha256.clone();
    common::decide_row(&w.deps, approval_id(req), Decider::Owner(w.alice.0), Check::Api { principal: w.alice.0 }, &sha, d, Surface::Api).await
}

/// The committed row of a decision that was expected to commit.
fn committed(o: LiveOutcome) -> ApprovalRow {
    match o {
        LiveOutcome::Decided(row) => *row,
        other => panic!("expected a committed decision, got {other:?}"),
    }
}

/// `(state, resolution)` of every stored approval, oldest first.
async fn rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT state, resolution FROM approval_request ORDER BY created_at")
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Waits (bounded) until the first stored approval has left `pending` (a cancelled turn's row is closed by its task).
async fn settled_rows(pool: &PgPool) -> Vec<(String, Option<String>)> {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let r = rows(pool).await;
            if !r.is_empty() && r.iter().all(|(s, _)| s != "pending") {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approval row stayed pending")
}

/// The id of the one published approval, waiting (bounded) for it.
async fn pending_id(w: &W) -> uuid::Uuid {
    tokio::time::timeout(HANG, async {
        loop {
            if let Some(v) = w.deps.turn_control.approvals().pending_all().first() {
                return v.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("no approval was published")
}

fn norm_expiry(t: &str) -> String {
    let at = t.find("expires at ").expect("expiry line") + "expires at ".len();
    format!("{}XX:XX:XX{}", &t[..at], &t[at + 8..])
}

#[tokio::test]
async fn session_with_approvals_feature_gets_frame_not_text() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let req = request(&w, 1).await;
    let id = approval_id(&req);
    published(&w, id).await;
    let canon = canonical_args(&send_args());
    assert_eq!(req.arguments_json, canon);
    let approval = req.approval.as_ref().unwrap();
    assert_eq!(approval.arguments_sha256, arguments_sha256(&req.arguments_json));
    assert_eq!((approval.tool.as_str(), approval.state.as_str()), ("mail__send", "pending"));
    let code = req.prompt_text.split("/approve ").nth(1).unwrap()[..6].to_string();
    let expected = render_prompt_asked("mail__send", &canon, &code, chrono::Utc::now(), 60, None, None, &[]);
    assert_eq!(norm_expiry(&req.prompt_text), norm_expiry(&expected));
    let (running, fresh) = {
        let g = w.sink.requests.lock().unwrap();
        (g[0].0.clone(), g[0].1.clone())
    };
    assert_eq!(running, r.turn_id);
    assert_ne!(fresh, running, "the frame rides a fresh turn id");
    assert_eq!(decide(&w, "c1", &code, Decision::Deny).await, Ok(()));
    finish(&w, r).await;
    assert!(w.sink.prompts().is_empty(), "no text prompt is sent to a session with the feature");
}

#[tokio::test]
async fn frame_delivery_failure_is_prompt_failed_and_withdraws_its_row_without_announcing() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    *w.sink.request_outcome.lock().unwrap() = RouteOutcome::Dropped;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), NOT_DELIVERED);
    // The row is written before the prompt (a decision must find it the moment the user sees the code); nobody saw this prompt, so it
    // is withdrawn by id as `cancelled` / `turn_cancelled`, with no audit row of its own.
    assert_eq!(rows(&w.pool).await, vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]);
    assert_eq!(reasons(&approval_audit(&w.pool).await), vec!["prompt_failed"]);
    assert!(w.sink.resolved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_withdrawn_undelivered_row_is_turn_cancelled_leaves_its_sibling_and_is_not_a_restart_cancel() {
    use kubeclaw_coordinator::turn::approval_row::set_test_insert_delay;
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    *w.sink.request_outcome.lock().unwrap() = RouteOutcome::Dropped;
    // The gate's insert is delayed so that a sibling pending row of the same turn can be written first.
    set_test_insert_delay(Some(Duration::from_millis(400)));
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    set_test_insert_delay(None);
    let sibling = kubeclaw_store::approval_request::NewApproval {
        id: uuid::Uuid::new_v4(),
        principal: w.alice.0,
        turn_id: r.turn_id.clone(),
        channel_instance: CHAN.into(),
        conversation_ref: "c1".into(),
        tool: "mail__other".into(),
        source: json!({}),
        reasons: json!([]),
        rewritten_by: None,
        arguments_sha256: "ef".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    };
    kubeclaw_store::approval_request::insert(&w.pool, &sibling).await.unwrap();
    let turn_id = r.turn_id.clone();
    finish(&w, r).await;
    let got: Vec<(String, String, Option<String>)> =
        sqlx::query_as("SELECT tool, state, resolution FROM approval_request ORDER BY created_at").fetch_all(&w.pool).await.unwrap();
    assert_eq!(got.len(), 2, "{got:?}");
    let gate = got.iter().find(|r| r.0 == "mail__send").unwrap();
    let other = got.iter().find(|r| r.0 == "mail__other").unwrap();
    assert_eq!((gate.1.as_str(), gate.2.as_deref()), ("cancelled", Some("turn_cancelled")));
    assert_eq!((other.1.as_str(), other.2.as_deref()), ("pending", None), "a sibling of the turn is untouched");
    assert!(
        kubeclaw_store::approval_request::restart_cancelled_for_turn(&w.pool, &turn_id).await.unwrap().is_empty(),
        "resume must not word a withdrawn prompt as cancelled by a restart"
    );
}

#[tokio::test]
async fn approved_turn_writes_one_row_and_one_audit_row() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    finish(&w, r).await;
    assert_eq!(sends(&w), 1);
    assert_eq!(rows(&w.pool).await, vec![("approved".to_string(), Some("channel".to_string()))]);
    let audit = approval_audit(&w.pool).await;
    assert_eq!(reasons(&audit), vec!["approved"]);
    assert_eq!(audit[0].5.as_deref(), Some("channel:chan-1"));
}

#[tokio::test]
async fn an_api_decision_answers_with_the_committed_row() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let req = request(&w, 1).await;
    published(&w, approval_id(&req)).await;
    let view = ApprovalView::from(&committed(decide_api(&w, &req, Decision::Approve).await));
    assert_eq!((view.state, view.resolution), (ApprovalState::Approved, Some(Resolution::Api)));
    assert!(view.decided_at.is_some());
    finish(&w, r).await;
    assert_eq!(sends(&w), 1);
    let audit = approval_audit(&w.pool).await;
    assert_eq!((reasons(&audit), audit[0].5.as_deref()), (vec!["approved"], Some("api")));
    assert_eq!(rows(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
}

#[tokio::test]
async fn operator_deny_reaches_the_model_and_is_remembered() {
    let w = world(vec![
        batch(vec![call("c1", "mail__send", send_args()), call("c2", "mail__send", send_args())]),
        done(),
    ])
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let _ = prompt(&w, 1).await;
    let id = pending_id(&w).await;
    let admin = PrincipalId(uuid::Uuid::new_v4());
    let sha = w.deps.turn_control.approvals().get(id).expect("published").0.arguments_sha256;
    let row = committed(common::decide_row(&w.deps, id, Decider::Operator, Check::Admin, &sha, Decision::Deny, Surface::Admin(admin)).await);
    assert_eq!((row.state.as_str(), row.resolution.as_deref()), ("denied", Some("admin")));
    finish(&w, r).await;
    const OPERATOR: &str = "An operator declined this tool call.";
    assert_eq!(text_of(&w, 1, "c1"), OPERATOR);
    assert_eq!(text_of(&w, 1, "c2"), OPERATOR, "the repeat gets the same text");
    assert_eq!(w.sink.prompts().len(), 1, "the repeat was not prompted");
    let audit = approval_audit(&w.pool).await;
    assert_eq!(reasons(&audit), vec!["operator_denied", "repeat_declined"]);
    assert_eq!(audit[0].5.as_deref(), Some(format!("admin:{}", admin.0).as_str()));
    assert_eq!(rows(&w.pool).await, vec![("denied".to_string(), Some("admin".to_string()))]);
    assert_eq!(sends(&w), 0);
}

/// Sanity check of the gate against a decider contending at the deadline: the row's conditional writes have one winner (the exact
/// interleavings are forced in `approval_waits.rs`). Real clock: a paused one would auto-advance past the deadline while the row task
/// waits on Postgres.
#[tokio::test]
async fn decision_racing_the_deadline_records_one_outcome() {
    let w = world_with(vec![batch(vec![call("c1", "mail__send", send_args())]), done()], Duration::from_secs(3), None).await;
    features_on(&w);
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let req = request(&w, 1).await;
    let id = approval_id(&req);
    published(&w, id).await;
    let expires = chrono::DateTime::parse_from_rfc3339(&req.approval.as_ref().unwrap().expires_at).unwrap();
    let wait = (expires.with_timezone(&chrono::Utc) - chrono::Utc::now()).to_std().unwrap_or_default();
    tokio::time::sleep(wait.saturating_sub(Duration::from_millis(5))).await;
    tokio::time::timeout(HANG, async {
        loop {
            match decide_api(&w, &req, Decision::Approve).await {
                LiveOutcome::Decided(_) | LiveOutcome::NotPending { .. } => return,
                LiveOutcome::NotFound if w.deps.turn_control.approvals().get(id).is_none() => return,
                _ => tokio::time::sleep(Duration::from_micros(500)).await,
            }
        }
    })
    .await
    .expect("the contending decider hung");
    finish(&w, r).await;
    let rows = rows(&w.pool).await;
    let audit = approval_audit(&w.pool).await;
    assert_eq!((rows.len(), audit.len()), (1, 1), "one row, one audit row: {rows:?} {audit:?}");
    match rows[0].0.as_str() {
        "approved" => {
            assert_eq!(reasons(&audit), vec!["approved"]);
            assert_eq!(sends(&w), 1);
        }
        "expired" => {
            assert_eq!((reasons(&audit), rows[0].1.as_deref()), (vec!["expired"], Some("timeout")));
            assert_eq!(sends(&w), 0);
        }
        other => panic!("unexpected terminal state {other}"),
    }
}

#[tokio::test]
async fn expiry_records_expired_timeout() {
    let w = world_with(
        vec![batch(vec![call("c1", "mail__send", send_args())]), done()],
        Duration::from_millis(200),
        None,
    )
    .await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(rows(&w.pool).await, vec![("expired".to_string(), Some("timeout".to_string()))]);
    let audit = approval_audit(&w.pool).await;
    assert_eq!((reasons(&audit), audit[0].5.as_deref()), (vec!["expired"], Some("channel:chan-1")));
}

#[tokio::test]
async fn cancel_while_pending_marks_the_row_turn_cancelled() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    let report = w.deps.turn_control.cancel_for_owner(&key("c1"), &owner(&w), Canceller::Principal(w.alice));
    assert!(report.running);
    finish(&w, r).await;
    // The cancel drops the gate; the row task, a separate task, then closes the row. Until it has, the row is still `pending` and a
    // decision made now would commit (the call would not run: `approved_not_run`), so wait (bounded) for the recorded state first.
    assert_eq!(settled_rows(&w.pool).await, vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]);
    assert!(decide(&w, "c1", &code, Decision::Approve).await.is_err());
    assert_eq!(settled_rows(&w.pool).await, vec![("cancelled".to_string(), Some("turn_cancelled".to_string()))]);
    assert!(approval_audit(&w.pool).await.is_empty());
    assert_eq!(sends(&w), 0);
}

#[tokio::test]
async fn row_insert_failure_refuses_with_internal_error_and_never_shows_the_prompt() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    sqlx::query("DROP TABLE approval_request CASCADE").execute(&w.pool).await.unwrap();
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), "The approval could not be recorded, so the tool call was not run.");
    assert_eq!(w.sink.last_failure_codes(), ["internal_error"]);
    assert_eq!(sends(&w), 0);
    assert!(approval_audit(&w.pool).await.is_empty(), "the row never existed, so there is no approval audit row");
    // The row is inserted before the prompt, so a failed insert means the user never saw one: no frame, no resolved frame.
    assert!(w.sink.requests.lock().unwrap().is_empty());
    assert!(w.sink.resolved.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_decision_in_the_unpublished_window_resolves_the_approval() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    features_on(&w);
    let mut events = w.deps.turn_control.approvals().subscribe();
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let req = request(&w, 1).await;
    // The row is written before the frame is sent, so a decision made the instant the frame arrives (before the gate publishes the
    // entry) finds it: straight to the store, with no wait for publication.
    let sha = req.approval.as_ref().unwrap().arguments_sha256.clone();
    let fields = kubeclaw_coordinator::turn::approval_decide::Fields::of(Decision::Deny, &Surface::Api, "");
    let live = fields.live(approval_id(&req), Decider::Owner(w.alice.0), Check::Api { principal: w.alice.0 }, Some(&sha));
    let out = kubeclaw_store::approval_request::decide_live(&w.pool, &live).await.expect("decide_live");
    let LiveOutcome::Decided(row) = out else { panic!("the decision found no row: {out:?}") };
    kubeclaw_coordinator::turn::approval_wait::decided_here(&w.deps.turn_control, &w.pool, &row);
    finish(&w, r).await;
    assert_eq!(rows(&w.pool).await, vec![("denied".to_string(), Some("api".to_string()))]);
    assert_eq!(sends(&w), 0);
    let mut resolved = 0;
    let mut created = 0;
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
        match ev {
            ApprovalEvent::Created(_) => created += 1,
            ApprovalEvent::Resolved(_) => resolved += 1,
        }
    }
    assert_eq!(resolved, 1, "announced once");
    assert!(created <= 1, "Created at most once (not at all when the decision beat the publication)");
}

#[tokio::test]
async fn an_approve_whose_audit_write_fails_leaves_the_approval_pending_and_the_tool_does_not_run() {
    let w = world_with(vec![batch(vec![call("c1", "mail__send", send_args())]), done()], Duration::from_secs(2), None).await;
    features_on(&w);
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_approval_rows() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'no approval rows'; END $$ LANGUAGE plpgsql; \
         CREATE TRIGGER refuse_approval_rows BEFORE INSERT ON authz_audit FOR EACH ROW \
         WHEN (NEW.resource LIKE 'approval:%') EXECUTE FUNCTION refuse_approval_rows();",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let req = request(&w, 1).await;
    published(&w, approval_id(&req)).await;
    // The decision and its audit row are one transaction: a failed audit write fails the decision, and the row stays pending.
    let sha = req.approval.as_ref().unwrap().arguments_sha256.clone();
    let fields = kubeclaw_coordinator::turn::approval_decide::Fields::of(Decision::Approve, &Surface::Api, "");
    let live = fields.live(approval_id(&req), Decider::Owner(w.alice.0), Check::Api { principal: w.alice.0 }, Some(&sha));
    assert!(kubeclaw_store::approval_request::decide_live(&w.pool, &live).await.is_err());
    assert_eq!(rows(&w.pool).await, vec![("pending".to_string(), None)]);
    // Nothing approved it, so the deadline ends it and the tool never runs.
    finish(&w, r).await;
    assert_eq!(sends(&w), 0);
    assert_eq!(settled_rows(&w.pool).await, vec![("expired".to_string(), Some("timeout".to_string()))]);
}

#[tokio::test]
async fn events_created_after_publish_then_resolved() {
    let w = world(vec![batch(vec![call("c1", "mail__send", send_args())]), done()]).await;
    let mut events = w.deps.turn_control.approvals().subscribe();
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let created = tokio::time::timeout(HANG, events.recv()).await.expect("no event").unwrap();
    let ApprovalEvent::Created(view) = created else { panic!("first event must be Created, got {created:?}") };
    assert!(w.deps.turn_control.approvals().get(view.id).is_some(), "Created arrives after publish");
    assert_eq!(view.state, ApprovalState::Pending);
    assert!(!w.sink.prompts().is_empty(), "Created arrives after delivery");
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Approve).await, Ok(()));
    let resolved = tokio::time::timeout(HANG, events.recv()).await.expect("no event").unwrap();
    let ApprovalEvent::Resolved(v) = resolved else { panic!("second event must be Resolved, got {resolved:?}") };
    assert_eq!((v.id, v.state, v.resolution), (view.id, ApprovalState::Approved, Some(Resolution::Channel)));
    finish(&w, r).await;
}

#[tokio::test]
async fn frame_and_resolved_sent_only_when_the_feature_is_on() {
    let w = world(vec![
        batch(vec![call("c1", "mail__send", send_args())]),
        done(),
        batch(vec![call("c2", "mail__send", send_args())]),
        done(),
    ])
    .await;
    // Off: the text prompt, and no frames at all.
    let r = spawn_turn(&w, TurnKind::Inbound, "c1").await;
    let (code, _) = prompt(&w, 1).await;
    assert_eq!(decide(&w, "c1", &code, Decision::Deny).await, Ok(()));
    finish(&w, r).await;
    assert!(w.sink.requests.lock().unwrap().is_empty() && w.sink.resolved.lock().unwrap().is_empty());
    // On: the frame instead of text, then the resolved frame.
    features_on(&w);
    let r = spawn_turn(&w, TurnKind::Inbound, "c2").await;
    let req = request(&w, 1).await;
    published(&w, approval_id(&req)).await;
    committed(decide_api(&w, &req, Decision::Deny).await);
    finish(&w, r).await;
    assert_eq!(w.sink.prompts().len(), 1, "no second text prompt");
    let resolved = w.sink.resolved.lock().unwrap().clone();
    assert_eq!(resolved.len(), 1);
    assert_eq!((resolved[0].state.as_str(), resolved[0].resolution.as_str()), ("denied", "api"));
}

// ---- kubeclaw/link_device: refused outside a direct inbound turn, always approved per call ----

const LINK_TURN_KIND: &str = "This tool only works when you ask for it yourself in a direct message; it was not run.";
const LINK_NOT_DIRECT: &str = "This tool only works in a direct conversation; it was not run.";
const LINK: &str = "kubeclaw/link_device";

fn link_args(identity: &str) -> Value {
    json!({"channel_instance": "signal-1", "native_identity": identity})
}

/// `spawn_turn`, with the admitting conversation declared direct or not.
async fn spawn_link_turn(w: &W, kind: TurnKind, conv: &str, direct: bool) -> Running {
    spawn_link_turn_via(w, kind, conv, direct, None).await
}

async fn spawn_link_turn_via(w: &W, kind: TurnKind, conv: &str, direct: bool, via: Option<&str>) -> Running {
    let mut ctx = turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = kind;
    ctx.started_via = via.map(Arc::from);
    ctx.native_identity = Some(NATIVE.to_string());
    ctx.origin = if direct { kubeclaw_coordinator::secrets::resolve::TurnOrigin::direct() } else { Default::default() };
    let turn_id = ctx.turn_id.0.clone();
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission { turn_id: turn_id.clone(), owner: owner(w), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running { handle, turn_id, conv: conv.to_string() }
}

async fn link_refused_audit(pool: &PgPool, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = 'identity:link' AND reason = $1")
        .bind(reason)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn link_device_refused_on_scheduled_task_result_agent_and_background_turns() {
    let agent_kinds = [
        TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: true, depth: 0, nest: false, scope_task: None, budget_root: None },
        TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None },
    ];
    let kinds = [TurnKind::Scheduled, TurnKind::TaskResult, agent_kinds[0], agent_kinds[1]];
    let before = kubeclaw_coordinator::identity_link::refused_count("turn_kind");
    for (i, kind) in kinds.into_iter().enumerate() {
        let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
        // `direct` is true: only the turn kind is what refuses.
        let r = spawn_link_turn(&w, kind, "c1", true).await;
        finish(&w, r).await;
        assert_eq!(text_of(&w, 1, "c1"), LINK_TURN_KIND, "{kind:?}");
        assert!(w.sink.prompts().is_empty(), "{kind:?}: no approval was raised");
        assert!(w.link_calls.lock().unwrap().is_empty(), "{kind:?}: the tool did not run");
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&w.pool).await.unwrap();
        assert_eq!(n, 0, "{kind:?}: no approval row");
        assert_eq!(link_refused_audit(&w.pool, "request_refused;turn_kind").await, 1, "{kind:?}");
        assert!(kubeclaw_coordinator::identity_link::refused_count("turn_kind") > before + i as u64, "counted");
    }
}

#[tokio::test]
async fn link_device_refused_when_not_direct() {
    let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
    let before = kubeclaw_coordinator::identity_link::refused_count("not_direct");
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", false).await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), LINK_NOT_DIRECT);
    assert!(w.sink.prompts().is_empty());
    assert!(w.link_calls.lock().unwrap().is_empty());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
    assert_eq!(link_refused_audit(&w.pool, "request_refused;not_direct").await, 1);
    assert!(kubeclaw_coordinator::identity_link::refused_count("not_direct") > before);
}

#[tokio::test]
async fn link_device_in_a_direct_inbound_turn_parks_for_approval_and_runs_only_when_approved() {
    let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
    let (code, text) = prompt(&w, 1).await;
    assert!(text.contains("This links the device identity alice-phone on signal-1 to your account."), "{text}");
    assert!(w.link_calls.lock().unwrap().is_empty(), "nothing ran before the decision");
    decide(&w, "c1", &code, Decision::Approve).await.unwrap();
    finish(&w, r).await;
    assert_eq!(w.link_calls.lock().unwrap().clone(), vec![link_args("alice-phone")]);
    assert!(text_of(&w, 1, "c1").contains("LINK-TEST"));
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request WHERE reasons @> $1::jsonb")
        .bind(json!([{"kind": "link_device", "identity": kubeclaw_coordinator::identity_link::identity_hash12("signal-1", "alice-phone")}]).to_string())
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the row carries the identity hash");
}

#[tokio::test]
async fn an_approval_for_identity_a_does_not_allow_identity_b_in_the_same_turn() {
    let w = world(vec![
        batch(vec![call("c1", LINK, link_args("alice-phone"))]),
        batch(vec![call("c2", LINK, link_args("mallory-phone"))]),
        done(),
    ])
    .await;
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Approve).await.unwrap();
    // The second call, another identity, raises its own prompt: the first approval does not carry over.
    let (code2, text2) = prompt(&w, 2).await;
    assert!(text2.contains("mallory-phone"), "{text2}");
    assert_ne!(code, code2);
    assert_eq!(w.link_calls.lock().unwrap().clone(), vec![link_args("alice-phone")], "B has not run");
    decide(&w, "c1", &code2, Decision::Deny).await.unwrap();
    finish(&w, r).await;
    assert_eq!(text_of(&w, 2, "c2"), DECLINED);
    assert_eq!(w.link_calls.lock().unwrap().clone(), vec![link_args("alice-phone")]);
}

#[tokio::test]
async fn link_device_does_not_run_when_no_approval_surface_is_reachable() {
    let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
    w.sink.set_outcome(RouteOutcome::Dropped);
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), NOT_DELIVERED);
    assert!(w.link_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_empty_or_wildcard_approval_tools_does_not_remove_the_link_device_gate() {
    for list in ["[]", "[\"*\"]"] {
        let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
        sqlx::query("UPDATE capability_manifest SET approval_tools = $1::jsonb").bind(list).execute(&w.pool).await.unwrap();
        let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
        let (code, _) = prompt(&w, 1).await;
        assert!(w.link_calls.lock().unwrap().is_empty(), "{list}: held for approval");
        decide(&w, "c1", &code, Decision::Deny).await.unwrap();
        finish(&w, r).await;
        assert_eq!(text_of(&w, 1, "c1"), DECLINED, "{list}");
        assert!(w.link_calls.lock().unwrap().is_empty(), "{list}");
    }
}

#[tokio::test]
async fn a_denial_of_one_link_device_identity_does_not_refuse_another() {
    let w = world(vec![
        batch(vec![call("c1", LINK, link_args("mallory-phone"))]),
        batch(vec![call("c2", LINK, link_args("alice-phone"))]),
        done(),
    ])
    .await;
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await.unwrap();
    // The second identity is asked about, not refused from the memory of the first denial.
    let (code2, text2) = prompt(&w, 2).await;
    assert!(text2.contains("alice-phone"), "{text2}");
    decide(&w, "c1", &code2, Decision::Approve).await.unwrap();
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), DECLINED);
    assert_eq!(w.link_calls.lock().unwrap().clone(), vec![link_args("alice-phone")]);
}

const LINK_NOT_PLAIN: &str = "This device identity contains characters or a length that cannot be shown for approval; it was not run.";

#[tokio::test]
async fn link_device_refuses_an_identity_the_card_would_not_show_as_it_is() {
    let cases: [(&str, String, bool); 7] = [
        ("empty", String::new(), false),
        ("64 characters", "9".repeat(64), true),
        ("zero-width space", "+1555000\u{200b}1".to_string(), false),
        ("100 characters", "9".repeat(100), false),
        ("format characters only", "\u{200b}\u{202e}".to_string(), false),
        ("65 characters", "9".repeat(65), false),
        ("ordinary phone-like", "+15550001".to_string(), true),
    ];
    let before = kubeclaw_coordinator::identity_link::refused_count("identity_not_plain");
    for (label, identity, allowed) in cases {
        let w = world(vec![batch(vec![call("c1", LINK, link_args(&identity))]), done()]).await;
        let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
        if allowed {
            let (code, _) = prompt(&w, 1).await;
            decide(&w, "c1", &code, Decision::Deny).await.unwrap();
            finish(&w, r).await;
            assert_eq!(text_of(&w, 1, "c1"), DECLINED, "{label}");
        } else {
            finish(&w, r).await;
            assert_eq!(text_of(&w, 1, "c1"), LINK_NOT_PLAIN, "{label}");
            assert!(w.sink.prompts().is_empty(), "{label}: no approval raised");
            assert_eq!(link_refused_audit(&w.pool, "request_refused;identity_not_plain").await, 1, "{label}");
        }
        assert!(w.link_calls.lock().unwrap().is_empty(), "{label}");
    }
    assert!(kubeclaw_coordinator::identity_link::refused_count("identity_not_plain") >= before + 5);
}

#[tokio::test]
async fn link_device_refused_when_a_capability_started_the_turn() {
    let w = world(vec![batch(vec![call("c1", LINK, link_args("alice-phone"))]), done()]).await;
    let r = spawn_link_turn_via(&w, TurnKind::Inbound, "c1", true, Some("capability:mail")).await;
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), LINK_TURN_KIND);
    assert!(w.sink.prompts().is_empty() && w.link_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_extra_field_does_not_re_prompt_a_declined_link_device_identity() {
    let mut junk = link_args("mallory-phone");
    junk["note"] = json!("please");
    let w = world(vec![
        batch(vec![call("c1", LINK, link_args("mallory-phone"))]),
        batch(vec![call("c2", LINK, junk)]),
        done(),
    ])
    .await;
    let r = spawn_link_turn(&w, TurnKind::Inbound, "c1", true).await;
    let (code, _) = prompt(&w, 1).await;
    decide(&w, "c1", &code, Decision::Deny).await.unwrap();
    finish(&w, r).await;
    assert_eq!(text_of(&w, 1, "c1"), DECLINED);
    assert_eq!(text_of(&w, 2, "c2"), DECLINED, "refused from the first denial");
    assert_eq!(w.sink.prompts().len(), 1, "no second prompt");
    assert!(w.link_calls.lock().unwrap().is_empty());
}
