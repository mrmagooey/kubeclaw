//! The timeouts both data planes share. The Rust handlers read them here; the Envoy config carries the same values
//! (`crates/broker/envoy/envoy.yaml`) and its tests pin them against these constants.

use std::time::Duration;

/// Connect timeout of a public (`*_public`) upstream: the pinned dial, 10 s.
pub const PUBLIC_CONNECT: Duration = Duration::from_secs(10);
/// Gap between reads of a public or dynamic upstream response, 60 s (not a whole-response bound).
pub const PUBLIC_READ_GAP: Duration = Duration::from_secs(60);
/// Idle limit of a CONNECT tunnel, a public CONNECT pipe and a WebSocket pipe, 300 s.
pub const PIPE_IDLE: Duration = Duration::from_secs(300);
/// Connect timeout of the non-public clusters on the Envoy plane. The Rust plane has no such limit (the OS decides);
/// Envoy needs a finite value, and 127 s is the Linux default SYN retry budget.
pub const NON_PUBLIC_CONNECT: Duration = Duration::from_secs(127);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_four_values() {
        assert_eq!(PUBLIC_CONNECT, Duration::from_secs(10));
        assert_eq!(PUBLIC_READ_GAP, Duration::from_secs(60));
        assert_eq!(PIPE_IDLE, Duration::from_secs(300));
        assert_eq!(NON_PUBLIC_CONNECT, Duration::from_secs(127));
    }

    #[test]
    fn the_rust_handlers_read_these_constants() {
        assert_eq!(crate::connect::DEFAULT_IDLE_TIMEOUT, PIPE_IDLE);
        assert_eq!(crate::dynamic::DYNAMIC_READ_TIMEOUT, PUBLIC_READ_GAP);
    }
}
