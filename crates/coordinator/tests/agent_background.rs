//! Subagents, task 6 (docs/specs/2026-11-21-v2-subagents.md 4.5, Q16, Q17, Q22, R1-R5, P3): `kubeclaw/start_agent` creates a background
//! task plus a `pending` run; the agent pass of a task tick claims it and spawns the run; the result arrives through the ordinary task
//! delivery path; a watcher on the task row stops the run when the task ends.
//!
//! The model is a `Router`: parent requests (and the follow-up turns task delivery starts) go to a scripted `FakeLlm`; a run's requests
//! take the next script registered under the run's task text. A script can `Never` finish, which holds a run in its model call until
//! something stops it. Tests wait on events (a run request arriving, the in-flight set draining), never on fixed sleeps.
//! Every refusal test has an accepted twin that differs only in the property under test.

mod common;

use async_trait::async_trait;
use futures::StreamExt;
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps, seed_capability, seed_capability_with_uses, seed_service_principal, tool, tool_call, RecordingSink};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::fake_sync::Rendezvous;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::gateway::{router, GatewayConfig, GatewayState};
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent::{
    AGENT_CAPACITY_TEXT, AGENT_QUOTA_TEXT, AGENT_REGISTRATION_FAILED_TEXT, RESTART_TEXT,
};
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::{tool_use_id, DeliveryOutcome};
use kubeclaw_coordinator::task::tools::{CancelTaskBuiltin, JoinTasksBuiltin};
use kubeclaw_coordinator::task::{agent_pass, task_header, task_tick, task_tick_and_wait, task_tick_groups_and_wait, AGENT_TIMEOUT_RESULT_TEXT, JOIN_HINT};
use kubeclaw_coordinator::turn::agent::{run_metrics, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::task::{self as store_task, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const CHAN: &str = "chan-a";
const WAIT: Duration = Duration::from_secs(30);
/// The watcher's poll in these tests: short, so a stop is seen quickly (the production default is seconds).
const POLL: Duration = Duration::from_millis(25);

// ------------------------------------------------------------------------------------------------ the model

enum Script {
    Events(Vec<StreamEvent>),
    /// The model call never returns: the run is held inside it until something drops it.
    Never,
    /// The model call answers `text` only after the gate is signalled.
    Gated(Arc<tokio::sync::Notify>, String),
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
    /// The run of `task` answers its first request with `first`, then its second request never returns.
    fn run_then_never(self, task: &str, first: Vec<StreamEvent>) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), VecDeque::from([Script::Events(first), Script::Never]));
        self
    }
    fn run_gated(self, task: &str, gate: Arc<tokio::sync::Notify>, text: &str) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), VecDeque::from([Script::Gated(gate, text.to_string())]));
        self
    }
    fn run_never(self, task: &str) -> Self {
        self.runs.lock().unwrap().insert(task.to_string(), VecDeque::from([Script::Never]));
        self
    }
    fn run_requests(&self) -> Vec<CompletionRequest> {
        self.run_reqs.lock().unwrap().clone()
    }
    fn parent_requests(&self) -> Vec<CompletionRequest> {
        self.parent.requests()
    }
    /// Completes once at least `n` run requests have arrived (an event, not a sleep).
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

fn is_run_request(req: &CompletionRequest) -> bool {
    req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX))
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !is_run_request(&req) {
            return self.parent.complete(req).await;
        }
        let task = req.messages.first().and_then(|m| m.content.as_str()).unwrap_or_default().to_string();
        self.run_reqs.lock().unwrap().push(req);
        self.entered.notify_waiters();
        let turn = {
            let mut runs = self.runs.lock().unwrap();
            runs.get_mut(&task).and_then(VecDeque::pop_front).or_else(|| runs.get_mut("*").and_then(VecDeque::pop_front))
        };
        match turn.ok_or_else(|| anyhow::anyhow!("Router: no scripted turn for the run of {task:?}"))? {
            Script::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()))),
            Script::Never => Ok(Box::pin(futures::stream::pending())),
            Script::Gated(gate, text) => Ok(Box::pin(
                futures::stream::once(async move {
                    gate.notified().await;
                    Ok(StreamEvent::TextDelta(text))
                })
                .chain(futures::stream::iter(vec![Ok(StreamEvent::End { stop_reason: "end_turn".into() })])),
            )),
        }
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

fn start_call<'a>(id: &'a str, task: &str) -> (&'a str, &'static str, Value) {
    (id, START, json!({"profile": "general", "task": task}))
}

fn job_ok(text: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    router: Arc<Router>,
    cap: Arc<FakeCapability>,
    sink: Arc<RecordingSink>,
    principal: PrincipalId,
}

/// A user granted `start_agent` and the seeded `general` profile on channel `chan-a`, with registry tools `tools` (each granted). The
/// watcher polls every `POLL`.
async fn world_full(router: Router, jobs: FakeJobRunner, cap: FakeCapability, tools: &[&str], limits: Option<AgentRunLimits>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    for t in tools {
        insert_tool(&pool, t).await;
        grant_both(&pool, &principal, CHAN, &format!("tool:{t}")).await;
    }
    grant_both(&pool, &principal, CHAN, &format!("tool:{START}")).await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let router = Arc::new(router);
    let jobs = Arc::new(jobs);
    let cap = Arc::new(cap);
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(pool.clone(), router.clone(), cap.clone(), sink.clone());
    deps.jobs = jobs.clone();
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: POLL, agent_run_max_resumes: 0, ..Default::default() }));
    if let Some(limits) = limits {
        deps.turn_control = Arc::new(TurnControl::new(Duration::from_secs(60)).with_agent_run_limits(limits));
    }
    W { pool, _g: g, deps: Arc::new(deps), router, cap, sink, principal }
}

async fn world(router: Router) -> W {
    world_full(router, FakeJobRunner::new(HashMap::new()), FakeCapability::new(vec![], HashMap::new()), &[], None).await
}

async fn ctx(w: &W) -> TurnContext {
    common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await
}

/// The parent's turn: the model starts what the script says and answers.
async fn turn(w: &W) {
    tokio::time::timeout(WAIT, run_turn(&w.deps, ctx(w).await, Some("hi".to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn");
}

/// The text of the tool_result answering `id` in the parent model's LAST request.
fn parent_saw(w: &W, id: &str) -> String {
    common::result_text(w.router.parent_requests().last().expect("a parent request"), id)
}

async fn idle(w: &W) {
    tokio::time::timeout(WAIT, w.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

/// The agent pass alone, bounded: it claims the pending runs and spawns them. A whole tick would also deliver, and a fast run can finish
/// (and be delivered) inside the same tick, which would make "what the next tick delivers" a race.
async fn start_runs(w: &W) {
    tokio::time::timeout(WAIT, agent_pass(&w.deps)).await.expect("the agent pass must not hang");
}

/// One tick, bounded.
async fn tick(w: &W) -> Vec<(TaskId, DeliveryOutcome)> {
    tokio::time::timeout(WAIT, task_tick_and_wait(&w.deps)).await.expect("a task tick must not hang")
}

#[derive(Debug)]
struct Run {
    id: Uuid,
    status: String,
    task_id: Option<Uuid>,
    parent_tool_use_id: String,
    iterations: i32,
    model_calls: i32,
    preview: String,
}

async fn runs(pool: &PgPool) -> Vec<Run> {
    let rows: Vec<(Uuid, String, Option<Uuid>, String, i32, i32, String)> = sqlx::query_as(
        "SELECT id, status, task_id, parent_tool_use_id, iterations, model_calls, result_preview FROM agent_run ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|(id, status, task_id, parent_tool_use_id, iterations, model_calls, preview)| Run {
            id,
            status,
            task_id,
            parent_tool_use_id,
            iterations,
            model_calls,
            preview,
        })
        .collect()
}

async fn the_run(pool: &PgPool) -> Run {
    let mut all = runs(pool).await;
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

async fn task_row(pool: &PgPool, id: Uuid) -> store_task::TaskRow {
    store_task::get_task(pool, TaskId(id)).await.unwrap().expect("the task row")
}

async fn task_status(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM task WHERE id = $1").bind(id).fetch_one(pool).await.unwrap()
}

/// Polls until `check` holds: used only where a detached spawn has no await point to join.
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(WAIT, async {
        while !check().await {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never became true: {what}"));
}

/// Starts one background run that then blocks forever in its first model call, and returns once the run is inside that call.
async fn started_and_blocked(task: &str) -> (W, Run) {
    let router = Router::new(vec![calls(&[start_call("c1", task)]), text_turn("started"), text_turn("noted")]).run_never(task);
    let w = world(router).await;
    turn(&w).await;
    let row = the_run(&w.pool).await;
    assert_eq!(row.status, "pending");
    tick(&w).await;
    w.router.wait_run_requests(1).await;
    let row = the_run(&w.pool).await;
    assert_eq!(row.status, "running", "the agent pass claimed it and the run is inside its model call");
    (w, row)
}

// ------------------------------------------------------------------------------------------------ start

#[tokio::test]
async fn start_agent_creates_a_task_and_a_pending_run() {
    let w = world(Router::new(vec![calls(&[start_call("c1", "look at\nthe thing")]), text_turn("done")])).await;
    turn(&w).await;

    let run = the_run(&w.pool).await;
    assert_eq!((run.status.as_str(), run.parent_tool_use_id.as_str()), ("pending", "c1"));
    let task = task_row(&w.pool, run.task_id.expect("a pending run has its task")).await;
    assert_eq!((task.source.as_str(), task.capability.as_str()), ("agent", "general"));
    assert_eq!(task.external_id, format!("agent:{}", run.id));
    assert_eq!(task.id.0, run.id, "the run and its task share the pre-generated id");
    assert_eq!(task.status, store_task::TaskStatus::Running);
    assert_eq!(task.origin_tool.as_deref(), Some("kubeclaw/start_agent"), "D11: create_task stores the constant for an agent task (it is not a safe per-tool name, so the filter is bypassed); delivery still checks the tool by constant");
    assert_eq!(task.description, "subagent general: look at the thing", "one clean line");
    assert!(task.deadline_at > chrono::Utc::now() + chrono::Duration::minutes(59), "the profile's default deadline of 3600 s");
    assert_eq!(
        parent_saw(&w, "c1"),
        format!("task {} started: subagent general: look at the thing{JOIN_HINT}", task.id.0)
    );
    assert!(w.router.run_requests().is_empty(), "start_agent starts nothing itself: the agent pass does");
    // The wake signal is stored as a permit: the scheduler loop would start the run at once.
    tokio::time::timeout(WAIT, w.deps.background.wake_notified()).await.expect("start_agent woke the agent pass");
}

#[tokio::test]
async fn start_agent_charges_task_create_and_a_refusal_leaves_no_run() {
    let w = world(Router::new(vec![calls(&[start_call("c1", "t")]), text_turn("done")])).await;
    // One token, no refill, none left: the start is refused (twin: without the bucket the test above starts).
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'task_create', 0, 1, 0, now())",
    )
    .bind(w.principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
    turn(&w).await;
    assert_eq!(parent_saw(&w, "c1"), AGENT_QUOTA_TEXT);
    assert!(runs(&w.pool).await.is_empty(), "a refused start has no run row");
    let (status, by): (String, Option<String>) = sqlx::query_as("SELECT status, cancelled_by FROM task").fetch_one(&w.pool).await.unwrap();
    assert_eq!((status.as_str(), by.as_deref()), ("cancelled", Some("system:quota")), "born cancelled, like a refused Job");
}

#[tokio::test]
async fn the_configured_limit_is_enforced_for_subagent_runs() {
    let router = Router::new(vec![calls(&[start_call("c1", "a"), start_call("c2", "b"), start_call("c3", "c"), start_call("c4", "d")]), text_turn("done")]);
    let mut w = world(router).await;
    Arc::get_mut(&mut w.deps).expect("the deps are not shared yet").turn_control =
        Arc::new(TurnControl::new(Duration::from_secs(60)).with_max_running_tasks_per_principal(3));
    turn(&w).await;
    for id in ["c1", "c2", "c3"] {
        assert!(parent_saw(&w, id).contains("started: subagent general"), "{}", parent_saw(&w, id));
    }
    assert_eq!(parent_saw(&w, "c4"), kubeclaw_coordinator::task::agent::agent_limit_text(3));
    assert!(parent_saw(&w, "c4").ends_with("(limit 3)"));
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'agent' AND status <> 'cancelled'").fetch_one(&w.pool).await.unwrap();
    assert_eq!(tasks, 3);
}

#[tokio::test]
async fn global_cap_refuses_the_fifty_first() {
    // R3: the cap is lowered instead of inserting 50 rows. Three starts against a cap of two.
    let limits = AgentRunLimits { max_background: 2, ..AgentRunLimits::default() };
    let router = Router::new(vec![calls(&[start_call("c1", "a"), start_call("c2", "b"), start_call("c3", "c")]), text_turn("done")]);
    let w = world_full(router, FakeJobRunner::new(HashMap::new()), FakeCapability::new(vec![], HashMap::new()), &[], Some(limits)).await;
    turn(&w).await;
    assert!(parent_saw(&w, "c1").contains("started: subagent general: a"), "{}", parent_saw(&w, "c1"));
    assert!(parent_saw(&w, "c2").contains("started: subagent general: b"));
    assert_eq!(parent_saw(&w, "c3"), AGENT_CAPACITY_TEXT, "the third start is over the cap");
    assert_eq!(AGENT_CAPACITY_TEXT, "too many subagents are running; try later");
    let tasks: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'agent'").fetch_one(&w.pool).await.unwrap();
    assert_eq!((tasks, runs(&w.pool).await.len()), (2, 2), "the refused start wrote nothing");
}

#[tokio::test]
async fn a_start_that_fails_after_its_task_row_exists_cancels_the_task() {
    let w = world(Router::new(vec![calls(&[start_call("c1", "t")]), text_turn("done")])).await;
    sqlx::query("CREATE FUNCTION refuse_agent_run() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected insert fault'; END $$")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse_agent_run BEFORE INSERT ON agent_run FOR EACH ROW EXECUTE FUNCTION refuse_agent_run()")
        .execute(&w.pool)
        .await
        .unwrap();
    turn(&w).await;
    assert_eq!(parent_saw(&w, "c1"), AGENT_REGISTRATION_FAILED_TEXT);
    assert!(runs(&w.pool).await.is_empty());
    eventually("the orphan task is cancelled", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM task WHERE source = 'agent' AND status = 'cancelled' AND cancelled_by = 'system:agent_start_failed'")
            .fetch_one(&w.pool)
            .await
            .unwrap()
            == 1
    })
    .await;
}

// ------------------------------------------------------------------------------------------------ the run and its result

#[tokio::test]
async fn the_agent_pass_starts_a_pending_run_and_delivers_its_result() {
    let router = Router::new(vec![calls(&[start_call("c1", "find it")]), text_turn("started"), text_turn("noted the report")])
        .run("find it", vec![text_turn("REPORT: found it")]);
    let w = world(router).await;
    turn(&w).await;
    let before = the_run(&w.pool).await;
    assert_eq!(before.status, "pending");

    start_runs(&w).await; // the agent pass spawns the run and returns without awaiting it
    idle(&w).await;
    let run = the_run(&w.pool).await;
    assert_eq!((run.status.as_str(), run.iterations, run.model_calls), ("completed", 1, 1));
    assert_eq!(run.preview, "", "D4: a completed run holds no model text until the parent's guard has ruled on its delivery");
    let task = task_row(&w.pool, run.task_id.unwrap()).await;
    assert_eq!(task.status, store_task::TaskStatus::Completed, "completed through the ordinary task path");

    let outcomes = tick(&w).await; // delivery: the follow-up turn
    assert_eq!(outcomes, vec![(task.id, DeliveryOutcome::Started)]);
    let follow_up = w.router.parent_requests().last().unwrap().clone();
    let text = common::result_text(&follow_up, &tool_use_id(task.id));
    let header = task_header(&task.id.0.to_string(), "agent", "general", "completed");
    assert!(text.starts_with(&header), "{text}");
    assert!(
        text.contains(&format!("[subagent run {} (profile general) finished: completed; 1 iterations, 0 tool calls;", run.id)),
        "{text}"
    );
    assert!(text.contains("REPORT: found it"), "{text}");
    assert_eq!(the_run(&w.pool).await.preview, "REPORT: found it", "delivered: the guarded text, without the framing header line");
    assert!(run_metrics::runs_total("general", "background", "completed") >= 1);
}

const GUARD_URL: &str = "http://guard.test/mcp";
const RESULT_HOOK: &str = "kubeclaw.on_tool_result";

/// A mandatory (`scope: all`) `on_tool_result` guard served by `cap`.
async fn seed_result_guard(w: &W) {
    seed_capability(&w.pool, "guard", GUARD_URL, &[RESULT_HOOK]).await;
    sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'guard'")
        .bind(json!({RESULT_HOOK: {"scope": "all"}}))
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn admin_view_shows_the_guarded_preview_background() {
    let make = |guarded: bool| async move {
        let router = Router::new(vec![calls(&[start_call("c1", "find it")]), text_turn("started"), text_turn("noted")])
            .run("find it", vec![text_turn("SECRET-REPORT")]);
        let cap = if guarded {
            FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
                GUARD_URL,
                RESULT_HOOK,
                CallResult { content: json!([{"type": "text", "text": "REDACTED-REPORT"}]), is_error: false, structured_content: None },
                Some(json!({"kubeclaw/verdict": "replace"})),
            )
        } else {
            FakeCapability::new(vec![], HashMap::new())
        };
        let w = world_full(router, FakeJobRunner::new(HashMap::new()), cap, &[], None).await;
        if guarded {
            seed_result_guard(&w).await;
        }
        turn(&w).await;
        start_runs(&w).await;
        idle(&w).await;
        assert_eq!(the_run(&w.pool).await.preview, "", "completed but not yet delivered");
        let outcomes = tick(&w).await;
        assert_eq!(outcomes.len(), 1);
        the_run(&w.pool).await.preview
    };
    assert_eq!(make(true).await, "REDACTED-REPORT", "the admin view holds what the parent was allowed to see");
    assert_eq!(make(false).await, "SECRET-REPORT", "twin: no guard, the report itself");
}

/// `(input_tokens, output_tokens, model_calls, iterations, tool_calls)` of the only run.
async fn spent(pool: &PgPool) -> (i64, i64, i32, i32, i32) {
    sqlx::query_as("SELECT input_tokens, output_tokens, model_calls, iterations, tool_calls FROM agent_run").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn watcher_stopped_run_records_its_usage() {
    let first: Vec<StreamEvent> = vec![StreamEvent::usage(100, Some(10))]
        .into_iter()
        .chain(tool_call("r1", "http_get", json!({})))
        .collect();
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("noted")]).run_then_never("go", first);
    let jobs = FakeJobRunner::new(HashMap::from([("http_get".to_string(), job_ok("x"))]));
    let w = world_full(router, jobs, FakeCapability::new(vec![], HashMap::new()), &["http_get"], None).await;
    turn(&w).await;
    tick(&w).await;
    w.router.wait_run_requests(2).await; // the run finished its first call and tool, and is inside its second model call
    let run = the_run(&w.pool).await;
    CancelTaskBuiltin::new(w.pool.clone()).call(&ctx(&w).await, json!({"task_id": run.task_id.unwrap().to_string()}), CallMeta { group_size: 1 }).await.unwrap();
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "cancelled");
    let (input, output, model_calls, iterations, tool_calls) = spent(&w.pool).await;
    assert_eq!((input, output, model_calls, iterations, tool_calls), (100, 10, 1, 2, 1), "a stopped run keeps what it spent (one finished model call, the second iteration in flight)");
}

#[tokio::test]
async fn background_inner_notice_is_delivered() {
    // Only the run's own tool call (`r1`) draws a notice; the start call, the follow-up and the task delivery draw none.
    let first = calls(&[("r1", "http_get", json!({}))]);
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("noted")])
        .run("go", vec![first, text_turn("REPORT")]);
    let cap = FakeCapability::new(vec![], HashMap::new())
        .with_endpoint_answer(GUARD_URL, RESULT_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, None)
        .with_notice_per_tool_use(GUARD_URL, RESULT_HOOK, "seen-")
        .with_notice_only_for(&["r1"]);
    let jobs = FakeJobRunner::new(HashMap::from([("http_get".to_string(), job_ok("x"))]));
    let w = world_full(router, jobs, cap, &["http_get"], None).await;
    seed_result_guard(&w).await;
    turn(&w).await;
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "completed");
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT hook, text FROM hook_notice").fetch_all(&w.pool).await.unwrap();
    assert_eq!(rows, vec![("kubeclaw/on_tool_result".to_string(), "seen-r1".to_string())], "queued at the run's end, before any delivery");
}

#[tokio::test]
async fn the_run_sees_only_the_tools_stored_at_admission_and_still_authorized() {
    // Admission: the run may call `a` and `b` ("*" of what the parent sees). Before the agent pass: `b` is revoked (removed since
    // admission) and `c` is granted (new since admission). The run sees `a` only: never widened, never a stale name.
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")]).run("go", vec![text_turn("REPORT")]);
    let w = world_full(router, FakeJobRunner::new(HashMap::from([("a".to_string(), job_ok("x"))])), FakeCapability::new(vec![], HashMap::new()), &["a", "b"], None).await;
    turn(&w).await;
    let stored: Value = sqlx::query_scalar("SELECT effective_tools FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(stored, json!(["a", "b"]), "positive control: both were stored at admission");
    sqlx::query("DELETE FROM role_permission WHERE resource = 'tool:b'").execute(&w.pool).await.unwrap();
    insert_tool(&w.pool, "c").await;
    grant_both(&w.pool, &w.principal, CHAN, "tool:c").await;
    start_runs(&w).await;
    idle(&w).await;
    let req = w.router.run_requests().remove(0);
    let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["a"], "b was revoked since admission, c was granted since admission");
}

#[tokio::test]
async fn the_run_uses_its_snapshot_not_the_live_profile() {
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")]).run("go", vec![text_turn("REPORT")]);
    let w = world(router).await;
    turn(&w).await;
    sqlx::query("UPDATE agent_profile SET system_prompt = 'CHANGED AFTER ADMISSION' WHERE name = 'general'").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    idle(&w).await;
    let system = w.router.run_requests().remove(0).system.unwrap();
    assert!(system.contains("Complete the task you are given"), "{system}");
    assert!(!system.contains("CHANGED AFTER ADMISSION"), "{system}");
}

#[tokio::test]
async fn two_background_runs_join_into_one_follow_up() {
    let router = Router::new(vec![calls(&[start_call("c1", "task A"), start_call("c2", "task B")]), text_turn("started"), text_turn("both noted")])
        .run("task A", vec![text_turn("REPORT A")])
        .run("task B", vec![text_turn("REPORT B")]);
    let w = world(router).await;
    turn(&w).await;
    let all = runs(&w.pool).await;
    assert_eq!(all.len(), 2);
    let ids: Vec<String> = all.iter().map(|r| r.task_id.unwrap().to_string()).collect();
    let join = JoinTasksBuiltin::new(w.pool.clone());
    let c = ctx(&w).await;
    join.call(&c, json!({"task_ids": ids}), CallMeta { group_size: 1 }).await.unwrap();

    start_runs(&w).await; // the agent pass starts both runs
    idle(&w).await;
    let (_rows, groups) = tokio::time::timeout(WAIT, task_tick_groups_and_wait(&w.deps)).await.unwrap();
    assert_eq!(groups.len(), 1, "ONE follow-up for the group: {groups:?}");
    assert_eq!(groups[0].1, DeliveryOutcome::Started);
    let follow_up = w.router.parent_requests().last().unwrap().clone();
    let texts: Vec<String> = all.iter().map(|r| common::result_text(&follow_up, &tool_use_id(TaskId(r.task_id.unwrap())))).collect();
    assert!(texts.iter().any(|t| t.contains("REPORT A")) && texts.iter().any(|t| t.contains("REPORT B")), "{texts:?}");
    assert!(texts[0].contains(&format!("results of task group {} (2 of 2 tasks)", groups[0].0)) || texts[1].contains("results of task group"), "{texts:?}");
    for t in &texts {
        assert!(t.contains("from subagent general finished: completed"), "{t}");
    }
    // One follow-up request after the two turns (parent's start turn has 2 requests).
    assert_eq!(w.router.parent_requests().len(), 3);
}

#[tokio::test]
async fn agent_pass_never_awaits_a_run() {
    // R1: a run blocked inside a never-ending model call does not block the tick (and the agent pass runs FIRST in both ticks).
    let (w, run) = started_and_blocked("go").await;
    assert!(w.deps.background.is_agent_inflight(TaskId(run.task_id.unwrap())), "the run is in flight");
    tokio::time::timeout(Duration::from_secs(20), task_tick(&w.deps)).await.expect("task_tick returned while the run is blocked");
    tokio::time::timeout(Duration::from_secs(20), task_tick_groups_and_wait(&w.deps)).await.expect("so did the waiting tick");
    assert!(w.deps.background.is_agent_inflight(TaskId(run.task_id.unwrap())), "and the run is still blocked");
    assert_eq!(the_run(&w.pool).await.status, "running");
}

// ------------------------------------------------------------------------------------------------ liveness

#[tokio::test]
async fn cancel_task_stops_a_background_run() {
    let (w, run) = started_and_blocked("go").await;
    let task_id = run.task_id.unwrap();
    // (The twin is `started_and_blocked`: the run is `running` and in flight until the task ends.)
    let out = CancelTaskBuiltin::new(w.pool.clone()).call(&ctx(&w).await, json!({"task_id": task_id.to_string()}), CallMeta { group_size: 1 }).await.unwrap();
    assert_eq!(out["status"], "cancelled");
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "cancelled");
    assert_eq!(task_status(&w.pool, task_id).await, "cancelled");
    let before = w.router.parent_requests().len();
    assert!(tick(&w).await.is_empty(), "a cancelled task delivers nothing");
    assert_eq!(w.router.parent_requests().len(), before);
}

#[tokio::test]
async fn deleting_the_conversation_stops_a_background_run() {
    let (w, run) = started_and_blocked("go").await;
    let task_id = run.task_id.unwrap();
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(conv).execute(&w.pool).await.unwrap();
    idle(&w).await; // the watcher saw the trigger's cancel within one poll and dropped the run
    assert_eq!(task_status(&w.pool, task_id).await, "cancelled");
    let by: Option<String> = sqlx::query_scalar("SELECT cancelled_by FROM task WHERE id = $1").bind(task_id).fetch_one(&w.pool).await.unwrap();
    assert_eq!(by.as_deref(), Some("system:conversation_deleted"));
    assert!(runs(&w.pool).await.is_empty(), "the run row went with its conversation (ON DELETE CASCADE)");
}

#[tokio::test]
async fn disabling_the_principal_stops_a_background_run() {
    let (w, run) = started_and_blocked("go").await;
    let task_id = run.task_id.unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.principal.0).execute(&w.pool).await.unwrap();
    idle(&w).await; // the watcher re-reads the principal every poll
    assert_eq!(the_run(&w.pool).await.status, "cancelled");
    // The sweeper then ends the task row too, audited under the agent via.
    tick(&w).await;
    assert_eq!(task_status(&w.pool, task_id).await, "cancelled");
    let (by, via): (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT t.cancelled_by, a.via FROM task t JOIN authz_audit a ON a.resource = 'task:' || t.id::text AND a.reason LIKE '%principal_disabled%' WHERE t.id = $1",
    )
    .bind(task_id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((by.as_deref(), via.as_deref()), (Some("system:principal_disabled"), Some("agent:general")));
}

#[tokio::test]
async fn deadline_times_out_a_background_run() {
    let (w, run) = started_and_blocked("go").await;
    let task_id = run.task_id.unwrap();
    // The deadline is the task's: it passes while the run is inside its model call.
    sqlx::query("UPDATE task SET deadline_at = now() + interval '1 second' WHERE id = $1").bind(task_id).execute(&w.pool).await.unwrap();
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "timed_out");
    // The sweeper times the task out, and delivery frames the fixed text under the subagent header.
    let outcomes = tick(&w).await;
    assert_eq!(task_status(&w.pool, task_id).await, "timed_out");
    assert_eq!(outcomes, vec![(TaskId(task_id), DeliveryOutcome::Started)]);
    let text = common::result_text(w.router.parent_requests().last().unwrap(), &tool_use_id(TaskId(task_id)));
    assert!(text.starts_with(&task_header(&task_id.to_string(), "agent", "general", "timed_out")), "{text}");
    assert!(text.contains(AGENT_TIMEOUT_RESULT_TEXT), "{text}");
}

// ------------------------------------------------------------------------------------------------ delegations

/// A capability `echo` that declares `uses.attachments` and answers `ping`.
fn echo_cap() -> FakeCapability {
    FakeCapability::new(
        vec![tool("ping")],
        HashMap::from([("ping".to_string(), CallResult { content: json!([{"type": "text", "text": "pong"}]), is_error: false, structured_content: None })]),
    )
}

async fn gateway_for(w: &W) -> (std::net::SocketAddr, Arc<GatewayState>) {
    let state = Arc::new(
        GatewayState::try_new(
            w.pool.clone(),
            Arc::new(SqlPolicyEngine::new(w.pool.clone())),
            w.deps.keyring.clone(),
            w.deps.live_turns.clone(),
            GatewayConfig::from_lookup(|_| None).unwrap().with_default_model("m"),
            "http://127.0.0.1:1",
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, state)
}

async fn attachment_code(addr: std::net::SocketAddr, token: &str) -> String {
    let resp = tokio::time::timeout(
        WAIT,
        reqwest::Client::new().get(format!("http://{addr}/v1/attachments/att_0123456789ab")).header("x-kubeclaw-delegation", token).send(),
    )
    .await
    .expect("no hang")
    .unwrap();
    common::gateway_code(&resp.text().await.unwrap())
}

#[tokio::test]
async fn a_background_run_call_carries_tasks_allowed_false() {
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")]).run("go", vec![calls(&[("r1", "echo__ping", json!({}))]), text_turn("REPORT")]);
    let w = world_full(router, FakeJobRunner::new(HashMap::new()), echo_cap(), &[], None).await;
    seed_capability_with_uses(&w.pool, "echo", "http://echo.test/mcp", json!({"tasks": true})).await;
    grant_both(&w.pool, &w.principal, CHAN, "capability:echo").await;
    turn(&w).await;
    start_runs(&w).await;
    idle(&w).await;
    let seen: Vec<_> = w.cap.contexts().into_iter().filter(|(t, _)| t == "ping").collect();
    assert_eq!(seen.len(), 1, "the run's own capability call");
    assert!(seen[0].1.agent_run_id.is_some());
    assert_eq!(seen[0].1.tasks_allowed, Some(false));
}

#[tokio::test]
async fn background_delegations_die_with_the_run() {
    // The run calls a capability tool (which receives a TURN-mode delegation for the run's own fresh turn id) and the call stays open
    // until the test lets it return; the run then blocks in its second model call. While the call runs the token passes the gateway's
    // liveness check; once the call has returned it is refused call_ended; once the run ends it is refused turn_ended.
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")])
        .run_then_never("go", calls(&[("r1", "echo__ping", json!({}))]));
    let gate = Arc::new(kubeclaw_coordinator::fake_sync::Gate::new());
    let w = world_full(router, FakeJobRunner::new(HashMap::new()), echo_cap().with_wait_for("ping", gate.clone()), &[], None).await;
    seed_capability_with_uses(&w.pool, "echo", "http://echo.test/mcp", json!({"attachments": true})).await;
    grant_both(&w.pool, &w.principal, CHAN, "capability:echo").await;
    let (addr, state) = gateway_for(&w).await;
    turn(&w).await;
    start_runs(&w).await;
    let token = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(t) = w.cap.delegations().into_iter().flatten().next() {
                return t;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the run's capability call carried a delegation");
    let bg_turn = w.deps.keyring.as_ref().unwrap().verify_delegation(&token).unwrap().turn_id.expect("a turn id");

    assert!(state.live_turns.is_live(&bg_turn), "the run's turn id is registered while it runs");
    assert_eq!(attachment_code(addr, &token).await, "attachment_not_found", "positive control: a live run's token passes the liveness check");
    gate.open();
    w.router.wait_run_requests(2).await; // the call returned and the run is inside its second model call
    assert_eq!(attachment_code(addr, &token).await, "call_ended", "the call returned: its delegation is dead while the run lives");

    let run = the_run(&w.pool).await;
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:test', cancel_reason = 'test' WHERE id = $1")
        .bind(run.task_id.unwrap())
        .execute(&w.pool)
        .await
        .unwrap();
    idle(&w).await;
    assert!(!state.live_turns.is_live(&bg_turn), "the guard released the turn id when the run ended");
    assert_eq!(attachment_code(addr, &token).await, "turn_ended", "the delegation died with the run");
}

#[tokio::test]
async fn gateway_refuses_task_mode_claims_for_agent_tasks() {
    // `svc:general` exists and is active: with no explicit agent arm the capability branch would find it and admit the claim.
    let w = world(Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")])).await;
    seed_service_principal(&w.pool, "general").await;
    seed_capability_with_uses(&w.pool, "echo", "http://echo.test/mcp", json!({"attachments": true, "tasks": true})).await;
    seed_service_principal(&w.pool, "echo").await;
    grant_both(&w.pool, &w.principal, CHAN, "capability:echo").await;
    turn(&w).await;
    let agent_task = the_run(&w.pool).await.task_id.unwrap();
    let cap_task = common::create_task_row(&w.pool, w.principal, CHAN, "thread-1", "echo", "scan-1", None).await;
    let (addr, _state) = gateway_for(&w).await;
    let token = |task: Uuid, via: &str| {
        w.deps
            .keyring
            .as_ref()
            .unwrap()
            .mint_delegation(
                &DelegationClaims { tree: None, cid: None,
                    agent_run: None,
                    guard_hops: None,
                    sub: w.principal.0.to_string(),
                    via: via.into(),
                    mode: DelegationMode::Task,
                    turn_id: None,
                    channel_instance: Some(CHAN.into()),
                    conversation_ref: Some("thread-1".into()),
                    depth: 1,
                    epoch: Some(0),
                    task_id: Some(task.to_string()),
                    scope: kubeclaw_broker::ScopeClaim::Unscoped,
                },
                Duration::from_secs(120),
            )
            .unwrap()
    };
    // Twin: the same claim shape for a capability task is admitted (it reaches the attachment lookup).
    assert_eq!(attachment_code(addr, &token(cap_task.id.0, "capability:echo")).await, "attachment_not_found");
    // An agent task: refused at admission, whatever else is true.
    assert_eq!(attachment_code(addr, &token(agent_task, "agent:general")).await, "invalid_token");
}

// ------------------------------------------------------------------------------------------------ delivery

#[tokio::test]
async fn delivery_refuses_a_result_whose_profile_grant_was_revoked() {
    for (revoked, refused) in [(None, false), (Some("agent:general"), true), (Some("tool:kubeclaw/start_agent"), true)] {
        let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("noted")]).run("go", vec![text_turn("REPORT")]);
        let w = world(router).await;
        turn(&w).await;
        start_runs(&w).await;
        idle(&w).await;
        let run = the_run(&w.pool).await;
        assert_eq!(run.status, "completed");
        if let Some(resource) = revoked {
            sqlx::query("DELETE FROM role_permission WHERE resource = $1").bind(resource).execute(&w.pool).await.unwrap();
        }
        let before = w.router.parent_requests().len();
        let outcomes = tick(&w).await;
        let task_id = TaskId(run.task_id.unwrap());
        if refused {
            assert!(matches!(outcomes.as_slice(), [(id, DeliveryOutcome::Refused(_))] if *id == task_id), "revoked {revoked:?}: {outcomes:?}");
            assert_eq!(w.router.parent_requests().len(), before, "the refused result never reached the model");
            let delivery: String = sqlx::query_scalar("SELECT delivery_status FROM task WHERE id = $1").bind(task_id.0).fetch_one(&w.pool).await.unwrap();
            assert_eq!(delivery, "refused");
        } else {
            assert_eq!(outcomes, vec![(task_id, DeliveryOutcome::Started)], "twin: nothing revoked");
        }
    }
}

// ------------------------------------------------------------------------------------------------ restart

#[tokio::test]
async fn lease_recovery_fails_expired_runs_and_keeps_pending_and_live_ones() {
    let router = Router::new(vec![calls(&[start_call("c1", "pending one")]), text_turn("started"), text_turn("restart noted"), text_turn("late report noted")])
        .run("pending one", vec![text_turn("REPORT: late start")]);
    let w = world(router).await;
    turn(&w).await;
    let pending = the_run(&w.pool).await;
    assert_eq!(pending.status, "pending");

    let dead_owner = Uuid::new_v4();
    let other_owner = Uuid::new_v4();
    // A process that stopped heartbeating left: a background run `running` (with its task) and a foreground run `running` (no task).
    let running_run = Uuid::new_v4();
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let ext = store_task::agent_external_id(running_run);
    let created = store_task::create_task(
        &w.pool,
        &store_task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "agent",
            id: Some(running_run),
            global_cap: Some(50),
            capability: "general",
            external_id: &ext,
            principal: w.principal,
            channel_instance: CHAN,
            conversation_ref: "thread-1",
            conversation_id: conv,
            origin_turn_id: "t0",
            description: "subagent general: old",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: Some(START),
            parent: None,
        },
    )
    .await
    .unwrap();
    let store_task::CreateOutcome::Created(old_task) = created else { panic!("{created:?}") };
    for (id, mode, task_id) in [(running_run, "background", Some(old_task.id.0)), (Uuid::new_v4(), "foreground", None)] {
        kubeclaw_store::agent_run::insert(
            &w.pool,
            &kubeclaw_store::agent_run::NewRun {
                chain_depth: 0,
                started_by: kubeclaw_store::agent_run::StartedBy::Model,
                started_via: None,
                approval_reachable: false,
                run_depth: 0,
                parent_run_id: None,
                api_key: None,
                attachments: vec![],
                id: Some(id),
                profile: "general".into(),
                mode: mode.into(),
                principal: w.principal.0,
                conversation_id: conv,
                channel_instance_id: CHAN.into(),
                conversation_ref: "thread-1".into(),
                parent_turn_id: "t0".into(),
                parent_tool_use_id: "old".into(),
                task_id,
                status: kubeclaw_store::agent_run::RunStatus::Running,
                profile_snapshot: json!({}),
                effective_tools: json!([]),
                model: None,
                task_text: "old".into(),
            }, dead_owner, Duration::from_secs(60), None
        )
        .await
        .unwrap();
    }
    // Their lease lapsed (the owner stopped renewing it). A run this process owns, with a live lease, is not theirs.
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 minute' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    let own = Uuid::new_v4();
    kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 0,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(own),
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.principal.0,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "thread-1".into(),
            parent_turn_id: "t2".into(),
            parent_tool_use_id: "own".into(),
            task_id: None,
            status: kubeclaw_store::agent_run::RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "own".into(),
        }, w.deps.background.instance_id(), w.deps.background.agent_lease(), None
    )
    .await
    .unwrap();
    // A pending run whose task already ended can never start: the pass closes it.
    let ended = common::create_task_row(&w.pool, w.principal, CHAN, "thread-1", "echo", "gone", Some("quota")).await;
    let dead = Uuid::new_v4();
    kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 0,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(dead),
            profile: "general".into(),
            mode: "background".into(),
            principal: w.principal.0,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "thread-1".into(),
            parent_turn_id: "t0".into(),
            parent_tool_use_id: "old".into(),
            task_id: Some(ended.id.0),
            status: kubeclaw_store::agent_run::RunStatus::Pending,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "old".into(),
        }, dead_owner, Duration::from_secs(60), None
    )
    .await
    .unwrap();

    tick(&w).await; // the agent pass: recover the expired rows, then claim
    idle(&w).await;
    let by_id = |all: &[Run], id: Uuid| all.iter().find(|r| r.id == id).map(|r| r.status.clone());
    let all = runs(&w.pool).await;
    assert_eq!(by_id(&all, running_run).as_deref(), Some("failed"), "the expired background run was recovered");
    assert_eq!(by_id(&all, own).as_deref(), Some("running"), "a run this process owns with a live lease is not recovered");
    let foreground = all.iter().find(|r| r.parent_tool_use_id == "old" && r.task_id.is_none()).unwrap();
    assert_eq!(foreground.status, "failed", "and so was the expired foreground run");
    assert_eq!(by_id(&all, dead).as_deref(), Some("cancelled"), "a pending run whose task ended is closed");
    assert_eq!(by_id(&all, pending.id).as_deref(), Some("completed"), "the pending run was NOT failed: this pass started it");
    let old = task_row(&w.pool, old_task.id.0).await;
    assert_eq!(old.status, store_task::TaskStatus::Failed, "the running run's task completed failed");
    assert_eq!(old.result_preview.as_deref().map(|p| p.contains(RESTART_TEXT)), Some(true), "with {RESTART_TEXT}: {:?}", old.result_preview);

    // A row another process holds with a live lease survives every pass.
    let live = Uuid::new_v4();
    kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 0,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(live),
            profile: "general".into(),
            mode: "foreground".into(),
            principal: w.principal.0,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "thread-1".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "new".into(),
            task_id: None,
            status: kubeclaw_store::agent_run::RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "new".into(),
        }, other_owner, Duration::from_secs(60), None
    )
    .await
    .unwrap();
    tick(&w).await;
    assert_eq!(by_id(&runs(&w.pool).await, live).as_deref(), Some("running"), "a foreign live lease is never recovered");
}

#[tokio::test]
async fn a_failed_task_completion_in_recovery_is_retried_by_the_sweep() {
    let w = world(Router::new(vec![text_turn("restart noted")])).await;
    w.deps.background.set_agent_backoffs(vec![]); // one attempt per pass
    let conv = ctx(&w).await.conversation.0;
    let run = Uuid::new_v4();
    let ext = store_task::agent_external_id(run);
    let store_task::CreateOutcome::Created(old) = store_task::create_task(
        &w.pool,
        &store_task::NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "agent",
            id: Some(run),
            global_cap: Some(50),
            capability: "general",
            external_id: &ext,
            principal: w.principal,
            channel_instance: CHAN,
            conversation_ref: "thread-1",
            conversation_id: conv,
            origin_turn_id: "t0",
            description: "subagent general: old",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap() else {
        panic!("not created")
    };
    kubeclaw_store::agent_run::insert(
        &w.pool,
        &kubeclaw_store::agent_run::NewRun {
            chain_depth: 0,
            started_by: kubeclaw_store::agent_run::StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: Some(run),
            profile: "general".into(),
            mode: "background".into(),
            principal: w.principal.0,
            conversation_id: conv,
            channel_instance_id: CHAN.into(),
            conversation_ref: "thread-1".into(),
            parent_turn_id: "t0".into(),
            parent_tool_use_id: "old".into(),
            task_id: Some(old.id.0),
            status: kubeclaw_store::agent_run::RunStatus::Running,
            profile_snapshot: json!({}),
            effective_tools: json!([]),
            model: None,
            task_text: "old".into(),
        }, Uuid::new_v4(), Duration::from_secs(60), None
    )
    .await
    .unwrap();
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 minute'").execute(&w.pool).await.unwrap();
    // Every write that completes a task as failed is refused.
    sqlx::query("CREATE FUNCTION refuse_failed_task() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected completion fault'; END $$").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_failed_task BEFORE UPDATE ON task FOR EACH ROW WHEN (NEW.status = 'failed') EXECUTE FUNCTION refuse_failed_task()").execute(&w.pool).await.unwrap();

    start_runs(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "failed", "the row is the authority: recovery ended it");
    assert_eq!(task_status(&w.pool, old.id.0).await, "running", "its task could not be completed");

    // The fault clears. Within one lease of the row's end the sweep leaves the task alone (its owner might still be retrying)...
    sqlx::query("DROP TRIGGER refuse_failed_task ON task").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    assert_eq!(task_status(&w.pool, old.id.0).await, "running", "inside the grace the sweep does not pre-empt");
    // ...and after it the sweep completes the task.
    sqlx::query("UPDATE agent_run SET ended_at = now() - interval '2 minutes'").execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "failed");
    let done = task_row(&w.pool, old.id.0).await;
    assert_eq!(done.status, store_task::TaskStatus::Failed);
    assert!(done.result_preview.as_deref().is_some_and(|p| p.contains(RESTART_TEXT)), "{:?}", done.result_preview);
}

#[tokio::test]
async fn a_duplicate_in_flight_registration_is_handed_back() {
    let w = world(Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started")])).await;
    turn(&w).await;
    let task_id = TaskId(the_run(&w.pool).await.task_id.unwrap());
    let held = w.deps.background.register_agent(task_id).expect("first registration");
    assert!(w.deps.background.register_agent(task_id).is_none(), "a second registration of the same task is refused");
    start_runs(&w).await; // the claim finds the task already in flight
    // T14: the refusal ends nothing (ending the row would fail the new claim): the claim is handed back, so the row is `pending`
    // with no owner and no lease, its execution and resume count unchanged, and its task stays `running`.
    // The pass claimed the row before it refused the duplicate (`started_at` is set by the claim and never cleared), so the wait below is not
    // vacuous. The hand-back is a detached spawn: wait (bounded) until the row is `pending` with no owner and no lease.
    let claimed: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar("SELECT started_at FROM agent_run WHERE task_id IS NOT NULL").fetch_one(&w.pool).await.unwrap();
    assert!(claimed.is_some(), "start_runs claimed the row before refusing it");
    let handed_back = || async {
        let (status, owner, lease): (String, Option<uuid::Uuid>, Option<chrono::DateTime<chrono::Utc>>) =
            sqlx::query_as("SELECT status, owner_instance, lease_until FROM agent_run WHERE task_id IS NOT NULL").fetch_one(&w.pool).await.unwrap();
        status == "pending" && owner.is_none() && lease.is_none()
    };
    eventually("the duplicate claim is handed back", handed_back).await;
    let counters = || async { sqlx::query_as::<_, (i32, i32)>("SELECT execution, resume_count FROM agent_run WHERE task_id IS NOT NULL").fetch_one(&w.pool).await.unwrap() };
    let before = counters().await;
    assert_eq!(task_status(&w.pool, task_id.0).await, "running");
    assert!(w.router.run_requests().is_empty(), "the duplicate never ran");
    start_runs(&w).await; // still held: claimed and handed back again, nothing changes
    eventually("the second duplicate claim is handed back", handed_back).await;
    assert_eq!(counters().await, before, "repeated refusals burn no resume and move no execution");
    drop(held);
    assert!(w.deps.background.register_agent(task_id).is_some(), "the slot is free again once the holder is gone");
}

#[tokio::test]
async fn a_cancel_during_the_final_model_call_discards_the_result() {
    let gate = Arc::new(tokio::sync::Notify::new());
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("never delivered")]).run_gated("go", gate.clone(), "REPORT");
    let mut w = world(router).await;
    // A watcher that polls once an hour cannot see the cancel: only the run's own completion can.
    Arc::get_mut(&mut w.deps).unwrap().background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: Duration::from_secs(3600), ..Default::default() }));
    turn(&w).await;
    start_runs(&w).await;
    w.router.wait_run_requests(1).await;
    let task_id = the_run(&w.pool).await.task_id.unwrap();
    let out = CancelTaskBuiltin::new(w.pool.clone()).call(&ctx(&w).await, json!({"task_id": task_id.to_string()}), CallMeta { group_size: 1 }).await.unwrap();
    assert_eq!(out["status"], "cancelled");
    gate.notify_one(); // the final model call now answers
    idle(&w).await;
    assert_eq!(the_run(&w.pool).await.status, "cancelled", "the result was discarded: the row is finished cancelled, not completed");
    assert_eq!(task_status(&w.pool, task_id).await, "cancelled");
    let before = w.router.parent_requests().len();
    assert!(tick(&w).await.is_empty(), "nothing is delivered");
    assert_eq!(w.router.parent_requests().len(), before);
}

/// The store cannot depend on the coordinator, so it keeps its own copy of the start tool's name (D11): the two must agree.
#[test]
fn the_stores_agent_origin_tool_is_the_start_agent_tool() {
    assert_eq!(kubeclaw_store::task::AGENT_ORIGIN_TOOL, kubeclaw_coordinator::turn::agent::START_AGENT_TOOL);
}

/// D8: a background run registers its own live turn (the parent's is long gone), so each run is admitted under ITS OWN semaphore of C
/// permits (C = 2). Two runs started by one parent turn, two parallel-safe inner calls each: all four are in flight at once (the total
/// rendezvous waits for four, so a semaphore shared between the runs, or the parent's, would cap it at two and the wait would time out),
/// while each run alone never exceeds C (one counter per run: each run calls its own tool). The per-turn bound itself is proved by
/// `inner_parallelism_is_bounded_per_turn`.
#[tokio::test]
async fn background_runs_do_not_share_an_inner_semaphore() {
    let total = Arc::new(Rendezvous::new(4, Duration::from_secs(10)));
    let (per_a, per_b) = (Arc::new(Rendezvous::new(1, Duration::from_secs(10))), Arc::new(Rendezvous::new(1, Duration::from_secs(10))));
    let router = Router::new(vec![calls(&[start_call("c1", "A"), start_call("c2", "B")]), text_turn("started"), text_turn("noted")])
        .run("A", vec![calls(&[("a1", "pa", json!({})), ("a2", "pa", json!({})), ("a3", "pa", json!({}))]), text_turn("REPORT-A")])
        .run("B", vec![calls(&[("b1", "pb", json!({})), ("b2", "pb", json!({})), ("b3", "pb", json!({}))]), text_turn("REPORT-B")]);
    // Three calls per run against C = 2: the per-run peak is bounded by C, while the two runs together reach four.
    let jobs = FakeJobRunner::new(HashMap::from([("pa".to_string(), job_ok("a")), ("pb".to_string(), job_ok("b"))]))
        .with_rendezvous("pa", per_a.clone())
        .with_rendezvous("pb", per_b.clone())
        .with_rendezvous("pa", total.clone())
        .with_rendezvous("pb", total.clone());
    let mut w = world_full(router, jobs, FakeCapability::new(vec![], HashMap::new()), &["pa", "pb"], None).await;
    sqlx::query("UPDATE tool_manifest SET parallel_safe = true WHERE name IN ('pa', 'pb')").execute(&w.pool).await.unwrap();
    Arc::get_mut(&mut w.deps).expect("no other owner yet").turn_control =
        Arc::new(TurnControl::new(Duration::from_secs(60)).with_tool_concurrency(2).with_agent_run_limits(AgentRunLimits::default()));
    turn(&w).await;
    assert_eq!(runs(&w.pool).await.len(), 2, "two background runs from one parent turn");
    start_runs(&w).await;
    idle(&w).await;
    assert_eq!(w.router.run_requests().len(), 4, "each run made its tool calls and then reported");
    assert_eq!(total.peak(), 4, "both runs executed two inner calls at once: each has its own permits");
    assert_eq!(per_a.peak(), 2, "run A alone: at most C, and it did overlap");
    assert_eq!(per_b.peak(), 2, "run B alone: at most C, and it did overlap");
}

// ------------------------------------------------------------------------------------------------ A5/A6: files from a background run

/// A PNG-magic blob of exactly `len` bytes.
fn png_len(len: usize, seed: u8) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    v.resize(len, seed);
    v
}

/// A tool result with one user-audience image per `(len, seed)`.
fn user_images(files: &[(usize, u8)]) -> JobResult {
    use base64::Engine;
    let mut content = vec![json!({"type": "text", "text": "made"})];
    for (len, seed) in files {
        let data = base64::engine::general_purpose::STANDARD.encode(png_len(*len, *seed));
        content.push(json!({"type": "image", "data": data, "mimeType": "image/png", "annotations": {"audience": ["user"]}}));
    }
    JobResult::Ok(json!({"content": content, "isError": false}))
}

fn placeholder(len: usize) -> String {
    format!("[user-facing attachment: image/png, {len} bytes]")
}

/// The sizes of the files the user received at the end of the last turn (the follow-up), in order.
fn delivered(w: &W) -> Vec<u64> {
    w.sink.last_end().rich.attachments.iter().map(|a| a.size).collect()
}

/// Starts a background run that ends as the router scripts it, with the inner tools `gen` (one user-facing file, or `files`) and
/// `http_get`, runs it, and delivers the follow-up turn. With `deny`, a mandatory result guard withholds the FOLLOW-UP's tool result (only
/// that call id carries the verdict, so the run's own inner calls are untouched). Returns the world and the text the follow-up model saw.
async fn file_world(run_script: Vec<Vec<StreamEvent>>, files: &[(usize, u8)], deny: bool, max_iterations: Option<i32>) -> (W, String) {
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("noted")]).run("go", run_script);
    let jobs = FakeJobRunner::new(HashMap::from([("gen".to_string(), user_images(files)), ("http_get".to_string(), job_ok("x"))]));
    let mut w = world_full(router, jobs, FakeCapability::new(vec![], HashMap::new()), &["gen", "http_get"], None).await;
    if let Some(n) = max_iterations {
        sqlx::query("UPDATE agent_profile SET max_iterations = $1 WHERE name = 'general'").bind(n).execute(&w.pool).await.unwrap();
    }
    turn(&w).await;
    let task_id = TaskId(the_run(&w.pool).await.task_id.unwrap());
    if deny {
        let follow_up_id = tool_use_id(task_id);
        seed_result_guard(&w).await;
        let cap = Arc::new(
            FakeCapability::new(vec![], HashMap::new())
                .with_endpoint_answer(GUARD_URL, RESULT_HOOK, CallResult { content: json!([]), is_error: false, structured_content: None }, Some(json!({"kubeclaw/verdict": "deny"})))
                .with_verdict_only_for(&[follow_up_id.as_str()]),
        );
        let deps = Arc::get_mut(&mut w.deps).expect("no other holder of the deps before the run starts");
        deps.capabilities = cap.clone();
        w.cap = cap;
    }
    start_runs(&w).await;
    idle(&w).await;
    let outcomes = tick(&w).await;
    assert_eq!(outcomes, vec![(task_id, DeliveryOutcome::Started)]);
    let saw = common::result_text(w.router.parent_requests().last().unwrap(), &tool_use_id(task_id));
    (w, saw)
}

fn one_file_script() -> Vec<Vec<StreamEvent>> {
    vec![tool_call("r1", "gen", json!({})), text_turn("REPORT")]
}

#[tokio::test]
async fn background_run_file_is_delivered_on_the_follow_up() {
    let (w, saw) = file_world(one_file_script(), &[(20, 1)], false, None).await;
    assert!(saw.contains("REPORT") && saw.ends_with(&placeholder(20)), "the follow-up model sees the placeholder: {saw}");
    assert_eq!(delivered(&w), [20], "the user receives the file at the end of the follow-up turn");
    assert_eq!(the_run(&w.pool).await.status, "completed");
}

#[tokio::test]
async fn withheld_background_result_delivers_no_file() {
    let (w, saw) = file_world(one_file_script(), &[(20, 1)], true, None).await;
    assert!(!saw.contains("user-facing attachment") && !saw.contains("REPORT"), "the guard withheld the whole result: {saw}");
    assert!(delivered(&w).is_empty(), "a withheld follow-up result delivers no file: {:?}", delivered(&w));
}

#[tokio::test]
async fn failed_background_run_forwards_no_file() {
    // max_iterations: the first iteration buffers two files, the second is another tool call, then the final report.
    let script = vec![tool_call("r1", "gen", json!({})), tool_call("r2", "http_get", json!({})), text_turn("FINAL")];
    let (w, saw) = file_world(script, &[(20, 1), (21, 1)], false, Some(2)).await;
    assert_eq!(the_run(&w.pool).await.status, "max_iterations");
    assert!(saw.ends_with("FINAL\n[2 file(s) not forwarded: the run did not complete]"), "{saw}");
    assert!(!saw.contains("user-facing attachment"), "{saw}");
    assert!(delivered(&w).is_empty());
}

// ------------------------------------------------------------------------------------------------ L6: the row decides completion

const ALL_STATUSES: [&str; 6] = ["completed", "max_iterations", "context_exhausted", "timed_out", "cancelled", "failed"];

/// A world whose one background run (profile label `probe`, so the process-global counters are this test's alone) is held inside its
/// last model call; the watcher polls once an hour, so only the run's own completion can notice what happens to its task. Returns
/// the gate that lets the call answer, and the run.
async fn held_in_the_last_call(probe: &str) -> (W, Arc<tokio::sync::Notify>, Run) {
    let gate = Arc::new(tokio::sync::Notify::new());
    let router = Router::new(vec![calls(&[start_call("c1", "go")]), text_turn("started"), text_turn("noted")]).run_gated("go", gate.clone(), "REPORT");
    let mut w = world(router).await;
    Arc::get_mut(&mut w.deps).unwrap().background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: Duration::from_secs(3600), ..Default::default() }));
    turn(&w).await;
    sqlx::query("UPDATE agent_run SET profile = $1").bind(probe).execute(&w.pool).await.unwrap();
    start_runs(&w).await;
    w.router.wait_run_requests(1).await;
    let run = the_run(&w.pool).await;
    assert_eq!(run.status, "running");
    (w, gate, run)
}

fn probe_total(probe: &str, status: &str) -> u64 {
    run_metrics::runs_total(probe, "background", status)
}

#[tokio::test]
async fn cancel_during_the_last_call_ends_the_row_cancelled() {
    let (w, gate, run) = held_in_the_last_call("probe_cancel").await;
    let task_id = run.task_id.unwrap();
    let out = CancelTaskBuiltin::new(w.pool.clone()).call(&ctx(&w).await, json!({"task_id": task_id.to_string()}), CallMeta { group_size: 1 }).await.unwrap();
    assert_eq!(out["status"], "cancelled");
    gate.notify_one(); // the last call answers with a complete report
    idle(&w).await;
    let after = the_run(&w.pool).await;
    assert_eq!(after.status, "cancelled", "the row never claims success on a cancelled task");
    assert_eq!(after.preview, "the task ended before the run finished");
    assert_eq!(task_status(&w.pool, task_id).await, "cancelled", "the task stays cancelled");
    assert_eq!(probe_total("probe_cancel", "cancelled"), 1);
    assert_eq!(probe_total("probe_cancel", "completed"), 0);
}

#[tokio::test]
async fn deadline_passed_before_the_sweeper_ends_the_row_timed_out() {
    let (w, gate, run) = held_in_the_last_call("probe_deadline").await;
    let task_id = run.task_id.unwrap();
    // The deadline passes during the last call; no sweeper tick has run, so the task row still says `running`.
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 hour' WHERE id = $1").bind(task_id).execute(&w.pool).await.unwrap();
    assert_eq!(task_status(&w.pool, task_id).await, "running");
    gate.notify_one();
    idle(&w).await;
    let after = the_run(&w.pool).await;
    assert_eq!(after.status, "timed_out");
    assert_eq!(after.preview, "the task passed its deadline");
    assert_eq!(task_status(&w.pool, task_id).await, "running", "the completion leaves the task to the sweeper, which flips it to timed_out");
    assert_eq!(probe_total("probe_deadline", "timed_out"), 1);
    assert_eq!(probe_total("probe_deadline", "completed"), 0);
}

#[tokio::test]
async fn a_fenced_owner_completes_nothing() {
    let (w, gate, run) = held_in_the_last_call("probe_fenced").await;
    let task_id = run.task_id.unwrap();
    let before: Vec<u64> = ALL_STATUSES.iter().map(|s| probe_total("probe_fenced", s)).collect();
    let other = Uuid::new_v4();
    sqlx::query("UPDATE agent_run SET owner_instance = $2 WHERE id = $1").bind(run.id).bind(other).execute(&w.pool).await.unwrap();
    gate.notify_one();
    idle(&w).await;
    let (status, owner, preview, ended): (String, Option<Uuid>, String, bool) =
        sqlx::query_as("SELECT status, owner_instance, result_preview, ended_at IS NOT NULL FROM agent_run WHERE id = $1").bind(run.id).fetch_one(&w.pool).await.unwrap();
    assert_eq!((status.as_str(), owner, preview.as_str(), ended), ("running", Some(other), "", false), "the row is untouched");
    let task = task_row(&w.pool, task_id).await;
    assert_eq!(task.status, store_task::TaskStatus::Running, "the task is untouched");
    assert!(task.result_preview.is_none(), "{:?}", task.result_preview);
    let after: Vec<u64> = ALL_STATUSES.iter().map(|s| probe_total("probe_fenced", s)).collect();
    assert_eq!(before, after, "a fenced owner records no metrics");
}

#[tokio::test]
async fn a_failed_first_attempt_is_retried_and_completes_exactly_once() {
    let (w, gate, run) = held_in_the_last_call("probe_retry").await;
    let task_id = run.task_id.unwrap();
    w.deps.background.set_agent_backoffs(vec![Duration::from_millis(10), Duration::from_millis(10)]);
    // The first write that completes the task fails (a sequence is not rolled back with the transaction); every later one passes.
    sqlx::query("CREATE SEQUENCE probe_attempts").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE FUNCTION fail_first_completion() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF nextval('probe_attempts') = 1 THEN RAISE EXCEPTION 'injected first-attempt fault'; END IF; RETURN NEW; END $$")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER fail_first_completion BEFORE UPDATE ON task FOR EACH ROW WHEN (NEW.status = 'completed') EXECUTE FUNCTION fail_first_completion()")
        .execute(&w.pool)
        .await
        .unwrap();
    gate.notify_one();
    idle(&w).await;
    let attempts: i64 = sqlx::query_scalar("SELECT last_value FROM probe_attempts").fetch_one(&w.pool).await.unwrap();
    assert_eq!(attempts, 2, "the first attempt failed, the second completed");
    let after = the_run(&w.pool).await;
    assert_eq!(after.status, "completed", "the first attempt's row write rolled back with it, so the retry finished the row");
    assert_eq!(task_status(&w.pool, task_id).await, "completed");
    assert_eq!(probe_total("probe_retry", "completed"), 1, "counted once");
    let task = task_row(&w.pool, task_id).await;
    assert!(task.result_preview.as_deref().is_some_and(|p| p.contains("REPORT")), "{:?}", task.result_preview);
}

#[tokio::test]
async fn a_completion_that_does_not_complete_the_task_never_commits_the_row() {
    let (w, gate, run) = held_in_the_last_call("probe_notfound").await;
    let task_id = run.task_id.unwrap();
    w.deps.background.set_agent_backoffs(vec![Duration::from_millis(10)]);
    // The task still runs and is inside its deadline, but its capability no longer matches the run's profile: `complete_task_in_tx` says NotFound.
    sqlx::query("UPDATE task SET capability = 'elsewhere' WHERE id = $1").bind(task_id).execute(&w.pool).await.unwrap();
    gate.notify_one();
    idle(&w).await;
    let after = the_run(&w.pool).await;
    assert_ne!(after.status, "completed", "a row never ends completed when its task did not complete");
    assert_eq!(task_status(&w.pool, task_id).await, "running", "the task is untouched");
    assert_eq!(probe_total("probe_notfound", "completed"), 0);
}

#[tokio::test]
async fn a_failing_row_write_leaves_the_task_uncompleted() {
    let (w, gate, run) = held_in_the_last_call("probe_rowfault").await;
    let task_id = run.task_id.unwrap();
    w.deps.background.set_agent_backoffs(vec![Duration::from_millis(10)]);
    // Every write that ends the row `completed` is refused: the task completion must roll back with it (one transaction).
    sqlx::query("CREATE FUNCTION refuse_completed_row() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'injected row fault'; END $$").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_completed_row BEFORE UPDATE ON agent_run FOR EACH ROW WHEN (NEW.status = 'completed') EXECUTE FUNCTION refuse_completed_row()").execute(&w.pool).await.unwrap();
    gate.notify_one();
    idle(&w).await;
    assert_eq!(task_status(&w.pool, task_id).await, "running", "the task did not complete without its row");
    assert_ne!(the_run(&w.pool).await.status, "completed");
    assert_eq!(probe_total("probe_rowfault", "completed"), 0);
}

#[tokio::test]
async fn a_stuck_task_lock_fails_the_attempt_fast_and_the_retry_completes() {
    let (w, gate, run) = held_in_the_last_call("probe_lock").await;
    let task_id = run.task_id.unwrap();
    // One long pause: with the 2 s lock timeout the first attempt fails at ~2 s and the retry comes at ~5 s. Without a lock timeout the
    // first attempt would simply wait out the lock and complete at ~2.5 s.
    w.deps.background.set_agent_backoffs(vec![Duration::from_secs(3)]);
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE").bind(task_id).execute(&mut *holder).await.unwrap();
    let started = tokio::time::Instant::now();
    gate.notify_one();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    holder.rollback().await.unwrap(); // the lock is free again at 2.5 s
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(the_run(&w.pool).await.status, "running", "the first attempt gave up at its lock timeout and is backing off, not waiting on the lock");
    idle(&w).await;
    assert!(started.elapsed() >= Duration::from_secs(4), "the retry came after the backoff: {:?}", started.elapsed());
    assert_eq!(the_run(&w.pool).await.status, "completed");
    assert_eq!(task_status(&w.pool, task_id).await, "completed");
    assert_eq!(probe_total("probe_lock", "completed"), 1);
}
