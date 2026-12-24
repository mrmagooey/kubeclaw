//! The 8444 router over real TCP with an in-memory store: every P7 refusal, the success paths,
//! backend modes, the cache-invalidation contract, that no value ever appears in a response or a
//! log line, and that the 8443 side refuses this token type.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use kubeclaw_broker::secrets::{
    CachedSecretStore, HostBinding, SecretBackendKind, SecretError, SecretLocator, SecretOwner,
    SecretStore, StoredSecret,
};
use kubeclaw_broker::token::{secret_admin_op_hash, SecretAdminVerify};
use kubeclaw_broker::{
    build_internal_router, Catalog, CredentialId, InternalSecretWrite, InternalState, KeyRing,
    INTERNAL_TOKEN_HEADER,
};
use reqwest::Method;
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroizing;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

// ---- an in-memory SecretStore with switchable failure modes ----------------------------------

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StoreMode {
    #[default]
    Ok,
    Unavailable,
    ReadOnly,
}

/// (value, binding, version)
type Entry = (String, Option<HostBinding>, u64);

#[derive(Default)]
struct MemInner {
    /// slot ("shared/<key>" or "<uuid>/<key>") -> (value, binding, version)
    map: Mutex<BTreeMap<String, Entry>>,
    gets: AtomicUsize,
    mode: Mutex<StoreMode>,
}

#[derive(Clone, Default)]
struct MemStore {
    inner: Arc<MemInner>,
}

fn slot(r: &SecretLocator) -> Option<String> {
    match r {
        SecretLocator::Managed { owner, key } => {
            let o = match owner {
                SecretOwner::Shared => "shared".to_string(),
                SecretOwner::User(u) => u.to_string(),
            };
            Some(format!("{o}/{key}"))
        }
        _ => None,
    }
}

impl MemStore {
    fn set_mode(&self, m: StoreMode) {
        *self.inner.mode.lock().unwrap() = m;
    }
    fn mode(&self) -> StoreMode {
        *self.inner.mode.lock().unwrap()
    }
    fn value(&self, slot: &str) -> Option<String> {
        self.inner
            .map
            .lock()
            .unwrap()
            .get(slot)
            .map(|e| e.0.clone())
    }
    fn version(&self, slot: &str) -> Option<u64> {
        self.inner.map.lock().unwrap().get(slot).map(|e| e.2)
    }
    fn binding(&self, slot: &str) -> Option<HostBinding> {
        self.inner
            .map
            .lock()
            .unwrap()
            .get(slot)
            .and_then(|e| e.1.clone())
    }
    fn is_empty(&self) -> bool {
        self.inner.map.lock().unwrap().is_empty()
    }
}

#[async_trait]
impl SecretStore for MemStore {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.inner.gets.fetch_add(1, Ordering::SeqCst);
        if self.mode() == StoreMode::Unavailable {
            return Err(SecretError::Unavailable("memstore down".to_string()));
        }
        let slot = slot(r).ok_or(SecretError::Denied)?;
        match self.inner.map.lock().unwrap().get(&slot) {
            Some((v, b, _)) => Ok(StoredSecret {
                value: Zeroizing::new(v.clone()),
                binding: b.clone(),
            }),
            None => Err(SecretError::NotFound),
        }
    }
    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
        match self.mode() {
            StoreMode::Unavailable => {
                return Err(SecretError::Unavailable("memstore down".to_string()))
            }
            StoreMode::ReadOnly => return Err(SecretError::Denied),
            StoreMode::Ok => {}
        }
        let slot = slot(r).ok_or(SecretError::Denied)?;
        let mut map = self.inner.map.lock().unwrap();
        let version = map.get(&slot).map(|e| e.2 + 1).unwrap_or(1);
        map.insert(
            slot,
            (v.value.as_str().to_string(), v.binding.clone(), version),
        );
        Ok(version)
    }
    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
        match self.mode() {
            StoreMode::Unavailable => {
                return Err(SecretError::Unavailable("memstore down".to_string()))
            }
            StoreMode::ReadOnly => return Err(SecretError::Denied),
            StoreMode::Ok => {}
        }
        let slot = slot(r).ok_or(SecretError::Denied)?;
        self.inner.map.lock().unwrap().remove(&slot);
        Ok(())
    }
}

// ---- harness ---------------------------------------------------------------------------------

struct Harness {
    base: String,
    ring: KeyRing,
    mem: MemStore,
    client: reqwest::Client,
}

async fn start_backend(
    store: Arc<dyn SecretStore>,
    mem: MemStore,
    ring: KeyRing,
    backend: SecretBackendKind,
) -> Harness {
    ensure_crypto_provider();
    let state = Arc::new(InternalState::new(&ring, store, backend));
    let app = build_internal_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Harness {
        base: format!("http://{addr}"),
        ring,
        mem,
        client: reqwest::Client::new(),
    }
}

async fn start(store: Arc<dyn SecretStore>, mem: MemStore, ring: KeyRing) -> Harness {
    start_backend(store, mem, ring, SecretBackendKind::Kubernetes).await
}

async fn start_file_backend() -> Harness {
    let mem = MemStore::default();
    start_backend(
        Arc::new(mem.clone()),
        mem,
        KeyRing::generate("k1"),
        SecretBackendKind::File,
    )
    .await
}

async fn start_default() -> Harness {
    let mem = MemStore::default();
    start(Arc::new(mem.clone()), mem, KeyRing::generate("k1")).await
}

fn write_body(
    owner: Option<Uuid>,
    key: &str,
    value: Option<&str>,
    binding: Option<(&str, u16)>,
) -> InternalSecretWrite {
    InternalSecretWrite {
        owner,
        key: key.to_string(),
        value: value.map(|v| Zeroizing::new(v.to_string())),
        binding: binding.map(|(h, p)| HostBinding {
            host: h.to_string(),
            port: p,
        }),
    }
}

fn op_token(ring: &KeyRing, method: &str, w: &InternalSecretWrite) -> String {
    ring.mint_secret_admin(&secret_admin_op_hash(
        method,
        w.owner,
        &w.key,
        w.binding.as_ref(),
        w.value.as_ref().map(|v| v.as_str()),
    ))
    .unwrap()
}

impl Harness {
    async fn send(
        &self,
        method: Method,
        token: Option<&str>,
        w: &InternalSecretWrite,
    ) -> (u16, Value) {
        let mut req = self
            .client
            .request(method, format!("{}/internal/secrets", self.base))
            .json(w);
        if let Some(t) = token {
            req = req.header(INTERNAL_TOKEN_HEADER, t);
        }
        let resp = req.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }
    async fn put(&self, w: &InternalSecretWrite) -> (u16, Value) {
        let t = op_token(&self.ring, "PUT", w);
        self.send(Method::PUT, Some(&t), w).await
    }
    async fn delete(&self, w: &InternalSecretWrite) -> (u16, Value) {
        let t = op_token(&self.ring, "DELETE", w);
        self.send(Method::DELETE, Some(&t), w).await
    }
}

// ---- success paths ---------------------------------------------------------------------------

#[tokio::test]
async fn put_shared_stores_the_value_and_returns_a_rising_version() {
    let h = start_default().await;
    let (s, b) = h.put(&write_body(None, "acme", Some("sk-1"), None)).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(1)), "{b}");
    let (s, b) = h.put(&write_body(None, "acme", Some("sk-2"), None)).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(2)), "{b}");
    assert_eq!(h.mem.value("shared/acme").as_deref(), Some("sk-2"));
    assert_eq!(h.mem.binding("shared/acme"), None);
}

#[tokio::test]
async fn put_user_secret_stores_value_and_binding_under_the_owner() {
    let h = start_default().await;
    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4().to_string();
    let w = write_body(
        Some(owner),
        &svc,
        Some("sk-u"),
        Some(("api.acme.test", 443)),
    );
    let (s, b) = h.put(&w).await;
    assert_eq!(s, 200, "{b}");
    let slot = format!("{owner}/{svc}");
    assert_eq!(h.mem.value(&slot).as_deref(), Some("sk-u"));
    assert_eq!(
        h.mem.binding(&slot),
        Some(HostBinding {
            host: "api.acme.test".to_string(),
            port: 443
        })
    );
}

#[tokio::test]
async fn a_multiline_value_with_inner_whitespace_is_stored_verbatim() {
    let h = start_default().await;
    let pem = "-----BEGIN KEY-----\nline  two\n\tline three\n-----END KEY-----";
    assert_eq!(
        h.put(&write_body(None, "pem", Some(pem), None)).await.0,
        200
    );
    assert_eq!(h.mem.value("shared/pem").as_deref(), Some(pem));
}

#[tokio::test]
async fn delete_removes_and_a_repeated_delete_is_still_204() {
    let h = start_default().await;
    h.put(&write_body(None, "acme", Some("v"), None)).await;
    let w = write_body(None, "acme", None, None);
    assert_eq!(h.delete(&w).await.0, 204);
    assert!(h.mem.value("shared/acme").is_none());
    assert_eq!(
        h.delete(&w).await.0,
        204,
        "already gone is a success (the reaper retries)"
    );
}

// ---- shape refusals (400, nothing stored) ---------------------------------------------------

#[tokio::test]
async fn malformed_requests_are_400_and_store_nothing() {
    let h = start_default().await;
    let u = Uuid::new_v4();
    let us = u.to_string();
    let over = "a".repeat(8193);
    let cases: Vec<(&str, InternalSecretWrite)> = vec![
        (
            "user without binding",
            write_body(Some(u), &us, Some("v"), None),
        ),
        (
            "shared with binding",
            write_body(None, "acme", Some("v"), Some(("h.test", 443))),
        ),
        (
            "user key not a uuid",
            write_body(Some(u), "acme", Some("v"), Some(("h.test", 443))),
        ),
        ("empty value", write_body(None, "acme", Some(""), None)),
        (
            "oversized value",
            write_body(None, "acme", Some(over.as_str()), None),
        ),
        ("unsafe key", write_body(None, "a/b", Some("v"), None)),
        (
            "key starting with a dash",
            write_body(None, "-acme", Some("v"), None),
        ),
        (
            "key with dot-dot",
            write_body(None, "a..b", Some("v"), None),
        ),
        (
            "ip literal host",
            write_body(Some(u), &us, Some("v"), Some(("127.0.0.1", 443))),
        ),
        (
            "single label host",
            write_body(Some(u), &us, Some("v"), Some(("localhost", 443))),
        ),
        (
            "uppercase host",
            write_body(Some(u), &us, Some("v"), Some(("API.test", 443))),
        ),
    ];
    for (name, w) in cases {
        let (s, b) = h.put(&w).await;
        assert_eq!(s, 400, "{name}: {b}");
    }
    // DELETE carrying a value is refused too.
    let w = write_body(None, "acme", Some("v"), None);
    let (s, _) = h.delete(&w).await;
    assert_eq!(s, 400);
    assert!(h.mem.is_empty());
}

#[tokio::test]
async fn unknown_fields_and_invalid_json_are_400() {
    let h = start_default().await;
    let w = write_body(None, "acme", Some("v"), None);
    let t = op_token(&h.ring, "PUT", &w);
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, &t)
        .json(&json!({"key": "acme", "value": "v", "extra": 1}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    let t2 = op_token(&h.ring, "PUT", &w);
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, &t2)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert!(h.mem.is_empty());
}

#[tokio::test]
async fn a_body_over_16_kib_is_413_before_anything_else() {
    let h = start_default().await;
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, "x")
        .body(vec![b'a'; 20_000])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 413);
}

#[tokio::test]
async fn only_put_and_delete_on_the_one_route_exist() {
    let h = start_default().await;
    let get = h
        .client
        .get(format!("{}/internal/secrets", h.base))
        .send()
        .await
        .unwrap();
    assert_eq!(get.status(), 405);
    let other = h
        .client
        .get(format!("{}/keys", h.base))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), 404);
    let post = h
        .client
        .post(format!("{}/internal/secrets", h.base))
        .send()
        .await
        .unwrap();
    assert_eq!(post.status(), 405);
}

// ---- P7 --------------------------------------------------------------------------------------

#[tokio::test]
async fn missing_or_garbage_tokens_are_401() {
    let h = start_default().await;
    let w = write_body(None, "acme", Some("v"), None);
    let (s, _) = h.send(Method::PUT, None, &w).await;
    assert_eq!(s, 401);
    let (s, _) = h.send(Method::PUT, Some("not.a.jwt"), &w).await;
    assert_eq!(s, 401);
    assert!(h.mem.is_empty());
}

#[tokio::test]
async fn p7_replayed_token_is_refused() {
    let h = start_default().await;
    let w = write_body(None, "acme", Some("v1"), None);
    let t = op_token(&h.ring, "PUT", &w);
    let (s1, b1) = h.send(Method::PUT, Some(&t), &w).await;
    assert_eq!((s1, b1["version"].as_u64()), (200, Some(1)), "{b1}");
    let (s2, b2) = h.send(Method::PUT, Some(&t), &w).await;
    assert_eq!(s2, 401, "{b2}");
    assert_eq!(
        h.mem.version("shared/acme"),
        Some(1),
        "the replay wrote nothing"
    );
}

#[tokio::test]
async fn p7_other_token_kinds_are_refused_on_8444() {
    let h = start_default().await;
    let w = write_body(None, "acme", Some("v"), None);
    let creds = [CredentialId("svc".to_string())];
    let broker = h
        .ring
        .mint(
            "w",
            "p",
            &creds,
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let tunnel = h
        .ring
        .mint_tunnel("w", "p", &creds, Duration::from_secs(60))
        .unwrap();
    let identity = h
        .ring
        .mint_identity("p", "chan", "conv", "aud", Duration::from_secs(60))
        .unwrap();
    for (name, token) in [
        ("broker", broker),
        ("tunnel", tunnel),
        ("identity", identity),
    ] {
        let (s, _) = h.send(Method::PUT, Some(&token), &w).await;
        assert_eq!(s, 401, "{name}");
    }
    assert!(h.mem.is_empty());
    // Positive control: the right kind works.
    assert_eq!(h.put(&w).await.0, 200);
}

#[tokio::test]
async fn p7_a_token_minted_for_another_request_is_403() {
    let h = start_default().await;
    h.put(&write_body(None, "acme", Some("original"), None))
        .await;

    // Different value.
    let t = op_token(&h.ring, "PUT", &write_body(None, "acme", Some("A"), None));
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(None, "acme", Some("B"), None),
        )
        .await;
    assert_eq!(s, 403);

    // Different key.
    let t = op_token(&h.ring, "PUT", &write_body(None, "other", Some("A"), None));
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(None, "acme", Some("A"), None),
        )
        .await;
    assert_eq!(s, 403);

    // Different owner.
    let (u1, u2) = (Uuid::new_v4(), Uuid::new_v4());
    let svc = Uuid::new_v4().to_string();
    let bind = Some(("api.acme.test", 443));
    let t = op_token(&h.ring, "PUT", &write_body(Some(u1), &svc, Some("A"), bind));
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(Some(u2), &svc, Some("A"), bind),
        )
        .await;
    assert_eq!(s, 403, "a token for user X cannot write user Y's slot");

    // Different binding host.
    let t = op_token(&h.ring, "PUT", &write_body(Some(u1), &svc, Some("A"), bind));
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(Some(u1), &svc, Some("A"), Some(("evil.test", 443))),
        )
        .await;
    assert_eq!(
        s, 403,
        "a token cannot be reused to re-point a key at another host"
    );

    // A PUT token cannot delete.
    let put_token = op_token(
        &h.ring,
        "PUT",
        &write_body(None, "acme", Some("original"), None),
    );
    let (s, _) = h
        .send(
            Method::DELETE,
            Some(&put_token),
            &write_body(None, "acme", None, None),
        )
        .await;
    assert_eq!(s, 403);

    assert_eq!(
        h.mem.value("shared/acme").as_deref(),
        Some("original"),
        "nothing changed"
    );
    assert!(h.mem.value(&format!("{u1}/{svc}")).is_none());
    assert!(h.mem.value(&format!("{u2}/{svc}")).is_none());
}

/// A captured token must not be burnable by a request whose body was mutated: the jti is spent only once the body
/// is parsed, shaped and matched to the token's op.
#[tokio::test]
async fn a_refused_mismatched_request_does_not_burn_the_token() {
    let h = start_default().await;
    let good = write_body(None, "acme", Some("A"), None);
    let t = op_token(&h.ring, "PUT", &good);
    // mutated value (op mismatch), malformed shape, and an unparsable body all leave the token unspent
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(None, "acme", Some("B"), None),
        )
        .await;
    assert_eq!(s, 403);
    let (s, _) = h
        .send(
            Method::PUT,
            Some(&t),
            &write_body(None, "a/b", Some("A"), None),
        )
        .await;
    assert_eq!(s, 400);
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, &t)
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert!(h.mem.is_empty(), "nothing stored by any refused attempt");
    // the correct request still works with the same token ...
    let (s, b) = h.send(Method::PUT, Some(&t), &good).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(1)), "{b}");
    // ... exactly once
    let (s, _) = h.send(Method::PUT, Some(&t), &good).await;
    assert_eq!(s, 401);
    assert_eq!(h.mem.version("shared/acme"), Some(1));
}

/// Verify and the single-use set share one injected clock. At now == exp the token still verifies (expiry is
/// exp < now), so the replay must be stopped by the jti set; one second later by expiry.
#[tokio::test]
async fn p7_replay_exactly_at_exp_is_refused() {
    ensure_crypto_provider();
    let ring = KeyRing::generate("k1");
    let clock = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let mem = MemStore::default();
    let c = clock.clone();
    let state = Arc::new(InternalState::with_clock(
        &ring,
        Arc::new(mem.clone()),
        SecretBackendKind::Kubernetes,
        Arc::new(move || Ok(c.load(Ordering::SeqCst))),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_internal_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let h = Harness {
        base: format!("http://{addr}"),
        ring: ring.clone(),
        mem: mem.clone(),
        client: reqwest::Client::new(),
    };
    let w = write_body(None, "acme", Some("v"), None);
    let t = op_token(&ring, "PUT", &w);
    let exp = ring.verifying_only().verify_secret_admin(&t).unwrap().exp;
    clock.store(exp, Ordering::SeqCst);
    let (s, b) = h.send(Method::PUT, Some(&t), &w).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(1)), "{b}");
    let (s, _) = h.send(Method::PUT, Some(&t), &w).await;
    assert_eq!(s, 401, "a replay at now == exp must be refused");
    assert_eq!(
        mem.version("shared/acme"),
        Some(1),
        "the replay wrote nothing"
    );
    clock.store(exp + 1, Ordering::SeqCst);
    let (s, _) = h.send(Method::PUT, Some(&t), &w).await;
    assert_eq!(s, 401, "after exp the token is expired");
    assert_eq!(mem.version("shared/acme"), Some(1));
}

#[tokio::test]
async fn p7_a_token_signed_by_another_key_ring_is_refused() {
    let h = start_default().await;
    let w = write_body(None, "acme", Some("v"), None);
    let foreign = op_token(&KeyRing::generate("k1"), "PUT", &w);
    let (s, _) = h.send(Method::PUT, Some(&foreign), &w).await;
    assert_eq!(s, 401);
    assert!(h.mem.is_empty());
}

#[tokio::test]
async fn p7_a_secret_admin_token_is_refused_on_the_main_listener() {
    ensure_crypto_provider();
    let ring = KeyRing::generate("k1");
    let catalog = Catalog::from_json(&json!({"entries": [{
        "id": "svc", "host": "echo.example.com", "port": 443, "position": "header",
        "base_url_envs": {},
        "credential_ref": {"kind": "Secret", "name": "s", "key": "k"}
    }]}))
    .unwrap()
    .into_servable(&[], None)
    .unwrap();
    let addr = kubeclaw_broker::connect::spawn_test_broker(catalog, ring.clone()).await;
    let w = write_body(None, "acme", Some("v"), None);
    let token = op_token(&ring, "PUT", &w);
    let client = reqwest::Client::new();

    // As the capability token of a credentialed catalog entry.
    let resp = client
        .get(format!("http://{addr}/svc/x"))
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    // On the coordinator-only /verify route.
    let resp = client
        .post(format!("http://{addr}/verify/svc"))
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&json!({"message": "", "signature": ""}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    // The internal route simply does not exist on this listener, whatever header carries the token.
    let resp = client
        .put(format!("http://{addr}/internal/secrets"))
        .header(INTERNAL_TOKEN_HEADER, &token)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&w)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(resp.status().as_u16(), 401 | 403 | 404),
        "got {}",
        resp.status()
    );
}

// ---- backend modes ---------------------------------------------------------------------------

#[tokio::test]
async fn the_file_backend_answers_409_backend_read_only() {
    let h = start_file_backend().await;
    h.mem.set_mode(StoreMode::ReadOnly);
    let (s, b) = h.put(&write_body(None, "acme", Some("v"), None)).await;
    assert_eq!((s, b["code"].clone()), (409, json!("backend_read_only")));
    let (s, b) = h.delete(&write_body(None, "acme", None, None)).await;
    assert_eq!((s, b["code"].clone()), (409, json!("backend_read_only")));
}

#[tokio::test]
async fn store_unavailable_answers_503_changes_nothing_and_recovers() {
    let h = start_default().await;
    let w1 = write_body(None, "acme", Some("v1"), None);
    assert_eq!(h.put(&w1).await.0, 200);
    h.mem.set_mode(StoreMode::Unavailable);
    let w2 = write_body(None, "acme", Some("v2"), None);
    let (s, b) = h.put(&w2).await;
    assert_eq!(
        (s, b["code"].clone()),
        (503, json!("secret_store_unavailable"))
    );
    let (s, b) = h.delete(&write_body(None, "acme", None, None)).await;
    assert_eq!(
        (s, b["code"].clone()),
        (503, json!("secret_store_unavailable"))
    );
    h.mem.set_mode(StoreMode::Ok);
    assert_eq!(
        h.mem.value("shared/acme").as_deref(),
        Some("v1"),
        "the failed write did not apply"
    );
    let (s, b) = h.put(&w2).await;
    assert_eq!((s, b["version"].as_u64()), (200, Some(2)), "{b}");
}

/// R-D: the read-only decision comes from the configured backend, not from the error. A writable backend that
/// refuses a write (`Denied`) is a 403, never `backend_read_only`.
#[tokio::test]
async fn a_denied_write_on_a_writable_backend_is_not_backend_read_only() {
    let h = start_default().await; // kubernetes backend kind
    h.mem.set_mode(StoreMode::ReadOnly); // the store answers Denied
    let (s, b) = h.put(&write_body(None, "acme", Some("v"), None)).await;
    assert_eq!(s, 403, "{b}");
    assert_ne!(b["code"], "backend_read_only");
}

#[tokio::test]
async fn refusal_bodies_follow_the_broker_shape() {
    let h = start_file_backend().await;
    h.mem.set_mode(StoreMode::ReadOnly);
    let w = write_body(None, "acme", Some("v"), None);
    let t = op_token(&h.ring, "PUT", &w);
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, &t)
        .json(&w)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    assert_eq!(resp.headers()["content-type"], "application/json");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["code"], "backend_read_only");
    assert!(v["error"].is_string());

    let h = start_default().await;
    h.mem.set_mode(StoreMode::Unavailable);
    let w = write_body(None, "acme", Some("v"), None);
    let t = op_token(&h.ring, "PUT", &w);
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .header(INTERNAL_TOKEN_HEADER, &t)
        .json(&w)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 503);
    assert_eq!(resp.headers()["content-type"], "application/json");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["code"], "secret_store_unavailable");

    // Every other refusal is opaque plain text (no JSON, no code).
    let resp = h
        .client
        .put(format!("{}/internal/secrets", h.base))
        .json(&w)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    assert!(!resp.headers()["content-type"]
        .to_str()
        .unwrap()
        .contains("json"));
}

// ---- P9 (this surface): no value in any response or log line --------------------------------

#[tokio::test]
async fn no_value_ever_appears_in_a_response_or_a_log_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();
    let h = start_default().await;
    let secret = "distinct-secret-value-9f3a1c";
    let mut bodies = Vec::new();

    let w = write_body(None, "acme", Some(secret), None);
    bodies.push(h.put(&w).await.1.to_string()); // success
                                                // op mismatch (token for another value)
    let t = op_token(
        &h.ring,
        "PUT",
        &write_body(None, "acme", Some("other"), None),
    );
    bodies.push(h.send(Method::PUT, Some(&t), &w).await.1.to_string());
    // replay
    let t = op_token(&h.ring, "PUT", &w);
    h.send(Method::PUT, Some(&t), &w).await;
    bodies.push(h.send(Method::PUT, Some(&t), &w).await.1.to_string());
    // shape refusal with the value present
    let bad = write_body(None, "a/b", Some(secret), None);
    bodies.push(h.put(&bad).await.1.to_string());
    // store failures with the value present
    h.mem.set_mode(StoreMode::Unavailable);
    bodies.push(h.put(&w).await.1.to_string());
    h.mem.set_mode(StoreMode::ReadOnly);
    bodies.push(h.put(&w).await.1.to_string());

    for b in &bodies {
        assert!(
            !b.contains(secret),
            "a response body contained the value: {b}"
        );
    }
    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[before..]
        .join("\n");
    assert!(
        logged.contains("audit internal-secret"),
        "audit lines are written:\n{logged}"
    );
    assert!(logged.contains("decision=allowed") && logged.contains("decision=denied"));
    // The error-path diagnostics go through the same captured sink: prove they were captured too.
    assert!(
        logged.contains("internal write refused") && logged.contains("internal token refused"),
        "diagnostic lines are captured:\n{logged}"
    );
    assert!(
        !logged.contains(secret),
        "a log line contained the value:\n{logged}"
    );
}

// ---- cache invalidation (spec §4.2, §9.2) ---------------------------------------------------

/// Assumes Task 1's `CachedSecretStore::new(inner, ttl)`; adapt the constructor call only if
/// Task 1 spelled it differently.
#[tokio::test]
async fn put_and_delete_through_the_internal_endpoint_invalidate_the_shared_cache() {
    let mem = MemStore::default();
    let cached = Arc::new(CachedSecretStore::new(mem.clone(), Duration::from_secs(60)));
    let h = start(cached.clone(), mem.clone(), KeyRing::generate("k1")).await;
    let loc = SecretLocator::Managed {
        owner: SecretOwner::Shared,
        key: "acme".to_string(),
    };

    assert_eq!(
        h.put(&write_body(None, "acme", Some("v1"), None)).await.0,
        200
    );
    assert_eq!(cached.get(&loc).await.unwrap().value.as_str(), "v1");
    assert_eq!(cached.get(&loc).await.unwrap().value.as_str(), "v1");
    assert_eq!(
        mem.inner.gets.load(Ordering::SeqCst),
        1,
        "the second read was a cache hit"
    );

    assert_eq!(
        h.put(&write_body(None, "acme", Some("v2"), None)).await.0,
        200
    );
    assert_eq!(
        cached.get(&loc).await.unwrap().value.as_str(),
        "v2",
        "the own write invalidated the cached v1"
    );

    assert_eq!(h.delete(&write_body(None, "acme", None, None)).await.0, 204);
    assert!(matches!(cached.get(&loc).await, Err(SecretError::NotFound)));
}

#[tokio::test]
async fn per_user_values_are_never_served_from_the_cache() {
    let mem = MemStore::default();
    let cached = Arc::new(CachedSecretStore::new(mem.clone(), Duration::from_secs(60)));
    let h = start(cached.clone(), mem.clone(), KeyRing::generate("k1")).await;
    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4().to_string();
    let w = write_body(
        Some(owner),
        &svc,
        Some("sk-u"),
        Some(("api.acme.test", 443)),
    );
    assert_eq!(h.put(&w).await.0, 200);
    let loc = SecretLocator::Managed {
        owner: SecretOwner::User(owner),
        key: svc,
    };
    for _ in 0..3 {
        assert_eq!(cached.get(&loc).await.unwrap().value.as_str(), "sk-u");
    }
    assert_eq!(
        mem.inner.gets.load(Ordering::SeqCst),
        3,
        "every per-user read reached the backend"
    );
}
