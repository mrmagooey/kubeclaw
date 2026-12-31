//! Integration: public egress (`/<id>/<dns-name>[:port]/<rest>`) end to end. A real TLS upstream whose certificate is issued
//! by a throwaway CA for `api.pub.test` and `x.pub.test` (trusted only by the public clients under test through
//! `extra_roots_pem`), the real `broker_service` dispatch, a real `reqwest` caller, and DNS faked with `HostMapResolver`
//! (names resolve to this host's non-loopback address, which an entry opens as a /32 when it is private/shared space).
//!
//! Every test uses its OWN entry id: `LOG_LINES` is process-global and tests run in parallel, so audit lines are selected by
//! ` entry=<id> `, never by clearing the sink. Every negative has a positive control that differs only in the property
//! under test.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, Uri};
use axum::response::{IntoResponse, Json};
use kubeclaw_broker::connect::Resolver;
use kubeclaw_broker::dynamic::{private_shared_space, HostMapResolver};
use kubeclaw_broker::proxy::{build_router, AppState, LOG_LINES};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, FileSecretStore, KeyRing, PublicEgress,
    PublicPolicy,
};
use reqwest::StatusCode;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn init_log_sink() {
    LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
}

/// A real, routable, non-loopback local IPv4 address (same technique as tests/dynamic.rs: needs one outbound-capable route).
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

fn local() -> IpAddr {
    IpAddr::V4(local_non_loopback_ipv4())
}

fn local_ip_is_private() -> bool {
    private_shared_space()
        .iter()
        .any(|n| n.contains(&local_non_loopback_ipv4()))
}

/// The entry's own `allow_private_cidrs` that lets it dial this host's address (empty when that address is public space,
/// where it is allowed without an opening).
fn open_local() -> Vec<ipnet::Ipv4Net> {
    if local_ip_is_private() {
        vec![format!("{}/32", local_non_loopback_ipv4()).parse().unwrap()]
    } else {
        vec![]
    }
}

fn internal_ranges() -> Vec<ipnet::Ipv4Net> {
    vec!["203.0.113.0/24".parse().unwrap(), "10.96.0.0/12".parse().unwrap()]
}

// ---- PKI + upstreams -----------------------------------------------------------------------------------------------

struct Pki {
    ca_pem: String,
    cert_pem: String,
    key_pem: String,
}

/// The leaf covers `api.pub.test` and `x.pub.test` ONLY: `wrong.pub.test` resolving to the same server must fail TLS.
fn make_pki() -> Pki {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "kubeclaw public test ca");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params = CertificateParams::new(vec!["api.pub.test".to_string(), "x.pub.test".to_string()]).unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    Pki {
        ca_pem: ca.pem(),
        cert_pem: leaf.pem(),
        key_pem: leaf_key.serialize_pem(),
    }
}

enum Upstream {
    /// Replies with the path, query and every received header (lower-cased) as JSON.
    Echo,
    /// Replies `302 Location: <target>`.
    RedirectTo(String),
}

async fn spawn_tls_upstream(pki: &Pki, mode: Upstream) -> (SocketAddr, Arc<AtomicUsize>) {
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
    let redirect_to = match &mode {
        Upstream::RedirectTo(t) => Some(t.clone()),
        Upstream::Echo => None,
    };
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let hits = hits_for_handler.clone();
        let redirect_to = redirect_to.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            if let Some(target) = redirect_to {
                return (axum::http::StatusCode::FOUND, [(header::LOCATION, target)]).into_response();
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

/// A plaintext HTTP server: a TLS ClientHello is not an HTTP request, so a correct https-only client leaves `hits` at 0.
async fn spawn_plain_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_handler = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let hits = hits_for_handler.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            "plaintext"
        }
    });
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, hits)
}

// ---- broker + callers -----------------------------------------------------------------------------------------------

fn entry(id: &str, hosts: &[&str], any_public: bool, ports: &[u16], allow: Vec<ipnet::Ipv4Net>) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Public {
            public: PublicPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                any_public,
                ports: ports.to_vec(),
                allow_private_cidrs: allow,
            },
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn dns(pairs: &[(&str, Vec<IpAddr>)]) -> Arc<dyn Resolver> {
    Arc::new(HostMapResolver(
        pairs
            .iter()
            .map(|(h, ips)| (h.to_string(), ips.clone()))
            .collect::<HashMap<_, _>>(),
    ))
}

async fn spawn_broker(
    entries: Vec<CatalogEntry>,
    lookup: Arc<dyn Resolver>,
    ca_pem: &str,
    http: reqwest::Client,
) -> (SocketAddr, KeyRing) {
    ensure_crypto_provider();
    init_log_sink();
    let internal = internal_ranges();
    let catalog = Catalog { entries };
    // Built from the catalog BEFORE into_servable consumes it, as the shipped binary does.
    let public = PublicEgress::new(&catalog, &internal, None, Some(ca_pem.as_bytes()), lookup).unwrap();
    let catalog = catalog.into_servable(&internal, None).unwrap();
    let keyring = KeyRing::generate("k1");
    let state = Arc::new(AppState {
        catalog,
        keyring: keyring.clone(),
        secrets: Arc::new(FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
        http,
        static_pins: kubeclaw_broker::decision::PinnedResolver::new(),
        internal_ranges: internal,
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::client_config_with_roots(rustls::RootCertStore::empty()),
        dynamic: None,
        public: Some(Arc::new(public)),
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        // The real dispatch (CONNECT / WebSocket branches in front of the router), as the shipped binary serves it.
        axum::serve(
            listener,
            tower::make::Shared::new(kubeclaw_broker::broker_service(state, router)),
        )
        .await
        .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    (addr, keyring)
}

fn token(keyring: &KeyRing, who: &str, creds: &[&str]) -> String {
    let creds: Vec<CredentialId> = creds.iter().map(|c| CredentialId(c.to_string())).collect();
    keyring.mint("job-1", who, &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap()
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

async fn get(broker: SocketAddr, path: &str, token: Option<&str>, extra: &[(&str, &str)]) -> Reply {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap();
    let mut req = client.get(format!("http://{broker}{path}"));
    if let Some(t) = token {
        req = req.header("x-kubeclaw-token", t);
    }
    for (k, v) in extra {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    Reply {
        status,
        headers,
        body: resp.text().await.unwrap(),
    }
}

/// The audit lines of one test's entry, in order. Selected by ` entry=<id> ` so parallel tests cannot see each other's.
fn audit_lines(entry_id: &str) -> Vec<String> {
    LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("kubeclaw-broker: audit ") && l.contains(&format!(" entry={entry_id} ")))
        .cloned()
        .collect()
}

/// A GET with a literal, unnormalised request target over a raw TCP connection; returns (status, body).
async fn raw_get(addr: SocketAddr, raw_target: &str, token: &str) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let request = format!(
        "GET {raw_target} HTTP/1.1\r\nHost: 127.0.0.1\r\nx-kubeclaw-token: {token}\r\nConnection: close\r\n\r\n"
    );
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let resp = String::from_utf8_lossy(&resp).to_string();
    let status = resp
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .expect("a status line");
    let body = resp.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

/// The common rig: one echo TLS upstream, one entry, names resolving to this host.
struct Rig {
    broker: SocketAddr,
    keyring: KeyRing,
    hits: Arc<AtomicUsize>,
    port: u16,
}

async fn rig(id: &str, hosts: &[&str], any_public: bool, names: &[(&str, Vec<IpAddr>)]) -> Rig {
    let pki = make_pki();
    let (up, hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    let (broker, keyring) = spawn_broker(
        vec![entry(id, hosts, any_public, &[up.port()], open_local())],
        dns(names),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    Rig {
        broker,
        keyring,
        hits,
        port: up.port(),
    }
}

fn hits(h: &Arc<AtomicUsize>) -> usize {
    h.load(Ordering::SeqCst)
}

// ---- tests ------------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn allowed_host_fetch_returns_the_upstream_body_over_validated_tls() {
    let r = rig(
        "t-allowed",
        &["*.pub.test"],
        false,
        &[("api.pub.test", vec![local()]), ("x.pub.test", vec![local()])],
    )
    .await;
    let tok = token(&r.keyring, "pallowed", &["t-allowed"]);
    let reply = get(
        r.broker,
        &format!("/t-allowed/api.pub.test:{}/hello?x=1", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    let v: serde_json::Value = serde_json::from_str(&reply.body).unwrap();
    assert_eq!((v["path"].as_str(), v["query"].as_str()), (Some("/hello"), Some("x=1")));
    // The Host header the external server sees is the NAME (and port), never the pinned IP.
    assert_eq!(v["headers"]["host"], format!("api.pub.test:{}", r.port));
    assert_eq!(hits(&r.hits), 1);
    let second = get(
        r.broker,
        &format!("/t-allowed/x.pub.test:{}/y", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        second.status,
        StatusCode::OK,
        "another name under the same glob and certificate"
    );
    let lines = audit_lines("t-allowed");
    assert_eq!(lines.len(), 2, "one audit line per request: {lines:?}");
    assert_eq!(
        lines[0],
        format!("kubeclaw-broker: audit principal=pallowed workload=job-1 entry=t-allowed kind=public host=api.pub.test port={} decision=allowed status=200 reason=-", r.port)
    );
}

#[tokio::test]
async fn host_outside_the_globs_is_refused_before_dialling() {
    let r = rig(
        "t-glob",
        &["*.pub.test"],
        false,
        &[("evil.example.net", vec![local()]), ("x.pub.test", vec![local()])],
    )
    .await;
    let tok = token(&r.keyring, "pglob", &["t-glob"]);
    let denied = get(
        r.broker,
        &format!("/t-glob/evil.example.net:{}/", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        (denied.status, denied.body.as_str()),
        (StatusCode::FORBIDDEN, "destination not allowed")
    );
    assert_eq!(hits(&r.hits), 0, "nothing was dialled");
    assert!(audit_lines("t-glob")[0].ends_with(&format!(
        "host=evil.example.net port={} decision=denied status=- reason=not_admitted",
        r.port
    )));
    // Control: the same request shape on a name the glob admits succeeds.
    let ok = get(r.broker, &format!("/t-glob/x.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(hits(&r.hits), 1);
}

#[tokio::test]
async fn ip_literal_host_is_refused() {
    let r = rig("t-iplit", &[], true, &[("api.pub.test", vec![local()])]).await;
    let tok = token(&r.keyring, "piplit", &["t-iplit"]);
    for literal in [
        "127.0.0.1".to_string(),
        local_non_loopback_ipv4().to_string(),
        "2130706433".to_string(),
        "0x7f.1".to_string(),
    ] {
        let reply = get(r.broker, &format!("/t-iplit/{literal}:{}/", r.port), Some(&tok), &[]).await;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::FORBIDDEN, "destination not allowed"),
            "{literal}"
        );
    }
    assert_eq!(hits(&r.hits), 0);
    let lines = audit_lines("t-iplit");
    assert_eq!(lines.len(), 4);
    assert!(
        lines
            .iter()
            .all(|l| l.ends_with("host=- port=- decision=denied status=- reason=not_admitted")),
        "{lines:?}"
    );
    // Control: a name under the very same any_public entry works.
    let ok = get(r.broker, &format!("/t-iplit/api.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK);
}

#[tokio::test]
async fn a_name_resolving_to_a_denied_range_is_refused_with_an_audit_line() {
    let r = rig(
        "t-ranges",
        &["*.pub.test"],
        false,
        &[
            ("cluster.pub.test", vec![IpAddr::V4("10.96.0.5".parse().unwrap())]),
            ("meta.pub.test", vec![IpAddr::V4("169.254.169.254".parse().unwrap())]),
            ("loop.pub.test", vec![IpAddr::V4("127.0.0.1".parse().unwrap())]),
            ("priv.pub.test", vec![IpAddr::V4("192.168.9.9".parse().unwrap())]),
            ("api.pub.test", vec![local()]),
        ],
    )
    .await;
    let tok = token(&r.keyring, "pranges", &["t-ranges"]);
    for name in ["cluster.pub.test", "meta.pub.test", "loop.pub.test", "priv.pub.test"] {
        let reply = get(r.broker, &format!("/t-ranges/{name}:{}/", r.port), Some(&tok), &[]).await;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::FORBIDDEN, "destination not allowed"),
            "{name}"
        );
        let last = audit_lines("t-ranges").pop().unwrap();
        assert!(
            last.ends_with(&format!("host={name} port={} decision=denied status=- reason=deny_list", r.port)),
            "{last}"
        );
    }
    assert_eq!(hits(&r.hits), 0);
    // Control: the name that resolves to the (opened) local fixture is fetched.
    let ok = get(
        r.broker,
        &format!("/t-ranges/api.pub.test:{}/", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(hits(&r.hits), 1);
}

#[tokio::test]
async fn allow_private_cidrs_never_opens_a_non_overridable_range() {
    // Startup side: these can never be opened, whatever the entry declares.
    for cidr in [
        "127.0.0.0/8",
        "169.254.0.0/16",
        "10.96.0.0/16",
        "10.0.0.0/8",
        "8.8.8.0/24",
    ] {
        let catalog = Catalog {
            entries: vec![entry(
                "t-allow",
                &["*.pub.test"],
                false,
                &[443],
                vec![cidr.parse().unwrap()],
            )],
        };
        assert!(
            catalog.into_servable(&internal_ranges(), None).is_err(),
            "{cidr} must refuse to load"
        );
    }
    // Control: a private /32 loads.
    let ok = Catalog {
        entries: vec![entry(
            "t-allow",
            &["*.pub.test"],
            false,
            &[443],
            vec!["192.168.9.9/32".parse().unwrap()],
        )],
    };
    assert!(ok.into_servable(&internal_ranges(), None).is_ok());
    // Request side: an entry that opens 192.168.9.9/32 does not open its sibling .10.
    let pki = make_pki();
    let (broker, keyring) = spawn_broker(
        vec![entry(
            "t-sibling",
            &["*.pub.test"],
            false,
            &[443],
            vec!["192.168.9.9/32".parse().unwrap()],
        )],
        dns(&[("sib.pub.test", vec![IpAddr::V4("192.168.9.10".parse().unwrap())])]),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "psibling", &["t-sibling"]);
    let reply = get(broker, "/t-sibling/sib.pub.test/", Some(&tok), &[]).await;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::FORBIDDEN, "destination not allowed")
    );
}

#[tokio::test]
async fn an_aaaa_only_name_is_refused() {
    let r = rig(
        "t-aaaa",
        &["*.pub.test"],
        false,
        &[
            ("six.pub.test", vec![IpAddr::V6("2001:db8::1".parse().unwrap())]),
            ("api.pub.test", vec![local()]),
        ],
    )
    .await;
    let tok = token(&r.keyring, "paaaa", &["t-aaaa"]);
    let reply = get(r.broker, &format!("/t-aaaa/six.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::FORBIDDEN, "destination not allowed")
    );
    assert_eq!(hits(&r.hits), 0);
    let ok = get(r.broker, &format!("/t-aaaa/api.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK, "control: an IPv4 name works");
}

#[tokio::test]
async fn a_mixed_answer_dials_only_the_surviving_address() {
    let r = rig(
        "t-mixed",
        &["*.pub.test"],
        false,
        &[
            ("api.pub.test", vec![IpAddr::V4("10.96.0.5".parse().unwrap()), local()]),
            ("x.pub.test", vec![IpAddr::V4("10.96.0.5".parse().unwrap())]),
        ],
    )
    .await;
    let tok = token(&r.keyring, "pmixed", &["t-mixed"]);
    let ok = get(r.broker, &format!("/t-mixed/api.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK, "{}", ok.body);
    assert_eq!(
        hits(&r.hits),
        1,
        "the denied cluster address was dropped, the local one dialled"
    );
    let denied = get(r.broker, &format!("/t-mixed/x.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(
        denied.status,
        StatusCode::FORBIDDEN,
        "control: when nothing survives the request is refused"
    );
    assert_eq!(hits(&r.hits), 1);
}

#[tokio::test]
async fn a_redirect_is_returned_to_the_caller_unfollowed() {
    let pki = make_pki();
    let (target, target_hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    let location = format!("https://x.pub.test:{}/internal", target.port());
    let (redirector, redirect_hits) = spawn_tls_upstream(&pki, Upstream::RedirectTo(location.clone())).await;
    let (broker, keyring) = spawn_broker(
        vec![entry(
            "t-redirect",
            &["*.pub.test"],
            false,
            &[redirector.port(), target.port()],
            open_local(),
        )],
        dns(&[("api.pub.test", vec![local()]), ("x.pub.test", vec![local()])]),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "predirect", &["t-redirect"]);
    let reply = get(
        broker,
        &format!("/t-redirect/api.pub.test:{}/go", redirector.port()),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(reply.status, StatusCode::FOUND);
    assert_eq!(reply.headers.get(header::LOCATION).unwrap().to_str().unwrap(), location);
    assert_eq!(
        (hits(&redirect_hits), hits(&target_hits)),
        (1, 0),
        "the Location target was never dialled"
    );
    assert!(audit_lines("t-redirect")[0].ends_with(&format!("port={} decision=allowed status=302 reason=-", redirector.port())));
    // Control: the counter does move when the target IS requested through the broker.
    let direct = get(
        broker,
        &format!("/t-redirect/x.pub.test:{}/internal", target.port()),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(direct.status, StatusCode::OK);
    assert_eq!(hits(&target_hits), 1);
}

#[tokio::test]
async fn no_token_is_401_for_a_valid_and_an_invalid_destination_alike() {
    let r = rig("t-token", &["*.pub.test"], false, &[("api.pub.test", vec![local()])]).await;
    let valid = get(r.broker, &format!("/t-token/api.pub.test:{}/x", r.port), None, &[]).await;
    let invalid = get(r.broker, "/t-token/127.0.0.1:1/x", None, &[]).await;
    let nonsense = get(r.broker, "/t-token/Not%20A%20Name:zzz/x", None, &[]).await;
    for reply in [&valid, &invalid, &nonsense] {
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            reply.body, valid.body,
            "an unauthenticated caller learns nothing about the host list"
        );
    }
    // The token failure is audited without parsing the destination: host=- port=-.
    let lines = audit_lines("t-token");
    assert_eq!(lines.len(), 3);
    for l in &lines {
        assert_eq!(l, "kubeclaw-broker: audit principal=anonymous workload=- entry=t-token kind=public host=- port=- decision=denied status=- reason=no_credential");
    }
    // A token naming another entry: 403 credential not authorized, still host=-.
    let other = token(&r.keyring, "pother", &["some-other-entry"]);
    let wrong = get(
        r.broker,
        &format!("/t-token/api.pub.test:{}/x", r.port),
        Some(&other),
        &[],
    )
    .await;
    assert_eq!(
        (wrong.status, wrong.body.as_str()),
        (StatusCode::FORBIDDEN, "credential not authorized")
    );
    assert!(audit_lines("t-token").pop().unwrap().starts_with(
        "kubeclaw-broker: audit principal=pother workload=job-1 entry=t-token kind=public host=- port=- decision=denied"
    ));
    let garbage = get(
        r.broker,
        &format!("/t-token/api.pub.test:{}/x", r.port),
        Some("nope"),
        &[],
    )
    .await;
    assert_eq!(garbage.status, StatusCode::UNAUTHORIZED);
    assert_eq!(hits(&r.hits), 0, "no refused request reached the upstream");
    // Control: a valid token for the entry is allowed.
    let good = token(&r.keyring, "pgood", &["t-token"]);
    let ok = get(
        r.broker,
        &format!("/t-token/api.pub.test:{}/x", r.port),
        Some(&good),
        &[],
    )
    .await;
    assert_eq!(ok.status, StatusCode::OK);
    assert_eq!(hits(&r.hits), 1);
}

#[tokio::test]
async fn a_port_outside_ports_is_refused_including_the_default_443() {
    let r = rig("t-port", &["*.pub.test"], false, &[("api.pub.test", vec![local()])]).await;
    let tok = token(&r.keyring, "pport", &["t-port"]);
    let other_port = get(r.broker, "/t-port/api.pub.test:1/", Some(&tok), &[]).await;
    let default_port = get(r.broker, "/t-port/api.pub.test/", Some(&tok), &[]).await;
    for reply in [&other_port, &default_port] {
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::FORBIDDEN, "destination not allowed")
        );
    }
    assert_eq!(hits(&r.hits), 0);
    let lines = audit_lines("t-port");
    assert!(
        lines[0].ends_with("host=api.pub.test port=1 decision=denied status=- reason=not_admitted"),
        "{lines:?}"
    );
    assert!(
        lines[1].ends_with("host=api.pub.test port=443 decision=denied status=- reason=not_admitted"),
        "{lines:?}"
    );
    let ok = get(r.broker, &format!("/t-port/api.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK, "control: the listed port works");
}

#[tokio::test]
async fn malformed_destinations_are_403_never_500_and_traversal_is_400() {
    let r = rig("t-mal", &["*.pub.test"], false, &[("api.pub.test", vec![local()])]).await;
    let tok = token(&r.keyring, "pmal", &["t-mal"]);
    for bad in [
        "Api.pub.test:PORT/",
        "api.pub.test.:PORT/",
        "api.pub.test:0/",
        "api.pub.test:99999/",
        "api.pub.test:+1/",
        "a%40b.pub.test:PORT/",
        "localhost/",
        "/",
        ":PORT/",
    ] {
        let path = format!("/t-mal/{}", bad.replace("PORT", &r.port.to_string()));
        let reply = get(r.broker, &path, Some(&tok), &[]).await;
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (StatusCode::FORBIDDEN, "destination not allowed"),
            "{bad}"
        );
    }
    // reqwest normalises `..` (even percent-encoded) before a byte goes on the wire, so traversal is sent as a raw request
    // target, exactly like tests/proxy.rs does.
    for traversal in ["/x/../admin", "/x/%2e%2e/admin", "/%2E%2E/admin", "/a%2f..%2fadmin"] {
        let (status, body) = raw_get(r.broker, &format!("/t-mal/api.pub.test:{}{traversal}", r.port), &tok).await;
        assert_eq!(
            (status, body.as_str()),
            (400, "path traversal is not allowed"),
            "{traversal}"
        );
    }
    assert_eq!(hits(&r.hits), 0);
    let ok = get(r.broker, &format!("/t-mal/api.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK);
}

#[tokio::test]
async fn a_plaintext_upstream_is_refused() {
    let pki = make_pki();
    let (plain, plain_hits) = spawn_plain_upstream().await;
    let (broker, keyring) = spawn_broker(
        vec![entry("t-plain", &["*.pub.test"], false, &[plain.port()], open_local())],
        dns(&[("plain.pub.test", vec![local()])]),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "pplain", &["t-plain"]);
    let reply = get(
        broker,
        &format!("/t-plain/plain.pub.test:{}/", plain.port()),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::BAD_GATEWAY, "upstream request failed")
    );
    assert_eq!(
        hits(&plain_hits),
        0,
        "the TLS ClientHello is not an HTTP request: the plaintext handler never ran"
    );
    assert!(audit_lines("t-plain")[0].ends_with(&format!(
        "host=plain.pub.test port={} decision=error status=- reason=tls_failed",
        plain.port()
    )));
}

#[tokio::test]
async fn a_certificate_for_another_name_is_refused() {
    let r = rig(
        "t-cert",
        &["*.pub.test"],
        false,
        &[("wrong.pub.test", vec![local()]), ("x.pub.test", vec![local()])],
    )
    .await;
    let tok = token(&r.keyring, "pcert", &["t-cert"]);
    let reply = get(
        r.broker,
        &format!("/t-cert/wrong.pub.test:{}/", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::BAD_GATEWAY, "upstream request failed")
    );
    assert!(audit_lines("t-cert")[0].ends_with(&format!("host=wrong.pub.test port={} decision=error status=- reason=tls_failed", r.port)));
    // Control: the same server, a name its certificate covers.
    let ok = get(r.broker, &format!("/t-cert/x.pub.test:{}/", r.port), Some(&tok), &[]).await;
    assert_eq!(ok.status, StatusCode::OK);
}

#[tokio::test]
async fn every_branch_logs_exactly_one_audit_line_and_never_the_path_or_query() {
    let pki = make_pki();
    let (tls, _tls_hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    let (plain, _plain_hits) = spawn_plain_upstream().await;
    let (redirector, _) =
        spawn_tls_upstream(&pki, Upstream::RedirectTo("https://x.pub.test/elsewhere".to_string())).await;
    let (broker, keyring) = spawn_broker(
        vec![entry(
            "t-leak",
            &["*.pub.test"],
            false,
            &[tls.port(), plain.port(), redirector.port()],
            open_local(),
        )],
        dns(&[
            ("api.pub.test", vec![local()]),
            ("x.pub.test", vec![local()]),
            ("wrong.pub.test", vec![local()]),
            ("plain.pub.test", vec![local()]),
            ("cluster.pub.test", vec![IpAddr::V4("10.96.0.5".parse().unwrap())]),
            ("evil.example.net", vec![local()]),
        ]),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "pleak", &["t-leak"]);
    let (t, p, rd) = (tls.port(), plain.port(), redirector.port());
    let branches: Vec<(String, StatusCode)> = vec![
        (format!("api.pub.test:{t}"), StatusCode::OK),
        (format!("evil.example.net:{t}"), StatusCode::FORBIDDEN),
        (format!("cluster.pub.test:{t}"), StatusCode::FORBIDDEN),
        (format!("wrong.pub.test:{t}"), StatusCode::BAD_GATEWAY),
        (format!("plain.pub.test:{p}"), StatusCode::BAD_GATEWAY),
        (format!("api.pub.test:{rd}"), StatusCode::FOUND),
        ("api.pub.test:1".to_string(), StatusCode::FORBIDDEN),
        (format!("Api.pub.test:{t}"), StatusCode::FORBIDDEN),
    ];
    for (dest, expect) in branches {
        let before = audit_lines("t-leak").len();
        let reply = get(
            broker,
            &format!("/t-leak/{dest}/secret-path?token=s3cret"),
            Some(&tok),
            &[],
        )
        .await;
        assert_eq!(reply.status, expect, "{dest}: {}", reply.body);
        assert_eq!(
            audit_lines("t-leak").len(),
            before + 1,
            "{dest}: exactly one audit line per request"
        );
    }
    // Every line this entry produced is a `kind=public` line: no branch fell back to the Range/Host `audit_line` format.
    assert!(
        audit_lines("t-leak").iter().all(|l| l.contains(" kind=public host=")),
        "{:?}",
        audit_lines("t-leak")
    );
    let everything = LOG_LINES.get().unwrap().lock().unwrap().join("\n");
    for needle in ["s3cret", "secret-path"] {
        assert!(
            !everything.contains(needle),
            "{needle} leaked into the operator log:\n{everything}"
        );
    }
}

#[tokio::test]
async fn proxy_authorization_is_not_forwarded_to_a_public_host() {
    let r = rig("t-headers", &["*.pub.test"], false, &[("api.pub.test", vec![local()])]).await;
    let tok = token(&r.keyring, "pheaders", &["t-headers"]);
    let reply = get(
        r.broker,
        &format!("/t-headers/api.pub.test:{}/h", r.port),
        Some(&tok),
        &[
            ("proxy-authorization", "Basic abc"),
            ("authorization", "Bearer client"),
            ("cookie", "a=b"),
            ("x-custom", "c"),
            ("x-forwarded-for", "1.2.3.4"),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let received = &serde_json::from_str::<serde_json::Value>(&reply.body).unwrap()["headers"];
    // Controls: everything else is passed through unchanged (spec 4.4).
    assert_eq!(received["x-custom"], "c");
    assert_eq!(received["cookie"], "a=b");
    assert_eq!(received["x-forwarded-for"], "1.2.3.4");
    for gone in ["proxy-authorization", "authorization", "x-kubeclaw-token"] {
        assert!(
            received.get(gone).is_none(),
            "{gone} reached the external server: {received}"
        );
    }
}

#[tokio::test]
async fn the_static_client_is_never_used_for_public() {
    let pki = make_pki();
    let (up, up_hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    // A client that WOULD reach the fixture for this name: an override to the real server and no certificate checks.
    let static_client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .resolve("static.pub.test", SocketAddr::new(local(), up.port()))
        .build()
        .unwrap();
    let (broker, keyring) = spawn_broker(
        vec![entry("t-static", &["*.pub.test"], false, &[up.port()], vec![])],
        // The public resolver sees a cluster address for the same name: only the public path may refuse it.
        dns(&[("static.pub.test", vec![IpAddr::V4("10.96.0.5".parse().unwrap())])]),
        &pki.ca_pem,
        static_client.clone(),
    )
    .await;
    let tok = token(&keyring, "pstatic", &["t-static"]);
    let reply = get(
        broker,
        &format!("/t-static/static.pub.test:{}/", up.port()),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        (reply.status, reply.body.as_str()),
        (StatusCode::FORBIDDEN, "destination not allowed")
    );
    assert_eq!(
        hits(&up_hits),
        0,
        "mutation: routing Public through state.http would answer 200 and move this counter"
    );
    // Control: the static client really does reach the fixture for that name.
    let direct = static_client
        .get(format!("https://static.pub.test:{}/", up.port()))
        .send()
        .await
        .unwrap();
    assert_eq!(direct.status(), StatusCode::OK);
    assert_eq!(hits(&up_hits), 1);
}

struct Flipping {
    calls: Arc<AtomicUsize>,
    first: Vec<IpAddr>,
    later: Vec<IpAddr>,
}

#[async_trait::async_trait]
impl Resolver for Flipping {
    async fn lookup(&self, _host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let ips = if n == 0 { &self.first } else { &self.later };
        Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
    }
}

#[tokio::test]
async fn a_resolver_that_flips_its_answer_is_decided_on_the_answer_that_is_dialed() {
    let pki = make_pki();
    let (up, up_hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let flipping = Arc::new(Flipping {
        calls: calls.clone(),
        first: vec![local()],
        later: vec![IpAddr::V4("10.96.0.5".parse().unwrap())],
    });
    let (broker, keyring) = spawn_broker(
        vec![entry("t-flip", &["*.pub.test"], false, &[up.port()], open_local())],
        flipping,
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "pflip", &["t-flip"]);
    let api = format!("/t-flip/api.pub.test:{}/", up.port());
    let x = format!("/t-flip/x.pub.test:{}/", up.port());
    // One lookup per fresh connection, and the connection goes to exactly what that lookup returned.
    assert_eq!(get(broker, &api, Some(&tok), &[]).await.status, StatusCode::OK);
    assert_eq!((calls.load(Ordering::SeqCst), hits(&up_hits)), (1, 1));
    // A different authority has no pooled connection: it is looked up again, the answer is now denied, nothing is dialled.
    assert_eq!(get(broker, &x, Some(&tok), &[]).await.status, StatusCode::FORBIDDEN);
    assert_eq!((calls.load(Ordering::SeqCst), hits(&up_hits)), (2, 1));
    // The first authority again: either the pooled connection to the address validated at connect time is reused (no new
    // lookup, 200) or a fresh lookup happens and is refused (403). Never 200 on a fresh lookup of a denied answer.
    let again = get(broker, &api, Some(&tok), &[]).await.status;
    match calls.load(Ordering::SeqCst) {
        2 => assert_eq!(again, StatusCode::OK, "pooled connection, no second lookup"),
        3 => assert_eq!(
            again,
            StatusCode::FORBIDDEN,
            "a fresh lookup is filtered like the first"
        ),
        n => panic!("unexpected lookup count {n}"),
    }
}

#[tokio::test]
async fn one_entrys_allow_private_cidrs_never_opens_a_sibling_entry() {
    assert!(
        local_ip_is_private(),
        "this test needs a private-space local interface (the opened /32 is what differs)"
    );
    let pki = make_pki();
    let (up, up_hits) = spawn_tls_upstream(&pki, Upstream::Echo).await;
    let (broker, keyring) = spawn_broker(
        vec![
            entry("t-open", &["*.pub.test"], false, &[up.port()], open_local()),
            entry("t-closed", &["*.pub.test"], false, &[up.port()], vec![]),
        ],
        dns(&[("api.pub.test", vec![local()])]),
        &pki.ca_pem,
        reqwest::Client::new(),
    )
    .await;
    let tok = token(&keyring, "psib", &["t-open", "t-closed"]);
    let closed = get(
        broker,
        &format!("/t-closed/api.pub.test:{}/", up.port()),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        (closed.status, closed.body.as_str()),
        (StatusCode::FORBIDDEN, "destination not allowed")
    );
    assert_eq!(hits(&up_hits), 0);
    let open = get(broker, &format!("/t-open/api.pub.test:{}/", up.port()), Some(&tok), &[]).await;
    assert_eq!(
        open.status,
        StatusCode::OK,
        "control: the entry that lists the /32 reaches the same address"
    );
}

#[tokio::test]
async fn a_websocket_upgrade_to_a_public_entry_is_refused() {
    let r = rig("t-ws", &["*.pub.test"], false, &[("api.pub.test", vec![local()])]).await;
    let tok = token(&r.keyring, "pws", &["t-ws"]);
    let reply = get(
        r.broker,
        &format!("/t-ws/api.pub.test:{}/socket", r.port),
        Some(&tok),
        &[
            ("connection", "Upgrade"),
            ("upgrade", "websocket"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ],
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "websocket upgrades are Host-only");
    assert_eq!(hits(&r.hits), 0);
    let ok = get(
        r.broker,
        &format!("/t-ws/api.pub.test:{}/socket", r.port),
        Some(&tok),
        &[],
    )
    .await;
    assert_eq!(
        ok.status,
        StatusCode::OK,
        "control: the same request without the upgrade headers works"
    );
}
