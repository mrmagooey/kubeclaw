//! `KeyClient` against a local axum `/keys` server.
#![cfg(all(feature = "fetch", feature = "mint"))]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{extract::State, response::IntoResponse, routing::get, Json, Router};
use kubeclaw_capability_sdk::{
    IdentityTokenClaims, KeyClient, KeyRing, Purpose, VerifyError, VerifyingKeyRing, TYP_IDENTITY,
};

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
    // The listener stays open the whole time (no bind/drop/rebind race): the broker answers 503 until `up` is set.
    let b = broker();
    let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = {
        let (b, up, attempts) = (b.clone(), up.clone(), attempts.clone());
        Router::new().route(
            "/keys",
            get(move || {
                let (b, up, attempts) = (b.clone(), up.clone(), attempts.clone());
                async move {
                    attempts.fetch_add(1, Ordering::SeqCst);
                    if up.load(Ordering::SeqCst) {
                        Json(b.ring.lock().unwrap().verifying_only()).into_response()
                    } else {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                }
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let connecting = tokio::spawn(KeyClient::connect(reqwest::Client::new(), url));
    // Wait for the first (refused) attempt; connect must still be retrying.
    while attempts.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!connecting.is_finished());
    up.store(true, Ordering::SeqCst);
    let client = tokio::time::timeout(Duration::from_secs(10), connecting)
        .await
        .expect("connect must succeed once the broker is up")
        .unwrap();
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    assert!(client.verify_with_refresh(&mint(&b), AUD).await.is_ok());
}

#[tokio::test]
async fn load_retries_a_configured_instance_until_keys_arrive() {
    // The first two fetches get 503; `load` (500 ms, then 1 s backoff) returns once the third succeeds.
    let b = broker();
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = {
        let (b, attempts) = (b.clone(), attempts.clone());
        Router::new().route(
            "/keys",
            get(move || {
                let (b, attempts) = (b.clone(), attempts.clone());
                async move {
                    if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                        axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
                    } else {
                        Json(b.ring.lock().unwrap().verifying_only()).into_response()
                    }
                }
            }),
        )
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = tokio::time::timeout(
        Duration::from_secs(5),
        KeyClient::new(reqwest::Client::new(), url)
            .with_fetch_timeout(Duration::from_secs(2))
            .load(),
    )
    .await
    .expect("load must return once the keys arrive");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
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

fn wire(aud: &str, exp: i64) -> IdentityTokenClaims {
    IdentityTokenClaims {
        typ: TYP_IDENTITY.to_string(),
        aud: aud.to_string(),
        sub: "p".to_string(),
        channel_instance: "ci".to_string(),
        conversation_ref: "cr".to_string(),
        exp,
        channel_verified: None,
        channel_trust: None,
        username: None,
        email: None,
        groups: None,
        conversation_kind: None,
        purpose: None,
    }
}

#[tokio::test]
async fn a_token_that_is_bad_but_names_a_known_kid_never_fetches() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
    let expired = {
        let wire = wire(AUD, KeyRing::expiry_secs(Duration::ZERO).unwrap() - 5);
        b.ring.lock().unwrap().sign(&wire).unwrap()
    };
    let other_typ = b
        .ring
        .lock()
        .unwrap()
        .mint_identity_with_other_typ("broker", "p", AUD, Duration::from_secs(60))
        .unwrap();
    let probe = b
        .ring
        .lock()
        .unwrap()
        .mint_probe_identity(AUD, Duration::from_secs(60))
        .unwrap();
    // A forged signature under the known kid.
    let forged = KeyRing::generate("k1")
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    let results = [
        ("junk", client.verify_with_refresh("garbage", AUD).await),
        ("empty", client.verify_with_refresh("", AUD).await),
        ("expired", client.verify_with_refresh(&expired, AUD).await),
        (
            "wrong audience",
            client.verify_with_refresh(&mint(&b), "other").await,
        ),
        (
            "wrong typ",
            client.verify_with_refresh(&other_typ, AUD).await,
        ),
        ("forged", client.verify_with_refresh(&forged, AUD).await),
        (
            "probe via strict",
            client.verify_with_refresh(&probe, AUD).await,
        ),
    ];
    for (what, r) in results {
        assert!(r.is_err(), "{what} must be refused");
    }
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        1,
        "no bad token may cause a fetch"
    );
    assert!(matches!(
        client.verify_with_refresh(&expired, AUD).await,
        Err(VerifyError::Expired(_))
    ));
    assert!(matches!(
        client.verify_with_refresh(&mint(&b), "other").await,
        Err(VerifyError::WrongAudience(_))
    ));
    // Positive control: a good token still verifies, still without a fetch.
    assert!(client.verify_with_refresh(&mint(&b), AUD).await.is_ok());
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_unknown_kid_tokens_cause_one_fetch() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = Arc::new(KeyClient::connect(reqwest::Client::new(), url).await);
    b.ring.lock().unwrap().rotate("k2");
    let new = mint(&b);
    let tasks: Vec<_> = (0..32)
        .map(|_| {
            let (client, new) = (client.clone(), new.clone());
            tokio::spawn(async move { client.verify_with_refresh(&new, AUD).await })
        })
        .collect();
    for t in tasks {
        assert!(
            t.await.unwrap().is_ok(),
            "every waiter verifies after the one refresh"
        );
    }
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        2,
        "the connect fetch plus ONE refresh"
    );
}

#[tokio::test]
async fn unknown_kid_refreshes_respect_the_minimum_interval() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url)
        .await
        .with_min_refresh_interval(Duration::from_secs(2));
    let stranger = KeyRing::generate("kX")
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    assert!(matches!(
        client.verify_with_refresh(&stranger, AUD).await,
        Err(VerifyError::UnknownKid(_))
    ));
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        2,
        "the first unknown kid refreshes"
    );
    for _ in 0..5 {
        assert!(client.verify_with_refresh(&stranger, AUD).await.is_err());
    }
    assert_eq!(
        b.hits.load(Ordering::SeqCst),
        2,
        "within the interval no further fetch"
    );
    // A legitimate rotation inside the interval is refused until the interval has passed, then recovers.
    b.ring.lock().unwrap().rotate("k2");
    let new = mint(&b);
    assert!(client.verify_with_refresh(&new, AUD).await.is_err());
    assert_eq!(b.hits.load(Ordering::SeqCst), 2);
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(client.verify_with_refresh(&new, AUD).await.is_ok());
    assert_eq!(b.hits.load(Ordering::SeqCst), 3);
}

async fn slow_keys(State(b): State<Arc<Broker>>) -> Json<VerifyingKeyRing> {
    b.hits.fetch_add(1, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_secs(3)).await;
    Json(b.ring.lock().unwrap().verifying_only())
}

#[tokio::test]
async fn a_hung_broker_costs_one_fetch_and_one_timeout_not_one_per_queued_token() {
    let b = broker();
    // Serve a fast /keys for connect, then swap to a hanging one on a second listener.
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    let hung = Router::new()
        .route("/keys", get(slow_keys))
        .with_state(b.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hung_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, hung).await.unwrap() });
    let client = Arc::new(
        KeyClient::from_ring(client.ring().await, hung_url)
            .with_fetch_timeout(Duration::from_millis(500))
            .with_min_refresh_interval(Duration::from_millis(200)),
    );
    let before = b.hits.load(Ordering::SeqCst);
    let stranger = KeyRing::generate("kX")
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    let started = std::time::Instant::now();
    let tasks: Vec<_> = (0..6)
        .map(|_| {
            let (c, t) = (client.clone(), stranger.clone());
            tokio::spawn(async move { c.verify_with_refresh(&t, AUD).await })
        })
        .collect();
    for t in tasks {
        assert!(matches!(t.await.unwrap(), Err(VerifyError::UnknownKid(_))));
    }
    let took = started.elapsed();
    assert_eq!(
        b.hits.load(Ordering::SeqCst) - before,
        1,
        "queued tokens must not each start a fetch"
    );
    assert!(
        took < Duration::from_millis(1500),
        "all return within about one timeout, took {took:?}"
    );
}

#[tokio::test]
async fn the_strict_the_purpose_and_the_any_purpose_variants_differ_only_in_purpose() {
    let b = broker();
    let url = serve(b.clone()).await;
    let client = KeyClient::connect(reqwest::Client::new(), url).await;
    let (call, probe, lifecycle) = {
        let ring = b.ring.lock().unwrap();
        let ttl = Duration::from_secs(60);
        (
            ring.mint_identity("p", "ci", "cr", AUD, ttl).unwrap(),
            ring.mint_probe_identity(AUD, ttl).unwrap(),
            ring.mint_lifecycle_identity(AUD, ttl).unwrap(),
        )
    };
    assert!(client.verify_with_refresh(&call, AUD).await.is_ok());
    assert!(matches!(
        client.verify_with_refresh(&probe, AUD).await,
        Err(VerifyError::WrongPurpose { .. })
    ));
    assert!(client
        .verify_purpose_with_refresh(&probe, AUD, Purpose::Probe)
        .await
        .is_ok());
    assert!(client
        .verify_purpose_with_refresh(&lifecycle, AUD, Purpose::Probe)
        .await
        .is_err());
    assert!(client
        .verify_purpose_with_refresh(&call, AUD, Purpose::Probe)
        .await
        .is_err());
    for t in [&call, &probe, &lifecycle] {
        assert!(client.verify_any_purpose_with_refresh(t, AUD).await.is_ok());
    }
    assert_eq!(b.hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_empty_key_set_never_replaces_the_cache() {
    let b = broker();
    let old = mint(&b);
    let stale = b.ring.lock().unwrap().verifying_only();
    let app = Router::new().route(
        "/keys",
        get(|| async { Json(serde_json::json!({"verifying_keys": {}})) }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = KeyClient::from_ring(stale, url.clone()).with_min_refresh_interval(Duration::ZERO);
    let e = client.fetch().await.unwrap_err().to_string();
    assert_eq!(e, format!("{url}/keys returned an empty key set"));
    let stranger = KeyRing::generate("kX")
        .mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    assert!(client.verify_with_refresh(&stranger, AUD).await.is_err());
    assert!(
        client.verify_with_refresh(&old, AUD).await.is_ok(),
        "the cache survived the empty answer"
    );
}

#[tokio::test]
async fn fetch_times_out_and_caps_the_body() {
    let app = Router::new()
        .route(
            "/slow/keys",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "{}"
            }),
        )
        .route("/big/keys", get(|| async { "x".repeat(2 * 1024 * 1024) }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let started = std::time::Instant::now();
    let slow = KeyClient::new(reqwest::Client::new(), format!("{url}/slow"))
        .with_fetch_timeout(Duration::from_millis(200));
    assert!(slow.fetch().await.is_err());
    assert!(started.elapsed() < Duration::from_secs(4));
    let big = KeyClient::new(reqwest::Client::new(), format!("{url}/big"));
    let e = format!("{:#}", big.fetch().await.unwrap_err());
    assert!(e.contains("larger than"), "{e}");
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
