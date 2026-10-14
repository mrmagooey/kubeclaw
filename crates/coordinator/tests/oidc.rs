//! OIDC ID-token verification (Task 3, spec §2/§3): fail-closed on every
//! rejection reason, each paired with a positive control proving the same
//! verifier accepts a good token -- per this milestone's testing rule (spec
//! §6), an "X did not happen" assertion with no positive control has
//! historically passed while verifying nothing.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_coordinator::{OidcClaims, OidcVerifier, OidcVerifyError};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde::Serialize;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ISSUER: &str = "https://idp.example.com";
const AUDIENCE: &str = "kubeclaw-web";
const JWKS_PATH: &str = "/oidc-jwks/jwks.json";

fn rsa_keypair() -> (RsaPrivateKey, RsaPublicKey) {
    let mut rng = rand::thread_rng();
    let private = RsaPrivateKey::new(&mut rng, 2048).expect("generate a test RSA key");
    let public = private.to_public_key();
    (private, public)
}

fn jwk_json(kid: &str, public: &RsaPublicKey) -> serde_json::Value {
    serde_json::json!({
        "kty": "RSA",
        "use": "sig",
        "alg": "RS256",
        "kid": kid,
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    })
}

#[derive(Serialize)]
struct TestClaims {
    iss: String,
    sub: String,
    aud: String,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A token that verifies cleanly against `ISSUER`/`AUDIENCE`, unless
/// overridden by the caller.
fn good_claims() -> TestClaims {
    TestClaims {
        iss: ISSUER.to_string(),
        sub: "user-42".to_string(),
        aud: AUDIENCE.to_string(),
        exp: now() + 3600,
        email: Some("alice@example.com".to_string()),
        groups: vec!["engineering".to_string()],
    }
}

fn sign(private: &RsaPrivateKey, kid: &str, claims: &TestClaims) -> String {
    let pem = private
        .to_pkcs1_pem(LineEnding::LF)
        .expect("encode test RSA private key as PKCS1 PEM");
    let encoding_key =
        EncodingKey::from_rsa_pem(pem.as_bytes()).expect("build an RS256 encoding key");
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, claims, &encoding_key).expect("sign test token")
}

/// Signs arbitrary claim JSON, so a test can omit a claim entirely.
///
/// `TestClaims` cannot express absence: `iss`/`sub`/`aud`/`exp` are plain
/// fields and are always serialised. That is exactly why the absent-claim
/// case went untested — the harness structurally could not produce it.
fn sign_json(private: &RsaPrivateKey, kid: &str, claims: &serde_json::Value) -> String {
    let pem = private
        .to_pkcs1_pem(LineEnding::LF)
        .expect("encode test RSA private key as PKCS1 PEM");
    let encoding_key =
        EncodingKey::from_rsa_pem(pem.as_bytes()).expect("build an RS256 encoding key");
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, claims, &encoding_key).expect("sign test token")
}

/// Starts a wiremock server serving `keys` as a JWKS at `JWKS_PATH`, and
/// returns an `OidcVerifier` wired to fetch from it -- standing in for "the
/// broker's passthrough route", which `OidcVerifier` cannot distinguish
/// from any other HTTP server it is pointed at.
async fn verifier_with_jwks(keys: Vec<serde_json::Value>) -> (MockServer, OidcVerifier) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(JWKS_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "keys": keys })))
        .mount(&server)
        .await;
    let verifier = OidcVerifier::new(
        ISSUER.to_string(),
        AUDIENCE.to_string(),
        format!("{}{}", server.uri(), JWKS_PATH),
    );
    (server, verifier)
}

#[tokio::test]
async fn a_valid_token_verifies_and_yields_its_claims() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let token = sign(&private, "kid-a", &good_claims());
    let claims = verifier
        .verify(&token)
        .await
        .expect("a validly signed, unexpired, correctly-issued token must verify");

    assert_eq!(
        claims,
        OidcClaims {
            issuer: ISSUER.to_string(),
            subject: "user-42".to_string(),
            email: Some("alice@example.com".to_string()),
            groups: vec!["engineering".to_string()],
        }
    );
}

#[tokio::test]
async fn a_token_signed_by_an_unknown_kid_is_rejected() {
    let (good_private, good_public) = rsa_keypair();
    let (other_private, _other_public) = rsa_keypair();
    // The JWKS only ever publishes "kid-a" -- "kid-b" is signed by a real
    // RSA key, just one the JWKS never advertises.
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &good_public)]).await;

    let unknown = sign(&other_private, "kid-b", &good_claims());
    let err = verifier
        .verify(&unknown)
        .await
        .expect_err("a kid absent from the JWKS must be rejected");
    assert!(
        matches!(err, OidcVerifyError::Invalid(_)),
        "an unknown kid after a successful refetch is the token's fault: {err:?}"
    );

    // Positive control: the same verifier, same JWKS, accepts a token
    // signed with the kid it DOES publish.
    let good = sign(&good_private, "kid-a", &good_claims());
    assert!(
        verifier.verify(&good).await.is_ok(),
        "control: a token signed with a published kid must verify"
    );
}

#[tokio::test]
async fn a_tampered_signature_is_rejected() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let token = sign(&private, "kid-a", &good_claims());
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "a JWT is header.payload.signature");
    let mut claims_json: serde_json::Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    // Escalate: swap in a different subject after signing. The signature
    // was computed over the original payload, so this must be caught even
    // though the resulting JSON is well-formed.
    claims_json["sub"] = serde_json::json!("someone-else");
    let tampered_payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims_json).unwrap());
    let tampered = format!("{}.{}.{}", parts[0], tampered_payload, parts[2]);

    let err = verifier
        .verify(&tampered)
        .await
        .expect_err("a payload edited after signing must fail signature verification");
    assert!(matches!(err, OidcVerifyError::Invalid(_)), "{err:?}");
    // Positive control: the original, untampered token still verifies.
    assert!(
        verifier.verify(&token).await.is_ok(),
        "control: the untampered token must still verify"
    );
}

#[tokio::test]
async fn an_expired_token_is_rejected() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let mut expired = good_claims();
    expired.exp = now() - 3600; // well past the 60s leeway
    let expired_token = sign(&private, "kid-a", &expired);
    let err = verifier
        .verify(&expired_token)
        .await
        .expect_err("a token whose exp is an hour in the past must be rejected");
    assert!(matches!(err, OidcVerifyError::Expired(_)), "{err:?}");

    // Expiry must not be an oracle: an expired token with a forged signature is plain Invalid.
    let (other_private, _) = rsa_keypair();
    let forged = sign(&other_private, "kid-a", &expired);
    let err = verifier.verify(&forged).await.expect_err("forged");
    assert!(matches!(err, OidcVerifyError::Invalid(_)), "{err:?}");

    // Positive control: the same key, same claims otherwise, a future exp.
    let fresh_token = sign(&private, "kid-a", &good_claims());
    assert!(
        verifier.verify(&fresh_token).await.is_ok(),
        "control: an unexpired token must verify"
    );
}

#[tokio::test]
async fn an_unreachable_or_failing_jwks_is_unavailable_not_invalid() {
    let (private, _public) = rsa_keypair();
    let token = sign(&private, "kid-a", &good_claims());

    // Connection refused.
    let dead = OidcVerifier::new(
        ISSUER.to_string(),
        AUDIENCE.to_string(),
        "http://127.0.0.1:1/jwks.json".to_string(),
    );
    let err = dead.verify(&token).await.expect_err("no JWKS");
    assert!(matches!(err, OidcVerifyError::Unavailable(_)), "{err:?}");

    // The endpoint answers 500.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(JWKS_PATH))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let failing = OidcVerifier::new(
        ISSUER.to_string(),
        AUDIENCE.to_string(),
        format!("{}{}", server.uri(), JWKS_PATH),
    );
    let err = failing.verify(&token).await.expect_err("500 JWKS");
    assert!(matches!(err, OidcVerifyError::Unavailable(_)), "{err:?}");
}

#[tokio::test]
async fn a_token_from_another_issuer_is_rejected() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let mut wrong_issuer = good_claims();
    wrong_issuer.iss = "https://not-the-configured-idp.example.com".to_string();
    let token = sign(&private, "kid-a", &wrong_issuer);
    let err = verifier
        .verify(&token)
        .await
        .expect_err("a token issued by a different issuer must be rejected");
    assert!(!err.to_string().is_empty());

    // Positive control: an otherwise-identical token with the configured
    // issuer verifies fine.
    let good = sign(&private, "kid-a", &good_claims());
    assert!(
        verifier.verify(&good).await.is_ok(),
        "control: a token from the configured issuer must verify"
    );
}

#[tokio::test]
async fn a_token_for_another_audience_is_rejected() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let mut wrong_audience = good_claims();
    wrong_audience.aud = "some-other-client".to_string();
    let token = sign(&private, "kid-a", &wrong_audience);
    let err = verifier
        .verify(&token)
        .await
        .expect_err("a token for a different audience must be rejected");
    assert!(!err.to_string().is_empty());

    // Positive control: an otherwise-identical token for the configured
    // audience verifies fine.
    let good = sign(&private, "kid-a", &good_claims());
    assert!(
        verifier.verify(&good).await.is_ok(),
        "control: a token for the configured audience must verify"
    );
}

#[tokio::test]
async fn an_unknown_kid_triggers_exactly_one_jwks_refetch() {
    // Guards against refetching on EVERY verification failure, which would
    // let a bad token spam the broker -- exactly the drift an M2b
    // capability shipped and review caught.
    let (_private, public) = rsa_keypair();
    let (other_private, _other_public) = rsa_keypair();
    let (server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let unknown = sign(&other_private, "kid-never-published", &good_claims());
    assert!(verifier.verify(&unknown).await.is_err());

    let requests = server
        .received_requests()
        .await
        .expect("request recording enabled");
    assert_eq!(
        requests.len(),
        1,
        "a single verify() call against an unknown kid must fetch the JWKS exactly once, not \
         zero (never checked) or more than one (refetch-on-every-failure spam)"
    );
}

/// A token that OMITS `aud` or `iss` entirely must be rejected.
///
/// This is the gap `set_required_spec_claims` exists to close, and it had no
/// test. `jsonwebtoken`'s built-in issuer and audience validation only runs
/// when the token actually *carries* those claims — a token omitting them
/// sails through unchecked. Every other rejection test in this file supplies
/// a *wrong* value, never an *absent* one, so deleting
/// `set_required_spec_claims` left all seven of them passing.
///
/// Found by the M2c whole-branch review, which named exactly that mutation.
/// The same blind spot shape as M2b's `starts_with("kubeclaw/")` assertion:
/// the suite reads as thorough until you ask which case it cannot reach.
#[tokio::test]
async fn a_token_omitting_aud_or_iss_entirely_is_rejected() {
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
    let exp = now() + 3600;

    // Positive control FIRST: the same signer, same key, all claims present,
    // verifies. Without it the rejections below would also pass against a
    // verifier that rejects everything.
    let complete = sign_json(
        &private,
        "kid-a",
        &serde_json::json!({ "iss": ISSUER, "sub": "alice", "aud": AUDIENCE, "exp": exp }),
    );
    assert!(
        verifier.verify(&complete).await.is_ok(),
        "control: a complete token must verify"
    );

    let no_aud = sign_json(
        &private,
        "kid-a",
        &serde_json::json!({ "iss": ISSUER, "sub": "alice", "exp": exp }),
    );
    assert!(
        verifier.verify(&no_aud).await.is_err(),
        "a token with NO aud claim must be rejected, not silently accepted"
    );

    let no_iss = sign_json(
        &private,
        "kid-a",
        &serde_json::json!({ "sub": "alice", "aud": AUDIENCE, "exp": exp }),
    );
    assert!(
        verifier.verify(&no_iss).await.is_err(),
        "a token with NO iss claim must be rejected, not silently accepted"
    );
}

// -- S3-T4: OIDC admin login refuses a disabled account (design decision 2) --

async fn test_pool() -> (sqlx::PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// A verified, correctly-signed ID token already proves the caller's
/// identity cryptographically -- there is no password-style enumeration
/// oracle to protect here, just the same fail-closed rule every other
/// authentication path enforces (S3-T4 design decision 2). Positive
/// control: the same token authenticates successfully both before the
/// disable (first login, which also JIT-provisions the account) and again
/// after re-enabling.
#[tokio::test]
async fn oidc_admin_login_refuses_a_disabled_account_and_allows_it_again_once_reenabled() {
    use kubeclaw_coordinator::auth::{Authenticator, Credentials, OidcAuthenticator, Principal};

    let (pool, _container) = test_pool().await;
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
    let authenticator = OidcAuthenticator::new(std::sync::Arc::new(verifier), pool.clone());
    let token = sign(&private, "kid-a", &good_claims());

    // Positive control: first login while active succeeds (and JIT-
    // provisions the user -- `resolve_or_provision_oidc`).
    let Principal::User(id) = authenticator
        .authenticate(&Credentials::Oidc {
            id_token: token.clone(),
        })
        .await
        .expect("first OIDC login must succeed and provision the account");

    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(id.0)
        .execute(&pool)
        .await
        .expect("disable the account");

    let refused = authenticator
        .authenticate(&Credentials::Oidc {
            id_token: token.clone(),
        })
        .await;
    assert!(
        refused.is_err(),
        "a disabled account must be refused even with a cryptographically valid token"
    );

    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(id.0)
        .execute(&pool)
        .await
        .expect("re-enable the account");

    let allowed = authenticator
        .authenticate(&Credentials::Oidc { id_token: token })
        .await;
    assert!(
        allowed.is_ok(),
        "re-enabling must restore OIDC login: {allowed:?}"
    );
}
