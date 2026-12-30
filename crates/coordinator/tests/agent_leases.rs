//! Agent run leases (docs/specs/2026-11-23-v2-agent-run-leases.md L2, L5, L6, L7, L11): two coordinator "processes" (each its own
//! `TurnDeps`, `BackgroundJobs` with its own instance id, and `LiveTurns`) against ONE database. A live owner's runs are never failed by
//! a peer; a dead owner's runs are recovered once the lease lapses; a recovered run is fenced; a lost heartbeat stops a run before its
//! lease lapses; shutdown releases the leases.
//!
//! The model is a `Router`: the parent's requests go to a scripted `FakeLlm`; a background run's requests are held (`Never`) or answered
//! after a gate. Run metrics are process-global, so every test takes `SERIAL` and asserts DELTAS.

mod common;

use async_trait::async_trait;
use common::{grant_both, insert_channel, insert_user, rich_deps, RecordingSink};
use futures::{FutureExt, StreamExt};
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::task::agent::{RESTART_TEXT, RESULT_LOST_TEXT};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::{run_heartbeat, BackgroundJobs, BeatHook};
use kubeclaw_coordinator::turn::agent::{run_metrics, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, NewRun, RunCounts, RunStatus, StartedBy, RECOVERED_PREVIEW};
use kubeclaw_store::task::{self as store_task, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const CHAN: &str = "chan-a";
const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(25);
/// The short lease the timing tests run with (the production minimum is 15 s; tests set it on the config, never through the environment).
const SHORT: Duration = Duration::from_secs(3);

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

enum Script {
    Never,
    Gated(Arc<tokio::sync::Notify>, String),
}

struct Router {
    parent: FakeLlm,
    runs: Mutex<VecDeque<Script>>,
    entered: tokio::sync::Notify,
    run_requests: std::sync::atomic::AtomicUsize,
}

impl Router {
    fn new(parent: Vec<Vec<StreamEvent>>, run: Script) -> Arc<Self> {
        Arc::new(Router {
            parent: FakeLlm::scripted(parent),
            runs: Mutex::new(VecDeque::from([run])),
            entered: tokio::sync::Notify::new(),
            run_requests: Default::default(),
        })
    }
    async fn wait_run_request(&self) {
        self.wait_run_request_count(1).await;
    }
    async fn wait_run_request_count(&self, n: usize) {
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.run_requests.load(std::sync::atomic::Ordering::SeqCst) >= n {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("the run reached its model call");
    }
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        self.run_requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.entered.notify_waiters();
        match self.runs.lock().unwrap().pop_front().ok_or_else(|| anyhow::anyhow!("no scripted run turn"))? {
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

fn start_turn(task: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::ToolCall { id: "c1".into(), name: START.into(), arguments: json!({"profile": "general", "task": task}) },
        StreamEvent::End { stop_reason: "tool_use".into() },
    ]
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    a: Arc<TurnDeps>,
    router: Arc<Router>,
    principal: PrincipalId,
}

/// One "process": its own `TurnDeps`, `BackgroundJobs` (so its own instance id) and `LiveTurns`, on the shared pool.
///
/// The cycle 5 tests below assert `failed` for a recovered run, so this helper runs with `agent_run_max_resumes: 0` (the setting that restores
/// that behaviour); the resume tests use `instance_with`.
fn instance(pool: &PgPool, router: Arc<Router>, lease: Duration) -> Arc<TurnDeps> {
    instance_with(pool, router, lease, 0)
}

fn instance_with(pool: &PgPool, router: Arc<Router>, lease: Duration, max_resumes: i32) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), router, Arc::new(FakeCapability::new(vec![], Default::default())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(Default::default()));
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: POLL, agent_run_lease: lease, agent_run_max_resumes: max_resumes, ..Default::default() }));
    Arc::new(deps)
}

/// Instance A after one turn that started a background run, which is still `pending` (no agent pass yet).
async fn world_unclaimed(lease: Duration, run: Script) -> World {
    world_unclaimed_with(lease, run, 0).await
}

async fn world_unclaimed_with(lease: Duration, run: Script, max_resumes: i32) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &principal, CHAN, &format!("tool:{START}")).await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let router = Router::new(vec![start_turn("go"), text_turn("started"), text_turn("noted")], run);
    let a = instance_with(&pool, router.clone(), lease, max_resumes);
    let ctx: TurnContext = common::turn_ctx(&pool, principal, CHAN, "thread-1").await;
    tokio::time::timeout(WAIT, run_turn(&a, ctx, Some("hi".to_string()), Vec::new())).await.expect("turn").expect("turn");
    World { pool, _g: g, a, router, principal }
}

/// Instance A with a started background run: held in its model call (`Script::Never`) or gated. Returns once the run is inside the call.
async fn world(lease: Duration, run: Script) -> World {
    world_with(lease, run, 0).await
}

async fn world_with(lease: Duration, run: Script, max_resumes: i32) -> World {
    let w = world_unclaimed_with(lease, run, max_resumes).await;
    tokio::time::timeout(WAIT, agent_pass(&w.a)).await.expect("the agent pass");
    w.router.wait_run_request().await;
    w
}

/// A second process on the same database (its own router: it never runs a model call here).
fn peer(w: &World, lease: Duration) -> Arc<TurnDeps> {
    instance(&w.pool, Router::new(vec![text_turn("peer")], Script::Never), lease)
}

#[derive(Debug)]
struct Row {
    status: String,
    preview: String,
    owner: Option<Uuid>,
    task_id: Option<Uuid>,
}

async fn rows(pool: &PgPool) -> Vec<Row> {
    let r: Vec<(Uuid, String, String, Option<Uuid>, Option<Uuid>)> =
        sqlx::query_as("SELECT id, status, result_preview, owner_instance, task_id FROM agent_run ORDER BY created_at, id").fetch_all(pool).await.unwrap();
    r.into_iter().map(|(_, status, preview, owner, task_id)| Row { status, preview, owner, task_id }).collect()
}

async fn the_background_row(pool: &PgPool) -> Row {
    let mut all: Vec<Row> = rows(pool).await.into_iter().filter(|r| r.task_id.is_some()).collect();
    assert_eq!(all.len(), 1, "{all:?}");
    all.remove(0)
}

async fn task_state(pool: &PgPool, id: Uuid) -> (String, String) {
    let t = store_task::get_task(pool, TaskId(id)).await.unwrap().expect("task");
    (format!("{:?}", t.status).to_lowercase(), t.result_preview.unwrap_or_default())
}

fn failed_background() -> u64 {
    run_metrics::runs_total("general", "background", "failed")
}

/// Lets the lease of every background row lapse now (the deterministic stand-in for waiting a lease out).
async fn lapse_background_leases(pool: &PgPool) {
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE task_id IS NOT NULL AND status = 'running'").execute(pool).await.unwrap();
}

async fn lease_of(pool: &PgPool, id: Uuid) -> chrono::DateTime<chrono::Utc> {
    sqlx::query_scalar("SELECT lease_until FROM agent_run WHERE id = $1").bind(id).fetch_one(pool).await.unwrap()
}

async fn background_run_id(pool: &PgPool) -> Uuid {
    sqlx::query_scalar("SELECT id FROM agent_run WHERE task_id IS NOT NULL").fetch_one(pool).await.unwrap()
}

/// A second pool on the same database, for the failure seams of `heartbeat_once` (which takes its pool as a parameter).
async fn side_pool(pool: &PgPool, max: u32) -> PgPool {
    PgPoolOptions::new().max_connections(max).acquire_timeout(Duration::from_secs(30)).connect_with((*pool.connect_options()).clone()).await.unwrap()
}

/// A world without a started run: instance A on a database with a user and a channel (for the fixtures that insert rows by hand).
async fn bare_world(lease: Duration) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    let router = Router::new(vec![text_turn("x")], Script::Never);
    let a = instance(&pool, router.clone(), lease);
    World { pool, _g: g, a, router, principal }
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_second_instance_does_not_fail_live_runs() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(Duration::from_secs(60), Script::Gated(gate.clone(), "REPORT".into())).await;
    let b = peer(&w, Duration::from_secs(60));
    assert_ne!(w.a.background.instance_id(), b.background.instance_id());
    let before = the_background_row(&w.pool).await;
    assert_eq!((before.status.as_str(), before.owner), ("running", Some(w.a.background.instance_id())));
    let failed_before = failed_background();

    // B "starts" and passes several agent passes (a startup reconcile would have failed A's run on the first).
    for _ in 0..5 {
        agent_pass(&b).await;
    }
    let live = the_background_row(&w.pool).await;
    assert_eq!(live.status, "running", "a peer's passes never fail a live owner's run");
    assert_eq!(task_state(&w.pool, live.task_id.unwrap()).await.0, "running");
    assert_eq!(failed_background(), failed_before, "and count nothing");

    gate.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("A's run completes");
    let done = the_background_row(&w.pool).await;
    assert_eq!(done.status, "completed", "A's run completes normally");
    assert_eq!(task_state(&w.pool, done.task_id.unwrap()).await.0, "completed");
}

#[tokio::test]
async fn a_dead_owners_runs_are_recovered_after_the_lease() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    let b = peer(&w, Duration::from_secs(60));
    // A is frozen: no heartbeat, and its runs cannot stop themselves either.
    w.a.background.pause_heartbeat(true);
    w.a.background.disable_self_stop(true);
    let failed_before = failed_background();

    agent_pass(&b).await;
    assert_eq!(the_background_row(&w.pool).await.status, "running", "inside the lease nothing is recovered");
    lapse_background_leases(&w.pool).await;
    agent_pass(&b).await;
    assert_eq!(the_background_row(&w.pool).await.status, "failed", "B recovers A's row once the lease lapsed");
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.preview.as_str(), row.owner), (RECOVERED_PREVIEW, None));
    let (status, text) = task_state(&w.pool, row.task_id.unwrap()).await;
    assert_eq!(status, "failed");
    assert!(text.contains(RESTART_TEXT), "{text}");
    // More passes on either process change nothing and count nothing more.
    for _ in 0..3 {
        agent_pass(&b).await;
        agent_pass(&w.a).await;
    }
    assert_eq!(failed_background() - failed_before, 1, "counted once, by the statement that ended the row");
}

#[tokio::test]
async fn a_recovered_run_is_fenced() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    let b = peer(&w, Duration::from_secs(60));
    w.a.background.pause_heartbeat(true);
    w.a.background.disable_self_stop(true);
    let failed_before = failed_background();
    let cancelled_before = run_metrics::runs_total("general", "background", "cancelled");
    // The task write of the recovery is refused (a trigger), so the task row stays `running` and the run's own task watcher cannot be
    // what stops it: only the fence can.
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    sqlx::query("CREATE FUNCTION refuse_task_write() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'injected task write failure'; END $$ LANGUAGE plpgsql").execute(&w.pool).await.unwrap();
    sqlx::query(&format!("CREATE TRIGGER refuse BEFORE UPDATE ON task FOR EACH ROW WHEN (OLD.id = '{task}') EXECUTE FUNCTION refuse_task_write()")).execute(&w.pool).await.unwrap();
    lapse_background_leases(&w.pool).await;
    agent_pass(&b).await;
    assert_eq!(the_background_row(&w.pool).await.status, "failed", "B recovered A's row");
    let task_id = the_background_row(&w.pool).await.task_id.unwrap();
    let snapshot: (Value, String, Option<chrono::DateTime<chrono::Utc>>, i64) = sqlx::query_as(
        "SELECT to_jsonb(r) - 'lease_until', r.status, r.ended_at, (SELECT count(*) FROM agent_run) FROM agent_run r WHERE r.task_id = $1",
    )
    .bind(task_id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    let task_before = task_state(&w.pool, task_id).await;
    assert!(w.a.background.is_agent_inflight(TaskId(task_id)), "A's run is still driving its model call: it has not noticed");

    // A wakes: its heartbeat comes back without the id, so the run is aborted at once and writes nothing.
    w.a.background.pause_heartbeat(false);
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the fenced run is aborted");

    let after: (Value, String, Option<chrono::DateTime<chrono::Utc>>, i64) = sqlx::query_as(
        "SELECT to_jsonb(r) - 'lease_until', r.status, r.ended_at, (SELECT count(*) FROM agent_run) FROM agent_run r WHERE r.task_id = $1",
    )
    .bind(task_id)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(after, snapshot, "the row is exactly what recovery left");
    assert_eq!(task_state(&w.pool, task_id).await, task_before, "and so is the task");
    assert_eq!(failed_background() - failed_before, 1, "one `failed`, counted by the recovery");
    assert_eq!(run_metrics::runs_total("general", "background", "cancelled") - cancelled_before, 0, "the fenced run counts nothing");
}

#[tokio::test]
async fn heartbeat_failure_self_stops_before_the_lease() {
    let _s = SERIAL.lock().await;
    let w = world(SHORT, Script::Never).await; // max_resumes 0
    w.a.background.pause_heartbeat(true); // no beat is confirmed any more
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the run stops itself");
    // A self-stop writes NOTHING (like a shutdown): the row stays `running`, unrenewed, and lease recovery decides.
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str()), ("running", ""));
    assert_eq!(task_state(&w.pool, row.task_id.unwrap()).await.0, "running");
    // With `agent_run_max_resumes` 0 the recovery fails the row as before and completes the task with the restart text.
    lapse_background_leases(&w.pool).await;
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str(), row.owner), ("failed", RECOVERED_PREVIEW, None));
    let (status, text) = task_state(&w.pool, row.task_id.unwrap()).await;
    assert_eq!(status, "failed");
    assert!(text.contains(RESTART_TEXT), "{text}");
}

#[tokio::test]
async fn a_self_stopped_run_is_requeued_by_default() {
    let _s = SERIAL.lock().await;
    let w = world_with(SHORT, Script::Never, 2).await;
    w.router.runs.lock().unwrap().push_back(Script::Never);
    w.a.background.pause_heartbeat(true);
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the run stops itself");
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    assert_eq!(the_background_row(&w.pool).await.status, "running", "the self-stop wrote nothing");
    w.a.background.pause_heartbeat(false);
    lapse_background_leases(&w.pool).await;
    agent_pass(&w.a).await;
    let (status, execution, resume_count, ..) = execution_state(&w.pool).await;
    assert_eq!((status.as_str(), execution, resume_count), ("running", 1, 1), "recovery requeued and re-claimed it");
    assert_eq!(task_state(&w.pool, task).await.0, "running", "the task is not completed");
    w.a.background.shutdown_agents(&w.pool).await;
}

#[tokio::test]
async fn a_failing_heartbeat_statement_self_stops_the_run() {
    let _s = SERIAL.lock().await;
    let w = world(SHORT, Script::Never).await;
    let b = &w.a.background;
    // (1) A closed pool: the statement errors at once.
    let closed = side_pool(&w.pool, 1).await;
    closed.close().await;
    assert!(b.heartbeat_once(&closed).await.is_err(), "a closed pool fails the beat");
    // (2) A saturated pool: the acquire waits, and the heartbeat's own timeout (a sixth of the lease, at least a second) cuts it.
    let tiny = side_pool(&w.pool, 1).await;
    let _held = tiny.acquire().await.unwrap();
    let err = b.heartbeat_once(&tiny).await.expect_err("a saturated pool times the beat out");
    assert!(err.to_string().contains("timed out"), "{err}");
    // Neither beat confirmed anything, so the run stops itself before its lease lapses (its own write, on the healthy pool).
    tokio::time::timeout(WAIT, b.wait_agents_idle()).await.expect("the run stops itself");
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str()), ("running", ""), "a self-stop writes nothing");
    lapse_background_leases(&w.pool).await;
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str()), ("failed", RECOVERED_PREVIEW), "recovery (max_resumes 0) fails it");
}

#[tokio::test]
async fn a_run_registered_while_a_beat_is_in_flight_is_not_fenced() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(Duration::from_secs(60), Script::Never).await;
    let hook = Arc::new(BeatHook::default());
    w.a.background.set_beat_hook(Some(hook.clone()));
    let beat = tokio::spawn({
        let (deps, pool) = (w.a.clone(), w.pool.clone());
        async move { deps.background.heartbeat_once(&pool).await }
    });
    // The beat took its (empty) registry snapshot and waits; only now is the run claimed and registered.
    tokio::time::timeout(WAIT, hook.reached.notified()).await.expect("the beat reached the hook");
    agent_pass(&w.a).await;
    w.router.wait_run_request().await;
    hook.proceed.notify_one();
    tokio::time::timeout(WAIT, beat).await.expect("the beat finishes").unwrap().unwrap();
    // The statement did not list the new run, but the beat never judged it: it is not fenced.
    let task = TaskId(the_background_row(&w.pool).await.task_id.unwrap());
    assert!(tokio::time::timeout(Duration::from_secs(1), w.a.background.wait_agents_idle()).await.is_err(), "the run was not stopped");
    assert!(w.a.background.is_agent_inflight(task));
    assert_eq!(the_background_row(&w.pool).await.status, "running");
    // The next beat (no hook) sees it and renews it.
    w.a.background.set_beat_hook(None);
    let id = background_run_id(&w.pool).await;
    let before = lease_of(&w.pool, id).await;
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    assert!(lease_of(&w.pool, id).await > before, "the next beat renews it");
    assert!(w.a.background.is_agent_inflight(task));
    w.a.background.shutdown_agents(&w.pool).await;
}

#[tokio::test]
async fn shutdown_cancels_a_live_run_mid_call_and_releases_only_afterwards() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    let id = background_run_id(&w.pool).await;
    let counts = || ["failed", "cancelled", "completed", "timed_out"].map(|st| run_metrics::runs_total("general", "background", st));
    let metrics_before = counts();
    let snapshot = || async {
        sqlx::query_as::<_, (Value, chrono::DateTime<chrono::Utc>)>("SELECT to_jsonb(r) - 'lease_until', lease_until FROM agent_run r WHERE r.id = $1").bind(id).fetch_one(&w.pool).await.unwrap()
    };
    let (row_before, lease_before) = snapshot().await;
    // The release is held back (its pool's only connection is taken), so shutdown blocks AT the release: by then the run must already be
    // cancelled (cancel first, release last), and the row still owned and leased.
    let tiny = side_pool(&w.pool, 1).await;
    let held = tiny.acquire().await.unwrap();
    let shutdown = tokio::spawn({
        let (deps, tiny) = (w.a.clone(), tiny.clone());
        async move { deps.background.shutdown_agents(&tiny).await }
    });
    tokio::time::timeout(Duration::from_secs(10), w.a.background.wait_agents_idle()).await.expect("the run was cancelled mid model call before the release");
    assert!(!shutdown.is_finished(), "shutdown is still waiting to release");
    let (row_mid, lease_mid) = snapshot().await;
    assert_eq!((&row_mid, lease_mid), (&row_before, lease_before), "no write: owner, status and lease are untouched until the release");
    assert_eq!(row_mid["owner_instance"], json!(w.a.background.instance_id()));
    assert_eq!(counts(), metrics_before, "and no metric");
    // The release itself.
    drop(held);
    tokio::time::timeout(WAIT, shutdown).await.expect("shutdown finishes").unwrap();
    let (row_after, lease_after) = snapshot().await;
    assert_eq!(row_after, row_before, "only the lease changed");
    let lapsed: bool = sqlx::query_scalar("SELECT lease_until <= now() FROM agent_run WHERE id = $1").bind(id).fetch_one(&w.pool).await.unwrap();
    assert!(lapsed && lease_after < lease_before, "the release lapsed the lease");
    assert_eq!(counts(), metrics_before, "still no metric");
}

#[tokio::test]
async fn a_beat_in_flight_at_shutdown_finishes_before_the_release() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    let hook = Arc::new(BeatHook::default());
    w.a.background.set_beat_hook(Some(hook.clone()));
    let beat = tokio::spawn({
        let (deps, pool) = (w.a.clone(), w.pool.clone());
        async move { deps.background.heartbeat_once(&pool).await }
    });
    tokio::time::timeout(WAIT, hook.reached.notified()).await.expect("the beat reached the hook");
    let shutdown = tokio::spawn({
        let (deps, pool) = (w.a.clone(), w.pool.clone());
        async move { deps.background.shutdown_agents(&pool).await }
    });
    tokio::time::timeout(WAIT, async {
        while !w.a.background.is_stopping() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown started");
    // Shutdown waits for the beat in flight (held at the hook), so it cannot finish, and cannot have released, yet.
    let mut shutdown = shutdown;
    assert!(tokio::time::timeout(Duration::from_secs(2), &mut shutdown).await.is_err(), "shutdown waits for the beat in flight");
    hook.proceed.notify_one();
    tokio::time::timeout(WAIT, beat).await.expect("the beat finishes").unwrap().unwrap();
    tokio::time::timeout(WAIT, shutdown).await.expect("shutdown finishes").unwrap();
    let lapsed: bool = sqlx::query_scalar("SELECT lease_until <= now() FROM agent_run WHERE task_id IS NOT NULL").fetch_one(&w.pool).await.unwrap();
    assert!(lapsed, "the release came after the in-flight beat, so the lease stays lapsed");
}

#[tokio::test]
async fn nothing_is_claimed_after_shutdown_started() {
    let _s = SERIAL.lock().await;
    let w = world_unclaimed(Duration::from_secs(60), Script::Never).await;
    w.a.background.shutdown_agents(&w.pool).await;
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.owner), ("pending", None), "no run is claimed after shutdown started");
}

#[tokio::test]
async fn an_orphaned_background_row_is_not_renewed_and_is_recovered() {
    let _s = SERIAL.lock().await;
    let w = bare_world(Duration::from_secs(60)).await;
    let me = w.a.background.instance_id();
    // Nothing is registered in this process; the row says it is running here with a live lease (a self-stop whose write failed).
    let (run, task) = background_run_with(&w, me, "orphan", RunStatus::Running).await;
    let before = lease_of(&w.pool, run).await;
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    assert_eq!(lease_of(&w.pool, run).await, before, "an orphan is not renewed");
    assert_eq!(the_background_row(&w.pool).await.status, "running");
    // Once its lease lapses it is recovered (here by this same process's pass).
    lapse_background_leases(&w.pool).await;
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str()), ("failed", RECOVERED_PREVIEW));
    assert!(task_state(&w.pool, task).await.1.contains(RESTART_TEXT));
}

#[tokio::test]
async fn a_failing_task_write_does_not_stall_the_pass() {
    let _s = SERIAL.lock().await;
    let w = bare_world(Duration::from_secs(60)).await;
    let dead = Uuid::new_v4();
    // One recovered row whose task can never be written (a trigger), and one pending run to claim.
    let (stuck, stuck_task) = background_run_with(&w, dead, "stuck", RunStatus::Running).await;
    let (pending, _) = background_run_with(&w, dead, "pending", RunStatus::Pending).await;
    sqlx::query("CREATE FUNCTION refuse_task_write() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'injected task write failure'; END $$ LANGUAGE plpgsql").execute(&w.pool).await.unwrap();
    sqlx::query(&format!("CREATE TRIGGER refuse BEFORE UPDATE ON task FOR EACH ROW WHEN (OLD.id = '{stuck_task}') EXECUTE FUNCTION refuse_task_write()")).execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE id = $1").bind(stuck).execute(&w.pool).await.unwrap();

    let started = std::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(20), agent_pass(&w.a)).await.expect("the pass is not stalled by the failing write");
    // One attempt, no backoff: well under the ~21 s the backoffs add up to (generous bound for a loaded host).
    assert!(started.elapsed() < Duration::from_secs(10), "the pass took {:?}", started.elapsed());
    let status = |id: Uuid| {
        let pool = w.pool.clone();
        async move { sqlx::query_scalar::<_, String>("SELECT status FROM agent_run WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap() }
    };
    assert_ne!(status(pending).await, "pending", "the pending run was claimed in the same pass");
    assert_eq!(status(stuck).await, "failed", "the row was recovered");
    assert_eq!(task_state(&w.pool, stuck_task).await.0, "running", "its task could not be completed this pass; the sweep retries");
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the claimed run ends");
}

/// L5/L6: the run stays registered, so its row stays renewed, while its completion retries. The task row is locked by another connection from
/// before the run finishes until after one whole lease; a peer recovers rows the moment their lease lapses. If the run deregistered
/// before its final write, the row would lapse during the wait and the peer would fail it; instead the heartbeat renews it throughout
/// and the run completes with its real result.
#[tokio::test]
async fn the_row_is_renewed_while_the_completion_retries() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(SHORT, Script::Gated(gate.clone(), "REPORT".into())).await;
    let beat = tokio::spawn(run_heartbeat(w.a.background.clone(), w.pool.clone()));
    let b = peer(&w, SHORT);
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    let failed_before = failed_background();
    // Lock the task row from outside: every attempt of the completion transaction waits for it (its own 2 s lock_timeout) and retries.
    let locker = side_pool(&w.pool, 1).await;
    let mut tx = locker.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE").bind(task).execute(&mut *tx).await.unwrap();
    gate.notify_one();
    // Hold the lock for more than one lease while the peer keeps trying to recover.
    let held_until = tokio::time::Instant::now() + SHORT + Duration::from_secs(2);
    while tokio::time::Instant::now() < held_until {
        agent_pass(&b).await;
        let row = the_background_row(&w.pool).await;
        assert_eq!(row.status, "running", "the lease was renewed during the final write, so the peer recovers nothing");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    tx.rollback().await.unwrap();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the run completes once the lock is gone");
    let row = the_background_row(&w.pool).await;
    assert_eq!(row.status, "completed", "{row:?}");
    let (status, text) = task_state(&w.pool, row.task_id.unwrap()).await;
    assert!(status == "completed" && text.contains("REPORT"), "{status} {text}");
    assert_eq!(failed_background(), failed_before, "nothing was failed");
    w.a.background.shutdown_agents(&w.pool).await;
    tokio::time::timeout(WAIT, beat).await.expect("the heartbeat task stops with shutdown").unwrap();
}

/// One task whose write always fails does not starve the others: the pass counts it as one failure and completes the rest.
#[tokio::test]
async fn one_failing_task_does_not_starve_recovery() {
    let _s = SERIAL.lock().await;
    let w = bare_world(Duration::from_secs(60)).await;
    let dead = Uuid::new_v4();
    let mut ids = Vec::new();
    for name in ["p1", "p2", "p3"] {
        ids.push(background_run_with(&w, dead, name, RunStatus::Running).await);
    }
    let poison = ids[0].1;
    sqlx::query(&format!(
        "CREATE FUNCTION refuse_one_task() RETURNS trigger AS $$ BEGIN IF OLD.id = '{poison}' THEN RAISE EXCEPTION 'injected'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql"
    ))
    .execute(&w.pool)
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER refuse_one BEFORE UPDATE ON task FOR EACH ROW EXECUTE FUNCTION refuse_one_task()").execute(&w.pool).await.unwrap();
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    tokio::time::timeout(Duration::from_secs(20), agent_pass(&w.a)).await.expect("the pass finishes");
    assert_eq!(task_state(&w.pool, poison).await.0, "running", "the failing task stays open for the next pass");
    for (_, task) in &ids[1..] {
        assert_eq!(task_state(&w.pool, *task).await.0, "failed", "the rows behind the failing one were still completed");
    }
}

/// A database that fails every task write: recovery makes `RECOVERY_MAX_FAILURES` (3) attempts, then skips the rest of recovery and the
/// sweep for the pass.
#[tokio::test]
async fn a_failing_database_stops_recovery_after_a_few_attempts() {
    let _s = SERIAL.lock().await;
    let w = bare_world(Duration::from_secs(60)).await;
    let dead = Uuid::new_v4();
    sqlx::query("CREATE SEQUENCE task_write_attempts").execute(&w.pool).await.unwrap();
    // `nextval` is not transactional, so it counts the attempts although each one is rolled back by the exception.
    sqlx::query("CREATE FUNCTION refuse_task_write() RETURNS trigger AS $$ BEGIN PERFORM nextval('task_write_attempts'); RAISE EXCEPTION 'injected task write failure'; END $$ LANGUAGE plpgsql")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER refuse BEFORE UPDATE ON task FOR EACH ROW EXECUTE FUNCTION refuse_task_write()").execute(&w.pool).await.unwrap();
    let mut ids = Vec::new();
    for name in ["r1", "r2", "r3", "r4", "r5"] {
        ids.push(background_run_with(&w, dead, name, RunStatus::Running).await);
    }
    sqlx::query("UPDATE agent_run SET lease_until = now() - interval '1 second' WHERE status = 'running'").execute(&w.pool).await.unwrap();
    tokio::time::timeout(Duration::from_secs(30), agent_pass(&w.a)).await.expect("the pass finishes");
    let attempts: i64 = sqlx::query_scalar("SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM task_write_attempts").fetch_one(&w.pool).await.unwrap();
    assert_eq!(attempts, 3, "three failed task writes end recovery and the sweep for this pass");
    for (run, task) in ids {
        let status: String = sqlx::query_scalar("SELECT status FROM agent_run WHERE id = $1").bind(run).fetch_one(&w.pool).await.unwrap();
        assert_eq!(status, "failed", "every row was recovered by the one statement");
        assert_eq!(task_state(&w.pool, task).await.0, "running", "their tasks wait for the next pass's sweep");
    }
}

#[tokio::test]
async fn graceful_shutdown_releases_leases() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    // A foreground row of A, renewed by the same heartbeat statement (it renews by owner).
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let fg = agent_run::insert(&w.pool, &new_run(&w, conv, "foreground", None, RunStatus::Running), w.a.background.instance_id(), Duration::from_secs(1), None).await.unwrap();
    let before = lease_of(&w.pool, fg).await;
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    assert!(lease_of(&w.pool, fg).await > before + chrono::Duration::seconds(30), "the heartbeat renewed the foreground row too");

    w.a.background.shutdown_agents(&w.pool).await;
    assert!(w.a.background.wait_agents_idle().now_or_never().is_some(), "the background runs are stopped");
    let released: Vec<(Uuid, bool, String)> =
        sqlx::query_as("SELECT id, lease_until <= now(), status FROM agent_run WHERE owner_instance = $1").bind(w.a.background.instance_id()).fetch_all(&w.pool).await.unwrap();
    assert_eq!(released.len(), 2, "{released:?}");
    assert!(released.iter().all(|(_, lapsed, status)| *lapsed && status == "running"), "the leases lapsed, nothing was written: {released:?}");

    // A heartbeat after shutdown renews nothing (it is stopped for good): both leases are still lapsed.
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    let lapsed: Vec<bool> = sqlx::query_scalar("SELECT lease_until <= now() FROM agent_run WHERE owner_instance = $1").bind(w.a.background.instance_id()).fetch_all(&w.pool).await.unwrap();
    assert_eq!(lapsed, vec![true, true], "a beat after shutdown renewed nothing");

    // Another instance recovers both on its FIRST pass.
    let b = peer(&w, Duration::from_secs(60));
    agent_pass(&b).await;
    let all = rows(&w.pool).await;
    assert!(all.iter().all(|r| r.status == "failed" && r.preview == RECOVERED_PREVIEW), "{all:?}");
    let task_id = the_background_row(&w.pool).await.task_id.unwrap();
    assert!(task_state(&w.pool, task_id).await.1.contains(RESTART_TEXT));
}

#[tokio::test]
async fn the_heartbeat_task_keeps_a_run_alive_past_its_lease() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let lease = Duration::from_secs(5);
    let w = world(lease, Script::Gated(gate.clone(), "REPORT".into())).await;
    let id = background_run_id(&w.pool).await;
    let first_lease = lease_of(&w.pool, id).await;
    let beat = tokio::spawn(run_heartbeat(w.a.background.clone(), w.pool.clone()));
    let b = peer(&w, lease);
    // Until the database clock passes the lease the run was claimed with (an event, not a margin): a peer's passes never recover it and
    // it never stops itself, because the heartbeat keeps renewing.
    tokio::time::timeout(WAIT, async {
        loop {
            agent_pass(&b).await;
            assert_eq!(the_background_row(&w.pool).await.status, "running");
            let past: bool = sqlx::query_scalar("SELECT now() > $1").bind(first_lease).fetch_one(&w.pool).await.unwrap();
            if past {
                return;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    })
    .await
    .expect("the database clock passed the first lease");
    assert!(lease_of(&w.pool, id).await > first_lease, "the heartbeat renewed the lease");
    assert!(w.a.background.is_agent_inflight(TaskId(the_background_row(&w.pool).await.task_id.unwrap())));
    gate.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.unwrap();
    assert_eq!(the_background_row(&w.pool).await.status, "completed");
    w.a.background.shutdown_agents(&w.pool).await;
    tokio::time::timeout(WAIT, beat).await.expect("the heartbeat task stops with shutdown").unwrap();
}

#[tokio::test]
async fn the_task_sweep_completes_a_task_left_running() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    let w = World { pool: pool.clone(), _g, a: instance(&pool, Router::new(vec![text_turn("x")], Script::Never), Duration::from_secs(60)), router: Router::new(vec![], Script::Never), principal };
    let owner = Uuid::new_v4();
    // (ended how, how long ago) -> expected task text; the last row is inside the grace and must be left alone.
    let mut cases = Vec::new();
    for (name, preview, ended_ago_secs) in [("lost", "done", 120), ("recovered", RECOVERED_PREVIEW, 120), ("fresh", "done", 5)] {
        let (run, task) = background_run_with_open_task(&w, owner, name).await;
        let status = if preview == RECOVERED_PREVIEW { RunStatus::Failed } else { RunStatus::Completed };
        assert!(agent_run::finish_pooled(&w.pool, run, owner, 0, status, &RunCounts::default(), preview).await.unwrap());
        sqlx::query("UPDATE agent_run SET ended_at = now() - make_interval(secs => $2) WHERE id = $1").bind(run).bind(ended_ago_secs as f64).execute(&w.pool).await.unwrap();
        cases.push((name, task));
    }
    let failed_before = failed_background();
    agent_pass(&w.a).await;
    for (name, task) in cases {
        let (status, text) = task_state(&w.pool, task).await;
        match name {
            "lost" => assert_eq!((status.as_str(), text.contains(RESULT_LOST_TEXT)), ("failed", true), "{text}"),
            "recovered" => assert_eq!((status.as_str(), text.contains(RESTART_TEXT)), ("failed", true), "{text}"),
            _ => assert_eq!(status, "running", "inside one lease of the row's end the sweep waits"),
        }
    }
    assert_eq!(failed_background(), failed_before, "the sweep records no metric: it did not end a row");
    agent_pass(&w.a).await; // idempotent
}

#[tokio::test]
async fn the_lease_setting_is_parsed_in_range() {
    let lookup = |v: Option<&'static str>| BackgroundConfig::from_lookup(move |k| (k == "KUBECLAW_AGENT_RUN_LEASE_SECONDS").then(|| v.map(Into::into)).flatten());
    assert_eq!(lookup(None).unwrap().agent_run_lease, Duration::from_secs(60));
    assert_eq!(lookup(Some("15")).unwrap().agent_run_lease, Duration::from_secs(15));
    assert_eq!(lookup(Some("600")).unwrap().agent_run_lease, Duration::from_secs(600));
    for bad in ["14", "601", "0", "", "-1", "1.5", "+20", "abc"] {
        let err = lookup(Some(bad)).unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_AGENT_RUN_LEASE_SECONDS"), "{bad}: {err}");
    }
}

// ------------------------------------------------------------------------------------------------ fixtures

fn new_run(w: &World, conv: Uuid, mode: &str, task_id: Option<Uuid>, status: RunStatus) -> NewRun {
    NewRun {
        chain_depth: 0,
        started_by: StartedBy::Model,
        started_via: None,
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
        attachments: vec![],
        id: Some(Uuid::new_v4()),
        profile: "general".into(),
        mode: mode.into(),
        principal: w.principal.0,
        conversation_id: conv,
        channel_instance_id: CHAN.into(),
        conversation_ref: "thread-1".into(),
        parent_turn_id: "t0".into(),
        parent_tool_use_id: "old".into(),
        task_id,
        status,
        profile_snapshot: json!({}),
        effective_tools: json!([]),
        model: None,
        task_text: "old".into(),
    }
}

/// A `running` background run owned by `owner` with its `running` task (the state a crash between the two writes leaves behind).
async fn background_run_with_open_task(w: &World, owner: Uuid, name: &str) -> (Uuid, Uuid) {
    background_run_with(w, owner, name, RunStatus::Running).await
}

/// The same with a given status (`Pending` for a run the pass has yet to claim).
async fn background_run_with(w: &World, owner: Uuid, name: &str, status: RunStatus) -> (Uuid, Uuid) {
    let conv = common::turn_ctx(&w.pool, w.principal, CHAN, name).await.conversation.0;
    let run = Uuid::new_v4();
    let ext = store_task::agent_external_id(run);
    let store_task::CreateOutcome::Created(task) = store_task::create_task(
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
            conversation_ref: name,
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
    .unwrap() else {
        panic!("not created")
    };
    let mut row = new_run(w, conv, "background", Some(task.id.0), status);
    row.id = Some(run);
    row.conversation_ref = name.into();
    agent_run::insert(&w.pool, &row, owner, Duration::from_secs(60), None).await.unwrap();
    (run, task.id.0)
}


// ------------------------------------------------------------------------------------------------ resume (transcripts T6, T14)

fn resumes() -> u64 {
    run_metrics::resumes_total("general")
}

/// `(status, execution, resume_count, owner, iterations, task_text)` of the one background row.
async fn execution_state(pool: &PgPool) -> (String, i32, i32, Option<Uuid>, i32, String) {
    sqlx::query_as("SELECT status, execution, resume_count, owner_instance, iterations, task_text FROM agent_run WHERE task_id IS NOT NULL").fetch_one(pool).await.unwrap()
}

/// The row without its lease, for "nothing was written" comparisons.
async fn row_json(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT to_jsonb(r) - 'lease_until' FROM agent_run r WHERE task_id IS NOT NULL").fetch_one(pool).await.unwrap()
}

/// A frozen process: its heartbeat is paused and its runs cannot stop themselves.
fn freeze(deps: &TurnDeps) {
    deps.background.pause_heartbeat(true);
    deps.background.disable_self_stop(true);
}

#[tokio::test]
async fn an_old_execution_in_the_same_process_is_fenced() {
    let _s = SERIAL.lock().await;
    let gate_old = Arc::new(tokio::sync::Notify::new());
    let gate_new = Arc::new(tokio::sync::Notify::new());
    let w = world_with(Duration::from_secs(60), Script::Gated(gate_old.clone(), "OLD".into()), 2).await;
    w.router.runs.lock().unwrap().push_back(Script::Gated(gate_new.clone(), "NEW".into()));
    let id = background_run_id(&w.pool).await;
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    let (resumes_before, completed_before, failed_before) = (resumes(), run_metrics::runs_total("general", "background", "completed"), failed_background());
    freeze(&w.a);

    // The lease lapses while the process is frozen: recovery requeues the row (one resume) and THIS instance re-claims it as execution 1.
    // The old execution (0) is still alive, so the spawn is refused and the claim is handed back: pending, no owner, no lease.
    lapse_background_leases(&w.pool).await;
    agent_pass(&w.a).await;
    // The hand-back is a detached write, so the row may still read `running` and owned right after the pass: wait for it.
    settled_handed_back(&w.pool).await;
    let (status, execution, resume_count, owner, ..) = execution_state(&w.pool).await;
    assert_eq!((status.as_str(), execution, resume_count, owner), ("pending", 1, 1, None));
    assert!(row_json(&w.pool).await["lease_until"].is_null(), "the hand-back clears the lease");
    assert_eq!(resumes() - resumes_before, 1);
    assert_eq!(task_state(&w.pool, task).await.0, "running", "a requeue does not complete the task");

    // The old execution wakes and finishes: every one of its writes is a no-op.
    gate_old.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the old execution ends");
    // Its fenced finish may still be settling (a detached close of the guard): poll until the row is stable before comparing.
    let mut after_old = row_json(&w.pool).await;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(25)).await;
        let now = row_json(&w.pool).await;
        if now == after_old {
            break;
        }
        after_old = now;
    }
    assert_eq!(after_old["status"], "pending", "the old execution's finish wrote nothing: the row is still handed back");
    assert_eq!(after_old["execution"], 1);
    assert_eq!(after_old["resume_count"], 1);
    assert!(after_old["owner_instance"].is_null());
    assert_eq!(task_state(&w.pool, task).await.0, "running", "and did not complete the task");
    let owner = w.a.background.instance_id();
    assert!(!agent_run::set_task_text(&w.pool, id, owner, 0, "stale").await.unwrap(), "the old execution's task text is fenced");
    assert!(!agent_run::finish_pooled(&w.pool, id, owner, 0, RunStatus::Cancelled, &RunCounts::default(), "stale").await.unwrap());
    assert_eq!(row_json(&w.pool).await, after_old, "still nothing written");
    assert_eq!(run_metrics::runs_total("general", "background", "completed") - completed_before, 0, "the fenced execution counted nothing");

    // The old execution is gone, so the very next pass claims the handed-back row and runs it (no lapse, no further resume) to completion.
    agent_pass(&w.a).await;
    w.router.wait_run_request_count(2).await;
    let (_, execution, resume_count, ..) = execution_state(&w.pool).await;
    assert_eq!((execution, resume_count), (1, 1), "the hand-back and re-claim burned no resume");
    gate_new.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the new execution completes");
    assert_eq!(the_background_row(&w.pool).await.status, "completed");
    assert_eq!(task_state(&w.pool, task).await.0, "completed");
    assert_eq!(run_metrics::runs_total("general", "background", "completed") - completed_before, 1, "one end, by the new execution");
    assert_eq!(failed_background() - failed_before, 0);
    assert_eq!(resumes() - resumes_before, 1);
}

/// The run row once its detached hand-back has landed (`pending`, no owner), polled up to five seconds.
async fn settled_handed_back(pool: &PgPool) -> serde_json::Value {
    let mut row = row_json(pool).await;
    for _ in 0..200 {
        if row["status"] == "pending" && row["owner_instance"].is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        row = row_json(pool).await;
    }
    row
}

#[tokio::test]
async fn a_reclaim_while_the_old_execution_lives_hands_the_claim_back() {
    let _s = SERIAL.lock().await;
    let w = world_with(Duration::from_secs(60), Script::Never, 2).await;
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    freeze(&w.a);
    lapse_background_leases(&w.pool).await;
    let ended_before: u64 = ["completed", "failed", "cancelled", "timed_out"].iter().map(|s| run_metrics::runs_total("general", "background", s)).sum();
    agent_pass(&w.a).await;
    // Recovery requeued the row (one resume) and the claim moved it to execution 1; the refused spawn handed the claim back and wrote nothing else.
    let handed_back = settled_handed_back(&w.pool).await;
    assert_eq!(
        (handed_back["status"].as_str(), handed_back["execution"].as_i64(), handed_back["resume_count"].as_i64(), handed_back["result_preview"].as_str()),
        (Some("pending"), Some(1), Some(1), Some(""))
    );
    assert!(handed_back["owner_instance"].is_null() && handed_back["lease_until"].is_null(), "no owner and no lease: {handed_back}");
    // While the old execution lives every pass claims and hands back again; the row does not change and no resume is burned.
    for _ in 0..3 {
        lapse_background_leases(&w.pool).await; // moot: a pending row has no lease to lapse
        agent_pass(&w.a).await;
        // The hand-back is a detached write: wait for it, or the next lapse would hit the briefly re-claimed row and burn a real resume.
        settled_handed_back(&w.pool).await;
    }
    assert_eq!(row_json(&w.pool).await, handed_back, "further passes change nothing");
    assert_eq!(w.router.run_requests.load(std::sync::atomic::Ordering::SeqCst), 1, "no second execution started");
    assert_eq!(task_state(&w.pool, task).await.0, "running");
    let ended: u64 = ["completed", "failed", "cancelled", "timed_out"].iter().map(|s| run_metrics::runs_total("general", "background", s)).sum();
    assert_eq!(ended, ended_before, "no run end was recorded");
    assert!(w.a.background.is_agent_inflight(TaskId(task)), "the old execution is still in flight");
}

/// A pass hands a refused claim back before it returns, and never claims that row again: while the old execution lives, a re-claim
/// would only be refused and handed back again, so a pass that did not skip it would loop until the old execution ended.
#[tokio::test]
async fn a_pass_hands_a_refused_claim_back_once_and_does_not_reclaim_it() {
    let _s = SERIAL.lock().await;
    let w = world_with(Duration::from_secs(60), Script::Never, 2).await;
    freeze(&w.a);
    lapse_background_leases(&w.pool).await;
    // The old execution never ends (Script::Never), so only the exclusion lets this pass end.
    tokio::time::timeout(Duration::from_secs(10), agent_pass(&w.a)).await.expect("the pass ends: the handed-back row is not claimed again");
    // The hand-back is awaited by the pass: no settling wait.
    let (status, execution, resume_count, owner, ..) = execution_state(&w.pool).await;
    assert_eq!((status.as_str(), execution, resume_count, owner), ("pending", 1, 1, None));
    assert!(w.a.background.is_agent_inflight(TaskId(the_background_row(&w.pool).await.task_id.unwrap())), "the old execution is still in flight");
}

#[tokio::test]
async fn max_resumes_zero_fails_as_before() {
    let _s = SERIAL.lock().await;
    let w = world_with(Duration::from_secs(60), Script::Never, 0).await;
    freeze(&w.a);
    let (resumes_before, failed_before) = (resumes(), failed_background());
    lapse_background_leases(&w.pool).await;
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str(), row.owner), ("failed", RECOVERED_PREVIEW, None));
    let (status, text) = task_state(&w.pool, row.task_id.unwrap()).await;
    assert_eq!(status, "failed");
    assert!(text.contains(RESTART_TEXT), "{text}");
    assert_eq!((resumes() - resumes_before, failed_background() - failed_before), (0, 1));
}

#[tokio::test]
async fn resume_is_bounded_by_max_resumes() {
    let _s = SERIAL.lock().await;
    let w = world_with(Duration::from_secs(60), Script::Never, 2).await;
    freeze(&w.a);
    let task = the_background_row(&w.pool).await.task_id.unwrap();
    let (resumes_before, failed_before) = (resumes(), failed_background());
    // Each round stands for another process that claimed the row and died: `running`, a foreign owner, a lapsed lease. This process
    // recovers it (one resume per round) and re-claims it, but its own older execution is still registered, so the claim is handed
    // back: `pending` with the resume count the recovery left, never one more.
    for expected in 1..=2 {
        sqlx::query("UPDATE agent_run SET status = 'running', owner_instance = $1, lease_until = now() - interval '1 second' WHERE task_id IS NOT NULL")
            .bind(Uuid::new_v4())
            .execute(&w.pool)
            .await
            .unwrap();
        agent_pass(&w.a).await;
        // The hand-back runs in a detached spawn, so the row may still read `running` right after the pass: wait for it.
        tokio::time::timeout(Duration::from_secs(30), async {
            while execution_state(&w.pool).await.0 != "pending" {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("requeue {expected}: the claim was never handed back"));
        let (status, execution, resume_count, owner, ..) = execution_state(&w.pool).await;
        assert_eq!((status.as_str(), execution, resume_count, owner), ("pending", expected, expected, None), "requeue {expected}");
        assert_eq!(resumes() - resumes_before, expected as u64, "exactly one resume metric per requeue");
        assert_eq!(failed_background() - failed_before, 0, "a requeue is not a run end");
        assert_eq!(task_state(&w.pool, task).await.0, "running", "and does not complete the task");
    }
    // Refused claims alone burn nothing: more passes leave the count at the bound's edge.
    for _ in 0..3 {
        agent_pass(&w.a).await;
    }
    assert_eq!(execution_state(&w.pool).await.2, 2, "a refused duplicate claim does not burn a resume");
    // The third recovery is past the bound: the row fails and the task completes `coordinator_restarted` (cycle 5).
    sqlx::query("UPDATE agent_run SET status = 'running', owner_instance = $1, lease_until = now() - interval '1 second' WHERE task_id IS NOT NULL")
        .bind(Uuid::new_v4())
        .execute(&w.pool)
        .await
        .unwrap();
    agent_pass(&w.a).await;
    let row = the_background_row(&w.pool).await;
    assert_eq!((row.status.as_str(), row.preview.as_str()), ("failed", RECOVERED_PREVIEW));
    let (status, text) = task_state(&w.pool, task).await;
    assert_eq!(status, "failed");
    assert!(text.contains(RESTART_TEXT), "{text}");
    assert_eq!((resumes() - resumes_before, failed_background() - failed_before), (2, 1));
}

#[test]
fn the_max_resumes_setting_is_parsed_in_range() {
    let lookup = |v: Option<&'static str>| BackgroundConfig::from_lookup(move |k| (k == "KUBECLAW_AGENT_RUN_MAX_RESUMES").then(|| v.map(Into::into)).flatten());
    assert_eq!(lookup(None).unwrap().agent_run_max_resumes, 2);
    assert_eq!(BackgroundConfig::default().agent_run_max_resumes, 2);
    for (raw, want) in [("0", 0), ("1", 1), ("3", 3)] {
        assert_eq!(lookup(Some(raw)).unwrap().agent_run_max_resumes, want);
    }
    for bad in ["4", "", "-1", "+1", " 1", "1.0", "two", "99999999999999999999"] {
        let err = lookup(Some(bad)).unwrap_err().to_string();
        assert!(err.contains("KUBECLAW_AGENT_RUN_MAX_RESUMES"), "{bad}: {err}");
    }
}
