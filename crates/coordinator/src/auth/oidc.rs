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

use jsonwebtoken::jwk::{Jwk, JwkSet};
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
/// speaking to several IdPs holds one `OidcVerifier` per issuer rather than
/// a `HashMap<issuer, JwkSet>` inside a single one -- nothing in this
/// milestone needs more than one issuer, and the map would be speculative.
pub struct OidcVerifier {
    issuer: String,
    audience: String,
    broker_jwks_url: String,
    http: reqwest::Client,
    jwks: RwLock<Option<JwkSet>>,
}

impl OidcVerifier {
    /// `broker_jwks_url` must already be the full broker-fronted URL for
    /// the operator's passthrough catalog entry -- `verify` GETs it
    /// directly, with no path appended.
    pub fn new(issuer: String, audience: String, broker_jwks_url: String) -> Self {
        Self {
            issuer,
            audience,
            broker_jwks_url,
            http: reqwest::Client::builder()
                .timeout(JWKS_FETCH_TIMEOUT)
                .build()
                .expect("reqwest client with only a timeout set cannot fail to build"),
            jwks: RwLock::new(None),
        }
    }

    /// Verifies `id_token`, fail-closed on every path: unknown `kid`, bad
    /// signature, expiry, wrong issuer, wrong audience. Every error below
    /// describes *why* verification failed -- never the token itself, which
    /// must never be logged.
    pub async fn verify(&self, id_token: &str) -> Result<OidcClaims, OidcVerifyError> {
        let header = jsonwebtoken::decode_header(id_token)
            .map_err(|e| OidcVerifyError::Invalid(format!("decoding token header: {e}")))?;
        let kid = header
            .kid
            .ok_or_else(|| OidcVerifyError::Invalid("token header carries no kid".to_string()))?;

        let jwk = self.key_for(&kid).await?;
        let decoding_key = DecodingKey::from_jwk(&jwk).map_err(|e| {
            OidcVerifyError::Unavailable(format!("building a decoding key for kid {kid}: {e}"))
        })?;

        let mut validation = Validation::new(Algorithm::RS256);
        validation.leeway = CLOCK_SKEW_LEEWAY_SECS;
        validation.set_issuer(&[self.issuer.as_str()]);
        validation.set_audience(&[self.audience.as_str()]);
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
                    jsonwebtoken::errors::ErrorKind::ExpiredSignature => {
                        OidcVerifyError::Expired(msg)
                    }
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

    /// Resolves `kid` to a JWK, refreshing the JWKS cache at most once per
    /// call and only when `kid` isn't already known in it -- never on a
    /// verification failure for a *known* kid (bad signature, expired,
    /// wrong issuer or audience all leave the cache untouched). Refreshing
    /// on every failure is exactly the drift a M2b capability shipped and
    /// review caught: it would let a caller holding a bad-but-known-kid
    /// token force a broker round trip on every single attempt.
    async fn key_for(&self, kid: &str) -> Result<Jwk, OidcVerifyError> {
        {
            let cached = self.jwks.read().await;
            if let Some(set) = cached.as_ref() {
                if let Some(jwk) = set.find(kid) {
                    return Ok(jwk.clone());
                }
            }
        }

        let fresh = self.fetch_jwks().await?;
        let found = fresh.find(kid).cloned();
        *self.jwks.write().await = Some(fresh);
        found.ok_or_else(|| OidcVerifyError::Invalid(format!("unknown signing key id: {kid}")))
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
