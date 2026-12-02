//! `/healthz` and dead loops (docs/specs/2026-12-02-v2-runtime-safety.md section 4): a registered loop that ends outside shutdown flips the
//! probe to 503; a loop that announced its end with `finish()`, or is still running, does not. Each test registers its own loop name and
//! injects a `LoopHealth` that looks at that name only, so other tests' loops in this process cannot fail it.
use kubeclaw_coordinator::net::healthz_router;
use kubeclaw_coordinator::supervise::{spawn_loop, LoopHealth, PassResult};

/// The process-global registry restricted to `name`.
fn health_of(name: &'static str) -> LoopHealth {
    let global = LoopHealth::global();
    LoopHealth::from_fn(move || global.ended().into_iter().filter(|n| *n == name).collect())
}

async fn probe(health: LoopHealth) -> (u16, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, healthz_router(health)).await.unwrap() });
    let r = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://{addr}/healthz"))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

#[tokio::test]
async fn a_loop_that_panics_fails_healthz_with_the_503_body() {
    let health = health_of("liveness_it_panics");
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let j = spawn_loop("liveness_it_panics", |h| async move {
        h.pass(PassResult::Ok);
        let _ = rx.await;
        panic!("a loop dies");
    });
    assert_eq!(
        probe(health.clone()).await,
        (200, "ok".to_string()),
        "alive: healthy"
    );
    tx.send(()).unwrap();
    assert!(j.await.unwrap_err().is_panic());
    let (status, body) = probe(health).await;
    assert_eq!(status, 503);
    let v: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"status": "loop_ended", "loops": ["liveness_it_panics"]})
    );
}

#[tokio::test]
async fn a_loop_that_returns_without_finish_fails_healthz() {
    let health = health_of("liveness_it_returns");
    spawn_loop("liveness_it_returns", |_| async move {})
        .await
        .unwrap();
    assert_eq!(probe(health).await.0, 503);
}

#[tokio::test]
async fn a_loop_that_finishes_stays_healthy() {
    let health = health_of("liveness_it_finishes");
    spawn_loop("liveness_it_finishes", |h| async move { h.finish() })
        .await
        .unwrap();
    assert_eq!(probe(health).await, (200, "ok".to_string()));
}

#[tokio::test]
async fn registering_the_name_again_restores_health() {
    let health = health_of("liveness_it_restarts");
    spawn_loop("liveness_it_restarts", |_| async move {})
        .await
        .unwrap();
    assert_eq!(probe(health.clone()).await.0, 503);
    let _alive = spawn_loop("liveness_it_restarts", |_| async move {
        std::future::pending::<()>().await
    });
    assert_eq!(probe(health).await.0, 200);
}
