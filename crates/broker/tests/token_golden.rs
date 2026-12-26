//! Golden tokens (extension-SDK spec section 7, "Wire safety" 1). The bytes were captured from the broker BEFORE the identity
//! types moved to `kubeclaw-capability-sdk`; they are signed here through the SDK's wire struct and the hidden `sign`, and
//! must stay equal. A diff here means a wire-format change.

mod golden;

use golden::*;
use kubeclaw_broker::{
    CredentialId, GroupClaim, KeyRing, PROBE_PURPOSE, PROBE_SUBJECT, TYP_IDENTITY,
};
use kubeclaw_capability_sdk::IdentityTokenClaims;

fn full_claims() -> IdentityTokenClaims {
    IdentityTokenClaims {
        typ: TYP_IDENTITY.to_string(),
        aud: GOLDEN_AUDIENCE.to_string(),
        sub: "11111111-2222-3333-4444-555555555555".to_string(),
        channel_instance: "signal-main".to_string(),
        conversation_ref: "conv-1".to_string(),
        exp: GOLDEN_EXP,
        channel_verified: Some(true),
        channel_trust: Some("verified".to_string()),
        username: Some("alice".to_string()),
        email: Some(Some("alice@example.test".to_string())),
        groups: Some(vec![GroupClaim::new("ops", "local")]),
        conversation_kind: Some("group".to_string()),
        purpose: Some("task_event".to_string()),
    }
}

fn probe_claims() -> IdentityTokenClaims {
    IdentityTokenClaims {
        typ: TYP_IDENTITY.to_string(),
        aud: GOLDEN_AUDIENCE.to_string(),
        sub: PROBE_SUBJECT.to_string(),
        channel_instance: PROBE_SUBJECT.to_string(),
        conversation_ref: PROBE_SUBJECT.to_string(),
        exp: GOLDEN_EXP,
        channel_verified: None,
        channel_trust: None,
        username: None,
        email: None,
        groups: None,
        conversation_kind: None,
        purpose: Some(PROBE_PURPOSE.to_string()),
    }
}

#[test]
fn golden_tokens_are_byte_stable() {
    let ring = KeyRing::from_json(GOLDEN_KEYRING_JSON).unwrap();
    assert_eq!(ring.sign(&full_claims()).unwrap(), GOLDEN_FULL);
    assert_eq!(ring.sign(&probe_claims()).unwrap(), GOLDEN_PROBE);
    let broker = ring
        .mint_until(
            "w",
            "p",
            &[CredentialId("c1".to_string())],
            GOLDEN_EXP,
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    assert_eq!(broker, GOLDEN_BROKER);
}

#[test]
fn the_golden_payloads_are_the_documented_claims() {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    for (token, payload) in [
        (GOLDEN_FULL, GOLDEN_FULL_PAYLOAD),
        (GOLDEN_PROBE, GOLDEN_PROBE_PAYLOAD),
        (GOLDEN_BROKER, GOLDEN_BROKER_PAYLOAD),
    ] {
        let part = token.split('.').nth(1).unwrap();
        assert_eq!(
            String::from_utf8(URL_SAFE_NO_PAD.decode(part).unwrap()).unwrap(),
            payload
        );
    }
}
