//! N3 Task 1: acceptance tests against the REAL pinned Envoy image
//! (`envoyproxy/envoy:distroless-v1.40.2`, docker, `--network host`).
//!
//! They decide the layout and fallbacks the rest of N3 builds on (the
//! `LAYOUT`, `SLOT_CARRIER`, `WS_REFRESH`, `STRIP_MODE` constants of
//! `envoy::testkit`) and pin the exact Envoy behaviour the spec 5.5 rules need.
//! The authz side is a small scripted stub: the decision module is not wired
//! to Envoy yet, these tests exercise Envoy's mechanics only.
//!
//! Every test is `#[ignore]` (run by `scripts/ci.sh conformance-envoy` or
//! `cargo test -p kubeclaw-broker --test envoy_acceptance -- --ignored
//! --test-threads=1`) and FAILS, never skips, without docker or the image.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kubeclaw_broker::envoy::api::envoy::data::accesslog::v3::AccessLogType;
use kubeclaw_broker::envoy::api::envoy::service::auth::v3::CheckRequest;
use kubeclaw_broker::envoy::testkit::{
    deny_response, docker_available, eventually, ok_response, render, reserve_port, AlsRecord,
    CheckHandler, EnvoyContainer, Layout, Mounts, Overrides, Ports, ReservedPort, ScriptedAuthz,
    SlotCarrier, StripMode, ENVOY_YAML, LAYOUT, SLOT_CARRIER, STRIP_MODE, WS_REFRESH,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

// ---------------------------------------------------------------------------
// Upstreams
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct Seen {
    headers: Vec<(String, String)>,
}

impl Seen {
    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn names(&self) -> Vec<&str> {
        self.headers.iter().map(|(k, _)| k.as_str()).collect()
    }
}

struct Upstream {
    port: u16,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Upstream {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn ensure_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Reads one head (up to and including the blank line). `None` on EOF.
async fn read_head<S: AsyncRead + Unpin>(s: &mut S, carry: &mut Vec<u8>) -> Option<Vec<u8>> {
    loop {
        if let Some(i) = carry.windows(4).position(|w| w == b"\r\n\r\n") {
            let head: Vec<u8> = carry.drain(..i + 4).collect();
            return Some(head);
        }
        let mut buf = vec![0u8; 65536];
        let n = s.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        carry.extend_from_slice(&buf[..n]);
    }
}

fn parse_head(head: &[u8]) -> (String, String, Vec<(String, String)>) {
    let text = String::from_utf8_lossy(head).to_string();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default().to_string();
    let mut it = first.splitn(3, ' ');
    let a = it.next().unwrap_or_default().to_string();
    let b = it.next().unwrap_or_default().to_string();
    let headers = lines
        .filter(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    (a, b, headers)
}

/// Serves HTTP/1.1 keep-alive requests; records each; `/stall?ms=N` answers
/// five bytes, pauses N ms, then five more.
async fn serve_http<S: AsyncRead + AsyncWrite + Unpin>(mut s: S, seen: Arc<Mutex<Vec<Seen>>>) {
    let mut carry = Vec::new();
    while let Some(head) = read_head(&mut s, &mut carry).await {
        let (_method, target, headers) = parse_head(&head);
        let cl: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        // Recorded when the HEAD is parsed: an upstream that was reached at all is seen,
        // whether or not the body ever completes.
        seen.lock().unwrap().push(Seen { headers });
        let mut got = carry.len().min(cl);
        carry.drain(..got);
        let mut buf = vec![0u8; 65536];
        while got < cl {
            let want = (cl - got).min(buf.len());
            match s.read(&mut buf[..want]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => got += n,
            }
        }
        if let Some(ms) = target
            .strip_prefix("/stall?ms=")
            .and_then(|v| v.parse::<u64>().ok())
        {
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\n01234",
                )
                .await;
            let _ = s.flush().await;
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = s.write_all(b"56789").await;
            return;
        }
        let body = format!("ok {cl}");
        let resp = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}",
            body.len()
        );
        if s.write_all(resp.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn spawn_http(tls: Option<Arc<rustls::ServerConfig>>, port: Option<u16>) -> Upstream {
    ensure_provider();
    let l = TcpListener::bind(("127.0.0.1", port.unwrap_or(0)))
        .await
        .unwrap();
    let port = l.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
    let seen2 = seen.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((s, _)) = l.accept().await else { return };
            let seen = seen2.clone();
            let tls = tls.clone();
            tokio::spawn(async move {
                match tls {
                    None => serve_http(s, seen).await,
                    Some(cfg) => {
                        if let Ok(t) = tokio_rustls::TlsAcceptor::from(cfg).accept(s).await {
                            serve_http(t, seen).await;
                        }
                    }
                }
            });
        }
    });
    Upstream { port, seen, task }
}

/// A TCP echo server (CONNECT target).
async fn spawn_echo() -> (u16, tokio::task::JoinHandle<()>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, task)
}

/// A WebSocket echo server (axum) behind a counting front: every ACCEPTED
/// connection is recorded as `["<conn>"]` (so "the upstream was never reached"
/// cannot be vacuous), and the handshake's header names follow as one entry.
async fn spawn_ws() -> (
    u16,
    Arc<Mutex<Vec<Vec<String>>>>,
    tokio::task::JoinHandle<()>,
) {
    use axum::extract::ws::{Message, WebSocketUpgrade};
    let back = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let back_port = back.local_addr().unwrap().port();
    let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = front.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen2 = seen.clone();
    let app =
        axum::Router::new().fallback(move |ws: WebSocketUpgrade, h: axum::http::HeaderMap| {
            let seen = seen2.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push(h.keys().map(|k| k.as_str().to_string()).collect());
                ws.on_upgrade(|mut sock| async move {
                    while let Some(Ok(m)) = sock.recv().await {
                        if matches!(m, Message::Text(_) | Message::Binary(_))
                            && sock.send(m).await.is_err()
                        {
                            return;
                        }
                    }
                })
            }
        });
    let seen3 = seen.clone();
    let task = tokio::spawn(async move {
        tokio::spawn(async move {
            let _ = axum::serve(back, app).await;
        });
        loop {
            let Ok((mut c, _)) = front.accept().await else {
                return;
            };
            seen3.lock().unwrap().push(vec!["<conn>".into()]);
            tokio::spawn(async move {
                if let Ok(mut b) = TcpStream::connect(("127.0.0.1", back_port)).await {
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut b).await;
                }
            });
        }
    });
    (port, seen, task)
}

struct Pki {
    ca_pem: String,
    server: Arc<rustls::ServerConfig>,
}

/// A CA and a leaf with the given SANs; the server config serves the leaf.
fn pki(sans: &[&str]) -> Pki {
    ensure_provider();
    use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    // Distinct subjects: rcgen's default DN is identical for CA and leaf.
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "kc-n3 test ca");
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let leaf_key = KeyPair::generate().unwrap();
    let mut leaf_params =
        CertificateParams::new(sans.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap();
    leaf_params
        .distinguished_name
        .push(DnType::CommonName, "kc-n3 test leaf");
    let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
    let cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf.der().clone()],
            rustls::pki_types::PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
        )
        .unwrap();
    Pki {
        ca_pem: ca.pem(),
        server: Arc::new(cfg),
    }
}

// ---------------------------------------------------------------------------
// Raw clients
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

fn req(method: &str, target: &str, headers: &[(&str, &str)], body_len: Option<usize>) -> Vec<u8> {
    let mut s = format!("{method} {target} HTTP/1.1\r\nhost: client.test\r\n");
    for (k, v) in headers {
        s.push_str(&format!("{k}: {v}\r\n"));
    }
    if let Some(n) = body_len {
        s.push_str(&format!("content-length: {n}\r\n"));
    }
    s.push_str("\r\n");
    s.into_bytes()
}

/// Reads one complete response (skipping 100-continue). Content-length, chunked
/// or until EOF.
async fn read_response<S: AsyncRead + Unpin>(s: &mut S) -> std::io::Result<Resp> {
    let mut carry = Vec::new();
    loop {
        let head = read_head(s, &mut carry).await.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response head")
        })?;
        let text = String::from_utf8_lossy(&head).to_string();
        let status: u16 = text
            .split(' ')
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let (_, _, headers) = parse_head(&head);
        if status == 100 {
            continue;
        }
        let cl: Option<usize> = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok());
        let mut body = carry.clone();
        if let Some(n) = cl {
            let mut buf = vec![0u8; 65536];
            while body.len() < n {
                let k = s.read(&mut buf).await?;
                if k == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..k]);
            }
            body.truncate(n);
        } else if status != 101 && status != 204 && status != 304 {
            // No framing: read to EOF (local replies carry content-length; this is a backstop).
            let _ = tokio::time::timeout(Duration::from_secs(2), s.read_to_end(&mut body)).await;
        }
        return Ok(Resp {
            status,
            headers,
            body,
        });
    }
}

/// Sends `payload` and reads one response; the payload goes out on its own
/// task so an early reply (413 before the body is read) is not lost to a reset.
async fn send(port: u16, payload: Vec<u8>, within: Duration) -> std::io::Result<Resp> {
    let s = TcpStream::connect(("127.0.0.1", port)).await?;
    let (mut r, mut w) = s.into_split();
    let writer = tokio::spawn(async move {
        let _ = w.write_all(&payload).await;
        let _ = w.flush().await;
        w
    });
    let out = tokio::time::timeout(within, read_response(&mut r))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "timed out"))?;
    writer.abort();
    out
}

async fn get(port: u16, target: &str, headers: &[(&str, &str)]) -> Resp {
    send(
        port,
        req("GET", target, headers, None),
        Duration::from_secs(15),
    )
    .await
    .expect("response")
}

async fn connect_head(port: u16, token: &str, target: &str) -> (TcpStream, Resp) {
    connect_head_with(port, token, target, &[]).await
}

async fn connect_head_with(
    port: u16,
    token: &str,
    target: &str,
    extra: &[(&str, &str)],
) -> (TcpStream, Resp) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut hs = vec![("x-kubeclaw-token", token)];
    hs.extend_from_slice(extra);
    let head = req("CONNECT", target, &hs, None);
    s.write_all(&head).await.unwrap();
    let mut carry = Vec::new();
    let head = read_head(&mut s, &mut carry)
        .await
        .expect("connect response head");
    let text = String::from_utf8_lossy(&head).to_string();
    let status: u16 = text
        .split(' ')
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let (_, _, headers) = parse_head(&head);
    let mut body = carry;
    if status != 200 {
        let cl: usize = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(0);
        let mut buf = vec![0u8; 4096];
        while body.len() < cl {
            let n = s.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
    }
    (
        s,
        Resp {
            status,
            headers,
            body,
        },
    )
}

async fn ws_handshake(port: u16, token: &str) -> (TcpStream, Resp) {
    ws_handshake_with(port, token, &[]).await
}

async fn ws_handshake_with(port: u16, token: &str, extra: &[(&str, &str)]) -> (TcpStream, Resp) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut hs = vec![
        ("upgrade", "websocket"),
        ("connection", "Upgrade"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
        ("sec-websocket-version", "13"),
        ("x-kubeclaw-token", token),
    ];
    hs.extend_from_slice(extra);
    let head = req("GET", "/ws", &hs, None);
    s.write_all(&head).await.unwrap();
    let mut carry = Vec::new();
    let head = read_head(&mut s, &mut carry)
        .await
        .expect("ws response head");
    let text = String::from_utf8_lossy(&head).to_string();
    let status: u16 = text
        .split(' ')
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let (_, _, headers) = parse_head(&head);
    (
        s,
        Resp {
            status,
            headers,
            body: carry,
        },
    )
}

/// Sends a masked text frame and reads the echo.
async fn ws_echo(s: &mut TcpStream, text: &str) -> String {
    let p = text.as_bytes();
    let mut f = vec![0x81, 0x80 | p.len() as u8, 0, 0, 0, 0];
    f.extend_from_slice(p);
    s.write_all(&f).await.unwrap();
    let mut hdr = [0u8; 2];
    tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut hdr))
        .await
        .unwrap()
        .unwrap();
    let mut payload = vec![0u8; (hdr[1] & 0x7f) as usize];
    s.read_exact(&mut payload).await.unwrap();
    String::from_utf8(payload).unwrap()
}

// ---------------------------------------------------------------------------
// Scripted authz routing
// ---------------------------------------------------------------------------

fn header_values(r: &CheckRequest, name: &str) -> Vec<String> {
    let Some(http) = r
        .attributes
        .as_ref()
        .and_then(|a| a.request.as_ref())
        .and_then(|r| r.http.as_ref())
    else {
        return vec![];
    };
    let mut out = Vec::new();
    if let Some(map) = &http.header_map {
        for h in &map.headers {
            if h.key == name {
                out.push(if h.raw_value.is_empty() {
                    h.value.clone()
                } else {
                    String::from_utf8_lossy(&h.raw_value).to_string()
                });
            }
        }
    }
    if out.is_empty() {
        if let Some(v) = http.headers.get(name) {
            out.push(v.clone());
        }
    }
    out
}

fn method_of(r: &CheckRequest) -> String {
    r.attributes
        .as_ref()
        .and_then(|a| a.request.as_ref())
        .and_then(|r| r.http.as_ref())
        .map(|h| h.method.clone())
        .unwrap_or_default()
}

#[derive(Clone)]
struct Targets {
    plain: u16,
    tls: u16,
    ws: u16,
    echo: u16,
    closed: u16,
    /// A port whose SYNs are dropped (`blackhole`): a dial to it hangs.
    slow: u16,
    slot: Option<String>,
}

fn route(
    t: &Targets,
    token: &str,
    is_connect: bool,
) -> kubeclaw_broker::envoy::api::envoy::service::auth::v3::CheckResponse {
    let (cluster, port, authority): (&str, u16, &str) = match token {
        "plain" => ("plain", t.plain, "plain.test"),
        "plain-public" => ("plain_public", t.plain, "plain.test"),
        "tls-a" => ("tls", t.tls, "a.test"),
        "tls-b" => ("tls", t.tls, "b.test"),
        "tls-c" => ("tls", t.tls, "c.test"),
        "tls-public" => ("tls_public", t.tls, "a.test"),
        "closed" => ("plain", t.closed, "plain.test"),
        "ws" => ("plain", t.ws, "ws.test"),
        "connect" => ("tcp", t.echo, ""),
        "connect-public" => ("tcp_public", t.echo, ""),
        "connect-closed" => ("tcp", t.closed, ""),
        "connect-slow" => ("tcp", t.slow, ""),
        "ws-slow" => ("plain", t.slow, "ws.test"),
        _ => return deny_response(401, &[], "no token"),
    };
    let dst = format!("127.0.0.1:{port}");
    let mut h: Vec<(&str, &str)> = vec![
        ("x-kubeclaw-cluster", cluster),
        ("x-envoy-original-dst-host", &dst),
    ];
    if !is_connect {
        h.push((":authority", authority));
    }
    if let Some(s) = &t.slot {
        h.push(("x-kubeclaw-slot", s));
    }
    ok_response(&h, &["x-kubeclaw-token"])
}

fn token_handler(t: Targets) -> CheckHandler {
    Arc::new(move |r: &CheckRequest| {
        let token = header_values(r, "x-kubeclaw-token")
            .into_iter()
            .next()
            .unwrap_or_default();
        route(&t, &token, method_of(r) == "CONNECT")
    })
}

// ---------------------------------------------------------------------------
// Envoy environment
// ---------------------------------------------------------------------------

struct Env {
    ports: Ports,
    authz: ScriptedAuthz,
    envoy: EnvoyContainer,
    router: Upstream,
}

fn require_docker() {
    docker_available()
        .expect("docker and the pinned envoy image are required (these tests fail, never skip)");
}

async fn wait_listening(envoy: &EnvoyContainer, port: u16) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        assert!(envoy.is_running(), "envoy exited:\n{}", envoy.logs());
        assert!(
            Instant::now() < end,
            "envoy never listened on {port}:\n{}",
            envoy.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn start_envoy(o: &Overrides, roots: String, concurrency: u32) -> EnvoyContainer {
    let mut m = Mounts::new(roots);
    m.concurrency = concurrency;
    EnvoyContainer::start(render(ENVOY_YAML, o), m).expect("docker run")
}

/// Starts everything and waits until `/ready` is 200.
async fn start_env(
    handler: CheckHandler,
    tweak: impl FnOnce(&mut Overrides),
    roots: String,
    concurrency: u32,
) -> Env {
    require_docker();
    let ports = Ports::new();
    let router = spawn_http(None, Some(ports.router)).await;
    let authz = ScriptedAuthz::new(ports.authz, handler);
    let mut o = Overrides::for_ports(&ports);
    tweak(&mut o);
    let envoy = start_envoy(&o, roots, concurrency);
    wait_listening(&envoy, ports.health).await;
    wait_listening(&envoy, ports.http).await;
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(r) = send(
            ports.health,
            req("GET", "/ready", &[], None),
            Duration::from_secs(2),
        )
        .await
        {
            if r.status == 200 {
                break;
            }
        }
        assert!(envoy.is_running(), "envoy exited:\n{}", envoy.logs());
        assert!(Instant::now() < end, "never ready:\n{}", envoy.logs());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Env {
        ports,
        authz,
        envoy,
        router,
    }
}

fn targets(plain: &Upstream, tls: &Upstream, ws: u16, echo: u16) -> Targets {
    Targets {
        plain: plain.port,
        tls: tls.port,
        ws,
        echo,
        closed: closed_port(),
        slow: 0,
        slot: None,
    }
}

/// A loopback port nothing listens on, reserved for the whole test binary so that no other listener can take it.
fn closed_port() -> u16 {
    static CLOSED: std::sync::OnceLock<ReservedPort> = std::sync::OnceLock::new();
    CLOSED.get_or_init(reserve_port).port
}

fn stat(prom: &str, metric: &str, cluster: &str) -> Option<u64> {
    let prefix = format!("{metric}{{envoy_cluster_name=\"{cluster}\"}} ");
    prom.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse().ok())
}

async fn prom(env: &Env) -> String {
    let r = get(env.ports.stats, "/stats/prometheus", &[]).await;
    assert_eq!(r.status, 200);
    r.text()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn r1_one_hcm_serves_paths_connect_and_both_local_replies() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let t = targets(&plain, &tls, 0, echo);
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    assert_eq!(LAYOUT, Layout::SingleHcm);
    let before = env.authz.requests().len();

    // UF through a path route: 502, exact body, text/plain.
    let r = get(env.ports.http, "/x", &[("x-kubeclaw-token", "closed")]).await;
    assert_eq!(r.status, 502, "{}\n{}", r.text(), env.envoy.logs());
    assert_eq!(r.text(), "upstream request failed");
    assert!(
        r.get("content-type")
            .unwrap_or("")
            .starts_with("text/plain"),
        "{:?}",
        r.headers
    );

    // UF on CONNECT: 502 with an EMPTY body.
    let (_s, c) = connect_head(env.ports.connect(), "connect-closed", "closed.test:443").await;
    assert_eq!(c.status, 502, "{:?}", c.headers);
    assert!(
        c.body.is_empty(),
        "CONNECT 502 body must be empty, got {:?}",
        c.text()
    );

    // Control route: reaches the router stub, authz untouched, even with a client cluster header.
    let checks = env.authz.requests().len();
    let r = get(env.ports.http, "/healthz", &[("x-kubeclaw-cluster", "tls")]).await;
    assert_eq!(r.status, 200, "{}", env.envoy.logs());
    assert_eq!(
        env.authz.requests().len(),
        checks,
        "/healthz must not call ext_authz"
    );
    let r = get(
        env.ports.http,
        "/keys",
        &[
            ("x-kubeclaw-cluster", "tls"),
            ("x-envoy-original-dst-host", "127.0.0.1:1"),
        ],
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        env.router.seen().len(),
        2,
        "both control requests reached the router stub"
    );
    assert!(env.authz.requests().len() > before);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn r3_route_selection_and_idle_timeouts_by_class() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let (wsp, _ws, _wt) = spawn_ws().await;
    let t = targets(&plain, &tls, wsp, echo);

    // Which of route and HCM idle governs a CONNECT tunnel: both orders.
    let mut observed = Vec::new();
    for (hcm, route_idle) in [("30s", "3s"), ("3s", "30s")] {
        let env = start_env(
            token_handler(t.clone()),
            |o| {
                o.secs_stream_idle = Some(hcm.into());
                o.secs_idle = Some(route_idle.into());
                o.secs_public_idle = Some("2s".into());
            },
            pki.ca_pem.clone(),
            2,
        )
        .await;
        let (mut s, c) = connect_head(env.ports.connect(), "connect", "e.test:443").await;
        assert_eq!(c.status, 200, "{}", env.envoy.logs());
        let t0 = Instant::now();
        let mut b = [0u8; 8];
        let closed = tokio::time::timeout(Duration::from_secs(7), s.read(&mut b)).await;
        observed.push((hcm, route_idle, closed.ok().map(|_| t0.elapsed())));
        drop(env);
    }
    eprintln!("CONNECT idle governance (hcm, route, closed-after): {observed:?}");
    // route 3 s / HCM 30 s: closes at ~3 s. route 30 s / HCM 3 s: does NOT close at 3 s.
    let a = observed[0].2.expect("route idle 3s must close the tunnel");
    assert!((2..=5).contains(&a.as_secs()), "{a:?}");
    assert!(
        observed[1].2.is_none(),
        "HCM idle must not govern a CONNECT tunnel: {observed:?}"
    );

    let env = start_env(
        token_handler(t.clone()),
        |o| {
            o.secs_idle = Some("3s".into());
            o.secs_public_idle = Some("2s".into());
        },
        pki.ca_pem.clone(),
        2,
    )
    .await;
    // WS idles out after ~3 s of silence.
    let (mut ws, h) = ws_handshake(env.ports.http, "ws").await;
    assert_eq!(h.status, 101, "{}", env.envoy.logs());
    let t0 = Instant::now();
    let mut b = [0u8; 8];
    let r = tokio::time::timeout(Duration::from_secs(7), ws.read(&mut b)).await;
    let ws_closed = t0.elapsed();
    assert!(r.is_ok(), "ws did not idle out");
    assert!((2..=5).contains(&ws_closed.as_secs()), "{ws_closed:?}");
    // The access log closes the session with the stream-idle flag.
    eventually("an SI close entry", Duration::from_secs(10), || {
        env.authz
            .als()
            .into_iter()
            .find(|r| r.flags.iter().any(|f| f == "SI"))
    })
    .await;
    // A plain response that pauses 5 s completes: route idle_timeout 0 beats the HCM default.
    let r = send(
        env.ports.http,
        req(
            "GET",
            "/stall?ms=5000",
            &[("x-kubeclaw-token", "plain")],
            None,
        ),
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, "0123456789"),
        "{}",
        env.envoy.logs()
    );
    // A tls_public response that pauses 4 s is CUT by the 2 s public idle: the head
    // arrives (200) and the body is truncated to the first five bytes.
    // Snapshot first: earlier records (the WS idle-out's SI, authority ws.test) must not count.
    let before_stall = env.authz.als().len();
    let (head, body) = raw_stall(env.ports.http, "tls-public", 4000).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "01234", "public idle must truncate the stalled body");
    eventually(
        "an SI/UT flag for the cut public stream",
        Duration::from_secs(10),
        || {
            env.authz
                .als()
                .into_iter()
                .skip(before_stall)
                .find(|r| r.authority == "a.test" && r.flags.iter().any(|f| f == "SI" || f == "UT"))
        },
    )
    .await;
    // Control: the same stall through the non-public tls class (idle 0) completes.
    let (head, body) = raw_stall(env.ports.http, "tls-a", 4000).await;
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, "0123456789", "the tls class must not be cut");
    // connect_timeout per cluster, read back from the config dump.
    let dump = env.envoy.admin_get("/config_dump").unwrap();
    let v: serde_json::Value = serde_json::from_str(&dump).expect("config dump json");
    let mut timeouts = std::collections::BTreeMap::new();
    for cfg in v["configs"].as_array().unwrap() {
        if let Some(cl) = cfg["static_clusters"].as_array() {
            for c in cl {
                timeouts.insert(
                    c["cluster"]["name"].as_str().unwrap().to_string(),
                    c["cluster"]["connect_timeout"]
                        .as_str()
                        .unwrap_or("")
                        .to_string(),
                );
            }
        }
    }
    eprintln!("connect_timeouts: {timeouts:?}");
    for c in ["plain", "tls", "tcp"] {
        assert_eq!(timeouts[c], "127s", "{c}");
    }
    for c in ["plain_public", "tls_public", "tcp_public"] {
        assert_eq!(timeouts[c], "10s", "{c}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn m1_slot_header_and_request_id_survive_upstream_stripping_in_the_access_log() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let mut t = targets(&plain, &tls, 0, 0);
    t.slot = Some("S1".into());
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    let r = get(
        env.ports.http,
        "/p",
        &[("x-kubeclaw-token", "plain"), ("x-request-id", "R1")],
    )
    .await;
    assert_eq!(r.status, 200, "{}", env.envoy.logs());
    let seen = plain.seen();
    let s = seen.last().unwrap();
    for h in [
        "x-kubeclaw-slot",
        "x-kubeclaw-cluster",
        "x-envoy-original-dst-host",
    ] {
        assert!(s.get(h).is_none(), "upstream saw {h}: {:?}", s.names());
    }
    assert!(
        s.get("x-forwarded-proto").is_none(),
        "envoy-added x-forwarded-proto reached the upstream: {:?}",
        s.names()
    );
    assert_eq!(s.get("x-request-id"), Some("R1"));
    let rec = eventually("the access-log entry", Duration::from_secs(10), || {
        env.authz
            .als()
            .into_iter()
            .find(|r| r.slot.as_deref() == Some("S1"))
    })
    .await;
    assert_eq!(rec.request_id, "R1");
    // Why the fallback exists: the logged request header is EMPTY (the upstream filter's
    // removal reaches the access log), while dynamic metadata carries the slot.
    assert_eq!(
        rec.slot_header, None,
        "the header carrier works: SLOT_CARRIER can be Header"
    );
    // Decided fallback: the slot rides ext_authz dynamic metadata, not a logged header.
    assert_eq!(SLOT_CARRIER, SlotCarrier::DynamicMetadata);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn m2_no_timeout_classes_keep_idle_zero_with_explicit_hcm_stream_idle() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let t = targets(&plain, &tls, 0, 0);
    let env = start_env(
        token_handler(t),
        |o| o.secs_stream_idle = Some("2s".into()),
        pki.ca_pem.clone(),
        2,
    )
    .await;
    // A request body that takes 4 s to arrive.
    let mut s = TcpStream::connect(("127.0.0.1", env.ports.http))
        .await
        .unwrap();
    s.write_all(&req(
        "POST",
        "/b",
        &[("x-kubeclaw-token", "plain")],
        Some(10),
    ))
    .await
    .unwrap();
    s.write_all(b"01234").await.unwrap();
    tokio::time::sleep(Duration::from_secs(4)).await;
    s.write_all(b"56789").await.unwrap();
    let r = tokio::time::timeout(Duration::from_secs(10), read_response(&mut s))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (r.status, r.text()),
        (200, "ok 10".to_string()),
        "{}",
        env.envoy.logs()
    );
    // An upstream that pauses 4 s mid-body.
    let r = send(
        env.ports.http,
        req(
            "GET",
            "/stall?ms=4000",
            &[("x-kubeclaw-token", "plain")],
            None,
        ),
        Duration::from_secs(15),
    )
    .await
    .unwrap();
    assert_eq!(
        (r.status, r.text().as_str()),
        (200, "0123456789"),
        "{}",
        env.envoy.logs()
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn m6_uid_65532_read_only_root_disable_hot_restart_ready_and_live() {
    use std::os::unix::fs::PermissionsExt;
    require_docker();
    let ports = Ports::new();
    // Production admin mode (0600): ports and bind only.
    let o = Overrides::ports_only(&ports);
    let pki = pki(&["a.test"]);
    let envoy = start_envoy(&o, pki.ca_pem.clone(), 2);
    wait_listening(&envoy, ports.health).await;
    assert_eq!(envoy.inspect("{{.Config.User}}"), "65532:65532");
    assert_eq!(envoy.inspect("{{.HostConfig.ReadonlyRootfs}}"), "true");
    assert!(envoy
        .inspect("{{json .Config.Cmd}}")
        .contains("--disable-hot-restart"));
    // Live immediately; not ready while the decision service is down.
    assert_eq!(get(ports.health, "/live", &[]).await.status, 200);
    assert_eq!(get(ports.health, "/ready", &[]).await.status, 503);
    // Ready once the scripted authz (and its grpc health) is up.
    let t = Targets {
        plain: 0,
        tls: 0,
        ws: 0,
        echo: 0,
        closed: 0,
        slow: 0,
        slot: None,
    };
    let mut authz = ScriptedAuthz::new(ports.authz, token_handler(t));
    let t0 = Instant::now();
    loop {
        if get(ports.health, "/ready", &[]).await.status == 200 {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(15),
            "never ready: {:?}\n{}",
            get(ports.health, "/ready", &[]).await,
            envoy.logs()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("503->ready after {:?}", t0.elapsed());
    // 503 again within 3 s of stopping it.
    authz.stop();
    let t0 = Instant::now();
    loop {
        if get(ports.health, "/ready", &[]).await.status == 503 {
            break;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "still ready {:?} after stop",
            t0.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    eprintln!("ready->503 after {:?}", t0.elapsed());
    // Admin pipe mode and stats exposure.
    let mode = std::fs::metadata(envoy.admin_socket())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    assert_eq!(get(ports.stats, "/stats", &[]).await.status, 404);
    let p = get(ports.stats, "/stats/prometheus", &[]).await;
    assert_eq!(p.status, 200);
    assert!(p.text().contains("envoy_cluster_"), "no cluster series");
    assert_eq!(get(ports.stats, "/quitquitquit", &[]).await.status, 404);
    let post = send(
        ports.stats,
        req("POST", "/quitquitquit", &[], Some(0)),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert_eq!(post.status, 404);
    assert!(envoy.is_running());
}

/// GET /stall through `token`, reading until EOF or reset (never failing on a reset):
/// returns the response head and whatever body arrived.
async fn raw_stall(port: u16, token: &str, ms: u64) -> (String, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(&req(
        "GET",
        &format!("/stall?ms={ms}"),
        &[("x-kubeclaw-token", token)],
        None,
    ))
    .await
    .unwrap();
    let mut all = Vec::new();
    let mut buf = vec![0u8; 4096];
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        match tokio::time::timeout(Duration::from_secs(10), s.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => all.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&all).to_string();
    let (h, b) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    (h.to_string(), b.to_string())
}

fn slot_records(authz: &ScriptedAuthz, slot: &str) -> Vec<AlsRecord> {
    authz
        .als()
        .into_iter()
        .filter(|r| r.slot.as_deref() == Some(slot))
        .collect()
}

fn type_name(t: i32) -> &'static str {
    match AccessLogType::try_from(t).unwrap_or(AccessLogType::NotSet) {
        AccessLogType::DownstreamTunnelSuccessfullyEstablished => "established",
        AccessLogType::DownstreamPeriodic => "periodic",
        AccessLogType::DownstreamEnd => "end",
        AccessLogType::DownstreamStart => "start",
        _ => "other",
    }
}

/// Drives a long-lived session for `secs`, then returns the slot's records.
async fn hold_and_collect(authz: &ScriptedAuthz, slot: &str, secs: u64) -> Vec<AlsRecord> {
    tokio::time::sleep(Duration::from_secs(secs)).await;
    slot_records(authz, slot)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn m7_slot_refresh_cadence_for_connect_and_websocket_and_readoption_window() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let (wsp, _ws, _wt) = spawn_ws().await;
    // One slot per session kind, chosen by the token.
    let t = targets(&plain, &tls, wsp, echo);
    let handler: CheckHandler = Arc::new(move |r: &CheckRequest| {
        let token = header_values(r, "x-kubeclaw-token")
            .into_iter()
            .next()
            .unwrap_or_default();
        let mut t = t.clone();
        t.slot = Some(format!("slot-{token}"));
        route(&t, &token, method_of(r) == "CONNECT")
    });
    let env = start_env(handler, |_| {}, pki.ca_pem.clone(), 2).await;

    // CONNECT: established, then periodic every ~2 s with growing bytes.
    let (mut tunnel, c) = connect_head(env.ports.connect(), "connect", "e.test:443").await;
    assert_eq!(c.status, 200);
    // WebSocket.
    let (mut ws, h) = ws_handshake(env.ports.http, "ws").await;
    assert_eq!(h.status, 101);
    for i in 0..7 {
        tunnel
            .write_all(format!("tick{i}").as_bytes())
            .await
            .unwrap();
        if WS_REFRESH {
            assert_eq!(ws_echo(&mut ws, &format!("w{i}")).await, format!("w{i}"));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let conn = hold_and_collect(&env.authz, "slot-connect", 0).await;
    let wsr = hold_and_collect(&env.authz, "slot-ws", 0).await;
    let summary = |v: &[AlsRecord]| {
        v.iter()
            .map(|r| (type_name(r.log_type), r.req_bytes, r.resp_bytes))
            .collect::<Vec<_>>()
    };
    eprintln!("CONNECT records: {:?}", summary(&conn));
    eprintln!("WS records: {:?}", summary(&wsr));
    assert_eq!(
        conn.first().map(|r| type_name(r.log_type)),
        Some("established"),
        "{conn:?}"
    );
    let periodic: Vec<_> = conn
        .iter()
        .filter(|r| type_name(r.log_type) == "periodic")
        .collect();
    assert!(
        (2..=5).contains(&periodic.len()),
        "CONNECT periodic entries over ~7 s: {}",
        periodic.len()
    );
    assert!(periodic
        .windows(2)
        .all(|w| w[0].req_bytes <= w[1].req_bytes && w[0].resp_bytes <= w[1].resp_bytes));
    assert!(
        periodic.last().unwrap().req_bytes > 0,
        "tunnel payload is counted"
    );
    let ws_periodic = wsr
        .iter()
        .filter(|r| type_name(r.log_type) == "periodic")
        .count();
    eprintln!("WS periodic entries: {ws_periodic}");
    assert!(
        ws_periodic >= 2,
        "WebSocket gets no periodic refresh: WS_REFRESH must be false ({wsr:?})"
    );

    // Re-adoption: a decision service restart; the first record carrying the slot arrives again.
    let mut authz = env.authz;
    authz.stop();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let t_restart = Instant::now();
    let authz2 = ScriptedAuthz::new(
        env.ports.authz,
        Arc::new(|_r: &CheckRequest| deny_response(401, &[], "no")),
    );
    tunnel.write_all(b"after").await.unwrap();
    let rec = eventually("a re-adopted slot record", Duration::from_secs(12), || {
        slot_records(&authz2, "slot-connect").into_iter().next()
    })
    .await;
    let readopt = rec.at.duration_since(t_restart);
    eprintln!("re-adoption: first slot record {readopt:?} after the new decision service started (type {})", type_name(rec.log_type));
    assert!(
        readopt <= Duration::from_secs(4),
        "re-adoption took {readopt:?}"
    );

    // Close entry on a clean close.
    drop(tunnel);
    let end = eventually("the close entry", Duration::from_secs(10), || {
        slot_records(&authz2, "slot-connect")
            .into_iter()
            .find(|r| type_name(r.log_type) == "end")
    })
    .await;
    assert!(end.resp_bytes > 0);

    // Killing Envoy breaks the stream; no close entry follows for the WebSocket.
    env.envoy.kill();
    eventually(
        "the access-log stream error",
        Duration::from_secs(10),
        || (authz2.als_stream_errors() > 0).then_some(()),
    )
    .await;
    assert!(
        !slot_records(&authz2, "slot-ws")
            .iter()
            .any(|r| type_name(r.log_type) == "end"),
        "a killed Envoy must not produce a close entry"
    );
    drop(ws);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn r2_3_and_m3_san_per_name_on_a_shared_ip_and_ws_buffer_exemption() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test", "b.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (wsp, _ws, _wt) = spawn_ws().await;
    let mut t = targets(&plain, &tls, wsp, 0);
    t.slot = None;
    // One decision table plus a TLS-class websocket target.
    let tlsport = tls.port;
    let t2 = t.clone();
    let handler: CheckHandler = Arc::new(move |r: &CheckRequest| {
        let token = header_values(r, "x-kubeclaw-token")
            .into_iter()
            .next()
            .unwrap_or_default();
        if token == "ws-tls-public" {
            let dst = format!("127.0.0.1:{tlsport}");
            return ok_response(
                &[
                    ("x-kubeclaw-cluster", "tls_public"),
                    ("x-envoy-original-dst-host", &dst),
                    (":authority", "a.test"),
                ],
                &["x-kubeclaw-token"],
            );
        }
        route(&t2, &token, method_of(r) == "CONNECT")
    });
    // --concurrency 1: connection pools are per worker, so reuse is observable.
    let env = start_env(handler, |_| {}, pki.ca_pem.clone(), 1).await;
    let cx = |p: String| stat(&p, "envoy_cluster_upstream_cx_total", "tls").unwrap_or(0);
    let go = |tok: &'static str| {
        let port = env.ports.http;
        async move { get(port, "/n", &[("x-kubeclaw-token", tok)]).await }
    };
    let base = cx(prom(&env).await);
    assert_eq!(go("tls-a").await.status, 200, "{}", env.envoy.logs());
    let c1 = cx(prom(&env).await);
    assert_eq!(go("tls-a").await.status, 200);
    let c2 = cx(prom(&env).await);
    assert_eq!(
        (c1 - base, c2 - base),
        (1, 1),
        "a.test reuses its connection"
    );
    assert_eq!(go("tls-b").await.status, 200);
    let c3 = cx(prom(&env).await);
    assert_eq!(
        c3 - base,
        2,
        "b.test gets its own pool entry on the shared IP"
    );
    assert_eq!(go("tls-b").await.status, 200);
    assert_eq!(go("tls-a").await.status, 200);
    assert_eq!(cx(prom(&env).await) - base, 2, "both reused");
    let bad = go("tls-c").await;
    assert_eq!(
        (bad.status, bad.text().as_str()),
        (502, "upstream request failed"),
        "name not in the SAN list"
    );
    let seen_a = tls
        .seen()
        .iter()
        .filter(|s| s.get("host") == Some("a.test"))
        .count();
    assert!(seen_a >= 3, "upstream Host follows the rewritten authority");

    // M3: the WS handshake (GET + upgrade + static cluster) is exempt from the buffer: it completes, echoes.
    let (mut ws, h) = ws_handshake(env.ports.http, "ws").await;
    assert_eq!(h.status, 101, "{}", env.envoy.logs());
    assert_eq!(ws_echo(&mut ws, "hi").await, "hi");
    // POST + upgrade with a body over the cap: 413, upstream never reached.
    let hits = _ws.lock().unwrap().len();
    assert!(
        hits >= 2,
        "the WS upstream counter is live (connection + handshake): {hits}"
    );
    let mut payload = req(
        "POST",
        "/ws",
        &[
            ("upgrade", "websocket"),
            ("connection", "Upgrade"),
            ("x-kubeclaw-token", "ws"),
        ],
        Some(8_388_609),
    );
    payload.extend(std::iter::repeat_n(b'a', 8_388_609));
    let r = send(env.ports.http, payload, Duration::from_secs(20))
        .await
        .expect("response");
    assert_eq!(r.status, 413, "{r:?}");
    assert_eq!(r.text(), "request too large");
    assert_eq!(
        _ws.lock().unwrap().len(),
        hits,
        "the WS upstream saw nothing of the oversized POST"
    );
    // A WS handshake toward a *_public cluster is NOT exempt: it does not complete.
    let upstream_before = tls.seen().len();
    let mut s = TcpStream::connect(("127.0.0.1", env.ports.http))
        .await
        .unwrap();
    s.write_all(&req(
        "GET",
        "/ws",
        &[
            ("upgrade", "websocket"),
            ("connection", "Upgrade"),
            ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("sec-websocket-version", "13"),
            ("x-kubeclaw-token", "ws-tls-public"),
        ],
        None,
    ))
    .await
    .unwrap();
    // Held by the buffer filter: no response at all, and the upstream is never dialled.
    let r = tokio::time::timeout(Duration::from_secs(4), read_response(&mut s)).await;
    assert!(r.is_err(), "a public-class WS must be held, got {r:?}");
    assert_eq!(
        tls.seen().len(),
        upstream_before,
        "held by the buffer, upstream untouched"
    );
}

/// Names Envoy would honour or the platform keeps internal; none may reach
/// ext_authz or any upstream from a client.
const CLIENT_INTERNAL: &[(&str, &str)] = &[
    ("x-envoy-foo", "1"),
    ("x-envoy-retry-on", "5xx"),
    ("x-envoy-upstream-rq-timeout-ms", "1"),
    ("x-envoy-original-dst-host", "127.0.0.1:1"),
    ("x-kubeclaw-cluster", "tls"),
    ("x-kubeclaw-slot", "forged"),
];

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn strip_first_removes_every_client_x_envoy_and_internal_header_on_every_route() {
    require_docker();
    assert_eq!(STRIP_MODE, StripMode::Lua);
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let (wsp, ws_seen, _wt) = spawn_ws().await;
    let t = targets(&plain, &tls, wsp, echo);
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    let mut headers: Vec<(&str, &str)> = CLIENT_INTERNAL.to_vec();
    headers.push(("x-kubeclaw-delegation", "d"));
    headers.push(("x-kubeclaw-token", "plain"));
    let r = get(env.ports.http, "/a", &headers).await;
    assert_eq!(r.status, 200, "{}", env.envoy.logs());
    let mut h2 = headers.clone();
    h2.retain(|(k, _)| *k != "x-kubeclaw-token");
    let r = get(env.ports.http, "/healthz", &h2).await;
    assert_eq!(r.status, 200);
    // ext_authz saw none of them; it saw the delegation header.
    let reqs = env.authz.requests();
    let last = reqs.last().unwrap();
    for (k, _) in CLIENT_INTERNAL {
        assert!(header_values(last, k).is_empty(), "authz saw {k}");
    }
    assert_eq!(
        header_values(last, "x-kubeclaw-delegation"),
        vec!["d".to_string()]
    );
    // The upstream and the router stub saw none (the upstream saw the delegation header).
    let sets = [plain.seen(), env.router.seen()];
    for seen in sets {
        let s = seen.last().unwrap();
        for (k, _) in CLIENT_INTERNAL {
            assert!(
                s.get(k).is_none(),
                "{k} reached an upstream: {:?}",
                s.names()
            );
        }
    }
    assert_eq!(
        plain.seen().last().unwrap().get("x-kubeclaw-delegation"),
        Some("d")
    );
    assert_eq!(
        env.router
            .seen()
            .last()
            .unwrap()
            .get("x-kubeclaw-delegation"),
        Some("d")
    );
    // The CONNECT and WebSocket routes strip them too (authz and the WS upstream see none).
    let mut extra = CLIENT_INTERNAL.to_vec();
    extra.push(("x-kubeclaw-delegation", "d"));
    let (_tunnel, c) =
        connect_head_with(env.ports.connect(), "connect", "e.test:443", &extra).await;
    assert_eq!(c.status, 200, "{}", env.envoy.logs());
    let reqs = env.authz.requests();
    let connect_req = reqs
        .iter()
        .rev()
        .find(|r| method_of(r) == "CONNECT")
        .expect("a CONNECT check");
    for (k, _) in CLIENT_INTERNAL {
        assert!(
            header_values(connect_req, k).is_empty(),
            "CONNECT authz saw {k}"
        );
    }
    assert_eq!(
        header_values(connect_req, "x-kubeclaw-delegation"),
        vec!["d".to_string()]
    );
    let (_ws, h) = ws_handshake_with(env.ports.http, "ws", &extra).await;
    assert_eq!(h.status, 101, "{}", env.envoy.logs());
    let reqs = env.authz.requests();
    let ws_req = reqs
        .iter()
        .rev()
        .find(|r| {
            method_of(r) == "GET"
                && header_values(r, "upgrade") == ["websocket".to_string()]
                && header_values(r, "x-kubeclaw-delegation") == ["d".to_string()]
        })
        .expect("the WS check reached authz with the delegation header");
    for (k, _) in CLIENT_INTERNAL {
        assert!(header_values(ws_req, k).is_empty(), "WS authz saw {k}");
    }
    let names = ws_seen
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|e| e.first().map(String::as_str) != Some("<conn>"))
        .cloned()
        .expect("ws handshake reached the upstream");
    for (k, _) in CLIENT_INTERNAL {
        assert!(
            !names.iter().any(|n| n == k),
            "{k} reached the WS upstream: {names:?}"
        );
    }
    assert!(names.iter().any(|n| n == "x-kubeclaw-delegation"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn request_id_is_forwarded_and_never_generated() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let t = targets(&plain, &tls, 0, 0);
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    assert_eq!(
        get(env.ports.http, "/a", &[("x-kubeclaw-token", "plain")])
            .await
            .status,
        200
    );
    assert!(
        plain.seen().last().unwrap().get("x-request-id").is_none(),
        "{:?}",
        plain.seen().last().unwrap().names()
    );
    assert_eq!(
        get(
            env.ports.http,
            "/a",
            &[
                ("x-kubeclaw-token", "plain"),
                ("x-request-id", "client-chosen-7")
            ]
        )
        .await
        .status,
        200
    );
    assert_eq!(
        plain.seen().last().unwrap().get("x-request-id"),
        Some("client-chosen-7")
    );
    // The decision service receives the client's value, not a generated one.
    let last = env.authz.requests().pop().unwrap();
    assert_eq!(
        header_values(&last, "x-request-id"),
        vec!["client-chosen-7".to_string()]
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn probe_h_duplicate_headers_reach_authz_unjoined() {
    require_docker();
    let handler: CheckHandler = Arc::new(|_r: &CheckRequest| deny_response(401, &[], "no"));
    let env = start_env(handler, |_| {}, pki(&["a.test"]).ca_pem, 2).await;
    let payload = b"GET /d HTTP/1.1\r\nhost: h\r\nx-kubeclaw-token: first\r\nx-kubeclaw-token: second\r\nconnection: close, x-foo\r\n\r\n".to_vec();
    let r = send(env.ports.http, payload, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(r.status, 401);
    let reqs = env.authz.requests();
    let got = header_values(reqs.last().unwrap(), "x-kubeclaw-token");
    eprintln!("duplicate x-kubeclaw-token as seen by authz: {got:?}");
    let conn = header_values(reqs.last().unwrap(), "connection");
    eprintln!("connection header as seen by authz: {conn:?}");
    assert_eq!(
        got,
        vec!["first".to_string(), "second".to_string()],
        "encode_raw_headers must keep duplicates apart"
    );
}

fn head_request(total: usize) -> Vec<u8> {
    let base = b"GET /x HTTP/1.1\r\nhost: h\r\nx-kubeclaw-token: plain\r\nx-pad: \r\n\r\n".len();
    assert!(total >= base);
    let mut v = b"GET /x HTTP/1.1\r\nhost: h\r\nx-kubeclaw-token: plain\r\nx-pad: ".to_vec();
    v.extend(std::iter::repeat_n(b'a', total - base));
    v.extend_from_slice(b"\r\n\r\n");
    assert_eq!(v.len(), total);
    v
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn h1_request_head_limit_matches_the_measured_rust_limit() {
    /// conformance/egress/src/contract.rs REQUEST_HEAD_LIMIT_BYTES (total head incl. the blank line).
    const LIMIT: usize = 507_904;
    /// The boundary measured on envoy v1.40.2 for this request shape (3 header lines).
    const MEASURED: usize = 507_808;
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let t = targets(&plain, &tls, 0, 0);
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    let accepts = |n: usize| {
        let port = env.ports.http;
        async move {
            match send(port, head_request(n), Duration::from_secs(10)).await {
                Ok(r) => r.status == 200,
                Err(_) => false,
            }
        }
    };
    assert!(accepts(8 * 1024).await);
    // Bisect to 1-byte resolution like the conformance suite does.
    let (mut lo, mut hi) = (8 * 1024, 1024 * 1024);
    assert!(!accepts(hi).await, "1 MiB accepted");
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if accepts(mid).await {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    eprintln!("envoy accepts a total request head up to {lo} bytes (Rust plane: {LIMIT})");
    // Envoy counts header names and values (pseudo-headers and the headers it adds
    // included), not the wire bytes. With max_request_headers_kb 496 it is STRICTER
    // than the Rust plane by a request-shape-dependent ~100 bytes. 1 KiB granularity
    // means 497 would be looser by ~900 bytes; fail-closed 496 stays (spec 5.5).
    // Recorded as allow-list candidate 5 (Task 10).
    assert_eq!(lo, MEASURED, "envoy's boundary moved (Rust plane: {LIMIT})");
    assert!(lo < LIMIT && LIMIT - lo < 128);
    assert!(!accepts(LIMIT).await);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn expect_100_continue_over_limit_gets_413_without_reaching_the_upstream() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let t = targets(&plain, &tls, 0, 0);
    let env = start_env(token_handler(t), |_| {}, pki.ca_pem.clone(), 2).await;
    let mut s = TcpStream::connect(("127.0.0.1", env.ports.http))
        .await
        .unwrap();
    s.write_all(&req(
        "POST",
        "/big",
        &[("x-kubeclaw-token", "plain"), ("expect", "100-continue")],
        Some(8_388_609),
    ))
    .await
    .unwrap();
    // Either an immediate final 413 (declared length over the cap) or 100 then the body is sent.
    let (mut r, mut w) = s.into_split();
    let writer = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let _ = w.write_all(&vec![b'a'; 8_388_609]).await;
        w
    });
    let resp = tokio::time::timeout(Duration::from_secs(20), read_response(&mut r))
        .await
        .unwrap()
        .unwrap();
    writer.abort();
    assert_eq!(resp.status, 413, "{resp:?}");
    assert_eq!(resp.text(), "request too large");
    assert!(
        plain.seen().is_empty(),
        "the upstream saw {:?}",
        plain.seen().len()
    );
}

/// A loopback listener that never accepts and whose accept queue is full, so a further SYN is dropped and a dial
/// to it hangs (until the listener is dropped: the next SYN retransmit then gets a reset). Returns the listener,
/// its port and the connections that filled the queue.
fn blackhole() -> (std::net::TcpListener, u16, Vec<std::net::TcpStream>) {
    use std::os::fd::FromRawFd;
    // SAFETY: plain socket calls on a descriptor this function owns; ownership moves into the std listener.
    let l = unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM, 0);
        assert!(fd >= 0);
        let mut a: libc::sockaddr_in = std::mem::zeroed();
        a.sin_family = libc::AF_INET as libc::sa_family_t;
        a.sin_addr.s_addr = u32::from_ne_bytes([127, 0, 0, 1]);
        let rc = libc::bind(
            fd,
            std::ptr::addr_of!(a).cast(),
            std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
        );
        assert_eq!(rc, 0);
        assert_eq!(libc::listen(fd, 0), 0);
        std::net::TcpListener::from_raw_fd(fd)
    };
    let port = l.local_addr().unwrap().port();
    let mut filler = Vec::new();
    for _ in 0..6 {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            Ok(c) => filler.push(c),
            Err(_) => break,
        }
    }
    assert!(
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_millis(300)
        )
        .is_err(),
        "the accept queue did not fill"
    );
    (l, port, filler)
}

fn describe(r: &AlsRecord) -> String {
    format!(
        "{} flags={:?} code={} details={:?} first_ds_tx={} up_remote={} first_up_tx={} first_up_rx={} ({:?})",
        type_name(r.log_type),
        r.flags,
        r.code,
        r.code_details,
        r.first_downstream_tx,
        r.upstream_remote,
        r.first_upstream_tx,
        r.first_upstream_rx,
        r.at.elapsed()
    )
}

/// A-I2 probe: which access-log field tells a periodic entry of a stream still dialling from one of an
/// established tunnel? Runs a CONNECT and a WebSocket to a dial that hangs for ~5 s, then fails.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn probe_periodic_entries_before_and_after_establishment() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let (wsp, _ws, _wt) = spawn_ws().await;
    let (hole, hole_port, _fill) = blackhole();
    let mut t = targets(&plain, &tls, wsp, echo);
    t.slow = hole_port;
    let handler: CheckHandler = Arc::new(move |r: &CheckRequest| {
        let token = header_values(r, "x-kubeclaw-token")
            .into_iter()
            .next()
            .unwrap_or_default();
        let mut t = t.clone();
        t.slot = Some(format!("slot-{token}"));
        route(&t, &token, method_of(r) == "CONNECT")
    });
    let env = start_env(handler, |_| {}, pki.ca_pem.clone(), 2).await;
    let port = env.ports.connect();
    let http = env.ports.http;
    let c = tokio::spawn(async move {
        connect_head(port, "connect-slow", "e.test:443")
            .await
            .1
            .status
    });
    let w = tokio::spawn(async move { ws_handshake(http, "ws-slow").await.1.status });
    tokio::time::sleep(Duration::from_secs(5)).await;
    drop(hole);
    let cs = tokio::time::timeout(Duration::from_secs(15), c)
        .await
        .unwrap()
        .unwrap();
    let ws = tokio::time::timeout(Duration::from_secs(15), w)
        .await
        .unwrap()
        .unwrap();
    eprintln!("slow CONNECT answered {cs}, slow WS answered {ws}");
    eventually("both close entries", Duration::from_secs(10), || {
        let n = ["slot-connect-slow", "slot-ws-slow"]
            .iter()
            .filter(|s| {
                slot_records(&env.authz, s)
                    .iter()
                    .any(|r| type_name(r.log_type) == "end")
            })
            .count();
        (n == 2).then_some(())
    })
    .await;
    for slot in ["slot-connect-slow", "slot-ws-slow"] {
        eprintln!("--- {slot} (dial hangs ~5 s then is refused)");
        for r in slot_records(&env.authz, slot) {
            eprintln!("{}", describe(&r));
        }
    }
    // The control: an established tunnel's periodic entries.
    let (mut tunnel, c) = connect_head(env.ports.connect(), "connect", "e.test:443").await;
    assert_eq!(c.status, 200);
    tunnel.write_all(b"x").await.unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (_ws, h) = ws_handshake(env.ports.http, "ws").await;
    assert_eq!(h.status, 101);
    tokio::time::sleep(Duration::from_secs(4)).await;
    for slot in ["slot-connect", "slot-ws"] {
        eprintln!("--- {slot} (established)");
        for r in slot_records(&env.authz, slot) {
            eprintln!("{}", describe(&r));
        }
    }
    // The finding the access-log consumer relies on: a periodic entry is of an established stream exactly when
    // it carries a response code (the 200 of a CONNECT, the 101 of an upgrade). Before, the code is absent.
    for slot in ["slot-connect-slow", "slot-ws-slow"] {
        let per: Vec<_> = slot_records(&env.authz, slot)
            .into_iter()
            .filter(|r| type_name(r.log_type) == "periodic")
            .collect();
        assert!(per.len() >= 2, "{slot}: periodic entries while dialling");
        assert!(
            per.iter().all(|r| r.code == 0 && !r.first_downstream_tx),
            "{slot}: {per:?}"
        );
    }
    let mut est = slot_records(&env.authz, "slot-connect");
    est.extend(slot_records(&env.authz, "slot-ws"));
    let per: Vec<_> = est
        .iter()
        .filter(|r| type_name(r.log_type) == "periodic")
        .collect();
    assert!(per.len() >= 2);
    assert!(
        per.iter().all(|r| r.code == 200 || r.code == 101),
        "{per:?}"
    );
}

// ---------------------------------------------------------------------------
// N4 task 1: listener limits and authz breakers
// ---------------------------------------------------------------------------

/// The value of one admin `/stats` line (`name: value`).
fn admin_stat(stats: &str, name: &str) -> Option<u64> {
    let prefix = format!("{name}: ");
    stats
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse().ok())
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn health_and_stats_listeners_ignore_the_global_connection_limit() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let t = targets(&plain, &tls, 0, echo);
    let env = start_env(
        token_handler(t),
        |o| {
            o.conn_limit = Some(8);
            // The monitor refuses the 9th connection at accept by itself. Its periodic sampling would also start
            // the reject-incoming-connections action, which every listener without a bypass obeys (health and
            // stats included), at a moment the test cannot pin down. Sampling is pushed out of the test's reach.
            o.secs_overload_refresh = Some("3600s".into());
        },
        pki.ca_pem.clone(),
        2,
    )
    .await;
    let mut held = Vec::new();
    for _ in 0..8 {
        held.push(
            TcpStream::connect(("127.0.0.1", env.ports.http))
                .await
                .expect("connect"),
        );
    }
    // Envoy counts a connection only once a worker has accepted it. Until all 8 held connections are counted,
    // a probe is itself one of the first 8 and is served, so wait for the count before probing.
    let end = Instant::now() + Duration::from_secs(30);
    while admin_stat(&env.envoy.exec_stats(), "http.http.downstream_cx_active") != Some(8) {
        assert!(
            Instant::now() < end,
            "envoy never counted the 8 held connections:\n{}",
            env.envoy.exec_stats()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // With 8 counted, the 9th is refused at accept by the connection monitor.
    let refused = send(
        env.ports.http,
        req("GET", "/x", &[("x-kubeclaw-token", "plain")], None),
        Duration::from_secs(10),
    )
    .await;
    assert!(
        refused.is_err(),
        "the 9th connection was served: {refused:?}"
    );
    assert_eq!(get(env.ports.health, "/live", &[]).await.status, 200);
    assert_eq!(
        get(env.ports.stats, "/stats/prometheus", &[]).await.status,
        200
    );
    drop(held);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn authz_cluster_breakers_do_not_open_under_1100_concurrent_clients() {
    require_docker();
    ensure_provider();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let handler = token_handler(targets(&plain, &tls, 0, echo));
    require_docker();
    let ports = Ports::new();
    let router = spawn_http(None, Some(ports.router)).await;
    let authz = ScriptedAuthz::with_delay(ports.authz, handler, Duration::from_secs(1));
    let o = Overrides::for_ports(&ports);
    let envoy = start_envoy(&o, pki.ca_pem.clone(), 2);
    wait_listening(&envoy, ports.health).await;
    wait_listening(&envoy, ports.http).await;
    let end = Instant::now() + Duration::from_secs(30);
    while get(ports.health, "/ready", &[]).await.status != 200 {
        assert!(Instant::now() < end, "never ready:\n{}", envoy.logs());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let mut clients = Vec::new();
    for _ in 0..1100 {
        let port = ports.http;
        clients.push(tokio::spawn(async move {
            send(
                port,
                req("GET", "/x", &[("x-kubeclaw-token", "plain")], None),
                Duration::from_secs(60),
            )
            .await
        }));
    }
    let (mut answered, mut overloaded, mut failed) = (0, 0, 0);
    for c in clients {
        match c.await.unwrap() {
            Ok(r) if r.text().contains("overloaded") => overloaded += 1,
            Ok(_) => answered += 1,
            Err(_) => failed += 1,
        }
    }
    let peak = authz.peak_inflight();
    println!("N4 measured: peak concurrent ext_authz calls = {peak}; answered {answered}, overloaded {overloaded}, connection failures {failed}");
    let stats = envoy.exec_stats();
    assert_eq!(overloaded, 0, "no answer may carry the overloaded body");
    assert!(peak >= 1000, "peak concurrent authz calls {peak}");
    assert_eq!(
        admin_stat(&stats, "cluster.authz.upstream_rq_pending_overflow"),
        Some(0),
        "{stats}"
    );
    assert_eq!(
        admin_stat(&stats, "cluster.authz.circuit_breakers.default.rq_open"),
        Some(0),
        "{stats}"
    );
    drop(router);
}

/// I1 (N4 final review), measured on envoyproxy/envoy:distroless-v1.40.2: while `stop_accepting_requests` is active (a 1-byte
/// heap budget makes it active from the first refresh) EVERY HCM sheds, the health and stats listeners included: `/live`, `/ready`
/// and `/stats/prometheus` all answer 503 `envoy overloaded`. An httpGet liveness probe on 9007 would therefore restart Envoy under
/// memory pressure, so the component and the chart probe liveness with a TCP connect to 9007 instead (a connect is not shed:
/// the listener ignores the global connection limit). Readiness stays an httpGet on `/ready`: unready under overload is right.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "docker; run by scripts/ci.sh conformance-envoy"]
async fn health_listener_sheds_http_but_accepts_tcp_while_stop_accepting_requests_is_active() {
    require_docker();
    let plain = spawn_http(None, None).await;
    let pki = pki(&["a.test"]);
    let tls = spawn_http(Some(pki.server.clone()), None).await;
    let (echo, _e) = spawn_echo().await;
    let ports = Ports::new();
    let router = spawn_http(None, Some(ports.router)).await;
    let _authz = ScriptedAuthz::new(ports.authz, token_handler(targets(&plain, &tls, 0, echo)));
    let mut o = Overrides::for_ports(&ports);
    o.bytes_heap = Some(1);
    let envoy = start_envoy(&o, pki.ca_pem.clone(), 2);
    wait_listening(&envoy, ports.health).await;
    wait_listening(&envoy, ports.http).await;
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let r = get(ports.http, "/x", &[("x-kubeclaw-token", "plain")]).await;
        if r.status == 503 && r.text() == "overloaded" {
            break;
        }
        assert!(Instant::now() < end, "never shed: {r:?}\n{}", envoy.logs());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for _ in 0..5 {
        let live = get(ports.health, "/live", &[]).await;
        let ready = get(ports.health, "/ready", &[]).await;
        let stats = get(ports.stats, "/stats/prometheus", &[]).await;
        println!(
            "I1 measured: /live {} {:?}, /ready {} {:?}, /stats {}",
            live.status,
            live.text(),
            ready.status,
            ready.text(),
            stats.status
        );
        assert_eq!(
            live.status, 503,
            "/live is shed too (why liveness is a TCP probe)"
        );
        assert_eq!(ready.status, 503, "/ready reflects the overload");
        assert_eq!(stats.status, 503, "the stats listener is shed too");
        assert!(
            TcpStream::connect(("127.0.0.1", ports.health))
                .await
                .is_ok(),
            "a TCP connect to 9007 must still be accepted (the TCP liveness probe)"
        );
    }
    drop(router);
}
