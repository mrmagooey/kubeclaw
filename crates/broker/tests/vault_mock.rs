//! `VaultSecretStore` against an in-process mock Vault: the exact HTTP the store sends (login
//! body, token header, KV v2 data/metadata endpoints and bodies), token lifecycle, outage and
//! recovery (Review Focus 5), redirects, and that unsafe refs and keys never cause a request.

use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Router;
use kubeclaw_broker::secrets::vault::{VaultAuth, VaultConfig, VaultSecretStore};
use kubeclaw_broker::secrets::{
    ExternalRef, HostBinding, SecretError, SecretLocator, SecretOwner, SecretStore, StoredSecret,
};
use serde_json::{json, Value};
use uuid::Uuid;
use zeroize::Zeroizing;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Up,
    /// Everything answers 503 (sealed / unavailable), login included.
    Down,
    /// Login works, every KV call answers 403 (policy denies).
    PolicyDenied,
    /// Everything answers 307 to somewhere else.
    Redirect,
    /// KV calls answer 500 with the request body echoed back (a hostile or buggy proxy).
    EchoBody,
    /// KV calls answer 200 with a chunked body (no Content-Length) larger than the size cap.
    HugeChunked,
}

type KvEntry = (u64, serde_json::Map<String, Value>);

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    token: Option<String>,
    body: Value,
}

struct Mock {
    kv: Mutex<BTreeMap<String, KvEntry>>,
    seen: Mutex<Vec<Seen>>,
    tokens: Mutex<HashSet<String>>,
    mode: Mutex<Mode>,
    logins: AtomicUsize,
    lease: AtomicU64,
}

impl Mock {
    fn new() -> Arc<Self> {
        Arc::new(Mock {
            kv: Mutex::new(BTreeMap::new()),
            seen: Mutex::new(Vec::new()),
            tokens: Mutex::new(HashSet::new()),
            mode: Mutex::new(Mode::Up),
            logins: AtomicUsize::new(0),
            lease: AtomicU64::new(3600),
        })
    }
    fn set_mode(&self, m: Mode) {
        *self.mode.lock().unwrap() = m;
    }
    fn set_lease(&self, secs: u64) {
        self.lease.store(secs, Ordering::SeqCst);
    }
    fn revoke_tokens(&self) {
        self.tokens.lock().unwrap().clear();
    }
    fn requests(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    fn count(&self, method: &str) -> usize {
        self.requests()
            .iter()
            .filter(|s| s.method == method)
            .count()
    }
    fn logins(&self) -> usize {
        self.logins.load(Ordering::SeqCst)
    }
    /// Seeds `<mount>/<path>` (e.g. `secret/team/db`) as if written out of band.
    fn seed(&self, mount_and_path: &str, fields: Value) {
        let map = fields.as_object().expect("fields is an object").clone();
        self.kv
            .lock()
            .unwrap()
            .insert(mount_and_path.to_string(), (1, map));
    }
    fn stored(&self, mount_and_path: &str) -> Option<KvEntry> {
        self.kv.lock().unwrap().get(mount_and_path).cloned()
    }
}

fn reply(status: StatusCode, body: Value) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

async fn mock_handler(
    State(m): State<Arc<Mock>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let token = headers
        .get("x-vault-token")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let json_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    m.seen.lock().unwrap().push(Seen {
        method: method.to_string(),
        path: path.clone(),
        token: token.clone(),
        body: json_body.clone(),
    });
    let mode = *m.mode.lock().unwrap();
    match mode {
        Mode::Down => {
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"errors": ["Vault is sealed"]}),
            )
        }
        Mode::Redirect => {
            return (
                StatusCode::TEMPORARY_REDIRECT,
                [(header::LOCATION, "http://127.0.0.1:1/elsewhere")],
            )
                .into_response()
        }
        _ => {}
    }
    if path == "/v1/auth/kubernetes/login" {
        if json_body["role"] == "kc-broker" && json_body["jwt"] == "sa-jwt" {
            let n = m.logins.fetch_add(1, Ordering::SeqCst) + 1;
            let t = format!("tok-{n}");
            m.tokens.lock().unwrap().insert(t.clone());
            return reply(
                StatusCode::OK,
                json!({"auth": {"client_token": t, "lease_duration": m.lease.load(Ordering::SeqCst)}}),
            );
        }
        return reply(
            StatusCode::FORBIDDEN,
            json!({"errors": ["permission denied"]}),
        );
    }
    let authed = token
        .as_deref()
        .is_some_and(|t| m.tokens.lock().unwrap().contains(t));
    if !authed || mode == Mode::PolicyDenied {
        return reply(
            StatusCode::FORBIDDEN,
            json!({"errors": ["permission denied"]}),
        );
    }
    if mode == Mode::HugeChunked {
        let chunks = (0..40).map(|_| Ok::<_, std::io::Error>(Bytes::from(vec![b'a'; 64 * 1024])));
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .body(axum::body::Body::from_stream(futures_util::stream::iter(
                chunks,
            )))
            .unwrap();
    }
    if mode == Mode::EchoBody {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&body).to_string(),
        )
            .into_response();
    }
    let rest = path.strip_prefix("/v1/").unwrap_or("");
    if let Some((mount, p)) = rest.split_once("/data/") {
        let key = format!("{mount}/{p}");
        let mut kv = m.kv.lock().unwrap();
        return match method {
            Method::GET => match kv.get(&key) {
                Some((v, data)) => reply(
                    StatusCode::OK,
                    json!({"data": {"data": data, "metadata": {"version": v}}}),
                ),
                None => reply(StatusCode::NOT_FOUND, json!({"errors": []})),
            },
            Method::POST => {
                let fields = json_body["data"].as_object().cloned().unwrap_or_default();
                let version = kv.get(&key).map(|(v, _)| v + 1).unwrap_or(1);
                kv.insert(key, (version, fields));
                reply(StatusCode::OK, json!({"data": {"version": version}}))
            }
            _ => reply(StatusCode::METHOD_NOT_ALLOWED, json!({"errors": []})),
        };
    }
    if let Some((mount, p)) = rest.split_once("/metadata/") {
        if method == Method::DELETE {
            m.kv.lock().unwrap().remove(&format!("{mount}/{p}"));
            return StatusCode::NO_CONTENT.into_response();
        }
    }
    reply(StatusCode::NOT_FOUND, json!({"errors": []}))
}

async fn start_mock() -> (SocketAddr, Arc<Mock>) {
    let mock = Mock::new();
    let app = Router::new()
        .fallback(mock_handler)
        .with_state(mock.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, mock)
}

fn config(addr: SocketAddr, jwt: &Path) -> VaultConfig {
    VaultConfig {
        addr: format!("http://{addr}"),
        auth: VaultAuth::Kubernetes {
            role: "kc-broker".to_string(),
            jwt_path: jwt.to_path_buf(),
        },
        kv_mount: "secret".to_string(),
        prefix: "kubeclaw".to_string(),
        ca_bundle_pem: None,
        timeout: Duration::from_secs(5),
    }
}

struct Env {
    store: VaultSecretStore,
    mock: Arc<Mock>,
    _jwt: tempfile::NamedTempFile,
}

async fn setup() -> Env {
    ensure_crypto_provider();
    let (addr, mock) = start_mock().await;
    let jwt = tempfile::NamedTempFile::new().unwrap();
    // A trailing newline, as a projected service account token file may have one.
    std::fs::write(jwt.path(), "sa-jwt\n").unwrap();
    let store = VaultSecretStore::new(config(addr, jwt.path())).unwrap();
    Env {
        store,
        mock,
        _jwt: jwt,
    }
}

fn secret(v: &str) -> StoredSecret {
    StoredSecret {
        value: Zeroizing::new(v.to_string()),
        binding: None,
    }
}
fn bound(v: &str, host: &str, port: u16) -> StoredSecret {
    StoredSecret {
        value: Zeroizing::new(v.to_string()),
        binding: Some(HostBinding {
            host: host.to_string(),
            port,
        }),
    }
}
fn shared(key: &str) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::Shared,
        key: key.to_string(),
    }
}
fn user(owner: Uuid, key: &str) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::User(owner),
        key: key.to_string(),
    }
}
fn ext(path: &str, field: &str) -> SecretLocator {
    SecretLocator::External(ExternalRef::Vault {
        path: path.to_string(),
        field: field.to_string(),
    })
}

#[tokio::test]
async fn login_sends_the_role_and_the_trimmed_jwt_then_every_call_carries_the_token() {
    let env = setup().await;
    env.store
        .put(&shared("acme"), &secret("sk-1"))
        .await
        .unwrap();
    let reqs = env.mock.requests();
    assert_eq!(reqs[0].method, "POST");
    assert_eq!(reqs[0].path, "/v1/auth/kubernetes/login");
    assert_eq!(reqs[0].body, json!({"role": "kc-broker", "jwt": "sa-jwt"}));
    assert_eq!(reqs[0].token, None, "the login itself carries no token");
    assert_eq!(reqs[1].token.as_deref(), Some("tok-1"));
}

#[tokio::test]
async fn the_token_is_reused_until_vault_rejects_it() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    for _ in 0..3 {
        assert_eq!(env.store.get(&loc).await.unwrap().value.as_str(), "sk-1");
    }
    assert_eq!(env.mock.logins(), 1, "one login serves every call");
}

#[tokio::test]
async fn a_403_causes_exactly_one_relogin_and_the_call_then_succeeds() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    env.mock.revoke_tokens(); // the token expired / was revoked server-side
    assert_eq!(env.store.get(&loc).await.unwrap().value.as_str(), "sk-1");
    assert_eq!(env.mock.logins(), 2);
}

#[tokio::test]
async fn a_persistent_403_is_unavailable_not_denied_and_retries_exactly_once() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    env.mock.set_mode(Mode::PolicyDenied);
    let gets_before = env.mock.count("GET");
    let err = env.store.get(&loc).await.expect_err("policy denies");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
    assert_eq!(
        env.mock.count("GET") - gets_before,
        2,
        "first try plus one retry, no more"
    );
    assert!(matches!(
        env.store.put(&loc, &secret("sk-2")).await,
        Err(SecretError::Unavailable(_))
    ));
    assert!(matches!(
        env.store.delete(&loc).await,
        Err(SecretError::Unavailable(_))
    ));
}

#[tokio::test]
async fn managed_secrets_use_the_kv_v2_endpoints_fields_and_versions() {
    let env = setup().await;
    let acme = shared("acme");
    assert_eq!(env.store.put(&acme, &secret("sk-1")).await.unwrap(), 1);
    let post = env
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|s| s.method == "POST" && s.path.contains("/data/"))
        .unwrap();
    assert_eq!(post.path, "/v1/secret/data/kubeclaw/shared/acme");
    assert_eq!(
        post.body,
        json!({"data": {"value": "sk-1"}}),
        "a shared secret has no host/port"
    );

    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4().to_string();
    let loc = user(owner, &svc);
    assert_eq!(
        env.store
            .put(&loc, &bound("sk-u", "api.acme.test", 443))
            .await
            .unwrap(),
        1
    );
    let post = env
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|s| s.method == "POST" && s.path.contains("/data/"))
        .unwrap();
    assert_eq!(
        post.path,
        format!("/v1/secret/data/kubeclaw/users/{owner}/{svc}")
    );
    assert_eq!(
        post.body,
        json!({"data": {"value": "sk-u", "host": "api.acme.test", "port": "443"}})
    );
    let got = env.store.get(&loc).await.unwrap();
    assert_eq!(got.value.as_str(), "sk-u");
    assert_eq!(
        got.binding,
        Some(HostBinding {
            host: "api.acme.test".to_string(),
            port: 443
        })
    );
    assert_eq!(
        env.store
            .put(&loc, &bound("sk-u2", "api.acme.test", 443))
            .await
            .unwrap(),
        2
    );

    // Delete goes to the metadata endpoint (all versions) and is idempotent.
    env.store.delete(&acme).await.unwrap();
    let del = env
        .mock
        .requests()
        .into_iter()
        .rev()
        .find(|s| s.method == "DELETE")
        .unwrap();
    assert_eq!(del.path, "/v1/secret/metadata/kubeclaw/shared/acme");
    env.store.delete(&acme).await.unwrap();
    assert!(matches!(
        env.store.get(&acme).await,
        Err(SecretError::NotFound)
    ));
    assert!(env.mock.stored("secret/kubeclaw/shared/acme").is_none());
}

#[tokio::test]
async fn missing_secret_missing_field_and_wrong_field_type_are_distinguished() {
    let env = setup().await;
    env.mock
        .seed("secret/team/db", json!({"other": "x", "n": 5}));
    assert!(matches!(
        env.store.get(&ext("secret/team/absent", "password")).await,
        Err(SecretError::NotFound)
    ));
    assert!(matches!(
        env.store.get(&ext("secret/team/db", "password")).await,
        Err(SecretError::NotFound)
    ));
    assert!(matches!(
        env.store.get(&ext("secret/team/db", "n")).await,
        Err(SecretError::Unavailable(_))
    ));
    assert_eq!(
        env.store
            .get(&ext("secret/team/db", "other"))
            .await
            .unwrap()
            .value
            .as_str(),
        "x"
    );
}

#[tokio::test]
async fn p5_external_ref_inside_the_managed_area_is_denied_without_any_request() {
    let env = setup().await;
    // A managed value exists, so a successful read would be observable.
    env.store
        .put(&shared("acme"), &secret("managed-value"))
        .await
        .unwrap();
    let before = env.mock.requests().len();
    for path in [
        "secret/kubeclaw/shared/acme",
        "SECRET/KubeClaw/shared/acme",
        "secret/data/kubeclaw/shared/acme",
        "secret/metadata/kubeclaw/shared/acme",
        "secret//kubeclaw/shared/acme",
        "secret/team/../kubeclaw/shared/acme",
        "secret/kubeclaw",
    ] {
        let r = env.store.get(&ext(path, "value")).await;
        assert!(matches!(r, Err(SecretError::Denied)), "{path}");
    }
    assert_eq!(
        env.mock.requests().len(),
        before,
        "refused before any HTTP request"
    );

    // Positive control: a ref outside the area is read, from its own mount and path.
    env.mock.seed("secret/team/db", json!({"password": "p4ss"}));
    let got = env
        .store
        .get(&ext("secret/team/db", "password"))
        .await
        .unwrap();
    assert_eq!(got.value.as_str(), "p4ss");
    assert_eq!(got.binding, None);
    let last = env.mock.requests().into_iter().last().unwrap();
    assert_eq!(last.path, "/v1/secret/data/team/db");
    // A ref on another mount is read from that mount.
    env.mock.seed("kv2/app/creds", json!({"token": "t0k"}));
    assert_eq!(
        env.store
            .get(&ext("kv2/app/creds", "token"))
            .await
            .unwrap()
            .value
            .as_str(),
        "t0k"
    );
    assert_eq!(
        env.mock.requests().into_iter().last().unwrap().path,
        "/v1/kv2/data/app/creds"
    );
}

#[tokio::test]
async fn external_refs_are_read_only() {
    let env = setup().await;
    env.mock.seed("secret/team/db", json!({"password": "p4ss"}));
    let r = ext("secret/team/db", "password");
    assert!(matches!(
        env.store.put(&r, &secret("x")).await,
        Err(SecretError::Denied)
    ));
    assert!(matches!(
        env.store.delete(&r).await,
        Err(SecretError::Denied)
    ));
    assert_eq!(env.mock.stored("secret/team/db").unwrap().0, 1, "untouched");
}

#[tokio::test]
async fn p4_user_paths_come_from_the_owner_and_unsafe_keys_make_no_request() {
    let env = setup().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let svc = Uuid::new_v4().to_string();
    env.store
        .put(&user(a, &svc), &bound("a-secret", "a.test", 443))
        .await
        .unwrap();
    env.store
        .put(&user(b, &svc), &bound("b-secret", "b.test", 443))
        .await
        .unwrap();
    assert_eq!(
        env.store.get(&user(a, &svc)).await.unwrap().value.as_str(),
        "a-secret"
    );
    assert_eq!(
        env.store.get(&user(b, &svc)).await.unwrap().value.as_str(),
        "b-secret"
    );
    let posts: Vec<String> = env
        .mock
        .requests()
        .into_iter()
        .filter(|s| s.method == "POST" && s.path.contains("/data/"))
        .map(|s| s.path)
        .collect();
    assert_eq!(
        posts,
        vec![
            format!("/v1/secret/data/kubeclaw/users/{a}/{svc}"),
            format!("/v1/secret/data/kubeclaw/users/{b}/{svc}"),
        ]
    );
    let before = env.mock.requests().len();
    for bad in ["", "..", "a/b", "a/../b", "x y", "k\n"] {
        assert!(
            matches!(env.store.get(&user(a, bad)).await, Err(SecretError::Denied)),
            "{bad:?}"
        );
        assert!(matches!(
            env.store
                .put(&user(a, bad), &bound("v", "h.test", 443))
                .await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(
            env.store.delete(&shared(bad)).await,
            Err(SecretError::Denied)
        ));
    }
    assert_eq!(
        env.mock.requests().len(),
        before,
        "no request for an unsafe key"
    );
}

#[tokio::test]
async fn user_writes_require_a_binding_and_shared_writes_forbid_one() {
    let env = setup().await;
    let u = user(Uuid::new_v4(), &Uuid::new_v4().to_string());
    assert!(matches!(
        env.store.put(&u, &secret("v")).await,
        Err(SecretError::Denied)
    ));
    assert!(matches!(
        env.store.put(&u, &bound("v", "", 443)).await,
        Err(SecretError::Denied)
    ));
    assert!(matches!(
        env.store.put(&u, &bound("v", "h.test", 0)).await,
        Err(SecretError::Denied)
    ));
    assert!(matches!(
        env.store
            .put(&shared("acme"), &bound("v", "h.test", 443))
            .await,
        Err(SecretError::Denied)
    ));
    assert!(env.mock.requests().is_empty(), "refused before login");
}

#[tokio::test]
async fn a_user_secret_with_a_missing_or_garbled_binding_fails_closed() {
    let env = setup().await;
    let owner = Uuid::new_v4();
    for (i, fields) in [
        json!({"value": "sk", "host": "api.acme.test", "port": "not-a-port"}),
        json!({"value": "sk", "host": "api.acme.test"}),
        json!({"value": "sk", "port": "443"}),
        json!({"value": "sk", "host": "", "port": "443"}),
        json!({"value": "sk", "host": "api.acme.test", "port": "0"}),
        json!({"value": "sk"}),
    ]
    .into_iter()
    .enumerate()
    {
        let svc = format!("svc-{i}");
        env.mock
            .seed(&format!("secret/kubeclaw/users/{owner}/{svc}"), fields);
        let err = env
            .store
            .get(&user(owner, &svc))
            .await
            .expect_err("must not be served");
        assert!(matches!(err, SecretError::Unavailable(_)), "{i}: {err:?}");
        assert!(!format!("{err:?}").contains("sk\""), "{err:?}");
    }
}

#[tokio::test]
async fn a_shared_secret_carries_no_binding_even_if_the_fields_exist() {
    let env = setup().await;
    env.mock.seed(
        "secret/kubeclaw/shared/acme",
        json!({"value": "sk", "host": "h.test", "port": "443"}),
    );
    assert_eq!(env.store.get(&shared("acme")).await.unwrap().binding, None);
}

#[tokio::test]
async fn an_empty_value_is_refused_before_any_request() {
    let env = setup().await;
    assert!(matches!(
        env.store.put(&shared("acme"), &secret("")).await,
        Err(SecretError::Denied)
    ));
    assert!(matches!(
        env.store
            .put(&user(Uuid::new_v4(), "svc"), &bound("", "h.test", 443))
            .await,
        Err(SecretError::Denied)
    ));
    assert!(env.mock.requests().is_empty());
}

#[tokio::test]
async fn file_locators_and_foreign_external_refs_are_denied_without_a_request() {
    let env = setup().await;
    let file = SecretLocator::File {
        name: "n".into(),
        key: "k".into(),
    };
    let k8s = SecretLocator::External(ExternalRef::K8s {
        name: "n".into(),
        key: "k".into(),
    });
    for l in [&file, &k8s] {
        assert!(matches!(env.store.get(l).await, Err(SecretError::Denied)));
        assert!(matches!(
            env.store.put(l, &secret("x")).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(
            env.store.delete(l).await,
            Err(SecretError::Denied)
        ));
    }
    assert!(env.mock.requests().is_empty());
}

/// Fixed-text errors: nothing a Vault response says (here a hostile 503 body) reaches the error.
#[tokio::test]
async fn error_text_never_contains_the_vault_response_body() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("seed")).await.unwrap();
    env.mock.set_mode(Mode::Down); // body: {"errors": ["Vault is sealed"]}
    let err = env.store.get(&loc).await.expect_err("down");
    for text in [err.to_string(), format!("{err:?}")] {
        assert!(!text.contains("sealed"), "{text}");
        assert!(!text.contains("Vault is"), "{text}");
        assert!(!text.contains("tok-"), "{text}");
        assert!(text.contains("503"), "{text}");
    }
    env.mock.set_mode(Mode::PolicyDenied); // body: permission denied
    let err = env.store.get(&loc).await.expect_err("denied");
    assert!(!err.to_string().contains("permission denied"), "{err}");
}

/// Review Focus 5. Vault goes away mid-run: every operation answers Unavailable (the broker maps
/// that to 503 `secret_store_unavailable`, the admin write to an error), the store never serves
/// the previously stored per-user value, a failed write is not partially applied, and the very
/// next call after Vault returns works with no manual intervention.
#[tokio::test]
async fn vault_unavailable_then_recovers() {
    let env = setup().await;
    let owner = Uuid::new_v4();
    let svc = Uuid::new_v4().to_string();
    let loc = user(owner, &svc);
    env.store
        .put(&loc, &bound("k1", "api.acme.test", 443))
        .await
        .unwrap();
    assert_eq!(env.store.get(&loc).await.unwrap().value.as_str(), "k1");

    env.mock.set_mode(Mode::Down);
    let gets_before = env.mock.count("GET");
    for _ in 0..3 {
        let err = env.store.get(&loc).await.expect_err("Vault is down");
        assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
        assert!(
            !format!("{err:?}").contains("k1"),
            "the old value is never served or echoed"
        );
    }
    assert_eq!(
        env.mock.count("GET") - gets_before,
        3,
        "every get really went to Vault: no cache"
    );
    assert!(matches!(
        env.store
            .put(&loc, &bound("k2", "api.acme.test", 443))
            .await,
        Err(SecretError::Unavailable(_))
    ));
    assert!(matches!(
        env.store.delete(&loc).await,
        Err(SecretError::Unavailable(_))
    ));

    env.mock.set_mode(Mode::Up);
    let got = env.store.get(&loc).await.unwrap();
    assert_eq!(
        got.value.as_str(),
        "k1",
        "the failed put did not partially apply"
    );
    assert_eq!(
        env.store
            .put(&loc, &bound("k3", "api.acme.test", 443))
            .await
            .unwrap(),
        2,
        "writes work again and the version continues"
    );

    // A token that expired DURING the outage is replaced by a fresh login afterwards.
    env.mock.revoke_tokens();
    env.mock.set_mode(Mode::Down);
    assert!(matches!(
        env.store.get(&loc).await,
        Err(SecretError::Unavailable(_))
    ));
    env.mock.set_mode(Mode::Up);
    assert_eq!(env.store.get(&loc).await.unwrap().value.as_str(), "k3");
}

#[tokio::test]
async fn connection_refused_is_unavailable() {
    ensure_crypto_provider();
    let closed = std::net::SocketAddr::from((
        [127, 0, 0, 1],
        kubeclaw_broker::envoy::testkit::closed_port(),
    ));
    let jwt = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(jwt.path(), "sa-jwt").unwrap();
    let store = VaultSecretStore::new(config(closed, jwt.path())).unwrap();
    let started = std::time::Instant::now();
    let err = store
        .get(&shared("acme"))
        .await
        .expect_err("nothing listens");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn an_unreadable_token_source_is_unavailable() {
    ensure_crypto_provider();
    let (addr, _mock) = start_mock().await;
    let store = VaultSecretStore::new(config(addr, Path::new("/nonexistent/sa-token"))).unwrap();
    let err = store.get(&shared("acme")).await.expect_err("no jwt");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
}

#[tokio::test]
async fn redirects_are_never_followed() {
    let env = setup().await;
    env.mock.set_mode(Mode::Redirect);
    let err = env
        .store
        .get(&shared("acme"))
        .await
        .expect_err("a 307 is not a secret");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
    assert_eq!(
        env.mock.requests().len(),
        1,
        "the redirect target was never contacted"
    );
}

#[tokio::test]
async fn a_500_that_echoes_the_request_never_leaks_the_value_into_the_error() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("seed")).await.unwrap(); // log in first
    env.mock.set_mode(Mode::EchoBody);
    let err = env
        .store
        .put(&loc, &secret("super-secret-value-123"))
        .await
        .expect_err("500");
    assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
    assert!(
        !format!("{err:?}").contains("super-secret-value-123"),
        "{err:?}"
    );
    assert!(!err.to_string().contains("super-secret-value-123"));
}

/// Single-flight re-login: the token dies server-side, 20 calls race, exactly one new login.
#[tokio::test]
async fn single_flight_relogin_under_concurrency() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    assert_eq!(env.mock.logins(), 1);
    env.mock.revoke_tokens();
    let results = futures_util::future::join_all((0..20).map(|_| env.store.get(&loc))).await;
    for r in results {
        assert_eq!(r.unwrap().value.as_str(), "sk-1");
    }
    assert_eq!(
        env.mock.logins(),
        2,
        "exactly one additional login for 20 concurrent gets"
    );
}

/// The login's lease drives a proactive refresh at 80% of the lease.
#[tokio::test]
async fn a_short_lease_is_refreshed_at_eighty_percent() {
    let env = setup().await;
    env.mock.set_lease(2); // renew after 1.6 s
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    env.store.get(&loc).await.unwrap();
    assert_eq!(env.mock.logins(), 1, "still fresh");
    tokio::time::sleep(Duration::from_millis(1800)).await;
    env.store.get(&loc).await.unwrap();
    assert_eq!(
        env.mock.logins(),
        2,
        "the lease passed 80%: re-login before the call"
    );
}

/// lease_duration 0 means "does not expire": no refresh-driven login, however long we wait.
#[tokio::test]
async fn a_zero_lease_is_never_refreshed_proactively() {
    let env = setup().await;
    env.mock.set_lease(0);
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        env.store.get(&loc).await.unwrap();
    }
    assert_eq!(env.mock.logins(), 1);
}

/// lease_duration 1: 80% of 1 s truncates to 0 s in integer arithmetic, so the token is stale
/// the moment it is cached and EVERY call logs in again. Bounded (one login per call, never a
/// loop within a call), no panic, no overflow; a pathological lease is also safe.
#[tokio::test]
async fn a_one_second_lease_relogs_in_per_call_without_looping() {
    let env = setup().await;
    env.mock.set_lease(1);
    let loc = shared("acme");
    env.store.put(&loc, &secret("sk-1")).await.unwrap();
    env.store.get(&loc).await.unwrap();
    env.store.get(&loc).await.unwrap();
    assert_eq!(env.mock.logins(), 3, "one login per call (put, get, get)");
    env.mock.set_lease(u64::MAX);
    env.store.get(&loc).await.unwrap();
    env.store.get(&loc).await.unwrap();
    assert_eq!(
        env.mock.logins(),
        4,
        "a huge lease saturates, logs in once and is then reused"
    );
}

#[tokio::test]
async fn an_oversized_chunked_response_is_refused_while_streaming() {
    let env = setup().await;
    let loc = shared("acme");
    env.store.put(&loc, &secret("seed")).await.unwrap();
    env.mock.set_mode(Mode::HugeChunked);
    let err = env
        .store
        .get(&loc)
        .await
        .expect_err("2.5 MiB body, no Content-Length");
    assert!(
        matches!(&err, SecretError::Unavailable(m) if m.contains("too large")),
        "{err:?}"
    );
}

fn store_with_bundle(pem: &[u8]) -> anyhow::Result<VaultSecretStore> {
    ensure_crypto_provider();
    VaultSecretStore::new(VaultConfig {
        addr: "https://vault.example.com:8200".to_string(),
        auth: VaultAuth::TokenFile {
            path: "/tmp/token".into(),
        },
        kv_mount: "secret".to_string(),
        prefix: "kubeclaw".to_string(),
        ca_bundle_pem: Some(pem.to_vec()),
        timeout: Duration::from_secs(5),
    })
}

#[test]
fn a_garbage_or_empty_ca_bundle_is_refused_at_construction() {
    for bad in [
        &b"this is not pem"[..],
        b"",
        b"-----BEGIN CERTIFICATE-----\nzzzz\n-----END CERTIFICATE-----\n",
    ] {
        assert!(
            store_with_bundle(bad).is_err(),
            "{:?}",
            String::from_utf8_lossy(bad)
        );
    }
}

/// With a valid bundle the client is built with the built-in roots OFF (`ca_pinned`). What is
/// observable without a TLS server: the store reports pinning, and a store without a bundle does not.
#[test]
fn a_ca_bundle_pins_trust_to_itself() {
    let cert = rcgen::generate_simple_self_signed(vec!["vault.example.com".to_string()]).unwrap();
    let store = store_with_bundle(cert.cert.pem().as_bytes()).unwrap();
    assert!(store.ca_pinned());
    ensure_crypto_provider();
    let plain = VaultSecretStore::new(VaultConfig {
        addr: "https://vault.example.com:8200".to_string(),
        auth: VaultAuth::TokenFile {
            path: "/tmp/token".into(),
        },
        kv_mount: "secret".to_string(),
        prefix: "kubeclaw".to_string(),
        ca_bundle_pem: None,
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    assert!(!plain.ca_pinned());
}
