//! `VerifyingKeyRing`: the verify-only half of a key ring (moved from `kubeclaw-broker`'s `token` module).

use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::errors::ErrorKind;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};

use crate::claims::{
    IdentityClaims, IdentityTokenClaims, LIFECYCLE_PURPOSE, PROBE_PURPOSE, TASK_EVENT_PURPOSE,
    TYP_IDENTITY,
};

/// Why a token did not verify. Every variant's `Display` is the text `verify_identity` has always produced, so log lines and
/// rejection messages are unchanged; match on the variant (not the text) to decide what to do. A caller that refreshes its
/// key set should do so on [`VerifyError::UnknownKid`] only: every other variant means the token itself is bad.
///
/// `#[non_exhaustive]`: later releases may add variants.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerifyError {
    /// The token's header or payload could not be decoded (not a JWT, bad JSON, a claim of the wrong type such as an
    /// array `aud`, a missing required claim other than `aud`). The text is the underlying decoder's.
    Malformed(String),
    /// The header has no `kid`.
    MissingKid,
    /// The header's `kid` names no key in the ring (the one case where a refreshed key set may help).
    UnknownKid(String),
    /// The ring's key for this `kid` is not a usable Ed25519 public key.
    InvalidKey {
        /// The `kid`.
        kid: String,
        /// The decoder's reason.
        reason: String,
    },
    /// The header's `alg` is not `EdDSA`.
    WrongAlgorithm(String),
    /// The signature does not verify under the key the `kid` names.
    Signature(String),
    /// The token has expired (no clock-skew leeway is granted).
    Expired(String),
    /// The `aud` claim is missing or is not this capability.
    WrongAudience(String),
    /// The `typ` claim is not `identity`; carries the token's `typ`.
    WrongType(String),
    /// The `purpose` claim is not the one the verifier requires.
    WrongPurpose {
        /// The purpose the verifier requires (`None` = an ordinary call, which must carry none).
        expected: Option<String>,
        /// The purpose the token carries.
        found: Option<String>,
    },
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VerifyError::Malformed(t)
            | VerifyError::WrongAlgorithm(t)
            | VerifyError::Signature(t)
            | VerifyError::Expired(t)
            | VerifyError::WrongAudience(t) => f.write_str(t),
            VerifyError::MissingKid => f.write_str("token has no kid header"),
            VerifyError::UnknownKid(kid) => write!(f, "unknown signing key id: {kid}"),
            VerifyError::InvalidKey { kid, reason } => {
                write!(f, "verifying key for kid {kid} is invalid: {reason}")
            }
            VerifyError::WrongType(typ) => write!(f, "token typ '{typ}' is not an identity token"),
            VerifyError::WrongPurpose {
                expected: None,
                found: Some(p),
            } => {
                write!(f, "token purpose '{p}' is not '(none)'")
            }
            VerifyError::WrongPurpose {
                expected: Some(e),
                found: Some(p),
            } => {
                write!(f, "token purpose '{p}' is not '{e}'")
            }
            VerifyError::WrongPurpose {
                expected: Some(e),
                found: None,
            } => {
                write!(f, "token has no purpose (expected '{e}')")
            }
            VerifyError::WrongPurpose {
                expected: None,
                found: None,
            } => f.write_str("token purpose matches"),
        }
    }
}

impl std::error::Error for VerifyError {}

impl From<jsonwebtoken::errors::Error> for VerifyError {
    fn from(e: jsonwebtoken::errors::Error) -> Self {
        let text = e.to_string();
        match e.kind() {
            ErrorKind::ExpiredSignature => VerifyError::Expired(text),
            ErrorKind::InvalidAudience => VerifyError::WrongAudience(text),
            ErrorKind::InvalidSignature => VerifyError::Signature(text),
            ErrorKind::InvalidAlgorithm | ErrorKind::MissingAlgorithm => {
                VerifyError::WrongAlgorithm(text)
            }
            _ => VerifyError::Malformed(text),
        }
    }
}

/// The reserved, non-call purposes an identity token can carry: what [`VerifyingKeyRing::verify_purpose`] and
/// `KeyClient::verify_purpose_with_refresh` require. (An ordinary tool call carries no purpose: `verify_call`.)
///
/// `#[non_exhaustive]`: later releases may add purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Purpose {
    /// The coordinator's health probe ([`PROBE_PURPOSE`]).
    Probe,
    /// A principal-lifecycle delivery ([`LIFECYCLE_PURPOSE`]).
    Lifecycle,
    /// A task-completion delivery ([`TASK_EVENT_PURPOSE`]).
    TaskEvent,
}

impl Purpose {
    /// The `purpose` claim value.
    pub fn as_str(self) -> &'static str {
        match self {
            Purpose::Probe => PROBE_PURPOSE,
            Purpose::Lifecycle => LIFECYCLE_PURPOSE,
            Purpose::TaskEvent => TASK_EVENT_PURPOSE,
        }
    }
}

/// The verify-only half of a `KeyRing`: every known public key, addressed by
/// `kid`, and nothing else — no `active_kid`, no `SigningKey`. This is what a
/// T2 capability actually receives (via `GET /keys`): enough to check "is
/// this really the broker speaking for this principal", never enough to mint
/// a token of its own. Serialises to the same `kid -> base64url public key`
/// shape `KeyRingFile` uses for its verifying half, so the two stay legible
/// side by side; unlike `KeyRingFile` there is no `signing_key_seed` field to
/// even accidentally leave empty — the type has no private-key-shaped slot at
/// all.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyingKeyRing {
    /// kid -> base64url (no padding) of the 32-byte Ed25519 public key.
    pub(crate) verifying_keys: BTreeMap<String, String>,
}

impl VerifyingKeyRing {
    /// The same keys as a standard JWK Set (RFC 7517 / RFC 8037): one `OKP`/`Ed25519` JWK per `kid`, in `kid`
    /// order, each `use: sig`, `alg: EdDSA`. `x` is the same base64url public key `/keys` publishes.
    pub fn to_jwks(&self) -> serde_json::Value {
        let keys: Vec<serde_json::Value> = self
            .verifying_keys
            .iter()
            .map(|(kid, x)| {
                serde_json::json!({
                    "kty": "OKP",
                    "crv": "Ed25519",
                    "kid": kid,
                    "x": x,
                    "use": "sig",
                    "alg": "EdDSA",
                })
            })
            .collect();
        serde_json::json!({ "keys": keys })
    }

    /// Builds a ring from raw Ed25519 public keys (`kid`, 32 key bytes), base64url-encoding them (no padding) exactly as
    /// `KeyRing::verifying_only` and the broker's `/keys` do.
    pub fn from_public_keys(keys: impl IntoIterator<Item = (String, [u8; 32])>) -> Self {
        VerifyingKeyRing {
            verifying_keys: keys
                .into_iter()
                .map(|(kid, bytes)| (kid, URL_SAFE_NO_PAD.encode(bytes)))
                .collect(),
        }
    }

    /// The decoding key the token's `kid` header names: the lookup primitive every verifier shares. An undecodable header
    /// ([`VerifyError::Malformed`]), a missing `kid` ([`VerifyError::MissingKid`], `token has no kid header`), an unknown one
    /// ([`VerifyError::UnknownKid`], `unknown signing key id: {kid}`) or an unusable key ([`VerifyError::InvalidKey`],
    /// `verifying key for kid {kid} is invalid: {e}`) is `Err` before any signature is checked. The result is a
    /// `jsonwebtoken` 9 type, so this crate's `jsonwebtoken` major version is part of its API.
    pub fn decoding_key(&self, token: &str) -> Result<DecodingKey, VerifyError> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header.kid.ok_or(VerifyError::MissingKid)?;
        let x = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| VerifyError::UnknownKid(kid.clone()))?;
        // Already stored base64url-encoded (no padding), exactly the form `DecodingKey::from_ed_components` wants for its
        // "x" parameter, so no decode/re-encode round trip is needed.
        DecodingKey::from_ed_components(x).map_err(|e| VerifyError::InvalidKey {
            kid,
            reason: e.to_string(),
        })
    }

    /// Whether the ring holds a key under `kid`.
    pub fn contains_kid(&self, kid: &str) -> bool {
        self.verifying_keys.contains_key(kid)
    }

    /// Whether the ring holds no key at all.
    pub fn is_empty(&self) -> bool {
        self.verifying_keys.is_empty()
    }

    /// Verifies an identity token, fully fail-closed: unknown `kid`, bad
    /// signature, expiry, `typ != TYP_IDENTITY`, or an `aud` that isn't
    /// `expected_audience` are all `Err`, never an `IdentityClaims` built
    /// from a token that failed any one of those checks. Mirrors
    /// `KeyRing::verify`'s structure and error style deliberately.
    pub fn verify_identity(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        let decoding_key = self.decoding_key(token)?;

        // Same reasoning as `KeyRing::verify`: no clock-skew leeway to grant.
        // `set_audience` turns on jsonwebtoken's own `aud` check (off by
        // default when no audience is configured) — this is the one check
        // in this function delegated to the library rather than done by
        // hand, since it's exactly the built-in "claims.aud must be a member
        // of this set" semantics we want.
        let mut validation = Validation::new(Algorithm::EdDSA);
        validation.leeway = 0;
        validation.set_audience(&[expected_audience]);

        let data = jsonwebtoken::decode::<IdentityTokenClaims>(token, &decoding_key, &validation)?;
        let claims = data.claims;

        if claims.typ != TYP_IDENTITY {
            return Err(VerifyError::WrongType(claims.typ));
        }

        Ok(IdentityClaims {
            principal: claims.sub,
            channel_instance: claims.channel_instance,
            conversation_ref: claims.conversation_ref,
            channel_verified: claims.channel_verified,
            channel_trust: claims.channel_trust,
            username: claims.username,
            email: claims.email,
            groups: claims.groups,
            conversation_kind: claims.conversation_kind,
            purpose: claims.purpose,
            exp: claims.exp,
        })
    }

    /// `verify_identity` for an ordinary turn call: the token must carry no `purpose`.
    pub fn verify_call(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        let claims = self.verify_identity(token, expected_audience)?;
        match claims.purpose {
            None => Ok(claims),
            Some(p) => Err(VerifyError::WrongPurpose {
                expected: None,
                found: Some(p),
            }),
        }
    }

    /// `verify_identity` for a coordinator health probe: the `purpose` must be `PROBE_PURPOSE`.
    pub fn verify_probe(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_purpose(token, expected_audience, Purpose::Probe)
    }

    /// `verify_identity` for a principal-lifecycle delivery: the `purpose` must be `LIFECYCLE_PURPOSE`.
    pub fn verify_lifecycle(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_purpose(token, expected_audience, Purpose::Lifecycle)
    }

    /// `verify_identity` for a task-completion delivery: the `purpose` must be `TASK_EVENT_PURPOSE`.
    pub fn verify_task_event(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> Result<IdentityClaims, VerifyError> {
        self.verify_purpose(token, expected_audience, Purpose::TaskEvent)
    }

    /// `verify_identity` requiring exactly `purpose` (what `verify_probe`, `verify_lifecycle` and `verify_task_event` call).
    pub fn verify_purpose(
        &self,
        token: &str,
        expected_audience: &str,
        purpose: Purpose,
    ) -> Result<IdentityClaims, VerifyError> {
        let expected = purpose.as_str();
        let claims = self.verify_identity(token, expected_audience)?;
        match claims.purpose.as_deref() {
            Some(p) if p == expected => Ok(claims),
            _ => Err(VerifyError::WrongPurpose {
                expected: Some(expected.to_string()),
                found: claims.purpose,
            }),
        }
    }
}

/// The token after `Bearer ` in an `Authorization` header value (exactly one scheme, case-sensitive), else `None`.
pub fn bearer_token(authorization_header_value: &str) -> Option<&str> {
    authorization_header_value.strip_prefix("Bearer ")
}
