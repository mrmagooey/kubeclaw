//! Operator-declared catalog of brokered upstreams (spec §5.1). An entry
//! with no `credential_ref` is a passthrough route (spec §3.1) — the only
//! way a workload gets arbitrary egress without a NetworkPolicy exception.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The name of a credential a workload is allowed to spend — never the
/// secret itself. By convention this equals the `id` of the `CatalogEntry`
/// it authorizes; that equality is the entire fail-closed check in the
/// proxy (Task 10).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialId(pub String);

/// Where the broker stamps the credential onto the outbound request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CredentialPosition {
    Header,
    Body,
}

/// A pointer to where the real secret lives, never the secret itself.
/// `kind` is always `"Secret"` in M1 (a Kubernetes Secret) — carried as a
/// string rather than an enum so a future Vault/ESO backend is a new
/// `SecretStore` impl, not a schema change (spec §5.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRef {
    pub kind: String,
    pub name: String,
    pub key: String,
}

/// One brokered upstream. `credential_ref: None` makes this a passthrough
/// route (spec §3.1): the broker forwards bytes without ever touching a
/// secret. `base_url_envs` are the env vars a workload's SDK reads to point
/// itself at the broker instead of the real service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub position: CredentialPosition,
    #[serde(default)]
    pub base_url_envs: BTreeMap<String, String>,
    #[serde(default)]
    pub credential_ref: Option<SecretRef>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Catalog {
    pub entries: Vec<CatalogEntry>,
}

impl Catalog {
    /// Parses and validates operator-authored catalog JSON. Validation runs
    /// against the schema owned by kubeclaw-proto (Task 3) *before* serde
    /// ever touches the data, so a malformed catalog on disk fails with a
    /// schema error naming the bad field, not a generic deserialize panic
    /// four call frames inside the reverse proxy at request time.
    pub fn from_json(v: &serde_json::Value) -> anyhow::Result<Catalog> {
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::Catalog, v)
            .map_err(|e| anyhow::anyhow!("catalog failed schema validation: {e}"))?;
        let catalog: Catalog = serde_json::from_value(v.clone())?;
        Ok(catalog)
    }

    /// Splits `/<catalog-entry-id>/<upstream-path>` into the matching entry
    /// and the path to forward upstream. This is the routing convention
    /// every workload SDK is pointed at via `base_url_envs`:
    /// `route("/anthropic/v1/messages")` -> `(anthropic entry, "/v1/messages")`.
    pub fn route(&self, path: &str) -> Option<(&CatalogEntry, String)> {
        let trimmed = path.strip_prefix('/').unwrap_or(path);
        let (id, rest) = trimmed.split_once('/').unwrap_or((trimmed, ""));
        let entry = self.entries.iter().find(|e| e.id == id)?;
        Some((entry, format!("/{rest}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_catalog_json() -> serde_json::Value {
        json!({
            "entries": [
                {
                    "id": "anthropic",
                    "host": "api.anthropic.com",
                    "port": 443,
                    "position": "header",
                    "base_url_envs": { "ANTHROPIC_BASE_URL": "http://broker/anthropic" },
                    "credential_ref": { "kind": "Secret", "name": "anthropic-key", "key": "api-key" }
                },
                {
                    "id": "web",
                    "host": "example.com",
                    "port": 443,
                    "position": "header",
                    "base_url_envs": {}
                }
            ]
        })
    }

    #[test]
    fn parses_a_valid_catalog() {
        let catalog =
            Catalog::from_json(&sample_catalog_json()).expect("valid catalog should parse");
        assert_eq!(catalog.entries.len(), 2);
        assert_eq!(catalog.entries[0].id, "anthropic");
        assert_eq!(catalog.entries[0].position, CredentialPosition::Header);
        assert!(catalog.entries[0].credential_ref.is_some());
    }

    #[test]
    fn an_entry_with_no_credential_ref_is_a_passthrough_route() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let web = catalog.entries.iter().find(|e| e.id == "web").unwrap();
        assert!(web.credential_ref.is_none());
    }

    #[test]
    fn route_splits_the_catalog_id_from_the_upstream_path() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let (entry, upstream_path) = catalog
            .route("/anthropic/v1/messages")
            .expect("should match");
        assert_eq!(entry.id, "anthropic");
        assert_eq!(upstream_path, "/v1/messages");
    }

    #[test]
    fn route_returns_none_for_an_uncatalogued_id() {
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        assert!(catalog.route("/not-in-catalog/v1/messages").is_none());
    }

    #[test]
    fn from_json_rejects_a_catalog_missing_a_required_field() {
        let bad = json!({ "entries": [ { "id": "anthropic" } ] });
        assert!(Catalog::from_json(&bad).is_err());
    }
}
