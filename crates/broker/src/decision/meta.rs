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

/// Everything `decide` reads from the request.
#[derive(Debug, Clone)]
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
