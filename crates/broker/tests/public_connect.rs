//! Integration: public CONNECT (docs/specs/2026-10-25-v2-https-proxy.md section 7). A real TLS upstream whose certificate is
//! issued by a throwaway CA for `api.pub.test` / `x.pub.test`, the real `broker_service` dispatch, raw CONNECT sockets with
//! a TLS round trip through the pipe, and a real `reqwest` client configured with `Proxy::https("http://k:<token>@broker")`.
//! Every negative has a positive control that differs only in the property under test.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::http::Uri;
use axum::response::{IntoResponse, Json};
use base64::Engine;
use kubeclaw_broker::connect::{Resolver, TunnelConcurrency};
use kubeclaw_broker::dynamic::{private_shared_space, HostMapResolver};
use kubeclaw_broker::proxy::{build_router, AppState, LOG_LINES};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, FileSecretStore, KeyRing, PublicPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn init_log_sink() {
    LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
}

fn local_non_loopback_ipv4() -> Ipv4Addr {
    static ADDR: std::sync::OnceLock<Ipv4Addr> = std::sync::OnceLock::new();
    *ADDR.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        socket.connect("8.8.8.8:80").expect("needs one outbound-routable non-loopback interface");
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
    private_shared_space().iter().any(|n| n.contains(&local_non_loopback_ipv4()))
}

/// The entry's own allow list that lets it dial this host's address (empty when that address is public space).
fn open_local() -> Vec<ipnet::Ipv4Net> {
    if local_ip_is_private() {
        vec![format!("{}/32", local_non_loopback_ipv4()).parse().unwrap()]
    } else {
        vec![]
    }
}

struct Pki {
    ca_pem: String,
    ca_der: Vec<u8>,
    cert_pem: String,
    key_pem: String,
}

fn make_pki() -> Pki {
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.distinguished_name.push(DnType::CommonName, "kubeclaw public connect test ca");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let leaf_params =
        CertificateParams::new(vec!["api.pub.test".to_string(), "x.pub.test".to_string()]).unwrap();
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    Pki {
        ca_pem: ca.pem(),
        ca_der: ca.der().to_vec(),
        cert_pem: leaf.pem(),
        key_pem: leaf_key.serialize_pem(),
    }
}

/// A TLS upstream that answers every request with `{"path": ...}`. Returns its port.
async fn spawn_tls_upstream(pki: &Pki) -> u16 {
    ensure_crypto_provider();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        pki.cert_pem.clone().into_bytes(),
        pki.key_pem.clone().into_bytes(),
    )
    .await
    .unwrap();
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new()
        .fallback(|uri: Uri| async move { Json(serde_json::json!({ "path": uri.path() })).into_response() });
    tokio::spawn(async move {
        axum_server::from_tcp_rustls(listener, config).serve(app.into_make_service()).await.unwrap();
    });
    // The socket is already listening (the kernel queues connects); poll until a connect succeeds, bounded.
    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpStream::connect(("127.0.0.1", addr.port())).await.is_err() {
        assert!(Instant::now() < deadline, "upstream never became connectable");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    addr.port()
}

fn pub_entry(id: &str, hosts: &[&str], any_public: bool, port: u16, allow: Vec<ipnet::Ipv4Net>) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Public {
            public: PublicPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                any_public,
                ports: vec![port],
                allow_private_cidrs: allow,
            },
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn tunnel_entry(id: &str, host: &str, port: u16) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Tunnel { tunnel_host: host.to_string(), tunnel_port: port },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn dns(pairs: &[(&str, Vec<IpAddr>)]) -> Arc<dyn Resolver> {
    Arc::new(HostMapResolver(pairs.iter().map(|(h, ips)| (h.to_string(), ips.clone())).collect::<HashMap<_, _>>()))
}

/// The connect resolver is `AppState.resolver` (not the path-mode client's), so it is the HostMap here.
async fn spawn_broker(entries: Vec<CatalogEntry>, resolver: Arc<dyn Resolver>) -> (SocketAddr, KeyRing) {
    ensure_crypto_provider();
    init_log_sink();
    let internal: Vec<ipnet::Ipv4Net> = vec!["203.0.113.0/24".parse().unwrap(), "10.96.0.0/12".parse().unwrap()];
    let catalog = Catalog { entries }.into_servable(&internal, None).unwrap();
    let keyring = KeyRing::generate("k1");
    let state = Arc::new(AppState {
        catalog,
        keyring: keyring.clone(),
        secrets: Arc::new(FileSecretStore { base_dir: std::env::temp_dir() }),
        http: reqwest::Client::new(),
        static_pins: kubeclaw_broker::decision::PinnedResolver::new(),
        internal_ranges: internal,
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(TunnelConcurrency::default()),
        tunnel_idle_timeout: Duration::from_secs(30),
        ws_concurrency: Arc::new(TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::client_config_with_roots(rustls::RootCertStore::empty()),
        dynamic: None,
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, tower::make::Shared::new(kubeclaw_broker::broker_service(state, router)))
            .await
            .unwrap();
    });
    (addr, keyring)
}

fn token(keyring: &KeyRing, who: &str, creds: &[&str]) -> String {
    let creds: Vec<CredentialId> = creds.iter().map(|c| CredentialId(c.to_string())).collect();
    keyring.mint("job-1", who, &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap()
}

fn basic(token: &str) -> String {
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("any-user:{token}")))
}

/// Sends a CONNECT and reads exactly the response head (byte by byte, so no tunnel byte is swallowed).
async fn connect_raw(broker: SocketAddr, authority: &str, headers: &[(&str, String)]) -> (String, TcpStream) {
    let mut sock = TcpStream::connect(broker).await.unwrap();
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let (mut head, mut b) = (Vec::new(), [0u8; 1]);
    while !head.ends_with(b"\r\n\r\n") {
        if sock.read(&mut b).await.unwrap() == 0 {
            break;
        }
        head.push(b[0]);
    }
    (String::from_utf8_lossy(&head).to_string(), sock)
}

fn status(head: &str) -> u16 {
    head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).expect("a status line")
}

/// A TLS client handshake over the tunnel (trusting only the test CA), then one GET; returns the raw response text.
async fn tls_get(sock: TcpStream, pki: &Pki, name: &str, path: &str) -> String {
    ensure_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(rustls::pki_types::CertificateDer::from(pki.ca_der.clone())).unwrap();
    let cfg = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(cfg));
    let server_name = rustls::pki_types::ServerName::try_from(name.to_string()).unwrap();
    let mut tls = connector.connect(server_name, sock).await.expect("TLS handshake through the tunnel");
    tls.write_all(format!("GET {path} HTTP/1.1\r\nHost: {name}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    let _ = tls.read_to_end(&mut out).await;
    String::from_utf8_lossy(&out).to_string()
}

fn lines(pred: impl Fn(&str) -> bool) -> Vec<String> {
    LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("kubeclaw-broker: tunnel_audit ") && l.contains(" kind=public ") && pred(l))
        .cloned()
        .collect()
}

fn for_principal(p: &str) -> Vec<String> {
    lines(|l| l.contains(&format!(" principal={p} ")))
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct Rig {
    pki: Pki,
    port: u16,
    broker: SocketAddr,
    keyring: KeyRing,
}

/// One TLS echo upstream, one entry `id` admitting `hosts` on the upstream's port, names resolving to this host.
async fn rig(id: &str, hosts: &[&str]) -> Rig {
    let pki = make_pki();
    let port = spawn_tls_upstream(&pki).await;
    let (broker, keyring) = spawn_broker(
        vec![pub_entry(id, hosts, false, port, open_local())],
        dns(&[("api.pub.test", vec![local()]), ("x.pub.test", vec![local()]), ("other.pub.test", vec![local()])]),
    )
    .await;
    Rig { pki, port, broker, keyring }
}

#[tokio::test]
async fn basic_auth_opens_a_pipe_and_a_tls_round_trip_with_open_and_close_audit() {
    let r = rig("pc-basic", &["api.pub.test"]).await;
    let tok = token(&r.keyring, "pc-basic-p", &["pc-basic"]);
    let authority = format!("api.pub.test:{}", r.port);
    let (head, sock) = connect_raw(r.broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    let body = tls_get(sock, &r.pki, "api.pub.test", "/hello").await;
    assert!(body.contains("\"path\":\"/hello\""), "TLS ran end to end through the pipe: {body}");
    let want_open = format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=public principal=pc-basic-p workload=job-1 entry=pc-basic host={authority} dest={}:{} decision=allowed reason=-",
        local_non_loopback_ipv4(),
        r.port
    );
    assert!(for_principal("pc-basic-p").contains(&want_open), "{:#?}", for_principal("pc-basic-p"));
    wait_for("the close line", || {
        for_principal("pc-basic-p").iter().any(|l| {
            l.contains(" event=close ")
                && l.contains(&format!("entry=pc-basic host={authority} dest="))
                && l.contains(" bytes_sent=")
                && l.contains(" bytes_received=")
                && l.ends_with(" decision=closed reason=-")
        })
    })
    .await;
    let close = for_principal("pc-basic-p").into_iter().find(|l| l.contains(" event=close ")).unwrap();
    assert!(!close.contains("bytes_sent=0 "), "the TLS handshake moved bytes: {close}");
    assert!(!close.contains("bytes_received=0 "), "the upstream answered: {close}");
}

#[tokio::test]
async fn x_kubeclaw_token_header_opens_the_same_pipe() {
    let r = rig("pc-hdr", &["api.pub.test"]).await;
    let tok = token(&r.keyring, "pc-hdr-p", &["pc-hdr"]);
    let (head, sock) =
        connect_raw(r.broker, &format!("api.pub.test:{}", r.port), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert!(tls_get(sock, &r.pki, "api.pub.test", "/h").await.contains("\"path\":\"/h\""));
}

#[tokio::test]
async fn no_credential_gets_407_with_the_challenge_and_an_anonymous_audit_line() {
    let r = rig("pc-407", &["api.pub.test"]).await;
    let (head, _s) = connect_raw(r.broker, &format!("nocred.pub.test:{}", r.port), &[]).await;
    assert_eq!(status(&head), 407, "{head}");
    assert!(head.to_ascii_lowercase().contains("proxy-authenticate: basic realm=\"kubeclaw\""), "{head}");
    let want = format!(" host=nocred.pub.test:{} ", r.port);
    assert!(lines(|l| l.contains(&want)).iter().any(|l| {
        l.contains("principal=anonymous workload=- entry=unknown") && l.ends_with("dest=- decision=denied reason=no_credential")
    }));
    // Control: the same broker with a credential for an admitted name is not a 407.
    let tok = token(&r.keyring, "pc-407-p", &["pc-407"]);
    let (head, _s) = connect_raw(r.broker, &format!("api.pub.test:{}", r.port), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
}

#[tokio::test]
async fn refusals_are_403_with_a_positive_control() {
    let r = rig("pc-403", &["api.pub.test"]).await;
    let port = r.port;
    let good = token(&r.keyring, "pc-403-p", &["pc-403"]);
    // Control: admitted name, right token.
    let (head, _s) = connect_raw(r.broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", good.clone())]).await;
    assert_eq!(status(&head), 200, "control: {head}");
    let other_entry = token(&r.keyring, "pc-403-other", &["some-other-entry"]);
    let bad_port = port.wrapping_add(1).max(1);
    // (label, authority, token, principal, audited host, reason)
    for (label, authority, tok, who, reason) in [
        ("host outside hosts", format!("other.pub.test:{port}"), good.clone(), "pc-403-p", "not_admitted"),
        ("port not listed", format!("api.pub.test:{bad_port}"), good.clone(), "pc-403-p", "not_admitted"),
        ("token not naming the entry", format!("api.pub.test:{port}"), other_entry, "pc-403-other", "not_admitted"),
        ("a single-label name", format!("localhost:{port}"), good.clone(), "pc-403-p", "not_admitted"),
        ("an invalid token", format!("api.pub.test:{port}"), "not.a.jwt".to_string(), "anonymous", "invalid_token"),
    ] {
        let (head, _s) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", tok)]).await;
        assert_eq!(status(&head), 403, "{label}: {head}");
        let lines = for_principal(who);
        assert!(
            lines.iter().any(|l| l.contains(&format!(" host={authority} ")) && l.ends_with(&format!("decision=denied reason={reason}"))),
            "{label}: expected reason={reason}: {lines:#?}"
        );
    }
    // Plan ruling 1 (tcp entries): a strict IPv4 literal no tcp entry in creds admits is `not_admitted`, audited
    // kind=tcp (item 2 audited it bad_host, kind=public).
    let literal = format!("{}:{port}", local());
    let (head, _s) = connect_raw(r.broker, &literal, &[("x-kubeclaw-token", good.clone())]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(LOG_LINES.get().unwrap().lock().unwrap().iter().any(|l| {
        l.contains(" kind=tcp principal=pc-403-p workload=job-1 entry=unknown ")
            && l.contains(&format!(" host={literal} "))
            && l.ends_with("decision=denied reason=not_admitted")
    }));
    // S4: a TUNNEL token is not a 403: on a non-Tunnel authority it keeps the old 404 + old denial line.
    let tunnel_tok = r
        .keyring
        .mint_tunnel("w", "channel:x", &[CredentialId("pc-403".into())], Duration::from_secs(60))
        .unwrap();
    let (head, _s) = connect_raw(r.broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", tunnel_tok)]).await;
    assert_eq!(status(&head), 404, "{head}");
    assert!(LOG_LINES.get().unwrap().lock().unwrap().iter().any(|l| {
        l.ends_with(&format!("tunnel_audit event=connect principal=anonymous workload=- entry=unknown dest=api.pub.test:{port} decision=denied reason=invalid_token"))
    }));
}

#[tokio::test]
async fn a_name_that_does_not_resolve_is_403_dns_failed() {
    let r = rig("pc-dns", &["*.pub.test"]).await;
    let tok = token(&r.keyring, "pc-dns-p", &["pc-dns"]);
    let (head, _s) = connect_raw(r.broker, &format!("missing.pub.test:{}", r.port), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(for_principal("pc-dns-p").iter().any(|l| l.ends_with("decision=denied reason=dns_failed")));
    // Control: a name the resolver knows, same entry, same token, opens.
    let tok = token(&r.keyring, "pc-dns-p", &["pc-dns"]);
    let (head, _s) = connect_raw(r.broker, &format!("api.pub.test:{}", r.port), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "control: {head}");
}

#[tokio::test]
async fn a_dead_port_is_502_dial_failed() {
    let dead = {
        let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let (broker, keyring) = spawn_broker(
        vec![pub_entry("pc-502", &["api.pub.test"], false, dead, open_local())],
        dns(&[("api.pub.test", vec![local()])]),
    )
    .await;
    let tok = token(&keyring, "pc-502-p", &["pc-502"]);
    let (head, _s) = connect_raw(broker, &format!("api.pub.test:{dead}"), &[("x-kubeclaw-token", tok.clone())]).await;
    assert_eq!(status(&head), 502, "{head}");
    assert!(for_principal("pc-502-p").iter().any(|l| l.ends_with("decision=denied reason=dial_failed")));
    // Control: the same entry and token reach a live listener on that port (so the 502 above was the dead port alone).
    let mut live = None;
    for _ in 0..20 {
        match tokio::net::TcpListener::bind(("0.0.0.0", dead)).await {
            Ok(l) => {
                live = Some(l);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
    let live = live.expect("rebind the freed port");
    tokio::spawn(async move { let _ = live.accept().await; });
    let (head, _s) = connect_raw(broker, &format!("api.pub.test:{dead}"), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "control: {head}");
}

/// Review Focus 5: a Tunnel-matching authority is the unchanged Tunnel flow, which ignores Proxy-Authorization and never
/// accepts a broker token (H2/H5/H6).
#[tokio::test]
async fn tunnel_authorities_are_unchanged_and_ignore_proxy_authorization() {
    let pki = make_pki();
    let port = spawn_tls_upstream(&pki).await;
    let (broker, keyring) = spawn_broker(
        vec![
            pub_entry("pc-tun-pub", &["api.pub.test"], false, port, open_local()),
            tunnel_entry("pc-tun", "tun.pub.test", 6000),
        ],
        dns(&[("api.pub.test", vec![local()])]),
    )
    .await;
    let broker_tok = token(&keyring, "pc-tun-p", &["pc-tun", "pc-tun-pub"]);
    // No token on the Tunnel authority: 401 (not 407).
    let (head, _s) = connect_raw(broker, "tun.pub.test:6000", &[]).await;
    assert_eq!(status(&head), 401, "{head}");
    // Proxy-Authorization is NOT a Tunnel credential: still 401.
    let (head, _s) = connect_raw(broker, "tun.pub.test:6000", &[("Proxy-Authorization", basic(&broker_tok))]).await;
    assert_eq!(status(&head), 401, "{head}");
    // A broker token in x-kubeclaw-token never opens a Tunnel (verify_tunnel refuses its typ): 403.
    let (head, _s) = connect_raw(broker, "tun.pub.test:6000", &[("x-kubeclaw-token", broker_tok.clone())]).await;
    assert_eq!(status(&head), 403, "{head}");
    // Control: the same broker token opens the PUBLIC authority.
    let (head, _s) = connect_raw(broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", broker_tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    // Tunnel lines keep their old shape (no `kind=public`).
    assert!(LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("tunnel_audit event=connect principal=anonymous workload=- entry=pc-tun ")));
}

/// H8: ONE lookup, and the dial goes to the first surviving address of that single answer.
#[tokio::test]
async fn one_lookup_and_a_pinned_dial_to_the_first_survivor() {
    struct Counting(Arc<std::sync::atomic::AtomicUsize>, Vec<IpAddr>);
    #[async_trait::async_trait]
    impl Resolver for Counting {
        async fn lookup(&self, _h: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.1.iter().map(|ip| SocketAddr::new(*ip, port)).collect())
        }
    }
    let pki = make_pki();
    let port = spawn_tls_upstream(&pki).await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // First answer is denied (cluster range), the second is this host: the dial must go to the second.
    let resolver = Arc::new(Counting(calls.clone(), vec!["10.96.5.5".parse().unwrap(), local()]));
    let (broker, keyring) = spawn_broker(vec![pub_entry("pc-pin", &["api.pub.test"], false, port, open_local())], resolver).await;
    let tok = token(&keyring, "pc-pin-p", &["pc-pin"]);
    let (head, sock) = connect_raw(broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert!(tls_get(sock, &pki, "api.pub.test", "/pin").await.contains("\"path\":\"/pin\""));
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1, "exactly one lookup, no re-resolution at dial time");
}

/// Review Focus 2 (H4), end to end: the any_public entry has no allow list and comes first; the narrow entry opens the
/// private /32. Fails loudly (no skip) when this host has no private address.
#[tokio::test]
async fn h4_fallback_dials_through_the_entry_that_opens_the_address() {
    // No silent skip: the shadowing case needs an address only the second entry opens.
    assert!(
        local_ip_is_private(),
        "h4_fallback needs this host to have a private/shared-space IPv4 address (the gate host does); got {}",
        local_non_loopback_ipv4()
    );
    let pki = make_pki();
    let port = spawn_tls_upstream(&pki).await;
    let (broker, keyring) = spawn_broker(
        vec![
            pub_entry("pc-h4-a-any", &[], true, port, vec![]),
            pub_entry("pc-h4-b-narrow", &["api.pub.test"], false, port, open_local()),
        ],
        dns(&[("api.pub.test", vec![local()])]),
    )
    .await;
    let both = token(&keyring, "pc-h4-p", &["pc-h4-a-any", "pc-h4-b-narrow"]);
    let (head, sock) = connect_raw(broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", both)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert!(tls_get(sock, &pki, "api.pub.test", "/h4").await.contains("\"path\":\"/h4\""));
    assert!(for_principal("pc-h4-p")
        .iter()
        .any(|l| l.contains(" entry=pc-h4-b-narrow ") && l.contains("decision=allowed")));
    // Control: with only the shadowing entry the same private answer is refused.
    let only_any = token(&keyring, "pc-h4-q", &["pc-h4-a-any"]);
    let (head, _s) = connect_raw(broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", only_any)]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(for_principal("pc-h4-q").iter().any(|l| l.ends_with("decision=denied reason=deny_list")));
}

/// Review Focus 3 (H9): 32 pipes for one principal are fine, the 33rd is 503, another principal is unaffected, and
/// closing one frees a slot.
#[tokio::test]
async fn the_per_principal_cap_refuses_the_33rd_and_frees_on_close() {
    let r = rig("pc-cap", &["api.pub.test"]).await;
    let authority = format!("api.pub.test:{}", r.port);
    let tok = token(&r.keyring, "pc-cap-p", &["pc-cap"]);
    let mut held = Vec::new();
    for i in 0..32 {
        let (head, sock) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", tok.clone())]).await;
        assert_eq!(status(&head), 200, "pipe {i}: {head}");
        held.push(sock);
    }
    let (head, _s) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", tok.clone())]).await;
    assert_eq!(status(&head), 503, "{head}");
    assert!(for_principal("pc-cap-p").iter().any(|l| l.ends_with("decision=denied reason=cap_reached")));
    let other = token(&r.keyring, "pc-cap-q", &["pc-cap"]);
    let (head, _s) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", other)]).await;
    assert_eq!(status(&head), 200, "another principal has its own 32: {head}");
    drop(held.pop());
    let mut freed = false;
    for _ in 0..100 {
        let (head, _s) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", tok.clone())]).await;
        if status(&head) == 200 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(freed, "closing a pipe must free its slot");
}

/// The standard-client proof: reqwest with `Proxy::https("http://k:<token>@broker")` preempts Basic auth on CONNECT and
/// completes a TLS request to a name only the broker resolves.
#[tokio::test]
async fn a_real_reqwest_proxy_client_with_userinfo_works_end_to_end() {
    let r = rig("pc-reqwest", &["api.pub.test"]).await;
    let root = || reqwest::Certificate::from_pem(r.pki.ca_pem.as_bytes()).unwrap();
    let tok = token(&r.keyring, "pc-reqwest-p", &["pc-reqwest"]);
    let proxy = reqwest::Proxy::https(format!("http://kubeclaw:{tok}@{}", r.broker)).unwrap();
    let client = reqwest::Client::builder()
        .proxy(proxy)
        .add_root_certificate(root())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let resp = client.get(format!("https://api.pub.test:{}/via-reqwest", r.port)).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(resp.text().await.unwrap().contains("\"path\":\"/via-reqwest\""));
    assert!(for_principal("pc-reqwest-p").iter().any(|l| l.contains("decision=allowed")));
    // Control: the same client shape with a wrong token is refused at the proxy (reqwest surfaces a connect error).
    let bad = reqwest::Proxy::https(format!("http://kubeclaw:not-a-token@{}", r.broker)).unwrap();
    let bad_client = reqwest::Client::builder()
        .proxy(bad)
        .add_root_certificate(root())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    assert!(bad_client.get(format!("https://api.pub.test:{}/x", r.port)).send().await.is_err());
    assert!(
        lines(|l| l.contains(&format!(" host=api.pub.test:{} ", r.port)) && l.contains("principal=anonymous"))
            .iter()
            .any(|l| l.ends_with("decision=denied reason=invalid_token")),
        "the refusal was the token, not a connect error"
    );
}

/// Review requirement: permits are released after a successful pipe ends. 33 sequential successful round trips for one
/// principal (cap 32) only work if each closed pipe frees its slot.
#[tokio::test]
async fn sequential_successful_pipes_release_their_permit() {
    let r = rig("pc-seq", &["api.pub.test"]).await;
    let authority = format!("api.pub.test:{}", r.port);
    let tok = token(&r.keyring, "pc-seq-p", &["pc-seq"]);
    for i in 0..33 {
        let (head, sock) = connect_raw(r.broker, &authority, &[("x-kubeclaw-token", tok.clone())]).await;
        assert_eq!(status(&head), 200, "sequential pipe {i}: {head}");
        let body = tls_get(sock, &r.pki, "api.pub.test", "/seq").await;
        assert!(body.contains("\"path\":\"/seq\""), "pipe {i}: {body}");
        let want = i + 1;
        wait_for("the close line", || {
            for_principal("pc-seq-p").iter().filter(|l| l.contains(" event=close ")).count() >= want
        })
        .await;
    }
    assert!(
        !for_principal("pc-seq-p").iter().any(|l| l.ends_with("reason=cap_reached")),
        "no pipe was refused: {:#?}",
        for_principal("pc-seq-p")
    );
}

/// Candidate order is catalog order: when two admitting entries both open the address, the first one is the one dialled
/// and audited (kills a reversed candidate iteration, which the H4 test cannot see because only one entry opens there).
#[tokio::test]
async fn the_first_admitting_entry_in_catalog_order_wins() {
    let pki = make_pki();
    let port = spawn_tls_upstream(&pki).await;
    let (broker, keyring) = spawn_broker(
        vec![
            pub_entry("pc-ord-a", &["api.pub.test"], false, port, open_local()),
            pub_entry("pc-ord-b", &["api.pub.test"], false, port, open_local()),
        ],
        dns(&[("api.pub.test", vec![local()])]),
    )
    .await;
    let tok = token(&keyring, "pc-ord-p", &["pc-ord-b", "pc-ord-a"]);
    let (head, sock) = connect_raw(broker, &format!("api.pub.test:{port}"), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert!(tls_get(sock, &pki, "api.pub.test", "/ord").await.contains("\"path\":\"/ord\""));
    let lines = for_principal("pc-ord-p");
    assert!(lines.iter().any(|l| l.contains(" entry=pc-ord-a ") && l.contains("decision=allowed")), "{lines:#?}");
    assert!(!lines.iter().any(|l| l.contains(" entry=pc-ord-b ")), "{lines:#?}");
}
