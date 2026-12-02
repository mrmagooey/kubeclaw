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
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_coordinator::singleton::{acquire, acquire_with, held, Acquired};
use server_world::{config, wiring_with_llm};
use sqlx::postgres::PgPoolOptions;
use sqlx::Connection;
use tokio::sync::watch;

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
    trigger.fire();
    while !server.is_finished() {
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut probe)
            .await
            .unwrap();
        assert!(
            !got || server.is_finished(),
            "the lock was free before serve returned"
        );
        if got {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::timeout(WAIT, server)
        .await
        .expect("serve returned")
        .unwrap()
        .unwrap();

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
