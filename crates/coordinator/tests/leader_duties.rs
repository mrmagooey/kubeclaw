//! HA-D7 leader duties (HA R4 task 4): the capability prober, the service reaper, the capability task-ended notice, the warm and volume
//! sweeps, the retention conversation step and the self-erase resume run on the leader only; a follower reports an `ok` pass and does
//! nothing. Each test pairs a `follower()` gate with an `always()` gate over the same database. Also the two-contender election test and
//! the concurrent `ensure_api_channel` test (spec section 8 item 6).
mod common;

use common::*;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::capability::probe::{run_capability_prober, ProbeConfig};
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorConfig, CoordinatorMode};
use kubeclaw_coordinator::jobs::FakeJobRunner;
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::llm::FakeLlm;
use kubeclaw_coordinator::replica::{open_instance_session, Replica, ReplicaTiming};
use kubeclaw_coordinator::retention::{
    run_conversation_pass, run_pass, ConversationOptions, RetentionSettings,
};
use kubeclaw_coordinator::secrets::lifecycle::{spawn_service_reaper_with_interval, LifecycleDeps};
use kubeclaw_coordinator::secrets::writer::FakeSecretWriter;
use kubeclaw_coordinator::singleton::{LockLossAction, LoopTiming};
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::sweep::sweep;
use kubeclaw_coordinator::task::{volume_sweep, warm_sweep};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::conversation::{append_message, claim_or_load, Claimed, ConversationId};
use kubeclaw_store::{registry, task, ANONYMOUS_PRINCIPAL};
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The loop counters are process-global.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn ok_passes(name: &str) -> u64 {
    let mut out = String::new();
    kubeclaw_coordinator::supervise::render(&mut out);
    let prefix = format!("kubeclaw_loop_passes_total{{loop=\"{name}\",result=\"ok\"}} ");
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim().parse().unwrap())
        .unwrap_or(0)
}

async fn until<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < end {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

fn with_gate(mut deps: TurnDeps, gate: LeaderGate) -> TurnDeps {
    deps.background = Arc::new(
        BackgroundJobs::new(BackgroundConfig::default())
            .with_instance_id(Uuid::new_v4())
            .with_singletons(Singletons::new(
                gate,
                CoordinatorMode::Active,
                Arc::new(NoProbe),
            )),
    );
    deps
}

// ---------- the capability prober ----------

#[tokio::test]
async fn a_follower_prober_tick_dials_no_capability_and_reports_ok() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_capability(&pool, "probed", "http://probed.test/mcp", &[]).await;
    let fake = Arc::new(FakeCapability::new(vec![tool("search")], HashMap::new()));
    let cfg = ProbeConfig {
        interval: Duration::from_millis(40),
        jitter: 0.0,
        first_tick_max: Duration::ZERO,
        ..ProbeConfig::default()
    };
    let health = kubeclaw_coordinator::capability::health::CapabilityHealth::new(pool.clone());
    let run = |gate: LeaderGate| {
        let (trigger, shutdown) = Shutdown::channel();
        let task = tokio::spawn(run_capability_prober(
            pool.clone(),
            health.clone(),
            fake.clone(),
            KeyRing::generate("k1"),
            cfg.clone(),
            gate,
            shutdown,
        ));
        (trigger, task)
    };
    let before = ok_passes("capability_prober");
    let (trigger, task) = run(LeaderGate::follower());
    until("the follower's ok passes", || async {
        ok_passes("capability_prober") >= before + 3
    })
    .await;
    trigger.fire();
    task.await.unwrap();
    assert_eq!(fake.calls().len(), 0, "a follower dials nothing");
    let (trigger, task) = run(LeaderGate::always());
    until("the leader's probe", || async { !fake.calls().is_empty() }).await;
    trigger.fire();
    task.await.unwrap();
}

/// A client that records the health snapshot the first time it is asked to list tools (the prober's first dial).
struct SnapshotSpy {
    health: kubeclaw_coordinator::capability::health::CapabilityHealth,
    first: std::sync::Mutex<Option<Option<kubeclaw_coordinator::capability::health::HealthState>>>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::capability::CapabilityClient for SnapshotSpy {
    async fn list_tools(
        &self,
        _endpoint: &str,
        _token: &str,
    ) -> anyhow::Result<Vec<kubeclaw_coordinator::capability::McpTool>> {
        let mut first = self.first.lock().unwrap();
        if first.is_none() {
            *first = Some(self.health.snapshot("probed"));
        }
        Ok(vec![tool("search")])
    }

    async fn call_tool(
        &self,
        _endpoint: &str,
        _token: &str,
        _tool: &str,
        _arguments: serde_json::Value,
        _delegation: Option<&str>,
        _call: &kubeclaw_coordinator::capability::CallContext,
    ) -> anyhow::Result<kubeclaw_coordinator::capability::CallResult> {
        anyhow::bail!("the prober never calls a tool")
    }
}

#[tokio::test]
async fn a_prober_started_as_leader_reloads_health_before_its_first_probe() {
    use kubeclaw_coordinator::capability::health::{CapabilityHealth, Status};
    use kubeclaw_store::capability_health::{self as store_health, HealthRow};
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_capability(&pool, "probed", "http://probed.test/mcp", &[]).await;
    // Loaded at start with no row; then the previous leader writes one.
    let health = CapabilityHealth::load(pool.clone()).await.unwrap();
    store_health::upsert(
        &pool,
        &HealthRow {
            name: "probed".into(),
            status: "degraded".into(),
            consecutive_failures: 2,
            last_ok_at: None,
            last_checked_at: None,
            last_error: Some("timeout".into()),
            seq: 7,
            writer: Some(Uuid::new_v4()),
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    let spy = Arc::new(SnapshotSpy {
        health: health.clone(),
        first: std::sync::Mutex::new(None),
    });
    let cfg = ProbeConfig {
        interval: Duration::from_millis(40),
        jitter: 0.0,
        first_tick_max: Duration::ZERO,
        ..ProbeConfig::default()
    };
    let (trigger, shutdown) = Shutdown::channel();
    let task = tokio::spawn(run_capability_prober(
        pool.clone(),
        health.clone(),
        spy.clone(),
        KeyRing::generate("k1"),
        cfg,
        LeaderGate::always(),
        shutdown,
    ));
    until("the first probe", || async {
        spy.first.lock().unwrap().is_some()
    })
    .await;
    trigger.fire();
    task.await.unwrap();
    let seen = spy.first.lock().unwrap().clone().unwrap();
    let seen = seen.expect("the first probe saw the row the other writer wrote");
    assert_eq!(
        (seen.status, seen.consecutive_failures),
        (Status::Degraded, 2)
    );
}

#[tokio::test]
async fn a_promoted_prober_reloads_health_rows_another_writer_wrote_before_its_first_probe() {
    use kubeclaw_coordinator::capability::health::{CapabilityHealth, Status};
    use kubeclaw_store::capability_health::{self as store_health, HealthRow};
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    seed_capability(&pool, "probed", "http://probed.test/mcp", &[]).await;
    let replica = replica(&pool, &url).await;
    let gate = replica.gate();
    assert!(!gate.is_leader());
    let health = CapabilityHealth::load(pool.clone()).await.unwrap();
    let spy = Arc::new(SnapshotSpy {
        health: health.clone(),
        first: std::sync::Mutex::new(None),
    });
    let cfg = ProbeConfig {
        interval: Duration::from_millis(40),
        jitter: 0.0,
        first_tick_max: Duration::ZERO,
        ..ProbeConfig::default()
    };
    let (trigger, shutdown) = Shutdown::channel();
    let task = tokio::spawn(run_capability_prober(
        pool.clone(),
        health.clone(),
        spy.clone(),
        KeyRing::generate("k1"),
        cfg,
        gate.clone(),
        shutdown.clone(),
    ));
    // A follower tick passes and dials nothing; the old leader writes a row meanwhile.
    let before = ok_passes("capability_prober");
    until("a follower tick", || async {
        ok_passes("capability_prober") > before
    })
    .await;
    store_health::upsert(
        &pool,
        &HealthRow {
            name: "probed".into(),
            status: "unreachable".into(),
            consecutive_failures: 5,
            last_ok_at: None,
            last_checked_at: None,
            last_error: Some("timeout".into()),
            seq: 7,
            writer: Some(Uuid::new_v4()),
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    assert!(
        spy.first.lock().unwrap().is_none(),
        "a follower dials nothing"
    );
    let loss: LockLossAction = Arc::new(|| {});
    let handles = replica.spawn_leader_loops_with(shutdown, loss, fast());
    until("the first leader probe", || async {
        spy.first.lock().unwrap().is_some()
    })
    .await;
    let seen = spy.first.lock().unwrap().clone().unwrap();
    let seen = seen.expect("the first leader probe saw the other writer's row");
    assert_eq!(
        (seen.status, seen.consecutive_failures),
        (Status::Unreachable, 5)
    );
    trigger.fire();
    task.await.unwrap();
    replica.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

// ---------- the service reaper ----------

#[tokio::test]
async fn a_follower_service_reaper_pass_deletes_nothing() {
    let _s = SERIAL.lock().await;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id = Uuid::new_v4();
    seed_service(
        &pool,
        &SeedService {
            id,
            name: "crm",
            owner: None,
            scope: "per_user",
            status: "deleting",
            shared_secret: None,
        },
    )
    .await;
    let deps = LifecycleDeps {
        pool: pool.clone(),
        writer: Arc::new(FakeSecretWriter::new()),
    };
    let exists = || async {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM service WHERE id = $1)")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = ok_passes("service_reaper");
    let follower = spawn_service_reaper_with_interval(
        deps.clone(),
        LeaderGate::follower(),
        Duration::from_millis(30),
    );
    until("the follower's ok passes", || async {
        ok_passes("service_reaper") >= before + 3
    })
    .await;
    follower.abort();
    assert!(exists().await, "a follower's pass deletes nothing");
    let leader =
        spawn_service_reaper_with_interval(deps, LeaderGate::always(), Duration::from_millis(30));
    until("the leader's reap", || async { !exists().await }).await;
    leader.abort();
}

// ---------- the capability task-ended notice ----------

#[tokio::test]
async fn a_follower_sends_no_capability_task_ended_notice() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let base = |gate| {
        with_gate(
            rich_deps(
                pool.clone(),
                Arc::new(FakeLlm::scripted(vec![])),
                cap.clone(),
                Arc::new(RecordingSink::default()),
            ),
            gate,
        )
    };
    let row = create_task_row(
        &pool,
        t.principal,
        "chan-1",
        "c1",
        "echo",
        "born",
        Some("quota"),
    )
    .await;
    let notified = || async {
        task::get_task(&pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .cap_notified_at
            .is_some()
    };
    assert!(!notified().await);
    let follower = base(LeaderGate::follower());
    assert_eq!(sweep(&follower).await.unwrap().notified, 0);
    assert!(
        !notified().await,
        "the follower leaves cap_notified_at NULL"
    );
    assert!(cap.task_notices().is_empty(), "and calls no capability");
    let leader = base(LeaderGate::always());
    assert_eq!(sweep(&leader).await.unwrap().notified, 1);
    assert!(notified().await);
    assert_eq!(cap.task_notices().len(), 1);
}

#[tokio::test]
async fn a_follower_neither_notifies_nor_expires() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let cap = Arc::new(FakeCapability::new(vec![], HashMap::new()));
    let base = |gate| {
        with_gate(
            rich_deps(
                pool.clone(),
                Arc::new(FakeLlm::scripted(vec![])),
                cap.clone(),
                Arc::new(RecordingSink::default()),
            ),
            gate,
        )
    };
    let row = create_task_row(
        &pool,
        t.principal,
        "chan-1",
        "c1",
        "echo",
        "old",
        Some("quota"),
    )
    .await;
    sqlx::query("UPDATE task SET ended_at = now() - interval '25 hours' WHERE id = $1")
        .bind(row.id.0)
        .execute(&pool)
        .await
        .unwrap();
    let closed = || async {
        task::get_task(&pool, row.id)
            .await
            .unwrap()
            .unwrap()
            .cap_notified_at
            .is_some()
    };
    sweep(&base(LeaderGate::follower())).await.unwrap();
    assert!(!closed().await, "a follower does not expire");
    assert!(cap.task_notices().is_empty());
    sweep(&base(LeaderGate::always())).await.unwrap();
    assert!(closed().await, "the leader expires it");
    assert!(cap.task_notices().is_empty(), "without a call");
}

// ---------- the warm and volume sweeps ----------

#[tokio::test]
async fn a_follower_runs_no_warm_or_volume_sweep_and_keeps_its_timer() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let hour = Duration::from_secs(3600);
    let mk = |gate| {
        let mut d = with_gate(test_deps(pool.clone()), gate);
        d.jobs = Arc::new(FakeJobRunner::new(Default::default()));
        Arc::new(d)
    };
    let follower = mk(LeaderGate::follower());
    warm_sweep::tick(&follower).await;
    volume_sweep::tick(&follower).await;
    assert!(
        follower.background.warm_sweep_due(hour),
        "the follower did not consume the warm timer"
    );
    assert!(
        follower.background.volume_sweep_due(hour),
        "nor the volume timer"
    );
    let leader = mk(LeaderGate::always());
    warm_sweep::tick(&leader).await;
    volume_sweep::tick(&leader).await;
    assert!(
        !leader.background.warm_sweep_due(hour),
        "the leader's tick consumed the warm timer"
    );
    assert!(
        !leader.background.volume_sweep_due(hour),
        "and the volume timer"
    );
}

// ---------- retention ----------

async fn old_conversation(pool: &PgPool, conversation_ref: &str) -> Uuid {
    let Claimed::Owned(row) =
        claim_or_load(pool, "c1", conversation_ref, ANONYMOUS_PRINCIPAL, false)
            .await
            .unwrap()
    else {
        panic!("owned")
    };
    let id = row.id.0;
    append_message(
        pool,
        ConversationId(id),
        "user",
        &json!([{"type": "text", "text": "hello"}]),
        None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE conversation SET created_at = now() - interval '61 days' WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE message SET created_at = now() - interval '60 days' WHERE conversation_id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn retention_conversation_step_skips_on_a_follower_and_store_classes_still_run() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1").await;
    let conv = old_conversation(&pool, "room").await;
    let user = insert_user(&pool, "alice").await.0;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES ($1, 'invoke', 'tool:x', 'allow', 'r', now() - interval '60 days')")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let exists = || async {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS (SELECT 1 FROM conversation WHERE id = $1)")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let follower = Arc::new(with_gate(test_deps(pool.clone()), LeaderGate::follower()));
    let r = run_conversation_pass(&follower, 30, ConversationOptions::PRODUCTION, &|| false).await;
    assert_eq!((r.examined, r.erased), (0, 0), "{r:?}");
    assert!(exists().await);
    // The store classes are idempotent batch deletes: they need no gate.
    let settings = RetentionSettings {
        audit_days: 30,
        outbox_days: 0,
        task_result_days: 0,
        agent_run_days: 0,
        turn_days: 0,
        usage_days: 0,
        usage_daily_days: 0,
        conversation_days: 30,
        egress_event_days: 0,
    };
    let report = run_pass(&pool, &settings).await;
    assert!(report.total_deleted() >= 1, "{report:?}");
    let leader = Arc::new(with_gate(test_deps(pool.clone()), LeaderGate::always()));
    let r = run_conversation_pass(&leader, 30, ConversationOptions::PRODUCTION, &|| false).await;
    assert_eq!(r.erased, 1, "{r:?}");
    assert!(!exists().await);
}

// ---------- self-erase resume ----------

#[tokio::test]
async fn self_erase_resume_runs_at_start_when_leader_and_at_each_later_promotion() {
    use kubeclaw_coordinator::self_erase::run_each_leadership;
    let runs = Arc::new(AtomicUsize::new(0));
    let counted = |runs: &Arc<AtomicUsize>| {
        let runs = runs.clone();
        move || {
            let runs = runs.clone();
            async move {
                runs.fetch_add(1, Ordering::SeqCst);
            }
        }
    };
    // A follower runs nothing at start; each promotion runs it once.
    let gate = LeaderGate::follower();
    let (trigger, stop) = Shutdown::channel();
    let task = tokio::spawn(run_each_leadership(gate.clone(), stop, counted(&runs)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 0);
    gate.promote();
    until("the first promotion's run", || async {
        runs.load(Ordering::SeqCst) == 1
    })
    .await;
    gate.promote();
    until("the second promotion's run", || async {
        runs.load(Ordering::SeqCst) == 2
    })
    .await;
    trigger.fire();
    task.await.unwrap();
    // Already leader at the call: one run at start, and a later promotion runs it again.
    let runs = Arc::new(AtomicUsize::new(0));
    let gate = LeaderGate::follower();
    gate.promote();
    let (trigger, stop) = Shutdown::channel();
    let task = tokio::spawn(run_each_leadership(gate.clone(), stop, counted(&runs)));
    until("the start run", || async {
        runs.load(Ordering::SeqCst) == 1
    })
    .await;
    gate.promote();
    until("the later promotion's run", || async {
        runs.load(Ordering::SeqCst) == 2
    })
    .await;
    trigger.fire();
    task.await.unwrap();
    // Single mode: once, never again.
    let runs = Arc::new(AtomicUsize::new(0));
    let (trigger, stop) = Shutdown::channel();
    let task = tokio::spawn(run_each_leadership(
        LeaderGate::always(),
        stop,
        counted(&runs),
    ));
    until("the single run", || async {
        runs.load(Ordering::SeqCst) == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    trigger.fire();
    task.await.unwrap();
}

// ---------- two real contenders ----------

fn config(url: &str) -> CoordinatorConfig {
    let url = url.to_string();
    CoordinatorConfig::from_lookup(&move |k| match k {
        "KUBECLAW_DATABASE_URL" => Some(url.clone().into()),
        "KUBECLAW_NAMESPACE" => Some("kubeclaw".into()),
        "KUBECLAW_KEYRING_PATH" => Some("/nonexistent/keyring".into()),
        "KUBECLAW_RESTRICTED_DNS_IP" => Some("10.0.0.1".into()),
        "KUBECLAW_WORKSPACE_INIT_IMAGE" => Some("img".into()),
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:1/anthropic".into()),
        "KUBECLAW_CATALOG_PATH" => Some("/nonexistent/catalog".into()),
        "KUBECLAW_COORDINATOR_LEADER_POLL_MS" => Some("500".into()),
        _ => None,
    })
    .unwrap()
}

async fn replica(pool: &PgPool, url: &str) -> Replica {
    let id = Uuid::new_v4();
    let s = open_instance_session(url, id)
        .await
        .unwrap()
        .open_leader(url)
        .await
        .unwrap();
    let held = s.take().await.unwrap();
    Replica::register(pool, held, &config(url), CoordinatorMode::Active)
        .await
        .unwrap()
}

fn fast() -> ReplicaTiming {
    ReplicaTiming {
        heartbeat_every: Duration::from_millis(100),
        lock_ping: LoopTiming {
            ping_every: Duration::from_millis(100),
            ping_timeout: Duration::from_millis(500),
        },
    }
}

async fn leader_pid(url: &str) -> Option<i32> {
    let mut c = PgConnection::connect(url).await.unwrap();
    let key = kubeclaw_store::singleton::lock_key(&mut c).await.unwrap();
    sqlx::query_scalar(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND classid = (($1::bigint >> 32) & 4294967295)::bigint::oid AND objid = ($1::bigint & 4294967295)::bigint::oid",
    )
    .bind(key)
    .fetch_optional(&mut c)
    .await
    .unwrap()
}

/// Runs `gate.pass` over a counting duty `n` times.
async fn contend(
    gate: &LeaderGate,
    h: &kubeclaw_coordinator::supervise::LoopHandle,
    n: usize,
) -> usize {
    let ran = AtomicUsize::new(0);
    for _ in 0..n {
        gate.pass(h, || async {
            ran.fetch_add(1, Ordering::SeqCst);
            kubeclaw_coordinator::supervise::PassResult::Ok
        })
        .await;
    }
    ran.load(Ordering::SeqCst)
}

#[tokio::test]
async fn two_contending_gates_run_a_duty_on_exactly_one() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let (a, b) = (replica(&pool, &url).await, replica(&pool, &url).await);
    let (trigger, shutdown) = Shutdown::channel();
    let loss: LockLossAction = Arc::new(|| {});
    let mut handles = a.spawn_leader_loops_with(shutdown.clone(), loss.clone(), fast());
    handles.extend(b.spawn_leader_loops_with(shutdown, loss, fast()));
    let (ga, gb) = (a.gate(), b.gate());
    until("a leader", || async { ga.is_leader() || gb.is_leader() }).await;
    let (ha, hb) = (
        kubeclaw_coordinator::supervise::register("leader_duties_a"),
        kubeclaw_coordinator::supervise::register("leader_duties_b"),
    );
    let (ra, rb) = (contend(&ga, &ha, 10).await, contend(&gb, &hb, 10).await);
    assert!(
        (ra, rb) == (10, 0) || (ra, rb) == (0, 10),
        "exactly one replica runs the duty: {ra} and {rb}"
    );
    let (winner, other) = if ra == 10 { (&ga, &gb) } else { (&gb, &ga) };
    let (hw, ho) = if ra == 10 { (&ha, &hb) } else { (&hb, &ha) };
    let pid = leader_pid(&url).await.unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    // The old leader's pass now verifies false and runs nothing; the other gate takes over and runs it.
    assert_eq!(contend(winner, hw, 1).await, 0);
    let end = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        if contend(other, ho, 1).await > 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < end,
            "the other gate never took over"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    trigger.fire();
    a.stop(&pool).await;
    b.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retention_pass_stops_erasing_when_leadership_is_lost_between_batches() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    insert_channel(&pool, "c1").await;
    let mut convs = vec![];
    for i in 0..3 {
        convs.push(old_conversation(&pool, &format!("room{i}")).await);
    }
    let a = replica(&pool, &url).await;
    let (trigger, shutdown) = Shutdown::channel();
    let loss: LockLossAction = Arc::new(|| {});
    let handles = a.spawn_leader_loops_with(shutdown, loss, fast());
    let gate = a.gate();
    until("leadership", || async { gate.is_leader() }).await;
    let deps = Arc::new(with_gate(test_deps(pool.clone()), gate.clone()));
    // One conversation per batch. The first stop check (inside batch one) kills the leader session: batch one still finishes (it
    // verified before the kill), the verify before batch two fails and the pass ends.
    let calls = AtomicUsize::new(0);
    let kill_url = url.clone();
    let kill = || {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(async {
                    let pid = leader_pid(&kill_url).await.unwrap();
                    let mut c = PgConnection::connect(&kill_url).await.unwrap();
                    sqlx::query("SELECT pg_terminate_backend($1)")
                        .bind(pid)
                        .execute(&mut c)
                        .await
                        .unwrap();
                })
            });
        }
        false
    };
    let opts = kubeclaw_coordinator::retention::ConversationOptions {
        batch: 1,
        max_batches: 5,
    };
    let r = run_conversation_pass(&deps, 30, opts, &kill).await;
    assert_eq!(
        (r.examined, r.erased),
        (1, 1),
        "only the first batch ran: {r:?}"
    );
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE id = ANY($1)")
        .bind(&convs)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(left, 2, "the demoted replica erased nothing more");
    trigger.fire();
    a.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

// ---------- ensure_api_channel (spec section 8 item 6) ----------

#[tokio::test]
async fn the_api_anchor_rows_are_created_idempotently_by_two_concurrent_starters() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (x, y) = tokio::join!(
        registry::ensure_api_channel(&pool),
        registry::ensure_api_channel(&pool)
    );
    let (x, y) = (x.expect("first starter"), y.expect("second starter"));
    assert_eq!(
        u8::from(x.instance_created) + u8::from(y.instance_created),
        1,
        "exactly one starter creates the instance: {x:?} {y:?}"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE id = 'kubeclaw-api'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 1);
    let manifests: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_manifest WHERE type = 'api'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(manifests, 1);
}
