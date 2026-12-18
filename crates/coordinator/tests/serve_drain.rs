//! `server::serve` with an active-mode drain, in-process (HA R11 Task 5, HA-D22): the derived `stop` signal fires only after the drain,
//! so the listeners keep answering while a turn runs through the drain window and `serve` returns once it is over. ONE test: `serve`
//! owns process-global state (see `server_serve.rs`).

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::config::CoordinatorMode;
use kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer;
use kubeclaw_coordinator::server::{serve, BoundAddrs};
use kubeclaw_coordinator::turn::control::{Admission, Owner, SlotKey};
use kubeclaw_store::PrincipalId;
use server_world::{config, wiring};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const WAIT: Duration = Duration::from_secs(30);

async fn get(url: String) -> (u16, String) {
    let r = reqwest::get(url).await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_stop_signal_fires_only_after_the_drain_and_listeners_keep_serving_until_then() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut cfg = config();
    cfg.mode = CoordinatorMode::Active;
    cfg.gateway_bind = "127.0.0.1:0".parse().unwrap();
    cfg.metrics_bind = Some("127.0.0.1:0".parse().unwrap());
    cfg.admin_bind = "127.0.0.1:0".parse().unwrap();
    cfg.blob_bind = "127.0.0.1:0".parse().unwrap();
    cfg.grpc_bind = "127.0.0.1:0".parse().unwrap();
    let mut w = wiring(pool, cfg, Catalog::default(), FakeTokenReviewer::trusting())
        .await
        .unwrap();
    w.drain = Duration::from_secs(60);
    // A running turn holds the drain open until the test drops its slot guard.
    let control = w.turn_control.clone();
    let guard = control
        .try_start(
            SlotKey::new("chan", "conv"),
            Admission {
                turn_id: "t-held".into(),
                owner: Owner::new(PrincipalId(uuid::Uuid::new_v4()), "native"),
                idempotency_key: None,
            },
        )
        .expect("the key is idle");
    let readiness = w.readiness.clone();

    let (trigger, shutdown) = Shutdown::channel();
    let (tx, mut rx) = watch::channel(BoundAddrs::default());
    let server = tokio::spawn(serve(
        w,
        shutdown,
        Arc::new(AtomicBool::new(false)),
        Some(tx),
    ));
    let bound = tokio::time::timeout(
        WAIT,
        rx.wait_for(|b| {
            b.gateway.is_some() && b.blob.is_some() && b.admin.is_some() && b.grpc.is_some()
        }),
    )
    .await
    .expect("every listener published its address")
    .unwrap()
    .to_owned();
    let (gateway, blob, admin) = (
        bound.gateway.unwrap(),
        bound.blob.unwrap(),
        bound.admin.unwrap(),
    );

    trigger.fire();
    let deadline = Instant::now() + WAIT;
    while !readiness.is_draining() {
        assert!(Instant::now() < deadline, "the drain never began");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Draining: not ready, still serving, and `serve` has not returned.
    assert_eq!(
        get(format!("http://{blob}/readyz")).await,
        (503, "draining".to_string())
    );
    assert_eq!(
        get(format!("http://{gateway}/healthz")).await.0,
        200,
        "the gateway answers during the drain"
    );
    assert_eq!(
        get(format!("http://{blob}/healthz")).await.0,
        200,
        "the blob listener answers during the drain"
    );
    assert_eq!(
        get(format!("http://{admin}/healthz")).await.0,
        200,
        "the admin listener answers during the drain"
    );
    assert!(
        control.is_draining() && !control.is_shut_down(),
        "the turn control shuts down only with `stop`"
    );

    // The turn ends: the drain returns, `stop` fires, the listeners drain and `serve` returns Ok.
    drop(guard);
    let result = tokio::time::timeout(WAIT * 2, server)
        .await
        .expect("serve returns after the drain")
        .unwrap();
    result.expect("serve returns Ok");
    assert!(control.is_shut_down(), "`stop` shut the turn control down");
    assert!(
        reqwest::get(format!("http://{gateway}/healthz"))
            .await
            .is_err(),
        "the gateway stopped after the drain"
    );
    assert!(
        reqwest::get(format!("http://{admin}/healthz"))
            .await
            .is_err(),
        "the admin listener closed once serve returned"
    );
}
