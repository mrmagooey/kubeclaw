//! `serve` and the singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md S3, section 1): ONE test (one `serve` per process: the loop
//! registry and the shutting-down flag are process-global; see `turn_recovery_serve.rs`). While `serve` runs the lock is held and the
//! `singleton_lock` loop is running; when it returns the lock is free at once (released LAST).

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::replica::{open_instance_session, Replica};
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_coordinator::singleton::{acquire, acquire_with, held, Acquired};
use server_world::{config, wiring_with_llm};
use sqlx::postgres::PgPoolOptions;
use sqlx::Connection;
use tokio::sync::watch;

async fn instance_row(
    pool: &sqlx::PgPool,
    id: uuid::Uuid,
) -> (
    Option<chrono::DateTime<chrono::Utc>>,
    Option<chrono::DateTime<chrono::Utc>>,
) {
    sqlx::query_as("SELECT ready_since, stopped_at FROM coordinator_instance WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn instance_lock_held(url: &str, id: uuid::Uuid) -> bool {
    let mut probe = sqlx::PgConnection::connect(url).await.unwrap();
    let key = kubeclaw_store::singleton::lock_key_for(
        &mut probe,
        &kubeclaw_store::singleton::instance_lock_name(id),
    )
    .await
    .unwrap();
    !kubeclaw_store::singleton::lock_takeable(&mut probe, key)
        .await
        .unwrap()
}

const WAIT: Duration = Duration::from_secs(30);

fn loop_running(name: &str) -> bool {
    let mut text = String::new();
    kubeclaw_coordinator::supervise::render(&mut text);
    text.contains(&format!("kubeclaw_loop_running{{loop=\"{name}\"}} 1"))
}

#[tokio::test]
async fn serve_holds_the_lock_while_serving_and_releases_it_last() {
    let (url, guard) = kubeclaw_test_support::fresh_db_url().await;
    let pool = guard.connect(PgPoolOptions::new()).await;
    let lock = match acquire(&url, Shutdown::channel().1, Some(WAIT))
        .await
        .unwrap()
    {
        Acquired::Held(l) => l,
        Acquired::Shutdown => panic!("unexpected shutdown"),
    };

    let mut cfg = config();
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = Some("127.0.0.1:0".parse().unwrap());
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg.grpc_bind = "127.0.0.1:0".parse().unwrap();
    let (llm, _started, _release) = common::gated();
    let mut w = wiring_with_llm(
        pool.clone(),
        cfg,
        Catalog::default(),
        FakeTokenReviewer::trusting(),
        llm,
    )
    .await
    .unwrap();
    w.singleton = Some(lock);
    // A replica as `open_database` registers it: the instance lock taken first, then the row.
    let replica_id = uuid::Uuid::new_v4();
    let instance = open_instance_session(&url, replica_id)
        .await
        .unwrap()
        .take()
        .await
        .unwrap();
    let replica = Replica::register(&pool, instance, &w.config, w.config.mode)
        .await
        .unwrap();
    assert_eq!(replica.id(), replica_id);
    assert!(
        instance_row(&pool, replica_id).await.0.is_none(),
        "registered, not ready"
    );
    w.replica = Some(replica);

    let (trigger, shutdown) = Shutdown::channel();
    let (btx, mut brx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(
        w,
        shutdown,
        Arc::new(AtomicBool::new(false)),
        Some(btx),
    ));
    tokio::time::timeout(
        WAIT,
        brx.wait_for(|b| {
            b.grpc.is_some() && b.admin.is_some() && b.blob.is_some() && b.gateway.is_some()
        }),
    )
    .await
    .expect("listeners bound")
    .unwrap();

    // `serve` binds gRPC first and then marks the replica ready: wait for that, never assert it at the instant the binds land.
    let ready_deadline = tokio::time::Instant::now() + WAIT;
    while instance_row(&pool, replica_id).await.0.is_none() {
        assert!(
            tokio::time::Instant::now() < ready_deadline,
            "ready_since is set while serving"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(instance_lock_held(&url, replica_id).await);
    // While serving: held, watched by its loop, visible in the metrics, and another coordinator on this database waits.
    assert!(held());
    assert!(
        loop_running("singleton_lock"),
        "the singleton_lock loop is running"
    );
    assert!(kubeclaw_coordinator::metrics::render_all()
        .contains("\nkubeclaw_coordinator_singleton_held 1\n"));
    let err = acquire_with(
        &url,
        Shutdown::channel().1,
        Some(Duration::from_millis(400)),
        Duration::from_millis(50),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err:#}");

    assert!(
        kubeclaw_coordinator::supervise::LoopHealth::global()
            .ended()
            .is_empty(),
        "no loop ended while serving"
    );

    // Through the whole shutdown (after the signal, before `serve` returns) the lock stays held: it is released LAST.
    let mut probe = sqlx::PgConnection::connect(&url).await.unwrap();
    let key = kubeclaw_coordinator::singleton::lock_key(&mut probe)
        .await
        .unwrap();
    let (hi, lo) = kubeclaw_coordinator::singleton::split_key(key);
    trigger.fire();
    // A non-acquiring probe (pg_locks), so the probe can never take the lock itself. While `serve` drains the lock stays held; once
    // it is seen free, `serve` must return at once (the release is its last step, only a log line follows).
    let mut held_during_drain = false;
    while !server.is_finished() {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND objsubid = 1 AND granted \
             AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
             AND classid = $1::bigint::oid AND objid = $2::bigint::oid",
        )
        .bind(i64::from(hi))
        .bind(i64::from(lo))
        .fetch_one(&mut probe)
        .await
        .unwrap();
        if n == 0 {
            tokio::time::timeout(Duration::from_secs(2), async {
                while !server.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the lock was free while serve was still running (not released last)");
            break;
        }
        held_during_drain = true;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        held_during_drain,
        "the lock was held after the shutdown signal"
    );
    drop(probe);
    tokio::time::timeout(WAIT, server)
        .await
        .expect("serve returned")
        .unwrap()
        .unwrap();

    // Shutdown stopped the replica: `stopped_at` is set, ready cleared, and the instance lock is free.
    let (ready, stopped) = instance_row(&pool, replica_id).await;
    assert!(
        ready.is_none() && stopped.is_some(),
        "stopped_at is set after serve returns"
    );
    assert!(
        !instance_lock_held(&url, replica_id).await,
        "the instance lock is released"
    );

    // A full-serve shutdown leaves the loop registry clean: every loop ended on the signal (or announced it), none counts as a crash,
    // so `/healthz` stays 200 through the drain. (This binary holds the one `serve` of its process.)
    assert_eq!(
        kubeclaw_coordinator::supervise::LoopHealth::global().ended(),
        Vec::<&'static str>::new(),
        "a graceful shutdown ends no loop outside shutdown"
    );

    // Released: the next coordinator gets it at once (a bound far below the 2 s default poll proves the first try succeeds).
    assert!(!held());
    let again = acquire_with(
        &url,
        Shutdown::channel().1,
        Some(Duration::from_millis(500)),
        Duration::from_millis(50),
    )
    .await
    .unwrap();
    let Acquired::Held(again) = again else {
        panic!("expected the lock")
    };
    again.release().await;
}
