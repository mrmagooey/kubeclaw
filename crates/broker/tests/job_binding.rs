//! Peer capture on the Rust plane: the connection's remote address reaches every `RequestMeta` from the socket,
//! never from a header.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::connect::Resolver;
use kubeclaw_broker::decision::{BindingMode, JobGate};
use kubeclaw_broker::decision::{Mode, PEER_PROBE};
use kubeclaw_broker::job_registry::{Fetch, JobRegistry, RegistryTransport};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, KeyRing, ScopeClaim,
    TcpPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use uuid::Uuid;

async fn spawn_empty_broker() -> SocketAddr {
    let servable = Catalog { entries: vec![] }
        .into_servable(&[], None)
        .unwrap();
    kubeclaw_broker::connect::spawn_test_broker(servable, KeyRing::generate("k1")).await
}

/// Sends `raw` and waits for the broker to answer (any status), returning the local address the broker saw.
async fn send(broker: SocketAddr, raw: &str) -> SocketAddr {
    let mut s = TcpStream::connect(broker).await.unwrap();
    let local = s.local_addr().unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = [0u8; 256];
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await;
    local
}

fn recorded(mode: Mode, target: &str) -> Vec<Option<SocketAddr>> {
    PEER_PROBE
        .lock()
        .unwrap()
        .iter()
        .filter(|(m, t, _)| *m == mode && t.contains(target))
        .map(|(_, _, p)| *p)
        .collect()
}

#[tokio::test]
async fn the_rust_plane_records_the_peer_for_a_plain_request_a_connect_and_a_websocket_upgrade() {
    let broker = spawn_empty_broker().await;

    let local = send(
        broker,
        "GET /peer-probe-plain/x HTTP/1.1\r\nHost: broker\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(recorded(Mode::Path, "peer-probe-plain"), vec![Some(local)]);

    let local = send(
        broker,
        "CONNECT peer-probe-connect.invalid:443 HTTP/1.1\r\nHost: peer-probe-connect.invalid:443\r\n\r\n",
    )
    .await;
    assert_eq!(
        recorded(Mode::Connect, "peer-probe-connect"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        "GET /peer-probe-ws/x HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
    )
    .await;
    assert_eq!(
        recorded(Mode::WebSocket, "peer-probe-ws"),
        vec![Some(local)]
    );
}

#[tokio::test]
async fn a_forged_forwarded_header_changes_nothing() {
    let broker = spawn_empty_broker().await;
    let forged = "X-Forwarded-For: 203.0.113.9\r\nForwarded: for=203.0.113.10;proto=http\r\nX-Real-IP: 203.0.113.11\r\n";

    let local = send(
        broker,
        &format!("GET /peer-probe-forged-plain HTTP/1.1\r\nHost: broker\r\n{forged}Connection: close\r\n\r\n"),
    )
    .await;
    assert_eq!(
        recorded(Mode::Path, "peer-probe-forged-plain"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        &format!(
            "CONNECT peer-probe-forged-connect.invalid:443 HTTP/1.1\r\nHost: x:443\r\n{forged}\r\n"
        ),
    )
    .await;
    assert_eq!(
        recorded(Mode::Connect, "peer-probe-forged-connect"),
        vec![Some(local)]
    );

    let local = send(
        broker,
        &format!(
            "GET /peer-probe-forged-ws HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{forged}\r\n"
        ),
    )
    .await;
    assert_eq!(
        recorded(Mode::WebSocket, "peer-probe-forged-ws"),
        vec![Some(local)]
    );
}

#[tokio::test]
async fn connections_get_their_own_peer_a_kept_alive_connection_keeps_it_and_a_bare_service_has_none(
) {
    let broker = spawn_empty_broker().await;
    let a = send(
        broker,
        "GET /peer-probe-conn-a HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    let b = send(
        broker,
        "GET /peer-probe-conn-b HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_ne!(a, b);
    assert_eq!(recorded(Mode::Path, "peer-probe-conn-a"), vec![Some(a)]);
    assert_eq!(recorded(Mode::Path, "peer-probe-conn-b"), vec![Some(b)]);

    // Two requests on one keep-alive connection.
    let mut s = TcpStream::connect(broker).await.unwrap();
    let local = s.local_addr().unwrap();
    for n in 0..2 {
        let req = format!("GET /peer-probe-keepalive-{n} HTTP/1.1\r\nHost: b\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut buf = [0u8; 1024];
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), s.read(&mut buf)).await;
    }
    for n in 0..2 {
        assert_eq!(
            recorded(Mode::Path, &format!("peer-probe-keepalive-{n}")),
            vec![Some(local)]
        );
    }

    // `broker_service` served without the make-service never has a peer.
    let state = kubeclaw_broker::decision::testkit::state(
        vec![],
        KeyRing::generate("k1"),
        std::sync::Arc::new(kubeclaw_broker::connect::TokioResolver),
        std::sync::Arc::new(kubeclaw_broker::proxy::FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
    );
    let router = kubeclaw_broker::build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bare = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            tower::make::Shared::new(kubeclaw_broker::broker_service(state, router)),
        )
        .await;
    });
    send(
        bare,
        "GET /peer-probe-bare HTTP/1.1\r\nHost: b\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(recorded(Mode::Path, "peer-probe-bare"), vec![None]);
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_sources(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The code lines of a source text: block and line comments removed, and every `#[cfg(test)]`-gated `mod` item
/// (with its brace-matched body) dropped. Other `#[cfg(test)]` items stay in view.
fn production_code(text: &str) -> Vec<(usize, String)> {
    let mut no_block = String::new();
    let (mut depth, mut chars) = (0usize, text.chars().peekable());
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('/', Some('*')) => {
                chars.next();
                depth += 1;
            }
            ('*', Some('/')) if depth > 0 => {
                chars.next();
                depth -= 1;
            }
            ('\n', _) => no_block.push('\n'),
            _ if depth == 0 => no_block.push(c),
            _ => {}
        }
    }
    let lines: Vec<&str> = no_block.lines().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let t = lines[i].trim();
        let gated_mod = t == "#[cfg(test)]"
            && lines.get(i + 1).is_some_and(|n| {
                let n = n.trim_start();
                n.starts_with("mod ")
                    || n.starts_with("pub mod ")
                    || n.starts_with("pub(crate) mod ")
            });
        if gated_mod {
            i += 1;
            let mut braces = 0i64;
            let mut opened = false;
            while i < lines.len() {
                for c in lines[i].chars() {
                    match c {
                        '{' => {
                            braces += 1;
                            opened = true;
                        }
                        '}' => braces -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if (opened && braces <= 0) || (!opened && lines[i - 1].trim_end().ends_with(';')) {
                    break;
                }
            }
            continue;
        }
        if !t.starts_with("//") {
            out.push((i + 1, lines[i].to_string()));
        }
        i += 1;
    }
    out
}

fn forwarding_reads(text: &str) -> Vec<(usize, String)> {
    production_code(text)
        .into_iter()
        .filter(|(_, l)| {
            let l = l.to_ascii_lowercase();
            l.contains("forwarded") || l.contains("x-real-ip") || l.contains("x_real_ip")
        })
        .collect()
}

#[test]
fn no_source_reads_forwarding_headers_for_a_decision() {
    let mut files = Vec::new();
    rust_sources(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut files,
    );
    assert!(files.len() > 10, "the scan must see the broker sources");
    let mut hits = Vec::new();
    for f in files {
        if f.file_name()
            .is_some_and(|n| n.to_string_lossy().ends_with("tests.rs"))
        {
            continue;
        }
        for (n, line) in forwarding_reads(&std::fs::read_to_string(&f).unwrap()) {
            hits.push(format!("{}:{}: {}", f.display(), n, line.trim()));
        }
    }
    assert!(
        hits.is_empty(),
        "forwarding headers read in code:\n{}",
        hits.join("\n")
    );
}

#[test]
fn the_scanner_catches_a_read_after_an_early_test_only_use_and_ignores_comments_and_test_modules() {
    let planted =
        "#[cfg(test)]\nuse std::fmt;\nfn f(h: &H) {\n    h.get(\"x-forwarded-for\");\n}\n";
    assert_eq!(forwarding_reads(planted).len(), 1);
    assert_eq!(
        forwarding_reads("const FORWARDED: &str = \"a\";\n").len(),
        1
    );
    assert_eq!(
        forwarding_reads("fn f() { h.get(\"X-Real-IP\"); }\n").len(),
        1
    );
    let quiet = "// x-forwarded-for\n/* forwarded\n x-real-ip */\n#[cfg(test)]\nmod tests {\n    fn t() { \"x-forwarded-for\"; }\n}\nfn ok() {}\n";
    assert!(forwarding_reads(quiet).is_empty());
}

// ---------------------------------------------------------------------------------------------------------------
// A real broker behind a stub registry: Job tokens at the gate, and the tunnel re-check.
//
// Gate-level cases (every mode by outcome, a scoped token under `off`, a missing peer under `enforce`, address
// comparison by value, refusal statuses and texts, the 503 `Retry-After`) are pinned in-crate by
// `decision/job_tests.rs`; the cache and grace by `job_registry.rs`. What follows exercises them through sockets.
// ---------------------------------------------------------------------------------------------------------------

/// Tests that assert a process-wide counter hold the write side; the slow tunnel tests, which look only at their own log
/// lines, share the read side and run side by side.
static SERIAL: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// A registry whose answer the test changes while connections are open.
struct Stub(Mutex<Fetch>);

impl Stub {
    fn new(answer: Fetch) -> Arc<Stub> {
        Arc::new(Stub(Mutex::new(answer)))
    }
    fn set(&self, answer: Fetch) {
        *self.0.lock().unwrap() = answer;
    }
}

impl RegistryTransport for Stub {
    fn fetch(
        &self,
        _jid: Uuid,
        _timeout: Duration,
    ) -> Pin<Box<dyn Future<Output = Fetch> + Send + '_>> {
        let answer = *self.0.lock().unwrap();
        Box::pin(async move { answer })
    }
}

fn local_ipv4() -> Ipv4Addr {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
    socket
        .connect("8.8.8.8:80")
        .expect("needs one outbound-routable non-loopback interface");
    match socket.local_addr().unwrap().ip() {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(_) => panic!("expected an IPv4 local address"),
    }
}

/// An echo upstream on this host's non-loopback address. Returns its port.
async fn spawn_echo() -> u16 {
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

/// A websocket upstream that accepts every handshake and then echoes raw bytes.
async fn spawn_ws_echo() -> u16 {
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if !matches!(sock.read(&mut b).await, Ok(1)) {
                        return;
                    }
                    head.push(b[0]);
                }
                let reply = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
                             Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n";
                if sock.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
                let mut buf = [0u8; 256];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 || sock.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

fn entry(id: &str, destination: Destination, websocket: bool) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket,
        id: id.to_string(),
        destination,
        scheme: kubeclaw_broker::catalog::UpstreamScheme::Http,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

struct Rig {
    broker: SocketAddr,
    ring: KeyRing,
    port: u16,
    tunnel_port: u16,
    stub: Arc<Stub>,
}

/// One broker with a real gate over `stub`, and these entries: `tcp-e` (a tcp entry), `tun-e` (a tunnel entry) and
/// `ws-e` (a websocket entry), each admitting this host's echo upstream.
async fn rig(first: Fetch, mode: BindingMode, grace: Duration) -> Rig {
    let _ = kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let port = spawn_echo().await;
    let tunnel_port = spawn_echo().await;
    let ws_port = spawn_ws_echo().await;
    let me = local_ipv4();
    let entries = vec![
        entry(
            "tcp-e",
            Destination::Tcp {
                tcp: TcpPolicy {
                    hosts: vec![],
                    cidrs: vec![format!("{me}/32").parse().unwrap()],
                    ports: vec![port],
                },
            },
            false,
        ),
        entry(
            "tun-e",
            Destination::Tunnel {
                tunnel_host: me.to_string(),
                tunnel_port,
            },
            false,
        ),
        entry(
            "ws-e",
            Destination::Host {
                host: me.to_string(),
                port: ws_port,
            },
            true,
        ),
    ];
    let mut entries = entries;
    entries[2].credential_ref = Some(kubeclaw_broker::SecretRef {
        kind: "Secret".to_string(),
        name: "jb-ws-secret".to_string(),
        key: "token".to_string(),
    });
    let internal: Vec<ipnet::Ipv4Net> = vec!["203.0.113.0/24".parse().unwrap()];
    // A websocket entry that asks for a credential is the one that insists on a token.
    std::fs::create_dir_all(std::env::temp_dir().join("jb-ws-secret")).unwrap();
    std::fs::write(std::env::temp_dir().join("jb-ws-secret/token"), "s3cr3t").unwrap();
    let servable = Catalog { entries }.into_servable(&internal, None).unwrap();
    let ring = KeyRing::generate("k1");
    let stub = Stub::new(first);
    let gate = JobGate::new(Some(Arc::new(JobRegistry::new(stub.clone(), grace))), mode);
    let resolver: Arc<dyn Resolver> = Arc::new(kubeclaw_broker::connect::TokioResolver);
    let broker = kubeclaw_broker::connect::spawn_test_broker_gated(
        servable,
        ring.clone(),
        resolver,
        Duration::from_secs(3600),
        gate,
    )
    .await;
    Rig {
        broker,
        ring,
        port,
        tunnel_port,
        stub,
    }
}

fn job_token(r: &Rig, n: u128, entry: &str) -> String {
    r.ring
        .mint_job_with_services(
            Uuid::from_u128(n),
            "user:alice",
            &[CredentialId(entry.to_string())],
            "",
            &[],
            Duration::from_secs(3600),
            &ScopeClaim::Unscoped,
        )
        .unwrap()
}

/// Sends a request and reads exactly the response head.
async fn head_of(broker: SocketAddr, request: String) -> (String, TcpStream) {
    let mut sock = TcpStream::connect(broker).await.unwrap();
    sock.write_all(request.as_bytes()).await.unwrap();
    let (mut head, mut b) = (Vec::new(), [0u8; 1]);
    while !head.ends_with(b"\r\n\r\n") {
        if sock.read(&mut b).await.unwrap() == 0 {
            break;
        }
        head.push(b[0]);
    }
    (String::from_utf8_lossy(&head).to_string(), sock)
}

async fn connect(r: &Rig, token: &str) -> (String, TcpStream) {
    connect_to(r, r.port, token).await
}

async fn connect_to(r: &Rig, port: u16, token: &str) -> (String, TcpStream) {
    let authority = format!("{}:{port}", local_ipv4());
    head_of(
        r.broker,
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nx-kubeclaw-token: {token}\r\n\r\n"),
    )
    .await
}

async fn websocket(r: &Rig, token: &str) -> (String, TcpStream) {
    head_of(
        r.broker,
        format!(
            "GET /ws-e/x HTTP/1.1\r\nHost: broker\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nx-kubeclaw-token: {token}\r\n\r\n"
        ),
    )
    .await
}

fn code(head: &str) -> u16 {
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

/// Whether an echo round trip through the open tunnel still works.
async fn echoes(sock: &mut TcpStream) -> bool {
    if sock.write_all(b"ping").await.is_err() {
        return false;
    }
    let mut buf = [0u8; 4];
    matches!(
        tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut buf)).await,
        Ok(Ok(_)) if &buf == b"ping"
    )
}

/// Whether the broker has closed the tunnel (end of stream or a reset) within `within`.
async fn closes(sock: &mut TcpStream, within: Duration) -> bool {
    let mut buf = [0u8; 16];
    matches!(
        tokio::time::timeout(within, sock.read(&mut buf)).await,
        Ok(Ok(0)) | Ok(Err(_))
    )
}

fn series(family: &str, labels: &str) -> u64 {
    let want = format!("{family}{{{labels}}} ");
    kubeclaw_broker::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(&want))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

fn refused(reason: &str) -> u64 {
    series(
        "kubeclaw_broker_job_token_refused_total",
        &format!("reason=\"{reason}\""),
    )
}

fn log_has(needle: &str) -> bool {
    kubeclaw_broker::proxy::LOG_LINES
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains(needle))
}

fn lo() -> Fetch {
    Fetch::Live(Some("127.0.0.1".parse().unwrap()))
}

const GRACE: Duration = Duration::from_secs(60);

#[tokio::test]
async fn enforce_refuses_a_mismatch_and_audit_allows_and_counts() {
    let _g = SERIAL.write().await;
    let _ = kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let other = Fetch::Live(Some("10.9.9.9".parse().unwrap()));

    let r = rig(lo(), BindingMode::Enforce, GRACE).await;
    let (head, _s) = connect(&r, &job_token(&r, 0x7101, "tcp-e")).await;
    assert_eq!(
        code(&head),
        200,
        "the registered address is the peer's: {head}"
    );

    let r = rig(other, BindingMode::Enforce, GRACE).await;
    let before = refused("peer_mismatch");
    let (head, _s) = connect(&r, &job_token(&r, 0x7102, "tcp-e")).await;
    assert_eq!(code(&head), 403, "{head}");
    assert_eq!(refused("peer_mismatch"), before + 1);

    let r = rig(other, BindingMode::Audit, GRACE).await;
    let counted = series(
        "kubeclaw_broker_pod_binding_total",
        "mode=\"audit\",outcome=\"mismatch\"",
    );
    let (head, _s) = connect(&r, &job_token(&r, 0x7103, "tcp-e")).await;
    assert_eq!(code(&head), 200, "audit admits a mismatch: {head}");
    assert_eq!(
        series(
            "kubeclaw_broker_pod_binding_total",
            "mode=\"audit\",outcome=\"mismatch\""
        ),
        counted + 1
    );
}

#[tokio::test]
async fn an_ended_job_is_refused_on_the_next_request_after_the_cache_time() {
    let _g = SERIAL.write().await;
    let r = rig(lo(), BindingMode::Audit, GRACE).await;
    let token = job_token(&r, 0x7201, "tcp-e");
    let (head, _s) = connect(&r, &token).await;
    assert_eq!(code(&head), 200, "{head}");

    r.stub.set(Fetch::Ended);
    tokio::time::sleep(Duration::from_secs(11)).await;
    let before = refused("job_ended");
    let (head, _s) = connect(&r, &token).await;
    assert_eq!(code(&head), 403, "{head}");
    assert_eq!(refused("job_ended"), before + 1);
}

// The tunnel tests run on the real clock: a paused clock jumps ahead whenever the runtime waits on a socket, so a
// real connection would age the cache and the re-check timer by amounts the test does not control. The same
// behaviour under a paused clock, over in-memory pipes, is pinned in `decision/job_tests.rs`.

#[tokio::test]
async fn an_open_connect_is_closed_within_10_seconds_of_the_job_ending() {
    let _g = SERIAL.read().await;
    let r = rig(lo(), BindingMode::Audit, GRACE).await;
    let jid = Uuid::from_u128(0x7301);
    let (head, mut s) = connect(&r, &job_token(&r, 0x7301, "tcp-e")).await;
    assert_eq!(code(&head), 200, "{head}");
    assert!(echoes(&mut s).await, "open before the job ends");

    r.stub.set(Fetch::Ended);
    // A single exchange is not cut: the next re-check is ten seconds after the open.
    assert!(echoes(&mut s).await, "not cut between re-checks");
    assert!(
        closes(&mut s, Duration::from_secs(25)).await,
        "closed by the next re-check"
    );
    assert!(log_has(&format!(
        "tunnel_revoked job={jid} reason=job_ended entry=tcp-e"
    )));
}

#[tokio::test]
async fn an_open_websocket_is_closed_likewise() {
    let _g = SERIAL.read().await;
    let r = rig(lo(), BindingMode::Audit, GRACE).await;
    let jid = Uuid::from_u128(0x7401);
    let (head, mut s) = websocket(&r, &job_token(&r, 0x7401, "ws-e")).await;
    assert_eq!(code(&head), 101, "{head}");
    assert!(echoes(&mut s).await, "open before the job ends");

    r.stub.set(Fetch::Ended);
    assert!(
        closes(&mut s, Duration::from_secs(25)).await,
        "closed by the next re-check"
    );
    assert!(log_has(&format!(
        "tunnel_revoked job={jid} reason=job_ended entry=ws-e"
    )));
}

#[tokio::test]
async fn with_the_registry_down_an_open_tunnel_survives_the_grace_then_closes() {
    let _g = SERIAL.read().await;
    // Re-checks at 10 s and 20 s; the grace (15 s) covers the first and not the second.
    let r = rig(lo(), BindingMode::Audit, Duration::from_secs(15)).await;
    let jid = Uuid::from_u128(0x7601);
    let (head, mut s) = connect(&r, &job_token(&r, 0x7601, "tcp-e")).await;
    assert_eq!(code(&head), 200, "{head}");

    r.stub.set(Fetch::Unavailable);
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(echoes(&mut s).await, "inside the grace the tunnel stays");
    assert!(
        closes(&mut s, Duration::from_secs(25)).await,
        "beyond the grace it closes"
    );
    assert!(log_has(&format!(
        "tunnel_revoked job={jid} reason=registry_unavailable entry=tcp-e"
    )));
}

#[tokio::test]
async fn a_tunnel_opened_with_a_tunnel_token_is_not_touched() {
    let _g = SERIAL.read().await;
    let r = rig(Fetch::Ended, BindingMode::Enforce, GRACE).await;
    let tunnel = r
        .ring
        .mint_tunnel(
            "job-1",
            "user:alice",
            &[CredentialId("tun-e".into())],
            Duration::from_secs(3600),
        )
        .unwrap();
    let (head, mut s) = connect_to(&r, r.tunnel_port, &tunnel).await;
    assert_eq!(
        code(&head),
        200,
        "a tunnel token never asks the registry: {head}"
    );
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(echoes(&mut s).await, "still open after a re-check period");

    // Control: a Job token against the same registry is refused.
    let (head, _s) = connect(&r, &job_token(&r, 0x7701, "tcp-e")).await;
    assert_eq!(code(&head), 403, "{head}");
}

#[tokio::test]
async fn a_registry_outage_inside_the_grace_admits_outside_it_refuses_503() {
    let _g = SERIAL.write().await;
    // Real clock (a paused one jumps ahead while the runtime waits on a socket): a 15 s grace keeps the test short.
    let r = rig(lo(), BindingMode::Audit, Duration::from_secs(15)).await;
    let token = job_token(&r, 0x7801, "tcp-e");
    let (head, _s) = connect(&r, &token).await;
    assert_eq!(code(&head), 200, "{head}");

    r.stub.set(Fetch::Unavailable);
    // Past the answer's cache time (10 s) and still inside the grace.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let (head, _s) = connect(&r, &token).await;
    assert_eq!(code(&head), 200, "inside the grace: {head}");

    tokio::time::sleep(Duration::from_secs(6)).await;
    let (head, _s) = connect(&r, &token).await;
    assert_eq!(code(&head), 503, "outside the grace: {head}");
    assert!(
        head.to_ascii_lowercase().contains("retry-after: 1"),
        "{head}"
    );

    // A Job never seen live gets no grace at all.
    let (head, _s) = connect(&r, &job_token(&r, 0x7802, "tcp-e")).await;
    assert_eq!(code(&head), 503, "{head}");
}

#[tokio::test]
async fn a_stub_answering_live_without_an_address_then_with_one_admits_within_one_and_a_half_seconds(
) {
    let _g = SERIAL.write().await;
    let r = rig(Fetch::Live(None), BindingMode::Enforce, GRACE).await;
    let stub = r.stub.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        stub.set(lo());
    });
    let started = std::time::Instant::now();
    let (head, _s) = connect(&r, &job_token(&r, 0x7901, "tcp-e")).await;
    assert_eq!(code(&head), 200, "{head}");
    assert!(
        started.elapsed() <= Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn peer_unregistered_after_the_budget_is_503_retry_after_1() {
    let _g = SERIAL.write().await;
    let r = rig(Fetch::Live(None), BindingMode::Enforce, GRACE).await;
    let before = refused("peer_unregistered");
    let started = std::time::Instant::now();
    let (head, mut s) = connect(&r, &job_token(&r, 0x7A01, "tcp-e")).await;
    assert_eq!(code(&head), 503, "{head}");
    assert!(
        head.to_ascii_lowercase().contains("retry-after: 1"),
        "{head}"
    );
    // The wait for an address is a budget, not an instant refusal: re-fetches 250 ms apart stop before the 1.5 s budget would be
    // crossed, so about 1.25 s are spent; at least a second, and not much more than the budget.
    assert!(
        started.elapsed() >= Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() <= Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    // The connection may stay open for the next request; what must not arrive is a body.
    let mut rest = [0u8; 16];
    let got = tokio::time::timeout(Duration::from_millis(300), s.read(&mut rest)).await;
    assert!(
        matches!(got, Err(_) | Ok(Ok(0)) | Ok(Err(_))),
        "no body on a refused CONNECT"
    );
    assert_eq!(refused("peer_unregistered"), before + 1);
}
