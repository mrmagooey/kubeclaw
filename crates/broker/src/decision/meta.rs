//! The request as the decision sees it: transport-neutral, so the Rust handlers and (in N3) the ext_authz adapter
//! build the same value.

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::{header, HeaderMap, Method};

/// Which request shape `decide` is looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A plain HTTP request: static catalog route, public path form or `/s/<uuid>`.
    Path,
    /// An HTTP CONNECT.
    Connect,
    /// A WebSocket upgrade handshake.
    WebSocket,
}

/// Everything `decide` reads from the request. `Debug` prints header names only (the capability token and
/// `Authorization` travel here), the target without its query and the body's length.
#[derive(Clone)]
pub struct RequestMeta {
    pub mode: Mode,
    pub method: Method,
    /// Path plus query for `Path` and `WebSocket`; the `host:port` authority for `Connect`.
    pub target: String,
    pub headers: HeaderMap,
    /// The already buffered request body (a cheap clone), when there is one.
    pub body: Option<Bytes>,
    /// The address of the connection the request arrived on, taken from the socket and never from a header. `None`
    /// where the service was built without one (`broker_service`).
    pub peer: Option<SocketAddr>,
}

impl std::fmt::Debug for RequestMeta {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.headers.keys().map(|n| n.as_str()).collect();
        f.debug_struct("RequestMeta")
            .field("mode", &self.mode)
            .field("method", &self.method)
            .field("target", &super::verdict::redact_query(&self.target))
            .field("headers", &names)
            .field("body_len", &self.body.as_ref().map(|b| b.len()))
            .field("peer", &self.peer)
            .finish()
    }
}

/// D3 W14: whether a request is a WebSocket upgrade handshake: `GET` plus all four headers (`Upgrade: websocket`, a
/// `Connection` list naming `upgrade`, `Sec-WebSocket-Version: 13` and a key). Deliberately strict: anything failing
/// this gate takes the ordinary path route, which refuses it the way it refuses any other request. Both planes use it.
pub fn is_websocket_handshake(method: &Method, headers: &HeaderMap) -> bool {
    if method != Method::GET {
        return false;
    }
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

/// The peer recorded on the connection's request extensions, passed through `probe_peer`.
pub(crate) fn capture_peer(
    mode: Mode,
    target: &str,
    ext: &axum::http::Extensions,
) -> Option<SocketAddr> {
    probe_peer(mode, target, ext.get::<crate::PeerAddr>().map(|p| p.0))
}

/// The connection's peer as the request extensions carry it, without recording a probe: for a data plane that needs the
/// address again after the decision.
pub(crate) fn peer_of(ext: &axum::http::Extensions) -> Option<SocketAddr> {
    ext.get::<crate::PeerAddr>().map(|p| p.0)
}

/// Where each `RequestMeta` gets its peer. Under test-support every call is also recorded in `PEER_PROBE`.
pub(crate) fn probe_peer(mode: Mode, target: &str, peer: Option<SocketAddr>) -> Option<SocketAddr> {
    #[cfg(any(test, feature = "test-support"))]
    PEER_PROBE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((mode, target.to_string(), peer));
    #[cfg(not(any(test, feature = "test-support")))]
    let _ = (mode, target);
    peer
}

/// Test-only record of the peer each `RequestMeta` was built with: `(mode, target, peer)`.
#[cfg(any(test, feature = "test-support"))]
pub static PEER_PROBE: std::sync::Mutex<Vec<(Mode, String, Option<SocketAddr>)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn request_meta_debug_hides_header_values_query_and_body() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-kubeclaw-token",
            HeaderValue::from_static("cap-token-123"),
        );
        headers.insert(
            "authorization",
            HeaderValue::from_static("Bearer client-secret"),
        );
        let meta = RequestMeta {
            mode: Mode::Path,
            method: Method::POST,
            target: "/e/x?key=query-secret".into(),
            headers,
            body: Some(Bytes::from_static(b"body-secret")),
            peer: None,
        };
        let text = format!("{meta:?}");
        for hidden in [
            "cap-token-123",
            "client-secret",
            "query-secret",
            "body-secret",
        ] {
            assert!(!text.contains(hidden), "{text}");
        }
        assert!(text.contains("x-kubeclaw-token"), "{text}");
    }

    #[test]
    fn websocket_handshake_gate_needs_get_and_all_four_headers() {
        let mut headers = HeaderMap::new();
        headers.insert("upgrade", HeaderValue::from_static("WebSocket"));
        headers.insert(
            "connection",
            HeaderValue::from_static("keep-alive, Upgrade"),
        );
        headers.insert("sec-websocket-version", HeaderValue::from_static("13"));
        headers.insert("sec-websocket-key", HeaderValue::from_static("k"));
        assert!(is_websocket_handshake(&Method::GET, &headers));
        assert!(!is_websocket_handshake(&Method::POST, &headers));
        for gone in [
            "upgrade",
            "connection",
            "sec-websocket-version",
            "sec-websocket-key",
        ] {
            let mut h = headers.clone();
            h.remove(gone);
            assert!(!is_websocket_handshake(&Method::GET, &h), "{gone}");
        }
        headers.insert("sec-websocket-version", HeaderValue::from_static("8"));
        assert!(!is_websocket_handshake(&Method::GET, &headers));
    }
}
