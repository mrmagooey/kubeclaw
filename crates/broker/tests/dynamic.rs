//! Integration: the dynamic-service route (`/s/<uuid>`) end to end. A real TLS
//! upstream whose certificate is issued by a throwaway test CA for
//! `api.acme.test` (trusted only by the dynamic client under test via
//! `extra_roots_pem`), a real broker router, a real `reqwest` client acting as
//! the workload, and a scripted async `SecretStore` that records every read so
//! tests can prove the store was (or was not) consulted.
//!
//! DNS is faked with `HostMapResolver`: `api.acme.test` resolves to this host's
//! non-loopback address (loopback is denied unconditionally, exactly as in
//! tests/proxy.rs), which the boundary policy's `allow_private_cidrs` opens as a
//! /32 when that address is private/shared space.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, Uri};
use axum::response::{IntoResponse, Json};
use kubeclaw_broker::dynamic::{private_shared_space, DynamicEgress, HostMapResolver};
use kubeclaw_broker::proxy::{build_router, AppState};
use kubeclaw_broker::secrets::{
    parse_external_ref, HostBinding, SecretError, SecretLocator, SecretOwner, SecretStore,
    StoredSecret,
};
use kubeclaw_broker::service_policy::ServicePolicy;
use kubeclaw_broker::token::{Claims, ServicePosition, SvcDescriptor, SvcSecret, TYP_BROKER};
use kubeclaw_broker::USER_CREDENTIAL_TTL;
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialPosition, Destination, KeyRing, SecretRef, UpstreamScheme,
};
use reqwest::{Method, StatusCode};
use uuid::Uuid;
use zeroize::Zeroizing;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// A real, routable, non-loopback local IPv4 address (see tests/proxy.rs's
/// `local_non_loopback_ipv4` for why; same technique, same limitation: needs one
/// outbound-capable route).
fn local_non_loopback_ipv4() -> Ipv4Addr {
    static ADDR: std::sync::OnceLock<Ipv4Addr> = std::sync::OnceLock::new();
    *ADDR.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        socket
            .connect("8.8.8.8:80")
            .expect("these tests need one outbound-routable non-loopback interface");
        match socket.local_addr().unwrap().ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => panic!("expected an IPv4 local address"),
        }
    })
}

// ---- PKI + TLS upstream -----------------------------------------------------

struct Pki {
    ca_pem: String,
    cert_pem: String,
    key_pem: String,
}

fn make_pki() -> Pki {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "kubeclaw dynamic test ca");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec![
        "api.acme.test".to_string(),
        "evil.acme.test".to_string(),
    ])
    .unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    Pki {
        ca_pem: ca.pem(),
        cert_pem: leaf.pem(),
        key_pem: leaf_key.serialize_pem(),
    }
}

/// Echoes what the upstream received. `redirect_to` turns every request into a
/// `302 Location: <redirect_to>`. Returns the bound address and a hit counter.
async fn spawn_tls_upstream(
    pki: &Pki,
    redirect_to: Option<String>,
) -> (SocketAddr, Arc<AtomicUsize>) {
    ensure_crypto_provider();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        pki.cert_pem.clone().into_bytes(),
        pki.key_pem.clone().into_bytes(),
    )
    .await
    .unwrap();
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // Served on this listener, never released and bound again: a parallel test could take the port in between.
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_handler = hits.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let hits = hits_for_handler.clone();
        let redirect_to = redirect_to.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            if let Some(target) = redirect_to {
                return (axum::http::StatusCode::FOUND, [(header::LOCATION, target)])
                    .into_response();
            }
            let received: serde_json::Map<String, serde_json::Value> = headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        serde_json::Value::String(v.to_str().unwrap_or("").to_string()),
                    )
                })
                .collect();
            Json(serde_json::json!({
                "path": uri.path(),
                "query": uri.query(),
                "body": String::from_utf8_lossy(&body).to_string(),
                "headers": received,
            }))
            .into_response()
        }
    });
    tokio::spawn(async move {
        axum_server::from_tcp_rustls(listener, config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, hits)
}

// ---- scripted async SecretStore ------------------------------------------------

#[derive(Default)]
struct ScriptedStore {
    entries: Mutex<Vec<(SecretLocator, String, Option<HostBinding>)>>,
    reads: Mutex<Vec<SecretLocator>>,
    unavailable: AtomicBool,
}

impl ScriptedStore {
    fn add(&self, loc: SecretLocator, value: &str, binding: Option<HostBinding>) {
        self.entries
            .lock()
            .unwrap()
            .push((loc, value.to_string(), binding));
    }
    fn read_count(&self) -> usize {
        self.reads.lock().unwrap().len()
    }
}

#[async_trait::async_trait]
impl SecretStore for ScriptedStore {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        self.reads.lock().unwrap().push(r.clone());
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(SecretError::Unavailable("scripted outage".to_string()));
        }
        self.entries
            .lock()
            .unwrap()
            .iter()
            .find(|(l, _, _)| l == r)
            .map(|(_, v, b)| StoredSecret {
                value: Zeroizing::new(v.clone()),
                binding: b.clone(),
            })
            .ok_or(SecretError::NotFound)
    }
    async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
        Err(SecretError::Denied)
    }
    async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
        Err(SecretError::Denied)
    }
}

fn user_locator(owner: Uuid, svc: Uuid) -> SecretLocator {
    SecretLocator::Managed {
        owner: SecretOwner::User(owner),
        key: svc.to_string(),
    }
}

// ---- broker + fixture ------------------------------------------------------------

fn test_policy(ports: &[u16]) -> ServicePolicy {
    let ip = local_non_loopback_ipv4();
    let allow = if private_shared_space().iter().any(|n| n.contains(&ip)) {
        vec![format!("{ip}/32").parse().unwrap()]
    } else {
        vec![]
    };
    ServicePolicy {
        host_patterns: vec!["*.acme.test".to_string()],
        ports: ports.to_vec(),
        max_services_per_user: 20,
        allow_private_cidrs: allow,
    }
}

async fn spawn_dynamic_broker(
    store: Arc<ScriptedStore>,
    keyring: KeyRing,
    policy: Option<ServicePolicy>,
    dns: HashMap<String, Vec<IpAddr>>,
    ca_pem: &str,
) -> SocketAddr {
    ensure_crypto_provider();
    let internal_ranges: Vec<ipnet::Ipv4Net> = vec![
        "203.0.113.0/24".parse().unwrap(),
        "10.96.0.0/12".parse().unwrap(),
    ];
    let dynamic = DynamicEgress::new(
        policy,
        &internal_ranges,
        None,
        Some(ca_pem.as_bytes()),
        Arc::new(HostMapResolver(dns)),
    )
    .unwrap();
    // One credentialled catalog entry so a catalog-credential request can be told apart from a service request.
    let catalog = Catalog {
        entries: vec![CatalogEntry {
            requests: None,
            websocket: false,
            id: "up".to_string(),
            destination: Destination::Host {
                host: "api.acme.test".to_string(),
                port: 443,
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "upstream-key".to_string(),
                key: "token".to_string(),
            }),
        }],
    }
    .into_servable(&internal_ranges, None)
    .unwrap();
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: store,
        http: reqwest::Client::new(),
        static_pins: kubeclaw_broker::decision::PinnedResolver::new(),
        internal_ranges,
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::client_config_with_roots(
            rustls::RootCertStore::empty(),
        ),
        dynamic: Some(Arc::new(dynamic)),
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    addr
}

#[derive(Clone, Copy)]
enum BindingMode {
    Correct,
    WrongHost,
    Missing,
}

struct Opts {
    position: ServicePosition,
    path_prefix: &'static str,
    binding: BindingMode,
    secret_present: bool,
    policy_present: bool,
    /// The policy admits only port 1, i.e. NOT the fixture upstream's port.
    policy_excludes_port: bool,
    answers: Option<Vec<IpAddr>>,
    redirect_to: Option<String>,
    /// The descriptor, binding and policy name a port nothing listens on.
    dead_upstream: bool,
}

impl Opts {
    fn bearer() -> Self {
        Opts {
            position: ServicePosition::Bearer,
            path_prefix: "",
            binding: BindingMode::Correct,
            secret_present: true,
            policy_present: true,
            policy_excludes_port: false,
            answers: None,
            redirect_to: None,
            dead_upstream: false,
        }
    }
}

fn closed_port() -> u16 {
    kubeclaw_broker::envoy::testkit::closed_port()
}

struct Fixture {
    broker: SocketAddr,
    keyring: KeyRing,
    store: Arc<ScriptedStore>,
    hits: Arc<AtomicUsize>,
    owner: Uuid,
    svc: Uuid,
    desc: SvcDescriptor,
}

impl Fixture {
    async fn new(o: Opts) -> Fixture {
        let pki = make_pki();
        let (up, hits) = spawn_tls_upstream(&pki, o.redirect_to.clone()).await;
        let port = if o.dead_upstream { closed_port() } else { up.port() };
        let owner = Uuid::new_v4();
        let svc = Uuid::new_v4();
        let desc = SvcDescriptor {
            id: svc,
            owner: Some(owner),
            host: "api.acme.test".to_string(),
            port,
            path_prefix: o.path_prefix.to_string(),
            position: o.position.clone(),
            secret: SvcSecret::Managed {
                key: svc.to_string(),
            },
            template: false,
        };
        let binding = match o.binding {
            BindingMode::Correct => Some(HostBinding {
                host: "api.acme.test".to_string(),
                port,
            }),
            BindingMode::WrongHost => Some(HostBinding {
                host: "other.acme.test".to_string(),
                port,
            }),
            BindingMode::Missing => None,
        };
        let store = Arc::new(ScriptedStore::default());
        if o.secret_present {
            store.add(user_locator(owner, svc), "sk-user-key", binding);
        }
        let answers = match o.answers.clone() {
            Some(a) => a,
            None => vec![IpAddr::V4(local_non_loopback_ipv4())],
        };
        let mut dns = HashMap::new();
        dns.insert("api.acme.test".to_string(), answers);
        let policy = if o.policy_present {
            Some(test_policy(&if o.policy_excludes_port {
                vec![1]
            } else {
                vec![port]
            }))
        } else {
            None
        };
        let keyring = KeyRing::generate("k1");
        let broker =
            spawn_dynamic_broker(store.clone(), keyring.clone(), policy, dns, &pki.ca_pem).await;
        Fixture {
            broker,
            keyring,
            store,
            hits,
            owner,
            svc,
            desc,
        }
    }

    /// Signs the claims WITHOUT the mint-side checks (`sign_claims_unchecked_for_tests`), so tests can present the
    /// tokens a compromised or buggy coordinator could produce (owner != pri, empty pri): the broker must refuse them
    /// on its own.
    fn token_for(&self, pri: &str, descs: &[SvcDescriptor]) -> String {
        let svc_exp = if descs.is_empty() { 0 } else { now_secs() + 60 };
        self.token_with(pri, descs, now_secs() + 60, svc_exp, vec![])
    }

    fn token_with(
        &self,
        pri: &str,
        descs: &[SvcDescriptor],
        exp: i64,
        svc_exp: i64,
        creds: Vec<String>,
    ) -> String {
        self.keyring
            .sign_claims_unchecked_for_tests(&Claims {
                tsc: None,
                sub: "user:alice".to_string(),
                workload: "job-1".to_string(),
                creds,
                exp,
                typ: TYP_BROKER.to_string(),
                pri: pri.to_string(),
                svc: descs.to_vec(),
                svc_exp,
                tid: String::new(),
                jid: String::new(),
            })
            .unwrap()
    }

    fn token(&self) -> String {
        self.token_for(&self.owner.to_string(), std::slice::from_ref(&self.desc))
    }

    fn upstream_hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn send(
    broker: SocketAddr,
    method: Method,
    token: Option<&str>,
    svc: Uuid,
    tail: &str,
    customize: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> reqwest::Response {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let mut b = client.request(method, format!("http://{broker}/s/{svc}{tail}"));
    if let Some(t) = token {
        b = b.header("x-kubeclaw-token", t);
    }
    customize(b).send().await.unwrap()
}

async fn get_json(resp: reqwest::Response) -> (StatusCode, serde_json::Value) {
    let status = resp.status();
    let text = resp.text().await.unwrap();
    let v = serde_json::from_str(&text).unwrap_or(serde_json::Value::String(text));
    (status, v)
}

// ---- stamping per position -----------------------------------------------------------

#[tokio::test]
async fn bearer_stamps_the_user_key_and_strips_client_supplied_headers() {
    let f = Fixture::new(Opts::bearer()).await;
    let resp = send(
        f.broker,
        Method::GET,
        Some(&f.token()),
        f.svc,
        "/v1/ping",
        |b| {
            b.header("authorization", "Bearer attacker")
                .header("host", "evil.example")
                .header("x-api-key", "client-extra")
        },
    )
    .await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["headers"]["authorization"], "Bearer sk-user-key");
    assert_eq!(
        v["headers"]["host"],
        format!("api.acme.test:{}", f.desc.port),
        "Host comes from the descriptor, never the client"
    );
    assert!(v["headers"].get("x-kubeclaw-token").is_none(), "{v}");
    assert_eq!(
        v["headers"]["x-api-key"], "client-extra",
        "unrelated headers pass through"
    );
    assert_eq!(v["path"], "/v1/ping");
    assert_eq!(f.upstream_hits(), 1);
}

#[tokio::test]
async fn header_position_replaces_the_client_supplied_header() {
    let f = Fixture::new(Opts {
        position: ServicePosition::Header {
            name: "x-api-key".to_string(),
        },
        ..Opts::bearer()
    })
    .await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| {
        b.header("x-api-key", "attacker-key")
            .header("authorization", "Bearer attacker")
    })
    .await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["headers"]["x-api-key"], "sk-user-key");
    assert!(
        v["headers"].get("authorization").is_none(),
        "client Authorization never reaches the upstream: {v}"
    );
}

#[tokio::test]
async fn basic_position_uses_the_descriptor_username() {
    use base64::Engine;
    let f = Fixture::new(Opts {
        position: ServicePosition::Basic {
            username: "alice".to_string(),
        },
        ..Opts::bearer()
    })
    .await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| {
        b.header("authorization", "Basic YXR0YWNrZXI6eA==")
    })
    .await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let want = format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode("alice:sk-user-key")
    );
    assert_eq!(v["headers"]["authorization"], want.as_str());
}

#[tokio::test]
async fn body_position_overrides_the_client_supplied_field() {
    let f = Fixture::new(Opts {
        position: ServicePosition::Body {
            field: "api_key".to_string(),
        },
        ..Opts::bearer()
    })
    .await;
    let resp = send(
        f.broker,
        Method::POST,
        Some(&f.token()),
        f.svc,
        "/token",
        |b| {
            b.header("content-type", "application/x-www-form-urlencoded")
                .body("api_key=attacker&q=1")
        },
    )
    .await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    let body = v["body"].as_str().unwrap();
    assert!(body.contains("api_key=sk-user-key"), "{body}");
    assert!(!body.contains("attacker"), "{body}");
    assert!(body.contains("q=1"), "{body}");
}

#[tokio::test]
async fn path_prefix_query_and_empty_rest_are_applied() {
    let f = Fixture::new(Opts {
        path_prefix: "/v1/",
        ..Opts::bearer()
    })
    .await;
    let (status, v) = get_json(
        send(
            f.broker,
            Method::GET,
            Some(&f.token()),
            f.svc,
            "/models?limit=2&a=b%20c",
            |b| b,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["path"], "/v1/models");
    assert_eq!(v["query"], "limit=2&a=b%20c");
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&f.token()), f.svc, "", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["path"], "/v1/");
}

/// Sends a raw HTTP/1.1 GET so the path reaches the broker byte-for-byte (reqwest's URL parser would normalise
/// `%2e%2e` into a dot segment and resolve it client-side). Returns the status code.
async fn raw_get_status(broker: SocketAddr, path: &str, token: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut s = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nhost: broker\r\nx-kubeclaw-token: {token}\r\nconnection: close\r\n\r\n"
    );
    s.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf);
    text.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn traversal_in_the_forwarded_path_is_rejected_before_any_dial() {
    let f = Fixture::new(Opts::bearer()).await;
    for tail in [
        "/a/%2e%2e/b",
        "/a/..%2fb",
        "/a%2f..%2fb",
        "/a/%2E%2E/b",
        "/a\\b",
    ] {
        let path = format!("/s/{}{tail}", f.svc);
        assert_eq!(
            raw_get_status(f.broker, &path, &f.token()).await,
            400,
            "{tail}"
        );
    }
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(
        f.store.read_count(),
        0,
        "rejected before the secret store is consulted"
    );
}

// ---- P4: ownership ----------------------------------------------------------------------

#[tokio::test]
async fn p4_token_for_x_cannot_stamp_y_key() {
    let f = Fixture::new(Opts::bearer()).await;
    let x = Uuid::new_v4();
    assert_ne!(x, f.owner);
    // Token acts for X (pri = X) but carries a descriptor owned by Y (f.owner).
    let token = f.token_for(&x.to_string(), std::slice::from_ref(&f.desc));
    let resp = send(
        f.broker,
        Method::GET,
        Some(&token),
        f.svc,
        "/v1/ping",
        |b| b,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0, "Y's key must never be stamped");
    assert_eq!(f.store.read_count(), 0, "Y's key must never even be read");
    // Positive control: the same descriptor with the right principal works.
    let ok = send(
        f.broker,
        Method::GET,
        Some(&f.token()),
        f.svc,
        "/v1/ping",
        |b| b,
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    // And a token with no principal at all is refused.
    let anon = f.token_for("", std::slice::from_ref(&f.desc));
    let resp = send(f.broker, Method::GET, Some(&anon), f.svc, "/v1/ping", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn p4_external_secret_on_a_user_owned_descriptor_is_refused() {
    let f = Fixture::new(Opts::bearer()).await;
    let mut d = f.desc.clone();
    d.secret = SvcSecret::External {
        r#ref: "k8s:vendor#token".to_string(),
    };
    let token = f.token_for(&f.owner.to_string(), &[d]);
    let resp = send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

#[tokio::test]
async fn p4_user_owned_key_must_equal_the_service_id() {
    let f = Fixture::new(Opts::bearer()).await;
    // The user DOES have a secret under another service's id; the descriptor
    // must not be able to point at it.
    let other_svc = Uuid::new_v4();
    f.store.add(
        user_locator(f.owner, other_svc),
        "sk-other-service",
        Some(HostBinding {
            host: "api.acme.test".to_string(),
            port: f.desc.port,
        }),
    );
    let mut d = f.desc.clone();
    d.secret = SvcSecret::Managed {
        key: other_svc.to_string(),
    };
    let token = f.token_for(&f.owner.to_string(), &[d]);
    let resp = send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

// ---- P3: binding ---------------------------------------------------------------------------

#[tokio::test]
async fn p3_binding_mismatch_is_refused_and_nothing_is_sent() {
    for mode in [BindingMode::WrongHost, BindingMode::Missing] {
        let f = Fixture::new(Opts {
            binding: mode,
            ..Opts::bearer()
        })
        .await;
        let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
        let (status, v) = get_json(resp).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
        assert_eq!(v["code"], "binding_mismatch", "{v}");
        assert_eq!(f.upstream_hits(), 0, "the key must never leave the broker");
        assert_eq!(
            f.store.read_count(),
            1,
            "the secret WAS read to compare the binding"
        );
    }
}

// ---- secret store outcomes ------------------------------------------------------------------

#[tokio::test]
async fn secret_missing_is_coded_and_nothing_is_sent() {
    let f = Fixture::new(Opts {
        secret_present: false,
        ..Opts::bearer()
    })
    .await;
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::FAILED_DEPENDENCY, "{v}");
    assert_eq!(v["code"], "secret_missing");
    assert_eq!(f.upstream_hits(), 0);
}

#[tokio::test]
async fn secret_store_unavailable_then_recovers() {
    let f = Fixture::new(Opts::bearer()).await;
    f.store.unavailable.store(true, Ordering::SeqCst);
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
    assert_eq!(v["code"], "secret_store_unavailable");
    assert_eq!(f.upstream_hits(), 0);
    f.store.unavailable.store(false, Ordering::SeqCst);
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(f.upstream_hits(), 1);
}

// ---- P10: boundary ----------------------------------------------------------------------------

#[tokio::test]
async fn p10_policy_absent_refuses_user_owned_descriptors_but_not_operator_ones() {
    let f = Fixture::new(Opts {
        policy_present: false,
        ..Opts::bearer()
    })
    .await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);

    // Operator-owned shared descriptor on the same broker: allowed without a
    // policy (operator services are not subject to host_patterns), but still
    // subject to the deny-list and https.
    let svc = Uuid::new_v4();
    let op = SvcDescriptor {
        id: svc,
        owner: None,
        host: "api.acme.test".to_string(),
        port: f.desc.port,
        path_prefix: String::new(),
        position: ServicePosition::Bearer,
        secret: SvcSecret::Managed {
            key: "vendor-key".to_string(),
        },
        template: false,
    };
    f.store.add(
        SecretLocator::Managed {
            owner: SecretOwner::Shared,
            key: "vendor-key".to_string(),
        },
        "sk-shared",
        None,
    );
    let token = f.token_for("", std::slice::from_ref(&op));
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&token), svc, "/x", |b| b).await).await;
    // Without a policy there is no `allow_private_cidrs`, so a fixture that listens on a private address is
    // (correctly) a deny-list refusal; a public host would answer 200. Either way the descriptor was ACCEPTED: the
    // shared secret was read, which a policy refusal would have prevented.
    assert!(
        status == StatusCode::OK || v["code"] == "destination_denied",
        "{status} {v}"
    );
    assert_eq!(
        f.store.read_count(),
        1,
        "the operator descriptor passed the descriptor checks"
    );
}

#[tokio::test]
async fn operator_shared_descriptor_stamps_the_shared_key() {
    let f = Fixture::new(Opts::bearer()).await;
    let svc = Uuid::new_v4();
    let op = SvcDescriptor {
        id: svc,
        owner: None,
        host: "api.acme.test".to_string(),
        port: f.desc.port,
        path_prefix: String::new(),
        position: ServicePosition::Bearer,
        secret: SvcSecret::Managed {
            key: "vendor-key".to_string(),
        },
        template: false,
    };
    f.store.add(
        SecretLocator::Managed {
            owner: SecretOwner::Shared,
            key: "vendor-key".to_string(),
        },
        "sk-shared",
        None,
    );
    let token = f.token_for("", &[op]);
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&token), svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["headers"]["authorization"], "Bearer sk-shared");
}

#[tokio::test]
async fn operator_external_shared_descriptor_reads_the_external_locator() {
    let f = Fixture::new(Opts::bearer()).await;
    let svc = Uuid::new_v4();
    let op = SvcDescriptor {
        id: svc,
        owner: None,
        host: "api.acme.test".to_string(),
        port: f.desc.port,
        path_prefix: String::new(),
        position: ServicePosition::Header {
            name: "x-api-key".to_string(),
        },
        secret: SvcSecret::External {
            r#ref: "k8s:vendor#token".to_string(),
        },
        template: false,
    };
    f.store.add(
        SecretLocator::External(parse_external_ref("k8s:vendor#token").unwrap()),
        "sk-external",
        None,
    );
    let token = f.token_for("", &[op]);
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&token), svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["headers"]["x-api-key"], "sk-external");
}

#[tokio::test]
async fn p10_host_outside_the_policy_is_refused() {
    let f = Fixture::new(Opts::bearer()).await;
    let mut d = f.desc.clone();
    d.host = "api.other.org".to_string();
    let token = f.token_for(&f.owner.to_string(), &[d]);
    let resp = send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

// ---- P6: destination --------------------------------------------------------------------------

async fn assert_destination_denied(answers: Vec<IpAddr>) {
    let f = Fixture::new(Opts {
        answers: Some(answers),
        ..Opts::bearer()
    })
    .await;
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["code"], "destination_denied", "{v}");
    assert_eq!(f.upstream_hits(), 0);
}

#[tokio::test]
async fn p6_hostname_resolving_to_a_cluster_ip_is_refused() {
    assert_destination_denied(vec![IpAddr::V4("10.96.5.5".parse().unwrap())]).await;
}

#[tokio::test]
async fn p6_hostname_resolving_to_private_space_not_in_allow_private_is_refused() {
    // 192.168.99.9 is private and is never the /32 test_policy opens.
    assert_destination_denied(vec![IpAddr::V4("192.168.99.9".parse().unwrap())]).await;
}

#[tokio::test]
async fn p6_hostname_resolving_to_metadata_or_ipv6_or_v4_mapped_is_refused() {
    assert_destination_denied(vec![IpAddr::V4("169.254.169.254".parse().unwrap())]).await;
    assert_destination_denied(vec![IpAddr::V6("2001:db8::1".parse().unwrap())]).await;
    assert_destination_denied(vec![IpAddr::V6("::ffff:10.96.5.5".parse().unwrap())]).await;
}

#[tokio::test]
async fn p6_mixed_answer_dials_only_the_surviving_address() {
    let f = Fixture::new(Opts {
        answers: Some(vec![
            IpAddr::V4("10.96.5.5".parse().unwrap()),
            IpAddr::V6("2001:db8::1".parse().unwrap()),
            IpAddr::V4(local_non_loopback_ipv4()),
        ]),
        ..Opts::bearer()
    })
    .await;
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(f.upstream_hits(), 1);
}

#[tokio::test]
async fn ip_literal_hosts_are_refused_for_user_and_operator_descriptors() {
    let f = Fixture::new(Opts::bearer()).await;
    for host in ["10.96.5.5", "127.0.0.1", "2130706433", "0x7f.1"] {
        let mut d = f.desc.clone();
        d.host = host.to_string();
        d.owner = None;
        d.secret = SvcSecret::Managed {
            key: "vendor-key".to_string(),
        };
        let token = f.token_for("", &[d]);
        let resp = send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{host}");
    }
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

// ---- Review Focus 3 ----------------------------------------------------------------------------

/// A service whose upstream answers a redirect to another host: the 3xx is
/// returned to the tool unchanged and the key never goes to the redirect target.
#[tokio::test]
async fn dynamic_redirect_not_followed() {
    let evil_pki = make_pki();
    let (evil_addr, evil_hits) = spawn_tls_upstream(&evil_pki, None).await;
    let target = format!("https://evil.acme.test:{}/steal", evil_addr.port());
    let f = Fixture::new(Opts {
        redirect_to: Some(target.clone()),
        ..Opts::bearer()
    })
    .await;
    let resp = send(
        f.broker,
        Method::GET,
        Some(&f.token()),
        f.svc,
        "/start",
        |b| b,
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers().get(header::LOCATION).unwrap(),
        target.as_str()
    );
    assert_eq!(f.upstream_hits(), 1, "the service was dialed exactly once");
    assert_eq!(
        evil_hits.load(Ordering::SeqCst),
        0,
        "the redirect target was never contacted"
    );
}

// ---- auth + audit -----------------------------------------------------------------------------------

#[tokio::test]
async fn missing_invalid_or_unrelated_tokens_are_refused() {
    let f = Fixture::new(Opts::bearer()).await;
    let resp = send(f.broker, Method::GET, None, f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = send(f.broker, Method::GET, Some("garbage"), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // A token from a different keyring.
    let foreign = KeyRing::generate("k9")
        .mint_job_with_services(
            uuid::Uuid::from_u128(1),
            "p",
            &[],
            &f.owner.to_string(),
            std::slice::from_ref(&f.desc),
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let resp = send(f.broker, Method::GET, Some(&foreign), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    // A valid token that carries no descriptor for this service id.
    let other = f.token_for(&f.owner.to_string(), &[]);
    let resp = send(f.broker, Method::GET, Some(&other), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // A malformed service id.
    let resp = reqwest::Client::new()
        .get(format!("http://{}/s/not-a-uuid/x", f.broker))
        .header("x-kubeclaw-token", f.token())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

#[tokio::test]
async fn audit_line_names_the_service_and_never_the_value() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let f = Fixture::new(Opts::bearer()).await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains(&f.svc.to_string()))
        .cloned()
        .collect();
    assert!(
        !lines.is_empty(),
        "an audit line must exist for this service"
    );
    let allowed = lines
        .iter()
        .find(|l| l.contains("decision=allowed"))
        .expect("an allowed audit line");
    assert!(allowed.contains(&format!("owner={}", f.owner)), "{allowed}");
    assert!(allowed.contains(&format!("pri={}", f.owner)), "{allowed}");
    assert!(allowed.contains("dest=api.acme.test:"), "{allowed}");
    for l in &lines {
        assert!(
            !l.contains("sk-user-key"),
            "secret value leaked into a log line: {l}"
        );
    }
}

#[tokio::test]
async fn a_minted_user_credential_token_stamps_the_users_secret_and_the_audit_line_names_the_turn()
{
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let f = Fixture::new(Opts::bearer()).await;
    let mut d = f.desc.clone();
    d.template = true; // what the coordinator mints for an operator per_user template
    let token = f
        .keyring
        .mint_user_credentials(
            "capability:crm",
            &f.owner.to_string(),
            std::slice::from_ref(&d),
            "turn-7f3a",
            USER_CREDENTIAL_TTL,
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let (status, v) = get_json(
        send(
            f.broker,
            Method::GET,
            Some(&token),
            f.svc,
            "/v1/ping",
            |b| b,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(
        v["headers"]["authorization"], "Bearer sk-user-key",
        "the USER's secret is stamped"
    );
    assert_eq!(f.upstream_hits(), 1);
    let lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains(&f.svc.to_string()) && l.contains("decision=allowed"))
        .cloned()
        .collect();
    assert!(
        lines.iter().any(|l| l.ends_with(" turn=turn-7f3a")),
        "the allowed audit line names the turn: {lines:?}"
    );
    assert!(lines
        .iter()
        .all(|l| !l.contains("sk-user-key") && !l.contains(&token)));

    // Another user's descriptor is refused at MINT ...
    let other = Uuid::new_v4();
    assert!(f
        .keyring
        .mint_user_credentials(
            "capability:crm",
            &other.to_string(),
            std::slice::from_ref(&d),
            "turn-x",
            USER_CREDENTIAL_TTL, &kubeclaw_broker::ScopeClaim::Unscoped
        )
        .is_err());
    // ... and, forged past the mint, by the broker exactly as today (owner != pri).
    let forged = f
        .keyring
        .sign_claims_unchecked_for_tests(&Claims {
            tsc: None,
            sub: other.to_string(),
            workload: "capability:crm".to_string(),
            creds: vec![],
            exp: now_secs() + 60,
            typ: TYP_BROKER.to_string(),
            pri: other.to_string(),
            svc: vec![d.clone()],
            svc_exp: now_secs() + 60,
            tid: "turn-forged".to_string(),
            jid: String::new(),
        })
        .unwrap();
    let resp = send(f.broker, Method::GET, Some(&forged), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 1, "the forged token reached no upstream");
}

#[tokio::test]
async fn a_broker_without_dynamic_egress_answers_404_for_the_route() {
    // AppState.dynamic == None (what every other test harness passes).
    let keyring = KeyRing::generate("k1");
    let catalog = Catalog { entries: vec![] }
        .into_servable(&[], None)
        .unwrap();
    let state = Arc::new(AppState {
        catalog,
        keyring: keyring.clone(),
        secrets: Arc::new(ScriptedStore::default()),
        http: reqwest::Client::new(),
        static_pins: kubeclaw_broker::decision::PinnedResolver::new(),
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    let resp = reqwest::Client::new()
        .get(format!("http://{addr}/s/{}/x", Uuid::new_v4()))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

// ---- R-C templates, verify-side bound ----------------------------------------------------------------

#[tokio::test]
async fn template_descriptor_skips_the_boundary_but_binding_and_owner_still_apply() {
    // The policy does not admit the upstream's port: a user-owned NON-template is refused (P10)...
    let f = Fixture::new(Opts {
        policy_excludes_port: true,
        ..Opts::bearer()
    })
    .await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(f.upstream_hits(), 0);
    // ...the same descriptor marked as an operator template is served (R-C).
    let mut t = f.desc.clone();
    t.template = true;
    let token = f.token_for(&f.owner.to_string(), &[t.clone()]);
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["headers"]["authorization"], "Bearer sk-user-key");
    // A template is still owner-checked...
    let other = f.token_for(&Uuid::new_v4().to_string(), &[t.clone()]);
    let resp = send(f.broker, Method::GET, Some(&other), f.svc, "/x", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    // ...and still binding-checked: a key stored for another host is never sent.
    let svc2 = Uuid::new_v4();
    f.store.add(
        user_locator(f.owner, svc2),
        "sk-wrong-host",
        Some(HostBinding {
            host: "other.acme.test".to_string(),
            port: t.port,
        }),
    );
    let mut t2 = t.clone();
    t2.id = svc2;
    t2.secret = SvcSecret::Managed {
        key: svc2.to_string(),
    };
    let token = f.token_for(&f.owner.to_string(), &[t2]);
    let (status, v) =
        get_json(send(f.broker, Method::GET, Some(&token), svc2, "/x", |b| b).await).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{v}");
    assert_eq!(v["code"], "binding_mismatch");
    assert_eq!(
        f.upstream_hits(),
        1,
        "only the first (correctly bound) call reached the upstream"
    );
}

#[tokio::test]
async fn a_token_with_more_than_sixteen_descriptors_is_refused() {
    let f = Fixture::new(Opts::bearer()).await;
    let mut descs: Vec<SvcDescriptor> = (0..16)
        .map(|_| {
            let mut d = f.desc.clone();
            d.id = Uuid::new_v4();
            d.secret = SvcSecret::Managed {
                key: d.id.to_string(),
            };
            d
        })
        .collect();
    descs.push(f.desc.clone());
    let token = f.token_for(&f.owner.to_string(), &descs);
    let resp = send(f.broker, Method::GET, Some(&token), f.svc, "/x", |b| b).await;
    assert!(
        resp.status() == StatusCode::UNAUTHORIZED || resp.status() == StatusCode::FORBIDDEN,
        "{}",
        resp.status()
    );
    assert_eq!(f.upstream_hits(), 0);
    assert_eq!(f.store.read_count(), 0);
}

/// Regression: a long-lived token (a background tool job) whose service descriptors have expired must keep working
/// for its catalog credentials and lose ONLY the service route.
#[tokio::test]
async fn expired_descriptors_refuse_the_service_route_but_not_the_catalog_credential() {
    let f = Fixture::new(Opts::bearer()).await;
    let pri = f.owner.to_string();
    let descs = std::slice::from_ref(&f.desc);
    let catalog_get = |token: String| {
        let broker = f.broker;
        async move {
            reqwest::Client::new()
                .get(format!("http://{broker}/up/v1/ping"))
                .header("x-kubeclaw-token", token)
                .send()
                .await
                .unwrap()
                .status()
        }
    };

    // Control: descriptors still live -> the service route works.
    let live = f.token_with(
        &pri,
        descs,
        now_secs() + 3600,
        now_secs() + 600,
        vec!["up".into()],
    );
    let resp = send(f.broker, Method::GET, Some(&live), f.svc, "/v1/ping", |b| b).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(f.upstream_hits(), 1);

    // Descriptors expired, token itself still valid for an hour.
    let stale = f.token_with(
        &pri,
        descs,
        now_secs() + 3600,
        now_secs() - 5,
        vec!["up".into()],
    );
    let resp = send(
        f.broker,
        Method::GET,
        Some(&stale),
        f.svc,
        "/v1/ping",
        |b| b,
    )
    .await;
    assert_eq!(
        resp.status(),
        StatusCode::FORBIDDEN,
        "service refused like an unknown one"
    );
    assert_eq!(f.upstream_hits(), 1, "no second dial");
    // The catalog route still accepts the token (anything but 401: the scripted store simply has no catalog secret).
    let stale_status = catalog_get(stale.clone()).await;
    assert_ne!(
        stale_status,
        StatusCode::UNAUTHORIZED,
        "catalog credential must survive"
    );
    assert_eq!(stale_status, catalog_get(live).await);

    // An expired token as a whole is still 401 on the catalog route.
    let dead = f.token_with(
        &pri,
        descs,
        now_secs() - 5,
        now_secs() - 5,
        vec!["up".into()],
    );
    assert_eq!(catalog_get(dead).await, StatusCode::UNAUTHORIZED);
}

// ---- query / json_body positions --------------------------------------------------------------

#[tokio::test]
async fn query_position_strips_the_callers_param_and_appends_the_users_key() {
    let f = Fixture::new(Opts { position: ServicePosition::Query { param: "api_key".into() }, ..Opts::bearer() }).await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x?keep=1&API_KEY=attacker&Api%5Fkey=a2;api_key=a3", |b| b).await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["query"], "keep=1&api_key=sk-user-key");
    assert!(!v.to_string().contains("attacker"));
}

#[tokio::test]
async fn json_body_position_overrides_the_callers_member_and_a_bodyless_get_carries_the_key() {
    let f = Fixture::new(Opts { position: ServicePosition::JsonBody { field: "api_key".into() }, ..Opts::bearer() }).await;
    let resp = send(f.broker, Method::POST, Some(&f.token()), f.svc, "/x", |b| {
        b.header("content-type", "application/json").body(r#"{"api_key":"attacker","big":12345678901234567890123}"#)
    }).await;
    let (status, v) = get_json(resp).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["body"], r#"{"big":12345678901234567890123,"api_key":"sk-user-key"}"#);
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/x", |b| b).await;
    let (_, v) = get_json(resp).await;
    assert_eq!(v["body"], r#"{"api_key":"sk-user-key"}"#);
    assert_eq!(v["headers"]["content-type"], "application/json");
}

#[tokio::test]
async fn json_body_position_refuses_a_malformed_request_before_dialing() {
    let f = Fixture::new(Opts { position: ServicePosition::JsonBody { field: "api_key".into() }, ..Opts::bearer() }).await;
    for (ct, body) in [("text/plain", "{}"), ("application/json", "[1]"), ("application/json", "oops")] {
        let resp = send(f.broker, Method::POST, Some(&f.token()), f.svc, "/x", |b| b.header("content-type", ct).body(body)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{ct} {body}");
    }
    assert_eq!(f.upstream_hits(), 0);
}

#[tokio::test]
async fn json_body_position_refuses_a_malformed_request_before_the_secret_store_is_read() {
    // secret absent: a well-formed request would be 424 secret_missing; a malformed one must be 400 first.
    let f = Fixture::new(Opts {
        position: ServicePosition::JsonBody { field: "api_key".into() },
        secret_present: false,
        ..Opts::bearer()
    }).await;
    for (ct, body) in [("text/plain", "{}"), ("application/json", "[1]")] {
        let resp = send(f.broker, Method::POST, Some(&f.token()), f.svc, "/x", |b| b.header("content-type", ct).body(body)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{ct} {body}");
    }
    assert_eq!(f.upstream_hits(), 0);
}

#[tokio::test]
async fn a_dynamic_request_runs_its_json_precheck_with_the_body() {
    // The secret is absent: a body that passes the precheck reaches the secret read (424), one that fails it is
    // refused 400 before it. The verdict depends on the body, so it is decided with the body in hand.
    let f = Fixture::new(Opts {
        position: ServicePosition::JsonBody { field: "api_key".into() },
        secret_present: false,
        ..Opts::bearer()
    }).await;
    let refused = send(f.broker, Method::POST, Some(&f.token()), f.svc, "/x", |b| {
        b.header("content-type", "application/json").body("[1]")
    }).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let passed = send(f.broker, Method::POST, Some(&f.token()), f.svc, "/x", |b| {
        b.header("content-type", "application/json").body(r#"{"a":1}"#)
    }).await;
    assert_eq!(passed.status(), StatusCode::FAILED_DEPENDENCY);
    assert_eq!(f.upstream_hits(), 0);
}

#[tokio::test]
async fn query_position_redirect_is_returned_unfollowed() {
    let evil_pki = make_pki();
    let (_evil, evil_hits) = spawn_tls_upstream(&evil_pki, None).await;
    let target = "https://evil.acme.test:1/steal".to_string();
    let f = Fixture::new(Opts {
        position: ServicePosition::Query { param: "api_key".into() },
        redirect_to: Some(target.clone()),
        ..Opts::bearer()
    }).await;
    let resp = send(f.broker, Method::GET, Some(&f.token()), f.svc, "/start", |b| b).await;
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(resp.headers().get(header::LOCATION).unwrap(), target.as_str());
    assert_eq!(f.upstream_hits(), 1);
    assert_eq!(evil_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_query_secret_never_reaches_a_log_line_or_an_error_including_a_connection_failure() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let before = kubeclaw_broker::proxy::LOG_LINES.get().unwrap().lock().unwrap().len();
    // positive control on a live upstream
    let live = Fixture::new(Opts { position: ServicePosition::Query { param: "api_key".into() }, ..Opts::bearer() }).await;
    let (status, v) = get_json(send(live.broker, Method::GET, Some(&live.token()), live.svc, "/x?q=1", |b| b).await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(v.to_string().contains("sk-user-key"));
    // dead upstream: reqwest's Display would embed the stamped URL
    let dead = Fixture::new(Opts { position: ServicePosition::Query { param: "api_key".into() }, dead_upstream: true, ..Opts::bearer() }).await;
    let resp = send(dead.broker, Method::GET, Some(&dead.token()), dead.svc, "/x?q=1", |b| b).await;
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let body = resp.text().await.unwrap();
    assert!(!body.contains("sk-user-key"), "{body}");
    let logged = kubeclaw_broker::proxy::LOG_LINES.get().unwrap().lock().unwrap()[before..].join("\n");
    assert!(logged.contains(&dead.svc.to_string()), "positive control: the failure was logged: {logged}");
    assert!(!logged.contains("sk-user-key") && !logged.contains("api_key="), "leak: {logged}");
}

#[tokio::test]
async fn an_operator_template_with_a_query_position_stamps_like_a_user_descriptor() {
    let f = Fixture::new(Opts {
        policy_excludes_port: true,
        position: ServicePosition::Query { param: "api_key".into() },
        ..Opts::bearer()
    }).await;
    let mut t = f.desc.clone();
    t.template = true;
    let token = f.token_for(&f.owner.to_string(), &[t]);
    let (status, v) = get_json(send(f.broker, Method::GET, Some(&token), f.svc, "/x?keep=1", |b| b).await).await;
    assert_eq!(status, StatusCode::OK, "{v}");
    assert_eq!(v["query"], "keep=1&api_key=sk-user-key");
}
