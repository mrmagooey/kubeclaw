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
use kubeclaw_coordinator::task::background::{run_heartbeat, BackgroundJobs};
use kubeclaw_coordinator::turn::agent::{run_metrics, SYSTEM_PREFIX};
use kubeclaw_coordinator::turn::{run_turn, TurnContext, TurnDeps};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::agent_run::{self, NewRun, RunCounts, RunStatus, StartedBy, RECOVERED_PREVIEW};
use kubeclaw_store::task::{self as store_task, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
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
        tokio::time::timeout(WAIT, async {
            loop {
                let notified = self.entered.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if self.run_requests.load(std::sync::atomic::Ordering::SeqCst) >= 1 {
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
fn instance(pool: &PgPool, router: Arc<Router>, lease: Duration) -> Arc<TurnDeps> {
    let mut deps = rich_deps(pool.clone(), router, Arc::new(FakeCapability::new(vec![], Default::default())), Arc::new(RecordingSink::default()));
    deps.jobs = Arc::new(FakeJobRunner::new(Default::default()));
    deps.background = Arc::new(BackgroundJobs::new(BackgroundConfig { poll_interval: POLL, agent_run_lease: lease, ..Default::default() }));
    Arc::new(deps)
}

/// Instance A with a started background run: held in its model call (`Script::Never`) or gated. Returns once the run is inside the call.
async fn world(lease: Duration, run: Script) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    grant_both(&pool, &principal, CHAN, &format!("tool:{START}")).await;
    grant_both(&pool, &principal, CHAN, "agent:general").await;
    let router = Router::new(vec![start_turn("go"), text_turn("started"), text_turn("noted")], run);
    let a = instance(&pool, router.clone(), lease);
    let ctx: TurnContext = common::turn_ctx(&pool, principal, CHAN, "thread-1").await;
    tokio::time::timeout(WAIT, run_turn(&a, ctx, Some("hi".to_string()), Vec::new())).await.expect("turn").expect("turn");
    tokio::time::timeout(WAIT, agent_pass(&a)).await.expect("the agent pass");
    router.wait_run_request().await;
    World { pool, _g: g, a, router, principal }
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

/// Runs `pass` on `deps` every 100 ms until `done` holds (an event-ish poll: a lease only lapses with time).
async fn until<F, Fut>(what: &str, deps: &Arc<TurnDeps>, mut done: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    tokio::time::timeout(WAIT, async {
        loop {
            agent_pass(deps).await;
            if done().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never became true: {what}"));
}

fn background_row_in(pool: &PgPool) -> impl std::future::Future<Output = Row> + '_ {
    the_background_row(pool)
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_second_instance_does_not_fail_live_runs() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(Duration::from_secs(60), Script::Gated(gate.clone(), "REPORT".into())).await;
    let b = peer(&w, Duration::from_secs(60));
    assert_ne!(w.a.background.instance_id(), b.background.instance_id());
    let before = background_row_in(&w.pool).await;
    assert_eq!((before.status.as_str(), before.owner), ("running", Some(w.a.background.instance_id())));
    let failed_before = failed_background();

    // B "starts" and passes several agent passes (the old boot reconcile would have failed A's run on the first).
    for _ in 0..5 {
        agent_pass(&b).await;
    }
    let live = background_row_in(&w.pool).await;
    assert_eq!(live.status, "running", "a peer's passes never fail a live owner's run");
    assert_eq!(task_state(&w.pool, live.task_id.unwrap()).await.0, "running");
    assert_eq!(failed_background(), failed_before, "and count nothing");

    gate.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("A's run completes");
    let done = background_row_in(&w.pool).await;
    assert_eq!(done.status, "completed", "A's run completes normally");
    assert_eq!(task_state(&w.pool, done.task_id.unwrap()).await.0, "completed");
    let _ = &w.router;
}

#[tokio::test]
async fn a_dead_owners_runs_are_recovered_after_the_lease() {
    let _s = SERIAL.lock().await;
    let w = world(SHORT, Script::Never).await;
    let b = peer(&w, SHORT);
    // A is frozen: no heartbeat, and its runs cannot stop themselves either.
    w.a.background.pause_heartbeat(true);
    w.a.background.disable_self_stop(true);
    let failed_before = failed_background();
    let started = std::time::Instant::now();

    agent_pass(&b).await;
    assert_eq!(background_row_in(&w.pool).await.status, "running", "inside the lease nothing is recovered");
    until("B recovers A's row", &b, || async { background_row_in(&w.pool).await.status == "failed" }).await;
    assert!(started.elapsed() >= Duration::from_secs(1), "recovery waited for the lease");
    let row = background_row_in(&w.pool).await;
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
    let w = world(SHORT, Script::Never).await;
    let b = peer(&w, SHORT);
    w.a.background.pause_heartbeat(true);
    w.a.background.disable_self_stop(true);
    let failed_before = failed_background();
    let cancelled_before = run_metrics::runs_total("general", "background", "cancelled");
    until("B recovers A's row", &b, || async { background_row_in(&w.pool).await.status == "failed" }).await;
    let task_id = background_row_in(&w.pool).await.task_id.unwrap();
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
    tokio::time::timeout(Duration::from_secs(5), w.a.background.wait_agents_idle()).await.expect("the fenced run is aborted promptly");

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
    let w = world(SHORT, Script::Never).await;
    w.a.background.pause_heartbeat(true); // no beat is confirmed any more
    let started = std::time::Instant::now();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.expect("the run stops itself");
    let stopped_after = started.elapsed();
    assert!(stopped_after < SHORT, "stopped after {stopped_after:?}, before the {SHORT:?} lease lapsed");
    // It ended while its lease still held (and no peer was needed): its own, owner-conditional ending.
    let (ended_inside_lease,): (bool,) = sqlx::query_as("SELECT ended_at < lease_until FROM agent_run WHERE task_id IS NOT NULL").fetch_one(&w.pool).await.unwrap();
    assert!(ended_inside_lease, "the row ended before its lease lapsed");
    let row = background_row_in(&w.pool).await;
    assert_eq!(row.status, "failed");
    assert!(task_state(&w.pool, row.task_id.unwrap()).await.1.contains(RESTART_TEXT));
}

#[tokio::test]
async fn graceful_shutdown_releases_leases() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_secs(60), Script::Never).await;
    // A foreground row of A, renewed by the same heartbeat statement (it renews by owner).
    let conv: Uuid = sqlx::query_scalar("SELECT conversation_id FROM agent_run").fetch_one(&w.pool).await.unwrap();
    let fg = agent_run::insert(&w.pool, &new_run(&w, conv, "foreground", None, RunStatus::Running), w.a.background.instance_id(), Duration::from_secs(1)).await.unwrap();
    let lease_of = |id: Uuid| {
        let pool = w.pool.clone();
        async move { sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT lease_until FROM agent_run WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap() }
    };
    let before = lease_of(fg).await;
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
    assert!(lease_of(fg).await > before + chrono::Duration::seconds(30), "the heartbeat renewed the foreground row too");

    w.a.background.shutdown_agents(&w.pool).await;
    assert!(w.a.background.wait_agents_idle().now_or_never().is_some(), "the background runs are stopped");
    let released: Vec<(Uuid, bool, String)> =
        sqlx::query_as("SELECT id, lease_until <= now(), status FROM agent_run WHERE owner_instance = $1").bind(w.a.background.instance_id()).fetch_all(&w.pool).await.unwrap();
    assert_eq!(released.len(), 2, "{released:?}");
    assert!(released.iter().all(|(_, lapsed, status)| *lapsed && status == "running"), "the leases lapsed, nothing was written: {released:?}");

    // Another instance recovers both on its FIRST pass.
    let b = peer(&w, Duration::from_secs(60));
    agent_pass(&b).await;
    let all = rows(&w.pool).await;
    assert!(all.iter().all(|r| r.status == "failed" && r.preview == RECOVERED_PREVIEW), "{all:?}");
    let task_id = background_row_in(&w.pool).await.task_id.unwrap();
    assert!(task_state(&w.pool, task_id).await.1.contains(RESTART_TEXT));
    // And a heartbeat after shutdown renews nothing (it is stopped for good).
    w.a.background.heartbeat_once(&w.pool).await.unwrap();
}

#[tokio::test]
async fn the_heartbeat_task_keeps_a_run_alive_past_its_lease() {
    let _s = SERIAL.lock().await;
    let gate = Arc::new(tokio::sync::Notify::new());
    let w = world(Duration::from_secs(3), Script::Gated(gate.clone(), "REPORT".into())).await;
    let beat = tokio::spawn(run_heartbeat(w.a.background.clone(), w.pool.clone()));
    let b = peer(&w, Duration::from_secs(3));
    // Two and a half leases of passes by a peer: the run is never recovered and never stops itself.
    let until_at = std::time::Instant::now() + Duration::from_millis(7500);
    while std::time::Instant::now() < until_at {
        agent_pass(&b).await;
        assert_eq!(background_row_in(&w.pool).await.status, "running");
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(w.a.background.is_agent_inflight(TaskId(background_row_in(&w.pool).await.task_id.unwrap())));
    gate.notify_one();
    tokio::time::timeout(WAIT, w.a.background.wait_agents_idle()).await.unwrap();
    assert_eq!(background_row_in(&w.pool).await.status, "completed");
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
        assert!(agent_run::finish(&w.pool, run, owner, status, &RunCounts::default(), preview).await.unwrap());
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
    let conv = common::turn_ctx(&w.pool, w.principal, CHAN, name).await.conversation.0;
    let run = Uuid::new_v4();
    let ext = store_task::agent_external_id(run);
    let store_task::CreateOutcome::Created(task) = store_task::create_task(
        &w.pool,
        &store_task::NewTask {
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
        },
    )
    .await
    .unwrap() else {
        panic!("not created")
    };
    let mut row = new_run(w, conv, "background", Some(task.id.0), RunStatus::Running);
    row.id = Some(run);
    row.conversation_ref = name.into();
    agent_run::insert(&w.pool, &row, owner, Duration::from_secs(60)).await.unwrap();
    (run, task.id.0)
}
