//! G6b: third-party credentials for externally-deployed capabilities
//! (docs/specs/2026-10-08-v2-capability-credentials.md). The exchange mints a broker token naming the manifest's
//! declared credentials that the service principal is granted AND that are usable catalog entries. This module holds
//! the pure planning, the authorizer loop and the audit grammar; `exchange.rs` calls them.

/// A capability manifest may declare at most this many credentials (the JSON schema's `maxItems`, enforced again at
/// exchange time because stored manifests are never re-validated, R216). It bounds the per-exchange authz audit rows.
pub const CREDENTIAL_CAP: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_proto::{validate, SchemaKind};
    use serde_json::json;

    #[test]
    fn the_schema_bound_equals_the_credential_cap() {
        let manifest = |n: usize| {
            json!({"name": "c", "image": format!("r.example/c@sha256:{}", "0".repeat(64)),
                   "endpoint": "http://c:8080/mcp", "hooks": [],
                   "credentials": (0..n).map(|i| format!("c{i}")).collect::<Vec<_>>()})
        };
        assert!(validate(SchemaKind::ManifestCapability, &manifest(CREDENTIAL_CAP)).is_ok());
        assert!(
            validate(
                SchemaKind::ManifestCapability,
                &manifest(CREDENTIAL_CAP + 1)
            )
            .is_err(),
            "the schema's maxItems and CREDENTIAL_CAP must move together"
        );
    }
}
