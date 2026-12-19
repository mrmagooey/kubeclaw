//! The release gate and the mode gate, against the REAL binary (HA R11, HA-D6). Peers are fake `coordinator_instance` rows the test keeps
//! alive with a heartbeat task. Every wait polls with a deadline; nothing sleeps as synchronisation. The gate retries every 5 s, so a
//! release takes up to one retry after the peer stops.

mod common;

use std::time::{Duration, Instant};

use common::binary::{http_get, Coordinator};
use kubeclaw_coordinator::server::release_gate::{
    ACTIVE_RUNNING_PHASE, FULL_STOP_PHASE, GATE_READ_RETRY, MODE_SWITCH_PHASE,
};
use kubeclaw_store::coordinator_instance::{self as ci, NewInstance};
use sqlx::PgPool;
use uuid::Uuid;

const START: Duration = Duration::from_secs(90);

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn until<T, F, Fut>(timeout: Duration, what: &str, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f().await {
            return v;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A fake peer row kept alive by a heartbeat task until [`Peer::stop`] (or drop).
struct Peer {
    id: Uuid,
    beat: tokio::task::JoinHandle<()>,
}

impl Peer {
    async fn start(pool: &PgPool, schema: i32, mode: &str) -> Peer {
        let id = Uuid::new_v4();
        ci::register(
            pool,
            &NewInstance {
                id,
                pod_name: "fake-peer".into(),
                pod_ip: "127.0.0.1".into(),
                gateway_port: 1,
                admin_port: 2,
                grpc_port: 3,
                tls: false,
                binary_version: "0.0.0".into(),
                schema_version: schema,
                mode: mode.into(),
            },
        )
        .await
        .unwrap();
        let p = pool.clone();
        let beat = tokio::spawn(async move {
            loop {
                let _ = ci::heartbeat(&p, id).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        Peer { id, beat }
    }

    /// Stops the heartbeat and marks the row stopped.
    async fn stop(self, pool: &PgPool) {
        self.beat.abort();
        ci::mark_stopped(pool, self.id).await.unwrap();
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.beat.abort();
    }
}

/// An empty database migrated through `max`.
async fn db_through(max: i64) -> (String, PgPool, kubeclaw_test_support::Guard) {
    let (url, g) = kubeclaw_test_support::empty_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    kubeclaw_store::run_migrations_through(&pool, max)
        .await
        .unwrap();
    (url, pool, g)
}

async fn applied(pool: &PgPool, version: i64) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version = $1 AND success)",
    )
    .bind(version)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Polls until `/readyz` is 503 with exactly `phase` in the body; the process must still be running.
async fn waiting_with(c: &mut Coordinator, phase: &str) {
    let blob = c.blob.clone();
    let want = format!("starting: {phase}");
    until(START, &format!("readyz 503 `{phase}`"), || {
        if let Some(st) = c.exited() {
            panic!("exited while it should wait: {st}\n{}", c.log());
        }
        std::future::ready(
            matches!(http_get(&blob, "/readyz"), Some((503, b)) if b == want).then_some(()),
        )
    })
    .await;
}

async fn live_rows(pool: &PgPool) -> usize {
    ci::list_alive(pool).await.unwrap().len()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_release_with_a_migration_waits_not_ready_while_an_older_peer_is_alive_then_migrates_when_it_stops(
) {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db_through(118).await;
    let peer = Peer::start(&pool, 118, "active").await;
    let mut c = Coordinator::launch_active(&url);
    waiting_with(&mut c, FULL_STOP_PHASE).await;
    assert_eq!(live_rows(&pool).await, 1, "the waiting binary has no row");
    assert!(!applied(&pool, 119).await, "119 applied while waiting");
    assert!(!c.grpc_accepts(), "gRPC listened while waiting");
    peer.stop(&pool).await;
    c.wait_ready(START);
    assert!(applied(&pool, 119).await);
    assert_eq!(live_rows(&pool).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_error_while_waiting_is_retried_and_the_wait_goes_on() {
    // HA R11 fix wave M3: a waiting replica that cannot read the replicas once logs it and reads again at the next retry.
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db_through(118).await;
    let peer = Peer::start(&pool, 118, "active").await;
    let mut c = Coordinator::launch_active(&url);
    waiting_with(&mut c, FULL_STOP_PHASE).await;
    // The gate's peer read names `mode`: without the column it fails, as a transient database error would.
    sqlx::query("ALTER TABLE coordinator_instance RENAME COLUMN mode TO mode_away")
        .execute(&pool)
        .await
        .unwrap();
    until(START, "the gate logs the failed read", || {
        if let Some(st) = c.exited() {
            panic!("exited on a read error while waiting: {st}\n{}", c.log());
        }
        std::future::ready(c.log().contains(GATE_READ_RETRY).then_some(()))
    })
    .await;
    sqlx::query("ALTER TABLE coordinator_instance RENAME COLUMN mode_away TO mode")
        .execute(&pool)
        .await
        .unwrap();
    waiting_with(&mut c, FULL_STOP_PHASE).await;
    assert!(!applied(&pool, 119).await, "119 applied while waiting");
    peer.stop(&pool).await;
    c.wait_ready(START);
    assert!(applied(&pool, 119).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_draining_older_peer_still_holds_the_gate_until_it_stops() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db_through(118).await;
    let peer = Peer::start(&pool, 118, "active").await;
    ci::begin_drain(&pool, peer.id).await.unwrap();
    let mut c = Coordinator::launch_active(&url);
    waiting_with(&mut c, FULL_STOP_PHASE).await;
    assert!(!applied(&pool, 119).await);
    peer.stop(&pool).await;
    c.wait_ready(START);
    assert!(applied(&pool, 119).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stale_or_stopped_peer_does_not_hold_the_gate() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db_through(118).await;
    let stale = Peer::start(&pool, 118, "active").await;
    stale.beat.abort();
    sqlx::query(
        "UPDATE coordinator_instance SET last_seen_at = now() - interval '2 minutes' WHERE id = $1",
    )
    .bind(stale.id)
    .execute(&pool)
    .await
    .unwrap();
    let stopped = Peer::start(&pool, 118, "active").await;
    stopped.stop(&pool).await;
    let single = Peer::start(&pool, 118, "single").await;
    single.stop(&pool).await;
    let mut c = Coordinator::launch_active(&url);
    c.wait_ready(START);
    assert!(applied(&pool, 119).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_migration_free_start_does_not_wait_for_older_peers() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let _older = Peer::start(&pool, 118, "active").await;
    let mut c = Coordinator::launch_active(&url);
    c.wait_ready(START);
    assert_eq!(live_rows(&pool).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_empty_database_and_one_migrated_through_109_migrate_without_waiting() {
    let _s = SERIAL.lock().await;
    {
        let (url, g) = kubeclaw_test_support::empty_db_url().await;
        let mut c = Coordinator::launch_active(&url);
        c.wait_ready(START);
        let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
        assert!(applied(&pool, 119).await);
    }
    let (url, pool, _g) = db_through(109).await;
    let mut c = Coordinator::launch_active(&url);
    c.wait_ready(START);
    assert!(applied(&pool, 119).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_active_replica_waits_while_a_single_mode_replica_is_alive() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let peer = Peer::start(&pool, 119, "single").await;
    let mut c = Coordinator::launch_active(&url);
    waiting_with(&mut c, MODE_SWITCH_PHASE).await;
    assert_eq!(live_rows(&pool).await, 1, "the waiting binary has no row");
    peer.stop(&pool).await;
    c.wait_ready(START);
    assert_eq!(live_rows(&pool).await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_replica_started_after_an_active_leader_blocks_on_the_singleton_lock() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let mut active = Coordinator::launch_active(&url);
    active.wait_ready(START);
    let mut single = Coordinator::launch(&url, &[]);
    until(START, "the single replica names the lock wait", || {
        if let Some(st) = single.exited() {
            panic!("single exited: {st}\n{}", single.log());
        }
        std::future::ready(
            single
                .log()
                .contains("holds the singleton lock; waiting")
                .then_some(()),
        )
    })
    .await;
    assert_eq!(
        live_rows(&pool).await,
        1,
        "only the active replica has a row"
    );
    assert!(!matches!(http_get(&single.blob, "/readyz"), Some((200, _))));
    assert!(single.exited().is_none());
    assert!(active.exited().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_replica_waits_while_an_active_replica_is_alive() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let peer = Peer::start(&pool, 119, "active").await;
    let mut c = Coordinator::launch(&url, &[]);
    waiting_with(&mut c, ACTIVE_RUNNING_PHASE).await;
    assert_eq!(live_rows(&pool).await, 1, "the waiting binary has no row");
    assert!(!c.grpc_accepts(), "gRPC listened while waiting");
    peer.stop(&pool).await;
    c.wait_ready(START);
    assert_eq!(live_rows(&pool).await, 1);
}

/// The leader gauge of a replica (1 while it holds the leader lock).
fn leads(c: &Coordinator) -> bool {
    c.metric("kubeclaw_coordinator_leader") == Some(1.0)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waiting_single_replica_does_not_hold_the_leader_lock() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let fast = [("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500")];
    let mut a = Coordinator::launch_active_with(&url, &fast);
    let mut b = Coordinator::launch_active_with(&url, &fast);
    a.wait_ready(START);
    b.wait_ready(START);
    let (a_ref, b_ref) = (&a, &b);
    let a_leads = until(START, "one leader", || async {
        match (leads(a_ref), leads(b_ref)) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    })
    .await;
    let (mut leader, follower) = if a_leads { (a, b) } else { (b, a) };
    // A fake active row keeps the single replica's gate closed whatever the real replicas do.
    let _fake = Peer::start(&pool, 119, "active").await;
    let mut s = Coordinator::launch(&url, &[]);
    until(START, "S queues on the singleton lock", || {
        std::future::ready(
            s.log()
                .contains("holds the singleton lock; waiting")
                .then_some(()),
        )
    })
    .await;
    // Order the race without timing: the follower cannot poll while stopped, so S wins the lock the leader frees.
    follower.sigstop();
    leader.kill9();
    waiting_with(&mut s, ACTIVE_RUNNING_PHASE).await;
    follower.sigcont();
    let f_ref = &follower;
    until(
        START,
        "the surviving active replica takes the leader lock",
        || async { leads(f_ref).then_some(()) },
    )
    .await;
    assert!(
        matches!(http_get(&s.blob, "/readyz"), Some((503, b)) if b == format!("starting: {ACTIVE_RUNNING_PHASE}")),
        "the single replica still waits"
    );
    assert!(s.exited().is_none(), "{}", s.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_single_replica_with_no_active_row_alive_starts_unchanged() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    // A stopped active row and a live single row do not hold a single replica back.
    let stopped = Peer::start(&pool, 119, "active").await;
    stopped.stop(&pool).await;
    let _single = Peer::start(&pool, 119, "single").await;
    let mut c = Coordinator::launch(&url, &[]);
    c.wait_ready(START);
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_while_a_single_replica_waits_for_active_replicas_exits_0() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let _peer = Peer::start(&pool, 119, "active").await;
    let mut c = Coordinator::launch(&url, &[]);
    waiting_with(&mut c, ACTIVE_RUNNING_PHASE).await;
    c.sigterm();
    let st = c.wait_exit(Duration::from_secs(30));
    assert_eq!(st.code(), Some(0), "{st}\n{}", c.log());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_database_newer_than_the_binary_exits_70_naming_both_versions() {
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (99999, 'from the future', true, '\\x00'::bytea, 0)",
    )
    .execute(&pool)
    .await
    .unwrap();
    for env in [
        &[][..],
        &[
            ("KUBECLAW_COORDINATOR_MODE", "active"),
            ("KUBECLAW_POD_IP", "127.0.0.1"),
        ][..],
    ] {
        let mut c = Coordinator::launch(&url, env);
        let st = c.wait_exit(Duration::from_secs(60));
        assert_eq!(st.code(), Some(70), "{st}\n{}", c.log());
        let log = c.log();
        let known = kubeclaw_store::known_schema_version();
        let refused = format!(
            "the database schema 99999 is newer than this binary ({known}): run the newer image or restore the database"
        );
        assert!(log.contains(&refused), "{log}");
        assert!(!c.grpc_accepts());
    }
    assert_eq!(live_rows(&pool).await, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_while_waiting_exits_0() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db_through(118).await;
    let _peer = Peer::start(&pool, 118, "active").await;
    let mut c = Coordinator::launch_active(&url);
    waiting_with(&mut c, FULL_STOP_PHASE).await;
    c.sigterm();
    let st = c.wait_exit(Duration::from_secs(30));
    assert_eq!(st.code(), Some(0), "{st}\n{}", c.log());
    assert!(!applied(&pool, 119).await);
    assert_eq!(live_rows(&pool).await, 1, "only the fake peer");
}
