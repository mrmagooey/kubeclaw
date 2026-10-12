//! Secret storage behind the broker (docs/specs/2026-10-10-v2-secret-backends.md section 4). Task 0 holds only the types
//! the token module needs; the `SecretStore` trait and its implementations are added by Task 1.

use serde::{Deserialize, Serialize};

/// The destination a per-user secret was stored for. A user secret is only ever stamped onto a request to exactly this
/// host and port (property P3); the broker compares it with the descriptor's `host`/`port` on every use.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HostBinding {
    pub host: String,
    pub port: u16,
}

/// Lower-case hex of `bytes`.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_lower_is_lower_case_and_zero_padded() {
        assert_eq!(hex_lower(&[0x00, 0x0f, 0xab, 0xff]), "000fabff");
        assert_eq!(hex_lower(&[]), "");
    }

    #[test]
    fn host_binding_serialises_as_host_and_port() {
        let b = HostBinding {
            host: "api.acme.test".into(),
            port: 443,
        };
        assert_eq!(
            serde_json::to_value(&b).unwrap(),
            serde_json::json!({"host": "api.acme.test", "port": 443})
        );
    }
}
