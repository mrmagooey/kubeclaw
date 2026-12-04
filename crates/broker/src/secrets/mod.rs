//! Secret storage behind the broker (docs/specs/2026-10-10-v2-secret-backends.md section 4.1-4.2).
//!
//! The broker is the only component that ever holds a secret value. `SecretStore` is the seam every backend (file,
//! Kubernetes Secrets, Vault KV v2) implements; callers never build a backend path themselves: they build a
//! `SecretLocator`, and the locator is built ONLY by the broker (from a catalog `credential_ref`, or from a verified
//! token's principal and descriptor), never from anything a request supplies.

pub mod cache;
pub mod file;
pub mod routed;
// --- Task 2: Kubernetes-Secrets backend ---
pub mod kubernetes;
// --- end Task 2 ---
// --- Task 3: Vault backend ---
pub mod vault;
// --- end Task 3 ---

pub use cache::{is_cacheable, CachedSecretStore};
pub use file::FileSecretStore;
pub use kubernetes::KubernetesSecretStore;
pub use routed::RoutedSecretStore;
pub use vault::VaultSecretStore;

use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::catalog::{Catalog, SecretRef};

/// Error codes (exact strings, spec section 6) that appear in broker refusals and are mapped by the coordinator.
pub const CODE_SECRET_MISSING: &str = "secret_missing";
pub const CODE_BINDING_MISMATCH: &str = "binding_mismatch";
pub const CODE_SECRET_STORE_UNAVAILABLE: &str = "secret_store_unavailable";
pub const CODE_DESTINATION_DENIED: &str = "destination_denied";
pub const CODE_BACKEND_READ_ONLY: &str = "backend_read_only";

/// Lower-case hex of `bytes`.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whose managed secret: the operator-wide shared area, or one user's. The user variant is derived from a verified
/// token's `pri` only.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SecretOwner {
    Shared,
    User(Uuid),
}

impl SecretOwner {
    /// `shared`, or the user's hyphenated lower-case uuid: the label used in object names, paths and hashes.
    pub fn label(&self) -> String {
        match self {
            SecretOwner::Shared => "shared".to_string(),
            SecretOwner::User(u) => u.to_string(),
        }
    }
}

/// A pointer to a value somebody else owns (never written or deleted by KubeClaw). Always outside the managed area.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum ExternalRef {
    /// `kubeclaw-secrets-external/<name>#<key>` (the namespace is operator-supplied via `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`, fixed per process).
    K8s { name: String, key: String },
    /// `<mount>/<path>` (the KV v2 mount is the first segment) and the field inside the secret.
    Vault { path: String, field: String },
}

/// Where a value lives. Built only by the broker.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum SecretLocator {
    /// Legacy: a file `<secrets_dir>/<name>/<key>` (a mounted Kubernetes Secret). Read-only.
    File { name: String, key: String },
    /// KubeClaw-written: shared (admin-named) or one user's (key = service uuid).
    Managed { owner: SecretOwner, key: String },
    /// Read-only pointer to an operator-registered external secret.
    External(ExternalRef),
}

/// The destination a per-user secret was stored for. A user secret is only ever stamped onto a request to exactly this
/// host and port (property P3); the broker compares it with the descriptor's `host`/`port` on every use.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct HostBinding {
    pub host: String,
    pub port: u16,
}

/// A secret value (zeroised on drop) with its host binding, if it has one (per-user secrets always do).
#[derive(Clone)]
pub struct StoredSecret {
    pub value: Zeroizing<String>,
    pub binding: Option<HostBinding>,
}

/// `Debug` never prints the value.
impl std::fmt::Debug for StoredSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredSecret")
            .field("value", &"<redacted>")
            .field("binding", &self.binding)
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    /// The backend answered and there is no such secret.
    #[error("not found")]
    NotFound,
    /// This backend/locator combination is not permitted (a write to a read-only backend, an unsafe name, a locator
    /// kind the backend does not hold).
    #[error("denied")]
    Denied,
    /// The backend could not be reached or answered with a failure. Never falls back to anything (spec section 6).
    #[error("unavailable: {0}")]
    Unavailable(String),
}

/// A secret backend. `put` returns the new version. Implementations hold no secret value longer than a call needs.
#[async_trait::async_trait]
pub trait SecretStore: Send + Sync {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError>;
    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError>;
    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError>;
}

fn is_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-'
}

/// A managed-secret key: 1-128 characters of `[A-Za-z0-9._-]`, first character alphanumeric, no `..`. The same rule as
/// the `secret_meta.key` CHECK in migration 0034; every backend re-checks it before building a path or object name.
pub fn is_valid_secret_key(key: &str) -> bool {
    let b = key.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && b[0].is_ascii_alphanumeric()
        && b.iter().all(|c| is_name_char(*c))
        && !key.contains("..")
}

fn validate_k8s_ref(name: &str, key: &str) -> Result<(), String> {
    let n = name.as_bytes();
    let name_ok = !n.is_empty()
        && n.len() <= 253
        && n.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'.')
        && n[0].is_ascii_alphanumeric()
        && n[n.len() - 1].is_ascii_alphanumeric()
        && !name.contains("..");
    if !name_ok {
        return Err(format!("'{name}' is not a Kubernetes Secret name"));
    }
    let k = key.as_bytes();
    if k.is_empty()
        || k.len() > 253
        || !k.iter().all(|c| is_name_char(*c))
        || key == "."
        || key == ".."
    {
        return Err(format!("'{key}' is not a Kubernetes Secret data key"));
    }
    Ok(())
}

fn validate_vault_ref(path: &str, field: &str) -> Result<(), String> {
    let segments: Vec<&str> = path.split('/').collect();
    let path_ok = path.len() <= 512
        && segments.len() >= 2
        && segments
            .iter()
            .all(|s| !s.is_empty() && *s != "." && *s != ".." && s.bytes().all(is_name_char));
    if !path_ok {
        return Err(format!(
            "'{path}' is not a Vault path (expected <mount>/<path> with safe segments and no '.'/'..')"
        ));
    }
    let f = field.as_bytes();
    if f.is_empty() || f.len() > 128 || !f.iter().all(|c| is_name_char(*c)) {
        return Err(format!("'{field}' is not a Vault field name"));
    }
    Ok(())
}

/// Parses an operator-registered external pointer: `k8s:<name>#<key>` or `vault:<mount>/<path>#<field>`. Whether a Vault
/// path lies inside the managed prefix is the Vault store's check (it knows its prefix), not this parser's.
pub fn parse_external_ref(s: &str) -> anyhow::Result<ExternalRef> {
    if let Some(rest) = s.strip_prefix("k8s:") {
        let (name, key) = rest
            .split_once('#')
            .ok_or_else(|| anyhow::anyhow!("external ref '{s}': expected k8s:<name>#<key>"))?;
        validate_k8s_ref(name, key).map_err(|e| anyhow::anyhow!("external ref '{s}': {e}"))?;
        Ok(ExternalRef::K8s {
            name: name.to_string(),
            key: key.to_string(),
        })
    } else if let Some(rest) = s.strip_prefix("vault:") {
        let (path, field) = rest.split_once('#').ok_or_else(|| {
            anyhow::anyhow!("external ref '{s}': expected vault:<mount>/<path>#<field>")
        })?;
        validate_vault_ref(path, field).map_err(|e| anyhow::anyhow!("external ref '{s}': {e}"))?;
        Ok(ExternalRef::Vault {
            path: path.to_string(),
            field: field.to_string(),
        })
    } else {
        anyhow::bail!("external ref '{s}': expected a 'k8s:' or 'vault:' prefix")
    }
}

/// `kcs-<hex16(sha256(owner || 0x00 || key))>`: the Kubernetes object name of a managed secret, where `owner` is
/// `shared` or the user's uuid string. 20 characters, always a valid DNS-1123 name.
pub fn k8s_object_name(owner: &SecretOwner, key: &str) -> String {
    let mut h = Sha256::new();
    h.update(owner.label().as_bytes());
    h.update([0u8]);
    h.update(key.as_bytes());
    let digest = h.finalize();
    format!("kcs-{}", &hex_lower(&digest)[..16])
}

fn locator_from_ref(r: &SecretRef) -> Result<SecretLocator, String> {
    match r.kind.as_str() {
        // `Secret` is the legacy spelling of `file`. File names are checked when the file is read (a traversal
        // segment answers `Denied` per request), as they always were.
        "Secret" | "file" => Ok(SecretLocator::File {
            name: r.name.clone(),
            key: r.key.clone(),
        }),
        "k8s" => {
            validate_k8s_ref(&r.name, &r.key)?;
            Ok(SecretLocator::External(ExternalRef::K8s {
                name: r.name.clone(),
                key: r.key.clone(),
            }))
        }
        // In memory a vault ref carries <mount>/<path> in `name` and the field in `key` (catalog.rs, SecretRef).
        "vault" => {
            validate_vault_ref(&r.name, &r.key)?;
            Ok(SecretLocator::External(ExternalRef::Vault {
                path: r.name.clone(),
                field: r.key.clone(),
            }))
        }
        other => Err(format!(
            "credential_ref kind '{other}' is not one of Secret, file, k8s, vault"
        )),
    }
}

impl SecretLocator {
    /// The locator a static catalog entry's `credential_ref` names (spec 4.5). An unusable ref is `Denied`; the
    /// operator-facing reason is produced once at startup by `validate_catalog_secret_refs`.
    pub fn from_catalog_ref(r: &SecretRef) -> Result<Self, SecretError> {
        locator_from_ref(r).map_err(|_| SecretError::Denied)
    }
}

/// Startup check: every `k8s`/`vault` ref in the catalog must be well formed (the schema only checks shape). `Secret`
/// and `file` refs are not rejected here, to keep the long-standing per-request behaviour for a bad file ref.
pub fn validate_catalog_secret_refs(catalog: &Catalog) -> anyhow::Result<()> {
    for entry in &catalog.entries {
        if let Some(r) = &entry.credential_ref {
            locator_from_ref(r)
                .map_err(|m| anyhow::anyhow!("catalog entry '{}': {m}", entry.id))?;
        }
    }
    Ok(())
}

/// `KUBECLAW_SECRET_BACKEND`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretBackendKind {
    File,
    Kubernetes,
    Vault,
}

impl SecretBackendKind {
    /// `None` (variable unset) is the default `file`. Anything else must be exactly one of the three names; an empty or
    /// unknown value is an error, never the default.
    pub fn parse(raw: Option<&str>) -> anyhow::Result<Self> {
        match raw {
            None => Ok(SecretBackendKind::File),
            Some("file") => Ok(SecretBackendKind::File),
            Some("kubernetes") => Ok(SecretBackendKind::Kubernetes),
            Some("vault") => Ok(SecretBackendKind::Vault),
            Some(other) => anyhow::bail!(
                "KUBECLAW_SECRET_BACKEND='{other}' is not one of file, kubernetes, vault"
            ),
        }
    }
}

impl std::fmt::Display for SecretBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SecretBackendKind::File => "file",
            SecretBackendKind::Kubernetes => "kubernetes",
            SecretBackendKind::Vault => "vault",
        })
    }
}

pub const DEFAULT_CACHE_SECONDS: u64 = 60;
pub const MAX_CACHE_SECONDS: u64 = 3600;

/// `KUBECLAW_SECRET_CACHE_SECONDS`: unset = 60 s; `0` disables the cache; more than an hour is refused as a typo.
pub fn parse_cache_ttl(raw: Option<&str>) -> anyhow::Result<Duration> {
    let secs = match raw {
        None => DEFAULT_CACHE_SECONDS,
        Some(s) => s.trim().parse::<u64>().map_err(|e| {
            anyhow::anyhow!(
                "KUBECLAW_SECRET_CACHE_SECONDS='{s}' is not a whole number of seconds: {e}"
            )
        })?,
    };
    if secs > MAX_CACHE_SECONDS {
        anyhow::bail!(
            "KUBECLAW_SECRET_CACHE_SECONDS={secs} exceeds the maximum of {MAX_CACHE_SECONDS}"
        );
    }
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sref(kind: &str, name: &str, key: &str) -> SecretRef {
        SecretRef {
            kind: kind.into(),
            name: name.into(),
            key: key.into(),
        }
    }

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

    #[test]
    fn k8s_object_names_match_the_documented_derivation() {
        // sha256("shared" || 0x00 || "openai")[..16 hex]
        assert_eq!(
            k8s_object_name(&SecretOwner::Shared, "openai"),
            "kcs-17301591286dbc17"
        );
        let u = Uuid::parse_str("11111111-1111-1111-1111-111111111111").unwrap();
        assert_eq!(
            k8s_object_name(&SecretOwner::User(u), "openai"),
            "kcs-0ae7ce88d7f8a08d"
        );
        // The owner is part of the hash: same key, different owner, different object.
        assert_ne!(
            k8s_object_name(&SecretOwner::Shared, "openai"),
            k8s_object_name(&SecretOwner::User(u), "openai")
        );
        assert_eq!(
            k8s_object_name(&SecretOwner::Shared, "a"),
            "kcs-7ab4cf7cf7ad7409"
        );
        assert_eq!(
            k8s_object_name(&SecretOwner::Shared, "ab"),
            "kcs-7ea7cda70c916eff"
        );
    }

    #[test]
    fn k8s_object_names_are_always_valid_dns_labels() {
        let long = "k".repeat(128);
        for key in ["a", "Z_9.x-y", long.as_str()] {
            let n = k8s_object_name(&SecretOwner::Shared, key);
            assert_eq!(n.len(), 20, "{n}");
            assert!(n.starts_with("kcs-"));
            assert!(
                n[4..]
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
                "{n}"
            );
        }
    }

    #[test]
    fn secret_owner_labels() {
        assert_eq!(SecretOwner::Shared.label(), "shared");
        let u = Uuid::from_u128(0xABCD);
        assert_eq!(SecretOwner::User(u).label(), u.to_string());
    }

    #[test]
    fn external_refs_parse_and_reject() {
        assert_eq!(
            parse_external_ref("k8s:team-creds#api.token").unwrap(),
            ExternalRef::K8s {
                name: "team-creds".into(),
                key: "api.token".into()
            }
        );
        assert_eq!(
            parse_external_ref("vault:kv/team/slack#signing").unwrap(),
            ExternalRef::Vault {
                path: "kv/team/slack".into(),
                field: "signing".into()
            }
        );
        for bad in [
            "",
            "k8s:",
            "k8s:name",
            "k8s:name#",
            "k8s:#key",
            "k8s:Name#key",
            "k8s:-name#key",
            "k8s:na..me#key",
            "k8s:name#..",
            "k8s:name#a#b",
            "k8s:name#a/b",
            "vault:kv#f",
            "vault:kv/a",
            "vault:/kv/a#f",
            "vault:kv//a#f",
            "vault:kv/../sys#f",
            "vault:kv/./a#f",
            "vault:#f",
            "vault:#",
            "vault:kv/a/..#f",
            "vault:kv/a/.#f",
            "vault:kv/a/#f",
            "vault:kv/a#f#g",
            "vault:kv/a\\b#f",
            "vault:kv/a b#f",
            "vault:kv/a#",
            "vault:kv/a#f g",
            "aws:arn#x",
            "file:creds#key",
        ] {
            assert!(parse_external_ref(bad).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn vault_refs_keep_mount_and_path_together_and_field_apart() {
        let r = parse_external_ref("vault:kv/a/b/c#field.x").unwrap();
        assert_eq!(
            r,
            ExternalRef::Vault {
                path: "kv/a/b/c".into(),
                field: "field.x".into()
            }
        );
    }

    #[test]
    fn managed_keys_follow_the_secret_meta_rule() {
        let (max, over) = ("k".repeat(128), "k".repeat(129));
        for ok in [
            "a",
            "A1",
            "acme-key",
            "k.v_1",
            "00000000-0000-0000-0000-0000000000aa",
            max.as_str(),
        ] {
            assert!(is_valid_secret_key(ok), "{ok:?}");
        }
        for bad in [
            "",
            ".hidden",
            "-lead",
            "_lead",
            "a/b",
            "a\\b",
            "../x",
            "a..b",
            "has space",
            "a\0b",
            over.as_str(),
        ] {
            assert!(!is_valid_secret_key(bad), "{bad:?}");
        }
    }

    #[test]
    fn catalog_refs_map_onto_locators() {
        assert_eq!(
            SecretLocator::from_catalog_ref(&sref("Secret", "creds", "token")).unwrap(),
            SecretLocator::File {
                name: "creds".into(),
                key: "token".into()
            }
        );
        assert_eq!(
            SecretLocator::from_catalog_ref(&sref("file", "creds", "token")).unwrap(),
            SecretLocator::File {
                name: "creds".into(),
                key: "token".into()
            }
        );
        assert_eq!(
            SecretLocator::from_catalog_ref(&sref("k8s", "ext", "tok")).unwrap(),
            SecretLocator::External(ExternalRef::K8s {
                name: "ext".into(),
                key: "tok".into()
            })
        );
        assert_eq!(
            SecretLocator::from_catalog_ref(&sref("vault", "kv/team/slack", "signing")).unwrap(),
            SecretLocator::External(ExternalRef::Vault {
                path: "kv/team/slack".into(),
                field: "signing".into()
            })
        );
        for bad in [
            sref("aws", "n", "k"),
            sref("k8s", "Bad_Name", "k"),
            sref("vault", "kv", "f"),
            sref("vault", "kv/../sys", "f"),
        ] {
            assert!(
                matches!(
                    SecretLocator::from_catalog_ref(&bad),
                    Err(SecretError::Denied)
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn startup_validation_names_the_bad_entry_and_leaves_file_refs_alone() {
        let ok = Catalog::from_json(&serde_json::json!({"entries": [
            {"id": "a", "host": "h.example.com", "port": 443, "position": "header", "base_url_envs": {},
             "credential_ref": {"kind": "Secret", "name": "../traversal", "key": "k"}},
            {"id": "b", "host": "h.example.com", "port": 443, "position": "header", "base_url_envs": {},
             "credential_ref": {"kind": "vault", "path": "kv/team/slack", "field": "f"}}
        ]}))
        .unwrap();
        assert!(
            validate_catalog_secret_refs(&ok).is_ok(),
            "a legacy bad file ref keeps its per-request behaviour"
        );

        let bad = Catalog::from_json(&serde_json::json!({"entries": [
            {"id": "evil", "host": "h.example.com", "port": 443, "position": "header", "base_url_envs": {},
             "credential_ref": {"kind": "vault", "path": "kv/../sys", "field": "f"}}
        ]}))
        .unwrap();
        let err = validate_catalog_secret_refs(&bad).unwrap_err().to_string();
        assert!(err.contains("catalog entry 'evil'"), "{err}");
    }

    #[test]
    fn backend_kind_parsing_is_exact_and_unset_means_file() {
        assert_eq!(
            SecretBackendKind::parse(None).unwrap(),
            SecretBackendKind::File
        );
        assert_eq!(
            SecretBackendKind::parse(Some("file")).unwrap(),
            SecretBackendKind::File
        );
        assert_eq!(
            SecretBackendKind::parse(Some("kubernetes")).unwrap(),
            SecretBackendKind::Kubernetes
        );
        assert_eq!(
            SecretBackendKind::parse(Some("vault")).unwrap(),
            SecretBackendKind::Vault
        );
        for bad in ["", "File", "k8s", "etcd", " file", "vault "] {
            assert!(SecretBackendKind::parse(Some(bad)).is_err(), "{bad:?}");
        }
        assert_eq!(SecretBackendKind::Kubernetes.to_string(), "kubernetes");
    }

    #[test]
    fn cache_ttl_parsing_defaults_bounds_and_rejects() {
        assert_eq!(parse_cache_ttl(None).unwrap(), Duration::from_secs(60));
        assert_eq!(parse_cache_ttl(Some("0")).unwrap(), Duration::ZERO);
        assert_eq!(
            parse_cache_ttl(Some(" 15 ")).unwrap(),
            Duration::from_secs(15)
        );
        assert_eq!(
            parse_cache_ttl(Some("3600")).unwrap(),
            Duration::from_secs(3600)
        );
        for bad in ["", "abc", "-1", "1.5", "3601", "99999999999999999999"] {
            assert!(parse_cache_ttl(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn stored_secret_debug_never_prints_the_value() {
        let s = StoredSecret {
            value: Zeroizing::new("hunter2-very-secret".to_string()),
            binding: Some(HostBinding {
                host: "api.acme.test".into(),
                port: 443,
            }),
        };
        let shown = format!("{s:?}");
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(shown.contains("<redacted>") && shown.contains("api.acme.test"));
    }
}
