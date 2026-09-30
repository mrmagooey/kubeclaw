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

/// D3 W16: the one place `rustls::ClientConfig` policy (protocol
/// versions, no client certificate) is decided -- both
/// `production_client_config` and the test-only
/// `client_config_with_roots` below build from this, differing only in
/// which root store they hand it.
fn client_config_from_roots(roots: rustls::RootCertStore) -> Arc<rustls::ClientConfig> {
    Arc::new(
        rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    )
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
/// `pub`, not `pub(crate)`: it is `dial_upstream`'s return type, and
/// `tests/websocket_dial.rs` (an external integration-test binary that
/// links this crate like any other dependency, per the self
/// `[dev-dependencies]` edge -- `pub(crate)` is never visible across that
/// boundary) needs to hold the value `dial_upstream` returns. `#[doc(hidden)]`
/// keeps it out of the crate's rendered public API docs, matching
/// `connect::spawn_test_broker`'s existing precedent for a symbol that is
/// `pub` only so integration tests can reach it.
#[doc(hidden)]
pub enum WsUpstreamStream {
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
/// `pub`, not `pub(crate)`: `tests/websocket_dial.rs` calls this directly
/// as an external integration-test binary, which can only see this
/// crate's `pub` surface (see `WsUpstreamStream`'s doc for why). Kept
/// `#[doc(hidden)]`, same as `connect::spawn_test_broker`, since it is not
/// part of the crate's intended public API -- only `BrokerService::call`
/// (in-crate, Task 4) and tests reach it.
#[doc(hidden)]
pub async fn dial_upstream(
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

#[cfg(test)]
mod tests {
    use super::*;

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
