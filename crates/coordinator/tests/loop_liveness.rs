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
        serde_json::json!({"code": "not_healthy", "message": "a background loop of the coordinator has ended", "status": "loop_ended", "loops": ["liveness_it_panics"]})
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

/// GETs `/healthz` from `app` (a real router, served as in production).
async fn probe_router(app: axum::Router) -> (u16, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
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

const DEAD_BODY: &str = r#"{"code":"not_healthy","message":"a background loop of the coordinator has ended","status":"loop_ended","loops":["x"]}"#;

/// The 503 through the REAL blob router and the REAL admin router (not just `healthz_router`), each with an injected health view.
#[tokio::test]
async fn the_real_blob_and_admin_routers_answer_503_when_a_loop_ended() {
    use kubeclaw_broker::{Catalog, KeyRing};
    use kubeclaw_coordinator::blob::{router as blob_router, BlobState};
    use kubeclaw_coordinator::turn::control::TurnControl;
    use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
    use kubeclaw_policy::SqlPolicyEngine;
    use std::sync::Arc;

    let (pool, _g) = kubeclaw_test_support::fresh_db().await;

    let blob = blob_router(Arc::new(
        BlobState::new(pool.clone()).with_loop_health(LoopHealth::fixed(vec!["x"])),
    ));
    let (status, body) = probe_router(blob).await;
    assert_eq!(status, 503, "blob listener");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::from_str::<serde_json::Value>(DEAD_BODY).unwrap()
    );

    let admin = |health: LoopHealth| {
        admin_router(Arc::new(
            AdminState::new(
                Arc::new(LocalAuthenticator::new(pool.clone())),
                Arc::new(SqlPolicyEngine::new(pool.clone())),
                pool.clone(),
                Arc::new(Catalog { entries: vec![] }),
                Arc::new(ConnectionRegistry::new()),
                KeyRing::generate("k1"),
                Arc::new(TurnControl::new(std::time::Duration::from_secs(60))),
                kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
                kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
            )
            .with_loop_health(health),
        ))
    };
    let (status, body) = probe_router(admin(LoopHealth::fixed(vec!["x"]))).await;
    assert_eq!(status, 503, "admin listener");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&body).unwrap(),
        serde_json::from_str::<serde_json::Value>(DEAD_BODY).unwrap()
    );
    // Control: a clean view answers 200 on the same real router.
    assert_eq!(probe_router(admin(LoopHealth::fixed(vec![]))).await.0, 200);
}
