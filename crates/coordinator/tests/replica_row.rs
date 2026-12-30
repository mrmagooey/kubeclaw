//! The replica row, heartbeat, stop order and leader election (HA R1 Task 4). Every test runs on its own database; the loop counters
//! are process-global, so tests take `SERIAL`. The loss action is injected: nothing here touches the shutting-down flag.

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::config::{CoordinatorConfig, CoordinatorMode};
use kubeclaw_coordinator::replica::{open_instance_session, Replica, ReplicaTiming};
use kubeclaw_coordinator::singleton::{LockLossAction, LoopTiming};
use kubeclaw_store::coordinator_instance as ci;
use kubeclaw_store::singleton::{instance_lock_name, lock_key, lock_key_for, lock_takeable};
use sqlx::{Connection, PgConnection, PgPool};
use tokio::sync::mpsc;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn db() -> (String, PgPool, kubeclaw_test_support::Guard) {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    (url, pool, g)
}

fn config(url: &str, poll_ms: &str) -> CoordinatorConfig {
    let url = url.to_string();
    let poll = poll_ms.to_string();
    CoordinatorConfig::from_lookup(&move |k| match k {
        "KUBECLAW_DATABASE_URL" => Some(url.clone().into()),
        "KUBECLAW_NAMESPACE" => Some("kubeclaw".into()),
        "KUBECLAW_KEYRING_PATH" => Some("/nonexistent/keyring".into()),
        "KUBECLAW_RESTRICTED_DNS_IP" => Some("10.0.0.1".into()),
        "KUBECLAW_WORKSPACE_INIT_IMAGE" => Some("img".into()),
        "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:1/anthropic".into()),
        "KUBECLAW_CATALOG_PATH" => Some("/nonexistent/catalog".into()),
        "KUBECLAW_COORDINATOR_LEADER_POLL_MS" => Some(poll.clone().into()),
        _ => None,
    })
    .unwrap()
}

fn recorder() -> (LockLossAction, mpsc::UnboundedReceiver<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(move || {
            let _ = tx.send(());
        }),
        rx,
    )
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

async fn replica(pool: &PgPool, url: &str, mode: CoordinatorMode) -> Replica {
    let id = Uuid::new_v4();
    let mut s = open_instance_session(url, id).await.unwrap();
    if mode == CoordinatorMode::Active {
        s = s.open_leader(url).await.unwrap();
    }
    assert!(s.pooler_ok().await.unwrap());
    let held = s.take().await.unwrap();
    Replica::register(pool, held, &config(url, "500"), mode)
        .await
        .unwrap()
}

async fn plain(url: &str) -> PgConnection {
    PgConnection::connect(url).await.unwrap()
}

async fn wait_until<F: Fn() -> bool>(max: Duration, f: F) -> bool {
    let end = tokio::time::Instant::now() + max;
    while tokio::time::Instant::now() < end {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    f()
}

#[tokio::test]
async fn the_row_exists_only_after_the_lock_is_held() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let id = Uuid::new_v4();
    let s = open_instance_session(&url, id).await.unwrap();
    let held = s.take().await.unwrap();
    assert!(
        ci::list(&pool).await.unwrap().is_empty(),
        "no row before register"
    );
    let mut probe = plain(&url).await;
    let key = lock_key_for(&mut probe, &instance_lock_name(id))
        .await
        .unwrap();
    assert!(
        !lock_takeable(&mut probe, key).await.unwrap(),
        "the lock is held before the row"
    );
    let r = Replica::register(&pool, held, &config(&url, "500"), CoordinatorMode::Single)
        .await
        .unwrap();
    let rows = ci::list(&pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, r.id());
}

#[tokio::test]
async fn register_records_mode_ports_binary_and_the_post_migration_schema_version() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    let row = ci::list(&pool).await.unwrap().remove(0);
    assert_eq!(row.mode, CoordinatorMode::Single.as_str());
    assert_eq!(row.binary_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        row.schema_version,
        ci::applied_schema_version(&pool).await.unwrap()
    );
    assert!(!row.tls);
    assert!(row.ready_since.is_none());
    let ports: (i32, i32, i32) = sqlx::query_as(
        "SELECT gateway_port, admin_port, grpc_port FROM coordinator_instance WHERE id = $1",
    )
    .bind(r.id())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(ports, (9003, 9002, 9000));
    r.mark_ready(&pool).await.unwrap();
    assert!(ci::list(&pool).await.unwrap()[0].ready_since.is_some());
}

#[tokio::test]
async fn the_heartbeat_loop_refreshes_last_seen_on_its_own_tick() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '10 seconds' WHERE id = $1")
        .bind(r.id())
        .execute(&pool)
        .await
        .unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = r.spawn_loops_with(pool.clone(), shutdown, loss, fast());
    let mut ok = false;
    for _ in 0..80 {
        let age: f64 = sqlx::query_scalar("SELECT extract(epoch FROM now() - last_seen_at)::float8 FROM coordinator_instance WHERE id = $1")
            .bind(r.id())
            .fetch_one(&pool)
            .await
            .unwrap();
        if age < 2.0 {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(ok, "last_seen_at did not advance");
    trigger.fire();
    r.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

/// The instance-row prune moved to the leader's `replica_prune` loop; the heartbeat only beats (HA R9).
#[tokio::test]
async fn the_heartbeat_loop_never_deletes_instance_rows() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    let old = Uuid::new_v4();
    sqlx::query("INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode, started_at, last_seen_at, stopped_at) SELECT $1, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode, now() - interval '9 days', now() - interval '9 days', now() - interval '8 days' FROM coordinator_instance WHERE id = $2")
        .bind(old)
        .bind(r.id())
        .execute(&pool)
        .await
        .unwrap();
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = r.spawn_loops_with(pool.clone(), shutdown, loss, fast());
    // Ten beats at 100 ms.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let kept: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM coordinator_instance WHERE id = $1)")
            .bind(old)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(kept, "the heartbeat loop must not prune instance rows");
    trigger.fire();
    r.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn stop_sets_stopped_at_then_releases_the_lock_and_the_lock_is_released_last() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    r.mark_ready(&pool).await.unwrap();
    let id = r.id();
    let mut probe = plain(&url).await;
    let key = lock_key_for(&mut probe, &instance_lock_name(id))
        .await
        .unwrap();
    let stopper = tokio::spawn({
        let pool = pool.clone();
        async move { r.stop(&pool).await }
    });
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut released = false;
    while tokio::time::Instant::now() < end {
        let stopped: Option<chrono::DateTime<chrono::Utc>> =
            sqlx::query_scalar("SELECT stopped_at FROM coordinator_instance WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let takeable = lock_takeable(&mut probe, key).await.unwrap();
        if stopped.is_none() {
            assert!(
                !takeable,
                "the lock was released before the row was stopped"
            );
        }
        if takeable {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    stopper.await.unwrap();
    assert!(released, "the lock was never released");
    let row = ci::list(&pool).await.unwrap().remove(0);
    assert!(row.stopped_at.is_some() && row.ready_since.is_none());
}

#[tokio::test]
async fn killing_the_lock_session_leaves_the_row_unstopped_and_the_peer_sees_it_dead() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let id = Uuid::new_v4();
    let s = open_instance_session(&url, id).await.unwrap();
    let held = s.take().await.unwrap();
    let r = Replica::register(&pool, held, &config(&url, "500"), CoordinatorMode::Single)
        .await
        .unwrap();
    let mut probe = plain(&url).await;
    let key = lock_key_for(&mut probe, &instance_lock_name(id))
        .await
        .unwrap();
    assert!(!lock_takeable(&mut probe, key).await.unwrap());
    let (pid,): (i32,) = sqlx::query_as(
        "SELECT pid FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND classid = (($1::bigint >> 32) & 4294967295)::bigint::oid AND objid = ($1::bigint & 4294967295)::bigint::oid",
    )
    .bind(key)
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        wait_until_async(|| async { lock_takeable(&mut plain(&url).await, key).await.unwrap() })
            .await
    );
    let row = ci::list(&pool).await.unwrap().remove(0);
    assert!(row.stopped_at.is_none());
    assert!(
        ci::is_alive(&pool, r.id()).await.unwrap(),
        "last_seen_at is still fresh for a moment"
    );
}

async fn wait_until_async<F, Fut>(f: F) -> bool
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if f().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

async fn leader_pid(url: &str) -> Option<i32> {
    let mut c = plain(url).await;
    let key = lock_key(&mut c).await.unwrap();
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

#[tokio::test]
async fn two_replicas_elect_exactly_one_leader() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let (a, b) = (
        replica(&pool, &url, CoordinatorMode::Active).await,
        replica(&pool, &url, CoordinatorMode::Active).await,
    );
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let mut handles = a.spawn_loops_with(pool.clone(), shutdown.clone(), loss.clone(), fast());
    handles.extend(b.spawn_loops_with(pool.clone(), shutdown, loss, fast()));
    let (ga, gb) = (a.gate(), b.gate());
    assert!(wait_until(Duration::from_secs(5), || ga.is_leader() || gb.is_leader()).await);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(ga.is_leader() ^ gb.is_leader(), "exactly one leader");
    let mut c = plain(&url).await;
    let key = lock_key(&mut c).await.unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND granted AND objsubid = 1 \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
         AND classid = (($1::bigint >> 32) & 4294967295)::bigint::oid AND objid = ($1::bigint & 4294967295)::bigint::oid",
    )
    .bind(key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "the singleton key is granted exactly once");
    let winner = if ga.is_leader() { &ga } else { &gb };
    assert!(winner.verify().await);
    trigger.fire();
    a.stop(&pool).await;
    b.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn leadership_moves_when_the_leader_connection_is_killed() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let (a, b) = (
        replica(&pool, &url, CoordinatorMode::Active).await,
        replica(&pool, &url, CoordinatorMode::Active).await,
    );
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, mut rx) = recorder();
    let mut handles = a.spawn_loops_with(pool.clone(), shutdown.clone(), loss.clone(), fast());
    handles.extend(b.spawn_loops_with(pool.clone(), shutdown, loss, fast()));
    let (ga, gb) = (a.gate(), b.gate());
    assert!(wait_until(Duration::from_secs(5), || ga.is_leader() || gb.is_leader()).await);
    let (winner, other) = if ga.is_leader() {
        (&ga, &gb)
    } else {
        (&gb, &ga)
    };
    let pid = leader_pid(&url).await.unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .is_some(),
        "the loss action fired"
    );
    assert!(
        wait_until(Duration::from_secs(3), || other.is_leader()).await,
        "the peer took over"
    );
    assert!(!winner.is_leader());
    trigger.fire();
    a.stop(&pool).await;
    b.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn verify_is_false_after_the_leader_session_is_lost() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let a = replica(&pool, &url, CoordinatorMode::Active).await;
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = a.spawn_loops_with(pool.clone(), shutdown, loss, fast());
    let g = a.gate();
    assert!(wait_until(Duration::from_secs(5), || g.is_leader()).await);
    assert!(g.verify().await);
    let pid = leader_pid(&url).await.unwrap();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!g.verify().await);
    assert!(!g.is_leader());
    trigger.fire();
    a.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn a_register_that_fails_after_the_row_is_written_marks_it_stopped() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let id = Uuid::new_v4();
    // Active mode without the leader session opened first: the gate cannot be built after the insert.
    let held = open_instance_session(&url, id)
        .await
        .unwrap()
        .take()
        .await
        .unwrap();
    assert!(
        Replica::register(&pool, held, &config(&url, "500"), CoordinatorMode::Active)
            .await
            .is_err()
    );
    let rows = ci::list(&pool).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].stopped_at.is_some());
}

#[tokio::test]
async fn the_leader_try_loop_is_supervised_and_reports_passes() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let a = replica(&pool, &url, CoordinatorMode::Active).await;
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = a.spawn_loops_with(pool.clone(), shutdown, loss, fast());
    let g = a.gate();
    assert!(wait_until(Duration::from_secs(5), || g.is_leader()).await);
    let mut out = String::new();
    kubeclaw_coordinator::supervise::render(&mut out);
    assert!(
        out.contains("kubeclaw_loop_running{loop=\"leader_try\"} 1"),
        "{out}"
    );
    assert!(out.contains("kubeclaw_loop_passes_total{loop=\"leader_try\",result=\"ok\"}"));
    trigger.fire();
    a.stop(&pool).await;
    for h in handles {
        h.await.unwrap();
    }
}

#[tokio::test]
async fn the_heartbeat_and_instance_ping_outlive_the_shutdown_signal_and_end_at_stop() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    let (trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = r.spawn_loops_with(pool.clone(), shutdown, loss, fast());
    trigger.fire();
    // The process is draining: the row must keep beating.
    sqlx::query("UPDATE coordinator_instance SET last_seen_at = now() - interval '10 seconds' WHERE id = $1")
        .bind(r.id())
        .execute(&pool)
        .await
        .unwrap();
    let mut ok = false;
    for _ in 0..80 {
        let age: f64 = sqlx::query_scalar("SELECT extract(epoch FROM now() - last_seen_at)::float8 FROM coordinator_instance WHERE id = $1")
            .bind(r.id())
            .fetch_one(&pool)
            .await
            .unwrap();
        if age < 2.0 {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        ok,
        "last_seen_at stopped advancing after the shutdown signal"
    );
    assert!(
        handles.iter().all(|h| !h.is_finished()),
        "the replica loops ended on the process shutdown signal"
    );
    r.stop(&pool).await;
    for h in handles {
        tokio::time::timeout(Duration::from_secs(5), h)
            .await
            .expect("loop ends at stop")
            .unwrap();
    }
    let mut out = String::new();
    kubeclaw_coordinator::supervise::render(&mut out);
    assert!(
        !out.contains("kubeclaw_loop_running{loop=\"instance_heartbeat\"} 1"),
        "{out}"
    );
}

#[tokio::test]
async fn a_dropped_replica_ends_its_loops_without_spinning() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    let r = replica(&pool, &url, CoordinatorMode::Single).await;
    let id = r.id();
    let (_trigger, shutdown) = Shutdown::channel();
    let (loss, _rx) = recorder();
    let handles = r.spawn_identity_loops_with(pool.clone(), loss, fast());
    drop(shutdown);
    let before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT last_seen_at FROM coordinator_instance WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    drop(r);
    for h in handles {
        tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .expect("loop ends when the replica is dropped")
            .unwrap();
    }
    // A spinning loop would have beaten hundreds of times; at most a beat or two (100 ms tick) landed.
    let after: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT last_seen_at FROM coordinator_instance WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(after - before < chrono::Duration::seconds(2));
    tokio::time::sleep(Duration::from_millis(400)).await;
    let later: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT last_seen_at FROM coordinator_instance WHERE id = $1")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(after, later, "the heartbeat kept beating after the drop");
}

#[tokio::test]
async fn registered_binary_version_follows_the_unstable_override_only_with_test_hooks() {
    let _s = SERIAL.lock().await;
    let (url, pool, _g) = db().await;
    for (gate, want) in [(Some("1"), "9.9.9"), (None, env!("CARGO_PKG_VERSION"))] {
        let (u, d) = (url.clone(), gate);
        let cfg = CoordinatorConfig::from_lookup(&move |k| match k {
            "KUBECLAW_UNSTABLE_BINARY_VERSION" => Some("9.9.9".into()),
            "KUBECLAW_UNSTABLE_TEST_HOOKS" => d.map(Into::into),
            "KUBECLAW_COORDINATOR_MODE" => d.map(|_| "active".into()),
            "KUBECLAW_DATABASE_URL" => Some(u.clone().into()),
            "KUBECLAW_NAMESPACE" => Some("kubeclaw".into()),
            "KUBECLAW_KEYRING_PATH" => Some("/nonexistent/keyring".into()),
            "KUBECLAW_RESTRICTED_DNS_IP" => Some("10.0.0.1".into()),
            "KUBECLAW_WORKSPACE_INIT_IMAGE" => Some("img".into()),
            "KUBECLAW_BROKER_ANTHROPIC_BASE_URL" => Some("http://127.0.0.1:1/anthropic".into()),
            "KUBECLAW_CATALOG_PATH" => Some("/nonexistent/catalog".into()),
            _ => None,
        });
        let cfg = match cfg {
            Ok(c) => c,
            Err(e) => panic!("{gate:?}: {e:#}"),
        };
        let id = Uuid::new_v4();
        let s = open_instance_session(&url, id).await.unwrap();
        let held = s.take().await.unwrap();
        let r = Replica::register(&pool, held, &cfg, CoordinatorMode::Single)
            .await
            .unwrap();
        let row = ci::list(&pool)
            .await
            .unwrap()
            .into_iter()
            .find(|x| x.id == r.id())
            .unwrap();
        assert_eq!(row.binary_version, want, "{gate:?}");
        assert_eq!(r.version().binary, want);
        assert_eq!(r.version().schema, row.schema_version);
        assert_eq!(r.version().id, r.id());
    }
}
