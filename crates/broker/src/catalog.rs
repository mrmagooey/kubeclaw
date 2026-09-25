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
/// `Header` keeps its original bare-string JSON shape (`"header"`) so every
/// catalog written before `Body`/`Basic` existed keeps deserialising
/// unchanged; `Body`/`Basic` carry a payload (which field to stamp, or
/// which field holds the Basic username) so they're `{"type": ..., ...}`
/// objects instead. Serde's derive can't mix a bare-string variant with
/// tagged-object variants in one enum, so (de)serialization is hand-written
/// below via an untagged intermediate representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialPosition {
    Header,
    /// Stamp the secret into a form field of this name, replacing any
    /// caller-supplied value for it.
    Body {
        field: String,
    },
    /// Stamp `Authorization: Basic base64(<username_field's body value>:<secret>)`.
    Basic {
        username_field: String,
    },
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CredentialPositionRepr {
    Header(String),
    Tagged {
        #[serde(rename = "type")]
        kind: String,
        #[serde(default)]
        field: Option<String>,
        #[serde(default)]
        username_field: Option<String>,
    },
}

impl<'de> Deserialize<'de> for CredentialPosition {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        match CredentialPositionRepr::deserialize(deserializer)? {
            CredentialPositionRepr::Header(s) if s == "header" => Ok(CredentialPosition::Header),
            CredentialPositionRepr::Header(s) => Err(D::Error::custom(format!(
                "unknown credential position {s:?}"
            ))),
            CredentialPositionRepr::Tagged {
                kind,
                field,
                username_field,
            } => match kind.as_str() {
                "body" => field
                    .map(|field| CredentialPosition::Body { field })
                    .ok_or_else(|| {
                        D::Error::custom("credential position 'body' requires a 'field'")
                    }),
                "basic" => username_field
                    .map(|username_field| CredentialPosition::Basic { username_field })
                    .ok_or_else(|| {
                        D::Error::custom("credential position 'basic' requires a 'username_field'")
                    }),
                other => Err(D::Error::custom(format!(
                    "unknown credential position type {other:?}"
                ))),
            },
        }
    }
}

impl Serialize for CredentialPosition {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;
        match self {
            CredentialPosition::Header => serializer.serialize_str("header"),
            CredentialPosition::Body { field } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "body")?;
                m.serialize_entry("field", field)?;
                m.end()
            }
            CredentialPosition::Basic { username_field } => {
                let mut m = serializer.serialize_map(Some(2))?;
                m.serialize_entry("type", "basic")?;
                m.serialize_entry("username_field", username_field)?;
                m.end()
            }
        }
    }
}

/// The scheme the broker uses to originate the *upstream* leg of a request.
/// Added 2026-09-12 (spec §5.1 amendment) after the e2e work found the
/// broker could only ever reach publicly-CA-signed HTTPS hosts — the
/// upstream URL was hardcoded to `https://`, which structurally ruled out
/// fronting an in-cluster service (a RAG capability, an internal API) that
/// is normally reached over plain HTTP on the cluster network rather than
/// the public internet.
///
/// Defaults to `Https` via `Default` + `#[serde(default)]` on
/// `CatalogEntry::scheme`, so every catalog that predates this field, and
/// every existing test, keeps its exact prior behavior. This is deliberately
/// *only* a scheme switch: it does not add custom CA trust or
/// `danger_accept_invalid_certs` to the production client. A self-signed
/// HTTPS upstream is still unsupported and stays deferred to M2 — `Http` is
/// the escape hatch for an in-cluster upstream that has no TLS at all, not a
/// way to skip certificate validation for one that does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UpstreamScheme {
    Http,
    #[default]
    Https,
}

impl std::fmt::Display for UpstreamScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamScheme::Http => write!(f, "http"),
            UpstreamScheme::Https => write!(f, "https"),
        }
    }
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
    #[serde(default)]
    pub scheme: UpstreamScheme,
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

/// The property names allowed on a catalog entry, across both `oneOf`
/// branches of the schema (Host: `host`+`port`; Range: `cidr`+`ports`).
/// Used only to build operator-facing error messages -- this does not
/// reimplement schema validation, it just explains a validation failure
/// the schema already caught.
const HOST_ONLY_KEYS: &[&str] = &["host", "port"];
const RANGE_ONLY_KEYS: &[&str] = &["cidr", "ports"];
const CATALOG_ENTRY_ALLOWED_KEYS: &[&str] = &[
    "id",
    "host",
    "port",
    "cidr",
    "ports",
    "scheme",
    "position",
    "base_url_envs",
    "credential_ref",
];

/// Builds a precise, operator-facing message for the two catalog schema
/// failures that matter in practice (a mixed-shape entry, an entry naming a
/// key from neither shape) by inspecting the entry the raw schema error
/// pointed at. Returns `None` -- and the caller falls back to the raw
/// schema error -- for anything it can't confidently explain: an entry with
/// no (string) `id`, a pointer that doesn't resolve, or any other kind of
/// schema failure (e.g. a missing required field).
fn legible_catalog_entry_error(v: &serde_json::Value, pointer: &str) -> Option<String> {
    let entry = v.pointer(pointer)?.as_object()?;
    let id = entry.get("id")?.as_str()?;

    let has_host_field = HOST_ONLY_KEYS.iter().any(|k| entry.contains_key(*k));
    let has_range_field = RANGE_ONLY_KEYS.iter().any(|k| entry.contains_key(*k));
    if has_host_field && has_range_field {
        let host_fields: Vec<_> = HOST_ONLY_KEYS
            .iter()
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        let range_fields: Vec<_> = RANGE_ONLY_KEYS
            .iter()
            .filter(|k| entry.contains_key(**k))
            .copied()
            .collect();
        return Some(format!(
            "catalog entry {id:?} mixes Host fields ({}) with Range fields ({}); an entry must be either a Host entry (host+port) or a Range entry (cidr+ports), not both",
            host_fields.join(", "),
            range_fields.join(", "),
        ));
    }

    if let Some(unknown_key) = entry
        .keys()
        .find(|k| !CATALOG_ENTRY_ALLOWED_KEYS.contains(&k.as_str()))
    {
        return Some(format!(
            "catalog entry {id:?} sets unknown field {unknown_key:?}, which belongs to neither the Host nor the Range shape",
        ));
    }

    None
}

impl Catalog {
    /// Parses and validates operator-authored catalog JSON. Validation runs
    /// against the schema owned by kubeclaw-proto (Task 3) *before* serde
    /// ever touches the data, so a malformed catalog on disk fails with a
    /// schema error naming the bad field, not a generic deserialize panic
    /// four call frames inside the reverse proxy at request time.
    ///
    /// The raw schema error just says an entry didn't match the `oneOf` --
    /// true but useless to an operator. For the two failure modes that
    /// matter (a mixed-shape entry, an entry naming a key from neither
    /// shape) `legible_catalog_entry_error` builds a message naming the
    /// entry's `id` and the offending field(s); anything else falls back to
    /// the raw schema error.
    pub fn from_json(v: &serde_json::Value) -> anyhow::Result<Catalog> {
        if let Err(e) = kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::Catalog, v) {
            let message = legible_catalog_entry_error(v, &e.pointer)
                .unwrap_or_else(|| format!("catalog failed schema validation: {e}"));
            return Err(anyhow::anyhow!(message));
        }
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

    #[test]
    fn an_entry_omitting_scheme_defaults_to_https() {
        // Backward compatibility guarantee: every catalog written before
        // `scheme` existed, and every existing test fixture, must keep
        // behaving exactly as before. If a later refactor ever flips the
        // default, this is the test that must fail.
        let catalog = Catalog::from_json(&sample_catalog_json()).unwrap();
        let anthropic = catalog
            .entries
            .iter()
            .find(|e| e.id == "anthropic")
            .unwrap();
        assert_eq!(anthropic.scheme, UpstreamScheme::Https);
    }

    #[test]
    fn an_entry_with_scheme_http_is_honoured() {
        let json = json!({
            "entries": [
                {
                    "id": "internal",
                    "host": "internal-svc.cluster.local",
                    "port": 8080,
                    "scheme": "http",
                    "position": "header",
                    "base_url_envs": {}
                }
            ]
        });
        let catalog = Catalog::from_json(&json).expect("valid catalog should parse");
        let internal = catalog.entries.iter().find(|e| e.id == "internal").unwrap();
        assert_eq!(internal.scheme, UpstreamScheme::Http);
    }

    #[test]
    fn a_mixed_shape_entry_error_names_the_entry_id_and_both_conflicting_fields() {
        let bad = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                                     "cidr":"10.0.0.0/8","ports":[443],
                                     "position":"header","base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        // Note: the raw schema error also embeds the entire failing JSON
        // instance verbatim, so it would trivially "contain" "mixed"/"host"/
        // "cidr" too -- that's not a meaningful assertion (it's the exact
        // trap a previous, vacuous version of this test fell into). Assert
        // on the actual sentence our message-building code produces, and
        // that the raw oneOf boilerplate is gone.
        assert_eq!(
            err,
            "catalog entry \"mixed\" mixes Host fields (host, port) with Range fields (cidr, ports); an entry must be either a Host entry (host+port) or a Range entry (cidr+ports), not both"
        );
        assert!(
            !err.contains("is not valid under any of the schemas"),
            "should replace the raw oneOf boilerplate; got: {err}"
        );
    }

    #[test]
    fn a_mixed_shape_entrys_positive_control_is_a_plain_host_entry() {
        // Same entry as above, minus the conflicting Range fields: a plain
        // Host entry, which must load cleanly.
        let good = json!({"entries":[{"id":"mixed","host":"example.com","port":443,
                                      "position":"header","base_url_envs":{}}]});
        let catalog = Catalog::from_json(&good).expect("host-only entry should parse");
        assert_eq!(catalog.entries[0].id, "mixed");
    }

    #[test]
    fn an_auth_required_entry_error_names_the_entry_id_and_that_key() {
        let bad = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                                     "position":"header","base_url_envs":{},
                                     "auth_required":false}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        // Same caveat as above: assert the actual sentence, not a substring
        // that the raw schema error's embedded JSON would satisfy anyway.
        assert_eq!(
            err,
            "catalog entry \"anthropic\" sets unknown field \"auth_required\", which belongs to neither the Host nor the Range shape"
        );
        assert!(
            !err.contains("is not valid under any of the schemas"),
            "should replace the raw oneOf boilerplate; got: {err}"
        );
    }

    #[test]
    fn an_auth_required_entrys_positive_control_is_the_same_entry_without_it() {
        let good = json!({"entries":[{"id":"anthropic","host":"api.anthropic.com","port":443,
                                      "position":"header","base_url_envs":{}}]});
        let catalog = Catalog::from_json(&good).expect("entry without auth_required should parse");
        assert_eq!(catalog.entries[0].id, "anthropic");
    }

    #[test]
    fn an_other_kind_of_schema_failure_still_surfaces_via_the_fallback_message() {
        // Missing the required `position` field is neither a mixed-shape
        // entry nor an unknown key, so the legible-message path has nothing
        // to say and the raw schema error must still come through.
        let bad = json!({"entries":[{"id":"broken","host":"example.com","port":443,
                                     "base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "should fall back to the raw schema error; got: {err}"
        );
        assert!(
            !err.contains("mixes"),
            "should not claim a mixed shape; got: {err}"
        );
        assert!(
            !err.contains("unknown field"),
            "should not claim an unknown field; got: {err}"
        );
    }

    #[test]
    fn an_entry_with_no_id_does_not_panic_and_falls_back_to_the_raw_error() {
        let bad = json!({"entries":[{"host":"example.com","port":443,
                                     "cidr":"10.0.0.0/8","ports":[443],
                                     "position":"header","base_url_envs":{}}]});
        let err = Catalog::from_json(&bad).unwrap_err().to_string();
        assert!(
            err.contains("failed schema validation"),
            "should fall back to the raw schema error; got: {err}"
        );
    }
}
