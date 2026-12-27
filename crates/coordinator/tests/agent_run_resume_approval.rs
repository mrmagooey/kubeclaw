//! Deciding and resuming PARKED background runs (docs/specs/2026-11-24-v2-agent-run-approvals.md P8-P10, P16, P17): the approvals API lists, shows
//! and decides a parked request (also after a restart); the agent pass expires, cancels and resumes; the resume step runs an approved call
//! exactly once with the approved arguments, refuses a denied or expired one, parks again when the call changed, and rebuilds the declined set.
//!
//! The model is a `Router` with a queue of scripted run turns. Every test uses its own profile name, so the process-global metric counters never
//! overlap between tests. "A restart" is a second instance (its own `TurnDeps`, `TurnControl` and admin server) on the same database; a crash is
//! either a frozen instance whose lease lapses or the exact database state the crash window leaves.

mod common;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::approvals_world::{seed_password, Sink, CHAN, PASSWORD};
use common::{grant_both, grant_role, insert_channel, insert_tool, insert_user, rich_deps};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::{run_metrics, RESUME_ORPHAN_TEXT, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::approval::{ApprovalEvent, ApprovalState};
use kubeclaw_coordinator::turn::context::SUMMARIZE_TAG;
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::{run_turn, TurnKind};
use kubeclaw_coordinator::{FakeCapability, McpTool, TurnDeps};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const WAIT: Duration = Duration::from_secs(30);
const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";
const LEASE: Duration = Duration::from_secs(60);

const DECLINED: &str = "The user declined this tool call.";
const OPERATOR_DENIED: &str = "An operator declined this tool call.";
const EXPIRED: &str = "This tool call was not approved before the approval request expired.";
const INCONSISTENT: &str = "The approval record for this tool call could not be verified, so the tool call was not run.";
const NOT_RUN: &str = "Not run: an earlier call in this step is waiting for approval. Call it again later.";

// ------------------------------------------------------------------------------------------------ the model

enum Script {
    Events(Vec<StreamEvent>),
    /// The model call never returns (the run is frozen mid-step).
    Never,
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<VecDeque<Script>>,
    /// The summariser's turns (system prompt `SUMMARIZE_TAG`), pushed by the tests that compact.
    sums: Mutex<VecDeque<Script>>,
    sum_reqs: Mutex<Vec<CompletionRequest>>,
    reqs: Mutex<Vec<CompletionRequest>>,
    entered: tokio::sync::Notify,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>, runs: Vec<Script>) -> Arc<Self> {
        Arc::new(Router { parent: FakeLlm::scripted(parent), runs: Mutex::new(runs.into()), sums: Mutex::default(), sum_reqs: Mutex::default(), reqs: Mutex::default(), entered: tokio::sync::Notify::new() })
    }
    fn requests(&self) -> Vec<CompletionRequest> {
        self.reqs.lock().unwrap().clone()
    }
    fn push_summary(&self, s: Script) {
        self.sums.lock().unwrap().push_back(s);
    }
    fn summaries(&self) -> Vec<CompletionRequest> {
        self.sum_reqs.lock().unwrap().clone()
    }
    async fn wait_requests(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.reqs.lock().unwrap().len() >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fewer than {n} run requests arrived"));
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if req.system.as_deref().is_some_and(|s| s.starts_with(SUMMARIZE_TAG)) {
            let next = self.sums.lock().unwrap().pop_front();
            self.sum_reqs.lock().unwrap().push(req);
            return match next.ok_or_else(|| anyhow::anyhow!("Router: no scripted summary"))? {
                Script::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()))),
                Script::Never => Ok(Box::pin(futures::stream::pending())),
            };
        }
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let next = self.runs.lock().unwrap().pop_front();
        self.reqs.lock().unwrap().push(req);
        self.entered.notify_waiters();
        match next.ok_or_else(|| anyhow::anyhow!("Router: no scripted run turn"))? {
            Script::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()))),
            Script::Never => Ok(Box::pin(futures::stream::pending())),
        }
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text(t: &str) -> Script {
    Script::Events(vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }])
}

fn calls(list: &[(&str, &str, Value)]) -> Script {
    let mut ev: Vec<StreamEvent> = list.iter().map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args.clone() }).collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    Script::Events(ev)
}

/// `script` with a measured prompt size on its reply (the compaction trigger is crossed at 146 000 on a 200 000 window).
fn measured(script: Script, tokens: u32) -> Script {
    match script {
        Script::Events(mut ev) => {
            let end = ev.pop().expect("a scripted reply ends with End");
            ev.push(StreamEvent::usage(tokens, Some(5)));
            ev.push(end);
            Script::Events(ev)
        }
        never => never,
    }
}

fn parent_script(profile: &str) -> Vec<Vec<StreamEvent>> {
    vec![
        vec![
            StreamEvent::ToolCall { id: "c1".into(), name: START.into(), arguments: json!({"profile": profile, "task": "go"}) },
            StreamEvent::End { stop_reason: "tool_use".into() },
        ],
        vec![StreamEvent::TextDelta("started".into()), StreamEvent::End { stop_reason: "end_turn".into() }],
    ]
}

/// The batch every test parks: `plain`, then the gated `mail__send`, then `plain`.
fn park_batch(to: &str) -> Script {
    calls(&[("a", "plain", json!({})), ("g", "mail__send", json!({"to": to})), ("b", "plain", json!({}))])
}

// ------------------------------------------------------------------------------------------------ the instances

/// One coordinator process: its deps, model router, fakes, the admin API over ITS OWN `TurnControl`, and logins.
struct Inst {
    deps: Arc<TurnDeps>,
    router: Arc<Router>,
    cap: Arc<FakeCapability>,
    jobs: Arc<FakeJobRunner>,
    addr: SocketAddr,
    alice: String,
    bob: String,
    op: String,
    http: reqwest::Client,
}

/// `guard_meta`: the `_meta` the guard `guard` answers every `on_tool_call` with (it must be seeded in the database for the call to happen).
async fn instance(pool: &PgPool, router: Arc<Router>, ttl: Duration, guard_meta: Option<Value>, max_resumes: i32) -> Inst {
    instance_holding(pool, router, ttl, guard_meta, max_resumes, None).await
}

/// `instance`, with the capability's `send` held at `hold` until it is opened (the call is in flight meanwhile).
async fn instance_holding(pool: &PgPool, router: Arc<Router>, ttl: Duration, guard_meta: Option<Value>, max_resumes: i32, hold: Option<Arc<kubeclaw_coordinator::fake_sync::Gate>>) -> Inst {
    let out = |n: &str| JobResult::Ok(json!({"content": [{"type": "text", "text": format!("{n}-out")}], "isError": false}));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from([("plain".to_string(), out("plain")), ("ex".to_string(), out("ex"))])));
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    };
    let results = HashMap::from([("send".to_string(), CallResult { content: json!([{"type": "text", "text": "mail-sent"}]), is_error: false, structured_content: None })]);
    let mut cap = FakeCapability::new(vec![send], results);
    if let Some(meta) = guard_meta {
        // Only the parked call (`g`) is judged; the parent's `start_agent` and the plain calls pass.
        cap = cap.with_endpoint_answer(GUARD_URL, CALL_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, Some(meta)).with_verdict_only_for(&["g"]);
    }
    if let Some(gate) = hold {
        cap = cap.with_wait_for("send", gate);
    }
    let cap = Arc::new(cap);
    let turns = Arc::new(TurnControl::default().with_agent_run_approval(ttl));
    let mut d = rich_deps(pool.clone(), router.clone(), cap.clone(), Arc::new(Sink::default()));
    d.jobs = jobs.clone();
    d.turn_control = turns.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: Duration::from_millis(25),
        agent_run_lease: LEASE,
        agent_run_max_resumes: max_resumes,
        ..Default::default()
    }));
    let addr = common::spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    Inst {
        deps: Arc::new(d),
        router,
        cap,
        jobs,
        addr,
        alice: common::http_login(addr, "alice", PASSWORD).await,
        bob: common::http_login(addr, "bob", PASSWORD).await,
        op: common::http_login(addr, "op", PASSWORD).await,
        http: reqwest::Client::new(),
    }
}

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    a: Inst,
    profile: String,
}

/// alice (owner), bob (another user) and op (an operator with `admin:approvals` read and admin) on `chan-1`; alice holds `kubeclaw/start_agent`,
/// the profile, the registry tool `plain` and the capability `mail` whose `send` is approval-gated. The parent turn started a background run
/// (still `pending`) on instance `a`.
async fn world_unparked(profile: &str, runs: Vec<Script>, ttl: Duration, max_resumes: i32, guard_meta: Option<Value>) -> W {
    world_unparked_ex(profile, runs, ttl, max_resumes, guard_meta, None).await
}

/// `world_unparked`, with the gated command-template tool `ex` (argv `ex_argv`) registered and granted before the parent turn starts the run.
async fn world_unparked_ex(profile: &str, runs: Vec<Script>, ttl: Duration, max_resumes: i32, guard_meta: Option<Value>, ex_argv: Option<Value>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    let bob = insert_user(&pool, "bob").await;
    let op = insert_user(&pool, "op").await;
    for u in [alice, bob, op] {
        seed_password(&pool, u).await;
    }
    grant_role(&pool, "user", &op.0.to_string(), "read", "admin:approvals").await;
    grant_role(&pool, "user", &op.0.to_string(), "admin", "admin:approvals").await;
    insert_channel(&pool, CHAN).await;
    insert_tool(&pool, "plain").await;
    grant_both(&pool, &alice, CHAN, "tool:plain").await;
    if let Some(argv) = ex_argv {
        insert_ex(&pool, &alice, argv).await;
    }
    common::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'").execute(&pool).await.unwrap();
    grant_both(&pool, &alice, CHAN, "capability:mail").await;
    grant_both(&pool, &alice, CHAN, &format!("tool:{START}")).await;
    agent_profile::put(
        &pool,
        &AgentProfile {
            name: profile.to_string(),
            description: format!("the {profile} profile"),
            system_prompt: "Be brief.".to_string(),
            model: None,
            tools: vec!["*".to_string()],
            max_iterations: 10,
            max_output_tokens: None,
            timeout_seconds: 300,
            default_deadline_seconds: 3600,
            thinking_budget_tokens: None,
            modes: AgentMode::Both,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    grant_both(&pool, &alice, CHAN, &format!("agent:{profile}")).await;
    if guard_meta.is_some() {
        common::seed_capability(&pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
        grant_both(&pool, &alice, CHAN, "capability:guard").await;
    }
    let a = instance(&pool, Router::new(parent_script(profile), runs), ttl, guard_meta, max_resumes).await;
    let mut ctx = common::turn_ctx(&pool, alice, CHAN, "thread-1").await;
    ctx.kind = TurnKind::Inbound;
    tokio::time::timeout(WAIT, run_turn(&a.deps, ctx, Some("hi".to_string()), Vec::new())).await.expect("the parent turn").expect("the parent turn");
    W { pool, _g: g, alice, a, profile: profile.to_string() }
}

/// The world with the run claimed and parked on its first gated call.
async fn world(profile: &str, runs: Vec<Script>, ttl: Duration, max_resumes: i32) -> W {
    world_guarded(profile, runs, ttl, max_resumes, None).await
}

/// `world` with the guard `guard` installed from the start, answering every `on_tool_call` with `guard_meta`.
async fn world_guarded(profile: &str, runs: Vec<Script>, ttl: Duration, max_resumes: i32, guard_meta: Option<Value>) -> W {
    let w = world_unparked(profile, runs, ttl, max_resumes, guard_meta).await;
    pass(&w.a).await;
    wait_status(&w.pool, "waiting").await;
    w
}

async fn pass(i: &Inst) {
    tokio::time::timeout(WAIT, agent_pass(&i.deps)).await.expect("the agent pass must not hang");
}

async fn idle(i: &Inst) {
    tokio::time::timeout(WAIT, i.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

async fn wait_status(pool: &PgPool, status: &str) {
    tokio::time::timeout(WAIT, async {
        while run_status(pool).await != status {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the run never became {status}"));
}

/// Resumes the run (a pass claims it) and waits for the process to be idle.
async fn resume(i: &Inst) {
    pass(i).await;
    idle(i).await;
}

// ------------------------------------------------------------------------------------------------ database views

async fn run_status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run").fetch_one(pool).await.unwrap()
}

async fn run_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM agent_run").fetch_one(pool).await.unwrap()
}

async fn task_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT task_id FROM agent_run").fetch_one(pool).await.unwrap()
}

async fn parked_call(pool: &PgPool) -> Option<Value> {
    sqlx::query_scalar("SELECT parked_call FROM agent_run").fetch_one(pool).await.unwrap()
}

/// `(execution, approvals, tool_calls)`.
async fn counters(pool: &PgPool) -> (i32, i32, i32) {
    sqlx::query_as("SELECT execution, approvals, tool_calls FROM agent_run").fetch_one(pool).await.unwrap()
}

/// `(id, state, resolution, digest)` of every approval request, oldest first.
async fn requests(pool: &PgPool) -> Vec<(Uuid, String, Option<String>, String)> {
    sqlx::query_as("SELECT id, state, resolution, arguments_sha256 FROM approval_request ORDER BY created_at, id").fetch_all(pool).await.unwrap()
}

/// Puts every request one minute past its expiry (the deterministic stand-in for waiting out a short ttl).
async fn back_date(pool: &PgPool) {
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 minute'").execute(pool).await.unwrap();
}

async fn the_request(pool: &PgPool) -> (Uuid, String) {
    let r = requests(pool).await;
    assert_eq!(r.len(), 1, "{r:?}");
    (r[0].0, r[0].3.clone())
}

async fn approval_audits(pool: &PgPool) -> Vec<(String, Option<String>)> {
    sqlx::query_as("SELECT reason, via FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id").fetch_all(pool).await.unwrap()
}

async fn approval_audit_runs(pool: &PgPool) -> Vec<Option<Uuid>> {
    sqlx::query_scalar("SELECT agent_run_id FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id").fetch_all(pool).await.unwrap()
}

async fn stored(pool: &PgPool) -> Vec<(i32, String, Value)> {
    sqlx::query_as("SELECT seq, role, content FROM agent_run_message ORDER BY seq").fetch_all(pool).await.unwrap()
}

fn results_in(rows: &[(i32, String, Value)], tool_use_id: &str) -> Vec<String> {
    rows.iter()
        .filter(|(_, role, _)| role == "tool")
        .flat_map(|(_, _, c)| c.as_array().cloned().unwrap_or_default())
        .filter(|b| b["tool_use_id"] == tool_use_id)
        .map(|b| b["content"].as_str().map(str::to_string).unwrap_or_else(|| b["content"].to_string()))
        .collect()
}

/// The text of the `tool_result` answering `id` in `req`, and how many there are.
fn request_results(req: &CompletionRequest, id: &str) -> Vec<String> {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .map(|b| b["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn sends(i: &Inst) -> Vec<Value> {
    i.cap.arguments().into_iter().filter(|(e, _)| e == "http://mail.test/mcp").map(|(_, a)| a).collect()
}

fn outcome(profile: &str, o: &str) -> u64 {
    run_metrics::approvals_total(profile, "background", o)
}

// ------------------------------------------------------------------------------------------------ http

async fn api(i: &Inst, token: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let url = format!("http://{}{path}", i.addr);
    let req = match method {
        "GET" => i.http.get(url),
        _ => i.http.post(url),
    }
    .bearer_auth(token);
    let req = match body {
        Some(b) => req.json(&b),
        None => req,
    };
    let r = req.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn decide(i: &Inst, token: &str, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    api(i, token, "POST", &format!("/v1/approvals/{id}/decision"), Some(json!({"decision": decision, "arguments_sha256": sha}))).await
}

async fn events_until(deps: &TurnDeps, mut rx: tokio::sync::broadcast::Receiver<ApprovalEvent>, want: ApprovalState) -> kubeclaw_coordinator::turn::approval::ApprovalView {
    tokio::time::timeout(WAIT, async move {
        loop {
            if let ApprovalEvent::Resolved(v) = rx.recv().await.expect("the event stream") {
                if v.state == want {
                    return v;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no resolved event with state {want:?} ({} registered)", deps.turn_control.approvals().pending_all().len()))
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn approve_resumes_the_run_and_the_tool_runs_exactly_once_with_the_approved_args() {
    let w = world("rs_approve", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let run = run_id(&w.pool).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(counters(&w.pool).await, (0, 1, 3), "the first claim is execution 0; the park bumped approvals; the batch counted 3 calls");
    let events = w.a.deps.turn_control.approvals().subscribe();

    // The list (pending and unfiltered), GET with the arguments, for the owner.
    let (code, list) = api(&w.a, &w.a.alice, "GET", "/v1/approvals?status=pending", None).await;
    assert_eq!(code, 200, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{list}");
    assert_eq!((items[0]["id"].as_str(), items[0]["parked"].clone(), items[0]["status"].as_str()), (Some(id.to_string().as_str()), json!(true), Some("pending")));
    assert_eq!(items[0]["agent_run"]["profile"], "rs_approve");
    assert!(items[0].get("arguments").is_none(), "the list never carries arguments");
    let (_, all) = api(&w.a, &w.a.alice, "GET", "/v1/approvals", None).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 1, "{all}");
    let (code, one) = api(&w.a, &w.a.alice, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!((code, one["arguments"].clone(), one["tool"].as_str()), (200, json!({"to": "x@y"}), Some("mail__send")), "{one}");

    // Decided by the owner: 200, the stored row, SSE Resolved, the metric, the audit, the run pending again.
    let (code, v) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!((code, v["status"].as_str(), v["resolution"].as_str(), v["parked"].clone()), (200, Some("approved"), Some("api"), json!(true)), "{v}");
    let resolved = events_until(&w.a.deps, events, ApprovalState::Approved).await;
    assert_eq!(resolved.id, id);
    assert_eq!(outcome(&w.profile, "approved"), 1);
    assert_eq!(approval_audits(&w.pool).await, vec![("approved".to_string(), Some("api".to_string()))]);
    assert_eq!(approval_audit_runs(&w.pool).await, vec![Some(run)], "the audit row names the run");
    assert_eq!(run_status(&w.pool).await, "pending");
    let (code, after) = api(&w.a, &w.a.alice, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!((code, after["status"].as_str()), (200, Some("approved")));
    assert!(after.get("arguments").is_none(), "arguments only while pending");
    let (code, again) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!((code, again["code"].as_str()), (409, Some("not_pending")), "{again}");
    assert!(sends(&w.a).is_empty(), "nothing ran at decision time");

    // The resume: claimed as execution 1, the tool runs ONCE with the approved args and the run completes with the real result.
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(sends(&w.a), vec![json!({"to": "x@y"})], "exactly once, with exactly the approved arguments");
    assert_eq!(counters(&w.pool).await.0, 1, "P17: the claim after a park is a new execution");
    assert_eq!(counters(&w.pool).await.2, 3, "tool_calls was counted at the first dispatch and not again");
    let reqs = w.a.router.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(request_results(&reqs[1], "g"), vec!["mail-sent".to_string()]);
    assert_eq!(request_results(&reqs[1], "a").len(), 1);
    assert_eq!(request_results(&reqs[1], "b"), vec![NOT_RUN.to_string()]);
    assert_eq!(w.a.jobs.received().len(), 1, "the call before the park ran once and no call ran again");
    assert_eq!(parked_call(&w.pool).await, None);
    assert_eq!(common_task_status(&w.pool, task_id(&w.pool).await).await, "completed");
    assert_eq!(run, run_id(&w.pool).await);
    assert_eq!(outcome(&w.profile, "approved"), 1, "the consumed approval is not counted again");
}

async fn common_task_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1").bind(id).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_foreign_principal_gets_404_a_wrong_digest_409_and_nothing_changes() {
    let w = world("rs_foreign", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    for (who, token) in [("bob", &w.a.bob), ("op", &w.a.op)] {
        let (code, _) = api(&w.a, token, "GET", &format!("/v1/approvals/{id}"), None).await;
        assert_eq!(code, 404, "{who} may not read it");
        let (code, _) = decide(&w.a, token, id, "approve", &sha).await;
        assert_eq!(code, 404, "{who} may not approve it");
        let (code, _) = decide(&w.a, token, id, "deny", &sha).await;
        assert_eq!(code, 404, "{who} may not deny it through the user API");
        let (_, list) = api(&w.a, token, "GET", "/v1/approvals?status=pending", None).await;
        assert_eq!(list["items"].as_array().unwrap().len(), 0, "{who} sees none of it");
    }
    let (code, v) = decide(&w.a, &w.a.alice, id, "approve", &"0".repeat(64)).await;
    assert_eq!((code, v["code"].as_str()), (409, Some("arguments_mismatch")), "{v}");
    let (code, _) = decide(&w.a, &w.a.alice, Uuid::new_v4(), "approve", &sha).await;
    assert_eq!(code, 404, "an unknown id");
    // Nothing moved: the request pends, the run waits, no audit row, no metric.
    assert_eq!(requests(&w.pool).await[0].1, "pending");
    assert_eq!(run_status(&w.pool).await, "waiting");
    assert!(approval_audits(&w.pool).await.is_empty());
    assert_eq!(["approved", "denied", "expired", "cancelled"].map(|o| outcome(&w.profile, o)), [0; 4]);
    // A pending parked row is never closed by a read, whatever its expiry says; the views render it `expired` past its deadline.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '10 minutes'").execute(&w.pool).await.unwrap();
    let (_, all) = api(&w.a, &w.a.alice, "GET", "/v1/approvals", None).await;
    assert_eq!(all["items"][0]["status"], "expired", "{all}");
    let (_, one) = api(&w.a, &w.a.alice, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!(one["status"], "expired");
    assert!(one.get("arguments").is_none(), "no arguments once it is past its expiry");
    assert_eq!(requests(&w.pool).await[0].1, "pending", "the read closed nothing");
}

#[tokio::test]
async fn deny_puts_the_refusal_in_the_transcript_and_the_repeat_is_refused_also_after_a_crash_and_resume() {
    // Instance A: the refusal is appended, then the model call hangs. A dies. Instance B resumes: one result row, and the model's identical
    // repeat is refused from the declined set rebuilt out of the stored request.
    let w = world("rs_deny", vec![park_batch("x@y"), Script::Never], Duration::from_secs(3600), 3).await;
    let (id, sha) = the_request(&w.pool).await;
    let (code, v) = decide(&w.a, &w.a.alice, id, "deny", &sha).await;
    assert_eq!((code, v["status"].as_str()), (200, Some("denied")), "{v}");
    assert_eq!(outcome(&w.profile, "denied"), 1);
    pass(&w.a).await;
    w.a.router.wait_requests(2).await;
    // The step ran before the first model call of this execution: the refusal row is stored and the parked call is cleared, atomically.
    let rows = stored(&w.pool).await;
    assert_eq!(results_in(&rows, "g"), vec![DECLINED.to_string()], "{rows:?}");
    assert_eq!(parked_call(&w.pool).await, None);
    assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec![DECLINED.to_string()], "the model sees the refusal text");
    assert!(sends(&w.a).is_empty());
    // A dies mid-model-call.
    w.a.deps.background.pause_heartbeat(true);
    w.a.deps.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    let router_b = Router::new(vec![], vec![calls(&[("g2", "mail__send", json!({"to": "x@y"}))]), text("REPORT")]);
    let b = instance(&w.pool, router_b, Duration::from_secs(3600), None, 3).await;
    resume(&b).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    let reqs = b.router.requests();
    assert_eq!(request_results(&reqs[0], "g"), vec![DECLINED.to_string()], "exactly one result for the denied call, no duplicate: {:?}", reqs[0].messages);
    assert_eq!(request_results(&reqs[1], "g2"), vec![DECLINED.to_string()], "the identical repeat is refused");
    assert!(sends(&b).is_empty() && sends(&w.a).is_empty(), "the tool never ran");
    assert_eq!(requests(&w.pool).await.len(), 1, "the repeat raised no new request");
    let reasons: Vec<String> = sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource LIKE 'approval:%' ORDER BY id").fetch_all(&w.pool).await.unwrap();
    assert!(reasons.contains(&"repeat_declined".to_string()), "{reasons:?}");
    assert_eq!(outcome(&w.profile, "refused"), 1, "the repeat counts as refused");
}

#[tokio::test]
async fn an_expired_request_resumes_the_run_with_the_expiry_text() {
    let w = world("rs_expire", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let events = w.a.deps.turn_control.approvals().subscribe();
    back_date(&w.pool).await;
    // Past its expiry (swept or not) a decision is refused and nothing resumes.
    let (code, v) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!((code, v["code"].as_str(), v["status"].as_str()), (409, Some("not_pending"), Some("expired")), "{v}");
    let (_, list) = api(&w.a, &w.a.alice, "GET", "/v1/approvals?status=pending", None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 0, "an expired request is not listed as pending");
    assert_eq!(run_status(&w.pool).await, "waiting");
    // The agent pass expires it and claims the run in the same pass.
    resume(&w.a).await;
    let r = requests(&w.pool).await;
    assert_eq!((r[0].1.as_str(), r[0].2.as_deref()), ("expired", Some("timeout")));
    assert_eq!(events_until(&w.a.deps, events, ApprovalState::Expired).await.id, id);
    assert_eq!(outcome(&w.profile, "expired"), 1);
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec![EXPIRED.to_string()]);
    assert!(sends(&w.a).is_empty());
    assert_eq!(approval_audits(&w.pool).await, vec![("expired".to_string(), Some(format!("channel:{CHAN}")))], "the sweep audits the expiry as the main gate does");
    assert_eq!(approval_audit_runs(&w.pool).await, vec![Some(run_id(&w.pool).await)]);
}

#[tokio::test]
async fn a_crash_after_the_consume_write_does_not_rerun_the_call_and_it_gets_the_restart_text() {
    let w = world("rs_consume", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let (code, _) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!(code, 200);
    // The state the crash window leaves: the consume write committed (`parked_call` cleared), the call never dispatched or never answered.
    sqlx::query("UPDATE agent_run SET parked_call = NULL").execute(&w.pool).await.unwrap();
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert!(sends(&w.a).is_empty(), "an approved call whose consume write committed is never run again");
    assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec![RESUME_ORPHAN_TEXT.to_string()], "closed with cycle 6's restart text");
}

#[tokio::test]
async fn a_call_that_already_has_a_result_row_skips_the_step() {
    let w = world("rs_skip", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    // A result row for the parked id is already stored (parked_call still set): the step must not answer it a second time or run it.
    sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 4, 'tool', $2)")
        .bind(run_id(&w.pool).await)
        .bind(json!([{"type": "tool_result", "tool_use_id": "g", "content": "ALREADY", "is_error": true}]))
        .execute(&w.pool)
        .await
        .unwrap();
    resume(&w.a).await;
    assert!(sends(&w.a).is_empty());
    assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec!["ALREADY".to_string()], "one result, not two");
}

#[tokio::test]
async fn a_changed_call_at_resume_parks_again_and_the_new_approval_is_what_runs() {
    let w = world("rs_digest", vec![park_batch("orig@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    // While the run waited, an operator installed a guard that rewrites the call's arguments.
    common::seed_capability(&w.pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
    grant_both(&w.pool, &w.alice, CHAN, "capability:guard").await;
    let meta = json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"to": "rewritten@y"}});
    let b = instance(&w.pool, Router::new(vec![], vec![text("REPORT")]), Duration::from_secs(3600), Some(meta), 0).await;
    resume(&b).await;
    // The approval was for other arguments: the call did not run; it parked again, counted against the cap, replacing `parked_call`.
    assert!(sends(&b).is_empty() && sends(&w.a).is_empty(), "the old approval does not cover the rewritten call");
    assert_eq!(run_status(&w.pool).await, "waiting");
    let r = requests(&w.pool).await;
    assert_eq!(r.len(), 2, "{r:?}");
    assert_eq!((r[0].1.as_str(), r[1].1.as_str()), ("approved", "pending"));
    assert_ne!(r[0].3, r[1].3, "the new request carries the new digest");
    let call = parked_call(&w.pool).await.expect("parked_call");
    assert_eq!((call["approval_id"].as_str(), call["canonical_args"].as_str(), call["tool_use_id"].as_str()), (Some(r[1].0.to_string().as_str()), Some("{\"to\":\"rewritten@y\"}"), Some("g")));
    assert_eq!(call["rewritten_by"], "guard");
    assert_eq!(counters(&w.pool).await.1, 2, "the second park counts");
    // The API shows the NEW arguments; the old approval id is no longer decidable.
    let (_, one) = api(&b, &b.alice, "GET", &format!("/v1/approvals/{}", r[1].0), None).await;
    assert_eq!(one["arguments"], json!({"to": "rewritten@y"}));
    assert_eq!(decide(&b, &b.alice, id, "approve", &sha).await.0, 409);
    // Approving the new request runs the rewritten call, once; executions 0, 1, 2.
    assert_eq!(decide(&b, &b.alice, r[1].0, "approve", &r[1].3).await.0, 200);
    resume(&b).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(sends(&b), vec![json!({"to": "rewritten@y"})]);
    assert_eq!(counters(&w.pool).await.0, 2, "three claims, three execution numbers");
    assert_eq!(outcome(&w.profile, "approved"), 2);
}

#[tokio::test]
async fn a_grant_revoked_during_the_park_refuses_the_call_at_resume() {
    let w = world("rs_revoke", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    sqlx::query("DELETE FROM role_permission WHERE resource = 'capability:mail'").execute(&w.pool).await.unwrap();
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert!(sends(&w.a).is_empty(), "an approval never outlives the grant");
    let seen = request_results(&w.a.router.requests()[1], "g");
    assert_eq!(seen.len(), 1);
    assert!(seen[0].contains("mail__send"), "{seen:?}");
    assert_eq!(parked_call(&w.pool).await, None);
}

#[tokio::test]
async fn a_restart_while_waiting_keeps_the_request_listed_and_deciding_it_resumes_the_run() {
    let w = world("rs_restart", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    // The restart: a new process (empty registry), the same database. The startup recovery cancels a dead owner's pending approvals
    // (`cancel_pending_for_dead_owners`) and leaves a parked row alone.
    drop(w.a.deps.clone());
    kubeclaw_store::approval_request::cancel_pending_for_dead_owners(
        &w.pool,
        &[w.a.deps.background.instance_id()],
        kubeclaw_store::approval_request::STALE_PENDING_AFTER,
    )
    .await
    .unwrap();
    let b = instance(&w.pool, Router::new(vec![], vec![text("REPORT")]), Duration::from_secs(3600), None, 0).await;
    assert!(b.deps.turn_control.approvals().pending_all().is_empty(), "nothing is in memory");
    let (_, list) = api(&b, &b.alice, "GET", "/v1/approvals?status=pending", None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1, "the new instance lists the parked request: {list}");
    let (code, one) = api(&b, &b.alice, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!((code, one["arguments"].clone()), (200, json!({"to": "x@y"})));

    // The SSE snapshot of the new instance holds it; the decision is announced on the stream.
    let mut stream = b.http.get(format!("http://{}/v1/approval-events", b.addr)).bearer_auth(&b.alice).send().await.unwrap();
    let mut seen = String::new();
    tokio::time::timeout(WAIT, async {
        while !seen.contains(&id.to_string()) {
            seen.push_str(&String::from_utf8_lossy(&stream.chunk().await.unwrap().expect("the stream ended")));
        }
    })
    .await
    .expect("the snapshot");
    assert!(seen.contains("event: snapshot"), "{seen}");
    assert!(!seen.contains("x@y"), "the stream never carries arguments: {seen}");
    assert_eq!(decide(&b, &b.alice, id, "approve", &sha).await.0, 200);
    tokio::time::timeout(WAIT, async {
        while !seen.contains("event: approval.resolved") {
            seen.push_str(&String::from_utf8_lossy(&stream.chunk().await.unwrap().expect("the stream ended")));
        }
    })
    .await
    .expect("the resolved event");
    assert!(seen.contains("\"approved\""), "{seen}");

    resume(&b).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(sends(&b), vec![json!({"to": "x@y"})]);
    assert!(sends(&w.a).is_empty());
}

#[tokio::test]
async fn a_decision_racing_expiry_and_task_end_has_exactly_one_winner() {
    // Sequential orders first: task end wins, then a decision finds nothing to decide.
    let w = world("rs_race_end", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let events = w.a.deps.turn_control.approvals().subscribe();
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test'").execute(&w.pool).await.unwrap();
    pass(&w.a).await;
    assert_eq!(requests(&w.pool).await[0].1, "cancelled");
    assert_eq!(run_status(&w.pool).await, "cancelled");
    assert_eq!(events_until(&w.a.deps, events, ApprovalState::Cancelled).await.id, id);
    assert_eq!(outcome(&w.profile, "cancelled"), 1);
    let (code, v) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!((code, v["code"].as_str(), v["status"].as_str()), (409, Some("not_pending"), Some("cancelled")), "{v}");
    assert_eq!(approval_audits(&w.pool).await, vec![("cancelled".to_string(), Some(format!("channel:{CHAN}")))], "only the task end's row; the losing decision left none");
    assert_eq!(parked_call(&w.pool).await, None);

    // The decision wins first: the request is approved, and the task end then ends the run without it ever executing.
    let w = world("rs_race_dec", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test'").execute(&w.pool).await.unwrap();
    pass(&w.a).await;
    idle(&w.a).await;
    assert_eq!(requests(&w.pool).await[0].1, "approved");
    assert_eq!(run_status(&w.pool).await, "cancelled");
    assert!(sends(&w.a).is_empty(), "an approved call of an ended task never runs");
    assert_eq!(approval_audits(&w.pool).await.len(), 1);

    // All three at once around the expiry instant: whatever wins, exactly one terminal state, and the API answer agrees with it.
    let w = world("rs_race_all", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let events = w.a.deps.turn_control.approvals().subscribe();
    // Deterministic: the request is already past its expiry (back-dated in SQL, no wall-clock wait), so the three writers race over a row
    // that is due; whatever order they land in, exactly one wins.
    back_date(&w.pool).await;
    let (ended, decided, passed) = tokio::join!(
        async {
            sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test'").execute(&w.pool).await.unwrap();
        },
        decide(&w.a, &w.a.alice, id, "approve", &sha),
        pass(&w.a)
    );
    let _ = (ended, passed);
    pass(&w.a).await; // whatever the first pass found not due yet
    idle(&w.a).await;
    let r = requests(&w.pool).await;
    assert_eq!(r.len(), 1);
    assert!(["approved", "expired", "cancelled"].contains(&r[0].1.as_str()), "{r:?}");
    assert_eq!(decided.0 == 200, r[0].1 == "approved", "200 iff the decision won: {decided:?} vs {r:?}");
    assert_eq!(approval_audits(&w.pool).await.len(), 1, "exactly one audit row, the winner's");
    assert_eq!(approval_audits(&w.pool).await[0].0, r[0].1, "the audit reason is the terminal state");
    let resolved = events_until(&w.a.deps, events, match r[0].1.as_str() {
        "approved" => ApprovalState::Approved,
        "expired" => ApprovalState::Expired,
        _ => ApprovalState::Cancelled,
    })
    .await;
    assert_eq!(resolved.id, id);
    assert!(sends(&w.a).is_empty(), "the task ended: nothing runs either way");
}

#[tokio::test]
async fn an_operator_may_deny_a_parked_request_but_never_approve_it() {
    let w = world("rs_operator", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let events = w.a.deps.turn_control.approvals().subscribe();
    // The operator lists it (without arguments) and cannot read or approve it through the user API; there is no admin approve route.
    let (code, list) = api(&w.a, &w.a.op, "GET", "/admin/approvals?status=pending", None).await;
    assert_eq!(code, 200, "{list}");
    assert_eq!(list["items"][0]["id"], id.to_string());
    assert_eq!(list["items"][0]["user"]["username"], "alice");
    assert!(list["items"][0].get("arguments").is_none());
    let (code, _) = decide(&w.a, &w.a.op, id, "approve", &sha).await;
    assert_eq!(code, 404);
    // The admin run view shows the count and the pending approval id, never the parked call's contents.
    let run = run_id(&w.pool).await;
    let op: Uuid = sqlx::query_scalar("SELECT id FROM \"user\" WHERE username = 'op'").fetch_one(&w.pool).await.unwrap();
    grant_role(&w.pool, "user", &op.to_string(), "read", "admin:agent_runs").await;
    let (code, view) = api(&w.a, &w.a.op, "GET", &format!("/admin/agent-runs/{run}"), None).await;
    assert_eq!(code, 200, "{view}");
    assert_eq!((view["approvals"].clone(), view["pending_approval_id"].as_str(), view["status"].as_str()), (json!(true), Some(id.to_string().as_str()), Some("waiting")), "{view}");
    assert_eq!(view["approval_count"], 1);
    let raw = view.to_string();
    assert!(!raw.contains("parked_call") && !raw.contains("canonical_args") && !raw.contains("x@y"), "{raw}");
    let (code, _) = api(&w.a, &w.a.op, "POST", &format!("/admin/approvals/{id}/approve"), None).await;
    assert!(code == 404 || code == 405, "no admin approve: {code}");
    assert_eq!(requests(&w.pool).await[0].1, "pending");
    // Without the grant, no deny.
    let (code, _) = api(&w.a, &w.a.bob, "POST", &format!("/admin/approvals/{id}/deny"), None).await;
    assert_eq!(code, 403);
    // The deny: 200 with the stored row, SSE, metric, audit via admin; the run resumes with the operator text and the tool never runs.
    let (code, v) = api(&w.a, &w.a.op, "POST", &format!("/admin/approvals/{id}/deny"), None).await;
    assert_eq!((code, v["status"].as_str(), v["resolution"].as_str(), v["user"]["username"].as_str()), (200, Some("denied"), Some("admin"), Some("alice")), "{v}");
    assert_eq!(events_until(&w.a.deps, events, ApprovalState::Denied).await.id, id);
    assert_eq!(outcome(&w.profile, "denied"), 1);
    let audits = approval_audits(&w.pool).await;
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].0, "denied");
    assert!(audits[0].1.as_deref().is_some_and(|v| v.starts_with("admin:")), "{audits:?}");
    assert_eq!(approval_audit_runs(&w.pool).await, vec![Some(run_id(&w.pool).await)]);
    let (code, again) = api(&w.a, &w.a.op, "POST", &format!("/admin/approvals/{id}/deny"), None).await;
    assert_eq!((code, again["code"].as_str()), (409, Some("not_pending")), "{again}");
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec![OPERATOR_DENIED.to_string()]);
    assert!(sends(&w.a).is_empty());
}

#[tokio::test]
async fn a_task_ended_run_waiting_after_a_park_error_is_cleaned_up_by_the_agent_pass() {
    // The Task 3 note: a park whose transaction committed but whose caller saw a timeout ends the TASK failed and leaves the row waiting
    // with a pending request. The state is simply "task ended, run waiting, request pending": one pass ends the run and cancels the request.
    let w = world("rs_orphaned", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, _) = the_request(&w.pool).await;
    sqlx::query("UPDATE task SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', next_attempt_at = now()").execute(&w.pool).await.unwrap();
    pass(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "timed_out", "ended with its task");
    let r = requests(&w.pool).await;
    assert_eq!((r[0].0, r[0].1.as_str(), r[0].2.as_deref()), (id, "cancelled", Some("turn_cancelled")));
    assert_eq!(parked_call(&w.pool).await, None);
    assert!(stored(&w.pool).await.is_empty(), "the transcript is deleted with the run");
    assert_eq!(outcome(&w.profile, "cancelled"), 1);
}

#[tokio::test]
async fn the_consume_write_commits_before_the_approved_call_is_dispatched() {
    let w = world("rs_inflight", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    assert!(parked_call(&w.pool).await.is_some(), "positive control: the decision alone does not consume the call");
    let gate = Arc::new(kubeclaw_coordinator::fake_sync::Gate::new());
    let b = instance_holding(&w.pool, Router::new(vec![], vec![text("REPORT")]), Duration::from_secs(3600), None, 0, Some(gate.clone())).await;
    pass(&b).await;
    tokio::time::timeout(WAIT, async {
        while !b.cap.calls().iter().any(|(_, _, t)| t == "send") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the approved call was dispatched");
    // The tool is in flight: the call is already consumed, so a crash now can never run it again.
    assert_eq!(parked_call(&w.pool).await, None, "consumed BEFORE dispatch");
    assert_eq!(run_status(&w.pool).await, "running");
    gate.open();
    idle(&b).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(sends(&b), vec![json!({"to": "x@y"})]);
}

#[tokio::test]
async fn an_approval_is_not_consumed_by_a_call_whose_arguments_digest_changed_alone() {
    // The same guard rewrites the call both times (same reasons, same `rewritten_by`), but to other arguments the second time: only the
    // digest differs, so only the digest comparison can refuse the stored approval.
    let first = json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"to": "first@y"}});
    let w = world_guarded("rs_digest_only", vec![park_batch("orig@y")], Duration::from_secs(3600), 0, Some(first)).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(parked_call(&w.pool).await.unwrap()["canonical_args"], "{\"to\":\"first@y\"}");
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    let second = json!({"kubeclaw/verdict": "rewrite", "kubeclaw/arguments": {"to": "second@y"}});
    let b = instance(&w.pool, Router::new(vec![], vec![text("REPORT")]), Duration::from_secs(3600), Some(second), 0).await;
    resume(&b).await;
    assert!(sends(&b).is_empty() && sends(&w.a).is_empty(), "the approval was for other arguments: nothing runs");
    assert_eq!(run_status(&w.pool).await, "waiting");
    let call = parked_call(&w.pool).await.expect("parked again");
    assert_eq!((call["canonical_args"].as_str(), call["rewritten_by"].as_str()), (Some("{\"to\":\"second@y\"}"), Some("guard")));
    assert_eq!(requests(&w.pool).await.len(), 2);
}

/// Approves the one parked request of a fresh world, tampers with ONE stored field (`parked_call` and/or the request row, by `tamper`), then
/// resumes with the unchanged call on the same instance.
async fn approved_then_tampered(profile: &str, tamper: &[&str]) -> W {
    let w = world(profile, vec![park_batch("x@y"), text("REPORT"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    for sql in tamper {
        sqlx::query(sql).execute(&w.pool).await.unwrap();
    }
    resume(&w.a).await;
    w
}

#[tokio::test]
async fn an_approval_whose_reasons_alone_differ_parks_again() {
    let w = approved_then_tampered(
        "rs_reasons_only",
        &["UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{reasons}', '[\"something_else\"]'::jsonb)", "UPDATE approval_request SET reasons = '[\"something_else\"]'::jsonb"],
    )
    .await;
    assert!(sends(&w.a).is_empty(), "the approval was for other reasons: nothing runs");
    assert_eq!(run_status(&w.pool).await, "waiting");
    assert_eq!(requests(&w.pool).await.len(), 2);
}

#[tokio::test]
async fn an_approval_whose_rewritten_by_alone_differs_parks_again() {
    let w = approved_then_tampered(
        "rs_rewrite_only",
        &["UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{rewritten_by}', '\"some_guard\"'::jsonb)", "UPDATE approval_request SET rewritten_by = 'some_guard'"],
    )
    .await;
    assert!(sends(&w.a).is_empty(), "the approval was for a call rewritten by another guard: nothing runs");
    assert_eq!(run_status(&w.pool).await, "waiting");
    assert_eq!(requests(&w.pool).await.len(), 2);
}

#[tokio::test]
async fn an_approval_whose_tool_alone_differs_parks_again() {
    let w = approved_then_tampered(
        "rs_tool_only",
        &["UPDATE agent_run SET parked_call = jsonb_set(parked_call, '{tool}', '\"mail__other\"'::jsonb)", "UPDATE approval_request SET tool = 'mail__other'"],
    )
    .await;
    assert!(sends(&w.a).is_empty(), "the approval was for another tool: nothing runs");
    assert_eq!(run_status(&w.pool).await, "waiting");
    assert_eq!(requests(&w.pool).await.len(), 2);
}

#[tokio::test]
async fn a_parked_call_that_disagrees_with_its_request_row_fails_closed() {
    // Each field the resume cross-checks, tampered on the request row alone: the call is refused (with the stored text, which also clears
    // `parked_call`), it never runs, and no new request is raised.
    for (name, sql) in [
        ("digest", format!("UPDATE approval_request SET arguments_sha256 = '{}'", "f".repeat(64))),
        ("principal", "UPDATE approval_request SET principal = (SELECT id FROM \"user\" WHERE username = 'bob')".to_string()),
        ("tool", "UPDATE approval_request SET tool = 'mail__other'".to_string()),
        ("run", "UPDATE approval_request SET agent_run_id = NULL".to_string()),
    ] {
        let w = approved_then_tampered(&format!("rs_inconsistent_{name}"), &[&sql]).await;
        assert_eq!(run_status(&w.pool).await, "completed", "{name}");
        assert!(sends(&w.a).is_empty(), "{name}: the call never runs");
        assert_eq!(request_results(&w.a.router.requests()[1], "g"), vec![INCONSISTENT.to_string()], "{name}");
        assert_eq!(parked_call(&w.pool).await, None, "{name}: parked_call is cleared");
        assert_eq!(requests(&w.pool).await.len(), 1, "{name}: no new request");
    }
}

#[tokio::test]
async fn an_approval_is_not_consumed_by_the_same_call_under_another_tool_use_id() {
    // Approved once, the call `g` runs exactly once. The model then repeats the same tool with the same arguments under a DIFFERENT id:
    // that is a new call, so the gate asks again (a new request, the run parks again) and nothing else runs.
    let w = world("rs_other_id", vec![park_batch("x@y"), calls(&[("g2", "mail__send", json!({"to": "x@y"}))]), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    let mut events = w.a.deps.turn_control.approvals().subscribe();
    resume(&w.a).await;
    assert_eq!(sends(&w.a), vec![json!({"to": "x@y"})], "only the approved call ran");
    assert_eq!(run_status(&w.pool).await, "waiting", "the repeat under another id parks again");
    let r = requests(&w.pool).await;
    assert_eq!((r.len(), r[1].1.as_str()), (2, "pending"), "{r:?}");
    assert_eq!(parked_call(&w.pool).await.expect("parked_call")["tool_use_id"], "g2");
    // (d) the Created event of that new request carries no arguments, serialized the way the SSE stream sends it.
    let created = tokio::time::timeout(WAIT, async {
        loop {
            if let ApprovalEvent::Created(v) = events.recv().await.expect("the event stream") {
                return v;
            }
        }
    })
    .await
    .expect("a created event");
    assert_eq!(created.id, r[1].0);
    assert!(serde_json::to_value(&created).unwrap().get("arguments").is_none(), "Created carries no arguments");
}

/// Reads the stream until `needle` shows up, returning everything read.
async fn sse_until(resp: &mut reqwest::Response, needle: &str) -> String {
    tokio::time::timeout(WAIT, async {
        let mut seen = String::new();
        while !seen.contains(needle) {
            let chunk = resp.chunk().await.unwrap().expect("the stream ended");
            seen.push_str(&String::from_utf8_lossy(&chunk));
        }
        seen
    })
    .await
    .unwrap_or_else(|_| panic!("no `{needle}` on the stream"))
}

#[tokio::test]
async fn the_operator_list_and_the_sse_stream_carry_no_arguments() {
    let w = world("rs_no_args", vec![park_batch("secret@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    let (code, list) = api(&w.a, &w.a.op, "GET", "/admin/approvals?status=pending", None).await;
    assert_eq!(code, 200, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(!list.to_string().contains("secret@y") && list["items"][0].get("arguments").is_none(), "{list}");
    let mut sse = w.a.http.get(format!("http://{}/v1/approval-events", w.a.addr)).bearer_auth(&w.a.alice).send().await.unwrap();
    let snapshot = sse_until(&mut sse, &id.to_string()).await;
    assert!(!snapshot.contains("\"arguments\"") && !snapshot.contains("secret@y"), "{snapshot}");
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    let resolved = sse_until(&mut sse, "\"status\":\"approved\"").await;
    assert!(resolved.contains("approval.resolved"), "{resolved}");
    assert!(!resolved.contains("\"arguments\"") && !resolved.contains("secret@y"), "{resolved}");
}

#[tokio::test]
async fn another_users_approvals_key_cannot_decide_and_nothing_moves() {
    let w = world("rs_bob_key", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    // `bob` above is a password session. Here he holds a real `approvals: true` API key of his own.
    let r = w
        .a
        .http
        .post(format!("http://{}/v1/api-keys", w.a.addr))
        .bearer_auth(&w.a.bob)
        .json(&json!({"name": "bobs", "approvals": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201, "{:?}", r.text().await);
    let key = r.json::<Value>().await.unwrap()["key"].as_str().unwrap().to_string();
    let (code, list) = api(&w.a, &key, "GET", "/v1/approvals?status=pending", None).await;
    assert_eq!((code, list["items"].as_array().map(Vec::len)), (200, Some(0)), "the key works, and sees none of alice's");
    for decision in ["approve", "deny"] {
        let (code, _) = decide(&w.a, &key, id, decision, &sha).await;
        assert_eq!(code, 404, "bob's key may not {decision} alice's request");
    }
    assert_eq!(requests(&w.pool).await[0].1, "pending");
    assert_eq!(run_status(&w.pool).await, "waiting");
    assert!(approval_audits(&w.pool).await.is_empty());
}

// ------------------------------------------------------------------------------------------------ cross-task: compaction and erase

/// Every `tool_use` of `req` has exactly one `tool_result` after it, and every `tool_result` answers a `tool_use` of the request.
fn assert_paired(req: &CompletionRequest) {
    let mut uses: Vec<String> = Vec::new();
    let mut results: Vec<String> = Vec::new();
    for b in req.messages.iter().flat_map(|m| m.content.as_array().cloned().unwrap_or_default()) {
        match b["type"].as_str() {
            Some("tool_use") => uses.push(b["id"].as_str().unwrap_or_default().to_string()),
            Some("tool_result") => results.push(b["tool_use_id"].as_str().unwrap_or_default().to_string()),
            _ => {}
        }
    }
    uses.sort();
    results.sort();
    assert_eq!(uses, results, "every tool_use is answered exactly once");
}

/// A run whose transcript is compaction-sized parks on its gated call; after the decision it resumes, and the NEXT compaction folds the parked
/// batch with its late result: the summariser sees each tool_use of the batch paired with its result (the late `g` included), the tail keeps
/// the later pair, and no request the run ever sent has an unanswered tool_use.
#[tokio::test]
async fn a_compaction_after_a_park_folds_the_parked_tool_use_with_its_late_result() {
    let runs = vec![
        measured(park_batch("x@y"), 100_000), // large, but under the trigger (a measure over it at the park would leave no safe cut to compact at the resume)
        measured(calls(&[("r2", "plain", json!({}))]), 146_000),
        text("REPORT"),
    ];
    let w = world("rs_compact", runs, Duration::from_secs(3600), 0).await;
    w.a.router.push_summary(text("SUMMARY-ONE"));
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(w.a.router.requests().len(), 1, "the park ended the first execution before any compaction could run");
    assert!(w.a.router.summaries().is_empty(), "nothing compacts while the run waits, so the unanswered tool_use is never folded");
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    assert_eq!(sends(&w.a), vec![json!({"to": "x@y"})], "the approved call ran once");

    let sums = w.a.router.summaries();
    assert_eq!(sums.len(), 1, "one compaction after the resume");
    assert_paired(&sums[0]);
    let folded: Vec<String> = sums[0].messages.iter().flat_map(|m| m.content.as_array().cloned().unwrap_or_default()).filter(|b| b["type"] == "tool_result").map(|b| b["tool_use_id"].as_str().unwrap_or_default().to_string()).collect();
    assert_eq!(folded, ["a", "b", "g"], "the batch's results as stored (the `Not run` of b at the park, the late result of g at the resume), each paired");
    // the summariser's copy of a tool result is fenced as data
    let fenced = request_results(&sums[0], "g");
    assert_eq!(fenced.len(), 1);
    let lines: Vec<&str> = fenced[0].lines().collect();
    let token = lines[0].strip_prefix("BEGIN DATA ").expect("a fence token");
    assert_eq!(lines[1..], ["mail-sent".to_string(), format!("END DATA {token}")]);
    let reqs = w.a.router.requests();
    assert_eq!(reqs.len(), 3);
    for r in &reqs {
        assert_paired(r);
    }
    // After the compaction: the task row, the framed summary and the tail pair of `r2` only.
    let after: Vec<String> = reqs[2].messages.iter().flat_map(|m| m.content.as_array().cloned().unwrap_or_default()).filter(|b| b["type"] == "tool_use" || b["type"] == "tool_result").map(|b| b["id"].as_str().or(b["tool_use_id"].as_str()).unwrap_or_default().to_string()).collect();
    assert_eq!(after, ["r2", "r2"]);
    assert_eq!(common_task_status(&w.pool, task_id(&w.pool).await).await, "completed");
}

/// The conversation is erased while a run is parked (the operator's erase route): the parked request is cancelled with the run, announced as
/// SSE `Resolved` and counted `cancelled`, and no pending parked request is left.
#[tokio::test]
async fn erasing_the_conversation_while_parked_announces_and_counts_the_cancel() {
    let w = world("rs_erase", vec![park_batch("x@y")], Duration::from_secs(3600), 0).await;
    let (id, _sha) = the_request(&w.pool).await;
    let events = w.a.deps.turn_control.approvals().subscribe();
    let op: Uuid = sqlx::query_scalar("SELECT id FROM \"user\" WHERE username = 'op'").fetch_one(&w.pool).await.unwrap();
    grant_role(&w.pool, "user", &op.to_string(), "admin", "admin:conversations").await;
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let before = outcome(&w.profile, "cancelled");
    let r = w.a.http.delete(format!("http://{}/admin/conversations/{conv}", w.a.addr)).bearer_auth(&w.a.op).send().await.unwrap();
    assert_eq!(r.status().as_u16(), 204, "{:?}", r.text().await);
    let resolved = events_until(&w.a.deps, events, ApprovalState::Cancelled).await;
    assert_eq!(resolved.id, id);
    assert_eq!(resolved.agent_run.as_ref().map(|l| (l.profile.as_str(), l.mode.as_str())), Some((w.profile.as_str(), "background")), "the label travels with the cancel");
    assert_eq!(outcome(&w.profile, "cancelled") - before, 1, "counted once");
    let r = requests(&w.pool).await;
    assert_eq!((r[0].1.as_str(), r[0].2.as_deref()), ("cancelled", Some("turn_cancelled")));
    assert_eq!(approval_audits(&w.pool).await.last().map(|a| a.0.clone()), Some("cancelled".to_string()), "the erase audited the cancel");
    let (_, list) = api(&w.a, &w.a.alice, "GET", "/v1/approvals?status=pending", None).await;
    assert_eq!(list["items"].as_array().map(Vec::len), Some(0), "{list}");
}

/// P13: a parked decision is counted exactly once across the decision, the resume and a refusal at the resume.
#[tokio::test]
async fn a_parked_decision_counts_exactly_once_across_decide_resume_and_refuse() {
    // Approved, then run at the resume.
    let w = world("rs_count_ok", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    resume(&w.a).await;
    let all = |p: &str| ["approved", "denied", "expired", "cancelled", "refused"].map(|o| outcome(p, o));
    assert_eq!(all(&w.profile), [1, 0, 0, 0, 0], "approved once; the resume counts nothing");
    // Approved, then refused at the resume (the grant went away while parked).
    let w = world("rs_count_revoked", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    sqlx::query("DELETE FROM role_permission WHERE resource = 'capability:mail'").execute(&w.pool).await.unwrap();
    resume(&w.a).await;
    assert_eq!(all(&w.profile), [1, 0, 0, 0, 0], "the refusal at the resume is not a second outcome");
    // Denied: the refusal text at the resume is the decision's, not a new one.
    let w = world("rs_count_deny", vec![park_batch("x@y"), text("REPORT")], Duration::from_secs(3600), 0).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "deny", &sha).await.0, 200);
    resume(&w.a).await;
    assert_eq!(all(&w.profile), [0, 1, 0, 0, 0]);
}

// ------------------------------------------------------------------------------------------------ command-template tools (E13)

const EX_ARGS: fn() -> Value = || json!({"name": "alpha", "file": "dir/a.txt", "text": "payload"});

/// A gated command-template tool `ex` granted to alice.
async fn insert_ex(pool: &PgPool, alice: &PrincipalId, argv: Value) {
    let schema = json!({"type": "object", "required": ["name", "file", "text"], "properties": {"name": {"type": "string"}, "file": {"type": "string"}, "text": {"type": "string"}}});
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, requires_approval, exec) \
         VALUES ('ex', $1, 'ex', $2, '{}', '{}'::jsonb, 30, true, true, $3)",
    )
    .bind(format!("registry.example/ex@sha256:{}", "0".repeat(64)))
    .bind(&schema)
    .bind(json!({"argv": argv, "stdin": "{text}", "paths": {"file": "workspace"}}))
    .execute(pool)
    .await
    .unwrap();
    grant_both(pool, alice, CHAN, "tool:ex").await;
}

async fn ex_world(profile: &str, argv: Value) -> W {
    let w = world_unparked_ex(profile, vec![calls(&[("g", "ex", EX_ARGS())]), text("REPORT")], Duration::from_secs(3600), 0, None, Some(argv)).await;
    pass(&w.a).await;
    wait_status(&w.pool, "waiting").await;
    w
}

/// The composite string is parked, shown by the API with the symbolic workspace, and a resume under a NEW turn id (so a new
/// `/workspace/<turn id>`) re-renders to the same digest, consumes the approval and feeds the real path.
#[tokio::test]
async fn a_parked_exec_call_resumed_under_a_new_turn_id_keeps_its_digest_and_runs() {
    let w = ex_world("rs_exec_resume", json!(["/bin/tool", "{name}", "{file}"])).await;
    let (id, sha) = the_request(&w.pool).await;
    let parked_turn: String = sqlx::query_scalar("SELECT turn_id FROM approval_request").fetch_one(&w.pool).await.unwrap();

    let want = json!({"args": EX_ARGS(), "command": ["/bin/tool", "alpha", "<workspace>/dir/a.txt"], "stdin_sha256": kubeclaw_coordinator::turn::approval::arguments_sha256("payload")});
    let call = parked_call(&w.pool).await.expect("parked_call");
    assert_eq!(serde_json::from_str::<Value>(call["canonical_args"].as_str().unwrap()).unwrap(), want, "the composite string is what is parked");
    let (code, one) = api(&w.a, &w.a.alice, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!((code, one["arguments"].clone()), (200, want), "{one}");
    assert!(w.a.jobs.fed_for("ex").is_empty(), "nothing ran while parked");

    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    let fed = w.a.jobs.fed_for("ex");
    assert_eq!(fed.len(), 1, "the approved call ran exactly once");
    let cwd = fed[0]["cwd"].as_str().unwrap();
    assert_ne!(cwd, format!("/workspace/{parked_turn}"), "the resume ran under a new turn id");
    assert_eq!(fed[0]["argv"], json!(["/bin/tool", "alpha", format!("{cwd}/dir/a.txt")]));
    assert_eq!(requests(&w.pool).await.len(), 1, "the same digest: no second request was needed");
}

/// The template changed while the call was parked: the old approval's digest no longer matches, the call parks again.
#[tokio::test]
async fn a_changed_template_between_park_and_resume_refuses_the_old_approval() {
    let w = ex_world("rs_exec_changed", json!(["/bin/tool", "{name}", "{file}"])).await;
    let (id, sha) = the_request(&w.pool).await;
    assert_eq!(decide(&w.a, &w.a.alice, id, "approve", &sha).await.0, 200);
    sqlx::query("UPDATE tool_manifest SET exec = $1 WHERE name = 'ex'")
        .bind(json!({"argv": ["/bin/tool", "--extra", "{name}", "{file}"], "stdin": "{text}", "paths": {"file": "workspace"}}))
        .execute(&w.pool)
        .await
        .unwrap();
    resume(&w.a).await;
    assert!(w.a.jobs.fed_for("ex").is_empty(), "the changed command did not ride the old approval");
    assert_eq!(run_status(&w.pool).await, "waiting", "it parked again");
    let r = requests(&w.pool).await;
    assert_eq!(r.len(), 2, "{r:?}");
    assert_ne!(r[0].3, r[1].3, "the new request carries the new digest");
    let (_, one) = api(&w.a, &w.a.alice, "GET", &format!("/v1/approvals/{}", r[1].0), None).await;
    assert_eq!(one["arguments"]["command"], json!(["/bin/tool", "--extra", "alpha", "<workspace>/dir/a.txt"]));
}

/// Subagent thinking S4: a call that thought and then parked on an approval keeps its signed block in the stored rows, and the resume
/// sends it back unchanged, with the run's budget, together with the approved call's real result.
#[tokio::test]
async fn a_parked_approval_resume_keeps_the_signed_thinking_block() {
    let block = json!({"type": "thinking", "thinking": "secret-thought-P1", "signature": "P1"});
    let Script::Events(mut first) = park_batch("x@y") else { unreachable!() };
    first.insert(0, StreamEvent::ThinkingBlock(block.clone()));
    // The run is still `pending` after the parent turn: give this instance's own deps the budget, then claim it.
    let mut w = world_unparked("rs_think", vec![Script::Events(first), text("REPORT")], Duration::from_secs(3600), 0, None).await;
    Arc::get_mut(&mut w.a.deps).expect("no other holder of the deps").thinking_budget = Some(2000);
    pass(&w.a).await;
    wait_status(&w.pool, "waiting").await;
    let rows = stored(&w.pool).await;
    assert_eq!(rows[0].2[0], block, "the parked step's assistant row leads with the thinking block: {rows:?}");
    let (id, sha) = the_request(&w.pool).await;
    let (code, v) = decide(&w.a, &w.a.alice, id, "approve", &sha).await;
    assert_eq!(code, 200, "{v}");
    resume(&w.a).await;
    assert_eq!(run_status(&w.pool).await, "completed");
    let reqs = w.a.router.requests();
    assert_eq!(reqs.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![Some(2000), Some(2000)]);
    assert_eq!(reqs[1].messages[1].content[0], block, "the resume replays the signed block unchanged");
    assert_eq!(request_results(&reqs[1], "g"), vec!["mail-sent".to_string()]);
}
