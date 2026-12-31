//! Integration test: a real TLS upstream, a real broker HTTP server, a real
//! reqwest client acting as the workload. This is the only layer that can
//! prove the wire-level properties — that a client's own Authorization
//! header never reaches the upstream, that the broker's stamped
//! Authorization is what does, and that a rejected request never dials
//! upstream at all.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{body::Bytes, http::HeaderMap, http::Uri, response::IntoResponse, response::Json};
use base64::Engine;
use kubeclaw_broker::body_budget::BodyBudget;
use kubeclaw_broker::proxy::{build_router, build_router_with_budget, AppState, FileSecretStore};
use kubeclaw_broker::{
    Limits, Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, KeyRing, SecretRef,
    UpstreamScheme, VerifyingKeyRing,
};
use rcgen::CertifiedKey;

/// rustls 0.23 links both the `ring` and `aws-lc-rs` crypto backends
/// transitively (reqwest and axum-server pick different defaults), so the
/// process must install one explicitly before the first TLS connection or
/// every rustls call panics with an ambiguous-provider error. One `Once`
/// per test binary is enough.
fn ensure_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// A real, routable, non-loopback local IPv4 address for this host. Needed
/// because a `Range` entry's cidr can never fall inside the mandatory
/// deny-list (spec E6) -- which unconditionally includes `127.0.0.0/8`, no
/// matter what `internal_ranges` a caller of `into_servable` supplies -- so
/// the range tests below can't approve loopback the way `spawn_echo_upstream`
/// listens. `UdpSocket::connect` only performs a routing-table lookup; no
/// packet is actually sent, so this resolves an address without requiring
/// real network egress -- but it does require at least one outbound-capable
/// route to exist at all, which a fully network-isolated sandbox (e.g.
/// `--network=none`, loopback-only) doesn't have.
///
/// Cached behind a `OnceLock`, not recomputed per call: every call site
/// needs to agree on the exact same address (the catalog's declared cidr
/// and the URL a test dials against it must match).
///
/// I10: the decision resolves a Host entry's name through the injected resolver,
/// applies the same non-overridable `127.0.0.0/8` denial this function's own
/// doc above describes, unconditionally, to every address it returns, and
/// pins the checked list the client then dials. So every
/// `Destination::Host` fixture in this file that used to dial "localhost"
/// now dials this address instead, and this
/// function is no longer Range-only: the whole broker proxy suite (not just
/// the Range tests) now needs a real outbound-routable network interface to
/// run at all.
/// ponytail: a hardcoded private address would be simpler but isn't
/// portable across hosts/CI runners with different local interfaces.
fn local_non_loopback_ipv4() -> std::net::Ipv4Addr {
    static ADDR: std::sync::OnceLock<std::net::Ipv4Addr> = std::sync::OnceLock::new();
    *ADDR.get_or_init(|| {
        let socket = std::net::UdpSocket::bind("0.0.0.0:0")
            .expect("binding a UDP socket to an ephemeral port should never fail");
        socket.connect("8.8.8.8:80").expect(
            "this test needs at least one outbound-routable (non-loopback) network interface \
             -- the whole broker proxy suite in crates/broker/tests/proxy.rs cannot run in a \
             fully network-isolated sandbox (e.g. --network=none, loopback-only), because I10's \
             the address policy denies loopback unconditionally and every Host-entry fixture in \
             this file now dials this address instead of \"localhost\"",
        );
        match socket.local_addr().unwrap().ip() {
            std::net::IpAddr::V4(v4) => v4,
            std::net::IpAddr::V6(_) => panic!("expected an IPv4 local address"),
        }
    })
}

/// A minimal upstream that reports exactly what it received, so tests
/// assert on what the broker actually forwarded rather than trusting it.
///
/// `headers` mirrors every header name/value this handler actually
/// received, lowercased (the `http`/`axum` crates already normalize
/// `HeaderName::as_str()` to lowercase) -- fix round 1 (W15 spec review
/// finding 1): the request-leg half of `strip_hop_by_hop_and_ws_header_names`
/// wiring (`proxy.rs`'s `out_headers.remove` loop) had no wire-level
/// integration test; `authorization`/`body`/`query` alone can't prove
/// `Connection`/`Upgrade`/`Sec-WebSocket-*` never reached the upstream. A
/// header present more than once keeps only the last value seen -- fine for
/// this test double, since every fixture that reads `headers` here sets
/// each name at most once.
async fn echo_handler(uri: Uri, headers: HeaderMap, body: Bytes) -> Json<serde_json::Value> {
    let authorization = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let received_headers: serde_json::Map<String, serde_json::Value> = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                serde_json::Value::String(value.to_str().unwrap_or("").to_string()),
            )
        })
        .collect();
    Json(serde_json::json!({
        "authorization": authorization,
        "body": String::from_utf8_lossy(&body).to_string(),
        "query": uri.query(),
        "headers": received_headers,
    }))
}

/// Behaves exactly like `echo_handler` for an ordinary request (the
/// positive control every W15 hardening test needs), but replies `101`
/// for a distinct path (`/trigger-101`) -- the realistic shape of a
/// lenient/misconfigured upstream that answers *some* requests with `101`,
/// independent of whether the catalog entry dialing it opted into
/// `websocket`. Gated on the path rather than the incoming `Upgrade`
/// header: `proxy_handler`'s own W15 hardening strips `Upgrade`/
/// `Connection` from the outbound request before it ever reaches this
/// upstream (that's the request-leg half of the hardening under test), so
/// an incoming-header gate here would never fire.
async fn echo_or_101_handler(
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    if uri.path() == "/stream-3s" {
        // Response headers at once, then a body that takes three seconds to finish.
        let stream = futures_util::stream::unfold(0u8, |i| async move {
            if i == 6 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            Some((Ok::<_, std::io::Error>(Bytes::from_static(b"chunk;")), i + 1))
        });
        return axum::response::Response::builder()
            .status(200)
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
    }
    if uri.path() == "/declared-length" {
        // Declares a 10-byte length and has no body: right for a reply to HEAD.
        return axum::response::Response::builder()
            .status(200)
            .header(axum::http::header::CONTENT_LENGTH, "10")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    if uri.path() == "/short-body" {
        // Declares 100 bytes, sends 10, then the stream errors so the connection is cut.
        let stream = futures_util::stream::unfold(0u8, |i| async move {
            match i {
                0 => Some((Ok::<_, std::io::Error>(Bytes::from_static(b"0123456789")), 1)),
                1 => {
                    // Let the headers and the first chunk reach the broker before the cut.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    Some((Err(std::io::Error::other("upstream cut")), 2))
                }
                _ => None,
            }
        });
        return axum::response::Response::builder()
            .status(200)
            .header(axum::http::header::CONTENT_LENGTH, "100")
            .body(axum::body::Body::from_stream(stream))
            .unwrap();
    }
    if uri.path() == "/trigger-101" {
        return axum::response::Response::builder()
            .status(101)
            .header(axum::http::header::UPGRADE, "websocket")
            .header(axum::http::header::CONNECTION, "Upgrade")
            .body(axum::body::Body::empty())
            .unwrap();
    }
    echo_handler(uri, headers, body).await.into_response()
}

/// A real TLS upstream (self-signed cert). The broker's job under test is
/// to *originate* TLS to the upstream — a plaintext test double would skip
/// the exact code path (`https://` + rustls) that makes header stamping
/// safe without distributing a MITM CA (spec §5.1, §5.5).
///
/// Returns a hit counter alongside the address so tests proving a request
/// was *rejected* can assert the upstream was never dialed at all — a 400
/// produced after dialing upstream still leaked the request, and a
/// status-code-only assertion can't tell the difference.
async fn spawn_echo_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        cert.pem().into_bytes(),
        key_pair.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();

    // Bound to 0.0.0.0, not 127.0.0.1: this upstream must be reachable via
    // the discovered non-loopback address both every Host-based test entry
    // below and the Range-based tests dial (loopback itself can never be
    // approved -- I10's address policy denies it unconditionally, and
    // for the same reason it can never be an approved Range either -- see
    // `local_non_loopback_ipv4`).
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // Served on this listener, never released and bound again: a parallel test could take the port in between.
    listener.set_nonblocking(true).unwrap();

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_handler = hits.clone();
    let app = axum::Router::new()
        .fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
            let hits = hits_for_handler.clone();
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                echo_or_101_handler(uri, headers, body).await
            }
        })
        // The test upstream must not impose its own (2 MiB default) body limit: the body-limit tests send more.
        .layer(axum::extract::DefaultBodyLimit::disable());
    tokio::spawn(async move {
        axum_server::from_tcp_rustls(listener, config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    });
    // ponytail: fixed sleep instead of a readiness probe — fine for a test
    // upstream on loopback, upgrade to a retry loop if this ever flakes.
    tokio::time::sleep(Duration::from_millis(150)).await;
    (addr, hits)
}

/// A broker wired to the echo upstream: one credentialled route ("up")
/// whose real secret lives only in a temp-file-backed SecretStore, and one
/// passthrough route ("open") with no credential at all.
///
/// `with_range_entries` gates whether the catalog also gets the two
/// `Range`-based entries ("ranged", "ranged-credentialled"): building them
/// calls `local_non_loopback_ipv4()` an extra time each, which needs a real
/// outbound-routable network interface and panics without one -- but every
/// `Destination::Host` entry below now calls it too (I10's address policy
/// denies loopback unconditionally, so "localhost" no longer works as a
/// stand-in), so this function's own network requirement no longer depends
/// on `with_range_entries`; that flag now only controls whether the two
/// `Range` entries themselves are present.
async fn spawn_broker(
    upstream: SocketAddr,
    secret_dir: &std::path::Path,
    keyring: KeyRing,
    with_range_entries: bool,
) -> SocketAddr {
    spawn_broker_core(upstream, secret_dir, keyring, with_range_entries, |state| {
        let router = build_router(state.clone());
        (router, state)
    }, Limits::default())
    .await
}

/// The broker with the request limits shrunk to `limits`, its body budget handed back so a test can watch it, and
/// the socket's own peer address attached to every request (as the shipped listener does).
async fn spawn_limited(
    upstream: SocketAddr,
    secret_dir: &std::path::Path,
    keyring: KeyRing,
    limits: Limits,
) -> (SocketAddr, BodyBudget) {
    let budget = BodyBudget::new(&limits);
    let handed = budget.clone();
    let served_limits = limits.clone();
    let addr = spawn_broker_core(upstream, secret_dir, keyring, false, move |state| {
        let router = build_router_with_budget(state.clone(), &limits, budget);
        (router, state)
    }, served_limits)
    .await;
    (addr, handed)
}

async fn spawn_broker_core(
    upstream: SocketAddr,
    secret_dir: &std::path::Path,
    keyring: KeyRing,
    with_range_entries: bool,
    make_router: impl FnOnce(Arc<AppState>) -> (axum::Router, Arc<AppState>),
    limits: Limits,
) -> SocketAddr {
    let mut entries = vec![
        // Used by one test only, so the audit lines it counts are its own.
        pos_host_entry(
            "pos-json-once",
            upstream.port(),
            CredentialPosition::JsonBody {
                field: "api_key".into(),
            },
        ),
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "up".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "upstream-key".to_string(),
                key: "token".to_string(),
            }),
        },
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "open2".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        },
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "open".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        },
    ];
    if with_range_entries {
        entries.push(pos_range_entry(
            "ranged-pos-query",
            upstream.port(),
            CredentialPosition::Query {
                param: "api_key".into(),
            },
        ));
        entries.push(pos_range_entry(
            "ranged-pos-header",
            upstream.port(),
            CredentialPosition::NamedHeader {
                name: "X-Subscription-Token".into(),
            },
        ));
        entries.push(pos_range_entry(
            "ranged-pos-json",
            upstream.port(),
            CredentialPosition::JsonBody {
                field: "api_key".into(),
            },
        ));
        entries.push(CatalogEntry {
            requests: None,
            websocket: false,
            id: "ranged".to_string(),
            destination: Destination::Range {
                cidr: format!("{}/32", local_non_loopback_ipv4()),
                ports: vec![upstream.port()],
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        });
        entries.push(CatalogEntry {
            requests: None,
            websocket: false,
            id: "ranged-credentialled".to_string(),
            destination: Destination::Range {
                cidr: format!("{}/32", local_non_loopback_ipv4()),
                ports: vec![upstream.port()],
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "upstream-key".to_string(),
                key: "token".to_string(),
            }),
        });
        entries.push(
            // Same shape as "ranged-credentialled" (a credentialled Range
            // entry, so it has already passed token verification AND the
            // CIDR/port check before the secret-stamping block runs), but
            // `credential_ref.name` is a traversal segment like "bad-secret"
            // above, so `FileSecretStore::get` fails the lookup. Exists so a
            // test can confirm this still-security-relevant failure gets an
            // audit line (spec E11) even though it never dials upstream.
            CatalogEntry {
                requests: None,
                websocket: false,
                id: "ranged-credentialled-bad-secret".to_string(),
                destination: Destination::Range {
                    cidr: format!("{}/32", local_non_loopback_ipv4()),
                    ports: vec![upstream.port()],
                },
                scheme: UpstreamScheme::Https,
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: Some(SecretRef {
                    kind: "Secret".to_string(),
                    name: "..".to_string(),
                    key: "token".to_string(),
                }),
            },
        );
    }
    entries.push(
        // A deliberately misconfigured entry: `credential_ref.name` is
        // a traversal segment, so `FileSecretStore::get` rejects it
        // before touching the filesystem. Exists only so a test can
        // confirm the resulting error never reaches the client.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "bad-secret".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "..".to_string(),
                key: "token".to_string(),
            }),
        },
    );
    entries.push(
        // An OAuth2 token-exchange-shaped route: the real client secret
        // is stamped as a form field, never held by the caller.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "oauth-body".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Body {
                field: "client_secret".to_string(),
            },
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "oauth-client".to_string(),
                key: "secret".to_string(),
            }),
        },
    );
    entries.push(
        // Same real secret, stamped as HTTP Basic instead of a form
        // field — the other shape an OAuth2 token exchange can ask for.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "oauth-basic".to_string(),
            destination: Destination::Host {
                host: local_non_loopback_ipv4().to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Basic {
                username_field: "client_id".to_string(),
            },
            base_url_envs: Default::default(),
            credential_ref: Some(SecretRef {
                kind: "Secret".to_string(),
                name: "oauth-client".to_string(),
                key: "secret".to_string(),
            }),
        },
    );
    entries.push(
        // Coordinator ruling (Task 1 fix round 1, item 1): a `Tunnel` entry
        // reached over ordinary HTTP (no `Range`/`local_non_loopback_ipv4`
        // dependency, so this needs no `with_range_entries` gate) must be
        // refused as a pre-dial policy decision (403), never treated as a
        // failed upstream dial (502) -- see
        // `a_tunnel_entry_on_the_http_path_is_forbidden_and_never_dials`.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "tunnel-probe".to_string(),
            destination: Destination::Tunnel {
                tunnel_host: "localhost".to_string(),
                tunnel_port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        },
    );
    entries.push(
        // Risk 97 gap-closure (signed_webhook T3): a destination-less
        // `Verify` entry, reachable only via `POST /verify/{entry_id}`
        // (proxy.rs), never via the ordinary `/<id>/<path>` route -- see
        // `a_verify_entry_on_the_http_path_is_forbidden_and_never_dials`
        // and `a_verify_entry_accepts_a_correct_signature_over_real_http`.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "slack-verify".to_string(),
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
        },
    );
    entries.push(
        // I10: a Host entry whose configured host is a literal IPv4
        // address inside the declared internal-range deny-list.
        // A literal IP needs no DNS lookup, so this entry exercises the
        // decision's literal-host check (`dns_filter::literal_host_denied`),
        // not the resolve-and-filter step -- see
        // `a_host_entry_resolving_to_a_denied_address_is_forbidden_with_an_audit_line`.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "denied-internal".to_string(),
            destination: Destination::Host {
                host: "10.96.5.5".to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        },
    );
    entries.push(
        // I10: a Host entry whose configured host is a genuine hostname
        // ("localhost", not `.svc.cluster.local`-exempt) that resolves to
        // an address the deny-list rejects. Unlike "denied-internal" above,
        // this one IS a real hostname, so the decision resolves it and
        // filters the answer -- this is the resolve-and-filter half of I10,
        // not the literal-IP check.
        CatalogEntry {
            requests: None,
            websocket: false,
            id: "denied-hostname".to_string(),
            destination: Destination::Host {
                host: "localhost".to_string(),
                port: upstream.port(),
            },
            scheme: UpstreamScheme::Https,
            position: CredentialPosition::Header,
            base_url_envs: Default::default(),
            credential_ref: None,
        },
    );
    entries.push(pos_host_entry(
        "pos-header",
        upstream.port(),
        CredentialPosition::NamedHeader {
            name: "X-Subscription-Token".into(),
        },
    ));
    entries.push(pos_host_entry(
        "pos-query",
        upstream.port(),
        CredentialPosition::Query {
            param: "api_key".into(),
        },
    ));
    entries.push(pos_host_entry(
        "pos-json",
        upstream.port(),
        CredentialPosition::JsonBody {
            field: "api_key".into(),
        },
    ));
    // A closed port: a connection error whose reqwest Display would embed the stamped URL.
    let dead_port = kubeclaw_broker::envoy::testkit::closed_port();
    entries.push(pos_host_entry(
        "pos-query-dead",
        dead_port,
        CredentialPosition::Query {
            param: "api_key".into(),
        },
    ));
    let catalog = Catalog { entries };
    // "203.0.113.0/24" (RFC 5737 TEST-NET-3) satisfies validate_ranges'
    // fail-closed "a Range entry needs a declared internal range" guard,
    // unrelated to the range under test. "10.96.0.0/12" is what makes the
    // "denied-internal" entry above actually get denied -- matches this
    // project's own minikube service CIDR convention (broker.yaml's
    // KUBECLAW_INTERNAL_RANGES). "denied-hostname" above is denied by the
    // unconditional, non-overridable `127.0.0.0/8` loopback rule instead,
    // regardless of either declared range.
    let internal_ranges: Vec<ipnet::Ipv4Net> = vec![
        "203.0.113.0/24".parse().unwrap(),
        "10.96.0.0/12".parse().unwrap(),
    ];
    let catalog = catalog
        .into_servable(&internal_ranges, None)
        .expect("test catalog's Range entries should pass validate_ranges");
    let (http_builder, static_pins) =
        kubeclaw_broker::proxy::hardened_client_builder_pinned(&internal_ranges, None);
    let state = Arc::new(AppState {
        catalog,
        keyring,
        secrets: Arc::new(FileSecretStore {
            base_dir: secret_dir.to_path_buf(),
        }),
        // Starts from the same `.redirect(Policy::none())`/`.no_proxy()`
        // builder the shipped binary uses (`kubeclaw-broker.rs`'s
        // `build_http_client`), so there is exactly one definition of spec
        // E14's two settings, not a hand-built test client that could
        // silently drift from what production actually ships.
        http: http_builder
            // Trusting only our own freshly-minted, test-only self-signed
            // cert — never a production setting.
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap(),
        static_pins,
        // This helper's tests never issue a CONNECT, so these four fields
        // are never exercised here -- Task 3's own `connect_tests` module
        // below spawns its broker via `connect::spawn_test_broker` instead,
        // which builds a state that does exercise them.
        internal_ranges,
        api_server: None,
        resolver: Arc::new(kubeclaw_broker::connect::TokioResolver),
        tunnel_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        tunnel_idle_timeout: kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        // This file's tests never exercise the WS branch -- see the
        // `ws_tls_config` field's own doc comment on why an empty root
        // store is irrelevant to every test here: the same
        // `danger_accept_invalid_certs` shortcut used for `http` above
        // already covers this harness's own self-signed-TLS upstream.
        ws_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        public_connect_concurrency: Arc::new(kubeclaw_broker::connect::TunnelConcurrency::default()),
        ws_tls_config: kubeclaw_broker::websocket::client_config_with_roots(
            rustls::RootCertStore::empty(),
        ),
        dynamic: None,
        public: None,
        job_gate: Arc::new(kubeclaw_broker::decision::JobGate::test_bypass()),
    });
    let (router, state) = make_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker_addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (_trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
        kubeclaw_broker::serve::run(listener, state, router, Arc::new(limits), shutdown)
            .await
            .unwrap();
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    broker_addr
}

fn secret_ref_up() -> Option<SecretRef> {
    Some(SecretRef {
        kind: "Secret".to_string(),
        name: "upstream-key".to_string(),
        key: "token".to_string(),
    })
}

fn pos_host_entry(id: &str, port: u16, position: CredentialPosition) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        websocket: false,
        id: id.to_string(),
        destination: Destination::Host {
            host: local_non_loopback_ipv4().to_string(),
            port,
        },
        scheme: UpstreamScheme::Https,
        position,
        base_url_envs: Default::default(),
        credential_ref: secret_ref_up(),
    }
}

fn pos_range_entry(id: &str, port: u16, position: CredentialPosition) -> CatalogEntry {
    CatalogEntry {
        requests: None,
        destination: Destination::Range {
            cidr: format!("{}/32", local_non_loopback_ipv4()),
            ports: vec![port],
        },
        ..pos_host_entry(id, port, position)
    }
}

fn write_upstream_secret(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("upstream-key")).unwrap();
    std::fs::write(
        dir.join("upstream-key").join("token"),
        "s3cr3t-upstream-key",
    )
    .unwrap();
    std::fs::create_dir_all(dir.join("oauth-client")).unwrap();
    std::fs::write(dir.join("oauth-client").join("secret"), "the-real-secret").unwrap();
    std::fs::create_dir_all(dir.join("broker-credentials")).unwrap();
    std::fs::write(
        dir.join("broker-credentials").join("slack-signing-secret"),
        "v0-slack-signing-secret",
    )
    .unwrap();
}

/// Mints a token authorizing `credential_id` and POSTs `form_body` (a raw
/// `application/x-www-form-urlencoded` body) through the broker at
/// `route`. Returns the upstream's echoed JSON — `body` is the exact bytes
/// the broker forwarded, so tests assert on what actually got stamped
/// rather than trusting the broker's status code alone.
async fn post_form_through_broker(
    broker: SocketAddr,
    keyring: &KeyRing,
    credential_id: &str,
    route: &str,
    form_body: &str,
) -> (reqwest::StatusCode, serde_json::Value) {
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId(credential_id.to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/{route}"))
        .header("x-kubeclaw-token", token)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(form_body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let echoed: serde_json::Value = resp.json().await.unwrap();
    (status, echoed)
}

#[tokio::test]
async fn credentialled_route_stamps_the_real_secret_and_discards_client_auth() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());

    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", token)
        // The workload never held the real secret; this header proves it
        // couldn't smuggle a substitute past the broker either.
        .header(
            "authorization",
            "Bearer client-supplied-and-must-be-discarded",
        )
        .body("hello upstream")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["authorization"], "Bearer s3cr3t-upstream-key");
    assert_eq!(echoed["body"], "hello upstream");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// `Catalog::route` only ever sees `uri.path()`; nothing about it knows
/// about a query string. That's fine as long as the query is still
/// reattached when the upstream URL is built — otherwise every upstream
/// API call using pagination, a version flag, or a streaming toggle breaks
/// on its very first request. Assert on what the upstream actually
/// received, not just that the broker returned 200.
#[tokio::test]
async fn query_string_is_forwarded_to_upstream_intact() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());

    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages?beta=true&limit=10"))
        .header("x-kubeclaw-token", token)
        .body("hello upstream")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["query"], "beta=true&limit=10");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// The query is forwarded via a verbatim `push_str`, which is structurally
/// byte-preserving — but assert it directly rather than relying on the
/// mechanism: a future refactor to a URL-builder API (which re-encodes by
/// design) would silently mangle already-percent-encoded query bytes, and
/// `beta=true&limit=10` alone (no reserved/escaped bytes) wouldn't catch
/// that regression.
#[tokio::test]
async fn percent_encoded_query_bytes_survive_verbatim() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());

    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let query = "q=hello%20world&path=a%2Fb";
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages?{query}"))
        .header("x-kubeclaw-token", token)
        .body("hello upstream")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["query"], query);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// A misconfigured catalog entry (secret ref name is a traversal segment)
/// must fail with a generic body — the whole point of rejecting before the
/// filesystem read is defeated if the rejection's own error message then
/// hands the workload the secret ref it was never supposed to see. No
/// secret *value* is ever in play here (the read never happens), but the
/// ref name/key is reconnaissance material about the catalog.
#[tokio::test]
async fn misconfigured_secret_ref_does_not_leak_into_the_client_response() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("bad-secret".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/bad-secret/v1/messages"))
        .header("x-kubeclaw-token", token)
        .body("hello")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body = resp.text().await.unwrap();
    assert_eq!(body, "secret unavailable");
    assert!(
        !body.contains(".."),
        "client-visible body must not contain the secret ref's name: {body:?}"
    );
}

#[tokio::test]
async fn token_without_the_requested_credential_is_forbidden() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());

    let keyring = KeyRing::generate("k1");
    // Valid signature, valid expiry — but it never lists "up". Fail closed,
    // not fail open: a token proves identity, not blanket trust.
    let token = keyring
        .mint(
            "test-workload",
            "user:mallory",
            &[CredentialId("some-other-credential".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", token)
        .body("hello")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    // Fail closed means the upstream is never even dialed.
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn missing_token_on_a_credentialled_route_is_unauthorized() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .body("hello")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn expired_token_on_a_credentialled_route_is_rejected() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(0),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    // exp is truncated to whole seconds and verify() uses zero leeway; sleep
    // past the second boundary so "now > exp" is unambiguous.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", token)
        .body("hello")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn passthrough_route_stamps_nothing_and_needs_no_token() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap(); // deliberately empty: no secret to read
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/open/whatever"))
        .header("authorization", "Bearer client-tries-to-smuggle-this")
        .body("hi")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["authorization"], serde_json::Value::Null);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// A relayed reply keeps the upstream's `Content-Length`: a client of a streamed download (a run file export through the
/// `kubeclaw-gateway` passthrough) learns the size up front and sees a short body as a short body, not a clean end.
#[tokio::test]
async fn a_relayed_reply_keeps_the_upstream_content_length() {
    let (upstream, _) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/open/whatever"))
        .body("hi")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert!(resp.headers().get("transfer-encoding").is_none(), "{:?}", resp.headers());
    let declared = resp.content_length().expect("the upstream's Content-Length is relayed");
    let body = resp.bytes().await.unwrap();
    assert_eq!(declared, body.len() as u64);
}

/// A TLS upstream that answers every request with the fixed bytes `reply`, written verbatim (a stock HTTP server would
/// not emit a 204 that carries a `Content-Length`).
async fn spawn_raw_upstream(reply: &'static [u8]) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let key = rustls::pki_types::PrivateKeyDer::try_from(key_pair.serialize_der()).unwrap();
    let config = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert.der().clone()], key)
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else { return };
                let mut seen = Vec::new();
                let mut buf = [0u8; 1024];
                while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => seen.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls.write_all(reply).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    addr
}

/// A reply to HEAD keeps the length the upstream declared, with no body (RFC 9110 section 9.3.2).
#[tokio::test]
async fn a_head_reply_keeps_the_declared_content_length_and_has_no_body() {
    let (upstream, _) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;

    let resp = reqwest::Client::new()
        .head(format!("http://{broker}/open/declared-length"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.headers().get("content-length").map(|v| v.to_str().unwrap()), Some("10"));
    assert!(resp.bytes().await.unwrap().is_empty());
}

/// An upstream that declares more bytes than it sends and then ends must not look like a complete download: the
/// verified run file export relies on a short body being an error at the client, not a clean end.
#[tokio::test]
async fn an_upstream_that_ends_short_of_its_declared_length_is_detectable_by_the_client() {
    let (upstream, _) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/open/short-body"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(resp.content_length(), Some(100));
    let read = resp.bytes().await;
    assert!(read.is_err(), "a truncated body must surface as a read error, got {read:?}");
}

/// RFC 9110 section 8.6: a 204 carries no `Content-Length`, even when the upstream sent one.
#[tokio::test]
async fn a_204_reply_never_carries_a_content_length() {
    let upstream =
        spawn_raw_upstream(b"HTTP/1.1 204 No Content\r\nContent-Length: 10\r\nConnection: close\r\n\r\n").await;
    let dir = tempfile::tempdir().unwrap();
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/open/anything"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::NO_CONTENT);
    assert!(resp.headers().get("content-length").is_none(), "{:?}", resp.headers());
}

/// `GET /keys` is the one route a T2 capability — which can reach the
/// broker and nothing else — is meant to call: it needs the broker's public
/// verification keys to check identity tokens, and must never receive
/// signing material. Reuses `spawn_broker`'s full setup (upstream + catalog)
/// even though this route never touches either, for the same TLS-broker
/// stack every other test in this file exercises.
#[tokio::test]
async fn the_key_endpoint_publishes_public_keys_and_never_the_signing_key() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());

    let keyring = KeyRing::generate("k1");
    let minted_identity_token = keyring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let body: serde_json::Value = reqwest::Client::new()
        .get(format!("http://{broker}/keys"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !body.to_string().contains("signing"),
        "the published key set must never include signing material: {body}"
    );
    // Positive control: a token minted by the live ring verifies against the
    // PUBLISHED key set, so the assertion above is not passing on an empty body.
    let published: VerifyingKeyRing = serde_json::from_value(body).unwrap();
    assert!(published
        .verify_identity(&minted_identity_token, "rag")
        .is_ok());
}

/// `GET /healthz` (#11): 200 "ok" with no token, ahead of the catch-all proxy fallback.
#[tokio::test]
async fn healthz_answers_ok_without_a_token() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/healthz"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "ok");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "must not reach any upstream"
    );
}

/// Sends a request with a literal, unnormalized request-target over a raw
/// TCP connection. `reqwest` (via the `url` crate) normalizes dot segments
/// — including percent-encoded ones — while *parsing* the URL passed to
/// `.post(...)`, before a single byte goes on the wire; a test that built
/// its request through `reqwest::Client::post(format!("...{path}"))` would
/// therefore never actually transmit a literal `..`, and would prove
/// nothing about the broker's own check. This bypasses that client-side
/// normalization to exercise the exact bytes a hostile client could send.
async fn raw_get_status(addr: SocketAddr, raw_target: &str, token: &str) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let body = "hello";
    let request = format!(
        "POST {raw_target} HTTP/1.1\r\nHost: 127.0.0.1\r\nx-kubeclaw-token: {token}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    // Note: deliberately no `stream.shutdown()` after the write — half-closing
    // the write side here causes some platforms to tear down the whole
    // socket before the server's response arrives. `Connection: close` plus
    // a correct `Content-Length` is enough for the server to respond and
    // close on its own.
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    let resp = String::from_utf8_lossy(&resp);
    let status_line = resp.lines().next().expect("a response status line");
    status_line
        .split_whitespace()
        .nth(1)
        .expect("a status code in the status line")
        .parse()
        .expect("status code should be numeric")
}

/// Path traversal must be rejected before any upstream connection, for
/// every form that could smuggle a `..` segment past a naive check: bare,
/// percent-encoded (either case), and a `/`-smuggling encoded segment. A
/// legitimate path merely containing ".." as a substring of a segment must
/// still go through.
#[tokio::test]
async fn path_traversal_is_rejected_without_dialing_upstream() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let rejected_targets = [
        "/up/../secret",
        "/up/..",
        "/up/%2e%2e/secret",
        "/up/%2E%2E/secret",
        "/up/a%2f..%2fsecret",
    ];
    for target in rejected_targets {
        let status = raw_get_status(broker, target, &token).await;
        assert_eq!(status, 400, "target {target} should be rejected with 400");
    }
    // None of the rejected requests dialed the upstream.
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    // A legitimate path containing ".." as a substring of a segment, not as
    // a whole segment, must still be forwarded normally.
    let status = raw_get_status(broker, "/up/v1/a..b", &token).await;
    assert_eq!(status, 200);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    // A `..` inside the *query string* is not a path segment and must not
    // trip the traversal guard — the check runs on `upstream_path` only,
    // never on `uri.query()`. This proves the guard doesn't over-reject
    // (and, together with `query_string_is_forwarded_to_upstream_intact`,
    // that a query can't be used to sneak a traversal segment past it: the
    // query is forwarded as opaque bytes, never parsed as part of the path).
    let status = raw_get_status(broker, "/up/v1/messages?a=..&b=%2e%2e", &token).await;
    assert_eq!(status, 200);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

/// M2c: the first real `Body`-position credential (an OAuth2 token
/// exchange's `client_secret` form field). The upstream echoes the exact
/// form body it received, so the assertion is on the wire, not on trust in
/// the broker's status code.
#[tokio::test]
async fn body_position_stamps_the_secret_as_a_form_field() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let (status, echoed) = post_form_through_broker(
        broker,
        &keyring,
        "oauth-body",
        "oauth-body/token",
        "grant_type=authorization_code",
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::OK);
    let body = echoed["body"].as_str().unwrap();
    assert!(
        body.contains("client_secret=the-real-secret"),
        "the secret must be stamped into the form body: {body}"
    );
    assert!(
        body.contains("grant_type=authorization_code"),
        "the caller's own fields must survive stamping: {body}"
    );
}

/// The other OAuth2 shape: the secret as `Authorization: Basic
/// base64(client_id:client_secret)`, with the (non-secret) client id read
/// from the caller's own form body.
#[tokio::test]
async fn basic_position_stamps_an_http_basic_header() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let (status, echoed) = post_form_through_broker(
        broker,
        &keyring,
        "oauth-basic",
        "oauth-basic/token",
        "client_id=the-client-id&grant_type=authorization_code",
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::OK);
    let auth = echoed["authorization"]
        .as_str()
        .expect("must set Authorization");
    assert!(
        auth.starts_with("Basic "),
        "must be Basic, not Bearer: {auth}"
    );
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(auth.trim_start_matches("Basic "))
        .unwrap();
    assert_eq!(
        String::from_utf8(decoded).unwrap(),
        "the-client-id:the-real-secret"
    );
}

/// The most important test in this file: a caller must not be able to
/// influence the stamped credential. If a compromised adapter could pick
/// its own `client_secret`, the broker's stamping would be decorative.
#[tokio::test]
async fn a_client_supplied_secret_field_is_stripped_before_stamping() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let (status, echoed) = post_form_through_broker(
        broker,
        &keyring,
        "oauth-body",
        "oauth-body/token",
        "grant_type=authorization_code&client_secret=attacker-chosen",
    )
    .await;

    assert_eq!(status, reqwest::StatusCode::OK);
    let body = echoed["body"].as_str().unwrap();
    assert!(
        !body.contains("attacker-chosen"),
        "a caller-supplied value for the stamped field must be discarded: {body}"
    );
    assert!(
        body.contains("client_secret=the-real-secret"),
        "and replaced with the real one: {body}"
    );
}

/// Binding constraint: the secret must never reach a log line, in either a
/// success or a failure path. `LOG_LINES` mirrors every line
/// `opaque_error` has ever written (see its doc comment for why this isn't
/// OS-level stderr capture: `cargo test`'s default output capture eats
/// `eprintln!` before it reaches the fd, verified empirically). The
/// positive control -- asserting the response actually carries the real
/// secret -- is what stops this from passing on a request that silently
/// did nothing.
#[tokio::test]
async fn the_secret_never_appears_in_a_log_line_or_an_error() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let (status, echoed) = post_form_through_broker(
        broker,
        &keyring,
        "oauth-body",
        "oauth-body/token",
        "grant_type=authorization_code",
    )
    .await;

    // Positive control: the request DID succeed and DID use the real
    // secret, so the log assertion below isn't passing on an empty run.
    assert_eq!(status, reqwest::StatusCode::OK);
    let body = echoed["body"].as_str().unwrap();
    assert!(
        body.contains("client_secret=the-real-secret"),
        "positive control failed -- request never actually used the secret: {body}"
    );

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        !logged.contains("the-real-secret"),
        "secret leaked into a log line: {logged}"
    );
}

#[tokio::test]
async fn range_request_with_no_token_is_unauthorized() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{}:{}/status",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// Auth must be checked *before* destination resolution (spec E4/module
/// doc): an unauthenticated caller gets the exact same rejection whether
/// the `<ip>:<port>` it named is inside the approved range or wildly
/// outside it. If the ordering were flipped, a valid-but-unauthenticated
/// destination would fail auth (401) while an invalid one would fail
/// destination resolution first (403) -- and that status-code difference
/// alone would let an unauthenticated caller probe which addresses/ports an
/// entry's range approves, without ever presenting a token.
#[tokio::test]
async fn an_unauthenticated_caller_cannot_distinguish_a_valid_destination_from_an_invalid_one() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    let valid = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{}:{}/status",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .send()
        .await
        .unwrap();
    let invalid = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/10.0.0.1:{}/status",
            upstream.port()
        ))
        .send()
        .await
        .unwrap();

    assert_eq!(valid.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        valid.status(),
        invalid.status(),
        "an unauthenticated caller must not be able to tell a valid destination from an invalid one"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn range_request_with_a_token_naming_another_entry_is_forbidden() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:mallory",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{}:{}/status",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// Proves the verify/stamp split did not cross the wires: a Range entry
/// with no credential_ref requires a valid token (verified above) but
/// stamps nothing -- the caller's own absent Authorization stays absent.
#[tokio::test]
async fn a_valid_range_token_is_allowed_and_stamps_nothing() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{}:{}/status",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["authorization"], serde_json::Value::Null);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

/// The other half of the split: a Range entry that DOES carry a
/// credential_ref both requires the token AND stamps the real secret.
#[tokio::test]
async fn a_credentialled_range_entry_requires_a_token_and_stamps_the_secret() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged-credentialled".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged-credentialled/{}:{}/status",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["authorization"], "Bearer s3cr3t-upstream-key");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_out_of_range_or_disallowed_port_destination_is_rejected_before_dialing() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), true).await;

    // Out of range: 10.0.0.1 is not inside the approved /32.
    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/10.0.0.1:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // In range, wrong port: nothing listens on port 1 here, but it must be
    // refused before ever trying to dial it.
    let resp2 = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{}:1/status",
            local_non_loopback_ipv4()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp2.status(), reqwest::StatusCode::FORBIDDEN);

    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// Coordinator ruling (Task 1 fix round 1, item 1): the `Destination::Tunnel`
/// arm in `proxy_handler`'s dial-resolution match is a pre-dial policy
/// refusal -- the same category as the Range-entry destination-rejected arm
/// just above it in `proxy.rs` -- not a failed-upstream-dial signal, so it
/// must answer 403, never 502 (502 is reserved in this file for a dial that
/// was actually attempted and failed). A `Tunnel` entry needs no token
/// (`auth_required()` is false for it), so this request is anonymous and
/// still must be refused before ever reaching the upstream.
#[tokio::test]
async fn a_tunnel_entry_on_the_http_path_is_forbidden_and_never_dials() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/tunnel-probe/v1/messages"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// Risk 97 gap-closure (signed_webhook T3): same property as the Tunnel
/// test above, for a `Verify` entry -- never reachable via the ordinary
/// `/<id>/<path>` route, over a real network round trip.
#[tokio::test]
async fn a_verify_entry_on_the_http_path_is_forbidden_and_never_dials() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let token = keyring
        .mint(
            "coordinator",
            "coordinator",
            &[CredentialId("slack-verify".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/slack-verify/anything"))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

/// Risk 97 gap-closure (signed_webhook T3): `POST /verify/{entry_id}` over a
/// real network round trip -- a correctly-signed message is accepted
/// (positive control for the wrong-signature test below), the upstream is
/// never dialed (a `Verify` entry has none to dial), and the secret itself
/// never appears in the response.
#[tokio::test]
async fn a_verify_entry_accepts_a_correct_signature_over_real_http() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let token = keyring
        .mint(
            "coordinator",
            "coordinator",
            &[CredentialId("slack-verify".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let message = b"v0:1700000000:{\"ok\":true}";
    let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(b"v0-slack-signing-secret").unwrap();
    use hmac::Mac;
    mac.update(message);
    let sig: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/verify/slack-verify"))
        .header("x-kubeclaw-token", &token)
        .json(&serde_json::json!({
            "message": base64::engine::general_purpose::STANDARD.encode(message),
            "signature": sig,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["valid"], true);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a Verify entry has no upstream -- it must never be dialed"
    );

    // Wrong signature, same everything else: still 200, but valid: false.
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/verify/slack-verify"))
        .header("x-kubeclaw-token", &token)
        .json(&serde_json::json!({
            "message": base64::engine::general_purpose::STANDARD.encode(message),
            "signature": "00".repeat(32),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["valid"], false);
}

/// Spec E11: one audit line per allowed request, naming the principal,
/// entry id and destination -- never a body.
#[tokio::test]
async fn the_audit_line_names_principal_entry_and_destination_with_no_body() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;
    let dest_ip = local_non_loopback_ipv4();

    let resp = reqwest::Client::new()
        .post(format!(
            "http://{broker}/ranged/{dest_ip}:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .body("a body that must never appear in the audit line")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=user:alice"),
        "missing principal: {logged}"
    );
    assert!(
        logged.contains("entry=ranged"),
        "missing entry id: {logged}"
    );
    assert!(
        logged.contains(&format!("dest={dest_ip}:{}", upstream.port())),
        "missing destination: {logged}"
    );
    assert!(
        !logged.contains("a body that must never appear"),
        "body leaked into the audit line: {logged}"
    );
}

/// R-G1-1 follow-up to the token-verification refactor (spec-compliance review of the
/// verify_capability_token/strip_inbound_auth_headers refactor): a `Host`
/// entry's token-verification denial (missing/invalid/expired/wrong-
/// entry) must get the same audit line a `Range` entry's does -- every
/// other `Host`-path denial already gets one (the literal-IP deny-list
/// check, the leaked-101 check), so a bad token being the one silent
/// exception was a gap, not a deliberate asymmetry. Positive control in
/// the same test: a valid token against the same entry still produces
/// its ordinary "allowed" line.
#[tokio::test]
async fn a_bad_token_on_a_host_entry_produces_a_denied_audit_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let dest_host = local_non_loopback_ipv4();
    // Valid signature, valid expiry -- but names a credential other than
    // "up", same shape as `token_without_the_requested_credential_is_forbidden`.
    let bad_token = keyring
        .mint(
            "test-workload",
            "user:mallory",
            &[CredentialId("some-other-credential".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let good_token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("up".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", bad_token)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=user:mallory"),
        "missing principal: {logged}"
    );
    assert!(logged.contains("entry=up"), "missing entry id: {logged}");
    assert!(
        logged.contains(&format!("dest={dest_host}:{}", upstream.port())),
        "missing destination: {logged}"
    );
    assert!(
        logged.contains("decision=denied"),
        "missing denied decision: {logged}"
    );

    // Positive control: a valid token against the same entry still
    // produces the ordinary "allowed" line, unaffected by the fix above.
    let lines_before_allowed = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", good_token)
        .body("hello")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let logged_allowed: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before_allowed..]
        .join("\n");
    assert!(
        logged_allowed.contains("principal=user:alice"),
        "missing principal: {logged_allowed}"
    );
    assert!(
        logged_allowed.contains("decision=allowed"),
        "missing allowed decision: {logged_allowed}"
    );
}

/// Coordinator ruling (Tasks 2+3 fix round 1, item 1; extended in the
/// Tasks 2+3 review's fix round): `principal` comes straight from a JWT
/// `sub` claim, which `token.rs` places no charset constraint on. A
/// hostile `sub` carrying a literal newline plus fake `entry=`/`decision=`
/// tokens (space-separated, exactly how the real fields are formatted)
/// must not be able to split the one audit line `audit_line` writes into
/// two records, or inject what looks like extra same-line `key=value`
/// fields ahead of the real, trusted `entry`/`dest`/`decision` fields the
/// broker itself appends afterward.
#[tokio::test]
async fn a_hostile_principal_cannot_forge_an_audit_record_or_field() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    // A real newline, not an escaped one -- this is what a hostile `sub`
    // claim would carry on the wire, exactly as `token.rs` would accept
    // it -- followed by a space-separated, fake `entry=`/`decision=` pair
    // shaped exactly like the trusted fields `audit_line` appends itself.
    let hostile_sub = "mallory\ndecision=allow entry=fake decision=allowed";
    let token = keyring
        .mint(
            "test-workload",
            hostile_sub,
            &[CredentialId("ranged".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;
    let dest_ip = local_non_loopback_ipv4();

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{dest_ip}:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let new_lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .to_vec();
    // `LOG_LINES` is one process-wide static shared by every concurrently
    // running `#[tokio::test]` in this binary, so `new_lines` can contain
    // other tests' audit lines interleaved with this one -- filter down to
    // the line(s) naming this request's own destination, which carries this
    // test's own freshly OS-assigned ephemeral port and so cannot collide
    // with another test's.
    let dest_marker = format!("dest={dest_ip}:{}", upstream.port());
    let matching: Vec<&String> = new_lines
        .iter()
        .filter(|l| l.contains(&dest_marker))
        .collect();
    // Sanity check, not the discriminating assertion: `LOG_LINES` is a
    // `Vec<String>` and `audit_line` pushes to it exactly once per call
    // regardless of what the line contains, so `matching.len() == 1` would
    // hold even if escaping were never applied -- it only confirms the
    // destination marker used to filter above is unique enough to isolate
    // this request's own entry from other concurrently running tests'
    // lines. The assertion that actually discriminates escaped from
    // unescaped output is `!line.contains('\n')` below: an unescaped
    // hostile principal would leave a literal embedded newline in `line`.
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one audit line naming this request's destination: {new_lines:?}"
    );
    let line = matching[0];

    // No literal control character reached the line at all.
    assert!(
        !line.contains('\n') && !line.contains('\r'),
        "a literal control character reached the audit line: {line:?}"
    );
    // The hostile value is still present, just escaped (proving the escape
    // ran -- not that the field was dropped or replaced). Every `=` and
    // space inside the hostile principal is escaped too, so the fake
    // `entry=`/`decision=` pair reads as part of one opaque principal
    // value, not as extra same-line fields.
    assert!(
        line.contains("principal=mallory\\ndecision\\=allow\\ entry\\=fake\\ decision\\=allowed"),
        "expected the escaped hostile principal verbatim: {line}"
    );
    // The real, trusted fields the broker itself appends after `principal`
    // are exactly what they should be, in order, at the end of the line --
    // the embedded fake `entry=`/`decision=` tokens ahead of them were not
    // mistaken for the real fields.
    assert!(
        line.ends_with(&format!(
            "workload=test-workload entry=ranged dest={dest_ip}:{} decision=allowed reason=-",
            upstream.port()
        )),
        "the real entry/dest/decision fields were not the ones at the end of the line: {line}"
    );
}

/// Coordinator ruling (Tasks 2+3 fix round 1, item 2, spec E11): denials are
/// the security-relevant event for a containment feature ("did anything try
/// to reach the database"), so a Range request denied for a missing token
/// still gets an audit line, not just an allowed one.
#[tokio::test]
async fn a_range_request_denied_for_a_missing_token_is_audited() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;
    let dest_ip = local_non_loopback_ipv4();

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/{dest_ip}:{}/status",
            upstream.port()
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=anonymous"),
        "missing principal: {logged}"
    );
    assert!(
        logged.contains("entry=ranged"),
        "missing entry id: {logged}"
    );
    assert!(
        logged.contains(&format!("dest={dest_ip}:{}", upstream.port())),
        "missing attempted destination: {logged}"
    );
    assert!(
        logged.contains("decision=denied"),
        "missing denial decision: {logged}"
    );
}

/// Same ruling as above, for the other named path: a Range request denied
/// because the destination it named is outside the approved range must
/// also be audited -- even though the caller presented a perfectly valid
/// token, this is exactly the "did anything try to reach an unapproved
/// address" signal the operator needs.
#[tokio::test]
async fn a_range_request_denied_for_an_invalid_destination_is_audited() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;

    // Out of range: 10.0.0.1 is not inside the approved /32.
    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged/10.0.0.1:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=user:alice"),
        "missing principal: {logged}"
    );
    assert!(
        logged.contains("entry=ranged"),
        "missing entry id: {logged}"
    );
    assert!(
        logged.contains(&format!("dest=10.0.0.1:{}", upstream.port())),
        "missing attempted destination: {logged}"
    );
    assert!(
        logged.contains("decision=denied"),
        "missing denial decision: {logged}"
    );
}

/// Item 1 follow-up (whole-branch review, "audit coverage for credentialled
/// Range entries"): a credentialled Range entry that has already passed
/// token verification AND the CIDR/port check, but then fails inside the
/// secret-stamping block (here: `FileSecretStore::get` rejecting a
/// traversal `credential_ref.name`), must still get an audit line -- spec
/// E11 says every request resolving to a Range entry gets one, regardless
/// of outcome, because for a containment feature the denials are the
/// security-relevant events. Before this fix, this path returned an
/// `opaque_error` with no `audit_line` call at all.
#[tokio::test]
async fn a_credentialled_range_entry_with_a_failing_secret_lookup_is_denied_and_audited() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    // Deliberately do NOT write the upstream secret -- irrelevant here since
    // the entry's `credential_ref.name` ("..") is rejected before the
    // filesystem is ever touched, but keeps this test honest about what it's
    // exercising.
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged-credentialled-bad-secret".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;
    let dest_ip = local_non_loopback_ipv4();

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged-credentialled-bad-secret/{dest_ip}:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    // Wire response is unchanged by this fix: still an opaque 502, still no
    // interpolated detail, still never dials upstream.
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_GATEWAY);
    let body = resp.text().await.unwrap();
    assert_eq!(body, "secret unavailable");
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=user:alice"),
        "missing principal: {logged}"
    );
    assert!(
        logged.contains("entry=ranged-credentialled-bad-secret"),
        "missing entry id: {logged}"
    );
    assert!(
        logged.contains(&format!("dest={dest_ip}:{}", upstream.port())),
        "missing attempted destination: {logged}"
    );
    assert!(
        logged.contains("decision=denied"),
        "missing denial decision: {logged}"
    );
}

/// Positive control for the test above: the same credentialled-Range shape,
/// but with a secret lookup that succeeds, must still get exactly one audit
/// line -- this time `decision=allowed`. Differs from the failing-lookup
/// test only in whether the secret store finds the secret.
#[tokio::test]
async fn a_credentialled_range_entry_with_a_working_secret_is_audited_as_allowed() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let token = keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId("ranged-credentialled".to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let broker = spawn_broker(upstream, dir.path(), keyring, true).await;
    let dest_ip = local_non_loopback_ipv4();

    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged-credentialled/{dest_ip}:{}/status",
            upstream.port()
        ))
        .header("x-kubeclaw-token", token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let logged: String = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .join("\n");
    assert!(
        logged.contains("principal=user:alice"),
        "missing principal: {logged}"
    );
    assert!(
        logged.contains("entry=ranged-credentialled"),
        "missing entry id: {logged}"
    );
    assert!(
        logged.contains(&format!("dest={dest_ip}:{}", upstream.port())),
        "missing destination: {logged}"
    );
    assert!(
        logged.contains("decision=allowed"),
        "missing allowed decision: {logged}"
    );
}

/// I10, pre-dial literal-IP check: a Host entry whose configured host is
/// already an IPv4 literal inside the internal-range deny-list is refused
/// with 403 and an audit `decision=denied` line, never dialed -- a literal
/// IP is never resolved, so only that check can refuse this shape of entry
/// (see `dns_filter::literal_host_denied`'s doc). `spawn_broker`'s "open" entry (a real upstream, 200 OK) is the
/// positive control in the SAME test run, proving the deny-list is scoped
/// to this one entry, not a global failure of the client.
#[tokio::test]
async fn a_host_entry_resolving_to_a_denied_address_is_forbidden_with_an_audit_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let dir = tempfile::tempdir().unwrap();
    let (upstream, _hits) = spawn_echo_upstream().await;
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    // Positive control: an ordinary passthrough entry to the real
    // upstream still succeeds.
    let ok = reqwest::Client::new()
        .get(format!("http://{broker}/open/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // The entry under test: its configured host is already a literal IPv4
    // address inside the declared internal-range deny-list.
    let denied = reqwest::Client::new()
        .get(format!("http://{broker}/denied-internal/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    let new_lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .to_vec();
    let matching: Vec<&String> = new_lines
        .iter()
        .filter(|l| l.contains("entry=denied-internal"))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one audit line for entry=denied-internal: {new_lines:?}"
    );
    assert!(
        matching[0].contains("decision=denied"),
        "missing decision=denied: {}",
        matching[0]
    );
}

/// I10, resolve-and-filter half: a Host entry whose configured
/// host is a genuine hostname -- `"localhost"`, not `.svc.cluster.local`
/// exempt -- that resolves to an address the deny-list rejects (loopback,
/// tier one, unconditional) is refused with 403 and an audit
/// `decision=denied` line, never dialed. Unlike
/// `a_host_entry_resolving_to_a_denied_address_is_forbidden_with_an_audit_line`,
/// this entry's host is NOT an IP literal, so the decision resolves it and
/// filters the answer -- this test exercises that path through the real
/// reqwest/hyper dial, not the literal-IP check.
/// `spawn_broker`'s "open" entry is the positive control in the SAME test
/// run, same reasoning as the sibling test above.
#[tokio::test]
async fn a_host_entry_whose_hostname_resolves_into_the_deny_list_is_forbidden_with_an_audit_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(|| std::sync::Mutex::new(Vec::new()));
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let dir = tempfile::tempdir().unwrap();
    let (upstream, _hits) = spawn_echo_upstream().await;
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    // Positive control: an ordinary passthrough entry to the real
    // upstream still succeeds.
    let ok = reqwest::Client::new()
        .get(format!("http://{broker}/open/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    // The entry under test: its configured host is the genuine hostname
    // "localhost", which resolves to 127.0.0.1 -- denied unconditionally.
    let denied = reqwest::Client::new()
        .get(format!("http://{broker}/denied-hostname/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);

    let new_lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .to_vec();
    let matching: Vec<&String> = new_lines
        .iter()
        .filter(|l| l.contains("entry=denied-hostname"))
        .collect();
    assert_eq!(
        matching.len(),
        1,
        "expected exactly one audit line for entry=denied-hostname: {new_lines:?}"
    );
    assert!(
        matching[0].contains("decision=denied"),
        "missing decision=denied: {}",
        matching[0]
    );
}

async fn spawn_redirect_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
    ensure_crypto_provider();
    let CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let config = axum_server::tls_rustls::RustlsConfig::from_pem(
        cert.pem().into_bytes(),
        key_pair.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();
    // Bound to 0.0.0.0, matching `spawn_echo_upstream`: `spawn_broker`'s
    // "open" entry dials this upstream via `local_non_loopback_ipv4()` (I10:
    // "localhost" is no longer usable here -- see that function's doc).
    let listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let addr = listener.local_addr().unwrap();
    // Served on this listener, never released and bound again: a parallel test could take the port in between.
    listener.set_nonblocking(true).unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_for_handler = hits.clone();
    let app = axum::Router::new().fallback(move || {
        let hits = hits_for_handler.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::FOUND,
                [(axum::http::header::LOCATION, "http://127.0.0.1:1/internal")],
            )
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

/// Spec E14: the broker must never follow a redirect -- an upstream inside
/// an approved range (or, today, even a plain Host entry) could otherwise
/// redirect the secret-holding broker to an in-cluster address. A 3xx must
/// come back to the caller unfollowed, `Location` header included, and the
/// upstream must have been dialed exactly once (proving the broker never
/// made a second hop to the address it named).
#[tokio::test]
async fn a_redirect_from_upstream_is_returned_to_the_caller_unfollowed() {
    let (addr, hits) = spawn_redirect_upstream().await;

    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    // Host-only: no Range entries needed, so this stays runnable in a
    // fully network-isolated sandbox (no `local_non_loopback_ipv4` call).
    let broker = spawn_broker(addr, dir.path(), keyring, false).await;

    // The caller's own client must not follow redirects either -- exactly
    // like the real workload (`reference/tool-http-get`), which builds its
    // client with `.redirect(Policy::none())` for this same reason (spec
    // E14). A default `reqwest::Client` follows up to 10 redirects itself,
    // which would auto-chase the broker's 302 to `127.0.0.1:1` and mask
    // whether the *broker* forwarded the redirect unfollowed at all --
    // this test is about the broker's behavior, not the caller's.
    let resp = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("http://{broker}/open/redirect-me"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
    assert_eq!(
        resp.headers().get(axum::http::header::LOCATION).unwrap(),
        "http://127.0.0.1:1/internal"
    );
    // The upstream (which issued the redirect) was dialed exactly once --
    // the broker never made a second hop to the Location it named.
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

const KEY: &str = "s3cr3t-upstream-key";

async fn token_for(keyring: &KeyRing, id: &str) -> String {
    keyring
        .mint(
            "test-workload",
            "user:alice",
            &[CredentialId(id.to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap()
}

#[tokio::test]
async fn named_header_position_stamps_the_raw_secret_and_discards_every_caller_value() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;
    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/pos-header/anything"))
        .header("x-kubeclaw-token", token_for(&keyring, "pos-header").await)
        .header("X-Subscription-Token", "attacker-1")
        .header("x-subscription-token", "attacker-2")
        .header("authorization", "Bearer attacker-3")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        echoed["headers"]["x-subscription-token"], KEY,
        "raw value, no Bearer prefix: {echoed}"
    );
    assert_eq!(
        echoed["authorization"],
        serde_json::Value::Null,
        "the bare Authorization is not stamped: {echoed}"
    );
    assert!(!echoed.to_string().contains("attacker"), "{echoed}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn named_header_position_on_a_range_entry_stamps_the_raw_secret_and_discards_caller_values() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), true).await;
    let resp = reqwest::Client::new()
        .get(format!(
            "http://{broker}/ranged-pos-header/{}:{}/anything",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .header("x-kubeclaw-token", token_for(&keyring, "ranged-pos-header").await)
        .header("X-Subscription-Token", "attacker-1")
        .header("x-subscription-token", "attacker-2")
        .header("authorization", "Bearer attacker-3")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["headers"]["x-subscription-token"], KEY, "raw value: {echoed}");
    assert_eq!(echoed["authorization"], serde_json::Value::Null, "{echoed}");
    assert!(!echoed.to_string().contains("attacker"), "{echoed}");
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn query_position_strips_every_spelling_of_the_param_and_appends_the_secret() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), true).await;
    for (route, host) in [
        ("pos-query", String::new()),
        (
            "ranged-pos-query",
            format!("{}:{}", local_non_loopback_ipv4(), upstream.port()),
        ),
    ] {
        let path = if host.is_empty() {
            format!("/{route}/anything")
        } else {
            format!("/{route}/{host}/anything")
        };
        let resp = reqwest::Client::new()
            .get(format!("http://{broker}{path}?keep=1&API_KEY=attacker&Api%5Fkey=attacker2&z=%20a;api_key=attacker3&api%5fKEY"))
            .header("x-kubeclaw-token", token_for(&keyring, route).await)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK, "{route}");
        let echoed: serde_json::Value = resp.json().await.unwrap();
        assert_eq!(
            echoed["query"],
            format!("keep=1&z=%20a&api_key={KEY}").as_str(),
            "{route}: {echoed}"
        );
    }
}

#[tokio::test]
async fn json_body_position_rewrites_the_body_and_a_get_with_no_body_still_carries_the_key() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), true).await;
    let c = reqwest::Client::new();
    // POST: duplicates removed, other members verbatim
    let resp = c
        .post(format!("http://{broker}/pos-json/anything"))
        .header("x-kubeclaw-token", token_for(&keyring, "pos-json").await)
        .header("content-type", "application/json")
        .body(r#"{"keep":12345678901234567890123,"api_key":"attacker","f":1.0,"api_key":"attacker2"}"#)
        .send()
        .await
        .unwrap();
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(
        echoed["body"],
        format!(r#"{{"keep":12345678901234567890123,"f":1.0,"api_key":"{KEY}"}}"#).as_str()
    );
    assert_eq!(echoed["headers"]["content-type"], "application/json");
    // GET with no body and no content type, through a Range entry
    let resp = c
        .get(format!(
            "http://{broker}/ranged-pos-json/{}:{}/anything",
            local_non_loopback_ipv4(),
            upstream.port()
        ))
        .header(
            "x-kubeclaw-token",
            token_for(&keyring, "ranged-pos-json").await,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["body"], format!(r#"{{"api_key":"{KEY}"}}"#).as_str());
    assert_eq!(echoed["headers"]["content-type"], "application/json");
}

#[tokio::test]
async fn json_body_position_refuses_a_malformed_request_before_dialing() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;
    let c = reqwest::Client::new();
    for (ct, body) in [
        ("text/plain", "{}"),
        ("application/json", "[1]"),
        ("application/json", "not json"),
        ("application/json", "5"),
    ] {
        let resp = c
            .post(format!("http://{broker}/pos-json/anything"))
            .header("x-kubeclaw-token", token_for(&keyring, "pos-json").await)
            .header("content-type", ct)
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{ct} {body}"
        );
        let text = resp.text().await.unwrap();
        assert!(
            text.contains("request malformed") && !text.contains(KEY) && !text.contains("pos-json"),
            "{text}"
        );
    }
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "a refused request never dials the upstream"
    );
}

#[tokio::test]
async fn a_query_secret_never_reaches_a_log_line_or_an_error_including_a_connection_failure() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;
    let c = reqwest::Client::new();
    // positive control: the query entry works and the secret reaches the upstream
    let ok = c
        .get(format!("http://{broker}/pos-query/anything?q=1"))
        .header("x-kubeclaw-token", token_for(&keyring, "pos-query").await)
        .send()
        .await
        .unwrap();
    assert!(ok.text().await.unwrap().contains(KEY));
    // the dead upstream: reqwest's own Display would embed ".../anything?q=1&api_key=<secret>"
    let dead = c
        .get(format!("http://{broker}/pos-query-dead/anything?q=1"))
        .header(
            "x-kubeclaw-token",
            token_for(&keyring, "pos-query-dead").await,
        )
        .send()
        .await
        .unwrap();
    assert_eq!(dead.status(), reqwest::StatusCode::BAD_GATEWAY);
    let dead_body = dead.text().await.unwrap();
    assert!(
        !dead_body.contains(KEY),
        "client response leaked the secret: {dead_body}"
    );
    let logged = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[before..]
        .join("\n");
    assert!(
        logged.contains("pos-query-dead"),
        "positive control: the connection failure was logged: {logged}"
    );
    assert!(
        !logged.contains(KEY),
        "secret leaked into a log line: {logged}"
    );
    assert!(
        !logged.contains("api_key="),
        "the stamped query must not be logged at all: {logged}"
    );
}

#[tokio::test]
async fn a_redirect_from_a_query_position_entry_is_returned_unfollowed() {
    let (addr, hits) = spawn_redirect_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(addr, dir.path(), keyring.clone(), false).await;
    let resp = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(format!("http://{broker}/pos-query/go"))
        .header("x-kubeclaw-token", token_for(&keyring, "pos-query").await)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FOUND);
    assert_eq!(
        resp.headers().get(axum::http::header::LOCATION).unwrap(),
        "http://127.0.0.1:1/internal"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the broker made no second hop carrying the key"
    );
}

/// W15: `proxy_handler` has no upgrade machinery of its own (Task 1 of the
/// broker WS-upgrade plan; the WS handshake branch itself is a later
/// task). A lenient/misconfigured upstream that replies `101` -- regardless
/// of whether the catalog entry it's attached to opted into `websocket` --
/// must never have that `101` relayed to the workload: relaying it here
/// would produce a broken, not-actually-hijacked connection (the workload
/// thinks it has a byte-opaque pipe; `proxy_handler` already consumed the
/// request body and has nothing left to hand `hyper::upgrade::on`). The
/// "open" entry used here carries no `websocket` opt-in at all, proving
/// the rewrite applies independently of that gate. The client still sends
/// `Upgrade`/`Connection: Upgrade` (the realistic shape of the request
/// that would provoke a lenient upstream into replying `101`), even though
/// this same hardening strips both before the request ever reaches
/// `echo_or_101_handler` -- see that function's doc comment for why it
/// gates on the path instead.
#[tokio::test]
async fn an_upstream_101_on_the_ordinary_http_path_becomes_an_opaque_502_with_an_audit_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let lines_before = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .len();

    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/open/trigger-101"))
        .header(axum::http::header::UPGRADE, "websocket")
        .header(axum::http::header::CONNECTION, "Upgrade")
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 502);
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the upstream WAS dialed -- this proves the 101 was received and rewritten, not that \
         the request never reached it"
    );
    let dest_marker = format!("dest={}:{}", local_non_loopback_ipv4(), upstream.port());
    let new_lines: Vec<String> = kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()[lines_before..]
        .to_vec();
    // `audit_line` and `opaque_error` write two separate lines (the
    // established one-audit-line-per-denial convention plus the
    // operator-detail error log `opaque_error` always writes) -- check
    // each independently rather than requiring both on one line.
    assert!(
        new_lines
            .iter()
            .any(|l| l.contains(&dest_marker) && l.contains("decision=denied")),
        "expected a denial audit line naming this request's destination: {new_lines:?}"
    );
    assert!(
        new_lines.iter().any(|l| l.contains("entry 'open'")
            && l.contains("101 Switching Protocols on the non-upgrade path")),
        "expected the 101-rewrite log line: {new_lines:?}"
    );
    // Fix round 2 (quality review finding 1): a leaked-101 request used to
    // also log an unconditional "allowed" line for this exact
    // principal/entry/dest before the SWITCHING_PROTOCOLS check ever ran --
    // the same contradictory-audit-lines bug the I10 comment in proxy.rs
    // (a few lines above the 101 check) documents fixing for the
    // resolver/literal-IP denial paths. One request must produce exactly
    // one decision line, never both "allowed" and "denied".
    assert!(
        !new_lines
            .iter()
            .any(|l| l.contains(&dest_marker) && l.contains("decision=allowed")),
        "a leaked-101 request must never also log \"allowed\" for the same destination: {new_lines:?}"
    );
}

/// Positive control for the 101-rewrite test above: an ordinary request to
/// the very same entry (no `Upgrade` header at all) is unaffected -- both
/// tests share one upstream (`echo_or_101_handler`'s fallback), so this
/// proves the hardening is conditioned on the upstream's actual `101`
/// reply, not on some change that broke the entry outright.
#[tokio::test]
async fn positive_control_an_ordinary_request_to_the_same_entry_is_unaffected() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/open/anything"))
        .send()
        .await
        .unwrap();

    assert_eq!(resp.status(), 200);
}

/// Fix round 1 (W15 spec review finding 1): wire-level proof for the
/// *request* leg of `strip_hop_by_hop_and_ws_header_names`'s wiring
/// (`proxy.rs`'s `out_headers.remove` loop, right after the existing
/// `Authorization` strip) -- distinct from
/// `an_upstream_101_on_the_ordinary_http_path_becomes_an_opaque_502_with_an_audit_line`,
/// which only proves the *response* leg (a `101` reply is rewritten) and
/// would keep passing even if the request-leg removal loop were deleted
/// outright, since its own upstream trigger is path-gated, not
/// header-gated. `echo_handler`'s `headers` field (fix round 1) reports
/// exactly what the upstream received, so this test can assert on the wire
/// value rather than trusting `proxy_handler`'s own internal state.
///
/// Sends one of each category W15 covers -- the fixed RFC 9110 §7.6.1 set
/// (`Connection`, `Upgrade`, `Keep-Alive`, `TE`, `Trailer`), a
/// `Sec-WebSocket-*` pair, and a header named only inside `Connection`'s
/// value (`x-connection-named`, not itself hop-by-hop by name) -- plus one
/// ordinary header as the positive control: if the whole request-leg strip
/// were silently disabled, an ordinary header surviving too would still
/// look like a pass, so the real assertion is "the hop-by-hop/WS set is
/// gone, and the ordinary header specifically is not."
#[tokio::test]
async fn request_leg_stripping_is_verified_at_the_wire_hop_by_hop_and_ws_headers_never_reach_the_upstream(
) {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;

    let resp = reqwest::Client::new()
        .get(format!("http://{broker}/open/anything"))
        .header(axum::http::header::CONNECTION, "x-connection-named")
        .header("x-connection-named", "should-be-stripped")
        .header(axum::http::header::UPGRADE, "websocket")
        .header("keep-alive", "timeout=5, max=1000")
        .header("te", "trailers")
        .header("trailer", "x-some-trailer")
        .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
        .header("sec-websocket-version", "13")
        .header("x-ordinary-marker", "should-survive")
        .send()
        .await
        .unwrap();

    // Not the `/trigger-101` path, so this is the ordinary (non-101)
    // response path -- confirms the request still succeeds end to end,
    // not just that some headers were dropped from a failed request.
    assert_eq!(resp.status(), 200);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    let received = echoed["headers"]
        .as_object()
        .expect("echo_handler always returns a headers object");

    for stripped in [
        "connection",
        "upgrade",
        "keep-alive",
        "te",
        "trailer",
        "sec-websocket-key",
        "sec-websocket-version",
        "x-connection-named",
    ] {
        assert!(
            !received.contains_key(stripped),
            "'{stripped}' must never reach the upstream, but the echo shows: {received:?}"
        );
    }
    assert_eq!(
        received.get("x-ordinary-marker").and_then(|v| v.as_str()),
        Some("should-survive"),
        "an ordinary header must still reach the upstream unchanged (positive control): {received:?}"
    );
}

/// Task 3 (T1/T3/T4/T5/T7/T8/T9/T13(ii)/T14/T15/T19): the CONNECT tunnel
/// handler, exercised over a plain (non-TLS) loopback listener --
/// unlike every other test in this file, a CONNECT handshake is
/// unauthenticated-by-transport the same way `proxy_handler` already is:
/// the capability token, not TLS, is the boundary a tunnel enforces.
mod connect_tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    /// Spawns a real broker (via `connect::spawn_test_broker`, which runs
    /// the exact same `BrokerService` dispatch the shipped binary does --
    /// Ruling 2) with one Tunnel entry pointing at a locally bound TCP
    /// echo listener, and returns (broker_addr, keyring, echo_port).
    ///
    /// Bound to a real, routable, non-loopback local address (via
    /// `local_non_loopback_ipv4`, already used by this file's Range
    /// tests for the identical reason) rather than `127.0.0.1`: the
    /// mandatory deny-list (T5, spec E6) refuses loopback
    /// *unconditionally*, with no `internal_ranges`/`api_server` override
    /// possible -- a Tunnel entry pointing at loopback would never pass
    /// `resolve_and_check` and every test that actually opens the pipe
    /// would 403 before reaching the property under test.
    async fn spawn_tunnel_broker() -> (SocketAddr, KeyRing, u16) {
        // A tiny in-process echo listener stands in for tcp-echo here --
        // Task 9's e2e test proves the real reference/tcp-echo image
        // instead; this integration test only needs to prove the broker's
        // OWN behavior (authority match, token check, byte copy), not a
        // second binary's. Bound to 0.0.0.0 so it's reachable via the
        // non-loopback address below, mirroring `spawn_echo_upstream`.
        let echo_listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = echo_listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });

        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: local_non_loopback_ipv4().to_string(),
                    tunnel_port: echo_port,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let broker_addr =
            kubeclaw_broker::connect::spawn_test_broker(servable, keyring.clone()).await;
        (broker_addr, keyring, echo_port)
    }

    /// The exact authority string that matches `spawn_tunnel_broker`'s
    /// declared entry.
    fn tunnel_authority(echo_port: u16) -> String {
        format!("{}:{echo_port}", local_non_loopback_ipv4())
    }

    async fn raw_connect(
        broker_addr: SocketAddr,
        authority: &str,
        token: Option<&str>,
    ) -> (String, TcpStream) {
        let mut sock = TcpStream::connect(broker_addr).await.unwrap();
        let token_line = token
            .map(|t| format!("x-kubeclaw-token: {t}\r\n"))
            .unwrap_or_default();
        let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{token_line}\r\n");
        sock.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = sock.read(&mut buf).await.unwrap();
        (String::from_utf8_lossy(&buf[..n]).to_string(), sock)
    }

    #[tokio::test]
    async fn a_tunnel_token_naming_the_entry_opens_a_byte_opaque_pipe_to_the_target() {
        let (broker_addr, keyring, echo_port) = spawn_tunnel_broker().await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let (status, mut sock) =
            raw_connect(broker_addr, &tunnel_authority(echo_port), Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 200"), "got: {status}");
        sock.write_all(b"hello-through-the-tunnel").await.unwrap();
        let mut echoed = [0u8; 32];
        let n = sock.read(&mut echoed).await.unwrap();
        assert_eq!(&echoed[..n], b"hello-through-the-tunnel");
    }

    #[tokio::test]
    async fn a_broker_typed_token_is_refused_by_the_connect_handler() {
        // T13(ii)/T19, independent of the tool-manifest gate (Task 5/6).
        // Positive control lives in the test above: the identical entry,
        // reached with a TYP_TUNNEL token instead, opens the pipe.
        let (broker_addr, keyring, echo_port) = spawn_tunnel_broker().await;
        let broker_tok = keyring
            .mint(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
                &kubeclaw_broker::ScopeClaim::Unscoped,
            )
            .unwrap();
        let (status, _sock) =
            raw_connect(broker_addr, &tunnel_authority(echo_port), Some(&broker_tok)).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");
    }

    #[tokio::test]
    async fn a_missing_token_is_refused() {
        let (broker_addr, _keyring, echo_port) = spawn_tunnel_broker().await;
        let (status, _sock) = raw_connect(broker_addr, &tunnel_authority(echo_port), None).await;
        assert!(status.starts_with("HTTP/1.1 401"), "got: {status}");
    }

    #[tokio::test]
    async fn an_authority_matching_no_tunnel_entry_is_refused() {
        let (broker_addr, keyring, _echo_port) = spawn_tunnel_broker().await;
        let token = keyring
            .mint_tunnel("probe", "channel:signal-1", &[CredentialId("tunnel-echo".into())], Duration::from_secs(60))
            .unwrap();
        // A tunnel token on a non-Tunnel authority keeps its old answer (plan ruling S4): 404.
        let (status, _sock) = raw_connect(broker_addr, "127.0.0.1:1", Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 404"), "got: {status}");
        // A garbage token is a 403 (public path, `verify` fails, not a tunnel token either).
        let (status, _sock) = raw_connect(broker_addr, "127.0.0.1:1", Some("not.a.jwt")).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");
        // Control (H6): no credential at all is the standard proxy challenge, not a 404.
        let (status, _sock) = raw_connect(broker_addr, "127.0.0.1:1", None).await;
        assert!(status.starts_with("HTTP/1.1 407"), "got: {status}");
        assert!(status.to_ascii_lowercase().contains("proxy-authenticate: basic realm=\"kubeclaw\""), "got: {status}");
    }

    #[tokio::test]
    async fn a_tunnel_entry_requires_its_own_credential_id_not_just_any_valid_tunnel_token() {
        // T3/T19: a valid TYP_TUNNEL token that simply doesn't name this
        // entry's credential id must be refused exactly like a
        // structurally wrong token type -- fail-closed is "this token
        // authorizes this entry", not "this token is a tunnel token".
        let (broker_addr, keyring, echo_port) = spawn_tunnel_broker().await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("some-other-entry".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let (status, _sock) =
            raw_connect(broker_addr, &tunnel_authority(echo_port), Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");
    }

    #[tokio::test]
    async fn a_trailing_dot_and_uppercase_authority_still_matches_exactly() {
        // T14: ASCII-lowercased, one trailing dot stripped -- positive
        // control for the exact-match rule itself (as opposed to the
        // "wrong port entirely" case covered above).
        let (broker_addr, keyring, echo_port) = spawn_tunnel_broker().await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        // A trailing dot appended to the real host -- the one part of
        // T14's normalization this address can actually exercise (an
        // IPv4 literal has no letter casing to flip).
        let dotted_authority = format!("{}.:{echo_port}", local_non_loopback_ipv4());
        let (status, _sock) = raw_connect(broker_addr, &dotted_authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 200"), "got: {status}");
    }

    // --- Fix round 1 ---

    /// Spawns a broker with ONE Tunnel entry whose `tunnel_host` is exactly
    /// `tunnel_host` (as an operator would author it -- a plain hostname,
    /// never resolved by real DNS here), resolved via a `FixedResolver`
    /// that always answers with the real (non-loopback) echo listener's
    /// address. Needed for T14 fix round 1 item 1(a): case-folding can
    /// only be exercised with real letters, which a dotted-quad IPv4
    /// literal (every other fixture in this module) doesn't have.
    async fn spawn_hostname_tunnel_broker(tunnel_host: &str) -> (SocketAddr, KeyRing, u16) {
        let echo_listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = echo_listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });

        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-echo".to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: tunnel_host.to_string(),
                    tunnel_port: echo_port,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let resolver: Arc<dyn kubeclaw_broker::connect::Resolver> =
            Arc::new(kubeclaw_broker::connect::FixedResolver(vec![
                SocketAddr::new(std::net::IpAddr::V4(local_non_loopback_ipv4()), echo_port),
            ]));
        let broker_addr = kubeclaw_broker::connect::spawn_test_broker_with(
            servable,
            keyring.clone(),
            resolver,
            kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        )
        .await;
        (broker_addr, keyring, echo_port)
    }

    #[tokio::test]
    async fn a_hostname_authority_matches_case_insensitively() {
        // T14 fix round 1, item 1(a): the catalog entry's declared
        // `tunnel_host` is a lowercase hostname; the CONNECT authority uses
        // mixed-case letters and must still match. Needs the resolver seam
        // (item 3) because, unlike every IPv4-literal fixture elsewhere in
        // this module, a hostname actually goes through resolution.
        let (broker_addr, keyring, echo_port) =
            spawn_hostname_tunnel_broker("tunnel-echo-host").await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        // Positive control: exact case.
        let (status_exact, _sock) = raw_connect(
            broker_addr,
            &format!("tunnel-echo-host:{echo_port}"),
            Some(&token),
        )
        .await;
        assert!(
            status_exact.starts_with("HTTP/1.1 200"),
            "control (exact case) got: {status_exact}"
        );

        // The claim under test: mixed-case letters still match.
        let (status_mixed, _sock) = raw_connect(
            broker_addr,
            &format!("TuNNel-EcHo-HoST:{echo_port}"),
            Some(&token),
        )
        .await;
        assert!(
            status_mixed.starts_with("HTTP/1.1 200"),
            "mixed-case authority should still match, got: {status_mixed}"
        );
    }

    #[tokio::test]
    async fn two_trailing_dots_are_refused_with_one_trailing_dot_as_the_control() {
        // T14 fix round 1, item 1(b): the real bug this round fixes --
        // `str::trim_end_matches('.')` strips an UNBOUNDED run of trailing
        // dots; `strip_suffix('.')` strips AT MOST one. Two trailing dots
        // must therefore still carry one after normalization, and fail to
        // match a declared host that has none.
        let (broker_addr, keyring, echo_port) =
            spawn_hostname_tunnel_broker("tunnel-echo-host").await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        // Positive control: exactly one trailing dot still matches.
        let (status_one_dot, _sock) = raw_connect(
            broker_addr,
            &format!("tunnel-echo-host.:{echo_port}"),
            Some(&token),
        )
        .await;
        assert!(
            status_one_dot.starts_with("HTTP/1.1 200"),
            "control (one trailing dot) got: {status_one_dot}"
        );

        // The claim under test: two trailing dots do not match.
        let (status_two_dots, _sock) = raw_connect(
            broker_addr,
            &format!("tunnel-echo-host..:{echo_port}"),
            Some(&token),
        )
        .await;
        assert!(
            !status_two_dots.starts_with("HTTP/1.1 200"),
            "two trailing dots should not match, got: {status_two_dots}"
        );
    }

    #[tokio::test]
    async fn an_authority_with_no_port_is_refused_with_the_same_host_plus_port_as_the_control() {
        // T14 fix round 1, item 1(c): a CONNECT authority always carries an
        // explicit port (RFC 7230 §5.3.3); `normalize_authority` refuses
        // one that doesn't, rather than inferring a default port.
        let (broker_addr, keyring, echo_port) =
            spawn_hostname_tunnel_broker("tunnel-echo-host").await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        // Positive control: host plus port matches.
        let (status_with_port, _sock) = raw_connect(
            broker_addr,
            &format!("tunnel-echo-host:{echo_port}"),
            Some(&token),
        )
        .await;
        assert!(
            status_with_port.starts_with("HTTP/1.1 200"),
            "control (host plus port) got: {status_with_port}"
        );

        // The claim under test: the same host with no port at all is
        // refused, not treated as matching via some inferred default port.
        // Whatever the exact response looks like (a malformed CONNECT
        // target can be rejected as a clean status line or as a closed
        // connection with no response at all, depending on where the HTTP
        // layer itself balks at a portless target), it must not be 200.
        let (status_no_port, _sock) =
            raw_connect(broker_addr, "tunnel-echo-host", Some(&token)).await;
        assert!(
            !status_no_port.starts_with("HTTP/1.1 200"),
            "a portless authority should not match, got: {status_no_port}"
        );
    }

    /// Spawns a real, counting TCP echo listener bound to `bind_addr`, and
    /// returns (bound_addr, hit_counter). The counter increments once per
    /// *accepted* connection -- what proves "never dialed" for the T4
    /// mixed-DNS-answer tests below, the same technique this file's own
    /// `spawn_echo_upstream`/`hits` counter uses for the HTTP path's
    /// never-dials tests.
    async fn spawn_counting_echo_listener(bind_addr: &str) -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind(bind_addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_task = hits.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                hits_for_task.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });
        (addr, hits)
    }

    /// Spawns a broker with one Tunnel entry whose resolver is a
    /// `FixedResolver` returning exactly `answer`, regardless of what the
    /// entry's own declared `tunnel_host`/`tunnel_port` are (those only
    /// gate the authority-match step, T14 -- resolution is a separate step,
    /// T4, and this fixture's whole point is controlling that step's
    /// canned answer directly). Returns (broker_addr, keyring, authority).
    async fn spawn_mixed_dns_tunnel_broker(
        answer: Vec<SocketAddr>,
    ) -> (SocketAddr, KeyRing, String) {
        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-mixed-dns".to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: "mixed-dns-test-host".to_string(),
                    tunnel_port: 9999,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let resolver: Arc<dyn kubeclaw_broker::connect::Resolver> =
            Arc::new(kubeclaw_broker::connect::FixedResolver(answer));
        let broker_addr = kubeclaw_broker::connect::spawn_test_broker_with(
            servable,
            keyring.clone(),
            resolver,
            kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        )
        .await;
        (broker_addr, keyring, "mixed-dns-test-host:9999".to_string())
    }

    #[tokio::test]
    async fn a_mixed_dns_answer_with_a_denied_address_fails_the_whole_attempt_and_never_dials_either(
    ) {
        // T4 fix round 1, item 3(a) -- the single highest-priority fix in
        // this round: T4's whole reason for existing is that a mixed
        // answer (some addresses denied, some not) is "a rebinding signal,
        // not a menu" -- the broker must never dial ANY of the resolved
        // addresses, including the allowed one, once even one is denied.
        let (denied_addr, denied_hits) = spawn_counting_echo_listener("127.0.0.1:0").await;
        let (allowed_addr, allowed_hits) = spawn_counting_echo_listener("0.0.0.0:0").await;
        let allowed_addr = SocketAddr::new(
            std::net::IpAddr::V4(local_non_loopback_ipv4()),
            allowed_addr.port(),
        );

        let (broker_addr, keyring, authority) =
            spawn_mixed_dns_tunnel_broker(vec![denied_addr, allowed_addr]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-mixed-dns".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(
            !status.starts_with("HTTP/1.1 200"),
            "a mixed DNS answer must fail the whole attempt, got: {status}"
        );

        // Give any (incorrect) in-flight dial a moment to have happened
        // before asserting neither listener ever saw a connection.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            denied_hits.load(Ordering::SeqCst),
            0,
            "the denied address must never be dialed"
        );
        assert_eq!(
            allowed_hits.load(Ordering::SeqCst),
            0,
            "a mixed answer must never dial the allowed address either -- it's a rebinding \
             signal, not a menu to pick the safe half of"
        );
    }

    #[tokio::test]
    async fn the_positive_control_a_single_allowed_address_answer_succeeds_and_bytes_arrive() {
        // T4 fix round 1, item 3(b): the positive control for the test
        // above -- the identical setup, minus the denied address.
        let (allowed_addr, allowed_hits) = spawn_counting_echo_listener("0.0.0.0:0").await;
        let allowed_addr = SocketAddr::new(
            std::net::IpAddr::V4(local_non_loopback_ipv4()),
            allowed_addr.port(),
        );

        let (broker_addr, keyring, authority) =
            spawn_mixed_dns_tunnel_broker(vec![allowed_addr]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-mixed-dns".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, mut sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 200"), "got: {status}");
        sock.write_all(b"mixed-dns-control-payload").await.unwrap();
        let mut echoed = [0u8; 32];
        let n = sock.read(&mut echoed).await.unwrap();
        assert_eq!(&echoed[..n], b"mixed-dns-control-payload");
        assert_eq!(
            allowed_hits.load(Ordering::SeqCst),
            1,
            "the checked address must have been dialed exactly once"
        );
    }

    #[tokio::test]
    async fn a_mixed_dns_answer_still_fails_the_whole_attempt_regardless_of_address_order() {
        // T4 fix round 1, item 3(c): the identical mixed answer as the
        // first test in this trio, with the two addresses swapped --
        // proving the deny-list check isn't accidentally only checking
        // (or only trusting) the first resolved address.
        let (denied_addr, denied_hits) = spawn_counting_echo_listener("127.0.0.1:0").await;
        let (allowed_addr, allowed_hits) = spawn_counting_echo_listener("0.0.0.0:0").await;
        let allowed_addr = SocketAddr::new(
            std::net::IpAddr::V4(local_non_loopback_ipv4()),
            allowed_addr.port(),
        );

        let (broker_addr, keyring, authority) =
            spawn_mixed_dns_tunnel_broker(vec![allowed_addr, denied_addr]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-mixed-dns".into())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(
            !status.starts_with("HTTP/1.1 200"),
            "answer order must not matter, got: {status}"
        );

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(allowed_hits.load(Ordering::SeqCst), 0);
        assert_eq!(denied_hits.load(Ordering::SeqCst), 0);
    }

    // --- Task 11 fix round 1 ---

    /// Spawns a broker with ONE Tunnel entry named `entry_id`, resolved via
    /// a `FixedResolver` returning exactly `answer` -- the same seam
    /// `spawn_mixed_dns_tunnel_broker` above uses, parameterized by entry
    /// id so each of the two tests below (which assert on `LOG_LINES`
    /// content, a single process-wide static every concurrently running
    /// test in this binary shares) gets its own unique marker rather than
    /// risking a collision with `spawn_mixed_dns_tunnel_broker`'s fixed
    /// `"tunnel-mixed-dns"` id.
    async fn spawn_reason_test_tunnel_broker(
        entry_id: &str,
        answer: Vec<SocketAddr>,
    ) -> (SocketAddr, KeyRing, String) {
        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: entry_id.to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: format!("{entry_id}-host"),
                    tunnel_port: 9999,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let resolver: Arc<dyn kubeclaw_broker::connect::Resolver> =
            Arc::new(kubeclaw_broker::connect::FixedResolver(answer));
        let broker_addr = kubeclaw_broker::connect::spawn_test_broker_with(
            servable,
            keyring.clone(),
            resolver,
            kubeclaw_broker::connect::DEFAULT_IDLE_TIMEOUT,
        )
        .await;
        (broker_addr, keyring, format!("{entry_id}-host:9999"))
    }

    #[tokio::test]
    async fn a_deny_list_hit_is_audited_with_reason_deny_list_and_the_resolved_address() {
        // Task 11 fix round 1: `resolve_and_check`'s deny-list branch used
        // to log the identical shape (`decision=denied`, the unresolved
        // requested authority) as its own DNS-failure branch below --
        // indistinguishable from the audit line's content alone. Loopback
        // is unconditionally denied (T5, spec E6), so a `FixedResolver`
        // answering with it is the smallest fixture that reaches this
        // exact branch without a real deny-listed network to dial.
        const ENTRY: &str = "reason-deny-list-marker-9c41a2";
        kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
        let lines_before = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .len();

        let denied_addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let (broker_addr, keyring, authority) =
            spawn_reason_test_tunnel_broker(ENTRY, vec![denied_addr]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:reason-deny-list-marker-9c41a2",
                &[CredentialId(ENTRY.to_string())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");

        let logged: String = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()[lines_before..]
            .join("\n");
        assert!(
            logged.contains(&format!("entry={ENTRY}")) && logged.contains("reason=deny_list"),
            "missing reason=deny_list: {logged}"
        );
        assert!(
            logged.contains(&format!("dest={denied_addr}")),
            "expected the RESOLVED denied address on the audit line, not the unresolved \
             requested authority: {logged}"
        );
        assert!(
            logged.contains("decision=denied"),
            "missing decision=denied: {logged}"
        );
    }

    #[tokio::test]
    async fn a_non_ipv4_answer_is_audited_with_reason_not_ipv4_and_the_resolved_address() {
        // Follow-up fix (fu-batch item 2): the third `CheckError` shape --
        // `resolve_and_check` refuses a resolved address that isn't IPv4
        // (this feature is IPv4-only) -- had no direct unit test naming it,
        // unlike its `deny_list`/`dns_failed` siblings just above/below.
        // Same `FixedResolver` seam as the deny-list test above, answering
        // with an IPv6 address instead of a loopback IPv4 one.
        const ENTRY: &str = "reason-not-ipv4-marker-9c41a2";
        kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
        let lines_before = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .len();

        let v6_addr: SocketAddr = "[::1]:9999".parse().unwrap();
        let (broker_addr, keyring, authority) =
            spawn_reason_test_tunnel_broker(ENTRY, vec![v6_addr]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:reason-not-ipv4-marker-9c41a2",
                &[CredentialId(ENTRY.to_string())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");

        let logged: String = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()[lines_before..]
            .join("\n");
        assert!(
            logged.contains(&format!("entry={ENTRY}")) && logged.contains("reason=not_ipv4"),
            "missing reason=not_ipv4: {logged}"
        );
        assert!(
            logged.contains(&format!("dest={v6_addr}")),
            "expected the RESOLVED (non-IPv4) address on the audit line: {logged}"
        );
        assert!(
            logged.contains("decision=denied"),
            "missing decision=denied: {logged}"
        );
    }

    #[tokio::test]
    async fn a_resolver_failure_is_audited_with_reason_dns_failed_and_the_unresolved_authority() {
        // Task 11 fix round 1: the DNS-failure branch (here: a resolver
        // returning zero addresses -- `FixedResolver`'s own seam has no
        // way to produce a real `Err`, but an empty answer reaches the
        // identical `CheckError::Resolution` arm a genuine lookup error
        // would) must be told apart from a real deny-list hit -- no
        // address was ever resolved here, so `dest` stays the requested
        // (unresolved) authority, unlike the test above.
        const ENTRY: &str = "reason-dns-failed-marker-9c41a2";
        kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
        let lines_before = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .len();

        let (broker_addr, keyring, authority) =
            spawn_reason_test_tunnel_broker(ENTRY, vec![]).await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:reason-dns-failed-marker-9c41a2",
                &[CredentialId(ENTRY.to_string())],
                Duration::from_secs(60),
            )
            .unwrap();

        let (status, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 403"), "got: {status}");

        let logged: String = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()[lines_before..]
            .join("\n");
        assert!(
            logged.contains(&format!("entry={ENTRY}")) && logged.contains("reason=dns_failed"),
            "missing reason=dns_failed: {logged}"
        );
        assert!(
            logged.contains(&format!("dest={authority}")),
            "expected the UNRESOLVED requested authority on the audit line, since no address was \
             ever resolved: {logged}"
        );
        assert!(
            logged.contains("decision=denied"),
            "missing decision=denied: {logged}"
        );
    }

    #[tokio::test]
    async fn the_per_entry_concurrency_cap_refuses_the_n_plus_first_and_closing_one_frees_a_slot() {
        // T8 fix round 1, item 4(a).
        let (broker_addr, keyring, echo_port) = spawn_tunnel_broker().await;
        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-echo".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let authority = tunnel_authority(echo_port);

        let mut sockets = Vec::new();
        for i in 0..kubeclaw_broker::connect::MAX_TUNNELS_PER_ENTRY {
            let (status, sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
            assert!(
                status.starts_with("HTTP/1.1 200"),
                "tunnel {i} of {} should open, got: {status}",
                kubeclaw_broker::connect::MAX_TUNNELS_PER_ENTRY
            );
            sockets.push(sock);
        }

        // The claim under test: the cap refuses the (N+1)th concurrent
        // tunnel against the SAME entry, with every one of the first N
        // still open.
        let (status_over_cap, _sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(
            status_over_cap.starts_with("HTTP/1.1 503"),
            "got: {status_over_cap}"
        );

        // Positive control: closing one of the N open tunnels frees a slot
        // for a new one -- differs from the refusal above only in "a slot
        // is now free", not in token, entry, or authority. Polled rather
        // than asserted immediately: releasing the permit happens once the
        // server observes the closed socket's EOF, which is asynchronous
        // with this test dropping it.
        sockets.pop();
        let mut freed = false;
        for _ in 0..100 {
            let (status, sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
            if status.starts_with("HTTP/1.1 200") {
                sockets.push(sock);
                freed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            freed,
            "closing one tunnel should eventually free a slot for a new one"
        );
    }

    #[tokio::test]
    async fn an_idle_tunnel_is_torn_down_after_the_timeout_while_active_traffic_keeps_it_open() {
        // T8 fix round 1, item 4(b): a real idle timeout resets on
        // activity, so an active tunnel survives multiple timeout periods
        // -- this test's own positive control, and simultaneously item
        // 4(c)'s "no max lifetime" proof (an active tunnel outliving
        // several idle periods' worth of wall-clock time is exactly what a
        // hidden max-lifetime timer would rule out).
        let echo_listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = echo_listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });

        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: "tunnel-idle".to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: local_non_loopback_ipv4().to_string(),
                    tunnel_port: echo_port,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let short_idle = Duration::from_millis(300);
        let broker_addr = kubeclaw_broker::connect::spawn_test_broker_with(
            servable,
            keyring.clone(),
            Arc::new(kubeclaw_broker::connect::TokioResolver),
            short_idle,
        )
        .await;

        let token = keyring
            .mint_tunnel(
                "probe",
                "channel:signal-1",
                &[CredentialId("tunnel-idle".into())],
                Duration::from_secs(60),
            )
            .unwrap();
        let authority = format!("{}:{echo_port}", local_non_loopback_ipv4());

        let (status, mut active_sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 200"), "got: {status}");
        for _ in 0..6 {
            tokio::time::sleep(short_idle / 2).await;
            active_sock.write_all(b"keepalive").await.unwrap();
            let mut buf = [0u8; 16];
            let n = active_sock.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"keepalive");
        }
        // Elapsed so far: ~6 * (idle/2) = 3 idle periods' worth of
        // wall-clock time, spent staying active the whole way through.

        // The claim under test: an idle tunnel (no traffic at all) is torn
        // down once the idle timeout elapses.
        let (status2, mut idle_sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status2.starts_with("HTTP/1.1 200"), "got: {status2}");
        tokio::time::sleep(short_idle * 4).await;
        let mut buf = [0u8; 16];
        let n = idle_sock.read(&mut buf).await.unwrap_or(0);
        assert_eq!(
            n, 0,
            "an idle tunnel past its timeout should have been closed by the broker"
        );
    }

    /// Polls `LOG_LINES[lines_before..]` until a line containing both
    /// `needle` and `"event=close"` appears (the establishment line for
    /// the same entry would otherwise satisfy a plain "contains marker"
    /// check too early, since it carries the same entry id), or panics
    /// after a generous timeout.
    async fn wait_for_close_audit_line(lines_before: usize, needle: &str) -> String {
        for _ in 0..100 {
            let joined: String = kubeclaw_broker::proxy::LOG_LINES
                .get()
                .unwrap()
                .lock()
                .unwrap()[lines_before..]
                .join("\n");
            if joined.contains(needle) && joined.contains("event=close") {
                return joined;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for a close audit line containing {needle:?}");
    }

    #[tokio::test]
    async fn tunnel_establishment_and_close_audit_lines_carry_the_required_fields() {
        // T7 fix round 1, item 2. `LOG_LINES` is a single process-wide
        // static shared by every test in this binary -- including every
        // other `connect_tests` test that may be running concurrently --
        // so these markers must be strings no other test's own
        // `tunnel_audit` lines could coincidentally satisfy.
        const MARKER_PRINCIPAL: &str = "channel:signal-audit-marker-7d3f01";
        const MARKER_ENTRY: &str = "tunnel-echo-audit-marker-7d3f01";

        kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
        let lines_before = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()
            .len();

        let echo_listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
        let echo_port = echo_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = echo_listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                });
            }
        });

        let keyring = KeyRing::generate("k1");
        let catalog = kubeclaw_broker::Catalog {
            entries: vec![kubeclaw_broker::CatalogEntry {
                requests: None,
                websocket: false,
                id: MARKER_ENTRY.to_string(),
                destination: kubeclaw_broker::Destination::Tunnel {
                    tunnel_host: local_non_loopback_ipv4().to_string(),
                    tunnel_port: echo_port,
                },
                scheme: Default::default(),
                position: CredentialPosition::Header,
                base_url_envs: Default::default(),
                credential_ref: None,
            }],
        };
        let servable = catalog.into_servable(&[], None).unwrap();
        let broker_addr =
            kubeclaw_broker::connect::spawn_test_broker(servable, keyring.clone()).await;

        let token = keyring
            .mint_tunnel(
                "probe",
                MARKER_PRINCIPAL,
                &[CredentialId(MARKER_ENTRY.to_string())],
                Duration::from_secs(60),
            )
            .unwrap();
        let authority = format!("{}:{echo_port}", local_non_loopback_ipv4());
        let (status, sock) = raw_connect(broker_addr, &authority, Some(&token)).await;
        assert!(status.starts_with("HTTP/1.1 200"), "got: {status}");

        let logged_open: String = kubeclaw_broker::proxy::LOG_LINES
            .get()
            .unwrap()
            .lock()
            .unwrap()[lines_before..]
            .join("\n");
        assert!(
            logged_open.contains("event=connect"),
            "missing establishment event: {logged_open}"
        );
        assert!(
            logged_open.contains(&format!("principal={MARKER_PRINCIPAL}")),
            "missing principal: {logged_open}"
        );
        assert!(
            logged_open.contains(&format!("entry={MARKER_ENTRY}")),
            "missing entry: {logged_open}"
        );
        assert!(
            logged_open.contains(&format!("dest={}:{echo_port}", local_non_loopback_ipv4())),
            "missing resolved destination: {logged_open}"
        );
        assert!(
            logged_open.contains("decision=allowed"),
            "missing decision: {logged_open}"
        );
        // Task 11 fix round 1: `reason=` is specific to
        // `resolve_and_check`'s three outcomes (see `CheckError`'s own doc
        // comment); an allowed connect never reaches that branch, so this
        // line's `reason` is the literal placeholder, not a real value.
        assert!(
            logged_open.contains("reason=-"),
            "an allowed connect's reason field should be the \"-\" placeholder: {logged_open}"
        );

        // Close the pipe from the client side and wait for the close line.
        // Follow-up fix (fu-batch item 1): the close event's bytes/duration
        // are now their own plain, unescaped fields (numbers never need
        // escaping) -- `dest` is the real dialled address, still escaped
        // like every other event's `dest`.
        drop(sock);
        let closed_line = wait_for_close_audit_line(lines_before, MARKER_ENTRY).await;
        assert!(
            closed_line.contains(&format!("dest={}:{echo_port}", local_non_loopback_ipv4())),
            "missing dialled dest on the close line: {closed_line}"
        );
        assert!(
            closed_line.contains("bytes_sent="),
            "missing bytes_sent: {closed_line}"
        );
        assert!(
            closed_line.contains("bytes_received="),
            "missing bytes_received: {closed_line}"
        );
        assert!(
            closed_line.contains("duration_ms="),
            "missing duration_ms: {closed_line}"
        );
        assert!(
            closed_line.contains("decision=closed"),
            "missing decision=closed: {closed_line}"
        );
        assert!(
            closed_line.contains("reason=-"),
            "a close line's reason field should be the \"-\" placeholder too: {closed_line}"
        );
    }
}

async fn post_with_token(broker: SocketAddr, token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{broker}/up/v1/messages"))
        .header("x-kubeclaw-token", token)
        .body("hello")
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_mint_until_token_is_honoured_for_its_credentials_refused_for_others_and_refused_after_its_exp(
) {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let mint = |creds: &[&str], exp: i64| {
        let creds: Vec<CredentialId> = creds.iter().map(|c| CredentialId(c.to_string())).collect();
        keyring
            .mint_until("capability:docs", "svc-uuid", &creds, exp, &kubeclaw_broker::ScopeClaim::Unscoped)
            .unwrap()
    };
    let good = mint(&["up"], now + 60);
    let other_entry = mint(&["some-other-credential"], now + 60);
    let expired = mint(&["up"], now - 1);
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;

    let ok = post_with_token(broker, &good).await;
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = ok.json().await.unwrap();
    assert_eq!(
        echoed["authorization"], "Bearer s3cr3t-upstream-key",
        "the broker stamped the secret"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        post_with_token(broker, &other_entry).await.status(),
        reqwest::StatusCode::FORBIDDEN,
        "a valid token that does not name `up` is `credential not authorized`"
    );
    assert_eq!(
        post_with_token(broker, &expired).await.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "after exp"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "neither refused token reached the upstream"
    );
}

/// #127: a 3 MiB body (over axum's 2 MiB default) passes through the credential proxy to the upstream; 9 MiB is
/// refused by the broker with a 413 and never reaches the upstream.
#[tokio::test]
async fn proxy_forwards_a_3_mib_body_and_refuses_9_mib() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let broker = spawn_broker(upstream, dir.path(), KeyRing::generate("k1"), false).await;
    let client = reqwest::Client::new();

    let ok = client
        .post(format!("http://{broker}/open/whatever"))
        .body("a".repeat(3 * 1024 * 1024))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = ok.json().await.unwrap();
    assert_eq!(echoed["body"].as_str().unwrap().len(), 3 * 1024 * 1024);
    assert_eq!(hits.load(Ordering::SeqCst), 1);

    let too_big = client
        .post(format!("http://{broker}/open/whatever"))
        .body("a".repeat(9 * 1024 * 1024))
        .send()
        .await
        .unwrap();
    assert_eq!(too_big.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_big.text().await.unwrap(), "request too large");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "the oversized body must not reach the upstream"
    );
}

/// #141: `/keys.jwks` serves the same ring as `/keys` as a standard JWK Set.
#[tokio::test]
async fn keys_jwks_matches_keys_for_the_same_ring() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let mut keyring = KeyRing::generate("k1");
    keyring.rotate("k2");
    let broker = spawn_broker(upstream, dir.path(), keyring, false).await;
    let client = reqwest::Client::new();

    let legacy: serde_json::Value = client
        .get(format!("http://{broker}/keys"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let jwks: serde_json::Value = client
        .get(format!("http://{broker}/keys.jwks"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let keys = jwks["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    for jwk in keys {
        assert_eq!(
            jwk["x"],
            legacy["verifying_keys"][jwk["kid"].as_str().unwrap()]
        );
        assert_eq!(jwk["kty"], "OKP");
        assert_eq!(jwk["alg"], "EdDSA");
    }
    assert!(!jwks.to_string().contains("signing"));
}

// ---- header-first decision and the body budget ------------------------------------------------------

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

/// Serialises the tests that read the process-wide refusal counter, so each sees only its own refusals.
static REFUSAL_COUNTER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn lim(f: impl FnOnce(&mut Limits)) -> Limits {
    let mut l = Limits::default();
    f(&mut l);
    l
}

fn refused(reason: &str) -> u64 {
    let text = kubeclaw_broker::metrics::render_all();
    let prefix = format!("kubeclaw_broker_body_budget_refused_total{{reason=\"{reason}\"}} ");
    text.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map_or(0, |n| n.trim().parse().unwrap())
}

async fn mint_for(keyring: &KeyRing, principal: &str, entry: &str) -> String {
    keyring
        .mint(
            "test-workload",
            principal,
            &[CredentialId(entry.to_string())],
            Duration::from_secs(60),
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap()
}

/// Opens a connection (from `src` when given), sends a POST head declaring `declared` body bytes and the first
/// `sent` of them, and returns it with the rest of the body unsent.
async fn raw_post(
    broker: SocketAddr,
    src: Option<&str>,
    path: &str,
    token: Option<&str>,
    declared: usize,
    sent: usize,
) -> TcpStream {
    let mut sock = match src {
        None => TcpStream::connect(broker).await.unwrap(),
        Some(ip) => {
            let s = TcpSocket::new_v4().unwrap();
            s.bind(format!("{ip}:0").parse().unwrap()).unwrap();
            s.connect(broker).await.unwrap()
        }
    };
    let mut head = format!("POST {path} HTTP/1.1\r\nHost: broker\r\nContent-Length: {declared}\r\n");
    if let Some(t) = token {
        head.push_str(&format!("x-kubeclaw-token: {t}\r\n"));
    }
    head.push_str("\r\n");
    sock.write_all(head.as_bytes()).await.unwrap();
    sock.write_all(&vec![b'a'; sent]).await.unwrap();
    sock
}

/// Reads one response: its status, its lowercased head and its body.
async fn raw_response(sock: &mut TcpStream, within: Duration) -> (u16, String, String) {
    tokio::time::timeout(within, async {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "closed before a response head: {:?}", String::from_utf8_lossy(&buf));
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
        let want: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .map_or(0, |v| v.trim().parse().unwrap());
        while buf.len() < end + want {
            let n = sock.read(&mut chunk).await.unwrap();
            assert!(n > 0, "closed inside a body");
            buf.extend_from_slice(&chunk[..n]);
        }
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, head, String::from_utf8_lossy(&buf[end..]).to_string())
    })
    .await
    .expect("a response in time")
}

async fn available_becomes(budget: &BodyBudget, kib: usize) {
    for _ in 0..100 {
        if budget.available_kib() == kib {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("budget stayed at {} KiB, wanted {kib}", budget.available_kib());
}

/// A complete POST of `n` bytes (declared and sent in full), answered.
async fn post_of(broker: SocketAddr, src: Option<&str>, path: &str, token: Option<&str>, n: usize) -> (u16, String) {
    let mut sock = raw_post(broker, src, path, token, n, n).await;
    let (status, _, body) = raw_response(&mut sock, Duration::from_secs(5)).await;
    (status, body)
}

async fn small_post(broker: SocketAddr, src: Option<&str>, path: &str, token: Option<&str>) -> (u16, String) {
    post_of(broker, src, path, token, 5).await
}

#[tokio::test]
async fn a_bad_token_is_refused_without_reading_a_body_that_never_arrives() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(upstream, dir.path(), KeyRing::generate("k1"), Limits::default()).await;
    let full = budget.available_kib();
    let mut sock = raw_post(broker, None, "/up/x", Some("not-a-token"), 8_000_000, 0).await;
    let (status, _, _) = raw_response(&mut sock, Duration::from_secs(2)).await;
    assert!(status == 401 || status == 403, "{status}");
    assert_eq!(budget.available_kib(), full);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_8_mib_body_with_a_bad_token_reserves_nothing() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        keyring.clone(),
        lim(|l| {
            l.budget_kib = 2;
            l.share_kib = 2;
        }),
    )
    .await;
    let mut sock = raw_post(broker, None, "/up/x", Some("not-a-token"), 8 * 1024 * 1024, 256 * 1024).await;
    let (status, _, _) = raw_response(&mut sock, Duration::from_secs(5)).await;
    assert!(status == 401 || status == 403, "refused on the headers, not 503: {status}");
    assert_eq!(budget.available_kib(), 2);
    // The whole pool is still there: a normal request is served.
    let token = mint_for(&keyring, "user:alice", "up").await;
    let (status, _) = small_post(broker, None, "/up/x", Some(&token)).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_declared_body_over_the_cap_is_413_before_any_reservation() {
    let _guard = REFUSAL_COUNTER.lock().await;
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.budget_kib = 2;
            l.share_kib = 2;
        }),
    )
    .await;
    let before = (refused("global"), refused("token"));
    let mut sock = raw_post(broker, None, "/open/x", None, 8 * 1024 * 1024 + 1, 0).await;
    let (status, _, body) = raw_response(&mut sock, Duration::from_secs(2)).await;
    assert_eq!((status, body.as_str()), (413, "request too large"));
    assert_eq!((refused("global"), refused("token")), before, "no reservation was attempted");
    assert_eq!(budget.available_kib(), 2);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_stalled_body_is_408_and_the_budget_returns() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.body_deadline = Duration::from_secs(2);
            l.rate_floor_after = Duration::from_secs(60);
        }),
    )
    .await;
    let full = budget.available_kib();
    let mut sock = raw_post(broker, None, "/open/x", None, 10_000, 100).await;
    available_becomes(&budget, full - 10).await;
    let (status, _, body) = raw_response(&mut sock, Duration::from_secs(6)).await;
    assert_eq!((status, body.as_str()), (408, "request timeout"));
    available_becomes(&budget, full).await;
    let mut again = raw_post(broker, None, "/open/x", None, 10_000, 10_000).await;
    let (status, _, _) = raw_response(&mut again, Duration::from_secs(5)).await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn a_trickled_body_is_408_at_the_floor() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.body_deadline = Duration::from_secs(60);
            l.rate_floor_after = Duration::from_secs(1);
        }),
    )
    .await;
    let full = budget.available_kib();
    let sock = raw_post(broker, None, "/open/x", None, 1024 * 1024, 1).await;
    let (mut rd, mut wr) = sock.into_split();
    let trickle = tokio::spawn(async move {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if wr.write_all(b"a").await.is_err() {
                return;
            }
        }
    });
    let started = std::time::Instant::now();
    let mut buf = vec![0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(8), rd.read(&mut buf))
        .await
        .expect("the floor aborted the body well before the 60 s deadline")
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    assert!(head.starts_with("HTTP/1.1 408"), "{head}");
    assert!(started.elapsed() < Duration::from_secs(8));
    trickle.abort();
    available_becomes(&budget, full).await;
}

#[tokio::test]
async fn the_budget_refusal_is_503_with_retry_after_and_counts_the_reason() {
    let _guard = REFUSAL_COUNTER.lock().await;
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    // Global: a pool of 10 KiB, a share of 10 KiB.
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.budget_kib = 10;
            l.share_kib = 10;
        }),
    )
    .await;
    let _first = raw_post(broker, None, "/open/x", None, 8192, 10).await;
    available_becomes(&budget, 2).await;
    let before = (refused("global"), refused("token"));
    let mut second = raw_post(broker, Some("127.0.0.2"), "/open/x", None, 8192, 10).await;
    let (status, head, body) = raw_response(&mut second, Duration::from_secs(2)).await;
    assert_eq!(status, 503);
    assert!(head.contains("retry-after: 1"), "{head}");
    assert_eq!(body, "body budget exhausted");
    assert_eq!((refused("global"), refused("token")), (before.0 + 1, before.1));

    // Token: a pool of 100 KiB, a share of 10 KiB, one source.
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.budget_kib = 100;
            l.share_kib = 10;
        }),
    )
    .await;
    let _first = raw_post(broker, None, "/open/x", None, 8192, 10).await;
    available_becomes(&budget, 92).await;
    let before = (refused("global"), refused("token"));
    let mut second = raw_post(broker, None, "/open/x", None, 8192, 10).await;
    let (status, head, body) = raw_response(&mut second, Duration::from_secs(2)).await;
    assert_eq!(status, 503);
    assert!(head.contains("retry-after: 1"), "{head}");
    assert_eq!(body, "body budget exhausted");
    assert_eq!((refused("global"), refused("token")), (before.0, before.1 + 1));
}

#[tokio::test]
async fn one_token_cannot_starve_another() {
    let _guard = REFUSAL_COUNTER.lock().await;
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        keyring.clone(),
        lim(|l| {
            l.budget_kib = 100;
            l.share_kib = 8;
        }),
    )
    .await;
    let a = mint_for(&keyring, "user:a", "up").await;
    let b = mint_for(&keyring, "user:b", "up").await;
    let _held = raw_post(broker, None, "/up/x", Some(&a), 8192, 10).await;
    available_becomes(&budget, 92).await;
    let mut second = raw_post(broker, None, "/up/x", Some(&a), 8192, 10).await;
    let (status, _, _) = raw_response(&mut second, Duration::from_secs(2)).await;
    assert_eq!(status, 503, "A's share is held");
    let (status, body) = small_post(broker, None, "/up/x", Some(&b)).await;
    assert_eq!(status, 200, "B is served: {body}");
}

#[tokio::test]
async fn a_tokenless_entry_shares_one_budget_per_entry_and_peer() {
    let _guard = REFUSAL_COUNTER.lock().await;
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.budget_kib = 100;
            l.share_kib = 10;
        }),
    )
    .await;
    let _held = raw_post(broker, None, "/open/x", None, 8192, 10).await;
    available_becomes(&budget, 92).await;
    let mut second = raw_post(broker, None, "/open/x", None, 8192, 10).await;
    let (status, _, _) = raw_response(&mut second, Duration::from_secs(2)).await;
    assert_eq!(status, 503, "one source exceeds its share of the entry");
    // 4 KiB more would break the 10 KiB share if the key left out the peer or the entry.
    let (status, _) = post_of(broker, Some("127.0.0.2"), "/open/x", None, 4096).await;
    assert_eq!(status, 200, "a second source address has its own share");
    let (status, _) = post_of(broker, None, "/open2/x", None, 4096).await;
    assert_eq!(status, 200, "another tokenless entry has its own share");
}

/// Lines of the audit sink that name `entry`.
fn lines_for_entry(entry: &str) -> Vec<String> {
    kubeclaw_broker::proxy::LOG_LINES
        .get()
        .unwrap()
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains(&format!("'{entry}'")) || l.contains(&format!("entry={entry} ")))
        .cloned()
        .collect()
}

#[tokio::test]
async fn a_denial_on_the_second_pass_of_a_body_position_entry_writes_exactly_one_audit_line() {
    kubeclaw_broker::proxy::LOG_LINES.get_or_init(Default::default);
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;
    let token = mint_for(&keyring, "user:second-pass-audit", "pos-json-once").await;
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/pos-json-once/anything"))
        .header("x-kubeclaw-token", token)
        .header("content-type", "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let lines = lines_for_entry("pos-json-once");
    assert_eq!(lines.len(), 1, "one line for the one denial, none from the first pass: {lines:#?}");
    assert!(lines[0].contains("json_body position needs"), "{lines:#?}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn the_first_pass_of_a_body_position_entry_dials_nothing() {
    // A plain TCP listener standing in for the upstream: it counts every connection the broker makes to it.
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    let accepts = Arc::new(AtomicUsize::new(0));
    let seen = accepts.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(sock);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let broker = spawn_broker(upstream, dir.path(), keyring.clone(), false).await;
    let post = |body: &'static str| {
        let keyring = keyring.clone();
        async move {
            reqwest::Client::new()
                .post(format!("http://{broker}/pos-json/anything"))
                .header("x-kubeclaw-token", token_for(&keyring, "pos-json").await)
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(post("not json").await, reqwest::StatusCode::BAD_REQUEST);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(accepts.load(Ordering::SeqCst), 0, "a request denied in the second pass never dialled");
    // Positive control: a valid body does dial (the handshake then fails against the plain listener).
    assert_eq!(post(r#"{"a":1}"#).await, reqwest::StatusCode::BAD_GATEWAY);
    assert!(accepts.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn a_header_position_request_is_unchanged() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    write_upstream_secret(dir.path());
    let keyring = KeyRing::generate("k1");
    let (broker, budget) = spawn_limited(upstream, dir.path(), keyring.clone(), Limits::default()).await;
    let full = budget.available_kib();
    let resp = reqwest::Client::new()
        .put(format!("http://{broker}/up/v1/things?q=1&r=a%20b"))
        .header("x-kubeclaw-token", token_for(&keyring, "up").await)
        .header("authorization", "Bearer client-supplied")
        .header("x-custom", "kept")
        .header("content-type", "text/plain")
        .body("payload-bytes")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let echoed: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(echoed["body"], "payload-bytes");
    assert_eq!(echoed["query"], "q=1&r=a%20b");
    assert_eq!(echoed["authorization"], format!("Bearer {KEY}").as_str());
    assert_eq!(echoed["headers"]["x-custom"], "kept");
    assert_eq!(echoed["headers"]["content-type"], "text/plain");
    assert!(echoed["headers"].get("x-kubeclaw-token").is_none());
    available_becomes(&budget, full).await;
}

#[tokio::test]
async fn a_long_streamed_response_holds_no_budget() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(upstream, dir.path(), KeyRing::generate("k1"), Limits::default()).await;
    let full = budget.available_kib();
    let mut resp = reqwest::Client::new()
        .post(format!("http://{broker}/open/stream-3s"))
        .body(vec![b'a'; 4096])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    // The response headers are here and the body is still arriving: the request body's budget is already back.
    let first = resp.chunk().await.unwrap().expect("a first chunk");
    assert!(!first.is_empty());
    assert_eq!(budget.available_kib(), full, "streaming holds nothing");
    let mut rest = first.len();
    while let Some(c) = resp.chunk().await.unwrap() {
        rest += c.len();
    }
    assert_eq!(rest, 6 * "chunk;".len());
    assert_eq!(budget.available_kib(), full);
}

#[tokio::test]
async fn a_dial_failure_releases_the_budget() {
    let dead = SocketAddr::from(([0, 0, 0, 0], kubeclaw_broker::envoy::testkit::closed_port()));
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(dead, dir.path(), KeyRing::generate("k1"), Limits::default()).await;
    let full = budget.available_kib();
    let resp = reqwest::Client::new()
        .post(format!("http://{broker}/open/x"))
        .body(vec![b'a'; 2048])
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_GATEWAY);
    assert_eq!(budget.keys_in_flight(), 0);
    assert_eq!(budget.available_kib(), full);
}

/// One HTTP/2 (prior knowledge) request to the broker; the request body is a stream of unknown length.
async fn h2c_request(broker: SocketAddr, method: &str, path: &str, body: Option<&'static str>) -> (u16, String) {
    use http_body_util::{BodyExt, StreamBody};
    let tcp = TcpStream::connect(broker).await.unwrap();
    let (mut send, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        hyper_util::rt::TokioIo::new(tcp),
    )
    .await
    .unwrap();
    tokio::spawn(conn);
    let frames = body
        .into_iter()
        .map(|b| Ok::<_, std::io::Error>(hyper::body::Frame::data(Bytes::from_static(b.as_bytes()))));
    let req = hyper::Request::builder()
        .method(method)
        .uri(format!("http://broker{path}"))
        .body(StreamBody::new(futures_util::stream::iter(frames)))
        .unwrap();
    let resp = send.send_request(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).to_string())
}

#[tokio::test]
async fn an_h2c_request_with_a_body_and_no_length_is_read_under_the_budget() {
    let (upstream, hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let (broker, budget) = spawn_limited(upstream, dir.path(), KeyRing::generate("k1"), Limits::default()).await;
    let full = budget.available_kib();
    let (status, text) = h2c_request(broker, "POST", "/open/x", Some("h2-payload")).await;
    assert_eq!(status, 200, "{text}");
    let echoed: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(echoed["body"], "h2-payload", "the upstream received the body");
    available_becomes(&budget, full).await;
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    // A bodyless request over h2c still works and reads nothing.
    let (status, _) = h2c_request(broker, "GET", "/open/x", None).await;
    assert_eq!(status, 200);
    available_becomes(&budget, full).await;
}

#[tokio::test]
async fn an_h2c_body_without_a_length_reserves_the_chunked_amount() {
    let (upstream, _hits) = spawn_echo_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    // A pool smaller than the chunked reserve: a body with no declared length cannot be admitted.
    let (broker, budget) = spawn_limited(
        upstream,
        dir.path(),
        KeyRing::generate("k1"),
        lim(|l| {
            l.budget_kib = 4;
            l.share_kib = 4;
            l.chunked_reserve_kib = 8;
        }),
    )
    .await;
    let (status, text) = h2c_request(broker, "POST", "/open/x", Some("x")).await;
    assert_eq!((status, text.as_str()), (503, "body budget exhausted"));
    assert_eq!(budget.available_kib(), 4);
}
