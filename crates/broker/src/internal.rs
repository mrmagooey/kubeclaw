//! The broker's internal listener (default `0.0.0.0:8444`, `KUBECLAW_INTERNAL_LISTEN`): the one
//! way a secret VALUE is ever written into a backend (docs/specs/2026-10-10-v2-secret-backends.md
//! §4.6). Only the coordinator may call it: NetworkPolicy allows 8444 from `app: coordinator`
//! alone, and every request must carry a single-use `secret-admin` token whose `op` claim binds
//! it to the exact method/owner/key/binding/value in the body.
//!
//! This listener serves `PUT` and `DELETE /internal/secrets` and nothing else; the 8443
//! listener has no such route and refuses this token type (`typ`/`aud` differ). No response and
//! no log line ever contains a value.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::proxy::{coded_refusal, escape_for_audit_line};
use crate::secrets::{
    is_valid_secret_key, HostBinding, SecretBackendKind, SecretError, SecretLocator, SecretOwner,
    SecretStore, StoredSecret, CODE_BACKEND_READ_ONLY, CODE_SECRET_STORE_UNAVAILABLE,
};
use crate::service_policy::is_dns_name;
use crate::token::{secret_admin_op_hash, KeyRing, SecretAdminVerify, VerifyingKeyRing};

/// Header carrying the secret-admin token (not the 8443 `x-kubeclaw-token`).
pub const INTERNAL_TOKEN_HEADER: &str = "x-kubeclaw-internal-token";
pub const DEFAULT_INTERNAL_LISTEN: &str = "0.0.0.0:8444";
/// Request body cap: a value is at most `MAX_VALUE_BYTES`; this leaves room for the JSON.
pub const MAX_INTERNAL_BODY_BYTES: usize = 16 * 1024;
/// A pasted value is 1..=8192 bytes (spec §5.2).
pub const MAX_VALUE_BYTES: usize = 8192;
const MAX_SEEN_JTIS: usize = 4096;
const MAX_JTI_LEN: usize = 64;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InternalSecretWrite {
    #[serde(default)]
    pub owner: Option<uuid::Uuid>,
    pub key: String,
    #[serde(default)]
    pub value: Option<Zeroizing<String>>,
    #[serde(default)]
    pub binding: Option<HostBinding>,
}

#[derive(Serialize, Deserialize)]
pub struct InternalSecretWriteResponse {
    pub version: u64,
}

/// An opaque refusal (spec section 6, R-D): fixed plain text, no detail. The reason goes to the broker's log only.
fn refuse(status: StatusCode, text: &'static str) -> Response {
    (status, text).into_response()
}

fn valid_binding(b: &HostBinding) -> bool {
    // R-E: the same host rule as every dynamic service (lower-case LDH labels, at least two, no IP literal).
    b.port != 0 && is_dns_name(&b.host)
}

/// The shape rules of §4.6, pure so they can be tested without a server. `Err` carries a fixed
/// reason for the broker's log (never sent to the client, never containing a value).
pub fn validate_write(method: &Method, w: &InternalSecretWrite) -> Result<(), &'static str> {
    if !is_valid_secret_key(&w.key) {
        return Err("key must be 1-128 characters of [A-Za-z0-9._-], start alphanumeric, no '..'");
    }
    if w.owner.is_some() {
        match uuid::Uuid::parse_str(&w.key) {
            Ok(u) if u.to_string() == w.key => {}
            _ => return Err("a user-owned key must be the canonical service uuid"),
        }
    }
    if let Some(b) = &w.binding {
        if !valid_binding(b) {
            return Err("binding host must be a lower-case DNS name and port non-zero");
        }
    }
    if *method == Method::PUT {
        let Some(value) = &w.value else {
            return Err("PUT requires a value");
        };
        if value.is_empty() || value.len() > MAX_VALUE_BYTES {
            return Err("value must be 1..=8192 bytes");
        }
        match (w.owner.is_some(), w.binding.is_some()) {
            (true, false) => Err("user-owned writes require a binding"),
            (false, true) => Err("shared writes forbid a binding"),
            _ => Ok(()),
        }
    } else if *method == Method::DELETE {
        if w.value.is_some() || w.binding.is_some() {
            Err("DELETE carries neither a value nor a binding")
        } else {
            Ok(())
        }
    } else {
        Err("method not allowed")
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

fn unix_now() -> anyhow::Result<i64> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| anyhow::anyhow!("system clock is before the Unix epoch: {e}"))?
        .as_secs();
    i64::try_from(secs).map_err(|_| anyhow::anyhow!("system time overflows i64"))
}

#[derive(Debug, PartialEq, Eq)]
enum JtiRefusal {
    Replayed,
    Malformed,
    Full,
}

pub struct InternalState {
    verifier: VerifyingKeyRing,
    secrets: Arc<dyn SecretStore>,
    /// The configured backend. A store `Denied` on a write means "read-only" ONLY for the file backend; this is decided
    /// here from the configuration, never by guessing from error text.
    backend: SecretBackendKind,
    /// jti -> the token's `exp`. An entry is kept while `now <= exp` and dropped only strictly after `exp`: a token is
    /// still valid AT `exp` (expiry is `exp < now`, zero leeway), so purging at `now == exp` would allow a replay.
    seen: Mutex<BTreeMap<String, i64>>,
    clock: Arc<dyn Fn() -> anyhow::Result<i64> + Send + Sync>,
}

impl InternalState {
    /// `secrets` must be the same handle the 8443 routes read through (the cache-wrapped store),
    /// so a write here invalidates what 8443 would otherwise serve from cache.
    pub fn new(
        keyring: &KeyRing,
        secrets: Arc<dyn SecretStore>,
        backend: SecretBackendKind,
    ) -> Self {
        Self::with_clock(keyring, secrets, backend, Arc::new(unix_now))
    }

    pub fn with_clock(
        keyring: &KeyRing,
        secrets: Arc<dyn SecretStore>,
        backend: SecretBackendKind,
        clock: Arc<dyn Fn() -> anyhow::Result<i64> + Send + Sync>,
    ) -> Self {
        Self {
            verifier: keyring.verifying_only(),
            secrets,
            backend,
            seen: Mutex::new(BTreeMap::new()),
            clock,
        }
    }

    fn consume_jti(&self, jti: &str, exp: i64, now: i64) -> Result<(), JtiRefusal> {
        if jti.is_empty() || jti.len() > MAX_JTI_LEN {
            return Err(JtiRefusal::Malformed);
        }
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        seen.retain(|_, until| *until >= now);
        if seen.contains_key(jti) {
            return Err(JtiRefusal::Replayed);
        }
        if seen.len() >= MAX_SEEN_JTIS {
            return Err(JtiRefusal::Full);
        }
        seen.insert(jti.to_string(), exp);
        Ok(())
    }
}

/// One audit line per request that reached the listener, mirroring `proxy.rs`'s `audit_line`
/// discipline: the owner and key (never a value), the method and the decision.
fn audit(method: &str, owner: &str, key: &str, decision: &str) {
    let line = format!(
        "kubeclaw-broker: audit internal-secret method={method} owner={} key={} decision={decision}",
        escape_for_audit_line(owner),
        escape_for_audit_line(key),
    );
    if let Some(sink) = crate::proxy::LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

/// An operator diagnostic: stderr plus the test sink, the same destination as `audit`, so the no-value-in-logs tests
/// see every line this module can emit. Callers pass fixed strings only, never a value.
fn diag(line: impl Into<String>) {
    let line: String = line.into();
    if let Some(sink) = crate::proxy::LOG_LINES.get() {
        sink.lock().unwrap().push(line.clone());
    }
    eprintln!("{line}");
}

fn store_unavailable() -> Response {
    coded_refusal(
        StatusCode::SERVICE_UNAVAILABLE,
        CODE_SECRET_STORE_UNAVAILABLE,
        "secret store unavailable",
    )
}

fn store_refusal(
    backend: SecretBackendKind,
    method: &str,
    owner: &str,
    key: &str,
    e: SecretError,
) -> Response {
    audit(method, owner, key, "denied");
    match e {
        SecretError::Denied if backend == SecretBackendKind::File => {
            diag(
                "kubeclaw-broker: internal write refused: the file backend does not accept writes",
            );
            coded_refusal(
                StatusCode::CONFLICT,
                CODE_BACKEND_READ_ONLY,
                "the active secret backend is read-only",
            )
        }
        SecretError::Denied => {
            // A writable backend refused this particular write (e.g. a managed-area violation). Not "read-only".
            diag(format!(
                "kubeclaw-broker: internal write refused by the {backend} backend"
            ));
            refuse(StatusCode::FORBIDDEN, "forbidden")
        }
        SecretError::NotFound => {
            diag(
                "kubeclaw-broker: internal write failed: the backend reported not-found on a write",
            );
            store_unavailable()
        }
        SecretError::Unavailable(detail) => {
            // The stores only ever put fixed strings in here (never a value, never a response body).
            diag(format!("kubeclaw-broker: internal write failed: {detail}"));
            store_unavailable()
        }
    }
}

async fn write_handler(
    State(st): State<Arc<InternalState>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let method_str = method.as_str().to_string();
    let now = match (st.clock)() {
        Ok(n) => n,
        Err(e) => {
            diag(format!("kubeclaw-broker: internal listener: {e}"));
            audit(&method_str, "-", "-", "denied");
            return refuse(StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    let Some(token) = headers
        .get(INTERNAL_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
    else {
        audit(&method_str, "-", "-", "denied");
        return refuse(StatusCode::UNAUTHORIZED, "unauthorized");
    };
    let claims = match st.verifier.verify_secret_admin_at(token, now) {
        Ok(c) => c,
        Err(e) => {
            crate::metrics::token_rejected(&e);
            diag(format!("kubeclaw-broker: internal token refused: {e}"));
            audit(&method_str, "-", "-", "denied");
            return refuse(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    };
    let mut write: InternalSecretWrite = match serde_json::from_slice(&body) {
        Ok(w) => w,
        Err(_) => {
            diag("kubeclaw-broker: internal write refused: body is not a valid request");
            audit(&method_str, "-", "-", "denied");
            return refuse(StatusCode::BAD_REQUEST, "bad request");
        }
    };
    let owner_str = write
        .owner
        .map(|u| u.to_string())
        .unwrap_or_else(|| "shared".to_string());
    if let Err(reason) = validate_write(&method, &write) {
        diag(format!("kubeclaw-broker: internal write refused: {reason}"));
        audit(&method_str, &owner_str, &write.key, "denied");
        return refuse(StatusCode::BAD_REQUEST, "bad request");
    }
    let expected = secret_admin_op_hash(
        method.as_str(),
        write.owner,
        &write.key,
        write.binding.as_ref(),
        write.value.as_ref().map(|v| v.as_str()),
    );
    if !ct_eq(&expected, &claims.op) {
        diag(
            "kubeclaw-broker: internal write refused: the token was minted for a different request",
        );
        audit(&method_str, &owner_str, &write.key, "denied");
        return refuse(StatusCode::FORBIDDEN, "forbidden");
    }

    // Only now, with the body parsed, shaped and bound to the token, is the token spent (and still before any store
    // call): a captured token cannot be burned by a request whose body was mutated.
    match st.consume_jti(&claims.jti, claims.exp, now) {
        Ok(()) => {}
        Err(JtiRefusal::Full) => {
            diag("kubeclaw-broker: internal token refused: too many live tokens");
            audit(&method_str, "-", "-", "denied");
            return refuse(StatusCode::SERVICE_UNAVAILABLE, "overloaded");
        }
        Err(why) => {
            crate::metrics::token_rejected_with(match why {
                JtiRefusal::Replayed => "replayed",
                _ => "malformed",
            });
            diag(format!("kubeclaw-broker: internal token refused: {why:?}"));
            audit(&method_str, "-", "-", "denied");
            return refuse(StatusCode::UNAUTHORIZED, "unauthorized");
        }
    }

    let owner = match write.owner {
        Some(u) => SecretOwner::User(u),
        None => SecretOwner::Shared,
    };
    let locator = SecretLocator::Managed {
        owner,
        key: write.key.clone(),
    };
    if method == Method::PUT {
        let Some(value) = write.value.take() else {
            audit(&method_str, &owner_str, &write.key, "denied");
            return refuse(StatusCode::BAD_REQUEST, "bad request");
        };
        let stored = StoredSecret {
            value,
            binding: write.binding.take(),
        };
        match st.secrets.put(&locator, &stored).await {
            Ok(version) => {
                audit(&method_str, &owner_str, &write.key, "allowed");
                (
                    StatusCode::OK,
                    Json(InternalSecretWriteResponse { version }),
                )
                    .into_response()
            }
            Err(e) => store_refusal(st.backend, &method_str, &owner_str, &write.key, e),
        }
    } else {
        match st.secrets.delete(&locator).await {
            // Idempotent: a secret that is already gone is a successful delete (the reaper
            // retries deletes and must be able to finish).
            Ok(()) | Err(SecretError::NotFound) => {
                audit(&method_str, &owner_str, &write.key, "allowed");
                StatusCode::NO_CONTENT.into_response()
            }
            Err(e) => store_refusal(st.backend, &method_str, &owner_str, &write.key, e),
        }
    }
}

/// The router served on the internal listener. `PUT` and `DELETE /internal/secrets` only; every
/// other path is axum's empty 404, every other method on that path its 405.
pub fn build_internal_router(state: Arc<InternalState>) -> Router {
    Router::new()
        .route(
            "/internal/secrets",
            put(write_handler).delete(write_handler),
        )
        .layer(DefaultBodyLimit::max(MAX_INTERNAL_BODY_BYTES))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;

    struct NullStore;

    #[async_trait]
    impl SecretStore for NullStore {
        async fn get(&self, _r: &SecretLocator) -> Result<StoredSecret, SecretError> {
            Err(SecretError::NotFound)
        }
        async fn put(&self, _r: &SecretLocator, _v: &StoredSecret) -> Result<u64, SecretError> {
            Ok(1)
        }
        async fn delete(&self, _r: &SecretLocator) -> Result<(), SecretError> {
            Ok(())
        }
    }

    fn state_at(now: i64) -> InternalState {
        InternalState::with_clock(
            &KeyRing::generate("k1"),
            Arc::new(NullStore),
            SecretBackendKind::Kubernetes,
            Arc::new(move || Ok(now)),
        )
    }

    fn w(
        owner: Option<uuid::Uuid>,
        key: &str,
        value: Option<&str>,
        binding: Option<(&str, u16)>,
    ) -> InternalSecretWrite {
        InternalSecretWrite {
            owner,
            key: key.to_string(),
            value: value.map(|v| Zeroizing::new(v.to_string())),
            binding: binding.map(|(h, p)| HostBinding {
                host: h.to_string(),
                port: p,
            }),
        }
    }

    #[test]
    fn put_shape_rules() {
        let u = uuid::Uuid::new_v4();
        let us = u.to_string();
        assert!(validate_write(&Method::PUT, &w(None, "acme", Some("v"), None)).is_ok());
        assert!(validate_write(
            &Method::PUT,
            &w(Some(u), &us, Some("v"), Some(("api.acme.test", 443)))
        )
        .is_ok());
        // value is required, non-empty, at most 8192 bytes; inner whitespace and newlines survive
        assert!(validate_write(&Method::PUT, &w(None, "acme", None, None)).is_err());
        assert!(validate_write(&Method::PUT, &w(None, "acme", Some(""), None)).is_err());
        let (max, over) = ("a".repeat(8192), "a".repeat(8193));
        assert!(validate_write(&Method::PUT, &w(None, "acme", Some(max.as_str()), None)).is_ok());
        assert!(validate_write(&Method::PUT, &w(None, "acme", Some(over.as_str()), None)).is_err());
        assert!(validate_write(
            &Method::PUT,
            &w(None, "acme", Some("-----BEGIN\nline two  \n"), None)
        )
        .is_ok());
        // user-owned needs a binding, shared forbids one
        assert!(validate_write(&Method::PUT, &w(Some(u), &us, Some("v"), None)).is_err());
        assert!(validate_write(
            &Method::PUT,
            &w(None, "acme", Some("v"), Some(("h.test", 443)))
        )
        .is_err());
    }

    #[test]
    fn delete_shape_rules() {
        let u = uuid::Uuid::new_v4();
        assert!(validate_write(&Method::DELETE, &w(None, "acme", None, None)).is_ok());
        assert!(validate_write(&Method::DELETE, &w(Some(u), &u.to_string(), None, None)).is_ok());
        assert!(validate_write(&Method::DELETE, &w(None, "acme", Some("v"), None)).is_err());
        assert!(validate_write(
            &Method::DELETE,
            &w(None, "acme", None, Some(("h.test", 443)))
        )
        .is_err());
        assert!(validate_write(&Method::GET, &w(None, "acme", None, None)).is_err());
        assert!(validate_write(&Method::POST, &w(None, "acme", Some("v"), None)).is_err());
    }

    #[test]
    fn key_and_binding_alphabets() {
        let long = "k".repeat(129);
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a b",
            "a\n",
            "a%2fb",
            "a\0b",
            long.as_str(),
        ] {
            assert!(
                validate_write(&Method::PUT, &w(None, bad, Some("v"), None)).is_err(),
                "key {bad:?}"
            );
        }
        let u = uuid::Uuid::new_v4();
        let us = u.to_string();
        for (host, port) in [
            ("", 443),
            ("API.acme.test", 443),
            ("api acme.test", 443),
            ("127.0.0.1", 443),
            ("10.0.0.1", 443),
            ("2130706433", 443),
            ("localhost", 443),
            ("db", 443),
            (".acme.test", 443),
            ("acme.test.", 443),
            ("a..b", 443),
            ("api.acme.test", 0),
        ] {
            assert!(
                validate_write(
                    &Method::PUT,
                    &w(Some(u), &us, Some("v"), Some((host, port)))
                )
                .is_err(),
                "binding {host:?}:{port}"
            );
        }
    }

    #[test]
    fn a_user_owned_key_must_be_the_canonical_uuid() {
        let u = uuid::Uuid::new_v4();
        let b = Some(("api.acme.test", 443));
        assert!(validate_write(&Method::PUT, &w(Some(u), &u.to_string(), Some("v"), b)).is_ok());
        for bad in [
            "acme".to_string(),
            u.to_string().to_uppercase(),
            u.simple().to_string(),
            format!("{{{u}}}"),
            format!("urn:uuid:{u}"),
        ] {
            assert!(
                validate_write(&Method::PUT, &w(Some(u), &bad, Some("v"), b)).is_err(),
                "key {bad:?}"
            );
        }
    }

    #[test]
    fn the_jti_set_is_single_use_until_exp_and_bounded() {
        let st = state_at(1000);
        assert_eq!(st.consume_jti("a", 1020, 1000), Ok(()));
        assert_eq!(st.consume_jti("a", 1020, 1001), Err(JtiRefusal::Replayed));
        assert_eq!(st.consume_jti("b", 1020, 1001), Ok(()));
        // AT exp the token still verifies (expiry is exp < now), so the entry must still be there ...
        assert_eq!(st.consume_jti("a", 1020, 1020), Err(JtiRefusal::Replayed));
        // ... and it is purged only strictly after exp (the token is refused by expiry by then).
        assert_eq!(st.consume_jti("a", 1050, 1021), Ok(()));
        assert_eq!(st.consume_jti("", 1020, 1000), Err(JtiRefusal::Malformed));
        assert_eq!(
            st.consume_jti(&"j".repeat(65), 1020, 1000),
            Err(JtiRefusal::Malformed)
        );
        // Bounded: MAX_SEEN_JTIS live entries fill it, the next live token is refused ...
        let full = state_at(1000);
        for i in 0..MAX_SEEN_JTIS {
            assert_eq!(full.consume_jti(&format!("j{i}"), 1020, 1000), Ok(()));
        }
        assert_eq!(
            full.consume_jti("one-more", 1020, 1000),
            Err(JtiRefusal::Full)
        );
        // ... and expiry frees room again.
        assert_eq!(full.consume_jti("one-more", 1100, 1021), Ok(()));
    }

    /// Verify + consume against ONE injected clock, across the expiry boundary: a replay at now == exp must be refused
    /// by the jti set (the token still verifies there), and at exp + 1 by expiry.
    #[test]
    fn a_replay_at_exactly_exp_is_refused_by_the_jti_set_and_after_exp_by_expiry() {
        let ring = KeyRing::generate("k1");
        let st = InternalState::with_clock(
            &ring,
            Arc::new(NullStore),
            SecretBackendKind::Kubernetes,
            Arc::new(|| Ok(0)),
        );
        let token = ring.mint_secret_admin(&"a".repeat(64)).unwrap();
        let claims = st.verifier.verify_secret_admin(&token).unwrap();
        let exp = claims.exp;
        let admit = |now: i64| {
            let c = st
                .verifier
                .verify_secret_admin_at(&token, now)
                .map_err(|_| "expired")?;
            st.consume_jti(&c.jti, c.exp, now).map_err(|_| "replayed")
        };
        assert_eq!(admit(exp - 5), Ok(()));
        assert_eq!(
            admit(exp),
            Err("replayed"),
            "still valid at exp, so the jti must still be remembered"
        );
        assert_eq!(admit(exp + 1), Err("expired"));
    }

    #[test]
    fn ct_eq_compares_whole_strings() {
        assert!(ct_eq("abc", "abc"));
        assert!(!ct_eq("abc", "abd"));
        assert!(!ct_eq("abc", "abcd"));
        assert!(!ct_eq("", "a"));
        assert!(ct_eq("", ""));
    }
}
