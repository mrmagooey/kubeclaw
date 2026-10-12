//! `VaultSecretStore`: HashiCorp Vault KV v2 backend of the broker's `SecretStore`
//! (docs/specs/2026-10-10-v2-secret-backends.md §4.1).
//!
//! * **Managed** secrets: `<kv_mount>/data/<prefix>/shared/<key>` and
//!   `<kv_mount>/data/<prefix>/users/<uuid>/<key>`, fields `value` and, for user secrets,
//!   `host` and `port` (the host binding). The owner uuid is a path segment taken from the
//!   `SecretOwner` the BROKER built, never from the key (keys cannot contain `/`), so one
//!   user's key can never address another's path (P4). `put` writes a new KV version; `delete`
//!   deletes the metadata, i.e. every version.
//! * **External** secrets (`vault:<mount>/<path>#<field>`) are read-only and must NOT lie under
//!   `<kv_mount>/<prefix>` (P5): [`path_in_managed_area`] decides, and anything that is not a plain
//!   `[A-Za-z0-9._-]` segment path counts as inside. The coordinator runs the same function when
//!   an operator registers a ref (Task 6); the broker re-checks on every read.
//! * Authentication: Kubernetes auth with the broker's service account (`auth/kubernetes/login`,
//!   role from `KUBECLAW_VAULT_ROLE`) or a token read from `KUBECLAW_VAULT_TOKEN_FILE` (Vault
//!   Agent and friends). One 403 invalidates exactly the token used and retries once with a
//!   fresh login / re-read file; Kubernetes-auth tokens are also refreshed at 80% of their lease.
//! * No redirects, no proxy environment, bounded timeouts, bounded response size. Error values
//!   are fixed strings: nothing from a Vault response or a request body is ever put in a
//!   `SecretError`.
//!
//! The store keeps no value cache. The shared/external TTL cache is `CachedSecretStore`
//! (Task 1) and never holds per-user values, so a Vault outage cannot be bridged by a stale
//! per-user secret.
//!
//! Accepted residual: HTTP buffers (request body, response body, parsed JSON) inside
//! reqwest/serde are not zeroed; everything this module owns is `Zeroizing`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;
use zeroize::Zeroizing;

use super::{
    ExternalRef, HostBinding, SecretError, SecretLocator, SecretOwner, SecretStore, StoredSecret,
};

pub const DEFAULT_KV_MOUNT: &str = "secret";
pub const DEFAULT_PREFIX: &str = "kubeclaw";
/// Where a pod's projected service account token lives.
pub const DEFAULT_SA_TOKEN_PATH: &str = "/var/run/secrets/kubernetes.io/serviceaccount/token";
/// The Kubernetes auth method's mount in Vault.
const AUTH_MOUNT: &str = "kubernetes";
const MAX_RESPONSE_BYTES: usize = 1 << 20;
const MAX_SEGMENT_LEN: usize = 128;
const FIELD_VALUE: &str = "value";
const FIELD_HOST: &str = "host";
const FIELD_PORT: &str = "port";

#[derive(Clone, Debug)]
pub enum VaultAuth {
    /// Kubernetes auth: log in with the service account JWT at `jwt_path` as `role`.
    Kubernetes { role: String, jwt_path: PathBuf },
    /// A Vault token read from a file (re-read on 403).
    TokenFile { path: PathBuf },
}

#[derive(Clone, Debug)]
pub struct VaultConfig {
    pub addr: String,
    pub auth: VaultAuth,
    pub kv_mount: String,
    pub prefix: String,
    /// `KUBECLAW_VAULT_CA_BUNDLE`. When set it PINS trust: only these CAs are accepted for
    /// Vault, the built-in roots are disabled.
    pub ca_bundle_pem: Option<Vec<u8>>,
    pub timeout: Duration,
}

fn is_valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_SEGMENT_LEN
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// `a/b/c` with every segment valid: no empty segment (so no leading, trailing or doubled
/// slash), no `.`/`..`, only the safe alphabet (so no `%`, `\`, `?`, `#`, whitespace or control
/// character).
fn is_plain_path(p: &str) -> bool {
    !p.is_empty() && p.split('/').all(is_valid_segment)
}

fn plaintext_allowed(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    !host.contains('.') || host.ends_with(".svc") || host.ends_with(".svc.cluster.local")
}

impl VaultConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(&|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let non_empty = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let addr = non_empty("KUBECLAW_VAULT_ADDR").ok_or_else(|| {
            anyhow::anyhow!("KUBECLAW_VAULT_ADDR is required when KUBECLAW_SECRET_BACKEND=vault")
        })?;
        let auth = match (
            non_empty("KUBECLAW_VAULT_TOKEN_FILE"),
            non_empty("KUBECLAW_VAULT_ROLE"),
        ) {
            (Some(path), None) => VaultAuth::TokenFile {
                path: PathBuf::from(path),
            },
            (None, Some(role)) => VaultAuth::Kubernetes {
                role,
                jwt_path: PathBuf::from(DEFAULT_SA_TOKEN_PATH),
            },
            (Some(_), Some(_)) => anyhow::bail!(
                "set exactly one of KUBECLAW_VAULT_TOKEN_FILE and KUBECLAW_VAULT_ROLE, not both"
            ),
            (None, None) => anyhow::bail!(
                "KUBECLAW_SECRET_BACKEND=vault needs KUBECLAW_VAULT_ROLE (Kubernetes auth) or \
                 KUBECLAW_VAULT_TOKEN_FILE (token auth)"
            ),
        };
        let ca_bundle_pem = match non_empty("KUBECLAW_VAULT_CA_BUNDLE") {
            Some(path) => Some(
                std::fs::read(&path)
                    .map_err(|e| anyhow::anyhow!("reading KUBECLAW_VAULT_CA_BUNDLE {path}: {e}"))?,
            ),
            None => None,
        };
        let cfg = Self {
            addr,
            auth,
            kv_mount: non_empty("KUBECLAW_VAULT_KV_MOUNT")
                .unwrap_or_else(|| DEFAULT_KV_MOUNT.to_string()),
            prefix: non_empty("KUBECLAW_VAULT_PREFIX")
                .unwrap_or_else(|| DEFAULT_PREFIX.to_string()),
            ca_bundle_pem,
            timeout: Duration::from_secs(10),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Checks the address, mount and prefix; returns the normalised base URL (no trailing
    /// slash). Fails closed: a malformed value is an error, never a default.
    pub fn validate(&self) -> anyhow::Result<String> {
        let url = reqwest::Url::parse(&self.addr)
            .map_err(|e| anyhow::anyhow!("KUBECLAW_VAULT_ADDR is not a valid URL: {e}"))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !(url.path().is_empty() || url.path() == "/")
        {
            anyhow::bail!(
                "KUBECLAW_VAULT_ADDR must be a bare scheme://host[:port] (no userinfo, path, query or fragment)"
            );
        }
        let host = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("KUBECLAW_VAULT_ADDR has no host"))?;
        match url.scheme() {
            "https" => {}
            "http" if plaintext_allowed(host) => {}
            "http" => anyhow::bail!(
                "KUBECLAW_VAULT_ADDR uses plain http to '{host}': only loopback, single-label and \
                 *.svc / *.svc.cluster.local hosts may do that; use https"
            ),
            other => anyhow::bail!("KUBECLAW_VAULT_ADDR has unsupported scheme '{other}'"),
        }
        if !is_plain_path(&self.kv_mount) {
            anyhow::bail!(
                "KUBECLAW_VAULT_KV_MOUNT must be one or more [A-Za-z0-9._-] segments separated by '/'"
            );
        }
        if !is_plain_path(&self.prefix) {
            anyhow::bail!(
                "KUBECLAW_VAULT_PREFIX must be one or more [A-Za-z0-9._-] segments separated by '/'"
            );
        }
        Ok(url.as_str().trim_end_matches('/').to_string())
    }
}

/// True if an external ref path (`<mount>/<path>`, as written after `vault:` and before `#`)
/// lies inside the managed area `<kv_mount>/<prefix>/...`, **or cannot be proven to lie
/// outside it**. Fails closed on anything that is not a plain `[A-Za-z0-9._-]` segment path, and
/// compares case-insensitively (a case-folding storage layer must not open an alias). The KV v2
/// API spellings `<mount>/data/<prefix>/..` and `<mount>/metadata/<prefix>/..` count as inside
/// too: nobody has a legitimate reason to point an external ref at them.
pub fn path_in_managed_area(kv_mount: &str, prefix: &str, ref_path: &str) -> bool {
    if !is_plain_path(ref_path) {
        return true;
    }
    let path = ref_path.to_ascii_lowercase();
    let mount = format!("{}/", kv_mount.to_ascii_lowercase());
    let Some(rest) = path.strip_prefix(mount.as_str()) else {
        return false;
    };
    let prefix = prefix.to_ascii_lowercase();
    let inside = |p: &str| p == prefix || p.starts_with(&format!("{prefix}/"));
    let stripped = rest
        .strip_prefix("data/")
        .or_else(|| rest.strip_prefix("metadata/"));
    inside(rest) || stripped.is_some_and(inside)
}

/// `<prefix>/shared/<key>` or `<prefix>/users/<uuid>/<key>`. The key is one safe segment, so it
/// cannot select a different owner, escape its directory or smuggle encoding.
fn managed_path(prefix: &str, owner: &SecretOwner, key: &str) -> Result<String, SecretError> {
    if !super::is_valid_secret_key(key) {
        return Err(SecretError::Denied);
    }
    Ok(match owner {
        SecretOwner::Shared => format!("{prefix}/shared/{key}"),
        SecretOwner::User(u) => format!("{prefix}/users/{u}/{key}"),
    })
}

fn check_write_shape(
    owner: &SecretOwner,
    binding: &Option<HostBinding>,
) -> Result<(), SecretError> {
    match (owner, binding) {
        (SecretOwner::Shared, None) => Ok(()),
        (SecretOwner::User(_), Some(b)) if !b.host.is_empty() && b.port != 0 => Ok(()),
        _ => Err(SecretError::Denied),
    }
}

fn unavailable(msg: impl Into<String>) -> SecretError {
    SecretError::Unavailable(msg.into())
}

fn map_transport(e: reqwest::Error) -> SecretError {
    // The reqwest error text can carry the request URL; a fixed class string is enough.
    if e.is_timeout() {
        unavailable("vault request timed out")
    } else if e.is_connect() {
        unavailable("vault is unreachable")
    } else {
        unavailable("vault request failed")
    }
}

fn status_error(s: StatusCode) -> SecretError {
    if s == StatusCode::FORBIDDEN {
        unavailable("vault denied the request (check the broker's Vault policy)")
    } else {
        unavailable(format!("vault answered status {}", s.as_u16()))
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(
    resp: reqwest::Response,
) -> Result<T, SecretError> {
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(unavailable("vault response too large"));
    }
    // The cap is enforced while streaming, so a chunked body without a Content-Length cannot
    // make the broker buffer more than the cap (plus one chunk).
    let mut resp = resp;
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(map_transport)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(unavailable("vault response too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| unavailable("vault response was not the expected JSON"))
}

fn binding_from_fields(fields: &BTreeMap<String, Value>) -> Option<HostBinding> {
    let host = fields.get(FIELD_HOST)?.as_str()?.to_string();
    let port = match fields.get(FIELD_PORT)? {
        Value::String(s) => s.parse::<u16>().ok()?,
        Value::Number(n) => u16::try_from(n.as_u64()?).ok()?,
        _ => return None,
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(HostBinding { host, port })
}

fn take_string(
    fields: &mut BTreeMap<String, Value>,
    field: &str,
) -> Result<Option<Zeroizing<String>>, SecretError> {
    match fields.remove(field) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(Zeroizing::new(s))),
        Some(_) => Err(unavailable("vault field has an unexpected type")),
    }
}

#[derive(Deserialize)]
struct KvRead {
    data: KvReadInner,
}
#[derive(Deserialize)]
struct KvReadInner {
    data: BTreeMap<String, Value>,
}
#[derive(Deserialize)]
struct KvWriteResponse {
    data: KvWriteData,
}
#[derive(Deserialize)]
struct KvWriteData {
    version: u64,
}
#[derive(Serialize)]
struct LoginBody<'a> {
    role: &'a str,
    jwt: &'a str,
}
#[derive(Deserialize)]
struct LoginResponse {
    auth: LoginAuth,
}
#[derive(Deserialize)]
struct LoginAuth {
    client_token: String,
    lease_duration: u64,
}

struct CachedToken {
    value: Zeroizing<String>,
    /// `None`: no proactive refresh (token files, non-expiring tokens); 403 still forces one.
    renew_at: Option<Instant>,
}

pub struct VaultSecretStore {
    cfg: VaultConfig,
    base: String,
    http: reqwest::Client,
    /// True when a CA bundle was given and the built-in roots were switched off for this client.
    ca_pinned: bool,
    token: Mutex<Option<CachedToken>>,
}

impl VaultSecretStore {
    pub fn new(cfg: VaultConfig) -> anyhow::Result<Self> {
        let base = cfg.validate()?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(3))
            .timeout(cfg.timeout);
        let mut ca_pinned = false;
        if let Some(pem) = &cfg.ca_bundle_pem {
            let certs = reqwest::Certificate::from_pem_bundle(pem).map_err(|e| {
                anyhow::anyhow!("KUBECLAW_VAULT_CA_BUNDLE is not a valid PEM bundle: {e}")
            })?;
            if certs.is_empty() {
                anyhow::bail!("KUBECLAW_VAULT_CA_BUNDLE contains no certificate");
            }
            // PIN: when an operator supplies a bundle, ONLY its CAs are trusted for Vault; the
            // built-in (webpki) roots are switched off so a public CA cannot vouch for Vault.
            builder = builder.tls_built_in_root_certs(false);
            ca_pinned = true;
            for cert in certs {
                builder = builder.add_root_certificate(cert);
            }
        }
        let http = builder
            .build()
            .map_err(|e| anyhow::anyhow!("building the Vault HTTP client: {e}"))?;
        Ok(Self {
            cfg,
            base,
            http,
            ca_pinned,
            token: Mutex::new(None),
        })
    }

    /// One line for the startup log: address, mount, prefix. No token, role or path secrets.
    pub fn describe(&self) -> String {
        format!(
            "vault at {} (kv mount '{}', prefix '{}')",
            self.base, self.cfg.kv_mount, self.cfg.prefix
        )
    }

    /// Whether Vault's TLS trust is pinned to `KUBECLAW_VAULT_CA_BUNDLE` (built-in roots off).
    pub fn ca_pinned(&self) -> bool {
        self.ca_pinned
    }

    pub fn is_in_managed_area(&self, path: &str) -> bool {
        path_in_managed_area(&self.cfg.kv_mount, &self.cfg.prefix, path)
    }

    async fn current_token(&self) -> Result<Zeroizing<String>, SecretError> {
        let mut guard = self.token.lock().await;
        if let Some(t) = guard.as_ref() {
            let fresh = match t.renew_at {
                Some(at) => Instant::now() < at,
                None => true,
            };
            if fresh {
                return Ok(t.value.clone());
            }
        }
        let fresh = self.login().await?;
        let value = fresh.value.clone();
        *guard = Some(fresh);
        Ok(value)
    }

    /// Forgets `stale` only if it is still the cached token (another task may already have
    /// replaced it).
    async fn forget_token(&self, stale: &str) {
        let mut guard = self.token.lock().await;
        if guard.as_ref().is_some_and(|t| t.value.as_str() == stale) {
            *guard = None;
        }
    }

    async fn login(&self) -> Result<CachedToken, SecretError> {
        match &self.cfg.auth {
            VaultAuth::TokenFile { path } => {
                let raw = Zeroizing::new(
                    tokio::fs::read_to_string(path)
                        .await
                        .map_err(|_| unavailable("the vault token file is unreadable"))?,
                );
                let token = Zeroizing::new(raw.trim().to_string());
                if token.is_empty() {
                    return Err(unavailable("the vault token file is empty"));
                }
                Ok(CachedToken {
                    value: token,
                    renew_at: None,
                })
            }
            VaultAuth::Kubernetes { role, jwt_path } => {
                let raw = Zeroizing::new(
                    tokio::fs::read_to_string(jwt_path)
                        .await
                        .map_err(|_| unavailable("the service account token is unreadable"))?,
                );
                let resp = self
                    .http
                    .post(format!("{}/v1/auth/{AUTH_MOUNT}/login", self.base))
                    .json(&LoginBody {
                        role,
                        jwt: raw.trim(),
                    })
                    .send()
                    .await
                    .map_err(map_transport)?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(unavailable(format!(
                        "vault login failed with status {}",
                        status.as_u16()
                    )));
                }
                let parsed: LoginResponse = read_json(resp).await?;
                let lease = parsed.auth.lease_duration;
                let renew_at = if lease == 0 {
                    None
                } else {
                    Instant::now().checked_add(Duration::from_secs(lease.saturating_mul(4) / 5))
                };
                Ok(CachedToken {
                    value: Zeroizing::new(parsed.auth.client_token),
                    renew_at,
                })
            }
        }
    }

    async fn send_once(
        &self,
        method: &Method,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<(reqwest::Response, Zeroizing<String>), SecretError> {
        let token = self.current_token().await?;
        let mut header_value = reqwest::header::HeaderValue::from_str(token.as_str())
            .map_err(|_| unavailable("the vault token is not a valid header value"))?;
        header_value.set_sensitive(true);
        let mut req = self
            .http
            .request(method.clone(), format!("{}/v1/{path}", self.base))
            .header("X-Vault-Token", header_value);
        if let Some(b) = body {
            req = req
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(b.to_vec());
        }
        let resp = req.send().await.map_err(map_transport)?;
        Ok((resp, token))
    }

    /// One request, with exactly one retry on 403 using a fresh token.
    async fn call(
        &self,
        method: Method,
        path: &str,
        body: Option<&[u8]>,
    ) -> Result<reqwest::Response, SecretError> {
        let (resp, token) = self.send_once(&method, path, body).await?;
        if resp.status() != StatusCode::FORBIDDEN {
            return Ok(resp);
        }
        self.forget_token(token.as_str()).await;
        let (resp, _) = self.send_once(&method, path, body).await?;
        Ok(resp)
    }

    async fn read_kv(
        &self,
        mount: &str,
        path: &str,
    ) -> Result<BTreeMap<String, Value>, SecretError> {
        let resp = self
            .call(Method::GET, &format!("{mount}/data/{path}"), None)
            .await?;
        match resp.status() {
            StatusCode::OK => {
                let parsed: KvRead = read_json(resp).await?;
                Ok(parsed.data.data)
            }
            StatusCode::NOT_FOUND => Err(SecretError::NotFound),
            s => Err(status_error(s)),
        }
    }

    async fn write_kv(
        &self,
        mount: &str,
        path: &str,
        v: &StoredSecret,
    ) -> Result<u64, SecretError> {
        #[derive(Serialize)]
        struct Fields<'a> {
            value: &'a str,
            #[serde(skip_serializing_if = "Option::is_none")]
            host: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            port: Option<String>,
        }
        #[derive(Serialize)]
        struct Body<'a> {
            data: Fields<'a>,
        }
        let body = Zeroizing::new(
            serde_json::to_vec(&Body {
                data: Fields {
                    value: v.value.as_str(),
                    host: v.binding.as_ref().map(|b| b.host.as_str()),
                    port: v.binding.as_ref().map(|b| b.port.to_string()),
                },
            })
            .map_err(|_| unavailable("encoding the vault request failed"))?,
        );
        let resp = self
            .call(
                Method::POST,
                &format!("{mount}/data/{path}"),
                Some(body.as_slice()),
            )
            .await?;
        match resp.status() {
            StatusCode::OK => {
                let parsed: KvWriteResponse = read_json(resp).await?;
                Ok(parsed.data.version)
            }
            s => Err(status_error(s)),
        }
    }

    async fn delete_kv(&self, mount: &str, path: &str) -> Result<(), SecretError> {
        let resp = self
            .call(Method::DELETE, &format!("{mount}/metadata/{path}"), None)
            .await?;
        match resp.status() {
            s if s.is_success() => Ok(()),
            StatusCode::NOT_FOUND => Ok(()),
            s => Err(status_error(s)),
        }
    }

    /// `(mount, path inside the mount)` for an external ref that already passed
    /// [`path_in_managed_area`] (and therefore [`is_plain_path`]).
    fn split_external<'a>(&'a self, path: &'a str) -> Result<(&'a str, &'a str), SecretError> {
        if !is_plain_path(path) {
            return Err(SecretError::Denied);
        }
        let configured = format!("{}/", self.cfg.kv_mount);
        if path.len() > configured.len()
            && path[..configured.len()].eq_ignore_ascii_case(&configured)
        {
            return Ok((self.cfg.kv_mount.as_str(), &path[configured.len()..]));
        }
        path.split_once('/').ok_or(SecretError::Denied)
    }
}

#[async_trait]
impl SecretStore for VaultSecretStore {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        match r {
            SecretLocator::Managed { owner, key } => {
                let path = managed_path(&self.cfg.prefix, owner, key)?;
                let mut fields = self.read_kv(&self.cfg.kv_mount, &path).await?;
                // A user secret without a usable binding is never served: fail closed (the
                // broker must not be handed `None` for a user-owned secret).
                let binding = match owner {
                    SecretOwner::User(_) => {
                        Some(binding_from_fields(&fields).ok_or_else(|| {
                            unavailable(
                                "managed user secret has a missing or malformed host binding",
                            )
                        })?)
                    }
                    SecretOwner::Shared => None,
                };
                let value = take_string(&mut fields, FIELD_VALUE)?.ok_or(SecretError::NotFound)?;
                if value.is_empty() {
                    return Err(SecretError::NotFound);
                }
                Ok(StoredSecret { value, binding })
            }
            SecretLocator::External(ExternalRef::Vault { path, field }) => {
                if path_in_managed_area(&self.cfg.kv_mount, &self.cfg.prefix, path) {
                    eprintln!(
                        "kubeclaw-broker: refused a vault external ref inside the managed area"
                    );
                    return Err(SecretError::Denied);
                }
                let (mount, rest) = self.split_external(path)?;
                if !is_valid_segment(field) {
                    return Err(SecretError::Denied);
                }
                let mut fields = self.read_kv(mount, rest).await?;
                let value = take_string(&mut fields, field)?.ok_or(SecretError::NotFound)?;
                if value.is_empty() {
                    return Err(SecretError::NotFound);
                }
                Ok(StoredSecret {
                    value,
                    binding: None,
                })
            }
            SecretLocator::External(ExternalRef::K8s { .. }) | SecretLocator::File { .. } => {
                Err(SecretError::Denied)
            }
        }
    }

    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
        let SecretLocator::Managed { owner, key } = r else {
            return Err(SecretError::Denied);
        };
        let path = managed_path(&self.cfg.prefix, owner, key)?;
        check_write_shape(owner, &v.binding)?;
        if v.value.is_empty() {
            return Err(SecretError::Denied); // would read back as NotFound
        }
        self.write_kv(&self.cfg.kv_mount, &path, v).await
    }

    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
        let SecretLocator::Managed { owner, key } = r else {
            return Err(SecretError::Denied);
        };
        let path = managed_path(&self.cfg.prefix, owner, key)?;
        self.delete_kv(&self.cfg.kv_mount, &path).await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| map.get(k).cloned()
    }

    fn base_cfg(addr: &str) -> VaultConfig {
        VaultConfig {
            addr: addr.to_string(),
            auth: VaultAuth::TokenFile {
                path: PathBuf::from("/tmp/token"),
            },
            kv_mount: DEFAULT_KV_MOUNT.to_string(),
            prefix: DEFAULT_PREFIX.to_string(),
            ca_bundle_pem: None,
            timeout: Duration::from_secs(5),
        }
    }

    #[test]
    fn config_requires_an_address() {
        let err = VaultConfig::from_lookup(&lookup(&[("KUBECLAW_VAULT_ROLE", "r")]))
            .expect_err("must fail");
        assert!(err.to_string().contains("KUBECLAW_VAULT_ADDR"), "{err}");
        let err = VaultConfig::from_lookup(&lookup(&[
            ("KUBECLAW_VAULT_ADDR", "  "),
            ("KUBECLAW_VAULT_ROLE", "r"),
        ]))
        .expect_err("a blank address is no address");
        assert!(err.to_string().contains("KUBECLAW_VAULT_ADDR"), "{err}");
    }

    #[test]
    fn config_requires_exactly_one_auth_method() {
        let base = [("KUBECLAW_VAULT_ADDR", "https://vault.example.com:8200")];
        let none = VaultConfig::from_lookup(&lookup(&base)).expect_err("no auth");
        assert!(none.to_string().contains("KUBECLAW_VAULT_ROLE"), "{none}");
        let both = VaultConfig::from_lookup(&lookup(&[
            base[0],
            ("KUBECLAW_VAULT_ROLE", "r"),
            ("KUBECLAW_VAULT_TOKEN_FILE", "/t"),
        ]))
        .expect_err("both auth methods");
        assert!(both.to_string().contains("exactly one"), "{both}");

        let k8s =
            VaultConfig::from_lookup(&lookup(&[base[0], ("KUBECLAW_VAULT_ROLE", "kc-broker")]))
                .unwrap();
        assert!(matches!(
            &k8s.auth,
            VaultAuth::Kubernetes { role, jwt_path }
                if role == "kc-broker"
                    && jwt_path == &PathBuf::from("/var/run/secrets/kubernetes.io/serviceaccount/token")
        ));
        let tok =
            VaultConfig::from_lookup(&lookup(&[base[0], ("KUBECLAW_VAULT_TOKEN_FILE", "/t")]))
                .unwrap();
        assert!(matches!(&tok.auth, VaultAuth::TokenFile { path } if path == &PathBuf::from("/t")));
    }

    #[test]
    fn config_defaults_the_mount_and_prefix_and_honours_overrides() {
        let d = VaultConfig::from_lookup(&lookup(&[
            ("KUBECLAW_VAULT_ADDR", "https://vault.example.com:8200"),
            ("KUBECLAW_VAULT_ROLE", "r"),
        ]))
        .unwrap();
        assert_eq!(
            (d.kv_mount.as_str(), d.prefix.as_str()),
            ("secret", "kubeclaw")
        );
        let o = VaultConfig::from_lookup(&lookup(&[
            ("KUBECLAW_VAULT_ADDR", "https://vault.example.com:8200"),
            ("KUBECLAW_VAULT_ROLE", "r"),
            ("KUBECLAW_VAULT_KV_MOUNT", "kv"),
            ("KUBECLAW_VAULT_PREFIX", "kc/prod"),
        ]))
        .unwrap();
        assert_eq!((o.kv_mount.as_str(), o.prefix.as_str()), ("kv", "kc/prod"));
    }

    #[test]
    fn config_allows_plain_http_only_to_loopback_and_in_cluster_names() {
        for ok in [
            "https://vault.example.com:8200",
            "http://127.0.0.1:8200",
            "http://[::1]:8200",
            "http://vault:8200",
            "http://vault.kubeclaw.svc:8200",
            "http://vault.kubeclaw-e2e.svc.cluster.local:8200",
        ] {
            assert!(base_cfg(ok).validate().is_ok(), "{ok} should be accepted");
        }
        for bad in [
            "http://vault.example.com:8200",
            "http://10.1.2.3:8200",
            "ftp://vault:8200",
            "https://user:pw@vault.example.com:8200",
            "https://vault.example.com:8200/v1",
            "https://vault.example.com:8200/?x=1",
            "not a url",
            "",
        ] {
            assert!(base_cfg(bad).validate().is_err(), "{bad:?} must be refused");
        }
        assert_eq!(
            base_cfg("https://vault.example.com:8200/")
                .validate()
                .unwrap(),
            "https://vault.example.com:8200",
            "the normalised base has no trailing slash"
        );
    }

    #[test]
    fn config_rejects_unsafe_mount_or_prefix() {
        for bad in [
            "", "a//b", "a/../b", "a b", "a/", "/a", "a%2fb", "..", "a/./b",
        ] {
            let mut c = base_cfg("https://vault.example.com:8200");
            c.prefix = bad.to_string();
            assert!(c.validate().is_err(), "prefix {bad:?}");
            let mut c = base_cfg("https://vault.example.com:8200");
            c.kv_mount = bad.to_string();
            assert!(c.validate().is_err(), "mount {bad:?}");
        }
    }

    #[test]
    fn managed_paths_follow_the_owner_and_reject_unsafe_keys() {
        let user = Uuid::new_v4();
        let other = Uuid::new_v4();
        let svc = Uuid::new_v4().to_string();
        assert_eq!(
            managed_path("kubeclaw", &SecretOwner::Shared, "acme").unwrap(),
            "kubeclaw/shared/acme"
        );
        assert_eq!(
            managed_path("kubeclaw", &SecretOwner::User(user), &svc).unwrap(),
            format!("kubeclaw/users/{user}/{svc}")
        );
        assert_ne!(
            managed_path("kubeclaw", &SecretOwner::User(user), &svc).unwrap(),
            managed_path("kubeclaw", &SecretOwner::User(other), &svc).unwrap(),
            "the owner is part of the path, the key cannot select another owner"
        );
        let long = "x".repeat(129);
        for bad in ["", ".", "..", "a/b", "a b", "a\n", "a%2fb", long.as_str()] {
            assert!(
                matches!(
                    managed_path("kubeclaw", &SecretOwner::Shared, bad),
                    Err(SecretError::Denied)
                ),
                "key {bad:?}"
            );
            assert!(
                matches!(
                    managed_path("kubeclaw", &SecretOwner::User(user), bad),
                    Err(SecretError::Denied)
                ),
                "key {bad:?}"
            );
        }
    }

    #[test]
    fn p5_managed_area_table() {
        let inside = |p: &str| path_in_managed_area("secret", "kubeclaw", p);
        // Inside the managed area (or not provably outside it): all refused.
        for p in [
            "secret/kubeclaw/shared/acme",
            "secret/kubeclaw/users/u/k",
            "secret/kubeclaw",
            "SECRET/KubeClaw/shared/x",
            "secret/data/kubeclaw/shared/x",
            "secret/metadata/kubeclaw/users/u/k",
            "secret/DATA/kubeclaw/x",
            // not a plain path: refused rather than normalised
            "secret//kubeclaw/x",
            "secret/./kubeclaw/x",
            "secret/team/../kubeclaw/x",
            "secret/kubeclaw/",
            "/secret/kubeclaw/x",
            "secret/kubeclaw%2Fshared/x",
            "secret\\kubeclaw\\x",
            "",
        ] {
            assert!(inside(p), "{p:?} must count as inside the managed area");
        }
        // Outside: allowed.
        for p in [
            "secret/team/db",
            "secret/kubeclaw2/x",
            "secret/xkubeclaw/a",
            "secret/team/kubeclaw/x",
            "kv/kubeclaw/shared/x",
            "other/data/kubeclaw/x",
        ] {
            assert!(!inside(p), "{p:?} must be outside the managed area");
        }
        // A multi-segment prefix and a multi-segment mount.
        assert!(path_in_managed_area(
            "secret",
            "kc/prod",
            "secret/kc/prod/shared/x"
        ));
        assert!(!path_in_managed_area(
            "secret",
            "kc/prod",
            "secret/kc/dev/x"
        ));
        assert!(path_in_managed_area(
            "team/kv",
            "kubeclaw",
            "team/kv/kubeclaw/shared/x"
        ));
        assert!(!path_in_managed_area(
            "team/kv",
            "kubeclaw",
            "team/other/kubeclaw/x"
        ));
    }
}
