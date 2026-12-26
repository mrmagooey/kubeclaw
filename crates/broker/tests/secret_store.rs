//! The broker's static-entry secret reads go through the async `SecretStore` trait with typed locators and typed
//! errors. `/verify/{id}` is the one static route with no upstream to dial, so it exercises the whole read path
//! (catalog ref -> locator -> store -> value) through the real router with nothing mocked but the store itself.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use base64::Engine;
use hmac::{Hmac, Mac};
use kubeclaw_broker::proxy::{build_router, AppState};
use kubeclaw_broker::{
    CachedSecretStore, Catalog, CredentialId, ExternalRef, FileSecretStore, KeyRing, SecretError,
    SecretLocator, SecretStore, StoredSecret,
};
use sha2::Sha256;
use tower::ServiceExt;
use zeroize::Zeroizing;

#[derive(Clone)]
enum Mode {
    Value(&'static str),
    NotFound,
    Unavailable,
}

/// A store that records every locator it is asked for and answers from a switchable mode.
struct Recording {
    seen: Mutex<Vec<SecretLocator>>,
    mode: Mutex<Mode>,
}

impl Recording {
    fn new(mode: Mode) -> Arc<Self> {
        Arc::new(Recording {
            seen: Mutex::new(vec![]),
            mode: Mutex::new(mode),
        })
    }
    fn set(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }
    fn seen(&self) -> Vec<SecretLocator> {
        self.seen.lock().unwrap().clone()
    }
}

/// Lets a `CachedSecretStore` wrap a store the test still holds a handle to.
struct Handle(Arc<Recording>);

#[async_trait]
impl SecretStore for Handle {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.0.seen.lock().unwrap().push(r.clone());
        let mode = self.0.mode.lock().unwrap().clone();
        match mode {
            Mode::Value(v) => Ok(StoredSecret {
                value: Zeroizing::new(v.to_string()),
                binding: None,
            }),
            Mode::NotFound => Err(SecretError::NotFound),
            Mode::Unavailable => Err(SecretError::Unavailable("backend down".into())),
        }
    }
    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }
    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

fn verify_catalog(credential_ref: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"entries": [{
        "id": "v", "algorithm": "hmac_sha256", "credential_ref": credential_ref
    }]})
}

fn app(catalog_json: serde_json::Value, store: Arc<dyn SecretStore>) -> (axum::Router, KeyRing) {
    let catalog = Catalog::from_json(&catalog_json)
        .unwrap()
        .into_servable(&[], None)
        .unwrap();
    let keyring = KeyRing::generate("k1");
    let (http_builder, static_pins) =
        kubeclaw_broker::proxy::hardened_client_builder_pinned(&[], None);
    let state = Arc::new(AppState {
        catalog,
        keyring: keyring.clone(),
        secrets: store,
        http: http_builder.build().unwrap(),
        static_pins,
        internal_ranges: vec![],
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::client_config_with_roots(
            rustls::RootCertStore::empty(),
        ),
        dynamic: None,
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    (build_router(state), keyring)
}

fn hmac_hex(secret: &str, message: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// POST /verify/v with a signature made under `signing_secret`; returns (status, body text).
async fn verify(
    app: &axum::Router,
    keyring: &KeyRing,
    signing_secret: &str,
) -> (StatusCode, String) {
    let token = keyring
        .mint(
            "coordinator",
            "coordinator",
            &[CredentialId("v".into())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let message = b"v0:1700000000:body";
    let body = serde_json::json!({
        "message": base64::engine::general_purpose::STANDARD.encode(message),
        "signature": hmac_hex(signing_secret, message),
    });
    let req = Request::builder()
        .method("POST")
        .uri("/verify/v")
        .header(kubeclaw_proto::TOKEN_HEADER, token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn legacy_secret_and_file_kinds_read_through_the_file_store_and_are_never_cached() {
    for kind in ["Secret", "file"] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("creds")).unwrap();
        let file = dir.path().join("creds").join("signing");
        std::fs::write(&file, "v1\n").unwrap();
        let store = CachedSecretStore::new(
            FileSecretStore {
                base_dir: dir.path().to_path_buf(),
            },
            Duration::from_secs(60),
        );
        let (router, keyring) = app(
            verify_catalog(serde_json::json!({"kind": kind, "name": "creds", "key": "signing"})),
            Arc::new(store),
        );
        let (status, body) = verify(&router, &keyring, "v1").await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"valid":true}"#),
            "{kind}"
        );

        // A mounted Secret rotates under the broker: the next request must see the new file content immediately.
        std::fs::write(&file, "v2\n").unwrap();
        let (status, body) = verify(&router, &keyring, "v2").await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"valid":true}"#),
            "{kind} after rotation"
        );
        let (_, stale) = verify(&router, &keyring, "v1").await;
        assert_eq!(
            stale, r#"{"valid":false}"#,
            "{kind}: the old value must no longer verify"
        );
    }
}

#[tokio::test]
async fn k8s_and_vault_refs_reach_the_store_as_external_locators() {
    let rec = Recording::new(Mode::Value("s3"));
    let (router, keyring) = app(
        verify_catalog(serde_json::json!({"kind": "k8s", "name": "ext-creds", "key": "token"})),
        Arc::new(Handle(rec.clone())),
    );
    let (status, body) = verify(&router, &keyring, "s3").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, r#"{"valid":true}"#)
    );
    assert_eq!(
        rec.seen(),
        vec![SecretLocator::External(ExternalRef::K8s {
            name: "ext-creds".into(),
            key: "token".into()
        })]
    );

    let rec = Recording::new(Mode::Value("s3"));
    let (router, keyring) = app(
        verify_catalog(
            serde_json::json!({"kind": "vault", "path": "kv/team/slack", "field": "signing"}),
        ),
        Arc::new(Handle(rec.clone())),
    );
    let (status, _) = verify(&router, &keyring, "s3").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        rec.seen(),
        vec![SecretLocator::External(ExternalRef::Vault {
            path: "kv/team/slack".into(),
            field: "signing".into()
        })]
    );
}

#[tokio::test]
async fn the_file_backend_refuses_an_external_ref_with_the_generic_502() {
    let dir = tempfile::tempdir().unwrap();
    let (router, keyring) = app(
        verify_catalog(serde_json::json!({"kind": "k8s", "name": "ext-creds", "key": "token"})),
        Arc::new(FileSecretStore {
            base_dir: dir.path().to_path_buf(),
        }),
    );
    let (status, body) = verify(&router, &keyring, "anything").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        body, "secret unavailable",
        "the public body names nothing about the ref"
    );
}

#[tokio::test]
async fn not_found_keeps_the_unchanged_generic_502() {
    let rec = Recording::new(Mode::NotFound);
    let (router, keyring) = app(
        verify_catalog(serde_json::json!({"kind": "k8s", "name": "ext-creds", "key": "token"})),
        Arc::new(Handle(rec)),
    );
    let (status, body) = verify(&router, &keyring, "x").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body, "secret unavailable");
}

#[tokio::test]
async fn unavailable_is_503_secret_store_unavailable_is_never_cached_and_recovers() {
    let rec = Recording::new(Mode::Unavailable);
    let cached = CachedSecretStore::new(Handle(rec.clone()), Duration::from_secs(60));
    let (router, keyring) = app(
        verify_catalog(serde_json::json!({"kind": "k8s", "name": "ext-creds", "key": "token"})),
        Arc::new(cached),
    );
    for _ in 0..2 {
        let (status, body) = verify(&router, &keyring, "x").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let json: serde_json::Value = serde_json::from_str(&body).expect("a coded refusal is JSON");
        assert_eq!(json["code"], "secret_store_unavailable");
        assert_eq!(json["error"], "secret store unavailable");
        assert!(
            !body.contains("backend down"),
            "the backend detail never reaches the client: {body}"
        );
    }
    assert_eq!(
        rec.seen().len(),
        2,
        "an error is never cached: both requests hit the backend"
    );

    rec.set(Mode::Value("back"));
    let (status, body) = verify(&router, &keyring, "back").await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, r#"{"valid":true}"#)
    );
}

#[tokio::test]
async fn an_external_value_is_fetched_once_within_the_ttl() {
    let rec = Recording::new(Mode::Value("s3"));
    let cached = CachedSecretStore::new(Handle(rec.clone()), Duration::from_secs(60));
    let (router, keyring) = app(
        verify_catalog(serde_json::json!({"kind": "k8s", "name": "ext-creds", "key": "token"})),
        Arc::new(cached),
    );
    for _ in 0..3 {
        let (status, body) = verify(&router, &keyring, "s3").await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, r#"{"valid":true}"#)
        );
    }
    assert_eq!(
        rec.seen().len(),
        1,
        "external values are cached for the TTL"
    );
}
