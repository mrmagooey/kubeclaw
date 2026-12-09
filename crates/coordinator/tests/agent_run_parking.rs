//! Parking BACKGROUND subagent runs on approvals (docs/specs/2026-11-24-v2-agent-run-approvals.md P2, P5-P7, P11, P13, P15): a gated tool or a
//! guard `ask` inside a background run parks the run durably (row `waiting`, request pending, batch stored) and ends the process task; the
//! refusals (unpersisted run, anonymous principal, the park cap) never park; a started-from-a-user-less-turn run keeps the stripped list.
//!
//! The model is a `Router`: the parent's requests go to a scripted `FakeLlm`, a run's take the next script registered under its task text.
//! Every test uses its own profile name, so the process-global metric counters never overlap between tests.

mod common;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::approvals_world::{Sink, CHAN};
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps, tool_call};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::{run_metrics, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::approval::ApprovalEvent;
use kubeclaw_coordinator::turn::{run_turn, TurnKind};
use kubeclaw_coordinator::{FakeCapability, TurnDeps};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::task::TaskId;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const WAIT: Duration = Duration::from_secs(30);
const GUARD_URL: &str = "http://guard.test/mcp";
const CALL_HOOK: &str = "kubeclaw.on_tool_call";

const NO_USER: &str = "This tool requires approval but no user is present to approve it.";
const CANNOT_WAIT: &str = "This tool needs approval, but this run cannot wait for one.";
const TOO_MANY: &str = "This run has asked for approval too many times.";
const NOT_RUN: &str = "Not run: an earlier call in this step is waiting for approval. Call it again later.";

// ------------------------------------------------------------------------------------------------ the model

enum Script {
    Events(Vec<StreamEvent>),
    /// Answers `events` only after the gate is signalled.
    Gated(Arc<tokio::sync::Notify>, Vec<StreamEvent>),
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<HashMap<String, VecDeque<Script>>>,
    run_reqs: Mutex<Vec<CompletionRequest>>,
    entered: tokio::sync::Notify,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>) -> Self {
        Router { parent: FakeLlm::scripted(parent), runs: Mutex::default(), run_reqs: Mutex::default(), entered: tokio::sync::Notify::new() }
    }
    fn run(self, task: &str, turns: Vec<Vec<StreamEvent>>) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), turns.into_iter().map(Script::Events).collect());
        self
    }
    fn run_gated(self, task: &str, gate: Arc<tokio::sync::Notify>, events: Vec<StreamEvent>) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), VecDeque::from([Script::Gated(gate, events)]));
        self
    }
    fn run_requests(&self) -> Vec<CompletionRequest> {
        self.run_reqs.lock().unwrap().clone()
    }
    async fn wait_run_requests(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.run_reqs.lock().unwrap().len() >= n {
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
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let task = req.messages.first().and_then(|m| m.content.as_str()).unwrap_or_default().to_string();
        self.run_reqs.lock().unwrap().push(req);
        self.entered.notify_waiters();
        let turn = self.runs.lock().unwrap().get_mut(&task).and_then(VecDeque::pop_front);
        let events = match turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))? {
            Script::Events(events) => events,
            Script::Gated(gate, events) => {
                gate.notified().await;
                events
            }
        };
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

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    alice: PrincipalId,
    sink: Arc<Sink>,
    router: Arc<Router>,
    jobs: Arc<FakeJobRunner>,
    deps: Arc<TurnDeps>,
    profile: String,
}

/// alice on `chan-1` with `kubeclaw/start_agent`, the registry tools `reg_gated` (requires approval), `plain`, and `p1`, `p2` (parallel
/// safe), and the profile `profile` (all tools). `guard_ask_for` adds a guard capability that answers `ask` for those tool_use_ids.
/// The watcher polls every `poll`.
async fn world(router: Router, profile: &str, guard_ask_for: Option<&[&str]>, poll: Duration) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice").await;
    insert_channel(&pool, CHAN).await;
    for t in ["reg_gated", "plain", "p1", "p2"] {
        insert_tool(&pool, t).await;
        grant_both(&pool, &alice, CHAN, &format!("tool:{t}")).await;
    }
    sqlx::query("UPDATE tool_manifest SET requires_approval = true WHERE name = 'reg_gated'").execute(&pool).await.unwrap();
    sqlx::query("UPDATE tool_manifest SET parallel_safe = true WHERE name IN ('p1', 'p2')").execute(&pool).await.unwrap();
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
    let out = |n: &str| JobResult::Ok(json!({"content": [{"type": "text", "text": format!("{n}-out")}], "isError": false}));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from(["reg_gated", "plain", "p1", "p2"].map(|n| (n.to_string(), out(n))))));
    let mut cap = FakeCapability::new(vec![], HashMap::<String, CallResult>::new());
    if let Some(ids) = guard_ask_for {
        common::seed_capability(&pool, "guard", GUARD_URL, &[CALL_HOOK]).await;
        grant_both(&pool, &alice, CHAN, "capability:guard").await;
        cap = cap
            .with_endpoint_answer(GUARD_URL, CALL_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, Some(json!({"kubeclaw/verdict": "ask"})))
            .with_verdict_only_for(ids);
    }
    let router = Arc::new(router);
    let sink = Arc::new(Sink::default());
    let mut d = rich_deps(pool.clone(), router.clone(), Arc::new(cap), sink.clone());
    d.jobs = jobs.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: poll, agent_run_max_resumes: 0, ..Default::default() }));
    W { pool, _g: g, alice, sink, router, jobs, deps: Arc::new(d), profile: profile.to_string() }
}

/// The parent's script: `start_agent` of `profile` with `task`, then a closing text.
fn start_parent(profile: &str, task: &str) -> Vec<Vec<StreamEvent>> {
    vec![calls(&[("c1", START, json!({"profile": profile, "task": task}))]), text_turn("started")]
}

/// The parent's turn of `kind` (the model starts the run and answers).
async fn parent_turn(w: &W, kind: TurnKind) {
    let mut ctx = common::turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
    ctx.kind = kind;
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new())).await.expect("run_turn must not hang").expect("run_turn");
}

async fn start_runs(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps)).await.expect("the agent pass must not hang");
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

#[derive(Debug)]
struct Run {
    id: Uuid,
    task_id: Uuid,
    status: String,
    owner_null: bool,
    lease_null: bool,
    parked_call: Option<Value>,
    approvals: i32,
    effective_tools: Value,
}

async fn the_run(pool: &PgPool) -> Run {
    let r: (Uuid, Uuid, String, bool, bool, Option<Value>, i32, Value) = sqlx::query_as(
        "SELECT id, task_id, status, owner_instance IS NULL, lease_until IS NULL, parked_call, approvals, effective_tools FROM agent_run",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    Run { id: r.0, task_id: r.1, status: r.2, owner_null: r.3, lease_null: r.4, parked_call: r.5, approvals: r.6, effective_tools: r.7 }
}

async fn task_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1").bind(id).fetch_one(pool).await.unwrap()
}

/// `(state, parked, agent_run_id, tool)` of every approval row.
async fn requests(pool: &PgPool) -> Vec<(String, bool, Option<Uuid>, String)> {
    sqlx::query_as("SELECT state, parked, agent_run_id, tool FROM approval_request ORDER BY created_at, id").fetch_all(pool).await.unwrap()
}

/// The stored transcript: `(seq, role, content)`.
async fn stored(pool: &PgPool, run: Uuid) -> Vec<(i32, String, Value)> {
    let (_, _, rows) = kubeclaw_store::agent_run::load_transcript(pool, run).await.unwrap();
    rows.into_iter().map(|r| (r.seq, r.role, r.content)).collect()
}

/// The text of the tool_result of `tool_use_id` among stored `tool` rows.
fn stored_result(rows: &[(i32, String, Value)], tool_use_id: &str) -> Option<String> {
    rows.iter()
        .filter(|(_, role, _)| role == "tool")
        .flat_map(|(_, _, c)| c.as_array().cloned().unwrap_or_default())
        .find(|b| b["tool_use_id"] == tool_use_id)
        .map(|b| b["content"].as_str().map(str::to_string).unwrap_or_else(|| b["content"].to_string()))
}

fn run_tool_names(w: &W) -> Vec<String> {
    let mut names: Vec<String> = w.router.run_requests()[0].tools.iter().map(|t| t.name.clone()).collect();
    names.sort();
    names
}

fn calls_of(w: &W, tool: &str) -> usize {
    w.jobs.received().iter().filter(|(t, ..)| t == tool).count()
}

fn outcomes(profile: &str) -> [u64; 5] {
    ["approved", "denied", "expired", "cancelled", "refused"].map(|o| run_metrics::approvals_total(profile, "background", o))
}

fn run_ends(profile: &str) -> u64 {
    ["completed", "failed", "cancelled", "timed_out", "max_iterations", "context_exhausted"].iter().map(|s| run_metrics::runs_total(profile, "background", s)).sum()
}

async fn refuse_transcript_writes(pool: &PgPool) {
    sqlx::query("CREATE FUNCTION refuse_msg() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'injected transcript write failure'; END $$ LANGUAGE plpgsql").execute(pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE INSERT ON agent_run_message FOR EACH ROW EXECUTE FUNCTION refuse_msg()").execute(pool).await.unwrap();
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_background_gated_call_parks_the_run_and_ends_the_process_task() {
    // Serial batch [plain, reg_gated, plain]: the first runs, the second parks, the third is not run (P6, P7).
    let router = Router::new(start_parent("pk_park", "go"))
        .run("go", vec![calls(&[("a", "plain", json!({})), ("g", "reg_gated", json!({"x": 1})), ("b", "plain", json!({}))])]);
    let w = world(router, "pk_park", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    let before = the_run(&w.pool).await;
    assert_eq!(before.status, "pending");
    assert!(before.effective_tools.as_array().unwrap().contains(&json!("reg_gated")), "P2: a run started under a user keeps the gated tool: {:?}", before.effective_tools);
    let mut events = w.deps.turn_control.approvals().subscribe();

    start_runs(&w).await;
    idle(&w).await; // the process task ended and released its slot

    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "waiting");
    assert!(run.owner_null && run.lease_null, "a waiting row has no owner and no lease: {run:?}");
    assert_eq!(run.approvals, 1);
    assert!(!w.deps.background.is_agent_inflight(TaskId(run.task_id)), "the background concurrency slot was released");
    assert_eq!(task_status(&w.pool, run.task_id).await, "running", "the task stays running while the run waits");
    assert!(run_tool_names(&w).contains(&"reg_gated".to_string()), "the model was offered the gated tool: {:?}", run_tool_names(&w));

    // The request: pending, parked, labelled with the run; arguments only in parked_call.
    let reqs = requests(&w.pool).await;
    assert_eq!(reqs, vec![("pending".to_string(), true, Some(run.id), "reg_gated".to_string())]);
    let (id, expires): (Uuid, chrono::DateTime<chrono::Utc>) = sqlx::query_as("SELECT id, expires_at FROM approval_request").fetch_one(&w.pool).await.unwrap();
    assert!(expires > chrono::Utc::now() && expires <= chrono::Utc::now() + chrono::Duration::seconds(3601), "expires_at is now + the approval seconds: {expires}");
    let parked = run.parked_call.expect("parked_call");
    assert_eq!(parked["approval_id"], id.to_string());
    assert_eq!((parked["tool_use_id"].as_str(), parked["tool"].as_str(), parked["canonical_args"].as_str()), (Some("g"), Some("reg_gated"), Some("{\"x\":1}")));
    let sha: String = sqlx::query_scalar("SELECT arguments_sha256 FROM approval_request").fetch_one(&w.pool).await.unwrap();
    assert_eq!(parked["arguments_sha256"], sha);

    // The batch: the assistant row and the other results; none for the parked call.
    let rows = stored(&w.pool, run.id).await;
    assert_eq!(rows.iter().map(|r| (r.0, r.1.as_str())).collect::<Vec<_>>(), [(1, "assistant"), (2, "tool"), (3, "tool")], "{rows:?}");
    assert_eq!(stored_result(&rows, "a").as_deref().map(|t| t.contains("plain-out")), Some(true), "{rows:?}");
    assert_eq!(stored_result(&rows, "g"), None, "no result row for the parked call");
    assert_eq!(stored_result(&rows, "b").as_deref(), Some(NOT_RUN), "a call after the parked one is not run");
    assert_eq!(calls_of(&w, "plain"), 1, "only the call before the park ran");
    assert_eq!(calls_of(&w, "reg_gated"), 0, "the gated call did not run");

    // No channel prompt, no registry entry; the stream announced it; no run end and no approval outcome counted.
    assert!(w.sink.requests.lock().unwrap().is_empty(), "no prompt was sent to a channel");
    assert!(w.deps.turn_control.approvals().pending_all().is_empty(), "nothing is registered in memory");
    let created = loop {
        match tokio::time::timeout(WAIT, events.recv()).await.expect("the created event").unwrap() {
            ApprovalEvent::Created(v) => break v,
            ApprovalEvent::Resolved(_) => {}
        }
    };
    assert_eq!((created.id, created.parked), (id, true));
    let label = created.agent_run.expect("the run label");
    assert_eq!((label.id, label.profile.as_str(), label.mode.as_str()), (run.id, "pk_park", "background"));
    assert_eq!(outcomes(&w.profile), [0; 5], "a park is no approval outcome (Task 4 records those)");
    assert_eq!(run_ends(&w.profile), 0, "a park is no run end");
}

#[tokio::test]
async fn two_asked_calls_in_one_parallel_segment_park_exactly_one() {
    // p1 and p2 are parallel safe and both asked by the guard: ONE parks, the other is "Not run".
    let router = Router::new(start_parent("pk_two", "go")).run("go", vec![calls(&[("q1", "p1", json!({})), ("q2", "p2", json!({}))])]);
    let w = world(router, "pk_two", Some(&["q1", "q2"]), Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    start_runs(&w).await;
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "waiting");
    let reqs = requests(&w.pool).await;
    assert_eq!(reqs.len(), 1, "exactly one request: {reqs:?}");
    assert_eq!(reqs[0].3, "p1");
    assert_eq!(run.parked_call.as_ref().unwrap()["tool_use_id"], "q1");
    let rows = stored(&w.pool, run.id).await;
    assert_eq!(stored_result(&rows, "q1"), None);
    assert_eq!(stored_result(&rows, "q2").as_deref(), Some(NOT_RUN), "{rows:?}");
    assert_eq!(calls_of(&w, "p1") + calls_of(&w, "p2"), 0, "neither dispatched");
    assert!(w.sink.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn an_unpersisted_run_refuses_instead_of_parking() {
    let router = Router::new(start_parent("pk_unp", "go")).run("go", vec![tool_call("g", "reg_gated", json!({})), text_turn("REPORT")]);
    let w = world(router, "pk_unp", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    refuse_transcript_writes(&w.pool).await;
    start_runs(&w).await;
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "completed", "the run goes on and ends");
    assert!(requests(&w.pool).await.is_empty(), "nothing parked, no request");
    assert_eq!(common::result_text(&w.router.run_requests()[1], "g"), CANNOT_WAIT);
    assert_eq!(calls_of(&w, "reg_gated"), 0);
    assert_eq!(outcomes(&w.profile), [0, 0, 0, 0, 1], "counted refused");
}

#[tokio::test]
async fn an_anonymous_principal_refuses_instead_of_parking() {
    let router = Router::new(start_parent("pk_anon", "go")).run("go", vec![tool_call("g", "reg_gated", json!({})), text_turn("REPORT")]);
    let w = world(router, "pk_anon", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    // The row is re-pointed at the anonymous principal (which may not start tasks, so only a stored row can model it), granted the tool.
    sqlx::query("UPDATE agent_run SET principal = $1").bind(kubeclaw_store::ANONYMOUS_PRINCIPAL).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE task SET principal = $1").bind(kubeclaw_store::ANONYMOUS_PRINCIPAL).execute(&w.pool).await.ok();
    let anon = PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL);
    grant_both(&w.pool, &anon, CHAN, "tool:reg_gated").await;
    // The anonymous principal fails closed at the quota step without a bucket: give it one so the call reaches the gate.
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'tool_invocation', 100, 100, 1, now())",
    )
    .bind(anon.0)
    .execute(&w.pool)
    .await
    .unwrap();
    start_runs(&w).await;
    idle(&w).await;
    assert!(requests(&w.pool).await.is_empty(), "nothing parked for the anonymous principal");
    assert_eq!(common::result_text(&w.router.run_requests()[1], "g"), CANNOT_WAIT);
    assert_eq!(calls_of(&w, "reg_gated"), 0);
    assert_eq!(outcomes(&w.profile), [0, 0, 0, 0, 1]);
}

#[tokio::test]
async fn the_park_cap_is_enforced() {
    let router = Router::new(start_parent("pk_cap", "go")).run("go", vec![tool_call("g", "reg_gated", json!({})), text_turn("REPORT")]);
    let w = world(router, "pk_cap", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    sqlx::query("UPDATE agent_run SET approvals = 10").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "completed");
    assert!(requests(&w.pool).await.is_empty());
    assert_eq!(common::result_text(&w.router.run_requests()[1], "g"), TOO_MANY);
    assert_eq!(outcomes(&w.profile), [0, 0, 0, 0, 1]);

    // The twin one request below the cap parks.
    let router = Router::new(start_parent("pk_cap9", "go")).run("go", vec![tool_call("g", "reg_gated", json!({}))]);
    let w = world(router, "pk_cap9", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    sqlx::query("UPDATE agent_run SET approvals = 9").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_eq!((run.status.as_str(), run.approvals), ("waiting", 10));
    assert_eq!(requests(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn a_task_that_ended_before_the_park_ends_the_run_and_leaves_no_request() {
    // A long watcher poll: only the park transaction can notice. The task is cancelled while the run's model call is held.
    let gate = Arc::new(tokio::sync::Notify::new());
    let router = Router::new(start_parent("pk_ended", "go")).run_gated("go", gate.clone(), tool_call("g", "reg_gated", json!({})));
    let w = world(router, "pk_ended", None, Duration::from_secs(3600)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    start_runs(&w).await;
    w.router.wait_run_requests(1).await;
    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "running");
    assert!(kubeclaw_store::task::cancel_task_system(&w.pool, TaskId(run.task_id), "test").await.unwrap(), "the task was cancelled");
    gate.notify_one();
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "cancelled", "the run ended as complete_run ends a run under an ended task");
    assert!(run.parked_call.is_none());
    assert!(requests(&w.pool).await.is_empty(), "no request was left");
    assert_eq!(calls_of(&w, "reg_gated"), 0);
}

#[tokio::test]
async fn a_fenced_park_writes_nothing() {
    // The assistant row's own write bumps the execution (a recovery elsewhere would): the park transaction is fenced.
    let router = Router::new(start_parent("pk_fence", "go")).run("go", vec![tool_call("g", "reg_gated", json!({}))]);
    let w = world(router, "pk_fence", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    sqlx::query("CREATE FUNCTION bump() RETURNS trigger AS $$ BEGIN UPDATE agent_run SET execution = execution + 100 WHERE id = NEW.run_id; RETURN NEW; END $$ LANGUAGE plpgsql").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER bump_after AFTER INSERT ON agent_run_message FOR EACH ROW EXECUTE FUNCTION bump()").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_ne!(run.status, "waiting", "a fenced park does not park");
    assert_eq!((run.parked_call, run.approvals), (None, 0));
    assert!(requests(&w.pool).await.is_empty(), "no request");
    let rows = stored(&w.pool, run.id).await;
    assert_eq!(rows.iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), ["assistant"], "only the pre-batch write exists; the park wrote no batch row: {rows:?}");
    assert_eq!(run_ends(&w.profile), 0, "a fenced owner counts nothing");
}

#[tokio::test]
async fn a_run_started_from_a_user_less_parent_keeps_the_stripped_list() {
    // Twin of the parking test: the same profile, tools and script, but the parent is a scheduled turn (no user): the gated tool is not
    // stored, not offered, and a call of it is the unknown tool.
    let router = Router::new(start_parent("pk_nouser", "go")).run("go", vec![tool_call("g", "reg_gated", json!({})), text_turn("REPORT")]);
    let w = world(router, "pk_nouser", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Scheduled).await;
    let run = the_run(&w.pool).await;
    let stored: Vec<&str> = run.effective_tools.as_array().unwrap().iter().filter_map(Value::as_str).collect();
    assert!(!stored.contains(&"reg_gated") && stored.contains(&"plain"), "the stored list is stripped: {stored:?}");
    start_runs(&w).await;
    idle(&w).await;
    assert!(!run_tool_names(&w).contains(&"reg_gated".to_string()), "{:?}", run_tool_names(&w));
    assert!(requests(&w.pool).await.is_empty());
    assert_eq!(calls_of(&w, "reg_gated"), 0);
    assert_eq!(the_run(&w.pool).await.status, "completed", "nothing parked");
}

#[tokio::test]
async fn a_restart_only_narrows_the_stored_tool_list() {
    // Admitted under a user (gated tool stored), then the stored list loses it before the claim: the re-evaluation (which allows gated
    // tools) never adds it back.
    let router = Router::new(start_parent("pk_narrow", "go")).run("go", vec![text_turn("REPORT")]);
    let w = world(router, "pk_narrow", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    sqlx::query("UPDATE agent_run SET effective_tools = '[\"plain\"]'::jsonb").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(run_tool_names(&w), ["plain"]);
}

#[tokio::test]
async fn a_user_less_background_run_refuses_a_guard_ask_instead_of_parking() {
    // P1, P2: a run started from a scheduled parent has no user, so its stored `approval_reachable` is false. An ORDINARY tool (`plain`,
    // not gated) that a guard answers `ask` for is refused with the no-user text: no request row, no park, the tool never ran. (No capability
    // can start a BACKGROUND run: `admit_for_capability` admits foreground only, so there is no capability-started twin to test.)
    let router = Router::new(start_parent("pk_noreach", "go")).run("go", vec![tool_call("g", "plain", json!({})), text_turn("REPORT")]);
    let w = world(router, "pk_noreach", Some(&["g"]), Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Scheduled).await;
    let reachable: bool = sqlx::query_scalar("SELECT approval_reachable FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert!(!reachable, "decided at admission: no user under a scheduled parent");
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "completed", "nothing parked");
    assert!(requests(&w.pool).await.is_empty(), "no request row");
    assert_eq!(common::result_text(&w.router.run_requests()[1], "g"), NO_USER);
    assert_eq!(calls_of(&w, "plain"), 0);
    assert_eq!(outcomes(&w.profile), [0, 0, 0, 0, 1], "counted refused");

    // The twin under a user parks (the guard ask on the same ordinary tool).
    let router = Router::new(start_parent("pk_reach", "go")).run("go", vec![tool_call("g", "plain", json!({}))]);
    let w = world(router, "pk_reach", Some(&["g"]), Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    let reachable: bool = sqlx::query_scalar("SELECT approval_reachable FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert!(reachable);
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "waiting");
    assert_eq!(requests(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn persistence_failing_mid_run_turns_a_later_approval_into_a_refusal() {
    // The first batch persists (the run is parkable then); the transcript write after it fails, the run goes on unpersisted, and the next
    // call that needs approval is refused CannotWait (T5, P6) instead of parking.
    let router = Router::new(start_parent("pk_mid", "go")).run(
        "go",
        vec![tool_call("a", "plain", json!({})), tool_call("g", "reg_gated", json!({})), text_turn("REPORT")],
    );
    let w = world(router, "pk_mid", None, Duration::from_millis(25)).await;
    parent_turn(&w, TurnKind::Inbound).await;
    // seq 1 = the first assistant row, 2 = its tool row; from the third row on a write fails.
    sqlx::query("CREATE FUNCTION refuse_late() RETURNS trigger AS $$ BEGIN IF NEW.seq >= 3 THEN RAISE EXCEPTION 'injected late failure'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_late BEFORE INSERT ON agent_run_message FOR EACH ROW EXECUTE FUNCTION refuse_late()").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "completed", "the run goes on and ends");
    assert!(requests(&w.pool).await.is_empty(), "nothing parked after persistence went off");
    assert_eq!(common::result_text(&w.router.run_requests()[2], "g"), CANNOT_WAIT);
    assert_eq!(calls_of(&w, "plain"), 1);
    assert_eq!(calls_of(&w, "reg_gated"), 0);
}
