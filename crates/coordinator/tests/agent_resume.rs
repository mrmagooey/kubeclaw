//! Agent run transcripts, task 3 (docs/specs/2026-11-24-v2-agent-run-transcripts.md T3, T4, T5, T7, T13, T14): a background run stores its
//! transcript as it grows; a run whose owner died is requeued, re-claimed by another "process" and resumed from the stored rows; a failed
//! write turns persistence off and the run is never resumed; every ending deletes the transcript.
//!
//! Two coordinator "processes" (each its own `TurnDeps`, `BackgroundJobs` and `LiveTurns`) share ONE database. Instance A runs the
//! background run until its model call is held; A is then frozen (no heartbeat, no self-stop), its lease lapses and instance B recovers
//! and resumes the row. Every run request is recorded by its instance's router, so what the model was sent is inspected directly.

mod common;

use async_trait::async_trait;
use common::{grant_both, insert_channel, insert_tool, insert_user, rich_deps, RecordingSink};
use futures::StreamExt;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent::RESTART_TEXT;
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::tools::CancelTaskBuiltin;
use kubeclaw_coordinator::turn::agent::{calls_left_note, run_metrics, RESUME_FAILED_TEXT, RESUME_ORPHAN_TEXT, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};
use kubeclaw_coordinator::turn::{run_turn, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, RunCounts, RunStatus};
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
const POLL: Duration = Duration::from_millis(25);
const LEASE: Duration = Duration::from_secs(60);

/// Run metrics are process-global: every test takes this lock and asserts deltas.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ------------------------------------------------------------------------------------------------ the model

enum Script {
    Events(Vec<StreamEvent>),
    /// The model call never returns.
    Never,
    /// The model call answers `text` after the gate is signalled.
    Gated(Arc<tokio::sync::Notify>, String),
    /// The model call answers `events` after the gate is signalled.
    GatedEvents(Arc<tokio::sync::Notify>, Vec<StreamEvent>),
    /// The model call fails.
    Fail,
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<VecDeque<Script>>,
    reqs: Mutex<Vec<CompletionRequest>>,
    entered: tokio::sync::Notify,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>, runs: Vec<Script>) -> Arc<Self> {
        Arc::new(Router { parent: FakeLlm::scripted(parent), runs: Mutex::new(runs.into()), reqs: Mutex::default(), entered: tokio::sync::Notify::new() })
    }
    fn requests(&self) -> Vec<CompletionRequest> {
        self.reqs.lock().unwrap().clone()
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
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let next = self.runs.lock().unwrap().pop_front();
        self.reqs.lock().unwrap().push(req);
        self.entered.notify_waiters();
        match next.ok_or_else(|| anyhow::anyhow!("Router: no scripted run turn"))? {
            Script::Events(events) => Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>()))),
            Script::Never => Ok(Box::pin(futures::stream::pending())),
            Script::Fail => Err(anyhow::anyhow!("injected model failure")),
            Script::GatedEvents(gate, events) => Ok(Box::pin(
                futures::stream::once(async move {
                    gate.notified().await;
                })
                .flat_map(move |()| futures::stream::iter(events.clone().into_iter().map(Ok).collect::<Vec<_>>())),
            )),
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

fn text(t: &str) -> Script {
    Script::Events(vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }])
}

fn tool_call(id: &str, name: &str) -> Script {
    Script::Events(vec![StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: json!({}) }, StreamEvent::End { stop_reason: "tool_use".into() }])
}

fn gated_tool_call(gate: &Arc<tokio::sync::Notify>, id: &str, name: &str) -> Script {
    Script::GatedEvents(gate.clone(), vec![StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: json!({}) }, StreamEvent::End { stop_reason: "tool_use".into() }])
}

fn parent_turn(events: Vec<StreamEvent>) -> Vec<StreamEvent> {
    events
}

fn start_turn() -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall { id: "c1".into(), name: START.into(), arguments: json!({"profile": "general", "task": "go"}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ]
}

fn parent_text(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

fn job_ok(t: &str) -> JobResult {
    JobResult::Ok(json!({"content": [{"type": "text", "text": t}], "isError": false}))
}

// ------------------------------------------------------------------------------------------------ the worlds

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    a: Arc<TurnDeps>,
    ra: Arc<Router>,
    a_jobs: Arc<FakeJobRunner>,
    principal: PrincipalId,
}

fn instance(pool: &PgPool, router: Arc<Router>, jobs: Arc<FakeJobRunner>, max_resumes: i32) -> Arc<TurnDeps> {
    instance_polling(pool, router, jobs, max_resumes, POLL, None)
}

fn instance_polling(pool: &PgPool, router: Arc<Router>, jobs: Arc<FakeJobRunner>, max_resumes: i32, poll: Duration, deploy_thinking: Option<u32>) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), router, Arc::new(FakeCapability::new(vec![], Default::default())), Arc::new(RecordingSink::default()));
    deps.jobs = jobs;
    deps.thinking_budget = deploy_thinking;
    deps.background = Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(BackgroundConfig {
        poll_interval: poll,
        agent_run_lease: LEASE,
        agent_run_max_resumes: max_resumes,
        ..Default::default()
    }));
    Arc::new(deps)
}

fn canned() -> FakeJobRunner {
    FakeJobRunner::new(HashMap::from([("a".to_string(), job_ok("A-RESULT")), ("b".to_string(), job_ok("B-RESULT"))]))
}

/// Instance A after one parent turn that started the background run (still `pending`). Tools `a` and `b` are granted.
async fn world_unclaimed(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32) -> W {
    world_unclaimed_polling(runs, jobs, max_resumes, POLL).await
}

async fn world_unclaimed_polling(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32, poll: Duration) -> W {
    world_unclaimed_full(runs, jobs, max_resumes, poll, None, None).await
}

/// `deploy`: the deployment thinking budget of instance A; `profile`: the seeded profile's `thinking_budget_tokens` when the run is launched.
async fn world_unclaimed_full(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32, poll: Duration, deploy: Option<u32>, profile: Option<i32>) -> W {
    world_unclaimed_bg(runs, jobs, max_resumes, poll, deploy, profile, &[]).await
}

/// `world_unclaimed_full` where the tools named in `background` declare a background deadline (900 s) before the run is admitted.
async fn world_unclaimed_bg(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32, poll: Duration, deploy: Option<u32>, profile: Option<i32>, background: &[&str]) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    if let Some(n) = profile {
        sqlx::query("UPDATE agent_profile SET thinking_budget_tokens = $1 WHERE name = 'general'").bind(n).execute(&pool).await.unwrap();
    }
    for t in ["a", "b"] {
        insert_tool(&pool, t).await;
        grant_both(&pool, &principal, CHAN, &format!("tool:{t}")).await;
    }
    for t in background {
        sqlx::query("UPDATE tool_manifest SET background_deadline_seconds = 900 WHERE name = $1").bind(t).execute(&pool).await.unwrap();
    }
    grant_both(&pool, &principal, CHAN, &format!("tool:{START}")).await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let ra = Router::new(vec![parent_turn(start_turn()), parent_text("started"), parent_text("noted")], runs);
    let a_jobs = Arc::new(jobs);
    let a = instance_polling(&pool, ra.clone(), a_jobs.clone(), max_resumes, poll, deploy);
    let ctx = common::turn_ctx(&pool, principal, CHAN, "thread-1").await;
    tokio::time::timeout(WAIT, run_turn(&a, ctx, Some("hi".to_string()), Vec::new())).await.expect("turn").expect("turn");
    W { pool, _g: g, a, ra, a_jobs, principal }
}

/// The same, with A's pass done (the run is claimed and spawned).
async fn world(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32) -> W {
    let w = world_unclaimed(runs, jobs, max_resumes).await;
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.expect("the agent pass");
    w
}

/// `world` for a thinking test: the deployment budget of A and the profile's budget at launch.
async fn world_thinking(runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32, deploy: Option<u32>, profile: Option<i32>) -> W {
    let w = world_unclaimed_full(runs, jobs, max_resumes, POLL, deploy, profile).await;
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.expect("the agent pass");
    w
}

/// `peer` with its own deployment thinking budget.
fn peer_thinking(w: &W, runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32, deploy: Option<u32>) -> (Arc<TurnDeps>, Arc<Router>) {
    let router = Router::new(vec![parent_text("peer")], runs);
    (instance_polling(&w.pool, router.clone(), Arc::new(jobs), max_resumes, POLL, deploy), router)
}

/// A second process on the same database with its own router and tools.
fn peer(w: &W, runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32) -> (Arc<TurnDeps>, Arc<Router>) {
    let (deps, router, _) = peer_with_jobs(w, runs, jobs, max_resumes);
    (deps, router)
}

fn peer_with_jobs(w: &W, runs: Vec<Script>, jobs: FakeJobRunner, max_resumes: i32) -> (Arc<TurnDeps>, Arc<Router>, Arc<FakeJobRunner>) {
    let router = Router::new(vec![parent_text("peer")], runs);
    let jobs = Arc::new(jobs);
    (instance(&w.pool, router.clone(), jobs.clone(), max_resumes), router, jobs)
}

/// A dies: its heartbeat stops, its runs cannot stop themselves, and its lease lapses.
async fn kill(w: &W) {
    w.a.background.pause_heartbeat(true);
    w.a.background.disable_self_stop(true);
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE task_id IS NOT NULL AND status = 'running'").execute(&w.pool).await.unwrap();
}

async fn run_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM agent_run WHERE task_id IS NOT NULL").fetch_one(pool).await.unwrap()
}

async fn task_of(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT task_id FROM agent_run WHERE task_id IS NOT NULL").fetch_one(pool).await.unwrap()
}

#[derive(Debug, PartialEq)]
struct Row {
    status: String,
    iterations: i32,
    tool_calls: i32,
    model_calls: i32,
    resume_count: i32,
    execution: i32,
    resumable: bool,
}

async fn row(pool: &PgPool) -> Row {
    let r: (String, i32, i32, i32, i32, i32, bool) = sqlx::query_as(
        "SELECT status, iterations, tool_calls, model_calls, resume_count, execution, resumable FROM agent_run WHERE task_id IS NOT NULL",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    Row { status: r.0, iterations: r.1, tool_calls: r.2, model_calls: r.3, resume_count: r.4, execution: r.5, resumable: r.6 }
}

async fn stored(pool: &PgPool) -> Vec<(i32, String, Value)> {
    sqlx::query_as("SELECT seq, role, content FROM agent_run_message ORDER BY seq").fetch_all(pool).await.unwrap()
}

async fn task_state(pool: &PgPool, id: Uuid) -> (String, String) {
    let t = store_task::get_task(pool, TaskId(id)).await.unwrap().expect("task");
    (format!("{:?}", t.status).to_lowercase(), t.result_preview.unwrap_or_default())
}

async fn idle(deps: &TurnDeps) {
    tokio::time::timeout(WAIT, deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

/// Polls until `check` holds (a detached write has no await point to join).
async fn eventually<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(WAIT, async {
        while !check().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never became true: {what}"));
}

fn tool_names(req: &CompletionRequest) -> Vec<&str> {
    req.tools.iter().map(|t| t.name.as_str()).collect()
}

fn resumes() -> u64 {
    run_metrics::resumes_total("general")
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_recovered_background_run_resumes_from_its_transcript() {
    let _s = SERIAL.lock().await;
    // A: one tool step, then held in its second model call.
    let w = world(vec![tool_call("t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(2).await;
    let id = run_id(&w.pool).await;
    let task = task_of(&w.pool).await;
    // The sink stored the assistant row and the tool batch, with the counters of the step.
    let rows = stored(&w.pool).await;
    assert_eq!(rows.iter().map(|r| (r.0, r.1.as_str())).collect::<Vec<_>>(), [(1, "assistant"), (2, "tool")], "{rows:?}");
    assert_eq!(rows[0].2[0]["type"], "tool_use");
    assert!(rows[1].2.to_string().contains("A-RESULT"), "{:?}", rows[1]);
    assert_eq!((row(&w.pool).await.iterations, row(&w.pool).await.tool_calls, row(&w.pool).await.model_calls), (1, 1, 1));

    let (b, rb) = peer(&w, vec![text("REPORT")], canned(), 2);
    let resumes_before = resumes();
    let completed_before = run_metrics::runs_total("general", "background", "completed");
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;

    // B's model saw the stored history: the task, the assistant's tool_use and the tool's real result.
    let req = rb.requests().remove(0);
    assert_eq!(req.messages.len(), 3, "{:?}", req.messages);
    assert_eq!(req.messages[0].content, json!("go"));
    assert!(req.messages[1].content.to_string().contains("\"t1\""), "{:?}", req.messages[1]);
    assert_eq!(common::result_text(&req, "t1"), "A-RESULT");
    // The task completed with the real result; the counters continued; nothing is left of the transcript.
    let (status, preview) = task_state(&w.pool, task).await;
    assert_eq!(status, "completed");
    assert!(preview.contains("REPORT"), "{preview}");
    let end = row(&w.pool).await;
    assert_eq!(end, Row { status: "completed".into(), iterations: 2, tool_calls: 1, model_calls: 2, resume_count: 1, execution: 1, resumable: true });
    assert!(stored(&w.pool).await.is_empty(), "the end deleted the transcript");
    assert_eq!(resumes() - resumes_before, 1);
    assert_eq!(run_metrics::runs_total("general", "background", "completed") - completed_before, 1);
    assert_eq!(agent_run::get(&w.pool, id).await.unwrap().unwrap().id, id);
}

#[tokio::test]
async fn a_resumed_background_run_is_still_offered_and_runs_a_background_tool_in_line() {
    let _s = SERIAL.lock().await;
    // `b` declares a background deadline. A: one step with the plain tool `a`, then held in its second model call.
    let w = world_unclaimed_bg(vec![tool_call("t1", "a"), Script::Never], canned(), 2, POLL, None, None, &["b"]).await;
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.expect("the agent pass");
    w.ra.wait_requests(2).await;
    assert!(tool_names(&w.ra.requests()[0]).contains(&"b"), "the run is offered the background tool at its first start");
    // B recovers the run; its model calls `b`, which runs in-line as a foreground Job, not as a background task.
    let (b, rb, b_jobs) = peer_with_jobs(&w, vec![tool_call("t2", "b"), text("REPORT")], canned(), 2);
    let tasks_before: i64 = sqlx::query_scalar("SELECT count(*) FROM task").fetch_one(&w.pool).await.unwrap();
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let reqs = rb.requests();
    assert!(tool_names(&reqs[0]).contains(&"b"), "the resumed run is still offered the tool: {:?}", tool_names(&reqs[0]));
    assert_eq!(common::result_text(reqs.last().unwrap(), "t2"), "B-RESULT");
    let seconds = b_jobs.timeouts_for("b");
    assert!(seconds.len() == 1 && seconds[0] > 0 && seconds[0] <= 900, "one in-line Job under the manifest deadline: {seconds:?}");
    assert!(b_jobs.started().is_empty(), "no background task was started");
    let tasks_after: i64 = sqlx::query_scalar("SELECT count(*) FROM task").fetch_one(&w.pool).await.unwrap();
    assert_eq!(tasks_after, tasks_before, "no task row was created");
    assert_eq!(row(&w.pool).await.status, "completed");
}

#[tokio::test]
async fn an_unanswered_tool_call_is_closed_on_resume() {
    let _s = SERIAL.lock().await;
    // A's tool never answers: the assistant row is stored, the call is in flight when A dies.
    let held = canned().with_hold("a", Duration::from_secs(3600));
    let w = world(vec![tool_call("t1", "a"), Script::Never], held, 2).await;
    eventually("the assistant row was stored", || async { stored(&w.pool).await.len() == 1 }).await;
    eventually("the tool started", || async { !w.a_jobs.received().is_empty() }).await;

    let (b, rb, b_jobs) = peer_with_jobs(&w, vec![Script::Never], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    rb.wait_requests(1).await;

    let req = rb.requests().remove(0);
    let block = common::result_block(&req, "t1");
    assert_eq!(block["content"], RESUME_ORPHAN_TEXT, "{block}");
    assert_eq!(block["is_error"], true);
    assert!(b_jobs.received().is_empty(), "the tool was NOT re-run on resume");
    // The synthetic result is persisted like any tool batch.
    let rows = stored(&w.pool).await;
    assert_eq!(rows.iter().map(|r| (r.0, r.1.as_str())).collect::<Vec<_>>(), [(1, "assistant"), (2, "tool")], "{rows:?}");
    assert!(rows[1].2.to_string().contains("coordinator restarted"), "{:?}", rows[1]);
}

/// Refuses every insert into the transcript table.
async fn refuse_transcript_writes(pool: &PgPool) {
    sqlx::query("CREATE FUNCTION refuse_msg() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'injected transcript write failure'; END $$ LANGUAGE plpgsql").execute(pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE INSERT ON agent_run_message FOR EACH ROW EXECUTE FUNCTION refuse_msg()").execute(pool).await.unwrap();
}

#[tokio::test]
async fn a_failed_write_turns_persistence_off_and_marks_not_resumable() {
    let _s = SERIAL.lock().await;
    // The run completes although every write fails.
    let (pool, g) = {
        let w = world_unclaimed(vec![tool_call("t1", "a"), tool_call("t2", "b"), text("REPORT")], canned(), 2).await;
        refuse_transcript_writes(&w.pool).await;
        tokio::time::timeout(WAIT, agent_pass(&w.a)).await.unwrap();
        idle(&w.a).await;
        let task = task_of(&w.pool).await;
        let (status, preview) = task_state(&w.pool, task).await;
        assert_eq!(status, "completed", "{preview}");
        assert!(preview.contains("REPORT"));
        let end = row(&w.pool).await;
        assert_eq!((end.status.as_str(), end.resumable, end.iterations, end.tool_calls), ("completed", false, 3, 2));
        assert_eq!(w.ra.requests().len(), 3, "the run never stopped for the failed writes");
        (w.pool.clone(), w)
    };
    drop((pool, g));

    // Persistence is off for the rest of the execution and the flag is retried at most once per step: the first attempt is refused too,
    // the next step's succeeds. A later recovery then FAILS the run instead of requeueing it. The second model response is held, so the
    // trigger is dropped while no step is running (no race with the attempts of step 2).
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world_unclaimed(vec![tool_call("t1", "a"), gated_tool_call(&gate, "t2", "b"), Script::Never], canned(), 2).await;
    refuse_transcript_writes(&w.pool).await;
    sqlx::query("CREATE SEQUENCE mark_attempts").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE FUNCTION refuse_mark() RETURNS trigger AS $$ BEGIN PERFORM nextval('mark_attempts'); RAISE EXCEPTION 'injected flag failure'; END $$ LANGUAGE plpgsql").execute(&w.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER refuse_flag BEFORE UPDATE ON agent_run FOR EACH ROW WHEN (OLD.resumable AND NOT NEW.resumable) EXECUTE FUNCTION refuse_mark()").execute(&w.pool).await.unwrap();
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.unwrap();
    w.ra.wait_requests(2).await; // step 1 is over (its append failed and so did the flag); step 2's model call is held
    assert!(row(&w.pool).await.resumable, "the flag write was refused");
    let attempts: (i64, bool) = sqlx::query_as("SELECT last_value, is_called FROM mark_attempts").fetch_one(&w.pool).await.unwrap();
    assert_eq!(attempts, (1, true), "step 1 persists twice (assistant row, batch) but retries the flag once");
    sqlx::query("DROP TRIGGER refuse_flag ON agent_run").execute(&w.pool).await.unwrap();
    gate.notify_one();
    w.ra.wait_requests(3).await; // step 2 retried the flag
    eventually("the flag was retried", || async { !row(&w.pool).await.resumable }).await;
    assert!(stored(&w.pool).await.is_empty(), "no row was ever stored: persistence stayed off");

    let (b, _rb) = peer(&w, vec![Script::Never], canned(), 2);
    let (resumes_before, failed_before) = (resumes(), run_metrics::runs_total("general", "background", "failed"));
    kill(&w).await;
    agent_pass(&b).await;
    let end = row(&w.pool).await;
    assert_eq!((end.status.as_str(), end.resume_count), ("failed", 0), "not requeued");
    let task = task_of(&w.pool).await;
    let (status, preview) = task_state(&w.pool, task).await;
    assert_eq!(status, "failed");
    assert!(preview.contains(RESTART_TEXT), "{preview}");
    assert_eq!((resumes() - resumes_before, run_metrics::runs_total("general", "background", "failed") - failed_before), (0, 1));
}

#[tokio::test]
async fn a_resumed_run_is_re_admitted() {
    let _s = SERIAL.lock().await;
    let w = world(vec![tool_call("t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(2).await;
    assert_eq!(tool_names(&w.ra.requests()[1]), ["a", "b"], "positive control: both tools were offered before the restart");
    // `b` is revoked between the start and the resume.
    sqlx::query("DELETE FROM role_permission WHERE resource = 'tool:b'").execute(&w.pool).await.unwrap();
    let (b, rb) = peer(&w, vec![Script::Never], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    rb.wait_requests(1).await;
    let req = rb.requests().remove(0);
    assert_eq!(tool_names(&req), ["a"], "the resumed run is admitted again: the revoked tool is absent");
    assert_eq!(common::result_text(&req, "t1"), "A-RESULT", "while the stored history came through");
}

#[tokio::test]
async fn a_resumed_run_continues_its_counters_and_iterations() {
    let _s = SERIAL.lock().await;
    // Two persisted steps, held in the third model call.
    let w = world(vec![tool_call("t1", "a"), tool_call("t2", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(3).await;
    sqlx::query("UPDATE agent_run SET profile_snapshot = jsonb_set(profile_snapshot, '{max_iterations}', '3'), input_tokens = 1000, output_tokens = 500").execute(&w.pool).await.unwrap();
    let before = row(&w.pool).await;
    assert_eq!((before.iterations, before.tool_calls, before.model_calls), (2, 2, 2));
    // B: its first request (iteration 3) calls a tool again; max_iterations (3) is TOTAL, so the loop then ends with ONE report call.
    let (b, rb) = peer(&w, vec![tool_call("t3", "a"), text("FINAL")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    assert_eq!(rb.requests().len(), 2, "one more iteration plus the final report: the iterations of the first execution count");
    assert_eq!(rb.requests()[0].messages.len(), 5, "task, two tool steps");
    let end = row(&w.pool).await;
    assert_eq!(end, Row { status: "max_iterations".into(), iterations: 3, tool_calls: 3, model_calls: 4, resume_count: 1, execution: 1, resumable: true });
    let tokens: (i64, i64) = sqlx::query_as("SELECT input_tokens, output_tokens FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert!(tokens.0 >= 1000 && tokens.1 >= 500, "finish never writes smaller counters than the row held: {tokens:?}");
    let task = task_of(&w.pool).await;
    assert_eq!(task_state(&w.pool, task).await.0, "completed");
}

#[tokio::test]
async fn a_resumed_run_counts_the_note_from_its_stored_iteration() {
    let _s = SERIAL.lock().await;
    // Two persisted steps under the profile's 10 (no note), held in the third model call.
    let w = world(vec![tool_call("t1", "a"), tool_call("t2", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(3).await;
    for r in w.ra.requests() {
        assert!(!r.system.as_deref().unwrap_or_default().contains("are left in this run"), "10 iterations: no note yet");
    }
    // The run's snapshot (not the profile row, still 10) says 4: the resumed run keeps that limit and counts from iteration 2.
    sqlx::query("UPDATE agent_run SET profile_snapshot = jsonb_set(profile_snapshot, '{max_iterations}', '4')").execute(&w.pool).await.unwrap();
    let (b, rb) = peer(&w, vec![tool_call("t3", "a"), tool_call("t4", "a"), text("FINAL")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let reqs = rb.requests();
    assert_eq!(reqs.len(), 3, "iterations 3 and 4, then the report call");
    let sys = |i: usize| reqs[i].system.clone().unwrap();
    assert!(sys(0).ends_with(&calls_left_note(2).unwrap()), "{}", sys(0));
    assert!(sys(1).ends_with(&calls_left_note(1).unwrap()), "{}", sys(1));
    assert!(reqs[2].tools.is_empty() && !sys(2).contains("can use tools") && !sys(2).contains("are left in this run"), "{}", sys(2));
    let end = row(&w.pool).await;
    assert_eq!((end.status.as_str(), end.iterations), ("max_iterations", 4));
}

#[tokio::test]
async fn a_fenced_ending_write_keeps_the_resumed_transcript() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(vec![tool_call("t1", "a"), Script::Gated(gate.clone(), "OLD".into())], canned(), 2).await;
    w.ra.wait_requests(2).await;
    let id = run_id(&w.pool).await;
    let task = task_of(&w.pool).await;
    let (b, rb) = peer(&w, vec![Script::Never], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    rb.wait_requests(1).await;
    assert_eq!(stored(&w.pool).await.len(), 2);
    let owner_b = b.background.instance_id();
    assert_eq!(row(&w.pool).await.execution, 1);

    // The old execution wakes and ends: its completion is fenced and must delete nothing.
    gate.notify_one();
    idle(&w.a).await;
    assert_eq!(stored(&w.pool).await.len(), 2, "the former owner's ending did not erase the resumed run's transcript");
    assert_eq!(row(&w.pool).await.status, "running");
    assert_eq!(task_state(&w.pool, task).await.0, "running");
    let owner_a = w.a.background.instance_id();
    assert!(!agent_run::finish_pooled(&w.pool, id, owner_a, 0, RunStatus::Cancelled, &RunCounts::default(), "stale").await.unwrap(), "fenced");
    assert!(!agent_run::finish_pooled(&w.pool, id, owner_b, 0, RunStatus::Cancelled, &RunCounts::default(), "stale").await.unwrap(), "the old execution number is fenced too");
    assert_eq!(stored(&w.pool).await.len(), 2, "still there");
}

/// How a run's life ends in `the_transcript_is_deleted_when_the_run_ends`.
async fn ended_with(second: Script, how: &str) -> (String, usize) {
    let w = world(vec![tool_call("t1", "a"), second], canned(), 2).await;
    w.ra.wait_requests(2).await;
    eventually("the first step was stored", || async { stored(&w.pool).await.len() == 2 || row(&w.pool).await.status != "running" }).await;
    let task = task_of(&w.pool).await;
    match how {
        "cancelled" => {
            let ctx = common::turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await;
            let out = CancelTaskBuiltin::new(w.pool.clone()).call(&ctx, json!({"task_id": task.to_string()}), CallMeta { group_size: 1 }).await.unwrap();
            assert_eq!(out["status"], "cancelled");
        }
        "timed_out" => {
            sqlx::query("UPDATE task SET deadline_at = now() + interval '1 second' WHERE id = $1").bind(task).execute(&w.pool).await.unwrap();
        }
        _ => {}
    }
    idle(&w.a).await;
    (row(&w.pool).await.status, stored(&w.pool).await.len())
}

#[tokio::test]
async fn the_transcript_is_deleted_when_the_run_ends() {
    let _s = SERIAL.lock().await;
    assert_eq!(ended_with(text("REPORT"), "completed").await, ("completed".to_string(), 0));
    assert_eq!(ended_with(Script::Never, "cancelled").await, ("cancelled".to_string(), 0));
    assert_eq!(ended_with(Script::Never, "timed_out").await, ("timed_out".to_string(), 0));
    assert_eq!(ended_with(Script::Fail, "failed").await, ("failed".to_string(), 0));
}

#[tokio::test]
async fn the_transcript_never_reaches_conversation() {
    let _s = SERIAL.lock().await;
    let w = world(vec![tool_call("t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(2).await;
    let (b, rb) = peer(&w, vec![text("REPORT")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    assert_eq!(common::result_text(&rb.requests()[0], "t1"), "A-RESULT", "positive control: the transcript existed");
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT role, content::text FROM message ORDER BY id").fetch_all(&w.pool).await.unwrap();
    for (_, content) in &rows {
        assert!(!content.contains("A-RESULT"), "an inner tool result reached the conversation: {content}");
        assert!(!content.contains(SYSTEM_PREFIX), "{content}");
        assert!(!content.contains(RESUME_ORPHAN_TEXT), "{content}");
    }
    let negative: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE id < 0").fetch_one(&w.pool).await.unwrap();
    assert_eq!(negative, 0);
}

#[tokio::test]
async fn with_the_default_max_resumes_unrecoverable_runs_are_failed_and_their_tasks_ended() {
    let _s = SERIAL.lock().await;
    let default = BackgroundConfig::default().agent_run_max_resumes;
    assert_eq!(default, 2);

    // (1) Not resumable: failed, task completed `coordinator_restarted`.
    let w = world(vec![Script::Never], canned(), default).await;
    w.ra.wait_requests(1).await;
    sqlx::query("UPDATE agent_run SET resumable = false").execute(&w.pool).await.unwrap();
    let (b, _rb) = peer(&w, vec![Script::Never], canned(), default);
    kill(&w).await;
    agent_pass(&b).await;
    assert_eq!(row(&w.pool).await.status, "failed");
    let (status, preview) = task_state(&w.pool, task_of(&w.pool).await).await;
    assert_eq!(status, "failed");
    assert!(preview.contains(RESTART_TEXT), "{preview}");

    // (2) Its task is past its deadline (it has ended for the run's purposes): the row is failed, not requeued.
    // A's own watcher polls rarely here, so A cannot end the row itself before B's recovery does.
    let w = world_unclaimed_polling(vec![Script::Never], canned(), default, Duration::from_secs(3600)).await;
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.unwrap();
    w.ra.wait_requests(1).await;
    let task = task_of(&w.pool).await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1").bind(task).execute(&w.pool).await.unwrap();
    let (b, _rb) = peer(&w, vec![Script::Never], canned(), default);
    kill(&w).await;
    let resumes_before = resumes();
    agent_pass(&b).await;
    let end = row(&w.pool).await;
    assert_eq!((end.status.as_str(), end.resume_count), ("failed", 0));
    assert_eq!(resumes() - resumes_before, 0, "not requeued");
    // The task is already past its deadline, so `complete_task` cannot complete it with `coordinator_restarted`: the store ends it
    // `timed_out` (the deadline rule wins), exactly as in cycle 5. The run is failed either way, and never resumed.
    let (status, preview) = task_state(&w.pool, task).await;
    assert_eq!(status, "timedout", "{preview}");
}

/// Holds the run in its second model call after a first step of `calls` (each a tool_use of the first response), with tool `b` held.
async fn held_with_batch(calls: &[(&str, &str)]) -> W {
    let events: Vec<StreamEvent> = calls
        .iter()
        .map(|(id, name)| StreamEvent::ToolCall { id: (*id).into(), name: (*name).into(), arguments: json!({}) })
        .chain([StreamEvent::End { stop_reason: "tool_use".into() }])
        .collect();
    let held = canned().with_hold("b", Duration::from_secs(3600));
    let w = world(vec![Script::Events(events), Script::Never], held, 2).await;
    eventually("the assistant row was stored", || async { stored(&w.pool).await.len() == 1 }).await;
    eventually("the held tool started", || async { !w.a_jobs.received().is_empty() }).await;
    w
}

#[tokio::test]
async fn a_fenced_assistant_append_never_dispatches_its_tool_calls() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(vec![gated_tool_call(&gate, "t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(1).await;
    // The execution changes while the model call is held: this execution is now a stale one.
    sqlx::query("UPDATE agent_run SET execution = execution + 1").execute(&w.pool).await.unwrap();
    gate.notify_one();
    idle(&w.a).await;
    assert!(w.a_jobs.received().is_empty(), "the tool job ran although its assistant row was fenced: {:?}", w.a_jobs.received());
    assert!(stored(&w.pool).await.is_empty(), "nothing was stored by the fenced execution");
    assert_eq!(w.ra.requests().len(), 1, "the fenced run asked the model nothing more");
    assert_eq!(row(&w.pool).await.status, "running", "a fenced execution writes no ending");
}

#[tokio::test]
async fn a_batch_with_some_results_missing_is_closed_in_order_on_resume() {
    let _s = SERIAL.lock().await;
    // One response with three calls; only t3's result reached the table (a parallel segment may finish later calls first).
    let w = held_with_batch(&[("t1", "a"), ("t2", "b"), ("t3", "a")]).await;
    let id = run_id(&w.pool).await;
    sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 2, 'tool', $2)")
        .bind(id)
        .bind(json!([{"type": "tool_result", "tool_use_id": "t3", "content": "T3-RESULT", "is_error": false}]))
        .execute(&w.pool)
        .await
        .unwrap();
    let (b, rb, b_jobs) = peer_with_jobs(&w, vec![Script::Never], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    rb.wait_requests(1).await;
    let req = rb.requests().remove(0);
    assert_eq!(common::result_text(&req, "t3"), "T3-RESULT");
    for t in ["t1", "t2"] {
        assert_eq!(common::result_block(&req, t)["content"], RESUME_ORPHAN_TEXT, "{t}");
    }
    assert!(b_jobs.received().is_empty(), "nothing was re-run");
    let rows = stored(&w.pool).await;
    let ids: Vec<String> = rows.iter().map(|r| r.2[0]["tool_use_id"].as_str().unwrap_or("").to_string()).collect();
    assert_eq!(rows.iter().map(|r| r.0).collect::<Vec<_>>(), [1, 2, 3, 4], "{rows:?}");
    assert_eq!(ids, ["", "t3", "t1", "t2"], "the missing results were closed in tool_use order after the stored one");
}

#[tokio::test]
async fn a_stored_row_with_an_unknown_role_fails_the_resumed_run() {
    let _s = SERIAL.lock().await;
    let w = held_with_batch(&[("t1", "b")]).await;
    let id = run_id(&w.pool).await;
    let task = task_of(&w.pool).await;
    sqlx::query("ALTER TABLE agent_run_message DROP CONSTRAINT agent_run_message_role_check").execute(&w.pool).await.unwrap();
    sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content) VALUES ($1, 2, 'system', '\"x\"'::jsonb)").bind(id).execute(&w.pool).await.unwrap();
    let (b, rb) = peer(&w, vec![text("SHOULD NOT BE ASKED")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    assert!(rb.requests().is_empty(), "a run whose history cannot be loaded whole asks the model nothing");
    assert_eq!(row(&w.pool).await.status, "failed");
    let (status, preview) = task_state(&w.pool, task).await;
    assert_eq!(status, "failed");
    assert!(preview.contains(RESUME_FAILED_TEXT), "{preview}");
    assert!(stored(&w.pool).await.is_empty(), "the end deleted the transcript");
}

// ------------------------------------------------------------------------------------------------ erasure of a live run

/// A: one stored tool step, then the SECOND model response is held (gated) and would call tool `b`. Returns once the run is inside that call.
async fn live_with_a_stored_transcript(gate: &Arc<tokio::sync::Notify>) -> W {
    let w = world(vec![tool_call("t1", "a"), gated_tool_call(gate, "t2", "b"), text("SHOULD NOT BE ASKED")], canned(), 2).await;
    w.ra.wait_requests(2).await;
    eventually("the first step was stored", || async { stored(&w.pool).await.len() == 2 }).await;
    w
}

/// What an erased live run must leave: nothing stored, no tool dispatched after the erase, no further model call, no completed task.
async fn assert_erased_run_wrote_nothing(w: &W, task: Uuid, jobs_before: usize, completed_before: u64) {
    idle(&w.a).await;
    assert!(stored(&w.pool).await.is_empty(), "no agent_run_message row remains");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(rows, 0, "the run row went with the erase and the fenced run revived nothing");
    assert_eq!(w.a_jobs.received().len(), jobs_before, "the fenced run dispatched no tool after the erase");
    assert_eq!(w.ra.requests().len(), 2, "and asked the model nothing more");
    let (status, _) = task_state(&w.pool, task).await;
    assert_ne!(status, "completed", "the erased run's result completed no task");
    assert_eq!(run_metrics::runs_total("general", "background", "completed") - completed_before, 0, "and counted no completion");
}

#[tokio::test]
async fn erasing_the_principal_during_a_live_run_ends_it_fenced() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = live_with_a_stored_transcript(&gate).await;
    let task = task_of(&w.pool).await;
    let (jobs_before, completed_before) = (w.a_jobs.received().len(), run_metrics::runs_total("general", "background", "completed"));
    let admin = insert_user(&w.pool, "root").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(w.principal.0).execute(&w.pool).await.unwrap();
    let counts = kubeclaw_store::principal_erase::erase_principal_rows(&w.pool, w.principal.0, admin, "admin").await.unwrap();
    assert_eq!(counts.agent_runs_removed, 1);
    gate.notify_one();
    assert_erased_run_wrote_nothing(&w, task, jobs_before, completed_before).await;
}

#[tokio::test]
async fn erasing_the_conversation_during_a_live_run_ends_it_fenced() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = live_with_a_stored_transcript(&gate).await;
    let task = task_of(&w.pool).await;
    let (jobs_before, completed_before) = (w.a_jobs.received().len(), run_metrics::runs_total("general", "background", "completed"));
    kubeclaw_store::conversation::erase(&w.pool, CHAN, "thread-1").await.unwrap().expect("the conversation existed");
    gate.notify_one();
    assert_erased_run_wrote_nothing(&w, task, jobs_before, completed_before).await;
}

// ------------------------------------------------------------------------------------------------ attachments on resume

const GONE_LABEL: &str = "[attachment att_aaaaaaaaaaaa: gone.png, image/png, 12 bytes] (no longer available)";
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];

/// Like `world`, but the started run passes one attachment (`att_aaaaaaaaaaaa`, a PNG whose blob is stored) and A has made its first step.
async fn attached_world(runs: Vec<Script>) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    insert_tool(&pool, "a").await;
    for r in ["tool:a", &format!("tool:{START}"), "tool:kubeclaw/read_attachment", "agent:general"] {
        grant_both(&pool, &principal, CHAN, r).await;
    }
    let sha = "a".repeat(64);
    kubeclaw_store::attachment::insert_blob(&pool, CHAN, &sha, "image/png", PNG.len() as i64, PNG).await.unwrap();
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&pool, CHAN, "thread-1").await.unwrap();
    let block = json!([{"type": "kubeclaw_attachment", "sha256": sha, "mime": "image/png", "size": PNG.len(), "name": "gone.png"}]);
    kubeclaw_store::conversation::append_user_message_with_attachments(&pool, conv, &block, CHAN, &[sha], None).await.unwrap();
    let start = vec![
        StreamEvent::ToolCall { id: "c1".into(), name: START.into(), arguments: json!({"profile": "general", "task": "go", "attachments": ["att_aaaaaaaaaaaa"]}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ];
    let ra = Router::new(vec![start, parent_text("started"), parent_text("noted")], runs);
    let a_jobs = Arc::new(canned());
    let a = instance(&pool, ra.clone(), a_jobs.clone(), 2);
    let ctx = common::turn_ctx(&pool, principal, CHAN, "thread-1").await;
    tokio::time::timeout(WAIT, run_turn(&a, ctx, Some("hi".to_string()), Vec::new())).await.expect("turn").expect("turn");
    let w = W { pool, _g: g, a, ra, a_jobs, principal };
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.expect("the agent pass");
    w.ra.wait_requests(2).await;
    w
}

fn first_message_blocks(req: &CompletionRequest) -> Vec<Value> {
    req.messages[0].content.as_array().cloned().unwrap_or_else(|| panic!("the task row is blocks: {:?}", req.messages[0].content))
}

fn block_texts(blocks: &[Value]) -> Vec<String> {
    blocks.iter().filter(|b| b["type"] == "text").map(|b| b["text"].as_str().unwrap().to_string()).collect()
}

#[tokio::test]
async fn a_resumed_run_has_its_attachment_again_when_the_blob_is_present() {
    let _s = SERIAL.lock().await;
    let w = attached_world(vec![tool_call("t1", "a"), Script::Never]).await;
    let first = first_message_blocks(&w.ra.requests()[0]);
    assert_eq!(first.iter().filter(|b| b["type"] == "image").count(), 1, "positive control: the first start carried the image: {first:?}");
    let (b, rb) = peer(&w, vec![Script::Never], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    rb.wait_requests(1).await;
    let req = rb.requests().remove(0);
    assert_eq!(first_message_blocks(&req), first, "the resumed request carries the same task row, image included");
    assert_eq!(common::result_text(&req, "t1"), "A-RESULT", "on top of the stored history");
}

#[tokio::test]
async fn a_resumed_run_treats_a_missing_blob_like_a_first_start() {
    let _s = SERIAL.lock().await;
    let w = attached_world(vec![tool_call("t1", "a"), Script::Never]).await;
    sqlx::query("DELETE FROM message_attachment WHERE sha256 = $1").bind("a".repeat(64)).execute(&w.pool).await.unwrap();
    sqlx::query("DELETE FROM blob WHERE sha256 = $1").bind("a".repeat(64)).execute(&w.pool).await.unwrap();
    let (b, rb) = peer(&w, vec![text("REPORT")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let blocks = first_message_blocks(&rb.requests()[0]);
    // The same label a first start gives a vanished blob (agent_attachments.rs `vanished_blob_renders_no_longer_available`); the run continues.
    assert!(block_texts(&blocks).iter().any(|t| t == GONE_LABEL), "{blocks:?}");
    assert_eq!(blocks.iter().filter(|b| b["type"] == "image").count(), 0, "{blocks:?}");
    assert_eq!(common::result_text(&rb.requests()[0], "t1"), "A-RESULT");
    assert_eq!(row(&w.pool).await.status, "completed");
}

// ------------------------------------------------------------------------------------------------ graceful handoff

#[tokio::test]
async fn a_gracefully_shut_down_run_is_completed_by_the_next_instance_from_its_history() {
    let _s = SERIAL.lock().await;
    let w = world(vec![tool_call("t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(2).await;
    let task = task_of(&w.pool).await;
    eventually("the first step was stored", || async { stored(&w.pool).await.len() == 2 }).await;
    w.a.background.shutdown_agents(&w.pool).await;
    // Nothing was written by the shutdown: the row is still running with its transcript, its lease released.
    let mid = row(&w.pool).await;
    assert_eq!((mid.status.as_str(), mid.resume_count), ("running", 0));
    assert_eq!(stored(&w.pool).await.len(), 2);
    assert_eq!(task_state(&w.pool, task).await.0, "running");

    // B's FIRST pass claims it (no lease to wait for) and finishes it from the stored history.
    let (b, rb) = peer(&w, vec![text("REPORT")], canned(), 2);
    agent_pass(&b).await;
    idle(&b).await;
    let req = rb.requests().remove(0);
    assert_eq!(common::result_text(&req, "t1"), "A-RESULT", "the real result of the stored step, not a synthetic one");
    let (status, preview) = task_state(&w.pool, task).await;
    assert_eq!(status, "completed");
    assert!(preview.contains("REPORT"), "{preview}");
    let end = row(&w.pool).await;
    assert_eq!((end.status.as_str(), end.resume_count, end.execution, end.iterations), ("completed", 1, 1, 2));
    assert!(stored(&w.pool).await.is_empty());
}

// ------------------------------------------------------------------------------------------------ stale measurements

#[tokio::test]
async fn a_resumed_run_with_a_summary_does_not_trust_stored_prompt_tokens() {
    let _s = SERIAL.lock().await;
    let w = world(vec![tool_call("t1", "a"), Script::Never], canned(), 2).await;
    w.ra.wait_requests(2).await;
    eventually("the first step was stored", || async { stored(&w.pool).await.len() == 2 }).await;
    // The run had been compacted earlier: a summary and a cut, and the kept assistant row still holds the measurement of the prompt BEFORE
    // the cut (compaction clears it in memory only). Taken at face value it is over any window.
    sqlx::query("UPDATE agent_run SET transcript_summary = 'S', compacted_through_seq = 0, compactions = 1").execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run_message SET prompt_tokens = 2000000000 WHERE role = 'assistant'").execute(&w.pool).await.unwrap();
    let (b, rb) = peer(&w, vec![text("REPORT")], canned(), 2);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let reqs = rb.requests();
    assert_eq!(reqs.len(), 1, "one model call: no compaction was attempted: {reqs:?}");
    assert_eq!(reqs[0].messages.len(), 4, "task, summary, the assistant row and its tool result");
    let end = row(&w.pool).await;
    assert_eq!((end.status.as_str(), end.model_calls), ("completed", 2));
    let compactions: i32 = sqlx::query_scalar("SELECT compactions FROM agent_run").fetch_one(&w.pool).await.unwrap();
    assert_eq!(compactions, 1, "the estimate did not trigger an unnecessary compaction");
}

// ------------------------------------------------------------------------------------------------ subagent thinking (S2, S4)

fn think_block(sig: &str) -> Value {
    json!({"type": "thinking", "thinking": format!("secret-thought-{sig}"), "signature": sig})
}

fn thinking_tool_call(id: &str, name: &str, sig: &str) -> Script {
    Script::Events(vec![
        StreamEvent::ThinkingBlock(think_block(sig)),
        StreamEvent::ToolCall { id: id.into(), name: name.into(), arguments: json!({}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ])
}

fn thinking_in(req: &CompletionRequest) -> usize {
    req.messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .filter(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .count()
}

async fn set_live_profile_budget(pool: &PgPool, n: Option<i32>) {
    sqlx::query("UPDATE agent_profile SET thinking_budget_tokens = $1 WHERE name = 'general'").bind(n).execute(pool).await.unwrap();
}

/// The run's snapshot (inherit) governs it, not the live profile: after launch the live profile is turned OFF, and the resumed
/// execution still thinks with the deployment budget and replays the stored, signed block.
#[tokio::test]
async fn a_background_run_honours_its_snapshot_and_its_resume_replays_stored_thinking() {
    let _s = SERIAL.lock().await;
    let w = world_thinking(vec![thinking_tool_call("t1", "a", "S1"), Script::Never], canned(), 2, Some(2000), None).await;
    w.ra.wait_requests(2).await;
    // stored raw: `[thinking, tool_use]`
    let rows = stored(&w.pool).await;
    assert_eq!(rows[0].2[0], think_block("S1"), "{rows:?}");
    assert_eq!(rows[0].2[1]["type"], "tool_use");
    let first = w.ra.requests();
    assert_eq!(first.iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![Some(2000), Some(2000)]);

    set_live_profile_budget(&w.pool, Some(0)).await;
    let (b, rb) = peer_thinking(&w, vec![text("REPORT")], canned(), 2, Some(2000));
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;

    let req = rb.requests().remove(0);
    assert_eq!(req.thinking_budget, Some(2000), "the snapshot still inherits; the live 0 does not apply to a launched run");
    assert_eq!(req.messages[1].content[0], think_block("S1"), "the resume replays the stored block unchanged");
    assert_eq!(thinking_in(&req), 1);
    let (status, preview) = task_state(&w.pool, task_of(&w.pool).await).await;
    assert_eq!(status, "completed");
    assert!(preview.contains("REPORT") && !preview.contains("secret-thought"), "{preview}");
}

/// A run launched while its profile said 0 never thinks, on its first execution or after a resume, even when the live profile is
/// later set to a budget.
#[tokio::test]
async fn a_background_run_whose_snapshot_is_off_never_thinks_across_a_resume() {
    let _s = SERIAL.lock().await;
    let w = world_thinking(vec![tool_call("t1", "a"), Script::Never], canned(), 2, Some(2000), Some(0)).await;
    w.ra.wait_requests(2).await;
    assert_eq!(w.ra.requests().iter().map(|r| r.thinking_budget).collect::<Vec<_>>(), vec![None, None]);
    set_live_profile_budget(&w.pool, Some(3000)).await;
    let (b, rb) = peer_thinking(&w, vec![text("REPORT")], canned(), 2, Some(2000));
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let req = rb.requests().remove(0);
    assert_eq!((req.thinking_budget, thinking_in(&req)), (None, 0));
}

/// An inherited budget can change across a resume (the deployment changed): the resumed loop's rows carry thinking but the new
/// deployment has none, so the call goes without it and the stored blocks are stripped from the request (the sticky fallback).
#[tokio::test]
async fn a_resume_under_a_changed_deployment_budget_falls_back_and_strips_stored_thinking() {
    let _s = SERIAL.lock().await;
    let w = world_thinking(vec![thinking_tool_call("t1", "a", "S1"), Script::Never], canned(), 2, Some(2000), None).await;
    w.ra.wait_requests(2).await;
    let (b, rb) = peer_thinking(&w, vec![text("REPORT")], canned(), 2, None);
    kill(&w).await;
    agent_pass(&b).await;
    idle(&b).await;
    let req = rb.requests().remove(0);
    assert_eq!((req.thinking_budget, thinking_in(&req)), (None, 0));
    assert_eq!(common::result_text(&req, "t1"), "A-RESULT");
}
