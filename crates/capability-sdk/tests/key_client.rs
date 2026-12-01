//! `KeyClient` against a local axum `/keys` server.
#![cfg(all(feature = "fetch", feature = "mint"))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{extract::State, routing::get, Json, Router};
use kubeclaw_capability_sdk::{KeyClient, KeyRing, VerifyingKeyRing};

const AUD: &str = "cap";

struct Broker {
    ring: Mutex<KeyRing>,
    hits: AtomicUsize,
}

async fn keys(State(b): State<Arc<Broker>>) -> Json<VerifyingKeyRing> {
    b.hits.fetch_add(1, Ordering::SeqCst);
    Json(b.ring.lock().unwrap().verifying_only())
}

fn router(b: Arc<Broker>) -> Router {
    Router::new().route("/keys", get(keys)).with_state(b)
}

async fn serve(b: Arc<Broker>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router(b)).await.unwrap() });
    url
}

fn broker() -> Arc<Broker> {
    Arc::new(Broker {
        ring: Mutex::new(KeyRing::generate("k1")),
        hits: AtomicUsize::new(0),
    })
}

fn mint(b: &Broker) -> String {
    b.ring
        .lock()
        .unwrap()
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap()
}

#[tokio::test]
async fn connect_fetches_the_keys_and_verifies() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
    let claims = client.verify_with_refresh(&mint(&b), AUD).await.unwrap();
    assert_eq!(claims.principal, "p");
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        1,
        "a known kid needs no refresh"
    );
    assert_eq!(
        serde_json::to_value(client.ring().await).unwrap(),
        serde_json::to_value(b.ring.lock().unwrap().verifying_only()).unwrap()
    );
}

#[tokio::test]
async fn connect_retries_until_the_broker_is_up() {
    let b = broker();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let url = format!("http://{addr}");
    let connecting = tokio::spawn(KeyClient::connect(reqwest::Client::new(), url));
    // The first attempt is refused (nothing listens), the retry waits 500 ms.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!connecting.is_finished());
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let served = b.clone();
    tokio::spawn(async move { axum::serve(listener, router(served)).await.unwrap() });
    let client = tokio::time::timeout(Duration::from_secs(10), connecting)
        .await
        .expect("connect must succeed once the broker is up")
        .unwrap();
    assert!(client.verify_with_refresh(&mint(&b), AUD).await.is_ok());
}

#[tokio::test]
async fn an_unknown_kid_after_rotation_refreshes_exactly_once() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    let old = mint(&b);
    b.ring.lock().unwrap().rotate("k2");
    let new = mint(&b);
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
    assert!(client.verify_with_refresh(&new, AUD).await.is_ok());
    assert_eq!(b.hits.load(Ordering::SeqCst), 2, "one refresh");
    // The refreshed ring still holds the retired key.
    assert!(client.verify_with_refresh(&old, AUD).await.is_ok());
    assert_eq!(b.hits.load(Ordering::SeqCst), 2, "no further refresh");
}

#[tokio::test]
async fn a_bad_token_refreshes_once_and_does_not_loop() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    let wrong_audience = mint(&b);
    assert!(client
        .verify_with_refresh(&wrong_audience, "other")
        .await
        .is_err());
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        2,
        "the initial fetch plus exactly one refresh"
    );
    assert!(client.verify_with_refresh("garbage", AUD).await.is_err());
    assert_eq!(b.hits.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_failed_refresh_keeps_the_stale_cache() {
    let b = broker();
    let old = mint(&b);
    let stale = b.ring.lock().unwrap().verifying_only();
    // Nothing listens on port 1: the refresh fails.
    let client = KeyClient::from_ring(stale, "http://127.0.0.1:1");
    let mut other = KeyRing::generate("k9");
    let unknown = other
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    other.rotate("k10");
    assert!(client.verify_with_refresh(&unknown, AUD).await.is_err());
    assert!(
        client.verify_with_refresh(&old, AUD).await.is_ok(),
        "the stale cache still verifies its own tokens after a failed refresh"
    );
}

#[tokio::test]
async fn fetch_reports_a_bad_status_and_a_bad_body() {
    let app = Router::new()
        .route(
            "/keys",
            get(|| async { (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom") }),
        )
        .route("/bad/keys", get(|| async { "not json" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let e = KeyClient::new(reqwest::Client::new(), url.clone())
        .fetch()
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, format!("GET {url}/keys returned an error status"));
    let bad = format!("{url}/bad");
    let e = KeyClient::new(reqwest::Client::new(), bad.clone())
        .fetch()
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(e, format!("{bad}/keys did not return a valid key set"));
}
