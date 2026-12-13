//! Startup order and the early health listener (HA-D4, HA-D26): `open_database` in both modes. Every test runs on its own database;
//! the tests share process-global state (the singleton gauge, the pooler-check hook), so they take `SERIAL`.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::atomic::Ordering;
use std::time::Duration;

use chrono::Utc;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::config::CoordinatorMode;
use kubeclaw_coordinator::replica::{
    open_instance_session, Replica, StartupRefused, FORCE_POOLER_CHECK_ERROR,
    FORCE_POOLER_CHECK_FAILURE,
};
use kubeclaw_coordinator::server::{open_database, Database, Opened};
use kubeclaw_coordinator::singleton::{held, lock_key};
use kubeclaw_coordinator::CoordinatorConfig;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::coordinator_instance as ci;
use kubeclaw_store::singleton::{instance_lock_name, lock_key_for, lock_takeable};
use serde_json::json;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
const WAIT: Duration = Duration::from_secs(30);

/// Takes `SERIAL`. Each test's runtime ends the loops its `open_database` started (readiness checker, samplers); the process-global loop
/// registry would report them as crashed and turn `/healthz` 503 for the tests that follow, unless the process is marked shutting down
/// BEFORE any of them ends: so every test marks it first, ahead of the lock.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    kubeclaw_coordinator::supervise::mark_shutting_down();
    SERIAL.lock().await
}

/// A loopback address that was free a moment ago.
fn free_addr() -> std::net::SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap()
}

fn config(url: &str, mode: CoordinatorMode) -> CoordinatorConfig {
    let mut cfg = server_world::config();
    cfg.database_url = url.to_string();
    cfg.mode = mode;
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg
}

async fn opened(cfg: &CoordinatorConfig, shutdown: Shutdown) -> anyhow::Result<Database> {
    match tokio::time::timeout(WAIT, open_database(cfg, shutdown))
        .await
        .expect("open_database finished")?
    {
        Opened::Ready(db) => Ok(*db),
        Opened::Shutdown => panic!("unexpected shutdown"),
    }
}

async fn instance_lock_is_held(url: &str, id: Uuid) -> bool {
    let mut probe = PgConnection::connect(url).await.unwrap();
    let key = lock_key_for(&mut probe, &instance_lock_name(id))
        .await
        .unwrap();
    !lock_takeable(&mut probe, key).await.unwrap()
}

async fn pending_approval(pool: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    ar::insert(
        pool,
        &NewApproval {
            id,
            principal: Uuid::new_v4(),
            turn_id: "turn-1".into(),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "registry"}),
            reasons: json!([{"kind": "approval_tools"}]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            rationale: None,
            expires_at: Utc::now() + chrono::Duration::minutes(2),
            required_resources: None,
            channel_code_hash: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    id
}

async fn approval_state(pool: &PgPool, id: Uuid) -> String {
    sqlx::query_scalar("SELECT state FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn http(addr: std::net::SocketAddr, path: &str) -> Option<(u16, String)> {
    let r = reqwest::get(format!("http://{addr}{path}")).await.ok()?;
    Some((r.status().as_u16(), r.text().await.ok()?))
}

#[tokio::test]
async fn open_database_in_single_mode_registers_a_row_and_serves_health_before_migrations_end() {
    let _s = serial().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut cfg = config(&url, CoordinatorMode::Single);
    // The address must be known before `open_database` returns, so a free port is picked up front.
    cfg.blob_bind = free_addr();
    let early = cfg.blob_bind;
    // Migrations block on `_sqlx_migrations` until this transaction ends.
    let mut blocker = PgConnection::connect(&url).await.unwrap();
    sqlx::query("BEGIN").execute(&mut blocker).await.unwrap();
    sqlx::query("LOCK TABLE _sqlx_migrations IN ACCESS EXCLUSIVE MODE")
        .execute(&mut blocker)
        .await
        .unwrap();

    // The trigger stays alive: the early listener ends on the shutdown signal (a dropped trigger counts as one).
    let (_trigger, shutdown) = Shutdown::channel();
    let c2 = cfg.clone();
    let opening = tokio::spawn(async move { opened(&c2, shutdown).await });
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        if let Some((200, _)) = http(early, "/healthz").await {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the early listener never answered /healthz"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (status, body) = http(early, "/readyz").await.unwrap();
    assert_eq!(status, 503);
    assert!(body.starts_with("starting"), "{body}");
    assert!(body.contains("migrating"), "{body}");
    assert_eq!(http(early, "/v1/anything").await.unwrap().0, 503);
    assert!(
        !opening.is_finished(),
        "open_database waits for the migrations"
    );

    sqlx::query("COMMIT").execute(&mut blocker).await.unwrap();
    let db = tokio::time::timeout(WAIT, opening)
        .await
        .expect("finished after the lock ended")
        .unwrap()
        .unwrap();
    let replica = db.replica.as_ref().expect("a replica");
    let rows = ci::list(&db.pool).await.unwrap();
    let row = rows.iter().find(|r| r.id == replica.id()).expect("the row");
    assert_eq!(row.mode, "single");
    assert!(row.ready_since.is_none(), "ready only once serve runs");
    assert!(
        db.singleton.is_some() && held(),
        "the singleton lock is held"
    );
    assert!(
        instance_lock_is_held(&url, replica.id()).await,
        "the instance lock is held"
    );
    assert_eq!(db.early_health.as_ref().map(|e| e.addr()), Some(early));
    // After the migrations the phase is `starting` until `serve` marks the coordinator started.
    assert_eq!(
        http(early, "/readyz").await.unwrap(),
        (503, "starting: starting".to_string())
    );

    db.replica.unwrap().stop(&db.pool).await;
    db.singleton.unwrap().release().await;
}

#[tokio::test]
async fn open_database_in_active_mode_takes_the_instance_lock_first_and_sweeps_nothing() {
    let _s = serial().await;
    // Control: single mode sweeps nothing either (HA R3: recovery cancels the approvals of dead owners' turns, not `open_database`).
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let swept = pending_approval(&pool).await;
    let (_t1, s1) = Shutdown::channel();
    let db = opened(&config(&url, CoordinatorMode::Single), s1)
        .await
        .unwrap();
    assert_eq!(
        approval_state(&pool, swept).await,
        "pending",
        "single mode sweeps nothing at open"
    );
    db.replica.unwrap().stop(&db.pool).await;
    db.singleton.unwrap().release().await;

    // Active: a live peer owns a pending approval; the starting replica touches nothing of it.
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    let cfg = config(&url, CoordinatorMode::Active);
    let peer_held = open_instance_session(&url, Uuid::new_v4())
        .await
        .unwrap()
        .take()
        .await
        .unwrap();
    let peer = Replica::register(&pool, peer_held, &cfg, CoordinatorMode::Single)
        .await
        .unwrap();
    let theirs = pending_approval(&pool).await;
    let (_t2, s2) = Shutdown::channel();
    let db = opened(&cfg, s2).await.unwrap();
    assert_eq!(
        approval_state(&pool, theirs).await,
        "pending",
        "active mode sweeps nothing"
    );
    let replica = db.replica.as_ref().expect("a replica");
    assert_eq!(replica.mode(), CoordinatorMode::Active);
    assert!(
        db.singleton.is_none(),
        "active mode takes no singleton lock"
    );
    assert!(!held());
    assert!(instance_lock_is_held(&url, replica.id()).await);
    let rows = ci::list(&pool).await.unwrap();
    assert_eq!(
        rows.iter().find(|r| r.id == replica.id()).unwrap().mode,
        "active"
    );
    assert!(
        rows.iter()
            .any(|r| r.id == peer.id() && r.stopped_at.is_none()),
        "the peer row is untouched"
    );
    // The peer's singleton key was never contended.
    let mut probe = PgConnection::connect(&url).await.unwrap();
    let key = lock_key(&mut probe).await.unwrap();
    assert!(
        lock_takeable(&mut probe, key).await.unwrap(),
        "nobody holds the singleton lock in active mode"
    );
    db.replica.unwrap().stop(&db.pool).await;
    peer.stop(&pool).await;
}

struct ForcedPoolerFailure;

impl ForcedPoolerFailure {
    fn set() -> Self {
        FORCE_POOLER_CHECK_FAILURE.store(true, Ordering::SeqCst);
        ForcedPoolerFailure
    }
}

impl Drop for ForcedPoolerFailure {
    fn drop(&mut self) {
        FORCE_POOLER_CHECK_FAILURE.store(false, Ordering::SeqCst);
    }
}

struct ForcedPoolerError;

impl ForcedPoolerError {
    fn set() -> Self {
        FORCE_POOLER_CHECK_ERROR.store(true, Ordering::SeqCst);
        ForcedPoolerError
    }
}

impl Drop for ForcedPoolerError {
    fn drop(&mut self) {
        FORCE_POOLER_CHECK_ERROR.store(false, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn an_erroring_pooler_check_warns_in_single_mode_and_refuses_in_active_mode() {
    let _s = serial().await;
    let _forced = ForcedPoolerError::set();
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let err = match open_database(
        &config(&url, CoordinatorMode::Active),
        Shutdown::channel().1,
    )
    .await
    {
        Ok(_) => panic!("active mode must refuse"),
        Err(e) => e,
    };
    assert!(format!("{err:#}").contains("forced pooler"), "{err:#}");
    assert_eq!(
        err.downcast_ref::<StartupRefused>().map(|r| r.code),
        Some(70),
        "{err:#}"
    );
    let (_t, s) = Shutdown::channel();
    let db = opened(&config(&url, CoordinatorMode::Single), s)
        .await
        .expect("single mode only warns when the check errors");
    db.replica.unwrap().stop(&db.pool).await;
    db.singleton.unwrap().release().await;
}

#[tokio::test]
async fn a_failed_pooler_check_in_active_mode_is_an_error_naming_the_requirement_and_a_warning_in_single_mode(
) {
    let _s = serial().await;
    let _forced = ForcedPoolerFailure::set();
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;

    let err = match open_database(
        &config(&url, CoordinatorMode::Active),
        Shutdown::channel().1,
    )
    .await
    {
        Ok(_) => panic!("active mode must refuse"),
        Err(e) => e,
    };
    let text = format!("{err:#}");
    assert!(text.contains("session-mode"), "{text}");
    assert_eq!(
        err.downcast_ref::<StartupRefused>().map(|r| r.code),
        Some(70),
        "{text}"
    );
    let pool = PgPool::connect(&url).await.unwrap();
    assert!(
        ci::list(&pool).await.unwrap().is_empty(),
        "no row was written"
    );

    let (_t3, s3) = Shutdown::channel();
    let db = opened(&config(&url, CoordinatorMode::Single), s3)
        .await
        .expect("single mode only warns");
    db.replica.unwrap().stop(&db.pool).await;
    db.singleton.unwrap().release().await;
}

#[tokio::test]
async fn a_failure_after_register_marks_the_row_stopped_and_frees_the_locks() {
    use kubeclaw_broker::{Catalog, KeyRing};
    use kubeclaw_coordinator::server::{build_wiring, Base, Externals};
    let _s = serial().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (_t, shutdown) = Shutdown::channel();
    let cfg = config(&url, CoordinatorMode::Single);
    let db = opened(&cfg, shutdown).await.unwrap();
    let id = db.replica.as_ref().unwrap().id();
    // An undefined voice upstream fails `build_wiring` long after the row was written.
    std::env::set_var("KUBECLAW_STT_UPSTREAM", "nope");
    let built = build_wiring(
        Base {
            params: server_world::params(cfg),
            pool: db.pool.clone(),
            readiness: db.readiness.clone(),
            singleton: db.singleton,
            replica: db.replica,
            early_health: db.early_health,
            catalog: Catalog::default(),
            keyring: KeyRing::generate("k1"),
            egress_profiles: std::sync::Arc::new(
                kubeclaw_coordinator::egress::EgressProfiles::default(),
            ),
        },
        Externals {
            jobs: std::sync::Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(
                std::collections::HashMap::new(),
            )),
            token_reviewer:
                kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer::trusting(),
            llm: std::sync::Arc::new(kubeclaw_coordinator::FakeLlm::scripted(vec![])),
        },
    )
    .await;
    std::env::remove_var("KUBECLAW_STT_UPSTREAM");
    let err = built.err().expect("build_wiring fails");
    assert!(
        format!("{err:#}").contains("KUBECLAW_STT_UPSTREAM"),
        "{err:#}"
    );
    let (ready, stopped): (Option<chrono::DateTime<Utc>>, Option<chrono::DateTime<Utc>>) =
        sqlx::query_as("SELECT ready_since, stopped_at FROM coordinator_instance WHERE id = $1")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();
    assert!(ready.is_none() && stopped.is_some(), "the row is stopped");
    assert!(
        !instance_lock_is_held(&url, id).await,
        "the instance lock is released"
    );
}
