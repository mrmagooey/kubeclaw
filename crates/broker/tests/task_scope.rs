//! Integration: the task target scope and the catalog request rules on the real broker listener
//! (`connect::spawn_test_broker_with`): a scoped token's request is allowed inside the scope and refused outside it with
//! the fixed body, an audit line ending in the scope root, a reported event and a counted refusal; catalog rules refuse on
//! their own layer; a CONNECT needs `connect: true` on a target with rules; a resolver that rebinds is never dialled
//! outside the scope; an entry without a credential stays reachable (the documented limit).
//!
//! The metrics, the log sink and the event reporter are process-global, so every test holds `serial()` and counts a
//! DELTA of the rendered family. Entry ids are unique per test.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use kubeclaw_broker::connect::{spawn_test_broker_with, Resolver, DEFAULT_IDLE_TIMEOUT};
use kubeclaw_broker::egress_report::{self, Event, Outcome, Reporter, Sink};
use kubeclaw_broker::proxy::LOG_LINES;
use kubeclaw_broker::scope::{RequestRules, RuleLimits};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, KeyRing, ScopeClaim,
    SecretRef, TargetScope, TcpPolicy, UpstreamScheme,
};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use uuid::Uuid;

const OUT_BODY: &str = "destination outside the task target scope";
const SCOPE_BODY: &str = "request not allowed by the task target scope";
const CATALOG_BODY: &str = "request not allowed by entry policy";
const NAME: &str = "api.scope.test";
const OTHER: &str = "other.scope.test";

// ---- process-wide set-up ---------------------------------------------------------------------------------------------

async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static SERIAL: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    SERIAL
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

static EVENTS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

struct Recording;

impl Sink for Recording {
    fn send(
        &self,
        batch: Vec<Event>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Outcome> + Send + '_>> {
        Box::pin(async move {
            let mut events = EVENTS.lock().unwrap();
            for e in batch {
                events.push((e.entry, e.reason.to_string()));
            }
            Outcome::Delivered
        })
    }
}

fn init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
        LOG_LINES.get_or_init(|| Mutex::new(Vec::new()));
        let reporter = Reporter::new(256, 64);
        if egress_report::install(reporter.clone()) {
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(reporter.run(Recording, std::future::pending()));
            });
        }
    });
}

fn audit_lines(entry: &str) -> Vec<String> {
    let needle = format!(" entry={entry} ");
    LOG_LINES
        .get()
        .map(|l| l.lock().unwrap().clone())
        .unwrap_or_default()
        .into_iter()
        .filter(|l| l.starts_with("kubeclaw-broker: audit ") && l.contains(&needle))
        .collect()
}

async fn wait_line(entry: &str, needle: &str) -> String {
    for _ in 0..100 {
        if let Some(l) = audit_lines(entry).into_iter().find(|l| l.contains(needle)) {
            return l;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "no audit line of {entry} with {needle:?}: {:#?}",
        audit_lines(entry)
    );
}

async fn wait_event(entry: &str, reason: &str) {
    for _ in 0..100 {
        if EVENTS
            .lock()
            .unwrap()
            .iter()
            .any(|(e, r)| e == entry && r == reason)
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {reason} event for {entry}");
}

/// The count of `kubeclaw_broker_scope_refusals_total{reason,layer}` now.
fn refusals(reason: &str, layer: &str) -> u64 {
    kubeclaw_broker::metrics::render_all()
        .lines()
        .filter(|l| l.starts_with("kubeclaw_broker_scope_refusals_total{"))
        .filter(|l| {
            l.contains(&format!("reason=\"{reason}\"")) && l.contains(&format!("layer=\"{layer}\""))
        })
        .find_map(|l| l.rsplit(' ').next()?.parse().ok())
        .unwrap_or_else(|| panic!("no scope_refusals_total series for {reason}/{layer}"))
}

fn local_ip() -> Ipv4Addr {
    static ADDR: OnceLock<Ipv4Addr> = OnceLock::new();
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

/// Another non-loopback IPv4 address of this host, if it has one.
fn other_local_ip() -> Option<Ipv4Addr> {
    let out = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    let words: Vec<&str> = text.split_whitespace().collect();
    words
        .windows(2)
        .filter(|w| w[0] == "inet")
        .filter_map(|w| w[1].split('/').next()?.parse::<Ipv4Addr>().ok())
        .find(|ip| !ip.is_loopback() && *ip != local_ip())
}

fn local() -> IpAddr {
    IpAddr::V4(local_ip())
}

// ---- fixtures --------------------------------------------------------------------------------------------------------

/// An HTTP upstream counting its hits; replies `up-ok`.
async fn spawn_http() -> (u16, Arc<AtomicUsize>) {
    spawn_http_at("0.0.0.0".parse().unwrap(), 0).await
}

/// `spawn_http` bound to one address and port (0: any).
async fn spawn_http_at(ip: Ipv4Addr, port: u16) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind(SocketAddr::new(ip.into(), port))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            let h = h.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let mut got = 0;
                while !buf[..got].windows(4).any(|w| w == b"\r\n\r\n") {
                    match s.read(&mut buf[got..]).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got += n,
                    }
                }
                h.fetch_add(1, Ordering::SeqCst);
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nup-ok",
                    )
                    .await;
            });
        }
    });
    (port, hits)
}

/// A TCP echo upstream counting accepted connections.
async fn spawn_echo() -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = listener.accept().await {
            h.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                while let Ok(n) = s.read(&mut buf).await {
                    if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    (port, hits)
}

/// A secret file `<tmp>/<name>/token` (the file backend of `spawn_test_broker_with` reads from the temp dir).
fn put_secret(name: &str) {
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("token"), "s3cret-task-scope").unwrap();
}

fn entry(id: &str, destination: Destination) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination,
        scheme: UpstreamScheme::Http,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn host_entry(id: &str, host: &str, port: u16, secret: Option<&str>) -> CatalogEntry {
    let mut e = entry(
        id,
        Destination::Host {
            host: host.to_string(),
            port,
        },
    );
    e.credential_ref = secret.map(|name| SecretRef {
        kind: "Secret".to_string(),
        name: name.to_string(),
        key: "token".to_string(),
    });
    e
}

fn with_rules(mut e: CatalogEntry, rules: Value) -> CatalogEntry {
    e.requests = Some(RequestRules::parse(&rules, &RuleLimits::catalog(), "test entry").unwrap());
    e
}

fn claim(targets: Value) -> ScopeClaim {
    let scope = TargetScope::parse(&json!({ "targets": targets })).unwrap();
    ScopeClaim::Scoped {
        root: Uuid::new_v4(),
        scope: Arc::new(scope),
    }
}

fn root(c: &ScopeClaim) -> String {
    match c {
        ScopeClaim::Scoped { root, .. } => root.to_string(),
        ScopeClaim::Unscoped => panic!("unscoped"),
    }
}

fn target(host: &str, port: u16) -> Value {
    json!({"host": host, "ports": [port]})
}

fn token(kr: &KeyRing, entry: &str, c: &ScopeClaim) -> String {
    kr.mint_job_with_services(
        Uuid::from_u128(1),
        "user:alice",
        &[CredentialId(entry.to_string())],
        "",
        &[],
        Duration::from_secs(60),
        c,
    )
    .unwrap()
}

/// Names resolve through the map; a name's answer can be replaced while the broker runs.
#[derive(Default)]
struct Map(Mutex<HashMap<String, Vec<IpAddr>>>);

impl Map {
    fn set(&self, host: &str, ips: &[IpAddr]) {
        self.0
            .lock()
            .unwrap()
            .insert(host.to_string(), ips.to_vec());
    }
}

#[async_trait::async_trait]
impl Resolver for Map {
    async fn lookup(&self, host: &str, port: u16) -> std::io::Result<Vec<SocketAddr>> {
        match self.0.lock().unwrap().get(host) {
            Some(ips) => Ok(ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect()),
            None => Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "unknown host",
            )),
        }
    }
}

async fn broker(entries: Vec<CatalogEntry>, kr: KeyRing, resolver: Arc<Map>) -> SocketAddr {
    let ranges: Vec<ipnet::Ipv4Net> = vec![
        "203.0.113.0/24".parse().unwrap(),
        "10.96.0.0/12".parse().unwrap(),
    ];
    let catalog = Catalog { entries }.into_servable(&ranges, None).unwrap();
    spawn_test_broker_with(catalog, kr, resolver, DEFAULT_IDLE_TIMEOUT).await
}

struct Resp {
    status: u16,
    body: String,
}

async fn request(addr: SocketAddr, method: &str, target: &str, token: Option<&str>) -> Resp {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let mut req = format!("{method} {target} HTTP/1.1\r\nhost: broker\r\nconnection: close\r\n");
    if let Some(t) = token {
        req.push_str(&format!("x-kubeclaw-token: {t}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut raw)).await;
    let text = String::from_utf8_lossy(&raw).to_string();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|c| c.parse().ok())
        .expect("a status line");
    let body = if head.to_ascii_lowercase().contains("chunked") {
        // One chunk is enough for these short bodies.
        body.split("\r\n").nth(1).unwrap_or("").to_string()
    } else {
        body.to_string()
    };
    Resp { status, body }
}

async fn get(addr: SocketAddr, target: &str, token: &str) -> Resp {
    request(addr, "GET", target, Some(token)).await
}

// ---- tests -----------------------------------------------------------------------------------------------------------

/// Inside the scope a request is served and its line ends with the scope root; outside it the answer is the fixed 403,
/// nothing is dialled, and the line, the event and the counter all say `out_of_scope`.
#[tokio::test(flavor = "multi_thread")]
async fn in_scope_is_allowed_and_out_of_scope_is_refused_everywhere_it_is_recorded() {
    let _serial = serial().await;
    init();
    let (port, hits) = spawn_http().await;
    put_secret("ts-in-out");
    let (id, other) = ("ts-in-scope-a", "ts-in-scope-b");
    let map = Arc::new(Map::default());
    map.set(NAME, &[local()]);
    map.set(OTHER, &[local()]);
    let kr = KeyRing::generate("k1");
    let c = claim(json!([target(NAME, port)]));
    let tok = token(&kr, id, &c);
    let tok_other = token(&kr, other, &c);
    let addr = broker(
        vec![
            host_entry(id, NAME, port, Some("ts-in-out")),
            host_entry(other, OTHER, port, Some("ts-in-out")),
        ],
        kr,
        map,
    )
    .await;

    let ok = get(addr, &format!("/{id}/v1/x?q=1"), &tok).await;
    assert_eq!((ok.status, ok.body.as_str()), (200, "up-ok"));
    let line = wait_line(id, "decision=allowed").await;
    assert!(
        line.ends_with(&format!(
            "decision=allowed reason=- scope_root={}",
            root(&c)
        )),
        "{line}"
    );

    let before = refusals("out_of_scope", "scope");
    let refused = get(addr, &format!("/{other}/v1/x?q=1"), &tok_other).await;
    assert_eq!((refused.status, refused.body.as_str()), (403, OUT_BODY));
    let line = wait_line(other, "reason=out_of_scope").await;
    assert!(
        line.ends_with(&format!(
            "dest={OTHER}:{port} decision=denied reason=out_of_scope scope_root={}",
            root(&c)
        )),
        "{line}"
    );
    wait_event(other, "out_of_scope").await;
    assert_eq!(refusals("out_of_scope", "scope"), before + 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "an out-of-scope destination was dialled"
    );
}

/// Catalog rules refuse on the catalog layer (the unscoped line carries no scope root), the scope's rules on the scope
/// layer; each is counted under its own layer, with the exact `layer= method= rule=` tail.
#[tokio::test(flavor = "multi_thread")]
async fn path_rules_refuse_on_their_own_layer_with_exact_lines_and_counters() {
    let _serial = serial().await;
    init();
    let (port, hits) = spawn_http().await;
    put_secret("ts-rules");
    let (cat, sco) = ("ts-rules-catalog", "ts-rules-scope");
    let map = Arc::new(Map::default());
    map.set(NAME, &[local()]);
    let kr = KeyRing::generate("k1");
    let c = claim(json!([{
        "host": NAME, "ports": [port],
        "requests": {"allow": [{"methods": ["GET"], "path": "/v1/**"}], "deny": [{"methods": ["*"], "path": "/v1/admin/**"}]}
    }]));
    let unscoped = ScopeClaim::Unscoped;
    let (cat_tok, sco_tok) = (token(&kr, cat, &unscoped), token(&kr, sco, &c));
    let catalog_rules = json!({"deny": [{"methods": ["POST"], "path": "/v1/**"}]});
    let addr = broker(
        vec![
            with_rules(host_entry(cat, NAME, port, Some("ts-rules")), catalog_rules),
            host_entry(sco, NAME, port, Some("ts-rules")),
        ],
        kr,
        map,
    )
    .await;

    let (cat_before, sco_before) = (
        refusals("path_not_allowed", "catalog"),
        refusals("path_not_allowed", "scope"),
    );
    assert_eq!(
        get(addr, &format!("/{cat}/v1/items"), &cat_tok)
            .await
            .status,
        200
    );
    let r = request(addr, "POST", &format!("/{cat}/v1/items"), Some(&cat_tok)).await;
    assert_eq!((r.status, r.body.as_str()), (403, CATALOG_BODY));
    let line = wait_line(cat, "reason=path_not_allowed").await;
    assert!(
        line.ends_with(" reason=path_not_allowed layer=catalog method=POST rule=deny:0"),
        "{line}"
    );
    assert!(!line.contains("scope_root"), "{line}");

    assert_eq!(
        get(addr, &format!("/{sco}/v1/items"), &sco_tok)
            .await
            .status,
        200
    );
    let r = get(addr, &format!("/{sco}/v1/admin/x"), &sco_tok).await;
    assert_eq!((r.status, r.body.as_str()), (403, SCOPE_BODY));
    let line = wait_line(sco, "rule=deny:0").await;
    assert!(
        line.ends_with(&format!(
            " reason=path_not_allowed scope_root={} layer=scope method=GET rule=deny:0",
            root(&c)
        )),
        "{line}"
    );
    let r = get(addr, &format!("/{sco}/other"), &sco_tok).await;
    assert_eq!((r.status, r.body.as_str()), (403, SCOPE_BODY));
    wait_line(sco, "rule=allow-miss").await;
    wait_event(sco, "path_not_allowed").await;
    assert_eq!(refusals("path_not_allowed", "catalog"), cat_before + 1);
    assert_eq!(refusals("path_not_allowed", "scope"), sco_before + 2);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "a refused request was dialled"
    );
}

/// A CONNECT has no path: a target with `requests` admits it only when it says `connect: true`.
#[tokio::test(flavor = "multi_thread")]
async fn connect_to_a_target_with_rules_needs_the_connect_flag() {
    let _serial = serial().await;
    init();
    let (port, hits) = spawn_echo().await;
    let id = "ts-connect-tcp";
    let host = "named.tcp.test";
    let map = Arc::new(Map::default());
    map.set(host, &[local()]);
    let kr = KeyRing::generate("k1");
    let rules = json!({"allow": [{"methods": ["GET"], "path": "/**"}]});
    let plain = claim(json!([target(host, port)]));
    let ruled = claim(json!([{"host": host, "ports": [port], "requests": rules.clone()}]));
    let flagged =
        claim(json!([{"host": host, "ports": [port], "requests": rules, "connect": true}]));
    let tokens: Vec<String> = [&plain, &ruled, &flagged]
        .iter()
        .map(|c| token(&kr, id, c))
        .collect();
    let tcp = entry(
        id,
        Destination::Tcp {
            tcp: TcpPolicy {
                hosts: vec![host.to_string()],
                cidrs: vec![format!("{}/32", local_ip()).parse().unwrap()],
                ports: vec![port],
            },
        },
    );
    let addr = broker(vec![tcp], kr, map).await;

    let connect = |tok: String| async move {
        let mut s = TcpStream::connect(addr).await.unwrap();
        let req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\nx-kubeclaw-token: {tok}\r\n\r\n");
        s.write_all(req.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(s.read_u8().await.unwrap());
        }
        let status: u16 = String::from_utf8_lossy(&head)
            .split(' ')
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, s)
    };
    for (what, tok) in [("no rules", &tokens[0]), ("connect flag", &tokens[2])] {
        let (status, mut s) = connect(tok.clone()).await;
        assert_eq!(status, 200, "{what}");
        s.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        s.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello", "{what}");
    }
    let before = refusals("out_of_scope", "scope");
    let (status, mut s) = connect(tokens[1].clone()).await;
    assert_eq!(status, 403, "rules without the flag");
    let mut rest = Vec::new();
    let _ = tokio::time::timeout(Duration::from_millis(300), s.read_to_end(&mut rest)).await;
    assert!(
        rest.is_empty(),
        "a CONNECT refusal has an empty body: {rest:?}"
    );
    assert_eq!(refusals("out_of_scope", "scope"), before + 1);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "a refused CONNECT was dialled"
    );
}

/// The address check runs on what the broker resolved for this request: a name whose answer moves outside the scope's
/// `cidr` between two requests is dialled the first time and never the second, and a mixed answer is filtered to the
/// address inside the scope. A second upstream of the same port on another address of this host counts every request
/// that reaches it: it must stay at zero.
#[tokio::test(flavor = "multi_thread")]
async fn a_rebinding_resolver_is_never_dialled_outside_the_scope() {
    let _serial = serial().await;
    init();
    let other = other_local_ip();
    let (outside_port, outside_hits) = match other {
        Some(ip) => spawn_http_at(ip, 0).await,
        None => (0, Arc::new(AtomicUsize::new(0))),
    };
    let (port, hits) = if other.is_some() {
        spawn_http_at(local_ip(), outside_port).await
    } else {
        eprintln!("no second local address: the outside dial is not observed");
        spawn_http().await
    };
    let outside_ip = other.unwrap_or(Ipv4Addr::new(198, 51, 100, 7));
    let id = "ts-rebind";
    let map = Arc::new(Map::default());
    map.set(NAME, &[local()]);
    let kr = KeyRing::generate("k1");
    let c = claim(json!([{"cidr": format!("{}/32", local_ip()), "ports": [port]}]));
    let tok = token(&kr, id, &c);
    let addr = broker(
        vec![host_entry(id, NAME, port, Some("ts-rebind-secret"))],
        kr,
        map.clone(),
    )
    .await;
    put_secret("ts-rebind-secret");

    assert_eq!(get(addr, &format!("/{id}/x"), &tok).await.status, 200);
    map.set(NAME, &[IpAddr::V4(outside_ip)]);
    let r = get(addr, &format!("/{id}/x"), &tok).await;
    assert_eq!((r.status, r.body.as_str()), (403, OUT_BODY));
    assert_eq!(
        outside_hits.load(Ordering::SeqCst),
        0,
        "the rebound answer was dialled"
    );
    // A mixed answer is filtered to the address inside the scope, so the outside one is not dialled either.
    map.set(NAME, &[IpAddr::V4(outside_ip), local()]);
    assert_eq!(get(addr, &format!("/{id}/x"), &tok).await.status, 200);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        outside_hits.load(Ordering::SeqCst),
        0,
        "the outside address of a mixed answer was dialled"
    );
}

/// The documented limit: an entry that needs no credential needs no token, so a task's scope cannot bind a call to it
/// (the scope binds credentialed calls). A token that is sent anyway is not consulted.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_entry_without_a_credential_is_reachable_whatever_the_scope() {
    let _serial = serial().await;
    init();
    let (port, hits) = spawn_http().await;
    let id = "ts-no-credential";
    let map = Arc::new(Map::default());
    map.set(OTHER, &[local()]);
    let kr = KeyRing::generate("k1");
    let c = claim(json!([target(NAME, port)]));
    let tok = token(&kr, id, &c);
    let addr = broker(vec![host_entry(id, OTHER, port, None)], kr, map).await;

    let before = refusals("out_of_scope", "scope");
    let r = request(addr, "GET", &format!("/{id}/x"), None).await;
    assert_eq!((r.status, r.body.as_str()), (200, "up-ok"));
    let r = get(addr, &format!("/{id}/x"), &tok).await;
    assert_eq!((r.status, r.body.as_str()), (200, "up-ok"));
    assert_eq!(
        refusals("out_of_scope", "scope"),
        before,
        "nothing was refused"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}
