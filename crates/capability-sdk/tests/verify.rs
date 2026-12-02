//! `verify_identity` and its purpose-specific siblings against SDK-minted tokens (error texts are part of the contract).
#![cfg(feature = "mint")]

use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use kubeclaw_capability_sdk::{
    bearer_token, IdentityTokenClaims, KeyRing, PrincipalClaims, Purpose, VerifyError,
    VerifyingKeyRing, TASK_EVENT_PURPOSE, TYP_IDENTITY,
};

const AUD: &str = "cap";

fn mint(ring: &KeyRing) -> String {
    ring.mint_identity("p", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap()
}

fn err_text<T, E: std::fmt::Display>(r: Result<T, E>) -> String {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn a_valid_token_verifies_and_carries_the_pinned_context() {
    let ring = KeyRing::generate("k1");
    let claims = ring
        .verifying_only()
        .verify_identity(&mint(&ring), AUD)
        .unwrap();
    assert_eq!(claims.principal, "p");
    assert_eq!(claims.channel_instance, "ci");
    assert_eq!(claims.conversation_ref, "cr");
    assert_eq!(claims.purpose, None);
    let now = KeyRing::expiry_secs(Duration::ZERO).unwrap();
    assert!(
        (claims.exp - now - 60).abs() <= 2,
        "exp is the token's expiry"
    );
}

#[test]
fn a_wrong_audience_is_refused() {
    let ring = KeyRing::generate("k1");
    let e = err_text(ring.verifying_only().verify_identity(&mint(&ring), "other"));
    assert!(e.contains("InvalidAudience"), "{e}");
    assert!(matches!(
        ring.verifying_only().verify_identity(&mint(&ring), "other"),
        Err(VerifyError::WrongAudience(_))
    ));
}

#[test]
fn an_expired_token_is_refused_with_no_leeway() {
    let ring = KeyRing::generate("k1");
    let wire = IdentityTokenClaims {
        typ: TYP_IDENTITY.to_string(),
        aud: AUD.to_string(),
        sub: "p".to_string(),
        channel_instance: "ci".to_string(),
        conversation_ref: "cr".to_string(),
        exp: KeyRing::expiry_secs(Duration::ZERO).unwrap() - 1,
        channel_verified: None,
        channel_trust: None,
        username: None,
        email: None,
        groups: None,
        conversation_kind: None,
        purpose: None,
    };
    let token = ring.sign(&wire).unwrap();
    let e = err_text(ring.verifying_only().verify_identity(&token, AUD));
    assert!(e.contains("ExpiredSignature"), "{e}");
    assert!(matches!(
        ring.verifying_only().verify_identity(&token, AUD),
        Err(VerifyError::Expired(_))
    ));
}

#[test]
fn an_unknown_kid_is_refused_with_its_text() {
    let ring = KeyRing::generate("k1");
    let other = KeyRing::generate("k2");
    let e = err_text(ring.verifying_only().verify_identity(&mint(&other), AUD));
    assert_eq!(e, "unknown signing key id: k2");
    assert_eq!(
        ring.verifying_only().verify_identity(&mint(&other), AUD),
        Err(VerifyError::UnknownKid("k2".to_string()))
    );
}

#[test]
fn a_token_without_a_kid_header_is_refused_with_its_text() {
    let ring = KeyRing::generate("k1");
    let token = mint(&ring);
    let mut parts: Vec<&str> = token.split('.').collect();
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"EdDSA"}"#);
    parts[0] = &header;
    let e = err_text(ring.verifying_only().verify_identity(&parts.join("."), AUD));
    assert_eq!(e, "token has no kid header");
    assert_eq!(
        ring.verifying_only().verify_identity(&parts.join("."), AUD),
        Err(VerifyError::MissingKid)
    );
}

#[test]
fn a_garbage_token_fails_at_the_header() {
    let ring = KeyRing::generate("k1");
    assert!(matches!(
        ring.verifying_only().verify_identity("not-a-jwt", AUD),
        Err(VerifyError::Malformed(_))
    ));
}

#[test]
fn an_unusable_verifying_key_is_refused_with_its_text() {
    let ring = KeyRing::generate("k1");
    let token = mint(&ring);
    let bad: VerifyingKeyRing =
        serde_json::from_value(serde_json::json!({"verifying_keys": {"k1": "***not-base64***"}}))
            .unwrap();
    let e = err_text(bad.verify_identity(&token, AUD));
    assert!(
        e.starts_with("verifying key for kid k1 is invalid: "),
        "{e}"
    );
    let e = err_text(bad.decoding_key(&token));
    assert!(
        e.starts_with("verifying key for kid k1 is invalid: "),
        "{e}"
    );
}

#[test]
fn a_wrong_typ_is_refused_with_its_text() {
    let ring = KeyRing::generate("k1");
    let token = ring
        .mint_identity_with_other_typ("broker", "p", AUD, Duration::from_secs(60))
        .unwrap();
    let e = err_text(ring.verifying_only().verify_identity(&token, AUD));
    assert_eq!(e, "token typ 'broker' is not an identity token");
    assert_eq!(
        ring.verifying_only().verify_identity(&token, AUD),
        Err(VerifyError::WrongType("broker".to_string()))
    );
}

#[test]
fn a_tampered_payload_fails_the_signature() {
    let ring = KeyRing::generate("k1");
    let other = ring
        .mint_identity("attacker", "ci", "cr", AUD, Duration::from_secs(60))
        .unwrap();
    let token = mint(&ring);
    let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
    parts[1] = other.split('.').nth(1).unwrap().to_string();
    let e = err_text(ring.verifying_only().verify_identity(&parts.join("."), AUD));
    assert!(e.contains("InvalidSignature"), "{e}");
    assert!(matches!(
        ring.verifying_only().verify_identity(&parts.join("."), AUD),
        Err(VerifyError::Signature(_))
    ));
}

#[test]
fn only_the_matching_purpose_verifier_accepts_a_purposed_token() {
    let ring = KeyRing::generate("k1");
    let keys = ring.verifying_only();
    let ttl = Duration::from_secs(60);
    let call = mint(&ring);
    let probe = ring.mint_probe_identity(AUD, ttl).unwrap();
    let lifecycle = ring.mint_lifecycle_identity(AUD, ttl).unwrap();
    let task = ring
        .mint_identity_with_purpose(
            "p",
            "ci",
            "",
            AUD,
            &PrincipalClaims::default(),
            Some(TASK_EVENT_PURPOSE),
            ttl,
        )
        .unwrap();

    assert!(keys.verify_call(&call, AUD).is_ok());
    assert_eq!(
        err_text(keys.verify_call(&probe, AUD)),
        "token purpose 'probe' is not '(none)'"
    );

    assert!(keys.verify_probe(&probe, AUD).is_ok());
    assert!(keys.verify_lifecycle(&lifecycle, AUD).is_ok());
    assert!(keys.verify_task_event(&task, AUD).is_ok());

    assert_eq!(
        err_text(keys.verify_probe(&lifecycle, AUD)),
        "token purpose 'lifecycle' is not 'probe'"
    );
    assert_eq!(
        err_text(keys.verify_lifecycle(&task, AUD)),
        "token purpose 'task_event' is not 'lifecycle'"
    );
    assert_eq!(
        err_text(keys.verify_task_event(&probe, AUD)),
        "token purpose 'probe' is not 'task_event'"
    );
    assert_eq!(
        err_text(keys.verify_probe(&call, AUD)),
        "token has no purpose (expected 'probe')"
    );
    // The typed form agrees with the named verifiers.
    assert!(keys.verify_purpose(&probe, AUD, Purpose::Probe).is_ok());
    assert!(keys
        .verify_purpose(&lifecycle, AUD, Purpose::Lifecycle)
        .is_ok());
    assert!(keys.verify_purpose(&task, AUD, Purpose::TaskEvent).is_ok());
    assert_eq!(
        keys.verify_purpose(&probe, AUD, Purpose::TaskEvent),
        Err(VerifyError::WrongPurpose {
            expected: Some("task_event".to_string()),
            found: Some("probe".to_string()),
        })
    );
    // The plain verifier still accepts every purpose.
    for t in [&call, &probe, &lifecycle, &task] {
        assert!(keys.verify_identity(t, AUD).is_ok());
    }
    // The purpose verifiers keep the audience and typ checks.
    assert!(keys.verify_probe(&probe, "other").is_err());
}

#[test]
fn from_public_keys_equals_verifying_only() {
    let mut ring = KeyRing::generate("k1");
    ring.rotate("k2");
    let json = ring.to_json().unwrap();
    let file: serde_json::Value = serde_json::from_str(&json).unwrap();
    let raw: Vec<(String, [u8; 32])> = file["verifying_keys"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(kid, x)| {
            let bytes: [u8; 32] = URL_SAFE_NO_PAD
                .decode(x.as_str().unwrap())
                .unwrap()
                .try_into()
                .unwrap();
            (kid.clone(), bytes)
        })
        .collect();
    let built = VerifyingKeyRing::from_public_keys(raw);
    assert_eq!(
        serde_json::to_value(&built).unwrap(),
        serde_json::to_value(ring.verifying_only()).unwrap()
    );
    assert_eq!(built.to_jwks(), ring.verifying_only().to_jwks());
    assert!(built.verify_identity(&mint(&ring), AUD).is_ok());
}

#[test]
fn the_keys_json_shape_is_the_documented_one() {
    let ring = KeyRing::generate("k1");
    let v = serde_json::to_value(ring.verifying_only()).unwrap();
    let obj = v.as_object().unwrap();
    assert_eq!(obj.keys().collect::<Vec<_>>(), ["verifying_keys"]);
    assert!(v["verifying_keys"]["k1"].as_str().unwrap().len() == 43);
}

#[test]
fn a_keyring_round_trips_through_json_and_a_retired_key_survives_rotation() {
    let mut ring = KeyRing::generate("k1");
    let old = mint(&ring);
    ring.rotate("k2");
    let new = mint(&ring);
    let reloaded = KeyRing::from_json(&ring.to_json().unwrap()).unwrap();
    let keys = reloaded.verifying_only();
    assert!(
        keys.verify_identity(&old, AUD).is_ok(),
        "the retired k1 must survive"
    );
    assert!(keys.verify_identity(&new, AUD).is_ok());
    // The reloaded ring signs with the active key.
    assert!(keys.verify_identity(&mint(&reloaded), AUD).is_ok());
}

#[test]
fn the_keyring_file_errors_are_readable() {
    assert!(KeyRing::from_json("{}").is_err());
    let e = err_text(KeyRing::from_json(
        r#"{"active_kid":"k","signing_key_seed":"AAAA","verifying_keys":{}}"#,
    ));
    assert_eq!(e, "signing key seed must be exactly 32 bytes");
}

#[test]
fn bearer_token_takes_exactly_the_text_after_the_scheme() {
    assert_eq!(bearer_token("Bearer abc.def.ghi"), Some("abc.def.ghi"));
    assert_eq!(bearer_token("Basic dXNlcjpwYXNz"), None);
    assert_eq!(
        bearer_token("bearer abc"),
        None,
        "the scheme is case-sensitive"
    );
    assert_eq!(bearer_token("Bearer"), None);
    assert_eq!(bearer_token(""), None);
}
