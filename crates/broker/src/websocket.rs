//! WS upgrade stamping (spec §5.1; D3, docs/specs/2026-09-30-v2-broker-websocket.md).
//! This file's TLS/dial half (W13/W16/W17) landed first; `is_websocket_upgrade`
//! and `handle` below (the `BrokerService::call` branch body, D3 Task 4)
//! are what actually wire this module into the broker's request dispatch.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use http_body_util::Empty;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::catalog::{Destination, UpstreamScheme};
use crate::connect::{
    audit_tunnel, audit_tunnel_close, copy_with_idle_timeout, emit, resolve_and_check,
    TunnelConcurrency,
};
use crate::egress_report::{Actor, Reason, Who};
use crate::proxy::{
    opaque_error, stamp_credential, strip_hop_by_hop_and_ws_header_names,
    strip_inbound_auth_headers, verify_capability_token, AppState,
};

/// D3 W13: the `Host[:port]` header value rebuilt from the catalog
/// entry's own configured hostname -- never from the workload's request,
/// never from the resolved/dialed IP. Drops the port when it is the
/// scheme's conventional default (443 for wss/https, 80 for ws/http),
/// matching ordinary browser WS-client behavior and RFC 7230 §5.4's
/// "MAY be omitted ... if the default port is used" allowance.
pub(crate) fn host_header_value(host: &str, port: u16, scheme: UpstreamScheme) -> String {
    let is_default = match scheme {
        UpstreamScheme::Https => port == 443,
        UpstreamScheme::Http => port == 80,
    };
    if is_default {
        host.to_string()
    } else {
        format!("{host}:{port}")
    }
}

/// D3 W16: the one place `rustls::ClientConfig` policy (crypto provider,
/// protocol versions, ALPN, no client certificate) is decided -- both
/// `production_client_config` and the test-only
/// `client_config_with_roots` below build from this, differing only in
/// which root store they hand it.
///
/// Fix round 2 #1: deliberately does *not* call the bare
/// `rustls::ClientConfig::builder()`. That constructor resolves the
/// process-wide *default* `CryptoProvider`
/// (`CryptoProvider::get_default_or_install_from_crate_features`) and
/// panics if more than one crypto backend is linked and none has been
/// installed yet -- which is exactly this workspace's situation
/// (`Cargo.lock`: `rustls` depends on both `ring` and `aws-lc-rs`
/// transitively, via different dependents choosing different rustls crypto
/// features). The broker's own `main()` never calls `install_default()`
/// (only test harnesses do, e.g. `tests/proxy.rs`'s
/// `ensure_crypto_provider`), so the bare `builder()` would have panicked
/// on the very first production WS dial. Mirrors reqwest's own defensive
/// construction (`reqwest::async_impl::client`, `Client::build_inner`):
/// honor a process-wide default if something else already installed one,
/// otherwise build a fresh `ring` provider for this config alone --
/// *never* call `install_default()` from library code, since that would
/// race/conflict with whatever else in the process wants to install its
/// own default.
fn client_config_from_roots(roots: rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::ring::default_provider()));
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring's and aws-lc-rs's default cipher suites both support the default TLS protocol versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    // D3 W17/fix round 2 #2: the WS upgrade is spoken over hyper's HTTP/1
    // client by hand (`dial_upstream`/Task 4's `websocket::handle`), which
    // has no h2 support -- without pinning ALPN to http/1.1, a server that
    // prefers h2 could negotiate it and every byte after the TLS handshake
    // would be uninterpretable framing to this dialer.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

/// D3 W16: production's WS-dialer trust store -- the identical
/// webpki-roots set `reqwest`'s own `rustls-tls` feature already uses for
/// every other outbound call this broker makes (confirmed against
/// `Cargo.lock`/reqwest's own `Cargo.toml`: `rustls-tls` with
/// `default-features = false` resolves to `rustls-tls-webpki-roots`).
/// Built once; `kubeclaw-broker.rs`'s `main()` calls this exactly once at
/// startup and stores the result on `AppState`. No env var, file, CLI
/// flag, or catalog field can reach this function's roots argument --
/// `webpki_roots::TLS_SERVER_ROOTS` is a fixed, compiled-in constant.
pub fn production_client_config() -> Arc<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    client_config_from_roots(roots)
}

/// D3 W16: the ONE way to trust a non-production CA, reachable only when
/// this crate is built with `--features test-support` -- which
/// `crates/broker/Dockerfile`'s `cargo build --release -p kubeclaw-broker`
/// never passes (guarded by e2e/tests/install_render.rs). Tests reach
/// this only via the self `[dev-dependencies]` edge in this crate's own
/// Cargo.toml, never via a runtime input.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn client_config_with_roots(roots: rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
    client_config_from_roots(roots)
}

/// D3 W8/W13: the upstream leg of a WS handshake, plain for `ws`
/// (`UpstreamScheme::Http`) or TLS-wrapped for `wss`
/// (`UpstreamScheme::Https`) -- the same two-shape dial `Destination::Host`
/// entries already support over ordinary HTTP, just originated by hand
/// here instead of by `reqwest` (which has no client-side upgrade API).
/// An enum, not `Box<dyn AsyncRead + AsyncWrite>`: both variants are
/// known, fixed types, so a match-based `AsyncRead`/`AsyncWrite` impl
/// avoids a trait-object's extra indirection for what is, per connection,
/// a very hot read/write path (every WS frame byte flows through this).
///
/// `pub(crate)`: only `BrokerService::call` (in-crate, Task 4) is meant to
/// construct one of these. It is *not* plain `pub` -- a dependent crate
/// like `kubeclaw-coordinator` (which depends on `kubeclaw-broker` as an
/// ordinary, non-dev dependency) must never see a public entry point that
/// can hold, and therefore drive, a raw upstream dial. `tests/websocket_dial.rs`
/// reaches it only through the `test_support` module below, which is
/// itself gated on `test-support` -- see that module's doc.
pub(crate) enum WsUpstreamStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for WsUpstreamStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsUpstreamStream::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            WsUpstreamStream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for WsUpstreamStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            WsUpstreamStream::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            WsUpstreamStream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsUpstreamStream::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            WsUpstreamStream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            WsUpstreamStream::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            WsUpstreamStream::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

/// D3 W8/W13: dials `addr` (an address `connect::resolve_and_check`
/// already approved -- this function never resolves DNS itself, and
/// never re-resolves `host`, which would reopen the rebinding gap
/// `resolve_and_check` exists to close). For `Https`, wraps the
/// connection in TLS with `host` as the `ServerName` -- certificate
/// validation runs against that configured hostname, never against
/// `addr`. `tls_config` is `AppState.ws_tls_config`
/// (`production_client_config()` in the shipped binary; a
/// `test-support`-gated config in tests).
///
/// `pub(crate)`: the only caller inside the shipped binary is
/// `BrokerService::call` (in-crate, Task 4). Deliberately *not* plain
/// `pub` -- this function takes a raw `Arc<rustls::ClientConfig>`, and a
/// public entry point that accepts one would let any dependent crate (not
/// just a `#[cfg(test)]` build of this one) hand it an insecure config and
/// bypass certificate validation entirely, regardless of the
/// `test-support` feature. `tests/websocket_dial.rs` reaches it only
/// through the `test_support` module below.
pub(crate) async fn dial_upstream(
    addr: SocketAddr,
    host: &str,
    scheme: UpstreamScheme,
    tls_config: Arc<rustls::ClientConfig>,
) -> std::io::Result<WsUpstreamStream> {
    let tcp = TcpStream::connect(addr).await?;
    match scheme {
        UpstreamScheme::Http => Ok(WsUpstreamStream::Plain(tcp)),
        UpstreamScheme::Https => {
            let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let connector = TlsConnector::from(tls_config);
            let tls = connector.connect(server_name, tcp).await?;
            Ok(WsUpstreamStream::Tls(Box::new(tls)))
        }
    }
}

/// D3 W16: the *only* way `dial_upstream` (otherwise `pub(crate)`) is
/// reachable from outside this crate -- gated behind the `test-support`
/// feature, off by default and never passed to
/// `crates/broker/Dockerfile`'s build command, for the same reason
/// `client_config_with_roots` is gated: a plain `pub fn dial_upstream`
/// would let *any* dependent crate (e.g. `kubeclaw-coordinator`, which
/// depends on `kubeclaw-broker` as an ordinary, non-dev dependency) hand
/// it an arbitrary `rustls::ClientConfig` and bypass certificate
/// validation, regardless of whether that dependent crate itself is under
/// test. Reachable only via this crate's own `[dev-dependencies]`
/// self-edge, exactly like `client_config_with_roots`.
///
/// This wrapper returns `impl AsyncRead + AsyncWrite`, not
/// `WsUpstreamStream`, so the crate-private return type never needs to
/// become `pub` either -- `tests/websocket_dial.rs` only ever calls
/// `AsyncReadExt`/`AsyncWriteExt` methods on the result, never names the
/// concrete type.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use tokio::io::{AsyncRead, AsyncWrite};

    use crate::catalog::UpstreamScheme;

    pub async fn dial_upstream(
        addr: SocketAddr,
        host: &str,
        scheme: UpstreamScheme,
        tls_config: Arc<rustls::ClientConfig>,
    ) -> std::io::Result<impl AsyncRead + AsyncWrite + Send + Unpin> {
        super::dial_upstream(addr, host, scheme, tls_config).await
    }
}

/// D3 W14: the gate `BrokerService::call` checks before axum's `Router`
/// (and therefore its extractor stack) ever sees the request -- mirrors
/// `connect::is_connect`'s role exactly. Deliberately strict (GET +
/// all four headers) rather than "any Upgrade-ish header": anything
/// failing this gate falls through to the ordinary `proxy_handler` path,
/// which Task 1 (W15) independently hardened against exactly this kind
/// of request, so there is no unguarded middle ground between the two.
pub(crate) fn is_websocket_upgrade(req: &Request) -> bool {
    if req.method() != Method::GET {
        return false;
    }
    let headers = req.headers();
    let upgrade_is_websocket = headers
        .get(header::UPGRADE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let connection_has_upgrade = headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
        });
    let version_is_13 = headers
        .get("sec-websocket-version")
        .and_then(|v| v.to_str().ok())
        == Some("13");
    let has_key = headers.get("sec-websocket-key").is_some();
    upgrade_is_websocket && connection_has_upgrade && version_is_13 && has_key
}

fn plain_response(status: StatusCode, msg: &'static str) -> Response {
    (status, msg).into_response()
}

/// D3: the branch body, reached only via `BrokerService::call` (never
/// through the axum `Router`), so `hyper::upgrade::on(req)` below still
/// has an intact `OnUpgrade` to take -- same precondition `connect::handle`
/// relies on (see that function's own doc comment).
pub(crate) async fn handle(state: Arc<AppState>, req: Request) -> Response {
    let entry = crate::proxy::entry_label(&state, req.uri().path());
    let resp = handle_inner(state, req).await;
    crate::metrics::record_response(&entry, &resp);
    resp
}

async fn handle_inner(state: Arc<AppState>, req: Request) -> Response {
    // W14: reject a body before dialing anything -- this branch runs
    // ahead of axum's Router, so it never gets DefaultBodyLimit for free.
    let has_body = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok())
        .is_some_and(|n| n > 0)
        || req.headers().contains_key(header::TRANSFER_ENCODING);
    if has_body {
        return plain_response(
            StatusCode::BAD_REQUEST,
            "websocket handshake must not carry a body",
        );
    }

    let uri = req.uri().clone();
    let headers = req.headers().clone();

    let Some((entry, upstream_path)) = state.catalog.route(uri.path()) else {
        return plain_response(StatusCode::NOT_FOUND, "no catalog entry for this path");
    };
    let entry_id = entry.id.clone();

    // Spec delta 1: defense in depth alongside the schema-level Host-only
    // gate (W3) -- refuses even a directly-constructed, non-schema-validated
    // Catalog carrying websocket: true on a non-Host entry.
    let Destination::Host {
        host: dial_host,
        port: dial_port,
    } = &entry.destination
    else {
        audit_tunnel(
            "ws",
            Who::ANON,
            &entry_id,
            uri.path(),
            "denied",
            Some(Reason::NotAdmitted),
        );
        return opaque_error(
            StatusCode::FORBIDDEN,
            format!(
                "entry '{entry_id}' is not a Host destination; websocket upgrades are Host-only"
            ),
            "destination not allowed",
        );
    };
    let dial_host = dial_host.clone();
    let dial_port = *dial_port;
    let dial_host_port = format!("{dial_host}:{dial_port}");

    if !entry.websocket {
        audit_tunnel(
            "ws",
            Who::ANON,
            &entry_id,
            &dial_host_port,
            "denied",
            Some(Reason::NotAdmitted),
        );
        return opaque_error(
            StatusCode::FORBIDDEN,
            format!("entry '{entry_id}' has not opted into websocket upgrades"),
            "destination not allowed",
        );
    }

    // Token verification -- same shape as proxy_handler's (proxy.rs),
    // scoped down here since websocket entries always require auth_required()
    // to be checked the identical way (a websocket entry may still have no
    // credential_ref -- auth_required() is credential_ref.is_some(), exactly
    // as for an ordinary Host entry).
    let mut actor: Option<Actor> = None;
    if entry.auth_required() {
        match verify_capability_token(&headers, &state.keyring, &entry_id) {
            Ok(claims) => actor = Some(Actor::of(&claims)),
            Err(refusal) => {
                audit_tunnel(
                    "ws",
                    Actor::who(&refusal.actor),
                    &entry_id,
                    &dial_host_port,
                    "denied",
                    Some(refusal.reason),
                );
                return refusal.response;
            }
        }
    }
    let who = Actor::who(&actor);

    // I10/T4/T5 parity: resolve + deny-list check, reusing the exact
    // Tunnel pattern rather than reqwest's FilteringResolver (reqwest is
    // not in the loop on this path at all).
    //
    // D3 fix round 2 (Task 5's spec review, finding #1): a WS upgrade on
    // a `Host` entry must resolve under EXACTLY the same address policy
    // as that entry's ordinary HTTP requests (spec W1) -- which already
    // exempts a `.svc.cluster.local` name from the deny-list via
    // `dns_filter::FilteringResolver`. Reuses `dns_filter`'s own
    // `is_cluster_local_exempt` (the single definition of that exemption)
    // rather than a second copy, so the WS and ordinary HTTP paths cannot
    // independently drift. Tunnel's own call site (`connect::handle`)
    // always passes `false` here -- its stricter, unexempted policy is
    // unchanged.
    let dial_addr = match resolve_and_check(
        state.resolver.as_ref(),
        &dial_host,
        dial_port,
        &state.internal_ranges,
        state.api_server,
        crate::dns_filter::is_cluster_local_exempt(&dial_host),
    )
    .await
    {
        Ok(addr) => addr,
        Err(err) => {
            audit_tunnel(
                "ws",
                who,
                &entry_id,
                &dial_host_port,
                "denied",
                Some(err.reason()),
            );
            return opaque_error(
                StatusCode::FORBIDDEN,
                format!("entry '{entry_id}': destination rejected"),
                "destination not allowed",
            );
        }
    };

    let Some(permit) = TunnelConcurrency::try_acquire(&state.ws_concurrency, &entry_id) else {
        audit_tunnel(
            "ws",
            who,
            &entry_id,
            &dial_addr.to_string(),
            "denied",
            Some(Reason::CapReached),
        );
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many open websocket pipes for this entry",
        );
    };

    // Credential stamping -- reuses proxy_handler's stamp_credential
    // A WS handshake has no body; the positions W5 allows for a websocket entry (header, named header, query)
    // never touch it.
    let mut out_headers = strip_inbound_auth_headers(&headers);
    let mut query: Option<String> = uri.query().map(str::to_owned);
    if let Some(secret_ref) = &entry.credential_ref {
        let mut empty_body = axum::body::Bytes::new();
        if let Err(resp) = stamp_credential(
            entry,
            secret_ref,
            &*state.secrets,
            &mut query,
            &mut empty_body,
            &mut out_headers,
        )
        .await
        {
            audit_tunnel(
                "ws",
                who,
                &entry_id,
                &dial_addr.to_string(),
                "denied",
                Some(Reason::NoCredential),
            );
            return resp;
        }
    }
    out_headers.insert(
        header::HOST,
        HeaderValue::from_str(&host_header_value(&dial_host, dial_port, entry.scheme)).expect(
            "host[:port] built from validated catalog/dial data is always a valid header value",
        ),
    );

    let stream = match dial_upstream(
        dial_addr,
        &dial_host,
        entry.scheme,
        state.ws_tls_config.clone(),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            audit_tunnel(
                "ws",
                who,
                &entry_id,
                &dial_addr.to_string(),
                "denied",
                Some(crate::egress_report::io_reason(&e)),
            );
            return opaque_error(
                StatusCode::BAD_GATEWAY,
                format!("dialing entry '{entry_id}' failed: {e:?}"),
                "upstream request failed",
            );
        }
    };
    let io = hyper_util::rt::TokioIo::new(stream);
    let (mut sender, conn) = match hyper::client::conn::http1::Builder::new()
        .handshake::<_, Empty<axum::body::Bytes>>(io)
        .await
    {
        Ok(pair) => pair,
        Err(e) => {
            audit_tunnel(
                "ws",
                who,
                &entry_id,
                &dial_addr.to_string(),
                "denied",
                Some(Reason::UpstreamError),
            );
            return opaque_error(
                StatusCode::BAD_GATEWAY,
                format!("handshake with entry '{entry_id}' failed: {e:?}"),
                "upstream request failed",
            );
        }
    };
    // Final review, finding #1: `conn.with_upgrades()`'s `Result` used to
    // be dropped outright -- a post-handshake connection-driver error
    // (a protocol violation or I/O error on the upstream leg) was
    // silently lost, unlike every other failure path in this function.
    // Not a security decision (the handshake already succeeded), just an
    // operational failure worth a log line. `entry_id` is cloned in,
    // same as the pipe-close task further down clones it for its own
    // `audit_tunnel_close` call -- this one is still in scope below and
    // must not be moved out of here.
    let conn_driver_entry_id = entry_id.clone();
    tokio::spawn(async move {
        if let Err(e) = conn.with_upgrades().await {
            emit(format!(
                "kubeclaw-broker: ws_conn_driver_error entry={conn_driver_entry_id} err={e:?}"
            ));
        }
    });

    let mut path_and_query = upstream_path.clone();
    if let Some(q) = query.as_deref() {
        path_and_query.push('?');
        path_and_query.push_str(q);
    }
    let mut builder = hyper::Request::builder()
        .method(Method::GET)
        .uri(path_and_query);
    for (name, value) in out_headers.iter() {
        builder = builder.header(name, value);
    }
    let upstream_req = builder
        .body(Empty::new())
        .expect("a GET with validated headers and an empty body always builds");

    let mut upstream_resp = match sender.send_request(upstream_req).await {
        Ok(r) => r,
        Err(e) => {
            audit_tunnel(
                "ws",
                who,
                &entry_id,
                &dial_addr.to_string(),
                "denied",
                Some(Reason::UpstreamError),
            );
            return opaque_error(
                StatusCode::BAD_GATEWAY,
                format!("upstream handshake request to entry '{entry_id}' failed: {e:?}"),
                "upstream request failed",
            );
        }
    };

    if upstream_resp.status() != StatusCode::SWITCHING_PROTOCOLS {
        // W6: not a denial -- the upstream answered normally (a
        // different subprotocol requirement, or the route doesn't
        // support WS at all). Relay it as an ordinary response, with
        // "the same response header filtering as `proxy_handler`" (W6's
        // own wording) -- reuses `strip_hop_by_hop_and_ws_header_names`
        // rather than duplicating it, and skips Content-Length the same
        // way `proxy_handler`'s own response leg does: the body below is
        // re-collected into `Body::from(body_bytes)`, which gets its own
        // framing, so forwarding the upstream's original Content-Length
        // verbatim could produce a response with two conflicting framing
        // headers (Transfer-Encoding is already covered -- it's part of
        // the fixed hop-by-hop set `strip_hop_by_hop_and_ws_header_names`
        // always includes).
        audit_tunnel(
            "ws",
            who,
            &entry_id,
            &dial_addr.to_string(),
            "relayed",
            None,
        );
        let status = upstream_resp.status();
        let resp_headers = upstream_resp.headers().clone();
        let strip = strip_hop_by_hop_and_ws_header_names(&resp_headers);
        let mut resp_builder = Response::builder().status(status);
        for (name, value) in resp_headers.iter() {
            if strip.contains(name) || name == header::CONTENT_LENGTH {
                continue;
            }
            resp_builder = resp_builder.header(name, value);
        }
        let body_bytes = http_body_util::BodyExt::collect(upstream_resp.into_body())
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        return resp_builder
            .body(Body::from(body_bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    // W7: pass ONLY the upstream's handshake-confirmation headers
    // through, by an explicit allow-list -- never the full header set.
    // An upstream's `101` reply could carry anything alongside the WS
    // handshake fields it's actually required to (a `Set-Cookie`, a
    // `Server` banner, a stray custom header a misconfigured route
    // reflects back) and none of that is meant to reach the workload:
    // W6/W7 together only ever promise the handshake-confirmation
    // headers themselves, byte-for-byte, never "whatever else the
    // upstream happened to send". Case-insensitive by construction --
    // `HeaderName` equality already normalizes case, so this list matches
    // regardless of how the upstream capitalized its reply.
    const ALLOWED_101_RESPONSE_HEADERS: [HeaderName; 5] = [
        header::UPGRADE,
        header::CONNECTION,
        HeaderName::from_static("sec-websocket-accept"),
        HeaderName::from_static("sec-websocket-protocol"),
        HeaderName::from_static("sec-websocket-extensions"),
    ];
    let mut resp101 = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
    for (name, value) in upstream_resp.headers().iter() {
        if ALLOWED_101_RESPONSE_HEADERS.contains(name) {
            resp101 = resp101.header(name, value);
        }
    }

    audit_tunnel(
        "ws",
        who,
        &entry_id,
        &dial_addr.to_string(),
        "allowed",
        None,
    );
    let pipe_actor = actor.clone();

    let workload_upgrade = hyper::upgrade::on(req);
    let upstream_upgrade = hyper::upgrade::on(&mut upstream_resp);
    let idle_timeout = state.tunnel_idle_timeout;
    tokio::spawn(async move {
        let started = Instant::now();
        let (client_upgraded, upstream_upgraded) =
            match tokio::try_join!(workload_upgrade, upstream_upgrade) {
                Ok(pair) => pair,
                Err(e) => {
                    // Final review, finding #2: matches connect::handle's
                    // own (now fixed, identically) single-upgrade Err arm
                    // -- every other exit path here gets at least a log
                    // line; this one used to return silently.
                    emit(format!(
                        "kubeclaw-broker: ws_upgrade_join_error entry={entry_id} err={e:?}"
                    ));
                    return;
                }
            };
        let mut client_io = hyper_util::rt::TokioIo::new(client_upgraded);
        let mut upstream_io = hyper_util::rt::TokioIo::new(upstream_upgraded);
        let (sent, received) =
            copy_with_idle_timeout(&mut client_io, &mut upstream_io, idle_timeout).await;
        drop(permit);
        audit_tunnel_close(
            Actor::who(&pipe_actor),
            &entry_id,
            &dial_addr.to_string(),
            sent,
            received,
            started.elapsed().as_millis(),
        );
    });

    resp101
        .body(Body::empty())
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// Note: the credential-position match at stamp time deliberately does not
// special-case `CredentialPosition::Body`/`Basic` here beyond what
// `stamp_credential` itself does -- Task 2's catalog-load validation (W5)
// already guarantees a `websocket: true` entry can never carry
// `position: body`/`basic` for anything that reached `from_json`; the
// defense-in-depth case (a directly-constructed `Catalog`) would still
// route through `stamp_credential`'s existing `Body`/`Basic` branches
// correctly (they just wouldn't have a meaningful `body` to stamp into,
// since `empty_body` is always empty on this path) -- not a security gap,
// since `Header` is the only position this path is specified to support,
// and a body-less `Body`-position stamp just produces an oddly-empty form
// body forwarded to an upstream that will reject it as malformed, the
// same opaque-to-the-workload outcome as any other misconfiguration.

#[cfg(test)]
mod tests {
    use super::*;

    /// Fix round 2 #2: pins ALPN to http/1.1 only -- the WS dialer speaks
    /// hyper's hand-rolled HTTP/1 client, which cannot handle h2 framing.
    #[test]
    fn production_client_config_negotiates_http_1_1_only() {
        let config = production_client_config();
        assert_eq!(config.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn host_header_value_drops_the_default_https_port() {
        assert_eq!(
            host_header_value("api.example.com", 443, UpstreamScheme::Https),
            "api.example.com"
        );
    }

    #[test]
    fn host_header_value_drops_the_default_http_port() {
        assert_eq!(
            host_header_value("svc.cluster.local", 80, UpstreamScheme::Http),
            "svc.cluster.local"
        );
    }

    #[test]
    fn host_header_value_keeps_a_non_default_port() {
        assert_eq!(
            host_header_value("api.example.com", 8443, UpstreamScheme::Https),
            "api.example.com:8443"
        );
        assert_eq!(
            host_header_value("svc.cluster.local", 8080, UpstreamScheme::Http),
            "svc.cluster.local:8080"
        );
    }

    #[test]
    fn https_port_443_on_the_http_scheme_is_not_treated_as_default() {
        // Deliberately weird input, pinned so a future refactor can't
        // accidentally make this port-only (ignoring scheme): port 443 is
        // only "default" when paired with Https.
        assert_eq!(
            host_header_value("odd.example.com", 443, UpstreamScheme::Http),
            "odd.example.com:443"
        );
    }

    fn well_formed_handshake_request(method: Method) -> Request {
        Request::builder()
            .method(method)
            .uri("/anything")
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .unwrap()
    }

    /// Positive control for every negative test below: a well-formed GET
    /// handshake with all four headers passes the gate.
    #[test]
    fn is_websocket_upgrade_accepts_a_well_formed_handshake() {
        assert!(is_websocket_upgrade(&well_formed_handshake_request(
            Method::GET
        )));
    }

    /// W14: a POST (or any non-GET) carrying every WS header still falls
    /// through to `proxy_handler`, not this branch -- see this fn's own
    /// doc comment for why there's deliberately no unguarded middle
    /// ground.
    #[test]
    fn is_websocket_upgrade_rejects_a_non_get_method() {
        assert!(!is_websocket_upgrade(&well_formed_handshake_request(
            Method::POST
        )));
    }

    #[test]
    fn is_websocket_upgrade_rejects_a_missing_upgrade_header() {
        let mut req = well_formed_handshake_request(Method::GET);
        req.headers_mut().remove(header::UPGRADE);
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn is_websocket_upgrade_rejects_a_connection_header_without_upgrade() {
        let mut req = well_formed_handshake_request(Method::GET);
        req.headers_mut()
            .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn is_websocket_upgrade_rejects_the_wrong_version() {
        let mut req = well_formed_handshake_request(Method::GET);
        req.headers_mut()
            .insert("sec-websocket-version", HeaderValue::from_static("8"));
        assert!(!is_websocket_upgrade(&req));
    }

    #[test]
    fn is_websocket_upgrade_rejects_a_missing_key() {
        let mut req = well_formed_handshake_request(Method::GET);
        req.headers_mut().remove("sec-websocket-key");
        assert!(!is_websocket_upgrade(&req));
    }
}
