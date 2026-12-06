//! Secret backends from the coordinator's side (docs/specs/2026-10-10-v2-secret-backends.md). The coordinator never holds a
//! stored secret value: it forwards writes to the broker (`writer`), owns the lifecycle of services and their keys, and
//! resolves a turn's service references into signed descriptors.

pub mod chat;
pub mod lifecycle;
pub mod names;
pub mod notice;
pub mod resolve;
pub mod service_spec;
pub mod user_services;
pub mod writer;

use std::path::PathBuf;

use anyhow::Context;
use kubeclaw_broker::secrets::vault::path_in_managed_area;
use kubeclaw_broker::secrets::{parse_external_ref, ExternalRef};

/// Where the coordinator reaches the broker's internal (coordinator-only) listener when `KUBECLAW_BROKER_INTERNAL_URL` is unset.
pub const DEFAULT_BROKER_INTERNAL_URL: &str = "http://broker:8444";

/// `KUBECLAW_SECRET_BACKEND`. The coordinator needs it only to refuse external references the broker could never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    File,
    Kubernetes,
    Vault,
}

impl BackendKind {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        match raw {
            "file" => Ok(Self::File),
            "kubernetes" => Ok(Self::Kubernetes),
            "vault" => Ok(Self::Vault),
            other => anyhow::bail!(
                "KUBECLAW_SECRET_BACKEND must be file, kubernetes or vault, got {other:?}"
            ),
        }
    }
}

/// The Vault subtree the broker manages (`<mount>/<prefix>/...`). An external reference must not address it (P5): the
/// coordinator refuses at register time, the broker again at read time. The decision itself is the broker's
/// [`path_in_managed_area`] (one definition of "inside", fail closed on anything not a plain path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaultManagedArea {
    kv_mount: String,
    prefix: String,
}

impl VaultManagedArea {
    /// `mount` and `prefix` may each contain `/`; empty segments are collapsed. Both are required and neither may traverse.
    pub fn new(mount: &str, prefix: &str) -> anyhow::Result<Self> {
        let mut out = Vec::new();
        for (what, raw) in [
            ("KUBECLAW_VAULT_KV_MOUNT", mount),
            ("KUBECLAW_VAULT_PREFIX", prefix),
        ] {
            let parts: Vec<&str> = raw.split('/').filter(|s| !s.is_empty()).collect();
            if parts.is_empty() {
                anyhow::bail!("{what} must not be empty");
            }
            if parts.iter().any(|p| *p == "." || *p == "..") {
                anyhow::bail!("{what} must not contain . or .. segments");
            }
            out.push(parts.join("/"));
        }
        let prefix = out.pop().expect("two entries");
        let kv_mount = out.pop().expect("two entries");
        Ok(Self { kv_mount, prefix })
    }

    /// Whether `path` (`<mount>/<path>` as written in a `vault:` reference) is at or under the managed subtree, or cannot be
    /// shown to lie outside it.
    pub fn contains(&self, path: &str) -> bool {
        path_in_managed_area(&self.kv_mount, &self.prefix, path)
    }
}

/// The coordinator's secret-backend view, read once at startup.
#[derive(Debug, Clone)]
pub struct SecretsConfig {
    pub backend: BackendKind,
    /// Origin of the broker's internal listener, e.g. `http://broker:8444` (`KUBECLAW_BROKER_INTERNAL_URL`).
    pub broker_internal_url: String,
    /// `KUBECLAW_SERVICE_POLICY_PATH`: the boundary policy file; `None` means user services are disabled (spec section 4.4).
    pub service_policy_path: Option<PathBuf>,
    /// `Some` iff `backend == Vault`.
    pub vault_area: Option<VaultManagedArea>,
}

impl Default for SecretsConfig {
    fn default() -> Self {
        Self {
            backend: BackendKind::File,
            broker_internal_url: DEFAULT_BROKER_INTERNAL_URL.to_string(),
            service_policy_path: None,
            vault_area: None,
        }
    }
}

impl SecretsConfig {
    /// Every malformed value is a startup error, never a silent default (a typo in `KUBECLAW_SECRET_BACKEND` must not become `file`).
    pub fn from_lookup(get: impl Fn(&str) -> Option<std::ffi::OsString>) -> anyhow::Result<Self> {
        let read = |name: &str| -> anyhow::Result<Option<String>> {
            match get(name) {
                None => Ok(None),
                Some(raw) => raw
                    .into_string()
                    .map(Some)
                    .map_err(|_| anyhow::anyhow!("{name} is not valid UTF-8")),
            }
        };
        let backend = match read("KUBECLAW_SECRET_BACKEND")? {
            None => BackendKind::File,
            Some(raw) => BackendKind::parse(&raw)?,
        };
        let broker_internal_url = read("KUBECLAW_BROKER_INTERNAL_URL")?
            .unwrap_or_else(|| DEFAULT_BROKER_INTERNAL_URL.to_string());
        let parsed = reqwest::Url::parse(&broker_internal_url).with_context(|| {
            format!("KUBECLAW_BROKER_INTERNAL_URL {broker_internal_url:?} is not a URL")
        })?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some()
                && matches!(parsed.path(), "" | "/")
                && parsed.query().is_none()
                && parsed.fragment().is_none(),
            "KUBECLAW_BROKER_INTERNAL_URL must be an http(s) origin with no path, query or fragment, got {broker_internal_url:?}"
        );
        let service_policy_path = read("KUBECLAW_SERVICE_POLICY_PATH")?
            .filter(|p| !p.is_empty())
            .map(PathBuf::from);
        let vault_area = if backend == BackendKind::Vault {
            let mount = read("KUBECLAW_VAULT_KV_MOUNT")?.ok_or_else(|| {
                anyhow::anyhow!(
                    "KUBECLAW_VAULT_KV_MOUNT must be set when KUBECLAW_SECRET_BACKEND=vault"
                )
            })?;
            let prefix = read("KUBECLAW_VAULT_PREFIX")?.ok_or_else(|| {
                anyhow::anyhow!(
                    "KUBECLAW_VAULT_PREFIX must be set when KUBECLAW_SECRET_BACKEND=vault"
                )
            })?;
            Some(VaultManagedArea::new(&mount, &prefix)?)
        } else {
            None
        };
        Ok(Self {
            backend,
            broker_internal_url,
            service_policy_path,
            vault_area,
        })
    }
}

/// Validates an external reference for registration: it parses, its kind is one the active backend can read, and (Vault) it does
/// not address the managed subtree. The error strings are the 400 `message`s of `POST /admin/secrets`;
/// a malformed reference names the expected syntax, never the reference.
pub fn check_external_ref(cfg: &SecretsConfig, raw: &str) -> Result<ExternalRef, String> {
    // The parser's text quotes the reference; only its "expected <syntax>" half (a fixed text) is the message.
    let parsed =
        parse_external_ref(raw).map_err(|e| match e.to_string().split_once("expected ") {
            Some((_, syntax)) => format!("malformed external reference: expected {syntax}"),
            None => "malformed external reference".to_string(),
        })?;
    match (&parsed, cfg.backend) {
        (ExternalRef::K8s { .. }, BackendKind::Kubernetes) => Ok(parsed),
        (ExternalRef::Vault { path, .. }, BackendKind::Vault) => {
            let Some(area) = &cfg.vault_area else {
                return Err("the vault managed area is not configured".to_string());
            };
            if area.contains(path) {
                Err("external reference points into the managed secret area".to_string())
            } else {
                Ok(parsed)
            }
        }
        _ => {
            Err("external reference kind does not match the configured secret backend".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| {
            owned
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| OsString::from(v))
        }
    }

    fn vault_cfg() -> SecretsConfig {
        SecretsConfig {
            backend: BackendKind::Vault,
            vault_area: Some(VaultManagedArea::new("secret", "kubeclaw").unwrap()),
            ..SecretsConfig::default()
        }
    }

    fn k8s_cfg() -> SecretsConfig {
        SecretsConfig {
            backend: BackendKind::Kubernetes,
            ..SecretsConfig::default()
        }
    }

    #[test]
    fn the_default_config_is_the_file_backend_and_the_in_namespace_broker() {
        let c = SecretsConfig::from_lookup(lookup(&[])).unwrap();
        assert_eq!(c.backend, BackendKind::File);
        assert_eq!(c.broker_internal_url, "http://broker:8444");
        assert!(c.service_policy_path.is_none());
        assert!(c.vault_area.is_none());
    }

    #[test]
    fn an_unknown_backend_or_a_bad_internal_url_is_a_startup_error_never_a_default() {
        assert!(SecretsConfig::from_lookup(lookup(&[("KUBECLAW_SECRET_BACKEND", "aws")])).is_err());
        assert!(SecretsConfig::from_lookup(lookup(&[("KUBECLAW_SECRET_BACKEND", "")])).is_err());
        assert!(SecretsConfig::from_lookup(lookup(&[(
            "KUBECLAW_BROKER_INTERNAL_URL",
            "ftp://b:8444"
        )]))
        .is_err());
        assert!(SecretsConfig::from_lookup(lookup(&[(
            "KUBECLAW_BROKER_INTERNAL_URL",
            "http://b:8444/internal"
        )]))
        .is_err());
        assert!(
            SecretsConfig::from_lookup(lookup(&[("KUBECLAW_BROKER_INTERNAL_URL", "")])).is_err()
        );
    }

    #[test]
    fn the_vault_backend_requires_a_mount_and_a_prefix() {
        assert!(
            SecretsConfig::from_lookup(lookup(&[("KUBECLAW_SECRET_BACKEND", "vault")])).is_err()
        );
        assert!(SecretsConfig::from_lookup(lookup(&[
            ("KUBECLAW_SECRET_BACKEND", "vault"),
            ("KUBECLAW_VAULT_KV_MOUNT", "secret"),
        ]))
        .is_err());
        let c = SecretsConfig::from_lookup(lookup(&[
            ("KUBECLAW_SECRET_BACKEND", "vault"),
            ("KUBECLAW_VAULT_KV_MOUNT", "secret"),
            ("KUBECLAW_VAULT_PREFIX", "kubeclaw"),
            ("KUBECLAW_SERVICE_POLICY_PATH", "/etc/kubeclaw/policy.json"),
        ]))
        .unwrap();
        assert_eq!(c.backend, BackendKind::Vault);
        assert!(c.vault_area.is_some());
        assert_eq!(
            c.service_policy_path.as_deref(),
            Some(std::path::Path::new("/etc/kubeclaw/policy.json"))
        );
    }

    #[test]
    fn managed_area_contains_table() {
        let area = VaultManagedArea::new("secret", "kubeclaw").unwrap();
        assert!(area.contains("secret/kubeclaw/shared/x"));
        assert!(area.contains("secret/kubeclaw"));
        assert!(
            area.contains("secret//kubeclaw//users/u/k"),
            "empty segments are collapsed"
        );
        assert!(
            !area.contains("secret/kubeclaw-other/x"),
            "a sibling that merely shares a string prefix is outside"
        );
        assert!(!area.contains("secret/team/x"));
        assert!(
            !area.contains("other/kubeclaw/x"),
            "a different mount is a different engine"
        );
        assert!(!area.contains("secret"));
        // Fail closed: a traversal segment cannot be shown to stay outside, so it counts as inside.
        assert!(area.contains("secret/team/../kubeclaw/shared/x"));
        assert!(area.contains("secret/./x"));
        // A multi-segment mount and prefix.
        let nested = VaultManagedArea::new("kv/v2", "org/kubeclaw").unwrap();
        assert!(nested.contains("kv/v2/org/kubeclaw/shared/x"));
        assert!(!nested.contains("kv/v2/org/other/x"));
    }

    #[test]
    fn managed_area_rejects_empty_or_traversing_config() {
        assert!(VaultManagedArea::new("", "kubeclaw").is_err());
        assert!(VaultManagedArea::new("secret", "").is_err());
        assert!(VaultManagedArea::new("secret", "/").is_err());
        assert!(VaultManagedArea::new("secret", "a/../b").is_err());
    }

    #[test]
    fn p5_vault_ref_into_managed_area_refused_at_register() {
        let cfg = vault_cfg();
        assert_eq!(
            check_external_ref(&cfg, "vault:secret/kubeclaw/shared/stolen#value").unwrap_err(),
            "external reference points into the managed secret area"
        );
        assert_eq!(
            check_external_ref(&cfg, "vault:secret/kubeclaw/users/u/k#value").unwrap_err(),
            "external reference points into the managed secret area"
        );
        // The broker's parser refuses traversal outright, so this one fails earlier (still a refusal, never accepted).
        assert!(check_external_ref(&cfg, "vault:secret/x/../kubeclaw/shared/s#value").is_err());
        // Case folding and the KV v2 API spellings count as inside (the broker's own rule).
        for aliased in [
            "vault:secret/KubeClaw/shared/s#value",
            "vault:secret/data/kubeclaw/shared/s#value",
            "vault:secret/metadata/kubeclaw/shared/s#value",
        ] {
            assert_eq!(
                check_external_ref(&cfg, aliased).unwrap_err(),
                "external reference points into the managed secret area",
                "{aliased}"
            );
        }
        // Positive control: the same shape outside the area is accepted.
        assert!(check_external_ref(&cfg, "vault:secret/team/acme#token").is_ok());
        assert!(check_external_ref(&cfg, "vault:other/kubeclaw/shared/s#value").is_ok());
    }

    #[test]
    fn external_ref_kind_must_match_the_backend() {
        assert_eq!(
            check_external_ref(&k8s_cfg(), "vault:secret/team/acme#token").unwrap_err(),
            "external reference kind does not match the configured secret backend"
        );
        assert_eq!(
            check_external_ref(&vault_cfg(), "k8s:acme-creds#token").unwrap_err(),
            "external reference kind does not match the configured secret backend"
        );
        assert_eq!(
            check_external_ref(&SecretsConfig::default(), "k8s:acme-creds#token").unwrap_err(),
            "external reference kind does not match the configured secret backend",
            "the file backend holds no external refs"
        );
        assert!(check_external_ref(&k8s_cfg(), "k8s:acme-creds#token").is_ok());
        // The parser's text passes through, so the caller learns the expected syntax.
        let err = check_external_ref(&k8s_cfg(), "not a ref").unwrap_err();
        assert!(err.contains("malformed external reference"), "{err}");
        assert!(
            err.contains("expected a 'k8s:' or 'vault:' prefix"),
            "{err}"
        );
        let err = check_external_ref(&k8s_cfg(), "k8s:acme-creds").unwrap_err();
        assert!(err.contains("expected k8s:<name>#<key>"), "{err}");
        let err = check_external_ref(&vault_cfg(), "vault:secret/team").unwrap_err();
        assert!(
            err.contains("expected vault:<mount>/<path>#<field>"),
            "{err}"
        );
        assert!(check_external_ref(&k8s_cfg(), "k8s:#token")
            .unwrap_err()
            .contains("malformed external reference"));
    }
}
