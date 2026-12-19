//! The numeric limits of the egress contract (spec section 4), pinned by value. Task 7 adds the message strings.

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
