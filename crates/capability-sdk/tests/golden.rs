//! Golden tokens (extension-SDK spec section 7, "Wire safety" 1): the same literals as `crates/broker/tests/golden/mod.rs`,
//! captured from the broker before the identity types moved here. `verify_identity` must read them and the SDK's signer must
//! reproduce the bytes.
#![cfg(feature = "mint")]
#![allow(dead_code)]

use kubeclaw_capability_sdk::{GroupClaim, IdentityTokenClaims, KeyRing, VerifyingKeyRing};

pub const GOLDEN_KEYRING_JSON: &str = r#"{"active_kid":"golden-1","signing_key_seed":"nWGxne_9WmC6hEr0kuwsxERJxWl7MmkZcDusAxyuf2A","verifying_keys":{"golden-1":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"}}"#;
pub const GOLDEN_EXP: i64 = 4102444800;
pub const GOLDEN_AUDIENCE: &str = "cap-golden";

pub const GOLDEN_FULL: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJ0eXAiOiJpZGVudGl0eSIsImF1ZCI6ImNhcC1nb2xkZW4iLCJzdWIiOiIxMTExMTExMS0yMjIyLTMzMzMtNDQ0NC01NTU1NTU1NTU1NTUiLCJjaGFubmVsX2luc3RhbmNlIjoic2lnbmFsLW1haW4iLCJjb252ZXJzYXRpb25fcmVmIjoiY29udi0xIiwiZXhwIjo0MTAyNDQ0ODAwLCJjaGFubmVsX3ZlcmlmaWVkIjp0cnVlLCJjaGFubmVsX3RydXN0IjoidmVyaWZpZWQiLCJ1c2VybmFtZSI6ImFsaWNlIiwiZW1haWwiOiJhbGljZUBleGFtcGxlLnRlc3QiLCJncm91cHMiOlt7Im5hbWUiOiJvcHMiLCJzb3VyY2UiOiJsb2NhbCJ9XSwiY29udmVyc2F0aW9uX2tpbmQiOiJncm91cCIsInB1cnBvc2UiOiJ0YXNrX2V2ZW50In0.ed_UwkXtEABNfqMb5_dygHIlfvyAvuGLLRz1HB1hKtkNcciDMWX3JicxaWfIchSav9cL0JEFWgwXQCxogkBLCA";
pub const GOLDEN_PROBE: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJ0eXAiOiJpZGVudGl0eSIsImF1ZCI6ImNhcC1nb2xkZW4iLCJzdWIiOiJrdWJlY2xhdy1wcm9iZSIsImNoYW5uZWxfaW5zdGFuY2UiOiJrdWJlY2xhdy1wcm9iZSIsImNvbnZlcnNhdGlvbl9yZWYiOiJrdWJlY2xhdy1wcm9iZSIsImV4cCI6NDEwMjQ0NDgwMCwicHVycG9zZSI6InByb2JlIn0.dl5l9aqtM2XMNfpIKnUirdYSh0XT53BGm3AhW8ZvAodHtFz-rZYarQZUu6o84V-9Zpl0G_m22ou4CiXCChr8AQ";
pub const GOLDEN_BROKER: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJFZERTQSIsImtpZCI6ImdvbGRlbi0xIn0.eyJzdWIiOiJwIiwid29ya2xvYWQiOiJ3IiwiY3JlZHMiOlsiYzEiXSwiZXhwIjo0MTAyNDQ0ODAwLCJ0eXAiOiJicm9rZXIifQ.76lAb59xroYRRU0JyAa8Sd1Vn_VGz1084ORs6Ynah7GUkYr3kPPO7H0n5eu3sG6gfnJFPEeas7tutxTZAtb0CA";

// The decoded payloads, for readers (the tests assert the token bytes and the verified claims).
pub const GOLDEN_FULL_PAYLOAD: &str = r#"{"typ":"identity","aud":"cap-golden","sub":"11111111-2222-3333-4444-555555555555","channel_instance":"signal-main","conversation_ref":"conv-1","exp":4102444800,"channel_verified":true,"channel_trust":"verified","username":"alice","email":"alice@example.test","groups":[{"name":"ops","source":"local"}],"conversation_kind":"group","purpose":"task_event"}"#;
pub const GOLDEN_PROBE_PAYLOAD: &str = r#"{"typ":"identity","aud":"cap-golden","sub":"kubeclaw-probe","channel_instance":"kubeclaw-probe","conversation_ref":"kubeclaw-probe","exp":4102444800,"purpose":"probe"}"#;
pub const GOLDEN_BROKER_PAYLOAD: &str =
    r#"{"sub":"p","workload":"w","creds":["c1"],"exp":4102444800,"typ":"broker"}"#;

#[test]
fn verify_identity_reads_the_golden_tokens() {
    let ring = KeyRing::from_json(GOLDEN_KEYRING_JSON).unwrap();
    let keys = ring.verifying_only();

    let full = keys.verify_identity(GOLDEN_FULL, GOLDEN_AUDIENCE).unwrap();
    assert_eq!(full.principal, "11111111-2222-3333-4444-555555555555");
    assert_eq!(full.channel_instance, "signal-main");
    assert_eq!(full.conversation_ref, "conv-1");
    assert_eq!(full.channel_verified, Some(true));
    assert_eq!(full.channel_trust.as_deref(), Some("verified"));
    assert_eq!(full.username.as_deref(), Some("alice"));
    assert_eq!(full.email, Some(Some("alice@example.test".to_string())));
    assert_eq!(full.groups, Some(vec![GroupClaim::new("ops", "local")]));
    assert_eq!(full.conversation_kind.as_deref(), Some("group"));
    assert_eq!(full.purpose.as_deref(), Some("task_event"));
    assert!(keys.verify_task_event(GOLDEN_FULL, GOLDEN_AUDIENCE).is_ok());

    let probe = keys.verify_identity(GOLDEN_PROBE, GOLDEN_AUDIENCE).unwrap();
    assert_eq!(probe.principal, "kubeclaw-probe");
    assert_eq!(probe.purpose.as_deref(), Some("probe"));
    assert_eq!(probe.groups, None);
    assert!(keys.verify_probe(GOLDEN_PROBE, GOLDEN_AUDIENCE).is_ok());
    assert!(keys.verify_call(GOLDEN_PROBE, GOLDEN_AUDIENCE).is_err());

    // The broker token is not an identity token.
    assert!(keys
        .verify_identity(GOLDEN_BROKER, GOLDEN_AUDIENCE)
        .is_err());
    // The same key as raw bytes (RFC 8032 test vector 1): `from_public_keys` reads the golden token too.
    let raw: [u8; 32] = [
        0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7, 0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07,
        0x3a, 0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25, 0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07,
        0x51, 0x1a,
    ];
    let from_raw = VerifyingKeyRing::from_public_keys([("golden-1".to_string(), raw)]);
    assert!(from_raw
        .verify_identity(GOLDEN_PROBE, GOLDEN_AUDIENCE)
        .is_ok());
}

#[test]
fn the_sdk_signer_reproduces_the_golden_bytes() {
    let ring = KeyRing::from_json(GOLDEN_KEYRING_JSON).unwrap();
    let full = IdentityTokenClaims {
        typ: "identity".to_string(),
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
    };
    assert_eq!(ring.sign(&full).unwrap(), GOLDEN_FULL);
    let probe = IdentityTokenClaims {
        typ: "identity".to_string(),
        aud: GOLDEN_AUDIENCE.to_string(),
        sub: "kubeclaw-probe".to_string(),
        channel_instance: "kubeclaw-probe".to_string(),
        conversation_ref: "kubeclaw-probe".to_string(),
        exp: GOLDEN_EXP,
        channel_verified: None,
        channel_trust: None,
        username: None,
        email: None,
        groups: None,
        conversation_kind: None,
        purpose: Some("probe".to_string()),
    };
    assert_eq!(ring.sign(&probe).unwrap(), GOLDEN_PROBE);
}
