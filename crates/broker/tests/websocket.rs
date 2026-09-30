//! D3: the full WS path through a real BrokerService -- the production
//! dispatch, not a hand-called function -- against a real TLS WS-echo
//! upstream (axum's `ws` feature, dev-only).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use kubeclaw_broker::proxy::{build_router, AppState, FileSecretStore};
use kubeclaw_broker::websocket::client_config_with_roots;
use kubeclaw_broker::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, KeyRing, SecretRef,
    UpstreamScheme,
};
use rcgen::CertifiedKey;
use rustls::pki_types::CertificateDer;

fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
    static ADDR: std::sync::OnceLock<std::net::Ipv4Addr> = std::sync::OnceLock::new();
    *ADDR.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        socket.connect("8.8.8.8:80").expect(
            "this suite needs an outbound-routable interface -- see tests/proxy.rs's own copy \
             of this helper for the full explanation",
        );
        match socket.local_addr().unwrap().ip() {
            std::net::IpAddr::V4(v4) => v4,
            std::net::IpAddr::V6(_) => panic!("expected IPv4"),
        }
    })
}

/// D3: echoes text back, and records the LAST handshake's headers in
/// `last_headers` -- what the integration tests assert on to prove the
/// broker's stamped credential arrived and the workload's own did not.
///
/// Also returns the self-signed leaf cert's DER: `websocket::dial_upstream`
/// validates the upstream's certificate for real (W13), so the broker's
/// own `ws_tls_config` needs this exact cert in its trust store -- there is
/// no `danger_accept_invalid_certs`-style escape hatch on the WS dialer's
/// rustls `ClientConfig`, unlike the plain `reqwest` client `tests/proxy.rs`
/// uses for its own upstream.
async fn ws_echo_upstream() -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<Option<String>>>,
    CertificateDer<'static>,
) {
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        // W13: the broker's WS dialer validates the upstream cert
        // against the catalog entry's own configured `host`, which
        // this file's entries set to `local_non_loopback_ipv4()` (a
        // real, routable local IP, not "localhost") -- so the SAN
        // needs to cover that IP literal too, or rustls's hostname
        // check fails it as `NotValidForNameContext` even though the
        // cert is otherwise trusted.
        local_non_loopback_ipv4().to_string(),
    ])
    .unwrap();
    let cert_der = cert.der().clone();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        cert.pem().into_bytes(),
        key_pair.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();

    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    let hits = Arc::new(AtomicUsize::new(0));
    let last_authorization: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));

    #[derive(Clone)]
    struct S {
        hits: Arc<AtomicUsize>,
        last_authorization: Arc<std::sync::Mutex<Option<String>>>,
    }

    async fn ws_handler(
        ws: WebSocketUpgrade,
        State(s): State<S>,
        headers: axum::http::HeaderMap,
    ) -> impl IntoResponse {
        s.hits.fetch_add(1, Ordering::SeqCst);
        *s.last_authorization.lock().unwrap() = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(msg)) = socket.recv().await {
                if let Message::Text(text) = msg {
                    let _ = socket.send(Message::Text(text)).await;
                }
            }
        })
    }

    let state = S {
        hits: hits.clone(),
        last_authorization: last_authorization.clone(),
    };
    let app = axum::Router::new()
        .route("/ws", axum::routing::get(ws_handler))
        .with_state(state);
    tokio::spawn(async move {
        axum_server::bind_rustls(addr, config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, hits, last_authorization, cert_der)
}

/// Plain (non-WS) HTTPS echo upstream, for the non-101-relay test --
/// mirrors `tests/proxy.rs`'s own `spawn_echo_upstream` shape closely
/// enough for this file's own, small-scale purpose (one JSON reply, no WS
/// awareness at all). Also returns its leaf cert's DER -- see
/// `ws_echo_upstream`'s doc comment for why the broker's WS dialer needs
/// it in its trust store.
async fn plain_echo_upstream() -> (SocketAddr, CertificateDer<'static>) {
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        // W13: the broker's WS dialer validates the upstream cert
        // against the catalog entry's own configured `host`, which
        // this file's entries set to `local_non_loopback_ipv4()` (a
        // real, routable local IP, not "localhost") -- so the SAN
        // needs to cover that IP literal too, or rustls's hostname
        // check fails it as `NotValidForNameContext` even though the
        // cert is otherwise trusted.
        local_non_loopback_ipv4().to_string(),
    ])
    .unwrap();
    let cert_der = cert.der().clone();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        cert.pem().into_bytes(),
        key_pair.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();

    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);

    async fn echo_handler() -> axum::Json<serde_json::Value> {
        axum::Json(serde_json::json!({"ok": true}))
    }

    let app = axum::Router::new().route("/ws", axum::routing::get(echo_handler));
    tokio::spawn(async move {
        axum_server::bind_rustls(addr, config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, cert_der)
}

async fn spawn_ws_broker(
    upstream: SocketAddr,
    trusted_cert: CertificateDer<'static>,
    secret_dir: &std::path::Path,
    keyring: KeyRing,
) -> SocketAddr {
    spawn_ws_broker_with_extra_entries(
        upstream,
        vec![trusted_cert],
        secret_dir,
        keyring,
        vec![],
        Duration::from_millis(300),
    )
    .await
}

async fn spawn_ws_broker_with_extra_entries(
    upstream: SocketAddr,
    trusted_certs: Vec<CertificateDer<'static>>,
    secret_dir: &std::path::Path,
    keyring: KeyRing,
    mut extra_entries: Vec<CatalogEntry>,
    tunnel_idle_timeout: Duration,
) -> SocketAddr {
    let mut entries = vec![
        CatalogEntry {
            id: "ws-up".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "ws-upstream-key".to_string(),
                key: "token".to_string(),
            }),
            websocket: true,
        },
        CatalogEntry {
            id: "ws-not-opted-in".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
            websocket: false,
        },
    ];
    entries.append(&mut extra_entries);
    std::fs::create_dir_all(secret_dir.join("ws-upstream-key")).unwrap();
    std::fs::write(
        secret_dir.join("ws-upstream-key").join("token"),
        "s3cr3t-ws",
    )
    .unwrap();

    let mut roots = rustls::RootCertStore::empty();
    for cert in trusted_certs {
        // rcgen's self-signed leaf doubles as its own trust anchor here --
        // adding it directly to the root store is enough for rustls to
        // accept it without a separate CA, since path building stops at
        // any cert already present as a root. W13's SNI/hostname
        // validation still runs for real against this cert (unlike
        // `tests/proxy.rs`'s `danger_accept_invalid_certs` shortcut, which
        // has no equivalent on this crate's rustls `ClientConfig`).
        roots.add(cert).unwrap();
    }

    let catalog = Catalog { entries }.into_servable(&[], None).unwrap();
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(FileSecretStore {
            base_dir: secret_dir.to_path_buf(),
        }),
        http: kubeclaw_broker::proxy::hardened_client_builder(&[], None)
            .build()
            .unwrap(),
        internal_ranges: vec![],
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: client_config_with_roots(roots),
    });
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            tower::make::Shared::new(kubeclaw_broker::broker_service(state, router)),
        )
        .await;
    });
    addr
}

/// A minimal, hand-rolled WS client over a real TCP connection to the
/// broker -- deliberately not going through `reqwest` (which has no
/// client-side upgrade API, the whole reason this feature needed new
/// code). Sends one masked text frame, reads one frame back.
async fn ws_roundtrip(
    broker: SocketAddr,
    path: &str,
    token: Option<&str>,
) -> Result<(u16, Option<String>), std::io::Error> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(broker).await?;
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n"
    );
    if let Some(t) = token {
        req.push_str(&format!("{}: {t}\r\n", kubeclaw_proto::TOKEN_HEADER));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).await?;

    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await?;
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if status != 101 {
        return Ok((status, None));
    }

    // One masked client->server text frame ("hi"), per RFC 6455 §5.2/5.3.
    let mask = [1u8, 2, 3, 4];
    let payload = b"hi";
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend_from_slice(&mask);
    for (i, b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    stream.write_all(&frame).await?;

    let mut resp = [0u8; 64];
    let _n = stream.read(&mut resp).await?;
    // Server frames are unmasked: byte0 = 0x81 (FIN+text), byte1 = length.
    let len = (resp[1] & 0x7f) as usize;
    let echoed = String::from_utf8_lossy(&resp[2..2 + len]).to_string();
    Ok((status, Some(echoed)))
}

#[tokio::test]
async fn a_valid_token_against_an_opted_in_entry_gets_101_and_echoes_a_frame() {
    let (upstream, hits, last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
        )
        .unwrap();

    let (status, echoed) = ws_roundtrip(broker, "/ws-up/ws", Some(&token))
        .await
        .unwrap();

    assert_eq!(status, 101);
    assert_eq!(echoed.as_deref(), Some("hi"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        last_auth.lock().unwrap().as_deref(),
        Some("Bearer s3cr3t-ws"),
        "the upstream must see the broker's stamped credential"
    );
}

#[tokio::test]
async fn a_non_opted_in_entry_is_refused_before_dialing_upstream() {
    let (upstream, hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;

    let (status, _) = ws_roundtrip(broker, "/ws-not-opted-in/ws", None)
        .await
        .unwrap();

    assert_eq!(status, 403);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "upstream must never be dialed"
    );
}

#[tokio::test]
async fn a_missing_token_against_a_credentialled_ws_entry_is_denied_before_dialing() {
    let (upstream, hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring).await;

    let (status, _) = ws_roundtrip(broker, "/ws-up/ws", None).await.unwrap();

    assert_eq!(status, 401);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_workloads_own_forged_authorization_header_never_reaches_upstream() {
    let (upstream, _hits, last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
        )
        .unwrap();

    // Same as ws_roundtrip but with an extra, forged Authorization header
    // the broker must strip and replace, never forward alongside.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET /ws-up/ws HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         {}: {token}\r\nAuthorization: Bearer forged-by-workload\r\n\r\n",
        kubeclaw_proto::TOKEN_HEADER
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).await.unwrap();
    assert!(n > 0, "expected a response to the handshake");

    assert_eq!(
        last_auth.lock().unwrap().as_deref(),
        Some("Bearer s3cr3t-ws"),
        "the workload's own forged Authorization must never survive -- only the broker's own stamp"
    );
}

/// W4/connect.rs T8 parity: no activity for longer than the idle timeout
/// tears the pipe down on its own, mirroring
/// `connect.rs`'s own
/// `an_idle_timeout_tears_the_pipe_down_and_counts_only_what_was_delivered`,
/// adapted to go through a full `BrokerService` dispatch. `spawn_ws_broker`
/// already configures a short (300ms) `tunnel_idle_timeout`.
#[tokio::test]
async fn an_idle_ws_pipe_is_torn_down_after_the_timeout() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (upstream, _hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
        )
        .unwrap();

    let mut stream = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET /ws-up/ws HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         {}: {token}\r\n\r\n",
        kubeclaw_proto::TOKEN_HEADER
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "expected a 101, got: {head}"
    );

    // No further activity from either side -- the idle timeout (300ms)
    // must tear the pipe down on its own, which we observe as the broker
    // closing its end of the TCP connection (a read returning Ok(0)).
    let mut trailing = [0u8; 8];
    let result = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut trailing))
        .await
        .expect("the idle timeout must close the connection within the bounded wait");
    assert_eq!(
        result.unwrap(),
        0,
        "the broker must close its end once the idle timeout fires"
    );
}

/// W6: a non-101 upstream reply is relayed to the workload as an ordinary
/// response, not treated as a denial -- even though the entry has opted
/// into `websocket: true` and the request itself is WS-shaped.
#[tokio::test]
async fn a_non_101_upstream_reply_is_relayed_not_treated_as_a_denial() {
    let (plain_upstream, cert) = plain_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let extra_entry = CatalogEntry {
        id: "ws-non-101".to_string(),
        destination: Destination::Host {
            host: local_non_loopback_ipv4().to_string(),
            port: plain_upstream.port(),
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
        websocket: true,
    };
    // spawn_ws_broker_with_extra_entries' first (required) upstream isn't
    // exercised by this test -- reuse the plain upstream for both slots so
    // no second TLS listener is needed.
    let broker = spawn_ws_broker_with_extra_entries(
        plain_upstream,
        vec![cert],
        dir.path(),
        keyring,
        vec![extra_entry],
        Duration::from_millis(300),
    )
    .await;

    let (status, _) = ws_roundtrip(broker, "/ws-non-101/ws", None).await.unwrap();

    assert_eq!(
        status, 200,
        "a non-101 upstream reply must be relayed, not denied"
    );
}

/// Sends a WS handshake and returns the open TCP stream once a 101 is
/// seen -- for the concurrency-cap test below, which needs the pipe to
/// stay open (not read the echoed frame and finish) so the permit it
/// holds stays held.
async fn open_ws_pipe(broker: SocketAddr, token: &str) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET /ws-up/ws HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         {}: {token}\r\n\r\n",
        kubeclaw_proto::TOKEN_HEADER
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(
        head.starts_with("HTTP/1.1 101"),
        "expected a 101, got: {head}"
    );
    stream
}

/// W10: `ws_concurrency` refuses the (N+1)th concurrent pipe against the
/// SAME entry, with every one of the first N still open -- mirrors
/// `tests/proxy.rs`'s own
/// `the_per_entry_concurrency_cap_refuses_the_n_plus_first_and_closing_one_frees_a_slot`,
/// adapted to the WS branch's own, separate counter. A generous
/// `tunnel_idle_timeout` (well beyond how long this test takes to open N
/// connections and attempt the (N+1)th) keeps the idle timeout from
/// racing the cap check itself.
#[tokio::test]
async fn the_per_entry_ws_concurrency_cap_refuses_the_n_plus_first() {
    let (upstream, _hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker_with_extra_entries(
        upstream,
        vec![cert],
        dir.path(),
        keyring.clone(),
        vec![],
        Duration::from_secs(5),
    )
    .await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
        )
        .unwrap();

    let mut pipes = Vec::new();
    for _ in 0..kubeclaw_broker::connect::MAX_TUNNELS_PER_ENTRY {
        pipes.push(open_ws_pipe(broker, &token).await);
    }

    // The claim under test: the (N+1)th concurrent WS pipe against the
    // SAME entry is refused while every one of the first N stays open.
    let (status_over_cap, _) = ws_roundtrip(broker, "/ws-up/ws", Some(&token))
        .await
        .unwrap();
    assert_eq!(
        status_over_cap, 503,
        "the (N+1)th pipe against the same entry must be refused"
    );

    // Positive control: closing one of the N open pipes frees a slot for
    // a new one -- proves the refusal above is the cap actually counting,
    // not some unrelated always-503 bug. Polled rather than asserted
    // immediately: releasing the permit happens once the server observes
    // the closed socket's EOF, asynchronous with this test dropping it.
    pipes.pop();
    let mut freed = false;
    for _ in 0..50 {
        let (status, _) = ws_roundtrip(broker, "/ws-up/ws", Some(&token))
            .await
            .unwrap();
        if status == 101 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(freed, "closing one pipe should free a slot for a new one");
}

/// W14: a handshake carrying a body (`Content-Length > 0`) is refused with
/// `400` before anything is dialed -- this branch runs ahead of axum's
/// `Router`, so it never gets `DefaultBodyLimit` for free; `handle`'s own
/// `has_body` check is what stands in for it.
#[tokio::test]
async fn a_body_bearing_handshake_is_refused_with_400_before_dialing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (upstream, hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
        )
        .unwrap();

    let mut stream = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET /ws-up/ws HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         {}: {token}\r\nContent-Length: 5\r\n\r\nhello",
        kubeclaw_proto::TOKEN_HEADER
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();

    assert!(
        head.starts_with("HTTP/1.1 400"),
        "expected a 400, got: {head}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "upstream must never be dialed for a body-bearing handshake"
    );
}
