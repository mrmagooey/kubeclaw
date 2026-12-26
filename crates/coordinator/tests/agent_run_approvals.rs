//! Approvals inside FOREGROUND subagent runs (docs/specs/2026-11-24-v2-agent-run-approvals.md P1-P4, P12, P13): a gated registry tool or a
//! guard `ask` inside a run waits on the parent turn's approval gate, labelled with the run; the per-turn mutex queues concurrent asks;
//! runs without a user (capability-started, scheduled parent) keep refusing. Real `run_turn`, real Postgres, the admin API served over
//! the turns' own `TurnControl`.
//!
//! The model is a `Router`: parent requests and run requests interleave; a run's script is chosen by its task text. Each test uses its own
//! profile name, so the process-global metric counters never overlap between tests.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::approvals_world::{seed_password, Sink, CHAN, HANG, NATIVE, PASSWORD};
use common::{grant_both, grant_role, insert_channel, insert_tool, insert_user, rich_deps, tool_call};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::turn::agent::launcher::{AgentLauncher, AgentRunOutcome, AgentRunRequest, TurnAgentLauncher};
use kubeclaw_coordinator::turn::agent::{run_metrics, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalView, Decision};
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey, TurnControl};
use kubeclaw_coordinator::turn::{run_turn, TurnKind};
use kubeclaw_coordinator::{FakeCapability, RouteOutcome, TurnDeps};
use kubeclaw_proto::channel::ApprovalRequest;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const RUN: &str = "kubeclaw/run_agent";
const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const VIA: &str = "capability:echo";

const DECLINED: &str = "The user declined this tool call.";
const EXPIRED: &str = "This tool call was not approved before the approval request expired.";
const NO_USER: &str = "This tool requires approval but no user is present to approve it.";
const NOT_DELIVERED: &str = "The approval request could not be delivered to the user, so the tool call was not run.";

// ------------------------------------------------------------------------------------------------ the model

struct Router {
    parent: FakeLlm,
    runs: Mutex<HashMap<String, VecDeque<Vec<StreamEvent>>>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
    barrier: Option<tokio::sync::Barrier>,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>) -> Self {
        Router { parent: FakeLlm::scripted(parent), runs: Mutex::default(), run_reqs: Mutex::default(), barrier: None }
    }
    fn run(self, task: &str, turns: Vec<Vec<StreamEvent>>) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), turns.into());
        self
    }
    /// Every run waits here at its FIRST request until `n` runs have arrived.
    fn barrier(mut self, n: usize) -> Self {
        self.barrier = Some(tokio::sync::Barrier::new(n));
        self
    }
    fn run_requests(&self) -> Vec<CompletionRequest> {
        self.run_reqs.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let task = req.messages.first().and_then(|m| m.content.as_str()).unwrap_or_default().to_string();
        let first = req.messages.len() == 1;
        self.run_reqs.lock().unwrap().push(req);
        if first {
            if let Some(b) = &self.barrier {
                b.wait().await;
            }
        }
        let turn = self.runs.lock().unwrap().get_mut(&task).and_then(VecDeque::pop_front);
        let events = turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>())))
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text_turn(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn calls(list: &[(&str, &str, Value)]) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = list
        .iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

fn run_call<'a>(id: &'a str, profile: &str, task: &str) -> (&'a str, &'static str, Value) {
    (id, RUN, json!({"profile": profile, "task": task}))
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    router: Arc<Router>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
    addr: std::net::SocketAddr,
    http: reqwest::Client,
    token: String,
}

/// alice on `chan-1` with `kubeclaw/run_agent`, the registry tools `reg_gated` (requires approval) and `plain`, and an admin API over
/// the turns' `TurnControl`. `guard_ask_for` adds a guard capability whose `on_tool_call` answers `ask` for calls with those tool_use_ids.
async fn world(router: Router, approval_timeout: Duration, guard_ask_for: Option<&[&str]>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    seed_password(&pool, alice).await;
    insert_channel(&pool, CHAN).await;
    for t in ["reg_gated", "plain"] {
        insert_tool(&pool, t).await;
        grant_both(&pool, &alice, CHAN, &format!("tool:{t}")).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'reg_gated'").execute(&pool).await.unwrap();
    grant_both(&pool, &alice, CHAN, "tool:kubeclaw/run_agent").await;
    let out = |n: &str| JobResult::Ok(json!({"content": [{"type": "text", "text": format!("{n}-out")}], "isError": false}));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from([("reg_gated".to_string(), out("reg_gated")), ("plain".to_string(), out("plain"))])));
    let mut cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    if let Some(ids) = guard_ask_for {
        common::seed_capability(&pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
        grant_both(&pool, &alice, CHAN, "capability:guard").await;
        cap = cap
            .with_endpoint_answer(GUARD_URL, CALL_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, Some(json!({"kubeclaw/verdict": "ask"})))
            .with_verdict_only_for(ids);
    }
    let cap = Arc::new(cap);
    let router = Arc::new(router);
    let sink = Arc::new(Sink::default());
    let mut d = rich_deps(pool.clone(), router.clone(), cap, sink.clone());
    d.jobs = jobs.clone();
    let turns = Arc::new(TurnControl::default().with_approval_timeout(approval_timeout));
    d.turn_control = turns.clone();
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    let token = common::http_login(addr, "alice", PASSWORD).await;
    W { pool, _g: g, alice, sink, router, jobs, deps: Arc::new(d), addr, http: reqwest::Client::new(), token }
}

/// A profile `name` allowed to alice, with a run timeout of `timeout_seconds`.
async fn add_profile(w: &W, name: &str, timeout_seconds: i32) {
    agent_profile::put(
        &w.pool,
        &AgentProfile {
            name: name.to_string(),
            description: format!("the {name} profile"),
            system_prompt: "Be brief.".to_string(),
            model: None,
            tools: vec!["*".to_string()],
            max_iterations: 10,
            max_output_tokens: None,
            timeout_seconds,
            default_deadline_seconds: 3600,
            thinking_budget_tokens: None,
            modes: AgentMode::Both,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    grant_both(&w.pool, &w.alice, CHAN, &format!("agent:{name}")).await;
}

fn key(conv: &str) -> SlotKey {
    SlotKey::new(CHAN, conv)
}

struct Running {
    handle: tokio::task::JoinHandle<anyhow::Result<RouteOutcome>>,
    conv: String,
}

/// Admits and spawns one turn of `kind` in conversation `conv`.
async fn spawn_turn(w: &W, kind: TurnKind, conv: &str) -> Running {
    let mut ctx = common::turn_ctx(&w.pool, w.alice, CHAN, conv).await;
    ctx.kind = kind;
    ctx.native_identity = Some(NATIVE.to_string());
    let slot = match w.deps.turn_control.enter(
        key(conv),
        Admission { turn_id: ctx.turn_id.0.clone(), owner: Owner::new(w.alice, NATIVE), idempotency_key: None },
    ) {
        Entered::Running(g) => g,
        _ => panic!("the conversation was expected to be idle"),
    };
    let deps = w.deps.clone();
    let handle = tokio::spawn(async move {
        let _slot = slot;
        run_turn(&deps, ctx, Some("go".into()), Vec::new()).await
    });
    Running { handle, conv: conv.to_string() }
}

async fn finish(w: &W, r: Running) {
    tokio::time::timeout(HANG, r.handle).await.expect("turn hung").unwrap().expect("run_turn");
    assert!(!w.deps.turn_control.approvals().pending(&key(&r.conv)), "no pending approval may outlive its turn");
}

/// The `n`-th (0-based) approval frame the sink received, waiting for it.
async fn frame(w: &W, n: usize) -> ApprovalRequest {
    tokio::time::timeout(HANG, async {
        loop {
            if let Some(r) = w.sink.requests.lock().unwrap().get(n) {
                return r.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("approval frame {n} never arrived"))
}

/// `(id, arguments_sha256, view)` of the `n`-th approval once it is published to the API.
async fn pending(w: &W, n: usize) -> (Uuid, String, ApprovalView) {
    let approval = frame(w, n).await.approval.unwrap();
    let id = Uuid::parse_str(&approval.id).unwrap();
    let view = tokio::time::timeout(HANG, async {
        loop {
            if let Some((v, _)) = w.deps.turn_control.approvals().get(id) {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the approval was never published");
    (id, approval.arguments_sha256, view)
}

/// The channel code of the `n`-th prompt (`/approve CODE`).
async fn code(w: &W, n: usize) -> String {
    let text = frame(w, n).await.prompt_text;
    text.split("/approve ").nth(1).expect("the prompt names /approve")[..6].to_string()
}

async fn http_get(w: &W, bearer: &str, path: &str) -> (u16, Value) {
    let r = w.http.get(format!("http://{}{path}", w.addr)).bearer_auth(bearer).send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn api_decide(w: &W, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    let r = w
        .http
        .post(format!("http://{}/v1/approvals/{id}/decision", w.addr))
        .bearer_auth(&w.token)
        .json(&json!({"decision": decision, "arguments_sha256": sha}))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn run_ids(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT id FROM agent_run ORDER BY created_at, id").fetch_all(pool).await.unwrap()
}

/// `(state, resolution, agent_run_id, parked)` of every approval row, once none is pending.
async fn settled(pool: &PgPool, n: usize) -> Vec<(String, Option<String>, Option<Uuid>, bool)> {
    tokio::time::timeout(HANG, async {
        loop {
            let r: Vec<(String, Option<String>, Option<Uuid>, bool)> =
                sqlx::query_as("SELECT state, resolution, agent_run_id, parked FROM approval_request ORDER BY created_at, id").fetch_all(pool).await.unwrap();
            if r.len() >= n && r.iter().all(|(s, ..)| s != "pending") {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approval row stayed pending")
}

/// `(reason, agent_run_id)` of every approval audit row.
async fn audit(pool: &PgPool) -> Vec<(String, Option<Uuid>)> {
    sqlx::query_as("SELECT reason, agent_run_id FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id").fetch_all(pool).await.unwrap()
}

/// The result of tool_use `id` in the LAST request of the run whose task is `task`.
fn run_saw(w: &W, task: &str, id: &str) -> String {
    let reqs = w.router.run_requests();
    let req = reqs.iter().rev().find(|r| r.messages.first().and_then(|m| m.content.as_str()) == Some(task)).expect("a request of that run");
    common::result_text(req, id)
}

fn gated_calls(w: &W) -> usize {
    w.jobs.received().iter().filter(|(t, ..)| t == "reg_gated").count()
}

/// A run that asks for `reg_gated` once and then reports.
fn one_gated_run(profile: &str, task: &str) -> Router {
    Router::new(vec![calls(&[run_call("c1", profile, task)]), text_turn("parent done")])
        .run(task, vec![tool_call("r1", "reg_gated", json!({})), text_turn("REPORT")])
}

fn outcomes(profile: &str) -> [u64; 5] {
    ["approved", "denied", "expired", "cancelled", "refused"].map(|o| run_metrics::approvals_total(profile, "foreground", o))
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_gated_tool_in_a_foreground_run_is_approved_through_the_api_and_runs() {
    let w = world(one_gated_run("ra_api", "t"), Duration::from_secs(60), None).await;
    add_profile(&w, "ra_api", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let (id, sha, view) = pending(&w, 0).await;
    let run = run_ids(&w.pool).await[0];

    // The run's tool list holds the gated tool (P2), and the request is labelled with the run (P12), never parked.
    let tools: Vec<String> = w.router.run_requests()[0].tools.iter().map(|t| t.name.clone()).collect();
    assert!(tools.contains(&"reg_gated".to_string()), "a foreground run under a user keeps the gated tool: {tools:?}");
    assert_eq!(view.agent_run.as_ref().map(|a| (a.id, a.profile.as_str(), a.mode.as_str())), Some((run, "ra_api", "foreground")));
    assert!(!view.parked);
    assert_eq!(gated_calls(&w), 0, "nothing ran before the decision");

    // The API list, the SSE snapshot, the object, and the admin list all carry the label.
    let label = json!({"id": run.to_string(), "profile": "ra_api", "mode": "foreground", "api_key": null});
    let (_, list) = http_get(&w, &w.token, "/v1/approvals?status=pending").await;
    assert_eq!((list["items"][0]["agent_run"].clone(), list["items"][0]["parked"].clone()), (label.clone(), json!(false)));
    let (_, one) = http_get(&w, &w.token, &format!("/v1/approvals/{id}")).await;
    assert_eq!(one["agent_run"], label);
    let admin = insert_user(&w.pool, "root").await;
    seed_password(&w.pool, admin).await;
    grant_role(&w.pool, "user", &admin.0.to_string(), "read", "admin:approvals").await;
    let admin_token = common::http_login(w.addr, "root", PASSWORD).await;
    let (status, admin_list) = http_get(&w, &admin_token, "/admin/approvals?status=pending").await;
    assert_eq!((status, admin_list["items"][0]["agent_run"].clone()), (200, label.clone()));
    let mut events = w.deps.turn_control.approvals().subscribe();
    let sse = w.http.get(format!("http://{}/v1/approval-events", w.addr)).bearer_auth(&w.token).send().await.unwrap();
    assert_eq!(sse.status(), 200);
    let mut sse = Sse { resp: sse, buf: String::new() };
    let (name, snapshot) = sse.event().await;
    assert_eq!((name.as_str(), snapshot["items"][0]["agent_run"].clone()), ("snapshot", label.clone()));

    let (status, done) = api_decide(&w, id, "approve", &sha).await;
    assert_eq!((status, done["status"].as_str(), done["agent_run"].clone()), (200, Some("approved"), label.clone()));
    let (name, resolved) = sse.event().await;
    assert_eq!((name.as_str(), resolved["agent_run"].clone(), resolved["parked"].clone()), ("approval.resolved", label.clone(), json!(false)));
    finish(&w, r).await;
    // The broadcast the SSE stream is built from carries it too (the created event was sent before the stream was opened).
    let mut resolved_seen = false;
    while let Ok(ev) = events.try_recv() {
        if let ApprovalEvent::Resolved(v) = ev {
            resolved_seen = v.agent_run.as_ref().is_some_and(|a| a.id == run);
        }
    }
    assert!(resolved_seen, "the resolved event names the run");

    assert_eq!(gated_calls(&w), 1, "the approved call ran exactly once");
    assert_eq!(run_saw(&w, "t", "r1"), "reg_gated-out");
    assert_eq!(settled(&w.pool, 1).await, vec![("approved".to_string(), Some("api".to_string()), Some(run), false)]);
    assert_eq!(audit(&w.pool).await, vec![("approved".to_string(), Some(run))], "the audit row names the run");
    // The stored row reads back with its label too (the label is not in the table's own columns).
    let (_, stored) = http_get(&w, &w.token, &format!("/v1/approvals/{id}")).await;
    assert_eq!((stored["status"].clone(), stored["agent_run"].clone(), stored["parked"].clone()), (json!("approved"), label, json!(false)));
    assert_eq!(outcomes("ra_api"), [1, 0, 0, 0, 0], "the metric counts the approval once");
    assert!(
        kubeclaw_coordinator::metrics::render_all()
            .contains("kubeclaw_agent_run_approvals_total{profile=\"ra_api\",mode=\"foreground\",outcome=\"approved\"} 1"),
        "exposed by render_all"
    );
}

#[tokio::test]
async fn a_gated_tool_in_a_foreground_run_is_approved_with_the_channel_code() {
    let w = world(one_gated_run("ra_chan", "t"), Duration::from_secs(60), None).await;
    add_profile(&w, "ra_chan", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let code = code(&w, 0).await;
    // A wrong code is no match; the owner with the code decides.
    assert!(common::decide_code(&w.deps, &key("conv-1"), &Owner::new(w.alice, NATIVE), "ZZZZZZ", Decision::Approve).await.is_err());
    common::decide_code(&w.deps, &key("conv-1"), &Owner::new(w.alice, NATIVE), &code, Decision::Approve).await.expect("the owner approves by code");
    finish(&w, r).await;
    assert_eq!(gated_calls(&w), 1);
    assert_eq!(run_saw(&w, "t", "r1"), "reg_gated-out");
    let run = run_ids(&w.pool).await[0];
    assert_eq!(settled(&w.pool, 1).await, vec![("approved".to_string(), Some("channel".to_string()), Some(run), false)]);
    assert_eq!(audit(&w.pool).await, vec![("approved".to_string(), Some(run))]);
    assert_eq!(outcomes("ra_chan"), [1, 0, 0, 0, 0]);
}

#[tokio::test]
async fn a_denied_call_in_a_run_gives_the_model_the_decline_text() {
    let w = world(one_gated_run("ra_deny", "t"), Duration::from_secs(60), None).await;
    add_profile(&w, "ra_deny", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let (id, sha, _) = pending(&w, 0).await;
    assert_eq!(api_decide(&w, id, "deny", &sha).await.0, 200);
    finish(&w, r).await;
    assert_eq!(run_saw(&w, "t", "r1"), DECLINED);
    assert_eq!(gated_calls(&w), 0);
    let run = run_ids(&w.pool).await[0];
    assert_eq!(settled(&w.pool, 1).await, vec![("denied".to_string(), Some("api".to_string()), Some(run), false)]);
    assert_eq!(audit(&w.pool).await, vec![("declined".to_string(), Some(run))]);
    assert_eq!(outcomes("ra_deny"), [0, 1, 0, 0, 0]);
}

#[tokio::test]
async fn an_unanswered_approval_in_a_run_expires() {
    let w = world(one_gated_run("ra_exp", "t"), Duration::from_secs(1), None).await;
    add_profile(&w, "ra_exp", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    finish(&w, r).await;
    assert_eq!(run_saw(&w, "t", "r1"), EXPIRED);
    assert_eq!(gated_calls(&w), 0);
    let run = run_ids(&w.pool).await[0];
    assert_eq!(settled(&w.pool, 1).await, vec![("expired".to_string(), Some("timeout".to_string()), Some(run), false)]);
    assert_eq!(audit(&w.pool).await, vec![("expired".to_string(), Some(run))]);
    assert_eq!(outcomes("ra_exp"), [0, 0, 1, 0, 0]);
}

#[tokio::test]
async fn the_run_deadline_before_the_approval_timeout_cancels_the_request() {
    // The run may live 10 s (the profile's minimum); the approval would wait 60 s. The run's deadline fires first, drops the gate, and the row is resolved
    // `turn_cancelled` (never `expired`); a late decision finds nothing.
    let w = world(one_gated_run("ra_dl", "t"), Duration::from_secs(60), None).await;
    add_profile(&w, "ra_dl", 10).await;
    let start = chrono::Utc::now();
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let (id, sha, view) = pending(&w, 0).await;
    // 30 s of slack for a loaded machine; still far below the 60 s the approval timeout alone would give.
    assert!(view.expires_at < start + chrono::Duration::seconds(30), "the request shows the run's deadline, not the 60 s timeout: {}", view.expires_at);
    finish(&w, r).await;
    let run = run_ids(&w.pool).await[0];
    let status: String = sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1").bind(run).fetch_one(&w.pool).await.unwrap();
    assert_eq!(status, "timed_out");
    assert_eq!(settled(&w.pool, 1).await, vec![("cancelled".to_string(), Some("turn_cancelled".to_string()), Some(run), false)]);
    assert_eq!(gated_calls(&w), 0);
    assert_eq!(api_decide(&w, id, "approve", &sha).await.0, 409, "the request is no longer pending");
    assert_eq!(outcomes("ra_dl"), [0, 0, 0, 1, 0]);
}

#[tokio::test]
async fn a_guard_ask_inside_a_foreground_run_waits_for_the_user() {
    // The guard asks only for the run's inner call `r1` (the parent's `run_agent` call `c1` passes).
    let router = Router::new(vec![calls(&[run_call("c1", "ra_ask", "t")]), text_turn("parent done")])
        .run("t", vec![tool_call("r1", "plain", json!({})), text_turn("REPORT")]);
    let w = world(router, Duration::from_secs(60), Some(&["r1"])).await;
    add_profile(&w, "ra_ask", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let (id, sha, view) = pending(&w, 0).await;
    let run = run_ids(&w.pool).await[0];
    assert_eq!(view.tool, "plain");
    assert_eq!(view.agent_run.as_ref().map(|a| a.id), Some(run));
    assert_eq!(view.reasons[0]["kind"], "guard_ask", "{}", view.reasons);
    assert_eq!(w.jobs.received().len(), 0, "the asked call waits");
    assert_eq!(api_decide(&w, id, "approve", &sha).await.0, 200);
    finish(&w, r).await;
    assert_eq!(run_saw(&w, "t", "r1"), "plain-out");
    assert_eq!(audit(&w.pool).await, vec![("approved".to_string(), Some(run))]);
    assert_eq!(outcomes("ra_ask"), [1, 0, 0, 0, 0]);
}

#[tokio::test]
async fn concurrent_foreground_runs_of_one_parent_queue_and_are_decided_in_turn() {
    // Two runs of one parent turn ask at the same moment (a barrier lines them up). They share the conversation's single registry slot,
    // which collided before; the turn's approval mutex queues them instead.
    let router = Router::new(vec![calls(&[run_call("c1", "ra_q", "t1"), run_call("c2", "ra_q", "t2")]), text_turn("parent done")])
        .run("t1", vec![tool_call("r1", "reg_gated", json!({})), text_turn("REPORT-1")])
        .run("t2", vec![tool_call("r2", "reg_gated", json!({})), text_turn("REPORT-2")])
        .barrier(2);
    let w = world(router, Duration::from_secs(60), None).await;
    add_profile(&w, "ra_q", 300).await;
    let r = spawn_turn(&w, TurnKind::Inbound, "conv-1").await;
    let (first, sha1, v1) = pending(&w, 0).await;
    // The second ask is waiting for the mutex: no second frame, no refusal.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(w.sink.requests.lock().unwrap().len(), 1, "the second request queues behind the first");
    assert!(audit(&w.pool).await.is_empty(), "nothing was refused: {:?}", audit(&w.pool).await);
    assert_eq!(w.deps.turn_control.approvals().pending_all().len(), 1);

    assert_eq!(api_decide(&w, first, "approve", &sha1).await.0, 200);
    let (second, sha2, v2) = pending(&w, 1).await;
    assert_ne!(first, second);
    assert_ne!(v1.agent_run.as_ref().unwrap().id, v2.agent_run.as_ref().unwrap().id, "the two requests belong to the two runs");
    assert_eq!(api_decide(&w, second, "deny", &sha2).await.0, 200);
    finish(&w, r).await;

    let rows = settled(&w.pool, 2).await;
    let mut states: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    states.sort();
    assert_eq!(states, ["approved", "denied"]);
    assert!(rows.iter().all(|r| r.2.is_some()), "both are labelled with their run: {rows:?}");
    assert_eq!(gated_calls(&w), 1, "only the approved one ran");
    let seen: Vec<String> = ["t1", "t2"].iter().zip(["r1", "r2"]).map(|(t, id)| run_saw(&w, t, id)).collect();
    assert!(seen.contains(&"reg_gated-out".to_string()) && seen.contains(&DECLINED.to_string()), "{seen:?}");
    assert!(!seen.contains(&NOT_DELIVERED.to_string()), "no PromptFailed: {seen:?}");
    assert_eq!(outcomes("ra_q")[..2], [1, 1]);
}

/// The text of the first result of the parent's last request is not needed; the run's own tool list is.
fn run_tool_names(w: &W, task: &str) -> Vec<String> {
    let reqs = w.router.run_requests();
    let req = reqs.iter().find(|r| r.messages.first().and_then(|m| m.content.as_str()) == Some(task)).expect("a request of that run");
    let mut names: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

#[tokio::test]
async fn a_foreground_run_under_a_scheduled_parent_keeps_no_gated_tools_and_refuses_asks() {
    // The parent is a scheduled turn: no user is present, so the run's list is stripped as before (P1, P2) and an `ask` of the run is
    // refused `NoUser` without a prompt. The guard asks only for the run's `r1`, so the parent's own `run_agent` call is not asked.
    let router = Router::new(vec![calls(&[run_call("c1", "ra_sched", "t")]), text_turn("parent done")])
        .run("t", vec![tool_call("r1", "plain", json!({})), text_turn("REPORT")]);
    let w = world(router, Duration::from_secs(60), Some(&["r1"])).await;
    add_profile(&w, "ra_sched", 300).await;
    let r = spawn_turn(&w, TurnKind::Scheduled, "conv-1").await;
    finish(&w, r).await;
    assert_eq!(run_tool_names(&w, "t"), ["plain"], "the gated tool is not offered to a run without a user");
    assert_eq!(run_saw(&w, "t", "r1"), NO_USER);
    assert!(w.sink.requests.lock().unwrap().is_empty(), "no prompt was sent");
    let run = run_ids(&w.pool).await[0];
    assert_eq!(audit(&w.pool).await, vec![("no_user".to_string(), Some(run))]);
    assert_eq!(settled(&w.pool, 0).await.len(), 0, "no request row");
    assert_eq!(w.jobs.received().len(), 0);
    assert_eq!(outcomes("ra_sched"), [0, 0, 0, 0, 1]);
}

#[tokio::test]
async fn a_capability_started_run_has_no_gated_tools_and_refuses_asks() {
    let router = Router::new(vec![]).run("go", vec![tool_call("r1", "plain", json!({})), text_turn("REPORT")]);
    let w = world(router, Duration::from_secs(60), Some(&["r1"])).await;
    add_profile(&w, "ra_cap", 300).await;
    let ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    let _live = w.deps.live_turns.register(&ctx.turn_id.0, ctx.principal, 0, 4).unwrap();
    let launcher = TurnAgentLauncher::new(w.deps.clone());
    let req = AgentRunRequest {
        principal: w.alice,
        channel_instance: CHAN.to_string(),
        conversation_ref: "thread-1".to_string(),
        turn_id: ctx.turn_id.0.clone(),
        via: VIA.to_string(),
        token_exp: chrono::Utc::now().timestamp() + 125,
        profile: "ra_cap".to_string(),
        task: "go".to_string(),
        attachments: vec![], ceiling: None, tree: None,
    };
    let outcome = tokio::time::timeout(HANG, launcher.start(req)).await.expect("the launcher must not hang");
    assert!(matches!(outcome, AgentRunOutcome::Ok(_)), "{outcome:?}");
    assert_eq!(run_tool_names(&w, "go"), ["plain"], "a capability-started run never keeps the gated tool");
    assert_eq!(run_saw(&w, "go", "r1"), NO_USER);
    assert!(w.sink.requests.lock().unwrap().is_empty(), "no prompt was sent");
    let run = run_ids(&w.pool).await[0];
    assert_eq!(audit(&w.pool).await, vec![("no_user".to_string(), Some(run))]);
    let stored: Value = sqlx::query_scalar("SELECT effective_tools FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(stored, json!(["plain"]));
    assert_eq!(outcomes("ra_cap"), [0, 0, 0, 0, 1]);
}

#[tokio::test]
async fn the_approval_lock_is_one_per_live_turn_and_gone_with_it() {
    // The gate fails closed (`PromptFailed`) when this lookup finds no turn; a turn that is not live cannot reach it through `run_turn`,
    // so the lookup itself is pinned here.
    let w = world(Router::new(vec![]), Duration::from_secs(60), None).await;
    assert!(w.deps.live_turns.approval_lock("no-such-turn").is_none(), "a turn that is not live has no approval lock");
    let guard = w.deps.live_turns.register("t-1", w.alice, 0, 1).unwrap();
    let a = w.deps.live_turns.approval_lock("t-1").unwrap();
    let b = w.deps.live_turns.approval_lock("t-1").unwrap();
    assert!(Arc::ptr_eq(&a, &b), "every call returns the turn's one mutex");
    drop(guard);
    assert!(w.deps.live_turns.approval_lock("t-1").is_none(), "gone with the turn");
}

// ------------------------------------------------------------------------------------------------ SSE reader

/// Reads server-sent events off a response body, one frame at a time.
struct Sse {
    resp: reqwest::Response,
    buf: String,
}

impl Sse {
    async fn frame(&mut self) -> Option<String> {
        loop {
            if let Some(at) = self.buf.find("\n\n") {
                let frame = self.buf[..at].to_string();
                self.buf.drain(..at + 2);
                return Some(frame);
            }
            match tokio::time::timeout(HANG, self.resp.chunk()).await {
                Ok(Ok(Some(chunk))) => self.buf.push_str(&String::from_utf8_lossy(&chunk)),
                _ => return None,
            }
        }
    }

    /// The next non-comment frame as `(event, data)`.
    async fn event(&mut self) -> (String, Value) {
        loop {
            let frame = self.frame().await.expect("the stream ended");
            if frame.starts_with(':') {
                continue;
            }
            let field = |name: &str| frame.lines().find_map(|l| l.strip_prefix(name)).map(|s| s.trim().to_string());
            let data = field("data:").unwrap_or_default();
            return (field("event:").unwrap_or_default(), serde_json::from_str(&data).unwrap());
        }
    }
}
