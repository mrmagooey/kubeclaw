//! The numeric limits of the egress contract (spec section 4), pinned by value. and the message strings.

/// Largest request body the proxy accepts: 8 MiB (`proxy::PROXY_MAX_BODY_BYTES`).
pub const BODY_LIMIT_BYTES: usize = 8_388_608;
/// Concurrent tunnels per tunnel entry (`connect::MAX_TUNNELS_PER_ENTRY`).
pub const TUNNEL_CAP: usize = 8;
/// Concurrent WebSockets per entry (same constant, separate map).
pub const WS_CAP: usize = 8;
/// Concurrent public/tcp CONNECTs per `<entry>\n<sub>` (`connect::MAX_PUBLIC_CONNECTS_PER_PRINCIPAL`).
pub const PUBLIC_CONNECT_CAP: usize = 32;
/// Idle timeout of a tunnel or WebSocket pipe (`connect::DEFAULT_IDLE_TIMEOUT`).
pub const IDLE_SECS: u64 = 300;
/// Public CONNECT dial timeout (private `PUBLIC_CONNECT_TIMEOUT`).
pub const PUBLIC_CONNECT_DIAL_SECS: u64 = 10;
/// Public and dynamic client connect timeout.
pub const PUBLIC_CLIENT_CONNECT_SECS: u64 = 10;
/// Public and dynamic client read gap (`dynamic::DYNAMIC_READ_TIMEOUT`).
pub const PUBLIC_READ_GAP_SECS: u64 = 60;
/// Largest total request head the plane accepts: request line, every header line and the blank line, in bytes (what
/// Envoy's `max_request_headers_kb` bounds; 507 904 = 496 KiB). The Rust plane of this harness enforces exactly this value
/// itself (`HeadLimit`), because hyper's own limit depends on how the bytes are read; the shipped broker server has a smaller
/// limit of its own and is not measured here. Measured by `error_request_header_limit_recorded`.
pub const REQUEST_HEAD_LIMIT_BYTES: usize = 507_904;

pub const MISSING_TOKEN: &str = "missing capability token";
pub const INVALID_TOKEN: &str = "invalid token";
pub const NOT_AUTHORIZED: &str = "credential not authorized";
pub const DEST_NOT_ALLOWED: &str = "destination not allowed";
pub const NOT_FOUND: &str = "no catalog entry for this path";
pub const TOO_LARGE: &str = "request too large";
pub const TRAVERSAL: &str = "path traversal is not allowed";
pub const UPSTREAM_FAILED: &str = "upstream request failed";

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::{connect, dynamic, proxy};

    #[test]
    fn constants_match_the_broker() {
        assert_eq!(BODY_LIMIT_BYTES, proxy::PROXY_MAX_BODY_BYTES);
        assert_eq!(BODY_LIMIT_BYTES, 8 * 1024 * 1024);
        assert_eq!(TUNNEL_CAP, connect::MAX_TUNNELS_PER_ENTRY);
        assert_eq!(WS_CAP, connect::MAX_TUNNELS_PER_ENTRY);
        assert_eq!(
            PUBLIC_CONNECT_CAP,
            connect::MAX_PUBLIC_CONNECTS_PER_PRINCIPAL
        );
        assert_eq!(IDLE_SECS, connect::DEFAULT_IDLE_TIMEOUT.as_secs());
        assert_eq!(
            PUBLIC_READ_GAP_SECS,
            dynamic::DYNAMIC_READ_TIMEOUT.as_secs()
        );
    }
}
