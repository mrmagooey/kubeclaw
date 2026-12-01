//! `VerifyingKeyRing`: the verify-only half of a key ring (moved from `kubeclaw-broker`'s `token` module).

use std::collections::BTreeMap;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};

use crate::claims::{
    IdentityClaims, IdentityTokenClaims, LIFECYCLE_PURPOSE, PROBE_PURPOSE, TASK_EVENT_PURPOSE,
    TYP_IDENTITY,
};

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

    /// The decoding key the token's `kid` header names: the lookup primitive every verifier shares. An undecodable header,
    /// a missing `kid` (`token has no kid header`), an unknown one (`unknown signing key id: {kid}`) or an unusable key
    /// (`verifying key for kid {kid} is invalid: {e}`) is `Err` before any signature is checked. The result is a
    /// `jsonwebtoken` 9 type, so this crate's `jsonwebtoken` major version is part of its API.
    pub fn decoding_key(&self, token: &str) -> anyhow::Result<DecodingKey> {
        let header = jsonwebtoken::decode_header(token)?;
        let kid = header
            .kid
            .ok_or_else(|| anyhow::anyhow!("token has no kid header"))?;
        let x = self
            .verifying_keys
            .get(&kid)
            .ok_or_else(|| anyhow::anyhow!("unknown signing key id: {kid}"))?;
        // Already stored base64url-encoded (no padding), exactly the form `DecodingKey::from_ed_components` wants for its
        // "x" parameter, so no decode/re-encode round trip is needed.
        DecodingKey::from_ed_components(x)
            .map_err(|e| anyhow::anyhow!("verifying key for kid {kid} is invalid: {e}"))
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
    ) -> anyhow::Result<IdentityClaims> {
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
            anyhow::bail!("token typ '{}' is not an identity token", claims.typ);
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
        })
    }

    /// `verify_identity` for an ordinary turn call: the token must carry no `purpose`.
    pub fn verify_call(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        let claims = self.verify_identity(token, expected_audience)?;
        match claims.purpose.as_deref() {
            None => Ok(claims),
            Some(p) => anyhow::bail!("token purpose '{p}' is not '(none)'"),
        }
    }

    /// `verify_identity` for a coordinator health probe: the `purpose` must be `PROBE_PURPOSE`.
    pub fn verify_probe(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        self.verify_purpose(token, expected_audience, PROBE_PURPOSE)
    }

    /// `verify_identity` for a principal-lifecycle delivery: the `purpose` must be `LIFECYCLE_PURPOSE`.
    pub fn verify_lifecycle(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        self.verify_purpose(token, expected_audience, LIFECYCLE_PURPOSE)
    }

    /// `verify_identity` for a task-completion delivery: the `purpose` must be `TASK_EVENT_PURPOSE`.
    pub fn verify_task_event(
        &self,
        token: &str,
        expected_audience: &str,
    ) -> anyhow::Result<IdentityClaims> {
        self.verify_purpose(token, expected_audience, TASK_EVENT_PURPOSE)
    }

    fn verify_purpose(
        &self,
        token: &str,
        expected_audience: &str,
        expected: &str,
    ) -> anyhow::Result<IdentityClaims> {
        let claims = self.verify_identity(token, expected_audience)?;
        match claims.purpose.as_deref() {
            Some(p) if p == expected => Ok(claims),
            Some(p) => anyhow::bail!("token purpose '{p}' is not '{expected}'"),
            None => anyhow::bail!("token has no purpose (expected '{expected}')"),
        }
    }
}

/// The token after `Bearer ` in an `Authorization` header value (exactly one scheme, case-sensitive), else `None`.
pub fn bearer_token(authorization_header_value: &str) -> Option<&str> {
    authorization_header_value.strip_prefix("Bearer ")
}
