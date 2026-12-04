//! Security-negative tests: tokens an attacker could build must never verify, whatever they get right.
#![cfg(feature = "mint")]

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_capability_sdk::{KeyRing, VerifyError, VerifyingKeyRing};

const AUD: &str = "cap";
const TTL: Duration = Duration::from_secs(60);

fn claims_json(exp: i64) -> serde_json::Value {
    serde_json::json!({
        "typ": "identity", "aud": AUD, "sub": "p",
        "channel_instance": "ci", "conversation_ref": "cr", "exp": exp,
    })
}

fn future() -> i64 {
    KeyRing::expiry_secs(TTL).unwrap()
}

/// The raw 32-byte Ed25519 public key of `kid` in `keys`.
fn public_key(keys: &VerifyingKeyRing, kid: &str) -> Vec<u8> {
    let jwks = keys.to_jwks();
    let x = jwks["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["kid"] == kid)
        .unwrap()["x"]
        .as_str()
        .unwrap()
        .to_string();
    URL_SAFE_NO_PAD.decode(x).unwrap()
}

/// Positive control: a real token for the same ring verifies, so each refusal below is about the forgery.
fn assert_control(ring: &KeyRing) {
    let t = ring.mint_identity("p", "ci", "cr", AUD, TTL).unwrap();
    assert!(ring.verifying_only().verify_identity(&t, AUD).is_ok());
}

#[test]
fn an_hs256_token_with_a_valid_kid_is_refused() {
    let ring = KeyRing::generate("k1");
    assert_control(&ring);
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("k1".to_string());
    let token = jsonwebtoken::encode(
        &header,
        &claims_json(future()),
        &EncodingKey::from_secret(b"anything"),
    )
    .unwrap();
    let r = ring.verifying_only().verify_identity(&token, AUD);
    assert!(matches!(r, Err(VerifyError::WrongAlgorithm(_))), "{r:?}");
}

#[test]
fn an_hs256_token_signed_with_the_public_key_as_the_secret_is_refused() {
    // The classic algorithm-confusion attack: the attacker knows the public key and uses it as an HMAC secret.
    let ring = KeyRing::generate("k1");
    let keys = ring.verifying_only();
    let secret = public_key(&keys, "k1");
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some("k1".to_string());
    let token = jsonwebtoken::encode(
        &header,
        &claims_json(future()),
        &EncodingKey::from_secret(&secret),
    )
    .unwrap();
    assert!(keys.verify_identity(&token, AUD).is_err());
    assert!(keys.verify_call(&token, AUD).is_err());
}

#[test]
fn an_unsigned_alg_none_token_is_refused() {
    let ring = KeyRing::generate("k1");
    let keys = ring.verifying_only();
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT","kid":"k1"}"#);
    let payload = URL_SAFE_NO_PAD.encode(claims_json(future()).to_string());
    for token in [
        format!("{header}.{payload}."),
        format!("{header}.{payload}"),
    ] {
        assert!(keys.verify_identity(&token, AUD).is_err(), "{token}");
    }
    // An EdDSA header over the same payload with an empty signature is refused too.
    let header = URL_SAFE_NO_PAD.encode(br#"{"alg":"EdDSA","typ":"JWT","kid":"k1"}"#);
    assert!(keys
        .verify_identity(&format!("{header}.{payload}."), AUD)
        .is_err());
}

#[test]
fn an_array_aud_is_refused_even_when_it_contains_the_audience() {
    let ring = KeyRing::generate("k1");
    assert_control(&ring);
    let mut claims = claims_json(future());
    claims["aud"] = serde_json::json!([AUD]);
    let token = ring.sign(&claims).unwrap();
    assert!(ring.verifying_only().verify_identity(&token, AUD).is_err());
    claims["aud"] = serde_json::json!([AUD, "other"]);
    let token = ring.sign(&claims).unwrap();
    assert!(ring.verifying_only().verify_identity(&token, AUD).is_err());
}

#[test]
fn a_missing_aud_and_a_missing_exp_are_refused() {
    let ring = KeyRing::generate("k1");
    let keys = ring.verifying_only();
    let mut no_exp = claims_json(future());
    no_exp.as_object_mut().unwrap().remove("exp");
    assert!(keys
        .verify_identity(&ring.sign(&no_exp).unwrap(), AUD)
        .is_err());
    let mut no_aud = claims_json(future());
    no_aud.as_object_mut().unwrap().remove("aud");
    assert!(keys
        .verify_identity(&ring.sign(&no_aud).unwrap(), AUD)
        .is_err());
}

#[test]
fn a_signature_by_another_key_under_a_known_kid_is_refused() {
    let ring = KeyRing::generate("k1");
    let attacker = KeyRing::generate("k1");
    let token = attacker.mint_identity("p", "ci", "cr", AUD, TTL).unwrap();
    let r = ring.verifying_only().verify_identity(&token, AUD);
    assert!(matches!(r, Err(VerifyError::Signature(_))), "{r:?}");
    // Positive control: the attacker's token verifies against the attacker's own keys.
    assert!(attacker
        .verifying_only()
        .verify_identity(&token, AUD)
        .is_ok());
}

#[test]
fn forged_probe_lifecycle_and_task_event_tokens_are_refused_by_their_verifiers() {
    let ring = KeyRing::generate("k1");
    let keys = ring.verifying_only();
    // Same kid, other key.
    let attacker = KeyRing::generate("k1");
    let probe = attacker.mint_probe_identity(AUD, TTL).unwrap();
    let lifecycle = attacker.mint_lifecycle_identity(AUD, TTL).unwrap();
    let task = attacker
        .mint_identity_with_purpose(
            "p",
            "ci",
            "",
            AUD,
            &Default::default(),
            Some(kubeclaw_capability_sdk::TASK_EVENT_PURPOSE),
            TTL,
        )
        .unwrap();
    assert!(matches!(
        keys.verify_probe(&probe, AUD),
        Err(VerifyError::Signature(_))
    ));
    assert!(matches!(
        keys.verify_lifecycle(&lifecycle, AUD),
        Err(VerifyError::Signature(_))
    ));
    assert!(matches!(
        keys.verify_task_event(&task, AUD),
        Err(VerifyError::Signature(_))
    ));
    // An unknown kid.
    let stranger = KeyRing::generate("kX");
    for t in [
        stranger.mint_probe_identity(AUD, TTL).unwrap(),
        stranger.mint_lifecycle_identity(AUD, TTL).unwrap(),
    ] {
        assert!(matches!(
            keys.verify_probe(&t, AUD),
            Err(VerifyError::UnknownKid(_))
        ));
        assert!(matches!(
            keys.verify_lifecycle(&t, AUD),
            Err(VerifyError::UnknownKid(_))
        ));
    }
    // Positive controls: genuine tokens verify with their own verifier.
    assert!(keys
        .verify_probe(&ring.mint_probe_identity(AUD, TTL).unwrap(), AUD)
        .is_ok());
    assert!(keys
        .verify_lifecycle(&ring.mint_lifecycle_identity(AUD, TTL).unwrap(), AUD)
        .is_ok());
}
