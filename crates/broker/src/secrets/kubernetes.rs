//! `KubernetesSecretStore`: the Kubernetes-Secrets backend of the broker's `SecretStore`
//! (docs/specs/2026-10-10-v2-secret-backends.md §4.1).
//!
//! * **Managed** secrets live in the managed namespace ([`SecretNamespaces::managed`], default
//!   [`MANAGED_NAMESPACE`]), one `Secret` per
//!   secret, named `kcs-<hex16(sha256(owner ‖ 0x00 ‖ key))>` ([`k8s_object_name`]). The object
//!   carries `kubeclaw.io/secret-owner` (`shared` | the user uuid) and
//!   `app.kubernetes.io/managed-by=kubeclaw-broker` labels and `kubeclaw.io/secret-key` /
//!   `kubeclaw.io/secret-version` annotations; data keys are `value` and, for user secrets,
//!   `host` and `port` (the host binding). Every read and write re-checks those labels against
//!   the owner and key the BROKER derived, so an object that was swapped or copied out of band
//!   is `Denied`, not served (P4).
//! * **External** secrets (`k8s:<name>#<key>`) are read from the external namespace
//!   ([`SecretNamespaces::external`], default [`EXTERNAL_NAMESPACE`]) only, read-only
//!   (`put`/`delete` are `Denied` without any apiserver call).
//! * The two namespaces are fixed for the life of the broker process and chosen by the operator's
//!   deployment environment (`KUBECLAW_SECRETS_NAMESPACE`, `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`,
//!   read once at startup, so each install in a cluster can have its own). No secret reference,
//!   token or request value can name one (P5).
//! * `SecretLocator::File` and `ExternalRef::Vault` are `Denied`: Task 1's selector routes
//!   legacy `file` locators to `FileSecretStore`, and a Vault ref is never meaningful here.
//!
//! The apiserver client is this store's own `kube::Client`. It deliberately does not share the
//! broker's upstream client, whose resolver denies the API server address.
//!
//! Accepted residual (also in the plan): `k8s-openapi` stores `ByteString(Vec<u8>)` and
//! hyper/kube buffer request and response bytes; those copies are not zeroed. Everything this
//! module owns is `Zeroizing`, and values are moved (not cloned) out of the response object.

use std::collections::BTreeMap;

use async_trait::async_trait;
use k8s_openapi::api::core::v1::Secret;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use k8s_openapi::ByteString;
use kube::api::{Api, DeleteParams, PostParams};
use zeroize::Zeroizing;

use super::{
    k8s_object_name, ExternalRef, HostBinding, SecretError, SecretLocator, SecretOwner,
    SecretStore, StoredSecret,
};

/// Default of `KUBECLAW_SECRETS_NAMESPACE`: the namespace of every managed (broker-written) secret.
pub const MANAGED_NAMESPACE: &str = "kubeclaw-secrets";
/// Default of `KUBECLAW_SECRETS_EXTERNAL_NAMESPACE`: the namespace external (`k8s:` ref) secrets
/// are read from (read-only).
pub const EXTERNAL_NAMESPACE: &str = "kubeclaw-secrets-external";

const LABEL_OWNER: &str = "kubeclaw.io/secret-owner";
const LABEL_MANAGED_BY: &str = "app.kubernetes.io/managed-by";
const MANAGED_BY: &str = "kubeclaw-broker";
const ANNOTATION_VERSION: &str = "kubeclaw.io/secret-version";
const ANNOTATION_KEY: &str = "kubeclaw.io/secret-key";
const DATA_VALUE: &str = "value";
const DATA_HOST: &str = "host";
const DATA_PORT: &str = "port";

/// The two namespaces a broker process reads and writes secrets in. Operator-set, read once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretNamespaces {
    pub managed: String,
    pub external: String,
}

impl Default for SecretNamespaces {
    fn default() -> Self {
        Self {
            managed: MANAGED_NAMESPACE.to_string(),
            external: EXTERNAL_NAMESPACE.to_string(),
        }
    }
}

impl SecretNamespaces {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_env_lookup(&|k| std::env::var(k))
    }

    /// `from_lookup` over an environment-shaped lookup: a non-UTF-8 value is an error, never "unset".
    pub fn from_env_lookup(
        get: &dyn Fn(&str) -> Result<String, std::env::VarError>,
    ) -> anyhow::Result<Self> {
        let bad = std::cell::RefCell::new(None::<String>);
        let got = Self::from_lookup(&|k| match get(k) {
            Ok(v) => Some(v),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                bad.borrow_mut().get_or_insert_with(|| k.to_string());
                None
            }
        });
        match bad.into_inner() {
            Some(k) => anyhow::bail!("{k} is not valid UTF-8"),
            None => got,
        }
    }

    /// An unset variable gives the default; a set one must be a DNS-1123 label (an empty value is
    /// an error, never the default); the two must differ.
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let d = Self::default();
        let pick = |var: &str, default: String| match get(var) {
            None => Ok(default),
            Some(v) => dns_label(var, &v),
        };
        let managed = pick("KUBECLAW_SECRETS_NAMESPACE", d.managed)?;
        let external = pick("KUBECLAW_SECRETS_EXTERNAL_NAMESPACE", d.external)?;
        anyhow::ensure!(
            managed != external,
            "KUBECLAW_SECRETS_NAMESPACE and KUBECLAW_SECRETS_EXTERNAL_NAMESPACE must name different namespaces"
        );
        Ok(Self { managed, external })
    }
}

fn dns_label(var: &str, v: &str) -> anyhow::Result<String> {
    let t = v.trim();
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let ok = (1..=63).contains(&t.len())
        && t.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && edge(t.chars().next())
        && edge(t.chars().last());
    anyhow::ensure!(
        ok,
        "{var}='{v}' is not a DNS-1123 label (1-63 characters of a-z, 0-9 and '-', starting and ending with a letter or digit)"
    );
    Ok(t.to_string())
}

pub struct KubernetesSecretStore {
    client: kube::Client,
    namespaces: SecretNamespaces,
}

impl KubernetesSecretStore {
    pub fn new(client: kube::Client) -> Self {
        Self::with_namespaces(client, SecretNamespaces::default())
    }

    pub fn with_namespaces(client: kube::Client, namespaces: SecretNamespaces) -> Self {
        Self { client, namespaces }
    }

    pub fn namespaces(&self) -> &SecretNamespaces {
        &self.namespaces
    }

    /// Builds the client from the standard inference chain (`KUBECONFIG`, then the in-cluster
    /// ServiceAccount). No apiserver call is made here: a down apiserver is reported per request
    /// as `Unavailable`, and the broker still boots (it serves its static catalog meanwhile).
    pub async fn connect() -> anyhow::Result<Self> {
        let namespaces = SecretNamespaces::from_env()?;
        let client = kube::Client::try_default().await.map_err(|e| {
            anyhow::anyhow!(
                "building the Kubernetes client for KUBECLAW_SECRET_BACKEND=kubernetes \
                 (is the broker's ServiceAccount token mounted?): {e}"
            )
        })?;
        Ok(Self::with_namespaces(client, namespaces))
    }

    fn managed_api(&self) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &self.namespaces.managed)
    }

    fn external_api(&self) -> Api<Secret> {
        Api::namespaced(self.client.clone(), &self.namespaces.external)
    }
}

fn owner_label(owner: &SecretOwner) -> String {
    match owner {
        SecretOwner::Shared => "shared".to_string(),
        SecretOwner::User(u) => u.to_string(),
    }
}

fn check_managed_key(key: &str) -> Result<(), SecretError> {
    if super::is_valid_secret_key(key) {
        Ok(())
    } else {
        Err(SecretError::Denied)
    }
}

/// A user secret must carry a usable binding; a shared secret must carry none. Defence in depth
/// for P3: the internal endpoint (Task 4) enforces the same shape, this store enforces it again.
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

/// RFC 1123 subdomain: the only shape a real Secret name can have.
fn is_dns1123_subdomain(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A valid key inside `Secret.data`: `[-._a-zA-Z0-9]+`, at most 253 bytes, not `.` or `..`.
fn is_secret_data_key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s != "."
        && s != ".."
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn map_kube_err(e: kube::Error) -> SecretError {
    // Fixed strings only: nothing from the apiserver's message or the request is echoed.
    match e {
        kube::Error::Api(status) => {
            SecretError::Unavailable(format!("kubernetes api answered status {}", status.code))
        }
        _ => SecretError::Unavailable("kubernetes api unreachable".to_string()),
    }
}

/// The object must be one this store wrote for exactly this owner and key.
fn ensure_ours(obj: &Secret, owner: &SecretOwner, key: &str) -> Result<(), SecretError> {
    let labels = obj.metadata.labels.as_ref().ok_or(SecretError::Denied)?;
    let annotations = obj
        .metadata
        .annotations
        .as_ref()
        .ok_or(SecretError::Denied)?;
    let managed_by_us = labels.get(LABEL_MANAGED_BY).map(String::as_str) == Some(MANAGED_BY);
    let owner_matches =
        labels.get(LABEL_OWNER).map(String::as_str) == Some(owner_label(owner).as_str());
    let key_matches = annotations.get(ANNOTATION_KEY).map(String::as_str) == Some(key);
    if managed_by_us && owner_matches && key_matches {
        Ok(())
    } else {
        Err(SecretError::Denied)
    }
}

fn stored_version(obj: &Secret) -> Result<u64, SecretError> {
    let raw = obj
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_VERSION))
        .ok_or_else(|| {
            SecretError::Unavailable("managed secret has no version annotation".to_string())
        })?;
    raw.parse::<u64>().map_err(|_| {
        SecretError::Unavailable("managed secret has a malformed version annotation".to_string())
    })
}

/// `Some` only when BOTH `host` and `port` are present and well formed. Anything else is
/// `None`, which the broker's binding check (Task 5) treats as a mismatch: failing closed.
fn binding_from_data(data: &BTreeMap<String, ByteString>) -> Option<HostBinding> {
    let host = String::from_utf8(data.get(DATA_HOST)?.0.clone()).ok()?;
    let port = String::from_utf8(data.get(DATA_PORT)?.0.clone())
        .ok()?
        .parse::<u16>()
        .ok()?;
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(HostBinding { host, port })
}

/// Moves one field out of the response (no clone) as a `Zeroizing<String>`.
fn take_field(
    data: &mut BTreeMap<String, ByteString>,
    field: &str,
) -> Result<Option<Zeroizing<String>>, SecretError> {
    let Some(bytes) = data.remove(field) else {
        return Ok(None);
    };
    let s = String::from_utf8(bytes.0)
        .map_err(|_| SecretError::Unavailable("stored secret is not valid UTF-8".to_string()))?;
    Ok(Some(Zeroizing::new(s)))
}

fn build_secret(
    name: &str,
    owner: &SecretOwner,
    key: &str,
    v: &StoredSecret,
    version: u64,
    resource_version: Option<String>,
) -> Secret {
    let mut data = BTreeMap::new();
    data.insert(
        DATA_VALUE.to_string(),
        ByteString(v.value.as_bytes().to_vec()),
    );
    if let Some(b) = &v.binding {
        data.insert(
            DATA_HOST.to_string(),
            ByteString(b.host.clone().into_bytes()),
        );
        data.insert(
            DATA_PORT.to_string(),
            ByteString(b.port.to_string().into_bytes()),
        );
    }
    Secret {
        metadata: ObjectMeta {
            name: Some(name.to_string()),
            labels: Some(BTreeMap::from([
                (LABEL_OWNER.to_string(), owner_label(owner)),
                (LABEL_MANAGED_BY.to_string(), MANAGED_BY.to_string()),
            ])),
            annotations: Some(BTreeMap::from([
                (ANNOTATION_VERSION.to_string(), version.to_string()),
                (ANNOTATION_KEY.to_string(), key.to_string()),
            ])),
            resource_version,
            ..Default::default()
        },
        type_: Some("Opaque".to_string()),
        data: Some(data),
        ..Default::default()
    }
}

#[async_trait]
impl SecretStore for KubernetesSecretStore {
    async fn get(&self, r: &SecretLocator) -> Result<StoredSecret, SecretError> {
        match r {
            SecretLocator::Managed { owner, key } => {
                check_managed_key(key)?;
                let name = k8s_object_name(owner, key);
                let obj = self
                    .managed_api()
                    .get_opt(&name)
                    .await
                    .map_err(map_kube_err)?
                    .ok_or(SecretError::NotFound)?;
                ensure_ours(&obj, owner, key)?;
                let Some(mut data) = obj.data else {
                    return Err(SecretError::NotFound);
                };
                // A user secret without a usable binding is never served: fail closed.
                let binding = match owner {
                    SecretOwner::User(_) => Some(binding_from_data(&data).ok_or_else(|| {
                        SecretError::Unavailable(
                            "managed user secret has a missing or malformed host binding"
                                .to_string(),
                        )
                    })?),
                    SecretOwner::Shared => None,
                };
                let value = take_field(&mut data, DATA_VALUE)?.ok_or(SecretError::NotFound)?;
                if value.is_empty() {
                    return Err(SecretError::NotFound);
                }
                Ok(StoredSecret { value, binding })
            }
            SecretLocator::External(ExternalRef::K8s { name, key }) => {
                if !is_dns1123_subdomain(name) || !is_secret_data_key(key) {
                    return Err(SecretError::Denied);
                }
                let obj = self
                    .external_api()
                    .get_opt(name)
                    .await
                    .map_err(map_kube_err)?
                    .ok_or(SecretError::NotFound)?;
                let Some(mut data) = obj.data else {
                    return Err(SecretError::NotFound);
                };
                let raw = take_field(&mut data, key)?.ok_or(SecretError::NotFound)?;
                // Same convention as FileSecretStore: a Secret created with
                // `kubectl create secret --from-file` usually ends in a newline.
                let value = Zeroizing::new(raw.trim_end_matches('\n').to_string());
                if value.is_empty() {
                    return Err(SecretError::NotFound);
                }
                Ok(StoredSecret {
                    value,
                    binding: None,
                })
            }
            SecretLocator::External(ExternalRef::Vault { .. }) | SecretLocator::File { .. } => {
                Err(SecretError::Denied)
            }
        }
    }

    async fn put(&self, r: &SecretLocator, v: &StoredSecret) -> Result<u64, SecretError> {
        let SecretLocator::Managed { owner, key } = r else {
            return Err(SecretError::Denied);
        };
        check_managed_key(key)?;
        check_write_shape(owner, &v.binding)?;
        if v.value.is_empty() {
            return Err(SecretError::Denied); // would read back as NotFound
        }
        let name = k8s_object_name(owner, key);
        let api = self.managed_api();
        let existing = api.get_opt(&name).await.map_err(map_kube_err)?;
        match existing {
            None => {
                let body = build_secret(&name, owner, key, v, 1, None);
                api.create(&PostParams::default(), &body)
                    .await
                    .map_err(map_kube_err)?;
                Ok(1)
            }
            Some(current) => {
                ensure_ours(&current, owner, key)?;
                let version = stored_version(&current)?.checked_add(1).ok_or_else(|| {
                    SecretError::Unavailable("secret version counter overflow".to_string())
                })?;
                // Optimistic concurrency: the replace carries the resourceVersion we read, so a
                // concurrent writer turns this into a 409 (Unavailable) rather than a lost update.
                let body = build_secret(
                    &name,
                    owner,
                    key,
                    v,
                    version,
                    current.metadata.resource_version.clone(),
                );
                api.replace(&name, &PostParams::default(), &body)
                    .await
                    .map_err(map_kube_err)?;
                Ok(version)
            }
        }
    }

    async fn delete(&self, r: &SecretLocator) -> Result<(), SecretError> {
        let SecretLocator::Managed { owner, key } = r else {
            return Err(SecretError::Denied);
        };
        check_managed_key(key)?;
        let name = k8s_object_name(owner, key);
        let api = self.managed_api();
        // Never delete an object this store did not write for this owner and key.
        let Some(current) = api.get_opt(&name).await.map_err(map_kube_err)? else {
            return Ok(()); // already gone: delete is idempotent (the reaper retries)
        };
        ensure_ours(&current, owner, key)?;
        match api.delete(&name, &DeleteParams::default()).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
            Err(e) => Err(map_kube_err(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Bytes;
    use axum::http::{Method, Request, Response};
    use base64::Engine;
    use http_body_util::{BodyExt, Full};
    use serde_json::{json, Value};
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use uuid::Uuid;
    use zeroize::Zeroizing;

    // ---- a stateful fake apiserver behind `kube::Client::new(service, ns)` ----------------

    /// What the next apiserver call does instead of being served normally. `Pass` lets one call
    /// through unchanged so a failure can be aimed at the SECOND call of a get-then-write.
    enum Failure {
        Pass,
        Status(u16, &'static str),
        Transport,
    }

    #[derive(Default)]
    struct FakeState {
        /// (namespace, name) -> the Secret as JSON, exactly as a real apiserver would hold it.
        objects: Mutex<BTreeMap<(String, String), Value>>,
        /// (method, path) of every call, in order, failures included.
        calls: Mutex<Vec<(String, String)>>,
        failures: Mutex<VecDeque<Failure>>,
        resource_version: AtomicU64,
    }

    impl FakeState {
        fn stored(&self, ns: &str, name: &str) -> Option<Value> {
            self.objects
                .lock()
                .unwrap()
                .get(&(ns.to_string(), name.to_string()))
                .cloned()
        }
        fn put_raw(&self, ns: &str, name: &str, obj: Value) {
            self.objects
                .lock()
                .unwrap()
                .insert((ns.to_string(), name.to_string()), obj);
        }
        fn calls(&self) -> Vec<(String, String)> {
            self.calls.lock().unwrap().clone()
        }
        fn fail_next(&self, f: Failure) {
            self.failures.lock().unwrap().push_back(f);
        }
    }

    fn json_response(code: u16, body: &Value) -> Response<Full<Bytes>> {
        Response::builder()
            .status(code)
            .header("content-type", "application/json")
            .body(Full::new(Bytes::from(body.to_string())))
            .expect("building the fake apiserver response")
    }

    /// A `metav1.Status` failure. `kube::Api::get_opt` maps ONLY `reason == "NotFound"` to
    /// `Ok(None)`, so the reason string matters.
    fn status_response(code: u16, reason: &str) -> Response<Full<Bytes>> {
        json_response(
            code,
            &json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure",
                    "message": "fake apiserver", "reason": reason, "code": code}),
        )
    }

    fn stamp(state: &FakeState, obj: &mut Value, ns: &str) {
        let rv = state.resource_version.fetch_add(1, Ordering::SeqCst) + 1;
        obj["apiVersion"] = json!("v1");
        obj["kind"] = json!("Secret");
        obj["metadata"]["namespace"] = json!(ns);
        obj["metadata"]["resourceVersion"] = json!(rv.to_string());
    }

    /// Serves `/api/v1/namespaces/{ns}/secrets[/{name}]` for GET / POST / PUT / DELETE with
    /// resourceVersion optimistic concurrency on PUT, like the real apiserver.
    fn handle(
        state: &FakeState,
        method: &Method,
        path: &str,
        body: &[u8],
    ) -> Response<Full<Bytes>> {
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if segs.len() < 5
            || segs[0] != "api"
            || segs[1] != "v1"
            || segs[2] != "namespaces"
            || segs[4] != "secrets"
        {
            return status_response(404, "NotFound");
        }
        let ns = segs[3].to_string();
        let name = segs.get(5).map(|s| s.to_string());
        let mut objects = state.objects.lock().unwrap();
        match (method.as_str(), name) {
            ("GET", Some(n)) => match objects.get(&(ns, n)) {
                Some(o) => json_response(200, o),
                None => status_response(404, "NotFound"),
            },
            ("POST", None) => {
                let mut obj: Value = serde_json::from_slice(body).expect("POST body is JSON");
                let n = obj["metadata"]["name"]
                    .as_str()
                    .expect("POST body names the object")
                    .to_string();
                if objects.contains_key(&(ns.clone(), n.clone())) {
                    return status_response(409, "AlreadyExists");
                }
                stamp(state, &mut obj, &ns);
                objects.insert((ns, n), obj.clone());
                json_response(201, &obj)
            }
            ("PUT", Some(n)) => {
                let Some(current) = objects.get(&(ns.clone(), n.clone())) else {
                    return status_response(404, "NotFound");
                };
                let mut obj: Value = serde_json::from_slice(body).expect("PUT body is JSON");
                if obj["metadata"]["resourceVersion"] != current["metadata"]["resourceVersion"] {
                    return status_response(409, "Conflict");
                }
                stamp(state, &mut obj, &ns);
                objects.insert((ns, n), obj.clone());
                json_response(200, &obj)
            }
            ("DELETE", Some(n)) => match objects.remove(&(ns, n)) {
                Some(_) => json_response(
                    200,
                    &json!({"kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Success"}),
                ),
                None => status_response(404, "NotFound"),
            },
            _ => status_response(405, "MethodNotAllowed"),
        }
    }

    fn fake_client(state: Arc<FakeState>) -> kube::Client {
        let svc = tower::service_fn(move |req: Request<kube::client::Body>| {
            let state = state.clone();
            async move {
                let (parts, body) = req.into_parts();
                let bytes = body.collect().await.expect("request body").to_bytes();
                state
                    .calls
                    .lock()
                    .unwrap()
                    .push((parts.method.to_string(), parts.uri.path().to_string()));
                let failure = state.failures.lock().unwrap().pop_front();
                let out: Result<Response<Full<Bytes>>, std::io::Error> = match failure {
                    Some(Failure::Transport) => Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "refused",
                    )),
                    Some(Failure::Status(code, reason)) => Ok(status_response(code, reason)),
                    Some(Failure::Pass) | None => {
                        Ok(handle(&state, &parts.method, parts.uri.path(), &bytes))
                    }
                };
                out
            }
        });
        kube::Client::new(svc, "default".to_string())
    }

    fn store() -> (KubernetesSecretStore, Arc<FakeState>) {
        let state = Arc::new(FakeState::default());
        (
            KubernetesSecretStore::new(fake_client(state.clone())),
            state,
        )
    }

    // ---- helpers ---------------------------------------------------------------------------

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }
    fn decode(v: &Value) -> String {
        String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(v.as_str().expect("a base64 string"))
                .expect("valid base64"),
        )
        .expect("utf-8 payload")
    }
    fn secret(v: &str) -> StoredSecret {
        StoredSecret {
            value: Zeroizing::new(v.to_string()),
            binding: None,
        }
    }
    fn bound(v: &str, host: &str, port: u16) -> StoredSecret {
        StoredSecret {
            value: Zeroizing::new(v.to_string()),
            binding: Some(HostBinding {
                host: host.to_string(),
                port,
            }),
        }
    }
    fn managed(owner: SecretOwner, key: &str) -> SecretLocator {
        SecretLocator::Managed {
            owner,
            key: key.to_string(),
        }
    }
    fn external_secret(name: &str, data: &[(&str, &str)]) -> Value {
        let data: serde_json::Map<String, Value> = data
            .iter()
            .map(|(k, v)| (k.to_string(), json!(b64(v))))
            .collect();
        json!({"apiVersion": "v1", "kind": "Secret",
               "metadata": {"name": name, "namespace": EXTERNAL_NAMESPACE, "resourceVersion": "1"},
               "data": data})
    }
    /// A managed object as this store would have written it, for out-of-band tampering tests.
    fn managed_object(name: &str, owner_label: &str, key: &str, data: &[(&str, &str)]) -> Value {
        let data: serde_json::Map<String, Value> = data
            .iter()
            .map(|(k, v)| (k.to_string(), json!(b64(v))))
            .collect();
        json!({"apiVersion": "v1", "kind": "Secret", "type": "Opaque",
               "metadata": {"name": name, "namespace": MANAGED_NAMESPACE, "resourceVersion": "1",
                            "labels": {"kubeclaw.io/secret-owner": owner_label,
                                       "app.kubernetes.io/managed-by": "kubeclaw-broker"},
                            "annotations": {"kubeclaw.io/secret-version": "1",
                                            "kubeclaw.io/secret-key": key}},
               "data": data})
    }

    // ---- tests -----------------------------------------------------------------------------

    #[tokio::test]
    async fn shared_secret_round_trip_and_object_layout() {
        let (store, state) = store();
        let loc = managed(SecretOwner::Shared, "acme");
        assert_eq!(store.put(&loc, &secret("sk-shared")).await.unwrap(), 1);

        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        let obj = state
            .stored(MANAGED_NAMESPACE, &name)
            .expect("object created in the managed namespace");
        assert_eq!(
            obj["metadata"]["labels"]["kubeclaw.io/secret-owner"],
            "shared"
        );
        assert_eq!(
            obj["metadata"]["labels"]["app.kubernetes.io/managed-by"],
            "kubeclaw-broker"
        );
        assert_eq!(
            obj["metadata"]["annotations"]["kubeclaw.io/secret-version"],
            "1"
        );
        assert_eq!(
            obj["metadata"]["annotations"]["kubeclaw.io/secret-key"],
            "acme"
        );
        assert_eq!(obj["type"], "Opaque");
        let keys: Vec<String> = obj["data"].as_object().unwrap().keys().cloned().collect();
        assert_eq!(
            keys,
            vec!["value".to_string()],
            "a shared secret carries no host/port"
        );
        assert_eq!(decode(&obj["data"]["value"]), "sk-shared");

        let got = store.get(&loc).await.unwrap();
        assert_eq!(got.value.as_str(), "sk-shared");
        assert_eq!(got.binding, None);
    }

    #[tokio::test]
    async fn user_secret_round_trips_its_host_binding() {
        let (store, state) = store();
        let user = Uuid::new_v4();
        let svc = Uuid::new_v4().to_string();
        let loc = managed(SecretOwner::User(user), &svc);
        store
            .put(&loc, &bound("sk-user", "api.acme.test", 443))
            .await
            .unwrap();

        let name = k8s_object_name(&SecretOwner::User(user), &svc);
        let obj = state.stored(MANAGED_NAMESPACE, &name).unwrap();
        assert_eq!(
            obj["metadata"]["labels"]["kubeclaw.io/secret-owner"],
            user.to_string()
        );
        assert_eq!(decode(&obj["data"]["host"]), "api.acme.test");
        assert_eq!(decode(&obj["data"]["port"]), "443");

        let got = store.get(&loc).await.unwrap();
        assert_eq!(got.value.as_str(), "sk-user");
        assert_eq!(
            got.binding,
            Some(HostBinding {
                host: "api.acme.test".to_string(),
                port: 443
            })
        );
    }

    #[tokio::test]
    async fn second_put_replaces_with_the_resource_version_and_bumps_the_version() {
        let (store, state) = store();
        let loc = managed(SecretOwner::Shared, "acme");
        assert_eq!(store.put(&loc, &secret("sk-1")).await.unwrap(), 1);
        assert_eq!(store.put(&loc, &secret("sk-2")).await.unwrap(), 2);
        assert_eq!(store.get(&loc).await.unwrap().value.as_str(), "sk-2");
        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        let obj = state.stored(MANAGED_NAMESPACE, &name).unwrap();
        assert_eq!(
            obj["metadata"]["annotations"]["kubeclaw.io/secret-version"],
            "2"
        );
        let puts = state.calls().iter().filter(|(m, _)| m == "PUT").count();
        assert_eq!(
            puts, 1,
            "the second write is a replace, not a delete+create"
        );
    }

    #[tokio::test]
    async fn a_conflicting_replace_is_unavailable_and_the_old_value_stays() {
        let (store, state) = store();
        let loc = managed(SecretOwner::Shared, "acme");
        store.put(&loc, &secret("sk-1")).await.unwrap();
        // put = GET (passes) then PUT (409 Conflict, as if someone else wrote in between).
        state.fail_next(Failure::Pass);
        state.fail_next(Failure::Status(409, "Conflict"));
        let err = store
            .put(&loc, &secret("sk-2"))
            .await
            .expect_err("must fail");
        assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
        assert_eq!(store.get(&loc).await.unwrap().value.as_str(), "sk-1");
    }

    #[tokio::test]
    async fn put_into_a_missing_namespace_is_unavailable_not_not_found() {
        let (store, state) = store();
        state.fail_next(Failure::Pass); // the existence GET: 404 NotFound -> create path
        state.fail_next(Failure::Status(404, "NotFound")); // the create: namespace is gone
        let err = store
            .put(&managed(SecretOwner::Shared, "acme"), &secret("v"))
            .await
            .expect_err("must fail");
        assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
    }

    #[tokio::test]
    async fn user_secrets_require_a_binding_and_shared_secrets_forbid_one() {
        let (store, state) = store();
        let user = managed(SecretOwner::User(Uuid::new_v4()), "svc");
        assert!(matches!(
            store.put(&user, &secret("v")).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(
            store.put(&user, &bound("v", "", 443)).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(
            store.put(&user, &bound("v", "h.test", 0)).await,
            Err(SecretError::Denied)
        ));
        let shared = managed(SecretOwner::Shared, "acme");
        assert!(matches!(
            store.put(&shared, &bound("v", "h.test", 443)).await,
            Err(SecretError::Denied)
        ));
        assert!(
            state.calls().is_empty(),
            "refused before any apiserver call"
        );
    }

    #[tokio::test]
    async fn get_of_a_missing_secret_is_not_found() {
        let (store, _) = store();
        let r = store.get(&managed(SecretOwner::Shared, "absent")).await;
        assert!(matches!(r, Err(SecretError::NotFound)));
    }

    #[tokio::test]
    async fn delete_removes_the_object_and_is_idempotent() {
        let (store, state) = store();
        let loc = managed(SecretOwner::Shared, "acme");
        store.put(&loc, &secret("v")).await.unwrap();
        store.delete(&loc).await.unwrap();
        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        assert!(state.stored(MANAGED_NAMESPACE, &name).is_none());
        store.delete(&loc).await.unwrap();
        assert!(matches!(store.get(&loc).await, Err(SecretError::NotFound)));
    }

    #[tokio::test]
    async fn external_read_uses_the_external_namespace_and_trims_trailing_newlines() {
        let (store, state) = store();
        state.put_raw(
            EXTERNAL_NAMESPACE,
            "db-creds",
            external_secret("db-creds", &[("password", "hunter2\n"), ("empty", "")]),
        );
        let ext = |name: &str, key: &str| {
            SecretLocator::External(ExternalRef::K8s {
                name: name.to_string(),
                key: key.to_string(),
            })
        };
        let got = store.get(&ext("db-creds", "password")).await.unwrap();
        assert_eq!(got.value.as_str(), "hunter2");
        assert_eq!(got.binding, None);
        assert!(matches!(
            store.get(&ext("db-creds", "empty")).await,
            Err(SecretError::NotFound)
        ));
        assert!(matches!(
            store.get(&ext("db-creds", "absent")).await,
            Err(SecretError::NotFound)
        ));
        assert!(matches!(
            store.get(&ext("nope", "password")).await,
            Err(SecretError::NotFound)
        ));
        for (_, path) in state.calls() {
            assert!(
                path.starts_with("/api/v1/namespaces/kubeclaw-secrets-external/secrets/"),
                "external reads only ever touch the external namespace: {path}"
            );
        }
    }

    #[tokio::test]
    async fn external_refs_are_read_only_and_never_touch_the_apiserver_on_write() {
        let (store, state) = store();
        let ext = SecretLocator::External(ExternalRef::K8s {
            name: "db-creds".to_string(),
            key: "password".to_string(),
        });
        assert!(matches!(
            store.put(&ext, &secret("x")).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(store.delete(&ext).await, Err(SecretError::Denied)));
        assert!(state.calls().is_empty());
    }

    #[tokio::test]
    async fn file_and_vault_locators_are_denied_without_any_apiserver_call() {
        let (store, state) = store();
        let file = SecretLocator::File {
            name: "broker-credentials".to_string(),
            key: "k".to_string(),
        };
        let vault = SecretLocator::External(ExternalRef::Vault {
            path: "secret/team/db".to_string(),
            field: "password".to_string(),
        });
        assert!(matches!(store.get(&file).await, Err(SecretError::Denied)));
        assert!(matches!(store.get(&vault).await, Err(SecretError::Denied)));
        assert!(state.calls().is_empty());
    }

    #[tokio::test]
    async fn apiserver_failures_map_to_unavailable() {
        let (store, state) = store();
        for f in [
            Failure::Status(403, "Forbidden"),
            Failure::Status(500, "InternalError"),
            Failure::Status(503, "ServiceUnavailable"),
            Failure::Transport,
        ] {
            state.fail_next(f);
            let err = store
                .get(&managed(SecretOwner::Shared, "acme"))
                .await
                .expect_err("must fail");
            assert!(matches!(err, SecretError::Unavailable(_)), "{err:?}");
            let text = err.to_string();
            assert!(
                !text.contains("fake apiserver") && !text.contains("refused"),
                "apiserver/transport text leaked: {text}"
            );
        }
        // Positive control: the very next call is served normally and says NotFound.
        let r = store.get(&managed(SecretOwner::Shared, "acme")).await;
        assert!(matches!(r, Err(SecretError::NotFound)));
    }

    #[tokio::test]
    async fn a_foreign_object_with_our_name_is_never_read_overwritten_or_deleted() {
        let (store, state) = store();
        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        // Same name, but no kubeclaw labels/annotations: someone else's object.
        state.put_raw(
            MANAGED_NAMESPACE,
            &name,
            json!({"apiVersion": "v1", "kind": "Secret",
                   "metadata": {"name": name, "namespace": MANAGED_NAMESPACE, "resourceVersion": "9"},
                   "data": {"value": b64("theirs")}}),
        );
        let loc = managed(SecretOwner::Shared, "acme");
        assert!(matches!(store.get(&loc).await, Err(SecretError::Denied)));
        assert!(matches!(
            store.put(&loc, &secret("mine")).await,
            Err(SecretError::Denied)
        ));
        assert!(matches!(store.delete(&loc).await, Err(SecretError::Denied)));
        let obj = state.stored(MANAGED_NAMESPACE, &name).unwrap();
        assert_eq!(decode(&obj["data"]["value"]), "theirs", "untouched");
    }

    #[tokio::test]
    async fn a_user_secret_with_a_missing_or_garbled_binding_is_never_served() {
        let cases: [(&str, Vec<(&str, &str)>); 6] = [
            ("missing host", vec![("value", "sk"), ("port", "443")]),
            (
                "missing port",
                vec![("value", "sk"), ("host", "api.acme.test")],
            ),
            ("both missing", vec![("value", "sk")]),
            (
                "non-numeric port",
                vec![
                    ("value", "sk"),
                    ("host", "api.acme.test"),
                    ("port", "not-a-port"),
                ],
            ),
            (
                "port 0",
                vec![("value", "sk"), ("host", "api.acme.test"), ("port", "0")],
            ),
            (
                "port out of range",
                vec![
                    ("value", "sk"),
                    ("host", "api.acme.test"),
                    ("port", "70000"),
                ],
            ),
        ];
        for (label, data) in cases {
            let (store, state) = store();
            let user = Uuid::new_v4();
            let svc = Uuid::new_v4().to_string();
            let name = k8s_object_name(&SecretOwner::User(user), &svc);
            state.put_raw(
                MANAGED_NAMESPACE,
                &name,
                managed_object(&name, &user.to_string(), &svc, &data),
            );
            let err = store
                .get(&managed(SecretOwner::User(user), &svc))
                .await
                .expect_err(label);
            match err {
                SecretError::Unavailable(d) => {
                    assert!(!d.contains("sk") && !d.contains("acme"), "{label}: {d}")
                }
                other => panic!("{label}: expected Unavailable, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_shared_secret_ignores_stray_binding_fields() {
        let (store, state) = store();
        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        state.put_raw(
            MANAGED_NAMESPACE,
            &name,
            managed_object(&name, "shared", "acme", &[("value", "sk"), ("host", "x")]),
        );
        let got = store
            .get(&managed(SecretOwner::Shared, "acme"))
            .await
            .unwrap();
        assert_eq!(got.binding, None);
    }

    #[tokio::test]
    async fn isolation_rechecks_deny_get_put_and_delete_without_writing() {
        let user = Uuid::new_v4();
        let other = Uuid::new_v4();
        let key = "svc-key";
        let name = k8s_object_name(&SecretOwner::User(user), key);
        let tampers: [(&str, &str, String); 3] = [
            (
                "wrong managed-by",
                "app.kubernetes.io/managed-by",
                "someone-else".into(),
            ),
            (
                "wrong key annotation",
                "kubeclaw.io/secret-key",
                "other-key".into(),
            ),
            (
                "wrong owner label",
                "kubeclaw.io/secret-owner",
                other.to_string(),
            ),
        ];
        for (label, field, bad) in tampers {
            for op in ["get", "put", "delete"] {
                let (store, state) = store();
                let mut obj = managed_object(
                    &name,
                    &user.to_string(),
                    key,
                    &[("value", "theirs"), ("host", "h.test"), ("port", "443")],
                );
                if field == "kubeclaw.io/secret-key" {
                    obj["metadata"]["annotations"][field] = json!(bad);
                } else {
                    obj["metadata"]["labels"][field] = json!(bad);
                }
                state.put_raw(MANAGED_NAMESPACE, &name, obj.clone());
                let loc = managed(SecretOwner::User(user), key);
                let r = match op {
                    "get" => store.get(&loc).await.map(|_| ()),
                    "put" => store
                        .put(&loc, &bound("mine", "h.test", 443))
                        .await
                        .map(|_| ()),
                    _ => store.delete(&loc).await,
                };
                assert!(matches!(r, Err(SecretError::Denied)), "{label}/{op}: {r:?}");
                assert!(
                    state.calls().iter().all(|(m, _)| m == "GET"),
                    "{label}/{op}: a write reached the apiserver: {:?}",
                    state.calls()
                );
                assert_eq!(
                    state.stored(MANAGED_NAMESPACE, &name),
                    Some(obj),
                    "{label}/{op}"
                );
            }
        }
    }

    #[tokio::test]
    async fn managed_keys_follow_the_shared_key_rule() {
        let (store, state) = store();
        let loc = |k: &str| managed(SecretOwner::Shared, k);
        assert!(store
            .put(&loc(&"a".repeat(128)), &secret("v"))
            .await
            .is_ok());
        let before = state.calls().len();
        for bad in [
            "a".repeat(129),
            ".lead".to_string(),
            "a/b".to_string(),
            "k\n".to_string(),
            "k\nx".to_string(),
            String::new(),
        ] {
            assert!(
                matches!(store.get(&loc(&bad)).await, Err(SecretError::Denied)),
                "{bad:?}"
            );
            assert!(matches!(
                store.put(&loc(&bad), &secret("v")).await,
                Err(SecretError::Denied)
            ));
            assert!(matches!(
                store.delete(&loc(&bad)).await,
                Err(SecretError::Denied)
            ));
        }
        assert_eq!(
            state.calls().len(),
            before,
            "refused before any apiserver call"
        );
    }

    #[tokio::test]
    async fn an_empty_value_is_refused_on_put() {
        let (store, state) = store();
        let r = store
            .put(&managed(SecretOwner::Shared, "acme"), &secret(""))
            .await;
        assert!(matches!(r, Err(SecretError::Denied)));
        assert!(state.calls().is_empty());
    }

    #[tokio::test]
    async fn p4_users_with_the_same_key_never_share_or_read_each_others_object() {
        let (store, state) = store();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let key = Uuid::new_v4().to_string();
        store
            .put(
                &managed(SecretOwner::User(a), &key),
                &bound("a-secret", "a.test", 443),
            )
            .await
            .unwrap();
        store
            .put(
                &managed(SecretOwner::User(b), &key),
                &bound("b-secret", "b.test", 443),
            )
            .await
            .unwrap();
        let (name_a, name_b) = (
            k8s_object_name(&SecretOwner::User(a), &key),
            k8s_object_name(&SecretOwner::User(b), &key),
        );
        assert_ne!(name_a, name_b);
        assert_eq!(
            store
                .get(&managed(SecretOwner::User(a), &key))
                .await
                .unwrap()
                .value
                .as_str(),
            "a-secret"
        );
        assert_eq!(
            store
                .get(&managed(SecretOwner::User(b), &key))
                .await
                .unwrap()
                .value
                .as_str(),
            "b-secret"
        );
        // Out of band, B's object is replaced by a copy of A's. Reading it as B must be refused:
        // the owner label in the object is not B's.
        let a_obj = state.stored(MANAGED_NAMESPACE, &name_a).unwrap();
        state.put_raw(MANAGED_NAMESPACE, &name_b, a_obj);
        let r = store.get(&managed(SecretOwner::User(b), &key)).await;
        assert!(
            matches!(r, Err(SecretError::Denied)),
            "owner label mismatch must be Denied"
        );
    }

    #[tokio::test]
    async fn p5_k8s_external_ref_never_addresses_the_managed_namespace() {
        let (store, state) = store();
        store
            .put(
                &managed(SecretOwner::Shared, "acme"),
                &secret("managed-value"),
            )
            .await
            .unwrap();
        // The managed object's own name, asked for as an EXTERNAL ref: it must be looked up in the
        // external namespace, where it does not exist.
        let managed_name = k8s_object_name(&SecretOwner::Shared, "acme");
        let before = state.calls().len();
        let ext = SecretLocator::External(ExternalRef::K8s {
            name: managed_name,
            key: "value".to_string(),
        });
        let r = store.get(&ext).await;
        assert!(
            matches!(r, Err(SecretError::NotFound)),
            "an external ref must not resolve a managed object"
        );
        let new_calls: Vec<(String, String)> = state.calls()[before..].to_vec();
        assert!(
            !new_calls.is_empty(),
            "the lookup really went to the apiserver"
        );
        for (_, path) in &new_calls {
            assert!(
                path.starts_with("/api/v1/namespaces/kubeclaw-secrets-external/secrets/"),
                "{path}"
            );
        }
        // Refs that could smuggle another namespace/path or are not valid object names are
        // Denied before any call is made.
        let calls_before = state.calls().len();
        for bad_name in [
            "../kubeclaw-secrets/x",
            "a/b",
            "UPPER",
            "",
            "x_y",
            "..",
            "a..b",
            "-a",
        ] {
            let r = store
                .get(&SecretLocator::External(ExternalRef::K8s {
                    name: bad_name.to_string(),
                    key: "value".to_string(),
                }))
                .await;
            assert!(matches!(r, Err(SecretError::Denied)), "name {bad_name:?}");
        }
        for bad_key in ["", "a/b", "..", "has space", "k\n"] {
            let r = store
                .get(&SecretLocator::External(ExternalRef::K8s {
                    name: "db-creds".to_string(),
                    key: bad_key.to_string(),
                }))
                .await;
            assert!(matches!(r, Err(SecretError::Denied)), "key {bad_key:?}");
        }
        assert_eq!(
            state.calls().len(),
            calls_before,
            "no apiserver call for refused refs"
        );
    }

    // ---- configurable namespaces -----------------------------------------------------------

    fn ns_lookup(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let pairs = pairs.to_vec();
        move |k| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    #[test]
    fn a_non_utf8_namespace_variable_is_an_error_not_unset() {
        use std::os::unix::ffi::OsStringExt;
        let err = SecretNamespaces::from_env_lookup(&|k| {
            if k == "KUBECLAW_SECRETS_NAMESPACE" {
                Err(std::env::VarError::NotUnicode(
                    std::ffi::OsString::from_vec(vec![0xff, 0xfe]),
                ))
            } else {
                Err(std::env::VarError::NotPresent)
            }
        })
        .expect_err("non-UTF-8");
        assert!(
            err.to_string().contains("KUBECLAW_SECRETS_NAMESPACE"),
            "{err}"
        );
        let ok =
            SecretNamespaces::from_env_lookup(&|_| Err(std::env::VarError::NotPresent)).unwrap();
        assert_eq!(ok, SecretNamespaces::default());
    }

    #[test]
    fn namespaces_default_when_unset() {
        let got = SecretNamespaces::from_lookup(&ns_lookup(&[])).unwrap();
        assert_eq!(got, SecretNamespaces::default());
        assert_eq!(got.managed, "kubeclaw-secrets");
        assert_eq!(got.external, "kubeclaw-secrets-external");
    }

    #[test]
    fn namespaces_override_both() {
        let got = SecretNamespaces::from_lookup(&ns_lookup(&[
            ("KUBECLAW_SECRETS_NAMESPACE", " tenant-a-secrets "),
            (
                "KUBECLAW_SECRETS_EXTERNAL_NAMESPACE",
                "tenant-a-secrets-external",
            ),
        ]))
        .unwrap();
        assert_eq!(got.managed, "tenant-a-secrets");
        assert_eq!(got.external, "tenant-a-secrets-external");
    }

    #[test]
    fn namespaces_override_one_keeps_the_other_default() {
        let got =
            SecretNamespaces::from_lookup(&ns_lookup(&[("KUBECLAW_SECRETS_NAMESPACE", "t-s")]))
                .unwrap();
        assert_eq!(got.managed, "t-s");
        assert_eq!(got.external, EXTERNAL_NAMESPACE);
        let got = SecretNamespaces::from_lookup(&ns_lookup(&[(
            "KUBECLAW_SECRETS_EXTERNAL_NAMESPACE",
            "t-x",
        )]))
        .unwrap();
        assert_eq!(got.managed, MANAGED_NAMESPACE);
        assert_eq!(got.external, "t-x");
    }

    #[test]
    fn namespaces_reject_empty_whitespace_upper_case_dash_edges_and_64_chars() {
        let too_long: &'static str = Box::leak("a".repeat(64).into_boxed_str());
        for var in [
            "KUBECLAW_SECRETS_NAMESPACE",
            "KUBECLAW_SECRETS_EXTERNAL_NAMESPACE",
        ] {
            for bad in [
                "", "  ", "Tenant", "-a", "a-", "a_b", "a.b", "a b", "a/b", too_long,
            ] {
                let err = SecretNamespaces::from_lookup(&ns_lookup(&[(var, bad)])).expect_err(bad);
                let msg = err.to_string();
                assert!(
                    msg.contains(var) && msg.contains("DNS-1123"),
                    "{bad:?}: {msg}"
                );
            }
        }
        let max: &'static str = Box::leak("a".repeat(63).into_boxed_str());
        assert!(
            SecretNamespaces::from_lookup(&ns_lookup(&[("KUBECLAW_SECRETS_NAMESPACE", max)]))
                .is_ok()
        );
    }

    #[test]
    fn namespaces_reject_equal_values() {
        let err = SecretNamespaces::from_lookup(&ns_lookup(&[
            ("KUBECLAW_SECRETS_NAMESPACE", "same"),
            ("KUBECLAW_SECRETS_EXTERNAL_NAMESPACE", "same"),
        ]))
        .expect_err("equal");
        assert!(err.to_string().contains("different namespaces"), "{err}");
        // An override that collides with the other variable's default is equal too.
        let err = SecretNamespaces::from_lookup(&ns_lookup(&[(
            "KUBECLAW_SECRETS_NAMESPACE",
            "kubeclaw-secrets-external",
        )]))
        .expect_err("collides with the default external namespace");
        assert!(err.to_string().contains("different namespaces"), "{err}");
    }

    #[tokio::test]
    async fn a_store_with_custom_namespaces_writes_and_reads_under_them() {
        let state = Arc::new(FakeState::default());
        let store = KubernetesSecretStore::with_namespaces(
            fake_client(state.clone()),
            SecretNamespaces {
                managed: "tenant-a-secrets".to_string(),
                external: "tenant-a-secrets-external".to_string(),
            },
        );
        let loc = managed(SecretOwner::Shared, "acme");
        store.put(&loc, &secret("sk-a")).await.unwrap();
        let name = k8s_object_name(&SecretOwner::Shared, "acme");
        assert!(state.stored("tenant-a-secrets", &name).is_some());
        assert!(state.stored(MANAGED_NAMESPACE, &name).is_none());
        state.put_raw(
            "tenant-a-secrets-external",
            "db-creds",
            external_secret("db-creds", &[("password", "pw")]),
        );
        let got = store
            .get(&SecretLocator::External(ExternalRef::K8s {
                name: "db-creds".to_string(),
                key: "password".to_string(),
            }))
            .await
            .unwrap();
        assert_eq!(got.value.as_str(), "pw");
        let calls = state.calls();
        assert!(!calls.is_empty());
        for (_, path) in calls {
            assert!(
                path.contains("/namespaces/tenant-a-secrets/secrets")
                    || path.contains("/namespaces/tenant-a-secrets-external/secrets"),
                "{path}"
            );
            assert!(!path.contains("/namespaces/kubeclaw-secrets"), "{path}");
        }
    }

    #[tokio::test]
    async fn the_default_store_still_uses_the_default_namespaces() {
        let (store, _state) = store();
        assert_eq!(store.namespaces(), &SecretNamespaces::default());
    }
}
