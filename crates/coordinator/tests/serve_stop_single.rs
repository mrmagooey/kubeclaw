//! Single mode has no drain (HA R11 Task 5): the derived `stop` fires with the process signal, so `serve` stops as it did before the
//! drain existed, even with a drain window set on the wiring. ONE test per binary (`serve` owns process-global state).

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use server_world::{config, wiring};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn single_mode_stop_fires_with_the_signal() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = None;
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg.grpc_bind = "127.0.0.1:0".parse().unwrap();
    let mut w = wiring(pool, cfg, Catalog::default(), FakeTokenReviewer::trusting())
        .await
        .unwrap();
    // A drain window on a single-mode wiring is never used.
    w.drain = Duration::from_secs(300);
    let control = w.turn_control.clone();
    let readiness = w.readiness.clone();
    let (trigger, shutdown) = Shutdown::channel();
    let (tx, mut rx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(
        w,
        shutdown,
        Arc::new(AtomicBool::new(false)),
        Some(tx),
    ));
    tokio::time::timeout(
        Duration::from_secs(30),
        rx.wait_for(|b| b.gateway.is_some() && b.grpc.is_some()),
    )
    .await
    .expect("listeners bound")
    .unwrap();
    trigger.fire();
    tokio::time::timeout(Duration::from_secs(60), server)
        .await
        .expect("serve returns promptly with no drain")
        .unwrap()
        .expect("Ok");
    assert!(control.is_shut_down());
    assert!(
        !control.is_draining() && !readiness.is_draining(),
        "single mode never drains"
    );
}
