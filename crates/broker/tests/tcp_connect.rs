//! Integration: tcp CONNECT (docs/specs/2026-10-26-v2-tcp-entries.md section 7). A raw TCP upstream that speaks first
//! (a banner), the real `broker_service` dispatch, raw CONNECT sockets. Every negative has a positive control that
//! differs only in the property under test.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use kubeclaw_broker::connect::{Resolver, TunnelConcurrency};
use kubeclaw_broker::dynamic::{private_shared_space, HostMapResolver};
use kubeclaw_broker::proxy::{AppState, LOG_LINES};
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, FileSecretStore, KeyRing, PublicPolicy,
    TcpPolicy,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const BANNER: &[u8] = b"220 tcp-test ready\r\n";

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
        socket
            .connect("8.8.8.8:80")
            .expect("needs one outbound-routable non-loopback interface");
        match socket.local_addr().unwrap().ip() {
            IpAddr::V4(v4) => v4,
            IpAddr::V6(_) => panic!("expected an IPv4 local address"),
        }
    })
}

fn local() -> IpAddr {
    IpAddr::V4(local_non_loopback_ipv4())
}

/// `["<this host>/32"]`: the entry's cidrs that let it dial the test upstream (public or private space alike).
fn local_cidrs() -> Vec<ipnet::Ipv4Net> {
    vec![format!("{}/32", local_non_loopback_ipv4()).parse().unwrap()]
}

/// A plain TCP upstream that writes `BANNER` as soon as a client connects, then reads until the peer closes. Returns
/// its port.
async fn spawn_banner_upstream() -> u16 {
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
                let _ = sock.write_all(BANNER).await;
                let mut sink = [0u8; 1024];
                while matches!(sock.read(&mut sink).await, Ok(n) if n > 0) {}
            });
        }
    });
    port
}

/// As `spawn_banner_upstream`, but it echoes every byte it receives, so a test can tell the server saw its data.
async fn spawn_echo_banner_upstream() -> u16 {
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
                let _ = sock.write_all(BANNER).await;
                let mut buf = [0u8; 1024];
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

fn tcp_entry(id: &str, hosts: &[&str], cidrs: Vec<ipnet::Ipv4Net>, ports: &[u16]) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Tcp {
            tcp: TcpPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                cidrs,
                ports: ports.to_vec(),
            },
        },
        scheme: Default::default(),
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
    }
}

fn pub_entry(id: &str, hosts: &[&str], ports: &[u16], allow: Vec<ipnet::Ipv4Net>) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Public {
            public: PublicPolicy {
                hosts: hosts.iter().map(|h| h.to_string()).collect(),
                any_public: false,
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

fn tunnel_entry(id: &str, host: &str, port: u16) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Tunnel {
            tunnel_host: host.to_string(),
            tunnel_port: port,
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

async fn spawn_broker(entries: Vec<CatalogEntry>, resolver: Arc<dyn Resolver>) -> (SocketAddr, KeyRing) {
    let (addr, keyring, _budget) = spawn_broker_with_budget(entries, resolver).await;
    (addr, keyring)
}

/// As `spawn_broker`, also returning the body budget the router reserves from.
async fn spawn_broker_with_budget(
    entries: Vec<CatalogEntry>,
    resolver: Arc<dyn Resolver>,
) -> (SocketAddr, KeyRing, kubeclaw_broker::body_budget::BodyBudget) {
    spawn_broker_with_limits(entries, resolver, kubeclaw_broker::Limits::default()).await
}

/// As `spawn_broker_with_budget`, serving through the accept loop under the given limits.
async fn spawn_broker_with_limits(
    entries: Vec<CatalogEntry>,
    resolver: Arc<dyn Resolver>,
    limits: kubeclaw_broker::Limits,
) -> (SocketAddr, KeyRing, kubeclaw_broker::body_budget::BodyBudget) {
    ensure_crypto_provider();
    init_log_sink();
    let internal: Vec<ipnet::Ipv4Net> = vec!["203.0.113.0/24".parse().unwrap(), "10.96.0.0/12".parse().unwrap()];
    let catalog = Catalog { entries }.into_servable(&internal, None).unwrap();
    let keyring = KeyRing::generate("k1");
    let state = Arc::new(AppState {
        catalog,
        keyring: keyring.clone(),
        secrets: Arc::new(FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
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
    let budget = kubeclaw_broker::body_budget::BodyBudget::new(&limits);
    let router = kubeclaw_broker::proxy::build_router_with_budget(state.clone(), &limits, budget.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (_trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        kubeclaw_broker::serve::run(listener, state, router, Arc::new(limits), shutdown)
            .await
            .unwrap();
    });
    (addr, keyring, budget)
}

fn token(keyring: &KeyRing, who: &str, creds: &[&str]) -> String {
    let creds: Vec<CredentialId> = creds.iter().map(|c| CredentialId(c.to_string())).collect();
    keyring.mint("job-1", who, &creds, Duration::from_secs(60), &kubeclaw_broker::ScopeClaim::Unscoped).unwrap()
}

fn basic(token: &str) -> String {
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("any-user:{token}"))
    )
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
    head.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .expect("a status line")
}

/// Reads exactly `BANNER.len()` bytes through the tunnel, bounded.
async fn read_banner(sock: &mut TcpStream) -> Vec<u8> {
    let mut buf = vec![0u8; BANNER.len()];
    tokio::time::timeout(Duration::from_secs(5), sock.read_exact(&mut buf))
        .await
        .expect("the banner arrived in time")
        .expect("the banner read");
    buf
}

fn lines_for(principal: &str) -> Vec<String> {
    LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.starts_with("kubeclaw-broker: tunnel_audit ") && l.contains(&format!(" principal={principal} ")))
        .cloned()
        .collect()
}

async fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ok() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// One banner upstream and one entry `id` admitting it by literal and by the name `db.tcp.test` (which resolves to
/// this host).
async fn rig(id: &str) -> (u16, SocketAddr, KeyRing) {
    let port = spawn_banner_upstream().await;
    let (broker, keyring) = spawn_broker(
        vec![tcp_entry(id, &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
    )
    .await;
    (port, broker, keyring)
}

/// Spec 7: the banner arrives through the pipe by IP literal; open and close audit lines carry `kind=tcp`.
#[tokio::test]
async fn a_banner_speaking_upstream_is_reached_by_ip_literal_with_tcp_open_and_close_audit() {
    let (port, broker, keyring) = rig("tc-lit").await;
    let tok = token(&keyring, "tc-lit-p", &["tc-lit"]);
    let authority = format!("{}:{port}", local());
    let (head, mut sock) = connect_raw(broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(
        read_banner(&mut sock).await,
        BANNER,
        "the server's first bytes came through the pipe"
    );
    let want_open = format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=tcp principal=tc-lit-p workload=job-1 entry=tc-lit host={authority} dest={authority} decision=allowed reason=-"
    );
    assert!(
        lines_for("tc-lit-p").contains(&want_open),
        "{:#?}",
        lines_for("tc-lit-p")
    );
    sock.write_all(b"HELO x\r\n").await.unwrap(); // bytes also flow client -> upstream
    drop(sock);
    wait_for("the close line", || {
        lines_for("tc-lit-p").iter().any(|l| {
            l.contains(" event=close kind=tcp ")
                && l.contains(&format!(" entry=tc-lit host={authority} dest={authority} "))
                && l.contains(" bytes_sent=")
                && l.contains(" bytes_received=")
                && l.ends_with(" decision=closed reason=-")
        })
    })
    .await;
    let close = lines_for("tc-lit-p")
        .into_iter()
        .find(|l| l.contains(" event=close "))
        .unwrap();
    assert!(!close.contains("bytes_received=0 "), "the banner moved bytes: {close}");
}

#[tokio::test]
async fn the_same_upstream_is_reached_by_name_through_a_hosts_pattern() {
    let (port, broker, keyring) = rig("tc-name").await;
    let tok = token(&keyring, "tc-name-p", &["tc-name"]);
    let authority = format!("db.tcp.test:{port}");
    let (head, mut sock) = connect_raw(broker, &authority, &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut sock).await, BANNER);
    let want = format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=tcp principal=tc-name-p workload=job-1 entry=tc-name host={authority} dest={}:{port} decision=allowed reason=-",
        local_non_loopback_ipv4()
    );
    assert!(lines_for("tc-name-p").contains(&want), "{:#?}", lines_for("tc-name-p"));
}

/// Review Focus 4: refusals are 403 with the right kind; each differs from the 200 control in exactly one property.
#[tokio::test]
async fn ports_and_literals_outside_the_entry_are_refused_with_the_right_kind() {
    let (port, broker, keyring) = rig("tc-403").await;
    let good = token(&keyring, "tc-403-p", &["tc-403"]);
    let (head, _s) = connect_raw(
        broker,
        &format!("{}:{port}", local()),
        &[("x-kubeclaw-token", good.clone())],
    )
    .await;
    assert_eq!(status(&head), 200, "control: {head}");
    let other_port = port.wrapping_add(1).max(1);
    // (label, authority, kind, reason)
    for (label, authority, kind, reason) in [
        (
            "literal, port not listed",
            format!("{}:{other_port}", local()),
            "tcp",
            "not_admitted",
        ),
        (
            "literal outside cidrs",
            format!("192.0.2.7:{port}"),
            "tcp",
            "not_admitted",
        ),
        ("loopback literal", format!("127.0.0.1:{port}"), "tcp", "not_admitted"),
        (
            "name, port not listed",
            format!("db.tcp.test:{other_port}"),
            "public",
            "not_admitted",
        ),
        (
            "name outside hosts",
            format!("other.tcp.test:{port}"),
            "public",
            "not_admitted",
        ),
    ] {
        let (head, _s) = connect_raw(broker, &authority, &[("x-kubeclaw-token", good.clone())]).await;
        assert_eq!(status(&head), 403, "{label}: {head}");
        let lines = lines_for("tc-403-p");
        assert!(
            lines.iter().any(|l| l.contains(&format!(
                " kind={kind} principal=tc-403-p workload=job-1 entry=unknown host={authority} dest=- "
            )) && l.ends_with(&format!("decision=denied reason={reason}"))),
            "{label}: {lines:#?}"
        );
    }
}

/// Review Focus 3 (T4): a name resolving to private space OUTSIDE cidrs is refused; the control resolves into cidrs.
#[tokio::test]
async fn a_name_resolving_to_private_space_outside_cidrs_is_refused_with_a_positive_control() {
    let port = spawn_banner_upstream().await;
    let (broker, keyring) = spawn_broker(
        vec![tcp_entry(
            "tc-priv",
            &["in.tcp.test", "out.tcp.test"],
            local_cidrs(),
            &[port],
        )],
        dns(&[
            ("in.tcp.test", vec![local()]),
            ("out.tcp.test", vec!["192.168.250.9".parse().unwrap()]),
        ]),
    )
    .await;
    let tok = token(&keyring, "tc-priv-p", &["tc-priv"]);
    let (head, mut sock) = connect_raw(
        broker,
        &format!("in.tcp.test:{port}"),
        &[("x-kubeclaw-token", tok.clone())],
    )
    .await;
    assert_eq!(status(&head), 200, "control (inside cidrs): {head}");
    assert_eq!(read_banner(&mut sock).await, BANNER);
    let (head, _s) = connect_raw(broker, &format!("out.tcp.test:{port}"), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(lines_for("tc-priv-p").iter().any(|l| {
        l.contains(&format!(
            " kind=tcp principal=tc-priv-p workload=job-1 entry=unknown host=out.tcp.test:{port} dest=- "
        )) && l.ends_with("decision=denied reason=deny_list")
    }));
}

#[tokio::test]
async fn credential_failures_use_the_tcp_kind_for_a_literal_authority_only() {
    let (port, broker, keyring) = rig("tc-cred").await;
    let lit = format!("{}:{port}", local());
    let name = format!("db.tcp.test:{port}");
    // No credential: 407 for both, kind by authority.
    for (authority, kind) in [(&lit, "tcp"), (&name, "public")] {
        let (head, _s) = connect_raw(broker, authority, &[]).await;
        assert_eq!(status(&head), 407, "{head}");
        assert!(
            head.to_ascii_lowercase()
                .contains("proxy-authenticate: basic realm=\"kubeclaw\""),
            "{head}"
        );
        assert!(LOG_LINES.get().unwrap().lock().unwrap().iter().any(|l| {
            l.contains(&format!(
                " kind={kind} principal=anonymous workload=- entry=unknown host={authority} dest=- "
            )) && l.ends_with("decision=denied reason=no_credential")
        }));
    }
    // Garbage token: 403 invalid_token, kind=tcp for the literal.
    let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", "not.a.jwt".to_string())]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(LOG_LINES.get().unwrap().lock().unwrap().iter().any(|l| {
        l.contains(&format!(
            " kind=tcp principal=anonymous workload=- entry=unknown host={lit} dest=- "
        )) && l.ends_with("reason=invalid_token")
    }));
    // A token that does not name the entry: 403 not_admitted. Control: the same authority with the right token opens.
    let other = token(&keyring, "tc-cred-other", &["some-other-entry"]);
    let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", other)]).await;
    assert_eq!(status(&head), 403, "{head}");
    assert!(lines_for("tc-cred-other")
        .iter()
        .any(|l| l.contains(" kind=tcp ") && l.ends_with("reason=not_admitted")));
    let good = token(&keyring, "tc-cred-p", &["tc-cred"]);
    let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", good)]).await;
    assert_eq!(status(&head), 200, "control: {head}");
    // Ruling (plan ruling 14): a tunnel-typ token on a non-Tunnel authority keeps item 2's merged behaviour (S4): 404
    // with the old Tunnel-style denial line, not a tcp refusal. The spec's "wrong-typ -> 403" row applies to the other
    // non-broker token types.
    let tunnel = keyring
        .mint_tunnel(
            "w",
            "channel:x",
            &[CredentialId("tc-cred".into())],
            Duration::from_secs(60),
        )
        .unwrap();
    let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", tunnel)]).await;
    assert_eq!(status(&head), 404, "{head}");
}

/// Review Focus 2: non-strict numeric spellings are never literals; all are 403 bad_host (kind=public) before any dial.
#[tokio::test]
async fn non_strict_numeric_hosts_are_refused_before_any_dial() {
    let (port, broker, keyring) = rig("tc-num").await;
    let tok = token(&keyring, "tc-num-p", &["tc-num"]);
    for bad in [
        "127.1",
        "0x7f.0.0.1",
        "010.0.0.1",
        "2130706433",
        "1.2.3.4.5",
        "localhost",
    ] {
        let authority = format!("{bad}:{port}");
        let (head, _s) = connect_raw(broker, &authority, &[("x-kubeclaw-token", tok.clone())]).await;
        assert_eq!(status(&head), 403, "{bad}: {head}");
        assert!(
            lines_for("tc-num-p").iter().any(|l| l.contains(&format!(
                " kind=public principal=tc-num-p workload=job-1 entry=unknown host={authority} dest=- "
            )) && l.ends_with("decision=denied reason=not_admitted")),
            "{bad}: {:#?}",
            lines_for("tc-num-p")
        );
    }
    // Control: the strict literal of this host is admitted by the same token.
    let (head, _s) = connect_raw(broker, &format!("{}:{port}", local()), &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 200, "control: {head}");
    // A deny-listed address can never be configured: validation refuses a cidr over loopback.
    let bad_catalog = Catalog {
        entries: vec![tcp_entry("tc-lo", &[], vec!["127.0.0.0/8".parse().unwrap()], &[port])],
    };
    assert!(bad_catalog
        .into_servable(&["10.96.0.0/12".parse().unwrap()], None)
        .is_err());
}

/// Review Focus 2 (S1): `normalize_authority` strips exactly one trailing dot, so `<literal>.:<port>` reaches
/// `public_connect` as the bare literal and is admitted exactly like it, with the same `kind=tcp` audit (same address:
/// no deny-list bypass). Two dots stay refused.
#[tokio::test]
async fn a_trailing_dot_literal_is_normalised_and_admitted_like_the_bare_literal() {
    let (port, broker, keyring) = rig("tc-dot").await;
    let tok = token(&keyring, "tc-dot-p", &["tc-dot"]);
    let bare = format!("{}:{port}", local());
    let dotted = format!("{}.:{port}", local());
    let (head, mut sock) = connect_raw(broker, &dotted, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut sock).await, BANNER, "the banner came through the pipe");
    let want_open = format!(
        "kubeclaw-broker: tunnel_audit event=connect kind=tcp principal=tc-dot-p workload=job-1 entry=tc-dot host={bare} dest={bare} decision=allowed reason=-"
    );
    assert!(
        lines_for("tc-dot-p").contains(&want_open),
        "same audit as the bare literal: {:#?}",
        lines_for("tc-dot-p")
    );
    drop(sock);
    // Control: the bare literal is admitted identically; two trailing dots are not normalised away and stay refused.
    let (head, _s) = connect_raw(broker, &bare, &[("x-kubeclaw-token", tok.clone())]).await;
    assert_eq!(status(&head), 200, "control: {head}");
    let twice = format!("{}..:{port}", local());
    let (head, _s) = connect_raw(broker, &twice, &[("x-kubeclaw-token", tok)]).await;
    assert_eq!(status(&head), 403, "{head}");
    // The audit records the host after normalisation strips ONE dot, so one dot remains: the literal never matched.
    assert!(
        lines_for("tc-dot-p").iter().any(|l| {
            l.contains(" kind=public ") && l.contains(&format!(" host={dotted} ")) && l.ends_with("reason=not_admitted")
        }),
        "{:#?}",
        lines_for("tc-dot-p")
    );
}

/// Review Focus 1 (T6): with a tcp entry in creds, the Tunnel flow is unchanged -- 401 without a token
/// (Proxy-Authorization is not a Tunnel credential), 403 for a broker token -- while the same host on the tcp entry's
/// port opens.
#[tokio::test]
async fn tunnel_authorities_are_unchanged_when_a_tcp_entry_is_in_creds() {
    let port = spawn_banner_upstream().await;
    let tunnel_port = {
        let l = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let host = local_non_loopback_ipv4().to_string();
    let (broker, keyring) = spawn_broker(
        vec![
            tunnel_entry("tc-tun", &host, tunnel_port),
            tcp_entry("tc-tun-tcp", &[], local_cidrs(), &[port]),
        ],
        dns(&[]),
    )
    .await;
    let broker_tok = token(&keyring, "tc-tun-p", &["tc-tun", "tc-tun-tcp"]);
    let tunnel_authority = format!("{host}:{tunnel_port}");
    let (head, _s) = connect_raw(broker, &tunnel_authority, &[]).await;
    assert_eq!(status(&head), 401, "{head}");
    let (head, _s) = connect_raw(
        broker,
        &tunnel_authority,
        &[("Proxy-Authorization", basic(&broker_tok))],
    )
    .await;
    assert_eq!(status(&head), 401, "{head}");
    let (head, _s) = connect_raw(broker, &tunnel_authority, &[("x-kubeclaw-token", broker_tok.clone())]).await;
    assert_eq!(status(&head), 403, "a broker token never opens a Tunnel: {head}");
    // Control: the same token opens the tcp authority on the same host.
    let (head, mut sock) = connect_raw(broker, &format!("{host}:{port}"), &[("x-kubeclaw-token", broker_tok)]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut sock).await, BANNER);
    // Tunnel lines keep their old shape (no kind=).
    assert!(LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .any(|l| l.contains("tunnel_audit event=connect principal=anonymous workload=- entry=tc-tun ")));
}

/// Review Focus 1 (T1): a path-mode request naming a tcp entry id is answered exactly like an unknown id.
#[tokio::test]
async fn a_path_mode_request_naming_a_tcp_entry_is_answered_like_an_unknown_id() {
    let (_port, broker, keyring) = rig("tc-path").await;
    let tok = token(&keyring, "tc-path-p", &["tc-path"]);
    let client = reqwest::Client::new();
    let get = |path: &str| {
        let (client, tok, url) = (client.clone(), tok.clone(), format!("http://{broker}{path}"));
        async move {
            let r = client.get(url).header("x-kubeclaw-token", tok).send().await.unwrap();
            (r.status().as_u16(), r.text().await.unwrap())
        }
    };
    let tcp = get("/tc-path/x").await;
    let unknown = get("/no-such-entry/x").await;
    assert_eq!(tcp.0, 404, "{tcp:?}");
    assert_eq!(
        tcp, unknown,
        "a tcp id and an unknown id are indistinguishable in path mode"
    );
}

/// T8: Public and Tcp in one token -- catalog order wins, audited under the winner's kind.
#[tokio::test]
async fn public_and_tcp_entries_in_one_token_pick_the_first_in_catalog_order() {
    let port = spawn_banner_upstream().await;
    // The public entry opens this host's /32 as allow_private_cidrs when it is private space (else it needs nothing).
    let allow = if private_shared_space()
        .iter()
        .any(|n| n.contains(&local_non_loopback_ipv4()))
    {
        local_cidrs()
    } else {
        vec![]
    };
    for (first, id_pub, id_tcp, who, want_kind, want_entry) in [
        (
            true,
            "tc-ord-pub-a",
            "tc-ord-tcp-a",
            "tc-ord-pa",
            "public",
            "tc-ord-pub-a",
        ),
        (
            false,
            "tc-ord-pub-b",
            "tc-ord-tcp-b",
            "tc-ord-tb",
            "tcp",
            "tc-ord-tcp-b",
        ),
    ] {
        let public = pub_entry(id_pub, &["db.tcp.test"], &[port], allow.clone());
        let tcp = tcp_entry(id_tcp, &["db.tcp.test"], local_cidrs(), &[port]);
        let entries = if first { vec![public, tcp] } else { vec![tcp, public] };
        let (broker, keyring) = spawn_broker(entries, dns(&[("db.tcp.test", vec![local()])])).await;
        let tok = token(&keyring, who, &[id_tcp, id_pub]);
        let (head, mut sock) = connect_raw(broker, &format!("db.tcp.test:{port}"), &[("x-kubeclaw-token", tok)]).await;
        assert_eq!(status(&head), 200, "{head}");
        assert_eq!(read_banner(&mut sock).await, BANNER);
        let lines = lines_for(who);
        assert!(
            lines
                .iter()
                .any(|l| l.contains(&format!(" event=connect kind={want_kind} "))
                    && l.contains(&format!(" entry={want_entry} "))
                    && l.contains("decision=allowed")),
            "{lines:#?}"
        );
    }
}

/// Review Focus 4 (T9): the cap of 32 is per (entry, principal) and is shared by literal and name connections of
/// that entry.
#[tokio::test]
async fn the_cap_is_shared_by_literal_and_name_connections_of_one_entry() {
    let (port, broker, keyring) = rig("tc-cap").await;
    let tok = token(&keyring, "tc-cap-p", &["tc-cap"]);
    let (lit, name) = (format!("{}:{port}", local()), format!("db.tcp.test:{port}"));
    let mut held = Vec::new();
    for i in 0..32 {
        let authority = if i % 2 == 0 { &lit } else { &name };
        let (head, sock) = connect_raw(broker, authority, &[("x-kubeclaw-token", tok.clone())]).await;
        assert_eq!(status(&head), 200, "pipe {i}: {head}");
        held.push(sock);
    }
    for authority in [&lit, &name] {
        let (head, _s) = connect_raw(broker, authority, &[("x-kubeclaw-token", tok.clone())]).await;
        assert_eq!(status(&head), 503, "{authority}: {head}");
    }
    assert!(lines_for("tc-cap-p")
        .iter()
        .any(|l| l.contains(" kind=tcp ") && l.ends_with("decision=denied reason=cap_reached")));
    let other = token(&keyring, "tc-cap-q", &["tc-cap"]);
    let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", other)]).await;
    assert_eq!(status(&head), 200, "another principal has its own 32: {head}");
    drop(held.pop());
    let mut freed = false;
    for _ in 0..100 {
        let (head, _s) = connect_raw(broker, &lit, &[("x-kubeclaw-token", tok.clone())]).await;
        if status(&head) == 200 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(freed, "closing a pipe must free its slot");
}

#[tokio::test]
async fn connect_is_not_counted_against_the_body_budget() {
    let port = spawn_banner_upstream().await;
    let (broker, keyring, budget) = spawn_broker_with_budget(
        vec![tcp_entry("tc-budget", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
    )
    .await;
    let full = budget.available_kib();
    let tok = token(&keyring, "tc-budget-p", &["tc-budget"]);
    let authority = format!("{}:{port}", local());
    let (head, mut sock) = connect_raw(broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut sock).await, BANNER);
    assert_eq!(budget.available_kib(), full, "an open tunnel holds no body budget");
    assert_eq!(budget.keys_in_flight(), 0);
}

/// A tunnel owns its connection slot for its whole life: with a cap of one, a second connection is not served while
/// the tunnel is open, and is served the moment the tunnel closes. Also proves a CONNECT tunnel works through the
/// accept loop.
#[tokio::test]
async fn a_tunnel_keeps_its_slot_for_its_whole_life() {
    let port = spawn_banner_upstream().await;
    let limits = kubeclaw_broker::Limits {
        conn_cap: 1,
        ..kubeclaw_broker::Limits::default()
    };
    let (broker, keyring, _budget) = spawn_broker_with_limits(
        vec![tcp_entry("tc-slot", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
        limits,
    )
    .await;
    let tok = token(&keyring, "tc-slot-p", &["tc-slot"]);
    let authority = format!("{}:{port}", local());
    let (head, mut tunnel) = connect_raw(broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut tunnel).await, BANNER);

    // A second connection completes the TCP handshake (backlog) and is not served while the tunnel lives.
    let mut second = TcpStream::connect(broker).await.unwrap();
    second
        .write_all(b"GET /nothing HTTP/1.1\r\nHost: t\r\n\r\n")
        .await
        .unwrap();
    let mut buf = [0u8; 64];
    let waited = tokio::time::timeout(Duration::from_millis(800), second.read(&mut buf)).await;
    assert!(waited.is_err(), "no response while the tunnel holds the only slot");

    drop(tunnel);
    let n = tokio::time::timeout(Duration::from_secs(5), second.read(&mut buf))
        .await
        .expect("served once the tunnel closed")
        .unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 "), "got a response");
}

/// A tunnel counts against its peer address for its whole life: with a per-peer cap of one, a second connection from the
/// same address is closed at once while the tunnel is open, and a new one is served once the tunnel has closed.
#[tokio::test]
async fn a_tunnel_counts_against_its_peers_cap_for_its_whole_life() {
    let port = spawn_banner_upstream().await;
    let limits = kubeclaw_broker::Limits {
        peer_cap: 1,
        ..kubeclaw_broker::Limits::default()
    };
    let (broker, keyring, _budget) = spawn_broker_with_limits(
        vec![tcp_entry("tc-peer", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
        limits,
    )
    .await;
    let tok = token(&keyring, "tc-peer-p", &["tc-peer"]);
    let authority = format!("{}:{port}", local());
    let (head, mut tunnel) = connect_raw(broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    assert_eq!(read_banner(&mut tunnel).await, BANNER);

    let mut second = TcpStream::connect(broker).await.unwrap();
    let _ = second.write_all(b"GET /nothing HTTP/1.1\r\nHost: t\r\n\r\n").await;
    let mut buf = [0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(2), second.read(&mut buf))
        .await
        .expect("closed at once, not left waiting");
    assert!(matches!(n, Ok(0) | Err(_)), "nothing is served to it: {n:?}");

    drop(tunnel);
    let mut served = false;
    for _ in 0..50 {
        let mut third = TcpStream::connect(broker).await.unwrap();
        let _ = third.write_all(b"GET /nothing HTTP/1.1\r\nHost: t\r\n\r\n").await;
        if let Ok(Ok(n)) = tokio::time::timeout(Duration::from_secs(1), third.read(&mut buf)).await {
            if n > 0 && String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 ") {
                served = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(served, "a connection is served once the tunnel is gone");
}

/// The write-stall rule is for plain requests only: a tunnel whose client stops reading for longer than the idle value
/// is not closed, and the data it was holding arrives when the client reads again.
#[tokio::test]
async fn a_tunnel_whose_client_stops_reading_is_not_closed_by_the_write_stall_rule() {
    const TOTAL: usize = 64 * 1024 * 1024;
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let listener = tokio::net::TcpListener::from_std(listener).unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { return };
            tokio::spawn(async move {
                let chunk = vec![9u8; 1 << 20];
                for _ in 0..TOTAL / chunk.len() {
                    if sock.write_all(&chunk).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    let limits = kubeclaw_broker::Limits {
        idle_timeout: Duration::from_millis(1000),
        header_timeout: Duration::from_millis(500),
        ..kubeclaw_broker::Limits::default()
    };
    let (broker, keyring, _budget) = spawn_broker_with_limits(
        vec![tcp_entry("tc-stall", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
        limits,
    )
    .await;
    let tok = token(&keyring, "tc-stall-p", &["tc-stall"]);
    let authority = format!("{}:{port}", local());
    let (head, mut tunnel) = connect_raw(broker, &authority, &[("Proxy-Authorization", basic(&tok))]).await;
    assert_eq!(status(&head), 200, "{head}");
    tokio::time::sleep(Duration::from_millis(3000)).await; // well past the idle value, not reading
    let mut total = 0usize;
    let mut buf = vec![0u8; 1 << 20];
    while total < TOTAL {
        match tokio::time::timeout(Duration::from_secs(10), tunnel.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => total += n,
            other => panic!("the tunnel ended after {total} bytes: {other:?}"),
        }
    }
}

/// A CONNECT over cleartext HTTP/2 (hyper accepts it without the extended-CONNECT setting): the tunnel opens and
/// carries the banner, and it is not cut by the connection's idle rule while it lives.
#[tokio::test]
async fn an_h2_connect_tunnel_is_carried_and_survives_the_idle_window() {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let port = spawn_echo_banner_upstream().await;
    let limits = kubeclaw_broker::Limits {
        idle_timeout: Duration::from_millis(1000),
        header_timeout: Duration::from_millis(500),
        ..kubeclaw_broker::Limits::default()
    };
    let (broker, keyring, _budget) = spawn_broker_with_limits(
        vec![tcp_entry("tc-h2", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
        limits,
    )
    .await;
    let tok = token(&keyring, "tc-h2-p", &["tc-h2"]);
    let authority = format!("{}:{port}", local());
    let stream = TcpStream::connect(broker).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http2::handshake::<_, _, http_body_util::Empty<axum::body::Bytes>>(
        TokioExecutor::new(),
        TokioIo::new(stream),
    )
    .await
    .unwrap();
    tokio::spawn(conn);
    let req = hyper::Request::builder()
        .method(hyper::Method::CONNECT)
        .uri(authority.as_str())
        .header("proxy-authorization", basic(&tok))
        .body(http_body_util::Empty::new())
        .unwrap();
    let resp = send.send_request(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let upgraded = hyper::upgrade::on(resp).await.unwrap();
    let mut io = TokioIo::new(upgraded);
    let mut got = vec![0u8; BANNER.len()];
    tokio::time::timeout(Duration::from_secs(5), io.read_exact(&mut got)).await.unwrap().unwrap();
    assert_eq!(got, BANNER);
    // Past the idle window with no stream "in flight": the tunnel stays up.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    io.write_all(b"HELO\r\n").await.unwrap();
    io.flush().await.unwrap();
    // The upstream saw the data: it comes back.
    let mut echoed = vec![0u8; 6];
    tokio::time::timeout(Duration::from_secs(5), io.read_exact(&mut echoed)).await.unwrap().unwrap();
    assert_eq!(echoed, b"HELO\r\n");
}

/// A CONNECT over HTTP/2 that is refused holds nothing: the connection is an ordinary idle one and is closed at the
/// idle deadline, not kept for ever as if a tunnel lived on it.
#[tokio::test]
async fn a_refused_h2_connect_holds_nothing() {
    use hyper_util::rt::{TokioExecutor, TokioIo};
    let port = spawn_banner_upstream().await;
    let limits = kubeclaw_broker::Limits {
        idle_timeout: Duration::from_millis(1000),
        header_timeout: Duration::from_millis(500),
        ..kubeclaw_broker::Limits::default()
    };
    let (broker, _keyring, _budget) = spawn_broker_with_limits(
        vec![tcp_entry("tc-h2-no", &["db.tcp.test"], local_cidrs(), &[port])],
        dns(&[("db.tcp.test", vec![local()])]),
        limits,
    )
    .await;
    let authority = format!("{}:{port}", local());
    let stream = TcpStream::connect(broker).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http2::handshake::<_, _, http_body_util::Empty<axum::body::Bytes>>(
        TokioExecutor::new(),
        TokioIo::new(stream),
    )
    .await
    .unwrap();
    let conn = tokio::spawn(conn);
    let req = hyper::Request::builder()
        .method(hyper::Method::CONNECT)
        .uri(authority.as_str())
        .body(http_body_util::Empty::new())
        .unwrap();
    let resp = send.send_request(req).await.unwrap();
    assert_eq!(resp.status(), 407);
    drop(resp);
    let start = Instant::now();
    let _ = tokio::time::timeout(Duration::from_secs(8), conn)
        .await
        .expect("the idle connection is closed after a refused CONNECT");
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}
