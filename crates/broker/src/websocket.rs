//! WS upgrade stamping (spec §5.1; D3, docs/specs/2026-09-30-v2-broker-websocket.md).
//! This file's TLS/dial half (W13/W16/W17) lands first; `is_websocket_upgrade`
//! and `handle` (the BrokerService::call branch body) are added in the
//! next task.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

use crate::catalog::UpstreamScheme;

/// D3 W13: the `Host[:port]` header value rebuilt from the catalog
/// entry's own configured hostname -- never from the workload's request,
/// never from the resolved/dialed IP. Drops the port when it is the
/// scheme's conventional default (443 for wss/https, 80 for ws/http),
/// matching ordinary browser WS-client behavior and RFC 7230 §5.4's
/// "MAY be omitted ... if the default port is used" allowance.
// ponytail: only this file's own unit tests call host_header_value today --
// Task 4's websocket::handle is its real (in-crate) caller. #[allow(dead_code)]
// avoids a warning on the production (non-test) build in the meantime,
// rather than making this pub (which would silence the lint for the wrong
// reason: it's still not meant to be called from outside this crate).
#[allow(dead_code)]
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
// ponytail: only this file's own unit tests + the test_support re-export
// call dial_upstream today -- Task 4's websocket::handle is its real
// (in-crate) caller. #[allow(dead_code)] avoids a warning on the
// production (non-test, non-test-support) build in the meantime.
#[allow(dead_code)]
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
}
