//! OIDC ID-token verification (spec §2/§3). The coordinator is the only
//! party that verifies an ID token -- an adapter that verified and then
//! asserted an identity would put the coordinator back to trusting an
//! unverified claim, exactly the hole M2a's fail-closed guard exists to
//! block.
//!
//! The coordinator has no internet egress: `restricted-dns`'s Corefile has
//! no `forward` plugin at all (it resolves `cluster.local` only), and OIDC
//! gets no exception -- manifests cannot declare raw egress hosts (spec
//! §3.1/§3.2). So the JWKS fetch below goes **through the broker**, as a
//! `credential_ref: None` passthrough catalog entry
//! (`crates/broker/src/proxy.rs`'s passthrough branch forwards bytes with
//! no capability token required at all -- unlike `llm/anthropic.rs`'s
//! credentialled route, `verify` below mints nothing and sends no token).
//! `broker_jwks_url` is already the full broker-fronted URL for that entry,
//! the same "pre-scoped, append nothing" convention
//! `CoordinatorConfig::broker_anthropic_base_url` documents.

use std::time::Duration;

use jsonwebtoken::jwk::{
    AlgorithmParameters, EllipticCurve, Jwk, JwkSet, KeyAlgorithm, PublicKeyUse,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use tokio::sync::RwLock;

/// Ceiling on the JWKS fetch through the broker. A small synchronous GET of
/// a public key set, not a streaming completion -- 10s is generous over any
/// real IdP's response time while still bounding a login path against a
/// broker or upstream that accepts the connection and then stalls. See
/// `llm/anthropic.rs`'s `REQUEST_TIMEOUT` doc comment for the incident
/// (four minutes of total scheduler silence) this discipline exists to
/// prevent: `reqwest` applies no timeout by default, so without one here an
/// unresponsive JWKS endpoint would hang whatever login/turn path called
/// `verify` forever.
const JWKS_FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Minimum spacing between JWKS refetches forced by kidless tokens. A kidless
/// token resolves against the cached sole key; after an IdP key rotation that
/// key is stale, so a signature failure triggers one refetch-and-retry, but
/// never more often than this (an unauthenticated caller must not be able to
/// force a broker round trip per request).
const KEYLESS_REFETCH_MIN_INTERVAL: Duration = Duration::from_secs(30);

/// Clock-skew leeway applied to `exp` comparisons: 60 seconds, enough to
/// absorb ordinary NTP drift between the coordinator and an external IdP's
/// clock without meaningfully widening the window an expired token stays
/// usable. This is `jsonwebtoken::Validation`'s own default value, set
/// explicitly here so it is a documented decision rather than an inherited
/// default that could silently change under a dependency bump.
const CLOCK_SKEW_LEEWAY_SECS: u64 = 60;

/// Why `OidcVerifier::verify` refused (issue #25). The class decides the wire code the
/// adapter sees; the text is operator-log detail only and never contains the token.
#[derive(Debug)]
pub enum OidcVerifyError {
    /// The token was well formed and signed correctly but `exp` has passed.
    Expired(String),
    /// The token itself is bad: malformed, no/unknown `kid`, bad signature, wrong
    /// `iss`/`aud`, missing required claims.
    Invalid(String),
    /// Verification could not be attempted or finished: the JWKS fetch failed or timed out,
    /// or the key set held an unusable key. Not the token holder's fault.
    Unavailable(String),
}

impl std::fmt::Display for OidcVerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired(m) | Self::Invalid(m) | Self::Unavailable(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for OidcVerifyError {}

/// A verified OIDC ID token's claims, in this system's own vocabulary.
/// Field names deliberately match
/// `kubeclaw_store::identity::VerifiedOidcIdentity` (`issuer`, `subject`,
/// `email`) so a caller can feed one straight into
/// `resolve_or_provision_oidc` without renaming anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcClaims {
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    pub groups: Vec<String>,
}

/// The wire shape of an ID token's claims, used only to pull values out
/// *after* `jsonwebtoken::decode` has already validated `exp`/`iss`/`aud`
/// against the raw claim JSON (see `Validation`, which does that check
/// independently of this struct's fields).
#[derive(Debug, Deserialize)]
struct IdTokenClaims {
    iss: String,
    sub: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    groups: Vec<String>,
}

/// Verifies OIDC ID tokens for one issuer/audience pair.
///
/// The JWKS cache is per-verifier, which is per-issuer: a deployment
/// speaking to several IdPs holds one `OidcVerifier` per
/// (issuer, audience, jwks_url), see `shared_verifier`. The admin surface and
/// each channel-instance override get their own verifier, so a token
/// minted for one audience is never accepted by another.
pub struct OidcVerifier {
    issuer: String,
    audience: String,
    broker_jwks_url: String,
    http: reqwest::Client,
    jwks: RwLock<Option<JwkSet>>,
    /// When a kidless token last forced a JWKS refetch (see `verify`).
    last_keyless_refetch: std::sync::Mutex<Option<std::time::Instant>>,
}

/// Per-instance verifiers, cached by (issuer, audience, jwks_url) so instances
/// that share an IdP share one JWKS cache.
static SHARED_VERIFIERS: std::sync::OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<(String, String, String), std::sync::Arc<OidcVerifier>>,
    >,
> = std::sync::OnceLock::new();

/// The cached verifier for this (issuer, audience, jwks_url), built on first use.
pub fn shared_verifier(
    issuer: &str,
    audience: &str,
    jwks_url: &str,
) -> std::sync::Arc<OidcVerifier> {
    let mut map = SHARED_VERIFIERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    map.entry((issuer.into(), audience.into(), jwks_url.into()))
        .or_insert_with(|| {
            std::sync::Arc::new(OidcVerifier::new_without_redirects(
                issuer.into(),
                audience.into(),
                jwks_url.into(),
            ))
        })
        .clone()
}

impl OidcVerifier {
    /// `broker_jwks_url` must already be the full broker-fronted URL for
    /// the operator's passthrough catalog entry -- `verify` GETs it
    /// directly, with no path appended.
    pub fn new(issuer: String, audience: String, broker_jwks_url: String) -> Self {
        Self::with_redirects(issuer, audience, broker_jwks_url, true)
    }

    /// Like `new`, but the JWKS fetch never follows a redirect. Per-instance
    /// overrides use this: their `jwks_url` is operator-supplied and fetched
    /// by the coordinator itself, so a redirect must not steer it elsewhere.
    pub fn new_without_redirects(
        issuer: String,
        audience: String,
        broker_jwks_url: String,
    ) -> Self {
        Self::with_redirects(issuer, audience, broker_jwks_url, false)
    }

    fn with_redirects(
        issuer: String,
        audience: String,
        broker_jwks_url: String,
        follow_redirects: bool,
    ) -> Self {
        let mut http = reqwest::Client::builder().timeout(JWKS_FETCH_TIMEOUT);
        if !follow_redirects {
            http = http.redirect(reqwest::redirect::Policy::none());
        }
        Self {
            issuer,
            audience,
            broker_jwks_url,
            http: http.build().expect(
                "reqwest client with only a timeout and redirect policy cannot fail to build",
            ),
            jwks: RwLock::new(None),
            last_keyless_refetch: std::sync::Mutex::new(None),
        }
    }

    /// Verifies `id_token`, fail-closed on every path: unknown `kid`, bad
    /// signature, expiry, wrong issuer, wrong audience, an algorithm the
    /// key does not sanction. Every error below describes *why*
    /// verification failed -- never the token itself, which must never be
    /// logged.
    pub async fn verify(&self, id_token: &str) -> Result<OidcClaims, OidcVerifyError> {
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|e| OidcVerifyError::Invalid(format!("decoding token header: {e}")))?;
        let kid = header.kid.as_deref();
        let (jwk, from_cache) = self.key_for(kid).await?;
        match validate_token(id_token, &jwk, &self.issuer, &self.audience) {
            // The JWKS has no TTL, and a kidless token cannot signal "unknown
            // key" the way an unknown kid does, so after an IdP key rotation
            // it would fail against the stale cached sole key forever. Refetch
            // once (rate-limited) and retry once.
            Err(first)
                if kid.is_none() && from_cache && !matches!(first, OidcVerifyError::Expired(_)) =>
            {
                match self.refetch_for_keyless().await {
                    Some(fresh) => validate_token(id_token, &fresh, &self.issuer, &self.audience),
                    None => Err(first),
                }
            }
            other => other,
        }
    }

    /// Refetches the JWKS for a kidless token, at most once per
    /// `KEYLESS_REFETCH_MIN_INTERVAL`; `None` when throttled or when the
    /// fresh set still has no unambiguous signing key.
    async fn refetch_for_keyless(&self) -> Option<Jwk> {
        {
            let mut last = self.last_keyless_refetch.lock().unwrap();
            if last.is_some_and(|t| t.elapsed() < KEYLESS_REFETCH_MIN_INTERVAL) {
                return None;
            }
            *last = Some(std::time::Instant::now());
        }
        let fresh = self.fetch_jwks().await.ok()?;
        let found = select_jwk(&fresh, None).cloned().ok();
        *self.jwks.write().await = Some(fresh);
        found
    }

    /// Resolves the token's `kid` (or, absent one, the JWKS's sole signing
    /// key) to a JWK, refreshing the JWKS cache at most once per call and
    /// only when the cached set cannot answer -- never on a verification
    /// failure for a *known* kid (bad signature, expired, wrong issuer or
    /// audience all leave the cache untouched). Refreshing on every failure
    /// is exactly the drift a M2b capability shipped and review caught: it
    /// would let a caller holding a bad-but-known-kid token force a broker
    /// round trip on every single attempt.
    async fn key_for(&self, kid: Option<&str>) -> Result<(Jwk, bool), OidcVerifyError> {
        {
            let cached = self.jwks.read().await;
            if let Some(set) = cached.as_ref() {
                if let Ok(jwk) = select_jwk(set, kid) {
                    return Ok((jwk.clone(), true));
                }
            }
        }

        let fresh = self.fetch_jwks().await?;
        let found = select_jwk(&fresh, kid).cloned();
        *self.jwks.write().await = Some(fresh);
        found.map(|j| (j, false))
    }

    async fn fetch_jwks(&self) -> Result<JwkSet, OidcVerifyError> {
        self.http
            .get(&self.broker_jwks_url)
            .send()
            .await
            .map_err(|e| {
                OidcVerifyError::Unavailable(format!("fetching JWKS through the broker: {e}"))
            })?
            .error_for_status()
            .map_err(|e| {
                OidcVerifyError::Unavailable(format!("broker rejected the JWKS fetch: {e}"))
            })?
            .json::<JwkSet>()
            .await
            .map_err(|e| OidcVerifyError::Unavailable(format!("parsing JWKS response: {e}")))
    }
}

fn is_encryption_key(k: &Jwk) -> bool {
    matches!(k.common.public_key_use, Some(PublicKeyUse::Encryption))
}

/// Picks the verification key: the one whose `kid` matches, or -- for a
/// token with no `kid` -- the JWKS's only signing key. A keyless token
/// against a multi-key set is refused rather than tried key by key: which
/// key signed it would be a guess.
fn select_jwk<'a>(set: &'a JwkSet, kid: Option<&str>) -> Result<&'a Jwk, OidcVerifyError> {
    match kid {
        Some(kid) => set
            .find(kid)
            .filter(|k| !is_encryption_key(k))
            // The kid is attacker-supplied: not echoed into the error.
            .ok_or_else(|| OidcVerifyError::Invalid("unknown signing key id".to_string())),
        None => {
            let mut signing = set.keys.iter().filter(|k| !is_encryption_key(k));
            match (signing.next(), signing.next()) {
                (Some(only), None) => Ok(only),
                (None, _) => Err(OidcVerifyError::Unavailable(
                    "token header carries no kid and the JWKS holds no signing key".to_string(),
                )),
                _ => Err(OidcVerifyError::Invalid(
                    "token header carries no kid and the JWKS holds more than one signing key"
                        .to_string(),
                )),
            }
        }
    }
}

/// The algorithm a JWK sanctions: its own `alg` when present, else derived
/// from `kty`/`crv`. Only RS256, PS256 and ES256 are ever returned -- the
/// allow-list is closed, so a symmetric (`oct`) or `none`-style key cannot
/// become an accepted algorithm. This, never the token header, decides how a
/// token is verified (the header is attacker-controlled: trusting it is the
/// classic alg-confusion hole).
fn jwk_algorithm(jwk: &Jwk) -> Result<Algorithm, OidcVerifyError> {
    let derived = match &jwk.algorithm {
        AlgorithmParameters::RSA(_) => Algorithm::RS256,
        AlgorithmParameters::EllipticCurve(ec) if ec.curve == EllipticCurve::P256 => {
            Algorithm::ES256
        }
        _ => {
            return Err(OidcVerifyError::Unavailable(
                "signing key type is not supported (RSA or P-256 EC only)".to_string(),
            ))
        }
    };
    let Some(declared) = jwk.common.key_algorithm else {
        return Ok(derived);
    };
    let declared = match declared {
        KeyAlgorithm::RS256 => Algorithm::RS256,
        KeyAlgorithm::PS256 => Algorithm::PS256,
        KeyAlgorithm::ES256 => Algorithm::ES256,
        other => {
            return Err(OidcVerifyError::Unavailable(format!(
                "signing key algorithm {other} is not supported"
            )))
        }
    };
    // A declared alg must fit the key material (PS256 on an EC key is nonsense).
    let fits = match declared {
        Algorithm::ES256 => derived == Algorithm::ES256,
        _ => derived == Algorithm::RS256,
    };
    if fits {
        Ok(declared)
    } else {
        Err(OidcVerifyError::Unavailable(format!(
            "signing key algorithm {declared:?} does not match its key type"
        )))
    }
}

/// Verifies `id_token` against one already-selected key.
fn validate_token(
    id_token: &str,
    jwk: &Jwk,
    issuer: &str,
    audience: &str,
) -> Result<OidcClaims, OidcVerifyError> {
    let header = jsonwebtoken::decode_header(id_token)
        .map_err(|e| OidcVerifyError::Invalid(format!("decoding token header: {e}")))?;
    let key_alg = jwk_algorithm(jwk)?;
    if header.alg != key_alg {
        return Err(OidcVerifyError::Invalid(format!(
            "token header algorithm {:?} does not match the signing key's {key_alg:?}",
            header.alg
        )));
    }
    let decoding_key = DecodingKey::from_jwk(jwk)
        .map_err(|e| OidcVerifyError::Unavailable(format!("building a decoding key: {e}")))?;

    let mut validation = Validation::new(key_alg);
    validation.leeway = CLOCK_SKEW_LEEWAY_SECS;
    validation.set_issuer(&[issuer]);
    validation.set_audience(&[audience]);
    // `Validation`'s built-in iss/aud checks only run when the *token*
    // happens to carry that claim at all -- a token that omits `aud` or
    // `iss` entirely would otherwise sail through unchecked. Requiring
    // them here closes that gap; `sub` is required because `OidcClaims`
    // cannot exist without a subject.
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);

    let data = jsonwebtoken::decode::<IdTokenClaims>(id_token, &decoding_key, &validation)
        .map_err(|e| {
            let msg = format!("token verification failed: {e}");
            match e.kind() {
                jsonwebtoken::errors::ErrorKind::ExpiredSignature => OidcVerifyError::Expired(msg),
                _ => OidcVerifyError::Invalid(msg),
            }
        })?;

    Ok(OidcClaims {
        issuer: data.claims.iss,
        subject: data.claims.sub,
        email: data.claims.email,
        groups: data.claims.groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    use jsonwebtoken::{EncodingKey, Header};
    use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
    use rsa::traits::PublicKeyParts;
    use rsa::RsaPrivateKey;

    #[test]
    fn shared_verifier_is_cached_per_issuer_audience_and_jwks_url() {
        let a = shared_verifier("https://i", "aud-1", "http://j/unit-cache");
        let b = shared_verifier("https://i", "aud-1", "http://j/unit-cache");
        assert!(
            std::sync::Arc::ptr_eq(&a, &b),
            "same triple shares one verifier"
        );
        let c = shared_verifier("https://i", "aud-2", "http://j/unit-cache");
        assert!(
            !std::sync::Arc::ptr_eq(&a, &c),
            "a different audience is a different verifier"
        );
        let d = shared_verifier("https://i", "aud-1", "http://j/unit-cache-2");
        assert!(
            !std::sync::Arc::ptr_eq(&a, &d),
            "a different jwks_url is a different verifier"
        );
    }

    const ISS: &str = "https://idp.example.com";
    const AUD: &str = "kubeclaw-web";

    // P-256 test keys (openssl-generated, test-only) and their JWK coordinates.
    const EC1_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg3bWbcm9HS57dI3n5\nOShm3S9ZDTrDjaOygFjVu+I8P5ShRANCAAQOvPnSKmFmU5SDFrD1SP74bNCtwx7p\noZ/riY5N7sFUIgWfPUuf6rRr1sfcBg9CGQmwVPJ+RZjU4vdUw1SvlZzp\n-----END PRIVATE KEY-----\n";
    const EC1_X: &str = "Drz50iphZlOUgxaw9Uj--GzQrcMe6aGf64mOTe7BVCI";
    const EC1_Y: &str = "BZ89S5_qtGvWx9wGD0IZCbBU8n5FmNTi91TDVK-VnOk";

    fn rsa_key() -> RsaPrivateKey {
        RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap()
    }

    fn rsa_jwk(private: &RsaPrivateKey, kid: Option<&str>, alg: Option<&str>) -> Jwk {
        let public = private.to_public_key();
        let mut v = serde_json::json!({
            "kty": "RSA",
            "n": B64.encode(public.n().to_bytes_be()),
            "e": B64.encode(public.e().to_bytes_be()),
        });
        if let Some(k) = kid {
            v["kid"] = k.into();
        }
        if let Some(a) = alg {
            v["alg"] = a.into();
        }
        serde_json::from_value(v).unwrap()
    }

    fn ec_jwk(kid: Option<&str>, alg: Option<&str>) -> Jwk {
        let mut v = serde_json::json!({"kty":"EC","crv":"P-256","x":EC1_X,"y":EC1_Y});
        if let Some(k) = kid {
            v["kid"] = k.into();
        }
        if let Some(a) = alg {
            v["alg"] = a.into();
        }
        serde_json::from_value(v).unwrap()
    }

    fn claims() -> serde_json::Value {
        let exp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 3600;
        serde_json::json!({"iss": ISS, "sub": "u1", "aud": AUD, "exp": exp})
    }

    fn rsa_token(private: &RsaPrivateKey, alg: Algorithm) -> String {
        let pem = private.to_pkcs1_pem(LineEnding::LF).unwrap();
        let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        jsonwebtoken::encode(&Header::new(alg), &claims(), &key).unwrap()
    }

    fn ec_token() -> String {
        let key = EncodingKey::from_ec_pem(EC1_PEM.as_bytes()).unwrap();
        jsonwebtoken::encode(&Header::new(Algorithm::ES256), &claims(), &key).unwrap()
    }

    /// Builds a token whose header carries an arbitrary `alg` string.
    fn forged(alg: &str, signature: &[u8]) -> String {
        let header = B64.encode(format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#));
        let payload = B64.encode(serde_json::to_vec(&claims()).unwrap());
        format!("{header}.{payload}.{}", B64.encode(signature))
    }

    fn check(token: &str, jwk: &Jwk) -> Result<OidcClaims, OidcVerifyError> {
        validate_token(token, jwk, ISS, AUD)
    }

    #[test]
    fn es256_token_verifies() {
        let c = check(&ec_token(), &ec_jwk(Some("k"), Some("ES256"))).unwrap();
        assert_eq!(c.subject, "u1");
    }

    #[test]
    fn es256_token_verifies_against_a_jwk_without_alg() {
        // alg derived from kty/crv.
        assert!(check(&ec_token(), &ec_jwk(Some("k"), None)).is_ok());
    }

    #[test]
    fn ps256_token_verifies() {
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("PS256"));
        assert!(check(&rsa_token(&k, Algorithm::PS256), &jwk).is_ok());
    }

    #[test]
    fn rs256_token_still_verifies() {
        let k = rsa_key();
        assert!(check(
            &rsa_token(&k, Algorithm::RS256),
            &rsa_jwk(&k, Some("k"), Some("RS256"))
        )
        .is_ok());
        assert!(check(
            &rsa_token(&k, Algorithm::RS256),
            &rsa_jwk(&k, Some("k"), None)
        )
        .is_ok());
    }

    #[test]
    fn hs256_header_against_an_rsa_jwk_is_refused() {
        // Classic alg confusion: HMAC "signed" with the public modulus bytes.
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("RS256"));
        let n = k.to_public_key().n().to_bytes_be();
        let signing_input = {
            let t = forged("HS256", b"");
            t[..t.rfind('.').unwrap()].to_string()
        };
        let mac = {
            use hmac::{Hmac, Mac};
            let mut m = Hmac::<sha2::Sha256>::new_from_slice(&n).unwrap();
            m.update(signing_input.as_bytes());
            m.finalize().into_bytes()
        };
        let token = forged("HS256", &mac);
        let err = check(&token, &jwk).unwrap_err().to_string();
        assert!(err.contains("does not match"), "{err}");
        // Positive control: the genuine RS256 token verifies with the same key.
        assert!(check(&rsa_token(&k, Algorithm::RS256), &jwk).is_ok());
    }

    #[test]
    fn alg_none_is_refused() {
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("RS256"));
        assert!(check(&forged("none", b""), &jwk).is_err());
        assert!(check(&forged("none", b""), &ec_jwk(Some("k"), None)).is_err());
    }

    #[test]
    fn es256_header_against_an_rsa_key_is_refused() {
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("RS256"));
        let typed = check(&ec_token(), &jwk).unwrap_err();
        assert!(matches!(typed, OidcVerifyError::Invalid(_)), "{typed:?}");
        let err = typed.to_string();
        assert!(err.contains("does not match"), "{err}");
    }

    #[test]
    fn rs256_header_against_a_ps256_key_is_refused() {
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("PS256"));
        assert!(check(&rsa_token(&k, Algorithm::RS256), &jwk).is_err());
    }

    #[test]
    fn unsupported_or_mismatched_jwk_algs_are_refused() {
        let k = rsa_key();
        assert!(jwk_algorithm(&rsa_jwk(&k, None, Some("RS512"))).is_err());
        assert!(jwk_algorithm(&rsa_jwk(&k, None, Some("HS256"))).is_err());
        assert!(jwk_algorithm(&rsa_jwk(&k, None, Some("ES256"))).is_err());
        assert!(jwk_algorithm(&ec_jwk(None, Some("PS256"))).is_err());
        let oct: Jwk =
            serde_json::from_value(serde_json::json!({"kty":"oct","k":"c2VjcmV0"})).unwrap();
        assert!(jwk_algorithm(&oct).is_err());
        // An unusable signing key is the operator's/IdP's fault, not the token's.
        assert!(matches!(
            jwk_algorithm(&oct),
            Err(OidcVerifyError::Unavailable(_))
        ));
    }

    #[test]
    fn expired_token_is_typed_expired() {
        let k = rsa_key();
        let jwk = rsa_jwk(&k, Some("k"), Some("RS256"));
        let pem = k.to_pkcs1_pem(LineEnding::LF).unwrap();
        let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
        let mut c = claims();
        c["exp"] = serde_json::json!(1_000_000_000u64);
        let token = jsonwebtoken::encode(&Header::new(Algorithm::RS256), &c, &key).unwrap();
        assert!(matches!(
            check(&token, &jwk),
            Err(OidcVerifyError::Expired(_))
        ));
    }

    #[test]
    fn no_kid_with_one_key_selects_it() {
        let set = JwkSet {
            keys: vec![ec_jwk(Some("only"), None)],
        };
        assert!(select_jwk(&set, None).is_ok());
    }

    #[test]
    fn no_kid_with_two_keys_is_refused() {
        let set = JwkSet {
            keys: vec![ec_jwk(Some("a"), None), ec_jwk(Some("b"), None)],
        };
        let err = select_jwk(&set, None).unwrap_err().to_string();
        assert!(err.contains("more than one"), "{err}");
        // Positive control: with a kid the same set resolves.
        assert!(select_jwk(&set, Some("b")).is_ok());
    }

    #[test]
    fn kid_naming_an_encryption_key_is_not_a_signing_key() {
        let enc: Jwk = serde_json::from_value(serde_json::json!({
            "kty":"EC","crv":"P-256","x":EC1_X,"y":EC1_Y,"use":"enc","kid":"e"
        }))
        .unwrap();
        let set = JwkSet { keys: vec![enc] };
        let typed = select_jwk(&set, Some("e")).unwrap_err();
        assert!(matches!(typed, OidcVerifyError::Invalid(_)), "{typed:?}");
        let err = typed.to_string();
        assert_eq!(err, "unknown signing key id", "kid must not be echoed");
    }

    #[test]
    fn p384_ec_key_is_rejected() {
        let jwk: Jwk = serde_json::from_value(serde_json::json!({
            "kty":"EC","crv":"P-384","alg":"ES256",
            "x":"iA7lWQRwLXYjK4Y3Y8C8nQF2kqz3q0kU8o4c5dQ1b0gk2vK3y1k8q1Zs9vJp2m0d",
            "y":"iA7lWQRwLXYjK4Y3Y8C8nQF2kqz3q0kU8o4c5dQ1b0gk2vK3y1k8q1Zs9vJp2m0d"
        }))
        .unwrap();
        assert!(jwk_algorithm(&jwk).is_err());
        let no_alg: Jwk = serde_json::from_value(serde_json::json!({
            "kty":"EC","crv":"P-384","x":"AA","y":"AA"
        }))
        .unwrap();
        assert!(jwk_algorithm(&no_alg).is_err());
    }

    #[test]
    fn no_kid_ignores_encryption_keys_when_counting() {
        let enc: Jwk = serde_json::from_value(serde_json::json!({
            "kty":"EC","crv":"P-256","x":EC1_X,"y":EC1_Y,"use":"enc","kid":"e"
        }))
        .unwrap();
        let set = JwkSet {
            keys: vec![ec_jwk(Some("sig"), None), enc],
        };
        assert!(select_jwk(&set, None).is_ok());
    }
}
