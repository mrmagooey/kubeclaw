//! The request as the decision sees it: transport-neutral, so the Rust handlers and (in N3) the ext_authz adapter
//! build the same value.

use std::net::SocketAddr;

use axum::body::Bytes;
use axum::http::{HeaderMap, Method};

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
    /// The peer address. `None` from the Rust handlers: nothing consumes it before N3.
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
}
