//! The broker's metrics (docs/specs/2026-11-29-v2-runtime-visibility.md V8): a real broker (`connect::spawn_test_broker`, the
//! production `BrokerService` dispatch) driven over the wire, then the process-global families read through
//! `metrics::render_all()`. The statics are shared by every test in this binary, so each test uses its own entry names and
//! asserts deltas.

use std::net::SocketAddr;
use std::time::Duration;

use kubeclaw_broker::metrics::render_all;
use kubeclaw_broker::{
    CatalogEntry, CredentialId, CredentialPosition, Destination, KeyRing, SecretRef, UpstreamScheme,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("8.8.8.8:80").expect("needs one outbound-routable interface");
    match socket.local_addr().unwrap().ip() {
        std::net::IpAddr::V4(v4) => v4,
        _ => panic!("expected an IPv4 local address"),
    }
}

/// The value of the sample whose series text starts with `series` (name plus labels), 0 when absent.
fn sample(series: &str) -> f64 {
    render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .map_or(0.0, |v| v.trim().parse().unwrap())
}

fn requests(entry: &str, outcome: &str) -> f64 {
    sample(&format!("kubeclaw_broker_requests_total{{entry=\"{entry}\",outcome=\"{outcome}\"}}"))
}

fn rejections(reason: &str) -> f64 {
    sample(&format!("kubeclaw_broker_token_rejections_total{{reason=\"{reason}\"}}"))
}

fn host_entry(id: &str, host: String, port: u16, credential: bool) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host { host, port },
        scheme: UpstreamScheme::Http,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: credential.then(|| SecretRef {
            kind: "Secret".to_string(),
            name: "metrics-it".to_string(),
            key: "token".to_string(),
        }),
    }
}

async fn spawn_upstream() -> u16 {
    let l = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let app = axum::Router::new().fallback(|| async { (axum::http::StatusCode::IM_A_TEAPOT, "teapot") });
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    port
}

async fn spawn(entries: Vec<CatalogEntry>, keyring: &KeyRing) -> SocketAddr {
    let catalog = kubeclaw_broker::Catalog { entries }.into_servable(&[], None).unwrap();
    kubeclaw_broker::connect::spawn_test_broker(catalog, keyring.clone()).await
}

fn client() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn a_proxied_request_counts_once_for_its_entry_whatever_the_upstream_status() {
    let _serial = SERIAL.lock().await;
    let port = spawn_upstream().await;
    let keyring = KeyRing::generate("k1");
    let broker = spawn(vec![host_entry("m-ok", local_non_loopback_ipv4().to_string(), port, false)], &keyring).await;
    let (ok, none_nf) = (requests("m-ok", "ok"), requests("none", "not_found"));
    let r = client().get(format!("http://{broker}/m-ok/x")).send().await.unwrap();
    assert_eq!(r.status(), 418, "the upstream's own status is relayed");
    assert_eq!(requests("m-ok", "ok"), ok + 1.0);
    // An unknown path resolves no entry: the fixed word `none`, never the raw path.
    let r = client().get(format!("http://{broker}/not-in-the-catalog/secret-looking-path")).send().await.unwrap();
    assert_eq!(r.status(), 404);
    assert_eq!(requests("none", "not_found"), none_nf + 1.0);
    let text = render_all();
    assert!(!text.contains("not-in-the-catalog") && !text.contains("secret-looking-path"), "{text}");
    // Health and key endpoints are not proxied requests.
    let before = sample_sum("kubeclaw_broker_requests_total{entry=\"m-ok\"") + sample_sum("kubeclaw_broker_requests_total{entry=\"none\"");
    client().get(format!("http://{broker}/healthz")).send().await.unwrap();
    client().get(format!("http://{broker}/keys")).send().await.unwrap();
    let after = sample_sum("kubeclaw_broker_requests_total{entry=\"m-ok\"") + sample_sum("kubeclaw_broker_requests_total{entry=\"none\"");
    assert_eq!(after, before);
}

#[tokio::test]
async fn rejected_tokens_count_by_reason_and_the_request_by_outcome() {
    let _serial = SERIAL.lock().await;
    let port = spawn_upstream().await;
    let keyring = KeyRing::generate("k1");
    let broker = spawn(vec![host_entry("m-cred", local_non_loopback_ipv4().to_string(), port, true)], &keyring).await;
    let url = format!("http://{broker}/m-cred/x");

    // Signed by another ring: bad signature.
    let forged = KeyRing::generate("k1")
        .mint("w", "user:mallory", &[CredentialId("m-cred".into())], Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped)
        .unwrap();
    let (bad_sig, unauth) = (rejections("bad_signature"), requests("m-cred", "unauthenticated"));
    let r = client().get(&url).header("x-kubeclaw-token", forged).send().await.unwrap();
    assert_eq!(r.status(), 401);
    assert_eq!(rejections("bad_signature"), bad_sig + 1.0);
    assert_eq!(requests("m-cred", "unauthenticated"), unauth + 1.0);

    // Garbage: malformed.
    let malformed = rejections("malformed");
    client().get(&url).header("x-kubeclaw-token", "not-a-jwt").send().await.unwrap();
    assert_eq!(rejections("malformed"), malformed + 1.0);

    // Valid, but for another credential: not_authorized, outcome denied.
    let other = keyring.mint("w", "user:alice", &[CredentialId("elsewhere".into())], Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap();
    let (na, denied) = (rejections("not_authorized"), requests("m-cred", "denied"));
    let r = client().get(&url).header("x-kubeclaw-token", other).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(rejections("not_authorized"), na + 1.0);
    assert_eq!(requests("m-cred", "denied"), denied + 1.0);

    // Expired.
    let expired = keyring.mint("w", "user:alice", &[CredentialId("m-cred".into())], Duration::ZERO, &kubeclaw_broker::ScopeClaim::Unscoped).unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let exp = rejections("expired");
    client().get(&url).header("x-kubeclaw-token", expired).send().await.unwrap();
    assert_eq!(rejections("expired"), exp + 1.0);

    // No token at all is not a rejected token.
    let (all_before, unauth) = (sample_sum("kubeclaw_broker_token_rejections_total{"), requests("m-cred", "unauthenticated"));
    client().get(&url).send().await.unwrap();
    assert_eq!(sample_sum("kubeclaw_broker_token_rejections_total{"), all_before);
    assert_eq!(requests("m-cred", "unauthenticated"), unauth + 1.0);
}

/// Waits until `kubeclaw_broker_tunnels_active` reads `want`. The gauge lowers on the broker's tunnel task, after the client
/// has dropped its socket, so a test that has just closed tunnels sees them leave a moment later; it is process-global, so
/// the next test must not take its baseline until they are gone.
async fn wait_for_active_tunnels(want: f64) {
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while sample("kubeclaw_broker_tunnels_active") != want {
        assert!(std::time::Instant::now() < deadline, "the gauge never settled at {want}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sample_sum(prefix: &str) -> f64 {
    render_all().lines().filter(|l| l.starts_with(prefix)).map(|l| l.rsplit(' ').next().unwrap().parse::<f64>().unwrap()).sum()
}

#[tokio::test]
async fn a_name_resolving_only_to_a_denied_address_counts_one_dns_denial() {
    let _serial = SERIAL.lock().await;
    let keyring = KeyRing::generate("k1");
    // `localhost` resolves to loopback, which the filtering resolver always refuses.
    let broker = spawn(vec![host_entry("m-dns", "localhost".to_string(), 9, false)], &keyring).await;
    let (dns, denied) = (sample("kubeclaw_broker_dns_denied_total"), requests("m-dns", "denied"));
    let r = client().get(format!("http://{broker}/m-dns/x")).send().await.unwrap();
    assert_eq!(r.status(), 403);
    assert_eq!(sample("kubeclaw_broker_dns_denied_total"), dns + 1.0);
    assert_eq!(requests("m-dns", "denied"), denied + 1.0);
}

#[tokio::test]
async fn a_connect_tunnel_raises_then_lowers_the_active_gauge() {
    let _serial = SERIAL.lock().await;
    let echo = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let echo_port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut s, _) = echo.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let keyring = KeyRing::generate("k1");
    let ip = local_non_loopback_ipv4().to_string();
    let entry = CatalogEntry {
        requests: None,
        destination: Destination::Tunnel { tunnel_host: ip.clone(), tunnel_port: echo_port },
        ..host_entry("m-tunnel", ip.clone(), echo_port, false)
    };
    let broker = spawn(vec![entry], &keyring).await;
    let token = keyring
        .mint_tunnel("probe", "channel:x", &[CredentialId("m-tunnel".into())], Duration::from_secs(60))
        .unwrap();

    // Tunnels another test dropped may still be closing: they would lower the gauge under this test's baseline.
    wait_for_active_tunnels(0.0).await;
    let (active, ok) = (sample("kubeclaw_broker_tunnels_active"), requests("m-tunnel", "ok"));
    let mut sock = tokio::net::TcpStream::connect(broker).await.unwrap();
    let authority = format!("{ip}:{echo_port}");
    sock.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nx-kubeclaw-token: {token}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut buf = [0u8; 256];
    let n = sock.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"));
    sock.write_all(b"ping").await.unwrap();
    assert_eq!(sock.read(&mut buf).await.unwrap(), 4);
    assert_eq!(sample("kubeclaw_broker_tunnels_active"), active + 1.0);
    assert_eq!(requests("m-tunnel", "ok"), ok + 1.0);

    drop(sock);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while sample("kubeclaw_broker_tunnels_active") != active {
        assert!(std::time::Instant::now() < deadline, "the gauge never came back down");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // A refused CONNECT (wrong token type) counts the request but never raises the gauge.
    let broker_tok = keyring.mint("probe", "channel:x", &[CredentialId("m-tunnel".into())], Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap();
    let wt = rejections("wrong_type");
    let mut sock = tokio::net::TcpStream::connect(broker).await.unwrap();
    sock.write_all(format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nx-kubeclaw-token: {broker_tok}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let n = sock.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 403"));
    assert_eq!(rejections("wrong_type"), wt + 1.0);
    assert_eq!(sample("kubeclaw_broker_tunnels_active"), active);
}

/// A cap-refused public or tcp CONNECT is counted under the entry that was chosen before the cap check, never `none`.
#[tokio::test]
async fn a_cap_refused_tcp_connect_counts_under_its_chosen_entry() {
    let _serial = SERIAL.lock().await;
    let keyring = KeyRing::generate("k1");
    let ip = local_non_loopback_ipv4();
    let echo = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = echo.local_addr().unwrap().port();
    tokio::spawn(async move {
        // Hold each pipe open until its client closes, then close it too, so the broker's tunnel ends with the test.
        while let Ok((mut s, _)) = echo.accept().await {
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while matches!(s.read(&mut buf).await, Ok(n) if n > 0) {}
            });
        }
    });
    let entry = CatalogEntry {
        requests: None,
        destination: Destination::Tcp {
            tcp: kubeclaw_broker::TcpPolicy {
                hosts: Vec::new(),
                cidrs: vec![format!("{ip}/32").parse().unwrap()],
                ports: vec![port],
            },
        },
        ..host_entry("m-cap", ip.to_string(), port, false)
    };
    // A tcp entry needs a declared cluster range; none of the local addresses is inside it.
    let ranges = ["10.96.0.0/12".parse().unwrap()];
    let catalog = kubeclaw_broker::Catalog { entries: vec![entry] }.into_servable(&ranges, None).unwrap();
    let broker = kubeclaw_broker::connect::spawn_test_broker(catalog, keyring.clone()).await;
    let token = keyring.mint("probe", "channel:x", &[CredentialId("m-cap".into())], Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap();
    let authority = format!("{ip}:{port}");
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nx-kubeclaw-token: {token}\r\n\r\n");
    let mut held = Vec::new();
    let mut buf = [0u8; 256];
    for i in 0..32 {
        let mut sock = tokio::net::TcpStream::connect(broker).await.unwrap();
        sock.write_all(request.as_bytes()).await.unwrap();
        let n = sock.read(&mut buf).await.unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"), "pipe {i}");
        held.push(sock);
    }
    let chosen = sample_sum("kubeclaw_broker_requests_total{entry=\"m-cap\"");
    let none_all = sample_sum("kubeclaw_broker_requests_total{entry=\"none\"");
    let mut sock = tokio::net::TcpStream::connect(broker).await.unwrap();
    sock.write_all(request.as_bytes()).await.unwrap();
    let n = sock.read(&mut buf).await.unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 503"));
    assert_eq!(sample_sum("kubeclaw_broker_requests_total{entry=\"m-cap\""), chosen + 1.0);
    assert_eq!(sample_sum("kubeclaw_broker_requests_total{entry=\"none\""), none_all);
    drop(held);
    wait_for_active_tunnels(0.0).await;
}
