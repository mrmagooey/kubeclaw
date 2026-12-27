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
    let (addr, hits, auth, cert, _seen) = ws_echo_upstream_capturing().await;
    (addr, hits, auth, cert)
}

/// The last handshake's `(path and query, x-ws-token header)` as the upstream saw it.
type SeenHandshake = Arc<std::sync::Mutex<Option<(String, Option<String>)>>>;

/// `ws_echo_upstream` plus the last handshake's request target and `x-ws-token` header.
async fn ws_echo_upstream_capturing() -> (
    SocketAddr,
    Arc<AtomicUsize>,
    Arc<std::sync::Mutex<Option<String>>>,
    CertificateDer<'static>,
    SeenHandshake,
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

    let seen: SeenHandshake = Arc::new(std::sync::Mutex::new(None));

    #[derive(Clone)]
    struct S {
        hits: Arc<AtomicUsize>,
        last_authorization: Arc<std::sync::Mutex<Option<String>>>,
        seen: SeenHandshake,
    }

    async fn ws_handler(
        ws: WebSocketUpgrade,
        State(s): State<S>,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> impl IntoResponse {
        s.hits.fetch_add(1, Ordering::SeqCst);
        *s.seen.lock().unwrap() = Some((
            uri.path_and_query()
                .map(|p| p.to_string())
                .unwrap_or_default(),
            headers
                .get("x-ws-token")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string),
        ));
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        *s.last_authorization.lock().unwrap() = auth.clone();
        let mut resp = ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(msg)) = socket.recv().await {
                if let Message::Text(text) = msg {
                    let _ = socket.send(Message::Text(text)).await;
                }
            }
        });
        // D3 fix round 1, spec-review finding #3: a worst-case, adversarial
        // upstream that reflects the credential it just received back in
        // a response header, plus an unrelated `Set-Cookie` -- every test
        // in this file drives its handshake through this same upstream, so
        // the allow-list fix (finding #1) either blocks both from every
        // 101 response, or a bug here would show up everywhere, not just
        // in one narrowly-targeted test.
        if let Some(auth) = auth {
            resp.headers_mut().insert(
                "x-upstream-secret",
                axum::http::HeaderValue::from_str(&auth).unwrap(),
            );
        }
        resp.headers_mut().insert(
            axum::http::header::SET_COOKIE,
            axum::http::HeaderValue::from_static("session=abc123"),
        );
        resp
    }

    let state = S {
        hits: hits.clone(),
        last_authorization: last_authorization.clone(),
        seen: seen.clone(),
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
    (addr, hits, last_authorization, cert_der, seen)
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

    // D3 fix round 1, finding #1/#3: a `connection`/`sec-websocket-protocol`
    // pair (hop-by-hop / WS-specific, must be stripped by the non-101
    // relay's own filtering) alongside an ordinary header (must pass
    // through unchanged -- the positive control that the filter isn't
    // over-broad).
    async fn echo_handler() -> impl IntoResponse {
        let mut resp = axum::Json(serde_json::json!({"ok": true})).into_response();
        resp.headers_mut().insert(
            axum::http::header::CONNECTION,
            axum::http::HeaderValue::from_static("close"),
        );
        resp.headers_mut().insert(
            "sec-websocket-protocol",
            axum::http::HeaderValue::from_static("bogus-protocol"),
        );
        resp.headers_mut().insert(
            "x-ordinary-header",
            axum::http::HeaderValue::from_static("hello"),
        );
        resp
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
            requests: None,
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
            requests: None,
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
    let (http_builder, static_pins) =
        kubeclaw_broker::proxy::hardened_client_builder_pinned(&[], None);
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(FileSecretStore {
            base_dir: secret_dir.to_path_buf(),
        }),
        http: http_builder.build().unwrap(),
        static_pins,
        internal_ranges: vec![],
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout,
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: client_config_with_roots(roots),
        dynamic: None,
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (_trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        let _ = kubeclaw_broker::serve::run(
            listener,
            state,
            router,
            std::sync::Arc::new(kubeclaw_broker::Limits::default()),
            shutdown,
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

/// Like `ws_roundtrip`, but returns the raw response text (status line +
/// headers + whatever body arrived in the same read) verbatim instead of
/// just the status code -- for tests that need to inspect, or assert the
/// ABSENCE of, specific response headers or body content. Never completes
/// a WS frame exchange (irrelevant to what these tests check), so this is
/// safe to use against both a 101 and a non-101/error reply.
async fn raw_ws_response(
    broker: SocketAddr,
    path: &str,
    token: Option<&str>,
) -> Result<String, std::io::Error> {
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

    let mut buf = vec![0u8; 8192];
    let n = stream.read(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf[..n]).to_string())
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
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

fn ws_pos_entries(upstream: SocketAddr) -> Vec<CatalogEntry> {
    let entry = |id: &str, position| CatalogEntry {
        requests: None,
        id: id.to_string(),
        destination: Destination::Host {
            host: local_non_loopback_ipv4().to_string(),
            port: upstream.port(),
        },
        scheme: UpstreamScheme::Https,
        position,
        base_url_envs: Default::default(),
        credential_ref: Some(SecretRef {
            kind: "Secret".to_string(),
            name: "ws-upstream-key".to_string(),
            key: "token".to_string(),
        }),
        websocket: true,
    };
    vec![
        entry(
            "ws-query",
            CredentialPosition::Query {
                param: "token".into(),
            },
        ),
        entry(
            "ws-namedhdr",
            CredentialPosition::NamedHeader {
                name: "X-Ws-Token".into(),
            },
        ),
    ]
}

#[tokio::test]
async fn a_websocket_query_position_sends_the_stamped_query_not_the_callers() {
    let (upstream, _hits, _auth, cert, seen) = ws_echo_upstream_capturing().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker_with_extra_entries(
        upstream,
        vec![cert],
        dir.path(),
        keyring.clone(),
        ws_pos_entries(upstream),
        Duration::from_millis(300),
    )
    .await;
    let token = keyring
        .mint(
            "w",
            "alice",
            &[CredentialId("ws-query".into())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let (status, _) = ws_roundtrip(
        broker,
        "/ws-query/ws?keep=1&TOKEN=attacker&to%6Ben=attacker2",
        Some(&token),
    )
    .await
    .unwrap();
    assert_eq!(status, 101);
    let (uri, _) = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the upstream saw the handshake");
    assert_eq!(uri, "/ws?keep=1&token=s3cr3t-ws");
}

#[tokio::test]
async fn a_websocket_named_header_position_stamps_the_raw_secret_over_a_forged_value() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (upstream, _hits, _auth, cert, seen) = ws_echo_upstream_capturing().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker_with_extra_entries(
        upstream,
        vec![cert],
        dir.path(),
        keyring.clone(),
        ws_pos_entries(upstream),
        Duration::from_millis(300),
    )
    .await;
    let token = keyring
        .mint(
            "w",
            "alice",
            &[CredentialId("ws-namedhdr".into())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let mut stream = tokio::net::TcpStream::connect(broker).await.unwrap();
    let req = format!(
        "GET /ws-namedhdr/ws HTTP/1.1\r\nHost: {broker}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         {}: {token}\r\nX-Ws-Token: attacker\r\n\r\n",
        kubeclaw_proto::TOKEN_HEADER
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = [0u8; 512];
    let n = stream.read(&mut buf).await.unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).contains(" 101 "),
        "{}",
        String::from_utf8_lossy(&buf[..n])
    );
    let (_, hdr) = seen
        .lock()
        .unwrap()
        .clone()
        .expect("the upstream saw the handshake");
    assert_eq!(hdr.as_deref(), Some("s3cr3t-ws"));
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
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
        requests: None,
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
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

// ---------------------------------------------------------------------
// D3 fix round 1 (spec-review findings #1-#4)
// ---------------------------------------------------------------------

/// Finding #1 (101 allow-list) + finding #3 (credential/extra-header
/// leakage): `ws_echo_upstream`'s handler (above) always reflects the
/// received `Authorization` value back as `x-upstream-secret` and adds an
/// unrelated `Set-Cookie`, simulating a worst-case leaky/adversarial
/// upstream. Neither header -- nor the raw stamped-credential string --
/// may ever reach the workload; only the handshake-confirmation headers
/// the W6/W7 allow-list actually names may pass.
#[tokio::test]
async fn the_101_response_never_leaks_upstream_supplied_extra_headers_or_the_credential() {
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
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();

    let head = raw_ws_response(broker, "/ws-up/ws", Some(&token))
        .await
        .unwrap();
    let head_lc = head.to_ascii_lowercase();

    assert!(
        head.starts_with("HTTP/1.1 101"),
        "expected a 101, got: {head}"
    );
    assert!(
        !head_lc.contains("x-upstream-secret"),
        "the upstream's extra header must be dropped by the 101 allow-list: {head}"
    );
    assert!(
        !head_lc.contains("set-cookie"),
        "an unrelated upstream header must be dropped by the 101 allow-list: {head}"
    );
    assert!(
        !head.contains("s3cr3t-ws"),
        "the stamped credential must never reach the workload: {head}"
    );
    // Positive control: the allow-list isn't over-broad -- the handshake-
    // confirmation headers it's actually supposed to forward are present.
    assert!(
        head_lc.contains("sec-websocket-accept"),
        "the allow-list must still forward the real handshake headers: {head}"
    );
    assert!(
        head_lc.contains("upgrade: websocket"),
        "the allow-list must still forward the real handshake headers: {head}"
    );
}

/// Finding #1 (non-101 filtering) + finding #3 (credential leakage via
/// the non-101 relay path): `plain_echo_upstream`'s handler (above)
/// always adds a hop-by-hop `Connection: close`, a `Sec-WebSocket-Protocol`
/// (WS-specific), and an ordinary `x-ordinary-header` to its reply. The
/// `ws-non-101` entry is credentialled (stamped, exactly like `ws-up`),
/// so this also proves the credential never appears in a non-101 relayed
/// response.
#[tokio::test]
async fn a_non_101_relay_strips_hop_by_hop_and_ws_headers_while_an_ordinary_header_passes() {
    let (plain_upstream, cert) = plain_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let extra_entry = CatalogEntry {
        requests: None,
        id: "ws-non-101".to_string(),
        destination: Destination::Host {
            host: local_non_loopback_ipv4().to_string(),
            port: plain_upstream.port(),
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
    };
    let broker = spawn_ws_broker_with_extra_entries(
        plain_upstream,
        vec![cert],
        dir.path(),
        keyring.clone(),
        vec![extra_entry],
        Duration::from_millis(300),
    )
    .await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-non-101".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();

    let head = raw_ws_response(broker, "/ws-non-101/ws", Some(&token))
        .await
        .unwrap();
    let head_lc = head.to_ascii_lowercase();

    assert!(
        head.starts_with("HTTP/1.1 200"),
        "expected the relayed 200, got: {head}"
    );
    assert!(
        !head_lc.contains("connection:"),
        "a hop-by-hop response header must be stripped from the relay: {head}"
    );
    assert!(
        !head_lc.contains("sec-websocket-protocol"),
        "a Sec-WebSocket-* response header must be stripped from the relay: {head}"
    );
    assert!(
        !head.contains("s3cr3t-ws"),
        "the stamped credential must never appear in a non-101 relayed response: {head}"
    );
    // Positive control: the filter isn't over-broad -- an ordinary header
    // the upstream sent still passes through.
    assert!(
        head_lc.contains("x-ordinary-header: hello"),
        "an ordinary response header must still be relayed: {head}"
    );
}

/// Finding #3, the third response shape: an error response body. Stamping
/// happens (in memory, on the outbound request) before the dial is
/// attempted, so a dial failure AFTER a successful stamp is the one
/// scenario that could plausibly leak the just-stamped secret into an
/// error body if `opaque_error`'s contract (fixed `public_message`, real
/// detail server-log-only) were ever violated on this path. Points the
/// entry at a port nothing listens on (dial refused) using a SECRET VALUE
/// distinct from every other test's, so a false positive from another
/// test's credential can't hide a leak.
#[tokio::test]
async fn a_dial_failure_after_stamping_never_leaks_the_credential_into_the_error_body() {
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    std::fs::create_dir_all(dir.path().join("ws-dial-fail-secret")).unwrap();
    std::fs::write(
        dir.path().join("ws-dial-fail-secret").join("token"),
        "s3cr3t-dial-fail-marker",
    )
    .unwrap();
    let dial_fail_entry = CatalogEntry {
        requests: None,
        id: "ws-dial-fail".to_string(),
        destination: Destination::Host {
            host: local_non_loopback_ipv4().to_string(),
            // Port 1 (TCP port assignment, not a real service): nothing
            // listens there, so the connect attempt is refused promptly
            // rather than hanging -- mirrors `tests/proxy.rs`'s own
            // `127.0.0.1:1` convention for simulating a dial failure.
            port: 1,
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: Some(SecretRef {
            kind: "Secret".to_string(),
            name: "ws-dial-fail-secret".to_string(),
            key: "token".to_string(),
        }),
        websocket: true,
    };
    // Reuses `ws_echo_upstream` only so `spawn_ws_broker_with_extra_entries`
    // has a cert to trust and a (never-dialed-by-this-test) first entry --
    // the entry under test here is `ws-dial-fail`, which never reaches it.
    let (upstream, _hits, _last_auth, cert) = ws_echo_upstream().await;
    let broker = spawn_ws_broker_with_extra_entries(
        upstream,
        vec![cert],
        dir.path(),
        keyring.clone(),
        vec![dial_fail_entry],
        Duration::from_millis(300),
    )
    .await;
    let token = keyring
        .mint(
            "workload-1",
            "alice",
            &[CredentialId("ws-dial-fail".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();

    let head = raw_ws_response(broker, "/ws-dial-fail/ws", Some(&token))
        .await
        .unwrap();

    assert!(
        head.starts_with("HTTP/1.1 502"),
        "expected a 502 (dial failure), got: {head}"
    );
    assert!(
        !head.contains("s3cr3t-dial-fail-marker"),
        "the stamped-but-never-sent credential must never leak into the error body: {head}"
    );
    assert!(
        head.contains("upstream request failed"),
        "expected opaque_error's fixed public message, got: {head}"
    );
}

/// Finding #2 (W9): the open/close audit-line pair's actual content --
/// not just the HTTP status the caller observed -- using `tests/proxy.rs`'s
/// established `LOG_LINES` pattern (snapshot the length before, assert on
/// only the lines appended since).
#[tokio::test]
async fn ws_open_and_close_audit_lines_carry_the_required_fields() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;
    let token = keyring
        .mint(
            "workload-1",
            "alice-ws-audit",
            &[CredentialId("ws-up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    // `upstream.port()` is freshly, randomly assigned per test (this
    // file's own `ws_echo_upstream` binds an ephemeral port each call),
    // so this dest string disambiguates this test's own lines from any
    // other concurrently-running test's -- same purpose as
    // `tests/proxy.rs`'s own hand-picked MARKER_* constants.
    let dial_addr = format!("{}:{}", local_non_loopback_ipv4(), upstream.port());

    let (status, echoed) = ws_roundtrip(broker, "/ws-up/ws", Some(&token))
        .await
        .unwrap();
    assert_eq!(status, 101);
    assert_eq!(echoed.as_deref(), Some("hi"));

    let open_lines: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        open_lines.contains("tunnel_audit event=ws"),
        "missing the ws open event: {open_lines}"
    );
    assert!(
        open_lines.contains("principal=alice-ws-audit"),
        "missing principal: {open_lines}"
    );
    assert!(
        open_lines.contains("entry=ws-up"),
        "missing entry: {open_lines}"
    );
    assert!(
        open_lines.contains(&format!("dest={dial_addr}")),
        "missing resolved destination: {open_lines}"
    );
    assert!(
        open_lines.contains("decision=allowed"),
        "missing decision: {open_lines}"
    );

    // The close line is written from the spawned copy task, asynchronous
    // with `ws_roundtrip`'s own TCP stream dropping -- poll for it.
    let mut close_line = String::new();
    for _ in 0..100 {
        let joined: String = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()[lines_before..]
            .join("\n");
        if joined.contains("event=close") && joined.contains(&dial_addr) {
            close_line = joined;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        close_line.contains("event=close"),
        "timed out waiting for the ws close audit line"
    );
    assert!(
        close_line.contains(&format!("dest={dial_addr}")),
        "missing dest on the close line: {close_line}"
    );
    assert!(
        close_line.contains("bytes_sent="),
        "missing bytes_sent: {close_line}"
    );
    assert!(
        close_line.contains("bytes_received="),
        "missing bytes_received: {close_line}"
    );
    assert!(
        close_line.contains("duration_ms="),
        "missing duration_ms: {close_line}"
    );
}

/// Finding #2 (W9): the refusal paths' audit lines, checked for real
/// content (not just the HTTP status) -- the opt-in gate and the
/// missing-token gate each produce exactly one `decision=denied` line.
#[tokio::test]
async fn ws_refusal_paths_produce_denied_audit_lines() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits, _last_auth, cert) = ws_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_ws_broker(upstream, cert, dir.path(), keyring.clone()).await;

    let (status, _) = ws_roundtrip(broker, "/ws-not-opted-in/ws", None)
        .await
        .unwrap();
    assert_eq!(status, 403);

    let (status, _) = ws_roundtrip(broker, "/ws-up/ws", None).await.unwrap();
    assert_eq!(status, 401);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("entry=ws-not-opted-in") && logged.contains("decision=denied"),
        "missing the opt-in gate's denial line: {logged}"
    );
    assert!(
        logged.contains("entry=ws-up") && logged.contains("decision=denied"),
        "missing the missing-token gate's denial line: {logged}"
    );
}

/// Finding #4: spawns a broker whose catalog carries an entry built
/// directly in Rust, bypassing `Catalog::from_json`'s W3 schema gate
/// entirely -- so `handle`'s own defense-in-depth `Destination::Host`
/// re-check (Spec delta 1) gets exercised directly by a `Range`/
/// `Tunnel`-shaped entry that (incorrectly) carries `websocket: true`,
/// rather than relying only on "the schema would have rejected this at
/// catalog-load time" (Task 2's own, separate coverage).
async fn spawn_recheck_test_broker(
    entries: Vec<CatalogEntry>,
    internal_ranges: Vec<ipnet::Ipv4Net>,
) -> SocketAddr {
    spawn_custom_ws_broker(
        entries,
        internal_ranges,
        Arc::new(kubeclaw_broker::connect::TokioResolver),
        vec![],
    )
    .await
}

/// The general form both `spawn_recheck_test_broker` (finding #4) and the
/// `.svc.cluster.local` exemption tests below (finding #1) need: full
/// control over the catalog's `entries`/`internal_ranges` AND the
/// resolver AND the WS dialer's trust store, none of which
/// `spawn_ws_broker_with_extra_entries` (which hardcodes `internal_ranges:
/// vec![]` and the real `TokioResolver`) or `connect::spawn_test_broker_with`
/// (which hardcodes `internal_ranges: vec![]` too) can provide together.
async fn spawn_custom_ws_broker(
    entries: Vec<CatalogEntry>,
    internal_ranges: Vec<ipnet::Ipv4Net>,
    resolver: Arc<dyn kubeclaw_broker::connect::Resolver>,
    trusted_certs: Vec<CertificateDer<'static>>,
) -> SocketAddr {
    let catalog = Catalog { entries }
        .into_servable(&internal_ranges, None)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    for cert in trusted_certs {
        roots.add(cert).unwrap();
    }
    let (http_builder, static_pins) =
        kubeclaw_broker::proxy::hardened_client_builder_pinned(&[], None);
    let state = Arc::new(AppState {
        catalog,
        keyring: KeyRing::generate("k1"),
        secrets: Arc::new(FileSecretStore {
            base_dir: std::env::temp_dir(),
        }),
        http: http_builder.build().unwrap(),
        static_pins,
        internal_ranges,
        api_server: None,
        resolver,
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: Duration::from_millis(300),
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: client_config_with_roots(roots),
        dynamic: None,
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let router = build_router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (_trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        let _ = kubeclaw_broker::serve::run(
            listener,
            state,
            router,
            std::sync::Arc::new(kubeclaw_broker::Limits::default()),
            shutdown,
        )
        .await;
    });
    addr
}

/// Points `tunnel_host`/`tunnel_port` at a REAL, WS-capable upstream (the
/// same kind of address an opted-in `Host` entry would use) so the
/// mutation check on this guard has something real to detect: if the
/// re-check were removed, this entry would behave exactly like a normal
/// opted-in `Host` entry and get a 101. Positive control: every other test
/// in this file (all against genuine `Host` entries) proves the WS branch
/// itself works when the destination really is `Host`.
#[tokio::test]
async fn a_tunnel_shaped_entry_carrying_websocket_true_is_refused_by_the_runtime_recheck() {
    let (upstream, hits, _last_auth, _cert) = ws_echo_upstream().await;
    let entry = CatalogEntry {
        requests: None,
        id: "ws-tunnel".to_string(),
        destination: Destination::Tunnel {
            tunnel_host: local_non_loopback_ipv4().to_string(),
            tunnel_port: upstream.port(),
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
        websocket: true,
    };
    let broker = spawn_recheck_test_broker(vec![entry], vec![]).await;

    let (status, _) = ws_roundtrip(broker, "/ws-tunnel/ws", None).await.unwrap();

    assert_eq!(
        status, 403,
        "a Tunnel-shaped entry must never take the WS branch, even with websocket: true"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "upstream must never be dialed"
    );
}

/// Same defense-in-depth property, for a `Range`-shaped entry.
#[tokio::test]
async fn a_range_shaped_entry_carrying_websocket_true_is_refused_by_the_runtime_recheck() {
    let entry = CatalogEntry {
        requests: None,
        id: "ws-range".to_string(),
        destination: Destination::Range {
            cidr: "198.51.100.0/24".to_string(),
            ports: vec![443],
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
        websocket: true,
    };
    let broker =
        spawn_recheck_test_broker(vec![entry], vec!["203.0.113.0/24".parse().unwrap()]).await;

    let (status, _) = ws_roundtrip(broker, "/ws-range/198.51.100.5:443/ws", None)
        .await
        .unwrap();

    assert_eq!(
        status, 403,
        "a Range-shaped entry must never take the WS branch, even with websocket: true"
    );
}

/// Same defense-in-depth property, for a `Verify`-shaped entry (risk 97
/// gap-closure, signed_webhook T3): a destination-less entry has no
/// upstream at all, so the WS branch must refuse it exactly like a
/// `Tunnel`/`Range`-shaped entry above, even though the real catalog
/// schema can never actually produce this combination (`websocket` isn't
/// even a property on the Verify `oneOf` arm) -- this constructs the
/// `CatalogEntry` directly in Rust, bypassing the schema entirely, the
/// same way the two tests above do.
#[tokio::test]
async fn a_verify_shaped_entry_carrying_websocket_true_is_refused_by_the_runtime_recheck() {
    let entry = CatalogEntry {
        requests: None,
        id: "ws-verify".to_string(),
        destination: Destination::Verify {
            algorithm: "hmac_sha256".to_string(),
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: Some(SecretRef {
            kind: "Secret".to_string(),
            name: "broker-credentials".to_string(),
            key: "slack-signing-secret".to_string(),
        }),
        websocket: true,
    };
    let broker = spawn_recheck_test_broker(vec![entry], vec![]).await;

    let (status, _) = ws_roundtrip(broker, "/ws-verify/ws", None).await.unwrap();

    assert_eq!(
        status, 403,
        "a Verify-shaped entry must never take the WS branch, even with websocket: true"
    );
}

// ---------------------------------------------------------------------
// D3 fix round 2 (Task 5's own spec review, finding #1): the WS resolve
// step's `.svc.cluster.local` exemption.
// ---------------------------------------------------------------------

/// Like `ws_echo_upstream`, but the cert's SAN is `hostname` instead of
/// `"localhost"`/the dynamic test IP. `dial_upstream`'s SNI/certificate
/// validation (W13) is keyed on the catalog entry's own declared
/// hostname -- never the address a resolver (real or, as in the
/// exemption tests below, a `FixedResolver`) actually hands back -- so a
/// test whose catalog entry legitimately names an in-cluster-shaped
/// hostname needs a cert that matches THAT name, not the dynamic test
/// IP `FixedResolver` is told to dial.
async fn ws_echo_upstream_with_hostname_san(
    hostname: &str,
) -> (SocketAddr, Arc<AtomicUsize>, CertificateDer<'static>) {
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec![hostname.to_string()]).unwrap();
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

    #[derive(Clone)]
    struct S {
        hits: Arc<AtomicUsize>,
    }

    async fn ws_handler(ws: WebSocketUpgrade, State(s): State<S>) -> impl IntoResponse {
        s.hits.fetch_add(1, Ordering::SeqCst);
        ws.on_upgrade(|mut socket| async move {
            while let Some(Ok(msg)) = socket.recv().await {
                if let Message::Text(text) = msg {
                    let _ = socket.send(Message::Text(text)).await;
                }
            }
        })
    }

    let state = S { hits: hits.clone() };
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
    (addr, hits, cert_der)
}

/// The positive half of the pair: a `.svc.cluster.local` hostname
/// resolving (via `connect::FixedResolver`, ignoring the entry's own
/// declared hostname entirely -- the exact seam `tests/proxy.rs`'s own
/// mixed-DNS-answer tests use) into an address this test separately
/// declares as `internal_ranges`-denied (a `/32` of the real address the
/// dedicated upstream above is bound to) must still upgrade -- spec W1's
/// "runs the same steps as `proxy_handler`" includes the exemption
/// the HTTP path's address policy already grants that same hostname
/// shape on the ordinary HTTP path.
#[tokio::test]
async fn a_cluster_local_hostname_resolving_into_a_denied_range_still_upgrades() {
    const HOSTNAME: &str = "fake-llm.kubeclaw-e2e.svc.cluster.local";
    let (upstream, hits, cert) = ws_echo_upstream_with_hostname_san(HOSTNAME).await;
    let denied_addr = SocketAddr::new(
        std::net::IpAddr::V4(local_non_loopback_ipv4()),
        upstream.port(),
    );
    let denied_range: ipnet::Ipv4Net = format!("{}/32", local_non_loopback_ipv4()).parse().unwrap();

    let entry = CatalogEntry {
        requests: None,
        id: "ws-cluster-local".to_string(),
        destination: Destination::Host {
            host: HOSTNAME.to_string(),
            port: upstream.port(),
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
        websocket: true,
    };
    let resolver: Arc<dyn kubeclaw_broker::connect::Resolver> =
        Arc::new(kubeclaw_broker::connect::FixedResolver(vec![denied_addr]));
    let broker =
        spawn_custom_ws_broker(vec![entry], vec![denied_range], resolver, vec![cert]).await;

    let (status, echoed) = ws_roundtrip(broker, "/ws-cluster-local/ws", None)
        .await
        .unwrap();

    assert_eq!(
        status, 101,
        "a .svc.cluster.local hostname must be exempt from the deny-list, even though it \
         resolved into a range this test declared denied"
    );
    assert_eq!(echoed.as_deref(), Some("hi"));
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// The negative half of the pair: the exact SAME resolved address and the
/// exact SAME declared-denied range, but a hostname that does NOT end in
/// `.svc.cluster.local` -- must still be refused, with an audit line.
/// The dial is never attempted here, so (unlike the positive test above)
/// this reuses the plain `ws_echo_upstream` -- its cert is irrelevant.
#[tokio::test]
async fn a_non_cluster_local_hostname_resolving_into_the_same_denied_range_is_refused() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits, _last_auth, _cert) = ws_echo_upstream().await;
    let denied_addr = SocketAddr::new(
        std::net::IpAddr::V4(local_non_loopback_ipv4()),
        upstream.port(),
    );
    let denied_range: ipnet::Ipv4Net = format!("{}/32", local_non_loopback_ipv4()).parse().unwrap();

    let entry = CatalogEntry {
        requests: None,
        id: "ws-not-cluster-local".to_string(),
        destination: Destination::Host {
            host: "fake-llm.example.com".to_string(),
            port: upstream.port(),
        },
        scheme: UpstreamScheme::Https,
        position: CredentialPosition::Header,
        base_url_envs: Default::default(),
        credential_ref: None,
        websocket: true,
    };
    let resolver: Arc<dyn kubeclaw_broker::connect::Resolver> =
        Arc::new(kubeclaw_broker::connect::FixedResolver(vec![denied_addr]));
    let broker = spawn_custom_ws_broker(vec![entry], vec![denied_range], resolver, vec![]).await;

    let (status, _) = ws_roundtrip(broker, "/ws-not-cluster-local/ws", None)
        .await
        .unwrap();

    assert_eq!(
        status, 403,
        "a non-.svc.cluster.local hostname resolving into a declared-denied range must still \
         be refused"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "upstream must never be dialed"
    );

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("entry=ws-not-cluster-local") && logged.contains("decision=denied"),
        "missing the deny-list refusal's audit line: {logged}"
    );
}
