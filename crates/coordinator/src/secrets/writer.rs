//! The coordinator's only path to a stored secret value: the broker's internal write endpoint (port 8444, spec section 4.6). Every
//! call mints a single-use `secret-admin` token whose `op` claim is the hash of exactly the write being sent, so a token for one
//! write cannot be replayed for another. Values travel only as `Zeroizing<String>`; no error, `Debug` output or log line built here
//! contains one.

use std::time::Duration;

use async_trait::async_trait;
use kubeclaw_broker::internal::{InternalSecretWrite, InternalSecretWriteResponse};
use kubeclaw_broker::secrets::{is_valid_secret_key, HostBinding};
use kubeclaw_broker::token::secret_admin_op_hash;
use kubeclaw_broker::KeyRing;
use uuid::Uuid;
use zeroize::Zeroizing;

/// The header the broker's 8444 listener reads the `secret-admin` token from.
pub use kubeclaw_broker::INTERNAL_TOKEN_HEADER;
const INTERNAL_SECRETS_PATH: &str = "/internal/secrets";
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);
/// The most of a broker answer that is read (its real answers are a few bytes).
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretWriteError {
    /// The active backend cannot hold managed secrets (`KUBECLAW_SECRET_BACKEND=file`): wire code `backend_read_only`.
    ReadOnlyBackend,
    /// The broker or its backend could not be reached or answered 503 (`secret_store_unavailable` or `overloaded`). Never retried here.
    Unavailable(String),
    /// The broker refused (anything but 2xx, 409 or 503). The text is fixed and never contains the broker's response body.
    Refused(String),
}

impl std::fmt::Display for SecretWriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReadOnlyBackend => f.write_str("backend_read_only"),
            Self::Unavailable(m) => write!(f, "secret_store_unavailable: {m}"),
            Self::Refused(m) => write!(f, "refused: {m}"),
        }
    }
}

impl std::error::Error for SecretWriteError {}

#[async_trait]
pub trait SecretWriter: Send + Sync {
    /// Stores `value` (and `binding` for a user-owned secret) and returns the backend version.
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: Zeroizing<String>,
        binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError>;
    /// Deletes the secret. Idempotent: an absent secret is `Ok(())`.
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError>;
}

/// The writer an `AdminState` has until `with_secrets` installs a real one: every call fails closed.
pub struct UnconfiguredSecretWriter;

#[async_trait]
impl SecretWriter for UnconfiguredSecretWriter {
    async fn put(
        &self,
        _owner: Option<Uuid>,
        _key: &str,
        _value: Zeroizing<String>,
        _binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        Err(SecretWriteError::Unavailable(
            "no secret writer is configured".to_string(),
        ))
    }
    async fn delete(&self, _owner: Option<Uuid>, _key: &str) -> Result<(), SecretWriteError> {
        Err(SecretWriteError::Unavailable(
            "no secret writer is configured".to_string(),
        ))
    }
}

/// Talks to the broker's internal listener. Redirects and proxy environment are off (the target is a fixed in-cluster Service).
pub struct BrokerSecretWriter {
    client: reqwest::Client,
    endpoint: String,
    keyring: KeyRing,
}

impl BrokerSecretWriter {
    /// `base_url` is an http(s) origin (`SecretsConfig::broker_internal_url`).
    pub fn new(base_url: &str, keyring: KeyRing) -> anyhow::Result<Self> {
        let parsed = reqwest::Url::parse(base_url).map_err(|e| {
            anyhow::anyhow!("the broker internal URL {base_url:?} is not a URL: {e}")
        })?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "http" | "https")
                && parsed.host_str().is_some()
                && matches!(parsed.path(), "" | "/")
                && parsed.query().is_none()
                && parsed.fragment().is_none(),
            "the broker internal URL must be an http(s) origin, got {base_url:?}"
        );
        let client = reqwest::Client::builder()
            .tls_built_in_native_certs(false)
            .timeout(WRITE_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            endpoint: format!(
                "{}{INTERNAL_SECRETS_PATH}",
                parsed.as_str().trim_end_matches('/')
            ),
            keyring,
        })
    }

    async fn call(
        &self,
        method: reqwest::Method,
        owner: Option<Uuid>,
        key: &str,
        value: Option<&Zeroizing<String>>,
        binding: Option<HostBinding>,
    ) -> Result<(reqwest::StatusCode, Vec<u8>), SecretWriteError> {
        let op = secret_admin_op_hash(
            method.as_str(),
            owner,
            key,
            binding.as_ref(),
            value.map(|v| v.as_str()),
        );
        let token = self.keyring.mint_secret_admin(&op).map_err(|e| {
            SecretWriteError::Unavailable(format!("minting the secret-admin token failed: {e}"))
        })?;
        let wire = InternalSecretWrite {
            owner,
            key: key.to_string(),
            value: value.cloned(),
            binding,
        };
        // The serialized body holds the value: keep it in a zeroizing buffer until it is handed to the HTTP stack.
        let body =
            Zeroizing::new(serde_json::to_vec(&wire).map_err(|_| {
                SecretWriteError::Unavailable("encoding the write failed".to_string())
            })?);
        drop(wire);
        let resp = self
            .client
            .request(method, &self.endpoint)
            .header(INTERNAL_TOKEN_HEADER, token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .send()
            .await
            .map_err(|e| {
                SecretWriteError::Unavailable(format!(
                    "the broker internal endpoint is unreachable: {}",
                    e.without_url()
                ))
            })?;
        let status = resp.status();
        // The broker's answers are tiny; cap what is read so a hostile or broken peer cannot make this buffer without bound.
        let mut resp = resp;
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| {
            SecretWriteError::Unavailable(format!(
                "reading the broker answer failed: {}",
                e.without_url()
            ))
        })? {
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(SecretWriteError::Unavailable(
                    "the broker answer is too large".to_string(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, bytes))
    }
}

/// Maps a non-success answer onto the three outcomes. Only the STATUS decides (409 is the broker's `backend_read_only`, 503 its
/// `secret_store_unavailable` or `overloaded`); the response body is never parsed for text and never echoed, so a hostile or buggy
/// answer cannot reach a log line or a user-facing message.
fn map_failure(status: reqwest::StatusCode) -> SecretWriteError {
    match status {
        reqwest::StatusCode::CONFLICT => SecretWriteError::ReadOnlyBackend,
        reqwest::StatusCode::SERVICE_UNAVAILABLE => {
            SecretWriteError::Unavailable("the secret store is unavailable".to_string())
        }
        _ => SecretWriteError::Refused(format!(
            "the broker refused the write ({})",
            status.as_u16()
        )),
    }
}

fn check_key(key: &str) -> Result<(), SecretWriteError> {
    if is_valid_secret_key(key) {
        Ok(())
    } else {
        Err(SecretWriteError::Refused("invalid secret key".to_string()))
    }
}

#[async_trait]
impl SecretWriter for BrokerSecretWriter {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: Zeroizing<String>,
        binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        check_key(key)?;
        let (status, body) = self
            .call(reqwest::Method::PUT, owner, key, Some(&value), binding)
            .await?;
        if !status.is_success() {
            return Err(map_failure(status));
        }
        let parsed: InternalSecretWriteResponse = serde_json::from_slice(&body).map_err(|_| {
            SecretWriteError::Unavailable(
                "the broker answered a malformed write response".to_string(),
            )
        })?;
        Ok(parsed.version)
    }

    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        check_key(key)?;
        // The broker answers 204 whether or not the secret existed, so a retry after a half-finished delete converges. A 404 here
        // would mean a wrong route, not "already gone": it is a refusal, never a success.
        let (status, _) = self
            .call(reqwest::Method::DELETE, owner, key, None, None)
            .await?;
        if status.is_success() {
            Ok(())
        } else {
            Err(map_failure(status))
        }
    }
}

#[cfg(any(test, feature = "test-fakes"))]
pub use fake::{FakeSecretWriter, RecordedWrite};

#[cfg(any(test, feature = "test-fakes"))]
mod fake {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::sync::Mutex;

    /// One `put`/`delete` the fake saw. Never carries a value: only its length and SHA-256.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RecordedWrite {
        pub op: &'static str,
        pub owner: Option<Uuid>,
        pub key: String,
        pub binding: Option<HostBinding>,
        pub value_len: Option<usize>,
        pub value_sha256: Option<String>,
        pub succeeded: bool,
    }

    #[derive(Default)]
    struct State {
        calls: Vec<RecordedWrite>,
        held: HashMap<(Option<Uuid>, String), Held>,
        failure: Option<SecretWriteError>,
    }

    struct Held {
        version: u64,
        binding: Option<HostBinding>,
        sha256: String,
    }

    /// In-memory `SecretWriter` for tests: records every call (without values), models the backend's held keys and versions, and can
    /// be told to fail every call (`set_failure`) or to behave as the read-only `file` backend (`read_only`).
    #[derive(Default)]
    pub struct FakeSecretWriter {
        state: Mutex<State>,
    }

    impl std::fmt::Debug for FakeSecretWriter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let s = self.state.lock().unwrap();
            f.debug_struct("FakeSecretWriter")
                .field("calls", &s.calls.len())
                .field("held", &s.held.len())
                .finish()
        }
    }

    impl FakeSecretWriter {
        pub fn new() -> Self {
            Self::default()
        }

        /// A writer whose every `put` AND `delete` answers `ReadOnlyBackend`, exactly as the broker's `file` backend does (409
        /// `backend_read_only`, even for a key that was never stored).
        pub fn read_only() -> Self {
            let w = Self::default();
            w.set_failure(Some(SecretWriteError::ReadOnlyBackend));
            w
        }

        pub fn fingerprint(value: &str) -> String {
            Sha256::digest(value.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect()
        }

        /// Makes every subsequent `put` and `delete` fail with `err` (`None` restores normal behaviour).
        pub fn set_failure(&self, err: Option<SecretWriteError>) {
            self.state.lock().unwrap().failure = err;
        }

        /// Pre-populates a held key as if an earlier `put` had stored it; records no call.
        pub fn seed(
            &self,
            owner: Option<Uuid>,
            key: &str,
            value: &str,
            binding: Option<HostBinding>,
        ) {
            self.state.lock().unwrap().held.insert(
                (owner, key.to_string()),
                Held {
                    version: 1,
                    binding,
                    sha256: Self::fingerprint(value),
                },
            );
        }

        pub fn contains(&self, owner: Option<Uuid>, key: &str) -> bool {
            self.state
                .lock()
                .unwrap()
                .held
                .contains_key(&(owner, key.to_string()))
        }

        pub fn held_count(&self) -> usize {
            self.state.lock().unwrap().held.len()
        }

        pub fn held_sha256(&self, owner: Option<Uuid>, key: &str) -> Option<String> {
            self.state
                .lock()
                .unwrap()
                .held
                .get(&(owner, key.to_string()))
                .map(|h| h.sha256.clone())
        }

        pub fn held_binding(&self, owner: Option<Uuid>, key: &str) -> Option<HostBinding> {
            self.state
                .lock()
                .unwrap()
                .held
                .get(&(owner, key.to_string()))
                .and_then(|h| h.binding.clone())
        }

        pub fn calls(&self) -> Vec<RecordedWrite> {
            self.state.lock().unwrap().calls.clone()
        }
    }

    #[async_trait]
    impl SecretWriter for FakeSecretWriter {
        async fn put(
            &self,
            owner: Option<Uuid>,
            key: &str,
            value: Zeroizing<String>,
            binding: Option<HostBinding>,
        ) -> Result<u64, SecretWriteError> {
            let mut s = self.state.lock().unwrap();
            let sha = Self::fingerprint(value.as_str());
            let failure = s.failure.clone();
            s.calls.push(RecordedWrite {
                op: "put",
                owner,
                key: key.to_string(),
                binding: binding.clone(),
                value_len: Some(value.len()),
                value_sha256: Some(sha.clone()),
                succeeded: failure.is_none(),
            });
            if let Some(e) = failure {
                return Err(e);
            }
            let version = s
                .held
                .get(&(owner, key.to_string()))
                .map(|h| h.version + 1)
                .unwrap_or(1);
            s.held.insert(
                (owner, key.to_string()),
                Held {
                    version,
                    binding,
                    sha256: sha,
                },
            );
            Ok(version)
        }

        async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
            let mut s = self.state.lock().unwrap();
            // Every injected failure (including `ReadOnlyBackend`, as the broker's file backend answers) fails every delete.
            let failure = s.failure.clone();
            s.calls.push(RecordedWrite {
                op: "delete",
                owner,
                key: key.to_string(),
                binding: None,
                value_len: None,
                value_sha256: None,
                succeeded: failure.is_none(),
            });
            if let Some(e) = failure {
                return Err(e);
            }
            s.held.remove(&(owner, key.to_string()));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_broker::token::{SecretAdminVerify, BROKER_INTERNAL_AUDIENCE, TYP_SECRET_ADMIN};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SENTINEL: &str = "sk-live-SENTINEL-4b1d";

    fn binding() -> HostBinding {
        HostBinding {
            host: "api.acme.test".to_string(),
            port: 443,
        }
    }

    /// Answers as the broker's internal listener would: 200 `{"version": 7}` only when the token verifies, is typed and audienced
    /// for the internal port, lives at most 30 s, and its `op` claim is the hash of exactly the body and method that arrived.
    fn verifying_broker(
        ring: &KeyRing,
        http_method: &'static str,
    ) -> impl Fn(&wiremock::Request) -> ResponseTemplate + Send + Sync + 'static {
        let verifier = ring.verifying_only();
        move |req: &wiremock::Request| {
            let refuse = |code: &str| {
                ResponseTemplate::new(403).set_body_json(serde_json::json!({ "code": code }))
            };
            let Some(token) = req
                .headers
                .get(INTERNAL_TOKEN_HEADER)
                .and_then(|v| v.to_str().ok())
            else {
                return refuse("no_token");
            };
            let Ok(claims) = verifier.verify_secret_admin(token) else {
                return refuse("bad_token");
            };
            let Ok(wire) = serde_json::from_slice::<InternalSecretWrite>(&req.body) else {
                return refuse("bad_body");
            };
            let expected = secret_admin_op_hash(
                http_method,
                wire.owner,
                &wire.key,
                wire.binding.as_ref(),
                wire.value.as_ref().map(|v| v.as_str()),
            );
            if req.method.as_str() == http_method
                && claims.typ == TYP_SECRET_ADMIN
                && claims.aud == BROKER_INTERNAL_AUDIENCE
                && claims.exp - claims.iat <= 30
                && claims.op == expected
            {
                if http_method == "DELETE" {
                    ResponseTemplate::new(204)
                } else {
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({ "version": 7 }))
                }
            } else {
                refuse("op_mismatch")
            }
        }
    }

    #[tokio::test]
    async fn put_sends_a_token_bound_to_exactly_this_write() {
        let server = MockServer::start().await;
        let ring = KeyRing::generate("k1");
        Mock::given(method("PUT"))
            .and(path("/internal/secrets"))
            .respond_with(verifying_broker(&ring, "PUT"))
            .expect(1)
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), ring).unwrap();
        let version = writer
            .put(
                Some(Uuid::new_v4()),
                "6f1c0e52-0000-4000-8000-000000000001",
                Zeroizing::new(SENTINEL.to_string()),
                Some(binding()),
            )
            .await
            .unwrap();
        assert_eq!(version, 7);
    }

    #[tokio::test]
    async fn a_shared_put_has_no_owner_and_no_binding() {
        let server = MockServer::start().await;
        let ring = KeyRing::generate("k1");
        Mock::given(method("PUT"))
            .and(path("/internal/secrets"))
            .respond_with(verifying_broker(&ring, "PUT"))
            .expect(1)
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), ring).unwrap();
        assert_eq!(
            writer
                .put(None, "acme-key", Zeroizing::new("v".to_string()), None)
                .await
                .unwrap(),
            7
        );
    }

    #[tokio::test]
    async fn delete_sends_a_delete_bound_token_and_a_404_is_not_success() {
        let server = MockServer::start().await;
        let ring = KeyRing::generate("k1");
        Mock::given(method("DELETE"))
            .and(path("/internal/secrets"))
            .respond_with(verifying_broker(&ring, "DELETE"))
            .expect(1)
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), ring.clone()).unwrap();
        writer.delete(None, "acme-key").await.unwrap();

        // The broker answers 204 for an absent secret; a 404 means a wrong route and must never read as "deleted".
        let wrong = MockServer::start().await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&wrong)
            .await;
        assert!(matches!(
            BrokerSecretWriter::new(&wrong.uri(), ring)
                .unwrap()
                .delete(Some(Uuid::new_v4()), "k")
                .await,
            Err(SecretWriteError::Refused(_))
        ));
    }

    #[tokio::test]
    async fn every_call_mints_a_fresh_single_use_token() {
        let server = MockServer::start().await;
        let ring = KeyRing::generate("k1");
        Mock::given(method("PUT"))
            .respond_with(verifying_broker(&ring, "PUT"))
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), ring.clone()).unwrap();
        for _ in 0..2 {
            writer
                .put(None, "k", Zeroizing::new("same-value".to_string()), None)
                .await
                .unwrap();
        }
        let verifier = ring.verifying_only();
        let jtis: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                let t = r
                    .headers
                    .get(INTERNAL_TOKEN_HEADER)
                    .unwrap()
                    .to_str()
                    .unwrap();
                verifier.verify_secret_admin(t).unwrap().jti
            })
            .collect();
        assert_eq!(jtis.len(), 2);
        assert_ne!(
            jtis[0], jtis[1],
            "an identical write still gets a new token"
        );
    }

    #[tokio::test]
    async fn status_mapping_table() {
        // (status, body, expected). 409 read-only; 503 either body unavailable; everything else refused with a fixed text.
        let cases: Vec<(u16, &str, &str)> = vec![
            (409, r#"{"error":"x","code":"backend_read_only"}"#, "ro"),
            (
                503,
                r#"{"error":"x","code":"secret_store_unavailable"}"#,
                "unavail",
            ),
            (503, "overloaded", "unavail"),
            (401, "unauthorized", "refused"),
            (403, "forbidden", "refused"),
            (400, "bad request", "refused"),
            (413, "", "refused"),
            (500, "internal error", "refused"),
        ];
        for (status, body, want) in cases {
            let server = MockServer::start().await;
            Mock::given(method("PUT"))
                .respond_with(ResponseTemplate::new(status).set_body_string(body))
                .mount(&server)
                .await;
            let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
            let got = writer
                .put(None, "k", Zeroizing::new("v".to_string()), None)
                .await
                .unwrap_err();
            let ok = match want {
                "ro" => got == SecretWriteError::ReadOnlyBackend,
                "unavail" => matches!(got, SecretWriteError::Unavailable(_)),
                _ => matches!(got, SecretWriteError::Refused(_)),
            };
            assert!(ok, "{status} {body}: {got:?}");
        }
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_and_is_a_refusal() {
        let target = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "version": 1 })),
            )
            .expect(0)
            .mount(&target)
            .await;
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("location", format!("{}/internal/secrets", target.uri())),
            )
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        assert!(matches!(
            writer
                .put(None, "k", Zeroizing::new("v".to_string()), None)
                .await,
            Err(SecretWriteError::Refused(_))
        ));
        assert!(matches!(
            writer.delete(None, "k").await,
            Err(SecretWriteError::Refused(_))
        ));
        assert!(
            target.received_requests().await.unwrap().is_empty(),
            "the redirect target (and the token/value sent to it) was never contacted"
        );
    }

    #[tokio::test]
    async fn an_oversized_broker_answer_is_unavailable_not_buffered() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b'a'; MAX_RESPONSE_BYTES + 1]),
            )
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        assert!(matches!(
            writer
                .put(None, "k", Zeroizing::new("v".to_string()), None)
                .await,
            Err(SecretWriteError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn a_malformed_success_body_is_not_a_success() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        assert!(matches!(
            writer
                .put(None, "k", Zeroizing::new("v".to_string()), None)
                .await,
            Err(SecretWriteError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn an_invalid_key_is_refused_before_any_request() {
        let server = MockServer::start().await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        for bad in ["", "-x", "a/b", "a..b", &"a".repeat(129)] {
            assert!(matches!(
                writer
                    .put(None, bad, Zeroizing::new("v".to_string()), None)
                    .await,
                Err(SecretWriteError::Refused(_))
            ));
            assert!(matches!(
                writer.delete(None, bad).await,
                Err(SecretWriteError::Refused(_))
            ));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_409_maps_to_read_only_backend() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(
                ResponseTemplate::new(409)
                    .set_body_json(serde_json::json!({ "code": "backend_read_only" })),
            )
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        let err = writer
            .put(None, "k", Zeroizing::new("v".to_string()), None)
            .await
            .unwrap_err();
        assert_eq!(err, SecretWriteError::ReadOnlyBackend);
    }

    #[tokio::test]
    async fn a_5xx_and_a_dead_broker_are_unavailable_never_a_success() {
        let server = MockServer::start().await;
        Mock::given(wiremock::matchers::any())
            .respond_with(
                ResponseTemplate::new(503)
                    .set_body_json(serde_json::json!({ "code": "secret_store_unavailable" })),
            )
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        assert!(matches!(
            writer
                .put(None, "k", Zeroizing::new("v".to_string()), None)
                .await,
            Err(SecretWriteError::Unavailable(_))
        ));
        assert!(matches!(
            writer.delete(None, "k").await,
            Err(SecretWriteError::Unavailable(_))
        ));

        let dead = BrokerSecretWriter::new("http://127.0.0.1:1", KeyRing::generate("k1")).unwrap();
        assert!(matches!(
            dead.put(None, "k", Zeroizing::new("v".to_string()), None)
                .await,
            Err(SecretWriteError::Unavailable(_))
        ));
    }

    #[tokio::test]
    async fn p9_a_refusal_never_echoes_the_broker_body_or_the_value() {
        let server = MockServer::start().await;
        // A hostile or buggy broker body that reflects the value back, with a hostile `code`.
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(400).set_body_string(format!(
                "{{\"code\":\"{SENTINEL}\",\"echo\":\"{SENTINEL}\"}}"
            )))
            .mount(&server)
            .await;
        let writer = BrokerSecretWriter::new(&server.uri(), KeyRing::generate("k1")).unwrap();
        let err = writer
            .put(None, "k", Zeroizing::new(SENTINEL.to_string()), None)
            .await
            .unwrap_err();
        assert!(matches!(err, SecretWriteError::Refused(_)));
        for rendered in [format!("{err}"), format!("{err:?}")] {
            assert!(
                !rendered.contains(SENTINEL),
                "an error rendering must never contain the value or the broker body: {rendered}"
            );
        }
    }

    #[test]
    fn the_base_url_must_be_an_origin() {
        let ring = KeyRing::generate("k1");
        assert!(BrokerSecretWriter::new("http://broker:8444", ring.clone()).is_ok());
        assert!(BrokerSecretWriter::new("http://broker:8444/", ring.clone()).is_ok());
        assert!(BrokerSecretWriter::new("http://broker:8444/internal", ring.clone()).is_err());
        assert!(BrokerSecretWriter::new("ftp://broker:8444", ring.clone()).is_err());
        assert!(BrokerSecretWriter::new("broker:8444", ring).is_err());
    }

    #[tokio::test]
    async fn the_fake_records_calls_without_values_and_models_versions() {
        let w = FakeSecretWriter::new();
        let owner = Some(Uuid::new_v4());
        assert_eq!(
            w.put(
                owner,
                "k",
                Zeroizing::new(SENTINEL.to_string()),
                Some(binding())
            )
            .await
            .unwrap(),
            1
        );
        assert_eq!(
            w.put(
                owner,
                "k",
                Zeroizing::new("second".to_string()),
                Some(binding())
            )
            .await
            .unwrap(),
            2
        );
        assert_eq!(
            w.held_sha256(owner, "k"),
            Some(FakeSecretWriter::fingerprint("second"))
        );
        let calls = w.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].value_len, Some(SENTINEL.len()));
        assert!(!format!("{w:?}").contains(SENTINEL));
        assert!(!format!("{calls:?}").contains(SENTINEL));
        w.delete(owner, "k").await.unwrap();
        assert!(!w.contains(owner, "k"));
        w.delete(owner, "k").await.expect("delete is idempotent");
    }

    #[tokio::test]
    async fn the_fake_failure_switch_fails_put_and_delete_and_restores() {
        let w = FakeSecretWriter::new();
        w.seed(None, "k", "v", None);
        w.set_failure(Some(SecretWriteError::Unavailable("down".into())));
        assert!(w.delete(None, "k").await.is_err());
        assert!(w
            .put(None, "k2", Zeroizing::new("v".into()), None)
            .await
            .is_err());
        assert!(w.contains(None, "k"), "a failed delete leaves the key");
        w.set_failure(None);
        w.delete(None, "k").await.unwrap();
        assert!(!w.contains(None, "k"));
        let ro = FakeSecretWriter::read_only();
        assert_eq!(
            ro.put(None, "k", Zeroizing::new("v".into()), None)
                .await
                .unwrap_err(),
            SecretWriteError::ReadOnlyBackend
        );
        assert_eq!(
            ro.delete(None, "absent").await.unwrap_err(),
            SecretWriteError::ReadOnlyBackend,
            "a read-only backend refuses deletes too, like the broker's file backend"
        );
    }
}
