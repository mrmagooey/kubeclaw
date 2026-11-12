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
            email_verified: false,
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
    assert!(err.to_string().contains("unknown signing key id"));
    assert!(
        !err.to_string().contains("kid-b"),
        "attacker kid must not be echoed"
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

/// R-12: the leeway is process-wide and first-call-wins, so this file configures it exactly once, and ONLY through the
/// production path (env var -> `CoordinatorConfig::load`, the single call the binary makes). Nothing
/// else in this process sets it, so a passing boundary test proves the wiring and is not satisfied by a stray direct call.
/// Every other test here uses tokens whose `exp` is an hour from the boundary, so they are indifferent to the value.
fn configure_leeway_from_env_once() -> kubeclaw_coordinator::CoordinatorConfig {
    static CONFIG: std::sync::OnceLock<kubeclaw_coordinator::CoordinatorConfig> = std::sync::OnceLock::new();
    CONFIG
        .get_or_init(|| {
            for (k, v) in [
                ("KUBECLAW_DATABASE_URL", "postgres://u:p@postgres:5432/k"),
                ("KUBECLAW_NAMESPACE", "ns"),
                ("KUBECLAW_CATALOG_PATH", "/c.json"),
                ("KUBECLAW_KEYRING_PATH", "/k.json"),
                ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", "http://b/anthropic"),
                ("KUBECLAW_RESTRICTED_DNS_IP", "10.0.0.1"),
                ("KUBECLAW_WORKSPACE_INIT_IMAGE", "img"),
                ("KUBECLAW_OIDC_CLOCK_SKEW_SECS", "5"),
            ] {
                std::env::set_var(k, v);
            }
            kubeclaw_coordinator::CoordinatorConfig::load().expect("config parses")
        })
        .clone()
}

#[tokio::test]
async fn with_leeway_5_a_token_expired_by_10s_is_refused_and_one_expired_by_2s_is_accepted() {
    configure_leeway_from_env_once();
    let (private, public) = rsa_keypair();
    // The verifier is built AFTER the leeway was applied: it reads the value at construction.
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;

    let mut by_10 = good_claims();
    by_10.exp = now() - 10;
    let err = verifier
        .verify(&sign(&private, "kid-a", &by_10))
        .await
        .expect_err("expired 10 s ago with a 5 s leeway must be refused");
    assert!(matches!(err, OidcVerifyError::Expired(_)), "{err:?}");

    let mut by_2 = good_claims();
    by_2.exp = now() - 2;
    verifier
        .verify(&sign(&private, "kid-a", &by_2))
        .await
        .expect("positive control: expired 2 s ago is inside the 5 s leeway and must verify");
}

#[test]
fn the_binarys_config_path_sets_the_leeway_from_the_env_var() {
    let config = configure_leeway_from_env_once();
    assert_eq!(config.oidc_clock_skew_secs, 5, "KUBECLAW_OIDC_CLOCK_SKEW_SECS=5 parses into the config");
    // The binary must make that call after loading the config and before it builds its first verifier.
    // Comment lines are stripped first, so a commented-out call cannot satisfy the scan.
    let src: String = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/bin/kubeclaw-coordinator.rs"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let load = src.find("CoordinatorConfig::load()").expect("the binary loads its config through CoordinatorConfig::load");
    assert!(!src.contains("CoordinatorConfig::from_env()"), "the binary must not bypass load()");
    let first_verifier = src.find("OidcVerifier::new(").expect("the binary builds a verifier");
    assert!(load < first_verifier, "load ({load}) must precede the first OidcVerifier::new ({first_verifier})");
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

// -- #28: ES256 end to end, kid handling, alg pinned to the JWK --

// P-256 test key (openssl-generated, test-only) and its JWK coordinates.
const EC_PEM: &str = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg3bWbcm9HS57dI3n5\nOShm3S9ZDTrDjaOygFjVu+I8P5ShRANCAAQOvPnSKmFmU5SDFrD1SP74bNCtwx7p\noZ/riY5N7sFUIgWfPUuf6rRr1sfcBg9CGQmwVPJ+RZjU4vdUw1SvlZzp\n-----END PRIVATE KEY-----\n";
const EC_X: &str = "Drz50iphZlOUgxaw9Uj--GzQrcMe6aGf64mOTe7BVCI";
const EC_Y: &str = "BZ89S5_qtGvWx9wGD0IZCbBU8n5FmNTi91TDVK-VnOk";

fn ec_jwk_json(kid: Option<&str>) -> serde_json::Value {
    let mut v =
        serde_json::json!({"kty": "EC", "crv": "P-256", "alg": "ES256", "x": EC_X, "y": EC_Y});
    if let Some(k) = kid {
        v["kid"] = k.into();
    }
    v
}

fn sign_es256(kid: Option<&str>) -> String {
    let key = EncodingKey::from_ec_pem(EC_PEM.as_bytes()).expect("EC encoding key");
    let mut header = Header::new(Algorithm::ES256);
    header.kid = kid.map(str::to_string);
    jsonwebtoken::encode(&header, &good_claims(), &key).expect("sign ES256 token")
}

#[tokio::test]
async fn an_es256_token_verifies_end_to_end_through_the_jwks_fetch() {
    let (_server, verifier) = verifier_with_jwks(vec![ec_jwk_json(Some("ec-1"))]).await;
    let claims = verifier
        .verify(&sign_es256(Some("ec-1")))
        .await
        .expect("an ES256 token signed by a published EC key must verify");
    assert_eq!(claims.subject, "user-42");
    // Control: the RS256-signed token for a different key is still refused here.
    let (other, _) = rsa_keypair();
    assert!(verifier
        .verify(&sign(&other, "ec-1", &good_claims()))
        .await
        .is_err());
}

#[tokio::test]
async fn a_token_without_kid_verifies_only_against_a_single_key_jwks() {
    let (_server, single) = verifier_with_jwks(vec![ec_jwk_json(Some("ec-1"))]).await;
    assert!(
        single.verify(&sign_es256(None)).await.is_ok(),
        "no kid + exactly one signing key must verify"
    );

    let (_server2, double) =
        verifier_with_jwks(vec![ec_jwk_json(Some("ec-1")), ec_jwk_json(Some("ec-2"))]).await;
    assert!(
        double.verify(&sign_es256(None)).await.is_err(),
        "no kid + two keys must be refused"
    );
    assert!(
        double.verify(&sign_es256(Some("ec-1"))).await.is_ok(),
        "control: the same JWKS verifies a token that names its kid"
    );
}

#[tokio::test]
async fn a_kidless_token_verifies_after_the_idp_rotates_its_sole_key() {
    let (private_old, public_old) = rsa_keypair();
    let (server, verifier) = verifier_with_jwks(vec![jwk_json("old", &public_old)]).await;
    let mut old_header = Header::new(Algorithm::RS256);
    old_header.kid = None;
    let pem = |k: &RsaPrivateKey| {
        EncodingKey::from_rsa_pem(k.to_pkcs1_pem(LineEnding::LF).unwrap().as_bytes()).unwrap()
    };
    let old_token = jsonwebtoken::encode(&old_header, &good_claims(), &pem(&private_old)).unwrap();
    assert!(
        verifier.verify(&old_token).await.is_ok(),
        "control: pre-rotation kidless token"
    );

    // The IdP rotates to a single new key; the coordinator's cache is stale.
    let (private_new, public_new) = rsa_keypair();
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(JWKS_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "keys": [jwk_json("new", &public_new)] })),
        )
        .mount(&server)
        .await;
    let new_token = jsonwebtoken::encode(&old_header, &good_claims(), &pem(&private_new)).unwrap();
    assert!(
        verifier.verify(&new_token).await.is_ok(),
        "a kidless token signed by the rotated key must verify after one refetch"
    );
    // Throttle: a bad kidless token right after must not refetch again.
    let before = server.received_requests().await.unwrap().len();
    let bad = jsonwebtoken::encode(&old_header, &good_claims(), &pem(&private_old)).unwrap();
    assert!(verifier.verify(&bad).await.is_err());
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        before,
        "refetch is rate-limited"
    );
}

#[tokio::test]
async fn an_hs256_token_forged_with_the_public_key_is_refused_in_a_mixed_kty_jwks() {
    use hmac::{Hmac, Mac};
    let (_private, public) = rsa_keypair();
    let (_server, verifier) =
        verifier_with_jwks(vec![jwk_json("rsa-1", &public), ec_jwk_json(Some("ec-1"))]).await;
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"HS256","typ":"JWT","kid":"rsa-1"}"#);
    let payload = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&good_claims()).unwrap());
    let input = format!("{header}.{payload}");
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&public.n().to_bytes_be()).unwrap();
    mac.update(input.as_bytes());
    let forged = format!(
        "{input}.{}",
        URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
    );
    assert!(
        verifier.verify(&forged).await.is_err(),
        "HS256 must be refused"
    );

    let none = format!(
        "{}.{payload}.",
        URL_SAFE_NO_PAD.encode(r#"{"alg":"none","kid":"rsa-1"}"#)
    );
    assert!(
        verifier.verify(&none).await.is_err(),
        "alg none must be refused"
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

/// R11: an EXISTING user who is `pending` is refused OIDC admin login with the generic error; the same token logs in
/// once the row is `active` (positive control before and after).
#[tokio::test]
async fn oidc_admin_login_refuses_an_existing_pending_account_until_it_is_active() {
    use kubeclaw_coordinator::auth::{Authenticator, Credentials, OidcAuthenticator, Principal};

    let (pool, _container) = test_pool().await;
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
    let authenticator = OidcAuthenticator::new(std::sync::Arc::new(verifier), pool.clone());
    let token = sign(&private, "kid-a", &good_claims());

    let Principal::User(id) = authenticator
        .authenticate(&Credentials::Oidc {
            id_token: token.clone(),
        })
        .await
        .expect("control: first login (open policy) provisions an active account");

    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(id.0)
        .execute(&pool)
        .await
        .expect("make the account pending");
    let refused = authenticator
        .authenticate(&Credentials::Oidc {
            id_token: token.clone(),
        })
        .await;
    assert_eq!(
        refused.expect_err("a pending account must be refused even with a valid token").to_string(),
        "authentication failed",
        "the same generic error every other refusal on this path produces (R14, no status leak)"
    );

    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(id.0)
        .execute(&pool)
        .await
        .expect("activate the account");
    let allowed = authenticator
        .authenticate(&Credentials::Oidc { id_token: token })
        .await;
    assert!(allowed.is_ok(), "once active the same token logs in: {allowed:?}");
}

// -- #62: the JWKS cache has a lifetime, so a revoked key stops verifying --

mod jwks_lifetime {
    use super::*;
    use kubeclaw_coordinator::auth::oidc::{Clock, JWKS_HARD_MAX_AGE, JWKS_TTL};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn fake_clock() -> (Clock, Arc<AtomicU64>) {
        let base = Instant::now();
        let off = Arc::new(AtomicU64::new(0));
        let o = off.clone();
        (
            Arc::new(move || base + Duration::from_secs(o.load(Ordering::SeqCst))),
            off,
        )
    }

    async fn set_jwks(server: &MockServer, status: u16, keys: Vec<serde_json::Value>) -> usize {
        let seen = server.received_requests().await.unwrap().len();
        server.reset().await;
        Mock::given(method("GET"))
            .and(path(JWKS_PATH))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({ "keys": keys })),
            )
            .mount(server)
            .await;
        seen
    }

    #[tokio::test]
    async fn a_revoked_rs256_key_is_refused_after_the_ttl_and_fetches_stay_bounded() {
        let (private, public) = rsa_keypair();
        let (server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
        let (clock, off) = fake_clock();
        let verifier = verifier.with_clock(clock);
        let token = sign(&private, "kid-a", &good_claims());
        verifier.verify(&token).await.expect("control: key trusted");

        // The IdP revokes kid-a and publishes kid-b.
        let (_p2, public2) = rsa_keypair();
        let before = set_jwks(&server, 200, vec![jwk_json("kid-b", &public2)]).await;
        assert_eq!(before, 1);
        verifier
            .verify(&token)
            .await
            .expect("inside the TTL the cache answers");

        off.store(JWKS_TTL.as_secs(), Ordering::SeqCst);
        assert!(matches!(
            verifier.verify(&token).await,
            Err(OidcVerifyError::Invalid(_))
        ));
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "one TTL refetch"
        );
    }

    #[tokio::test]
    async fn a_burst_of_valid_requests_at_expiry_costs_one_fetch() {
        let (private, public) = rsa_keypair();
        let (server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
        let (clock, off) = fake_clock();
        let verifier = Arc::new(verifier.with_clock(clock));
        let token = sign(&private, "kid-a", &good_claims());
        verifier.verify(&token).await.unwrap();
        off.store(JWKS_TTL.as_secs(), Ordering::SeqCst);
        let mut tasks = Vec::new();
        for _ in 0..20 {
            let (v, t) = (verifier.clone(), token.clone());
            tasks.push(tokio::spawn(async move { v.verify(&t).await.map(|_| ()) }));
        }
        for h in tasks {
            h.await.unwrap().unwrap();
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_revoked_es256_key_is_refused_after_the_ttl() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(JWKS_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "keys": [ec_jwk_json(Some("ec"))] })),
            )
            .mount(&server)
            .await;
        let (clock, off) = fake_clock();
        let verifier = OidcVerifier::new(
            ISSUER.into(),
            AUDIENCE.into(),
            format!("{}{}", server.uri(), JWKS_PATH),
        )
        .with_clock(clock);
        // sign_es256 produces a kid-less token; sole-key selection applies.
        let token = sign_es256(None);
        verifier.verify(&token).await.expect("control");
        set_jwks(&server, 200, vec![]).await;
        verifier
            .verify(&token)
            .await
            .expect("cached within the TTL");
        off.store(JWKS_TTL.as_secs(), Ordering::SeqCst);
        assert!(
            verifier.verify(&token).await.is_err(),
            "revoked key refused after the TTL"
        );
    }

    #[tokio::test]
    async fn an_idp_outage_serves_stale_until_the_hard_cap_then_fails_closed() {
        let (private, public) = rsa_keypair();
        let (server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
        let (clock, off) = fake_clock();
        let verifier = verifier.with_clock(clock);
        let token = sign(&private, "kid-a", &good_claims());
        verifier.verify(&token).await.unwrap();
        set_jwks(&server, 503, vec![]).await;
        off.store(JWKS_TTL.as_secs(), Ordering::SeqCst);
        verifier.verify(&token).await.expect("stale grace");
        off.store(JWKS_HARD_MAX_AGE.as_secs(), Ordering::SeqCst);
        assert!(matches!(
            verifier.verify(&token).await,
            Err(OidcVerifyError::Unavailable(_))
        ));
    }
}

// -- registration policy on the admin OIDC login --

#[tokio::test]
async fn admin_oidc_login_is_refused_when_registration_is_closed_audited_and_leaves_no_user() {
    use kubeclaw_coordinator::auth::{Authenticator, Credentials, OidcAuthenticator};
    use kubeclaw_store::registration_policy::{put, RegistrationMode, RegistrationPolicy};
    let (pool, _c) = test_pool().await;
    let (private, public) = rsa_keypair();
    let (_server, verifier) = verifier_with_jwks(vec![jwk_json("kid-a", &public)]).await;
    let auth = OidcAuthenticator::new(std::sync::Arc::new(verifier), pool.clone());
    let token = sign(&private, "kid-a", &good_claims());
    let creds = || Credentials::Oidc { id_token: token.clone() };
    let policy = |mode| RegistrationPolicy { mode, allowed_groups: vec![], allowed_email_domains: vec![], pending_max: 100 };

    put(&pool, &policy(RegistrationMode::Closed), uuid::Uuid::new_v4()).await.unwrap();
    let err = auth.authenticate(&creds()).await.expect_err("closed must refuse a never-seen subject");
    assert_eq!(err.to_string(), "authentication failed", "the generic message only");
    let users: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user" WHERE username LIKE 'oidc:%'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(users, 0);
    let (reason, via): (String, Option<String>) = sqlx::query_as("SELECT reason, via FROM authz_audit WHERE resource LIKE 'registration:%'").fetch_one(&pool).await.unwrap();
    assert!(reason.starts_with("registration_closed;user=oidc:"));
    assert_eq!(via.as_deref(), Some("admin_login"));

    // approval: held, then admitted once an admin flips the status; the SAME token each time.
    put(&pool, &policy(RegistrationMode::Approval), uuid::Uuid::new_v4()).await.unwrap();
    assert!(auth.authenticate(&creds()).await.is_err());
    let (id, st): (uuid::Uuid, String) = sqlx::query_as(r#"SELECT id, status FROM "user" WHERE username LIKE 'oidc:%'"#).fetch_one(&pool).await.unwrap();
    assert_eq!(st, "pending");
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#).bind(id).execute(&pool).await.unwrap();
    assert!(auth.authenticate(&creds()).await.is_ok(), "approved user logs in with the same token");
}
