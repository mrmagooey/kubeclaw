//! Identity-token tests moved from `kubeclaw-broker`'s `token` module (they need only SDK items).
#![cfg(feature = "mint")]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use kubeclaw_capability_sdk::*;
use serde::{Deserialize, Serialize};

const TYP_BROKER: &str = "broker";

/// Pinned JWKS vector: RFC 8032 test-vector public keys (the first is also RFC 8037's example key).
#[test]
fn jwks_pinned_vector_two_keys_in_kid_order() {
    let ring: VerifyingKeyRing = serde_json::from_value(serde_json::json!({
        "verifying_keys": {
            "k2": "PUAXw-hDiVqStwqnTRt-vJyYLM8uxJaMwM1V8Sr0Zgw",
            "k1": "11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo"
        }
    }))
    .unwrap();
    assert_eq!(
        ring.to_jwks(),
        serde_json::json!({"keys": [
            {"kty":"OKP","crv":"Ed25519","kid":"k1","x":"11qYAYKxCrfVS_7TyWQHOg7hcvPapiMlrwIaaPcHURo","use":"sig","alg":"EdDSA"},
            {"kty":"OKP","crv":"Ed25519","kid":"k2","x":"PUAXw-hDiVqStwqnTRt-vJyYLM8uxJaMwM1V8Sr0Zgw","use":"sig","alg":"EdDSA"}
        ]})
    );
}

#[test]
fn an_identity_token_minted_for_one_capability_is_rejected_by_another() {
    let ring = KeyRing::generate("k1");
    let for_rag = ring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
        .unwrap();
    let vonly = ring.verifying_only();
    // Positive control.
    assert!(vonly.verify_identity(&for_rag, "rag").is_ok());
    // Replay against a different capability.
    assert!(
        vonly.verify_identity(&for_rag, "transcribe").is_err(),
        "capability 'transcribe' must reject a token minted for 'rag'"
    );
}

#[test]
fn the_verify_only_ring_carries_no_signing_key() {
    let ring = KeyRing::generate("k1");
    let vonly = ring.verifying_only();
    let json = serde_json::to_string(&vonly).unwrap();
    // The serialised form is what actually reaches a capability.
    assert!(
        !json.contains("signing"),
        "verify-only material must not serialise any signing key: {json}"
    );
    // Positive control: it can still verify, so the assertion above is not
    // passing merely because the ring is empty.
    let tok = ring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
        .unwrap();
    assert!(vonly.verify_identity(&tok, "rag").is_ok());
}

#[test]
fn an_expired_identity_token_is_rejected() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(0))
        .unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let vonly = ring.verifying_only();
    assert!(
        vonly.verify_identity(&tok, "rag").is_err(),
        "expiry must be enforced"
    );
    // Positive control: a fresh token for the same audience verifies.
    let fresh = ring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
        .unwrap();
    assert!(vonly.verify_identity(&fresh, "rag").is_ok());
}

#[test]
fn identity_claims_round_trip_the_pinned_context() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity("alice", "chan-1", "conv-7", "rag", Duration::from_secs(60))
        .unwrap();
    let claims = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
    assert_eq!(claims.principal, "alice");
    assert_eq!(claims.channel_instance, "chan-1");
    assert_eq!(claims.conversation_ref, "conv-7");
}

#[test]
fn a_typ_flipped_but_otherwise_well_formed_identity_token_is_rejected() {
    // `a_broker_token_cannot_be_used_as_an_identity_token` above is
    // actually caught by a structural mismatch — a real broker `Claims`
    // has no `aud`/`channel_instance`/`conversation_ref`, so decoding it
    // as `IdentityTokenClaims` fails before the `typ` comparison ever
    // runs. That test alone can't prove the `typ` check does anything;
    // confirmed by commenting the check out during review, which left
    // every existing test green. This test builds a token with the
    // exact `IdentityTokenClaims` shape, correctly signed, with only
    // `typ` wrong — so only the `typ` check can catch it.
    let ring = KeyRing::generate("k1");
    let exp = KeyRing::expiry_secs(Duration::from_secs(60)).unwrap();
    let forged = ring
        .sign(&IdentityTokenClaims {
            typ: TYP_BROKER.to_string(),
            aud: "rag".to_string(),
            sub: "alice".to_string(),
            channel_instance: "chan-1".to_string(),
            conversation_ref: "conv-1".to_string(),
            exp,
            channel_verified: None,
            channel_trust: None,
            username: None,
            email: None,
            groups: None,
            conversation_kind: None,
            purpose: None,
        })
        .unwrap();
    assert!(
        ring.verifying_only()
            .verify_identity(&forged, "rag")
            .is_err(),
        "a correctly-shaped, correctly-signed token with typ=\"broker\" must still be rejected"
    );
    // Positive control: the identical shape with typ="identity" (i.e.
    // what mint_identity actually produces) verifies fine.
    let genuine = ring
        .mint_identity("alice", "chan-1", "conv-1", "rag", Duration::from_secs(60))
        .unwrap();
    assert!(ring
        .verifying_only()
        .verify_identity(&genuine, "rag")
        .is_ok());
}

fn payload_json(token: &str) -> serde_json::Value {
    let p = token
        .split('.')
        .nth(1)
        .expect("a compact JWS has three parts");
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(p).expect("base64url payload"))
        .expect("JSON payload")
}

#[test]
fn identity_token_conversation_kind_roundtrips_and_is_absent_when_not_declared() {
    let ring = KeyRing::generate("k1");
    for kind in ["direct", "group"] {
        let with = principal_claims_with(|c| {
            c.channel_verified = Some(true);
            c.conversation_kind = Some(kind.into());
        });
        let tok = ring
            .mint_identity_with("p", "chan", "conv", "echo", &with, Duration::from_secs(60))
            .unwrap();
        assert_eq!(payload_json(&tok)["conversation_kind"], kind);
        let c = ring.verifying_only().verify_identity(&tok, "echo").unwrap();
        assert_eq!(c.conversation_kind.as_deref(), Some(kind));
    }
    // Positive control above; now: not declared = not serialised at all, and reads back None.
    let without = principal_claims_with(|c| {
        c.channel_verified = Some(true);
    });
    let tok = ring
        .mint_identity_with(
            "p",
            "chan",
            "conv",
            "echo",
            &without,
            Duration::from_secs(60),
        )
        .unwrap();
    assert!(payload_json(&tok).get("conversation_kind").is_none());
    assert_eq!(
        ring.verifying_only()
            .verify_identity(&tok, "echo")
            .unwrap()
            .conversation_kind,
        None
    );
}

#[test]
fn names_lists_conversation_kind_after_groups() {
    let c = principal_claims_with(|c| {
        c.channel_verified = Some(true);
        c.groups = Some(vec![]);
        c.conversation_kind = Some("group".into());
    });
    assert_eq!(
        c.names(),
        vec!["channel_verified", "groups", "conversation_kind"]
    );
    assert_eq!(
        principal_claims_with(|c| {
            c.conversation_kind = Some("direct".into());
        })
        .names(),
        vec!["conversation_kind"]
    );
}

#[test]
fn channel_trust_round_trips_and_is_absent_from_the_payload_when_none() {
    let ring = KeyRing::generate("k1");
    let with = principal_claims_with(|c| {
        c.channel_verified = Some(false);
        c.channel_trust = Some("attested".into());
    });
    let tok = ring
        .mint_identity_with("p", "chan", "conv", "echo", &with, Duration::from_secs(60))
        .unwrap();
    assert_eq!(payload_json(&tok)["channel_trust"], "attested");
    let c = ring.verifying_only().verify_identity(&tok, "echo").unwrap();
    assert_eq!(
        (c.channel_verified, c.channel_trust.as_deref()),
        (Some(false), Some("attested"))
    );
    // Positive control: when None the key is not serialised at all.
    let without = principal_claims_with(|c| {
        c.channel_verified = Some(true);
    });
    let tok = ring
        .mint_identity_with(
            "p",
            "chan",
            "conv",
            "echo",
            &without,
            Duration::from_secs(60),
        )
        .unwrap();
    assert!(payload_json(&tok).get("channel_trust").is_none());
    assert_eq!(
        ring.verifying_only()
            .verify_identity(&tok, "echo")
            .unwrap()
            .channel_trust,
        None
    );
}

#[test]
fn names_lists_channel_trust_right_after_channel_verified() {
    let c = principal_claims_with(|c| {
        c.channel_verified = Some(false);
        c.channel_trust = Some("unverified".into());
        c.username = Some("u".into());
    });
    assert_eq!(
        c.names(),
        vec!["channel_verified", "channel_trust", "username"]
    );
    assert_eq!(
        principal_claims_with(|c| {
            c.channel_trust = Some("x".into());
        })
        .names(),
        vec!["channel_trust"]
    );
}

#[test]
fn every_principal_claim_round_trips_through_mint_and_verify() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity_with(
            "alice-id",
            "chan-1",
            "conv-7",
            "rag",
            &all_claims(),
            Duration::from_secs(60),
        )
        .unwrap();
    let c = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
    assert_eq!(c.principal, "alice-id");
    assert_eq!(c.channel_instance, "chan-1");
    assert_eq!(c.conversation_ref, "conv-7");
    assert_eq!(c.channel_verified, Some(true));
    assert_eq!(c.username.as_deref(), Some("alice"));
    assert_eq!(c.email, Some(Some("alice@example.com".to_string())));
    assert_eq!(
        c.groups,
        Some(vec![
            GroupClaim::new("authors", "local"),
            GroupClaim::new("authors", "oidc:https://idp.example"),
        ])
    );
}

#[test]
fn absent_empty_and_null_survive_as_three_distinct_states() {
    let ring = KeyRing::generate("k1");
    let vonly = ring.verifying_only();
    // declared, nothing to disclose: email null, groups []
    let declared_empty = principal_claims_with(|c| {
        c.channel_verified = Some(true);
        c.channel_trust = None;
        c.username = None;
        c.email = Some(None);
        c.groups = Some(vec![]);
        c.conversation_kind = None;
    });
    let tok = ring
        .mint_identity_with(
            "p",
            "c",
            "r",
            "rag",
            &declared_empty,
            Duration::from_secs(60),
        )
        .unwrap();
    let wire = payload_json(&tok);
    assert!(
        wire.get("email").is_some_and(|v| v.is_null()),
        "email: null on the wire: {wire}"
    );
    assert_eq!(wire["groups"], serde_json::json!([]));
    assert!(
        wire.get("username").is_none(),
        "undeclared username is omitted: {wire}"
    );
    let c = vonly.verify_identity(&tok, "rag").unwrap();
    assert_eq!(c.email, Some(None), "declared, no email on record");
    assert_eq!(c.groups, Some(vec![]), "declared, no memberships");
    assert_eq!(c.username, None, "not disclosed");
    // not declared at all: every member omitted, every field None
    let tok = ring
        .mint_identity_with(
            "p",
            "c",
            "r",
            "rag",
            &PrincipalClaims::default(),
            Duration::from_secs(60),
        )
        .unwrap();
    let wire = payload_json(&tok);
    for k in [
        "channel_verified",
        "channel_trust",
        "username",
        "email",
        "groups",
        "conversation_kind",
    ] {
        assert!(
            wire.get(k).is_none(),
            "{k} must be omitted when absent: {wire}"
        );
    }
    let c = vonly.verify_identity(&tok, "rag").unwrap();
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (None, None, None, None)
    );
}

#[test]
fn mint_identity_is_claim_free_and_matches_mint_identity_with_the_default() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity("p", "c", "r", "rag", Duration::from_secs(60))
        .unwrap();
    let wire = payload_json(&tok);
    for k in [
        "channel_verified",
        "channel_trust",
        "username",
        "email",
        "groups",
        "conversation_kind",
    ] {
        assert!(
            wire.get(k).is_none(),
            "listing-style token must carry no {k}: {wire}"
        );
    }
    // positive control: the same inputs WITH claims do carry them
    let with = ring
        .mint_identity_with("p", "c", "r", "rag", &all_claims(), Duration::from_secs(60))
        .unwrap();
    assert!(payload_json(&with).get("groups").is_some());
}

#[test]
fn an_old_shape_token_still_verifies_with_every_new_claim_absent() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .sign(&OldShape {
            typ: TYP_IDENTITY.to_string(),
            aud: "rag".to_string(),
            sub: "alice".to_string(),
            channel_instance: "chan-1".to_string(),
            conversation_ref: "conv-1".to_string(),
            exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
        })
        .unwrap();
    let c = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
    assert_eq!(c.principal, "alice");
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (None, None, None, None)
    );
}

#[test]
fn unknown_extra_claims_do_not_break_verification() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .sign(&FutureShape {
            typ: TYP_IDENTITY.to_string(),
            aud: "rag".to_string(),
            sub: "alice".to_string(),
            channel_instance: "c".to_string(),
            conversation_ref: "r".to_string(),
            exp: KeyRing::expiry_secs(Duration::from_secs(60)).unwrap(),
            some_future_claim: vec![1, 2, 3],
        })
        .unwrap();
    assert!(ring.verifying_only().verify_identity(&tok, "rag").is_ok());
}

#[test]
fn one_token_with_every_claim_is_readable_by_an_old_verifier_and_fully_by_the_new_one() {
    // The SAME token: what a pre-claims verifier (no `deny_unknown_fields`) sees AND what the
    // new verifier returns, so this fails if `mint_identity_with` drops any claim.
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity_with("p", "c", "r", "rag", &all_claims(), Duration::from_secs(60))
        .unwrap();
    let old: OldVerifierView = serde_json::from_value(payload_json(&tok)).unwrap();
    assert_eq!((old.sub.as_str(), old.aud.as_str()), ("p", "rag"));
    let new = ring.verifying_only().verify_identity(&tok, "rag").unwrap();
    assert_eq!(new.channel_verified, Some(true));
    assert_eq!(new.username.as_deref(), Some("alice"));
    assert_eq!(new.email, Some(Some("alice@example.com".to_string())));
    assert_eq!(new.groups.as_ref().map(Vec::len), Some(2));
}

#[test]
fn the_claim_names_list_follows_the_documented_order_and_only_what_is_present() {
    assert_eq!(
        all_claims().names(),
        vec![
            "channel_verified",
            "channel_trust",
            "username",
            "email",
            "groups"
        ]
    );
    assert_eq!(PrincipalClaims::default().names(), Vec::<&str>::new());
    let only_flag = principal_claims_with(|c| {
        c.channel_verified = Some(false);
    });
    assert_eq!(only_flag.names(), vec!["channel_verified"]);
    let declared_empty = principal_claims_with(|c| {
        c.email = Some(None);
        c.groups = Some(vec![]);
    });
    assert_eq!(
        declared_empty.names(),
        vec!["email", "groups"],
        "null and [] still count as disclosed names"
    );
}

#[test]
fn a_probe_identity_verifies_for_its_audience_and_carries_the_probe_claims() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_probe_identity("docs", Duration::from_secs(10))
        .unwrap();
    let c = ring.verifying_only().verify_identity(&tok, "docs").unwrap();
    assert_eq!(c.principal, "kubeclaw-probe");
    assert_eq!(c.purpose.as_deref(), Some("probe"));
    assert_eq!(
        (c.channel_instance.as_str(), c.conversation_ref.as_str()),
        (PROBE_SUBJECT, PROBE_SUBJECT)
    );
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (None, None, None, None),
        "no G1 claims on a probe token (clarification (d))"
    );
    assert!(
        ring.verifying_only()
            .verify_identity(&tok, "other")
            .is_err(),
        "audience-pinned: no cross-capability replay"
    );
}

#[test]
fn ordinary_identity_tokens_carry_no_purpose_member_and_a_probe_token_does() {
    let ring = KeyRing::generate("k1");
    let plain = ring
        .mint_identity("p", "c", "r", "docs", Duration::from_secs(60))
        .unwrap();
    let with = ring
        .mint_identity_with(
            "p",
            "c",
            "r",
            "docs",
            &all_claims(),
            Duration::from_secs(60),
        )
        .unwrap();
    for t in [&plain, &with] {
        assert!(
            payload_json(t).get("purpose").is_none(),
            "wire bytes of existing mints are unchanged"
        );
        assert_eq!(
            ring.verifying_only()
                .verify_identity(t, "docs")
                .unwrap()
                .purpose,
            None
        );
    }
    let probe = ring
        .mint_probe_identity("docs", Duration::from_secs(10))
        .unwrap();
    assert_eq!(payload_json(&probe)["purpose"], "probe");
}

#[test]
fn an_old_verifier_view_reads_a_probe_token_and_its_ttl_is_honoured() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_probe_identity("docs", Duration::from_secs(10))
        .unwrap();
    let old: OldVerifierView = serde_json::from_value(payload_json(&tok)).unwrap();
    assert_eq!(
        (old.sub.as_str(), old.aud.as_str()),
        (PROBE_SUBJECT, "docs")
    );
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (old.exp - now - 10).abs() <= 2,
        "exp is now + the ttl: {}",
        old.exp - now
    );
}

#[test]
fn a_task_event_identity_carries_the_principal_the_purpose_and_an_empty_conversation_ref() {
    let ring = KeyRing::generate("k1");
    let claims = principal_claims_with(|c| {
        c.channel_verified = Some(true);
        c.channel_trust = Some("verified".into());
        c.email = Some(Some("alice@example.com".into()));
    });
    let p = "0b9a1f9e-1c5e-4d52-9a3e-7f1d2c3b4a5d";
    let tok = ring
        .mint_identity_with_purpose(
            p,
            "http-1",
            "",
            "notifier",
            &claims,
            Some(TASK_EVENT_PURPOSE),
            Duration::from_secs(60),
        )
        .unwrap();
    let c = ring
        .verifying_only()
        .verify_identity(&tok, "notifier")
        .expect("an empty conversation_ref verifies");
    assert_eq!(TASK_EVENT_PURPOSE, "task_event");
    assert_eq!(c.purpose.as_deref(), Some("task_event"));
    assert_eq!(
        (
            c.principal.as_str(),
            c.channel_instance.as_str(),
            c.conversation_ref.as_str()
        ),
        (p, "http-1", "")
    );
    assert_eq!(
        (c.channel_verified, c.email.clone()),
        (Some(true), Some(Some("alice@example.com".to_string())))
    );
    assert_eq!(payload_json(&tok)["purpose"], "task_event");
    assert_eq!(payload_json(&tok)["conversation_ref"], "");
    // distinct from the other two purposes, and audience-pinned
    assert_ne!(TASK_EVENT_PURPOSE, LIFECYCLE_PURPOSE);
    assert_ne!(TASK_EVENT_PURPOSE, PROBE_PURPOSE);
    assert!(
        ring.verifying_only()
            .verify_identity(&tok, "other")
            .is_err(),
        "no cross-capability replay"
    );
    let exp = payload_json(&tok)["exp"].as_i64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (exp - now - 60).abs() <= 2,
        "exp is now + the ttl: {}",
        exp - now
    );
}

#[test]
fn a_purposeless_mint_is_byte_for_byte_the_old_mint_and_carries_no_purpose_member() {
    let ring = KeyRing::generate("k1");
    let none = ring
        .mint_identity_with_purpose(
            "p",
            "c",
            "r",
            "docs",
            &PrincipalClaims::default(),
            None,
            Duration::from_secs(60),
        )
        .unwrap();
    assert!(
        payload_json(&none).get("purpose").is_none(),
        "ordinary tokens carry no purpose"
    );
    let c = ring
        .verifying_only()
        .verify_identity(&none, "docs")
        .unwrap();
    assert_eq!(c.purpose, None);
    // control: the old entry point still yields the same shape
    let old = ring
        .mint_identity_with(
            "p",
            "c",
            "r",
            "docs",
            &PrincipalClaims::default(),
            Duration::from_secs(60),
        )
        .unwrap();
    let (a, b) = (payload_json(&none), payload_json(&old));
    for k in ["typ", "aud", "sub", "channel_instance", "conversation_ref"] {
        assert_eq!(a[k], b[k], "{k}");
    }
}

#[test]
fn a_lifecycle_identity_carries_the_lifecycle_claims_and_no_principal() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_lifecycle_identity("docs", Duration::from_secs(60))
        .unwrap();
    let c = ring.verifying_only().verify_identity(&tok, "docs").unwrap();
    assert_eq!(LIFECYCLE_SUBJECT, "kubeclaw-lifecycle");
    assert_eq!(LIFECYCLE_PURPOSE, "lifecycle");
    assert_ne!(LIFECYCLE_PURPOSE, PROBE_PURPOSE);
    assert_eq!(c.principal, LIFECYCLE_SUBJECT);
    assert!(
        uuid::Uuid::parse_str(&c.principal).is_err(),
        "the subject must not be a UUID: no PrincipalId can equal it and the gateway's Uuid::parse_str on `sub` fails closed"
    );
    assert_eq!(c.purpose.as_deref(), Some("lifecycle"));
    assert_eq!(
        (c.channel_instance.as_str(), c.conversation_ref.as_str()),
        (LIFECYCLE_SUBJECT, LIFECYCLE_SUBJECT)
    );
    assert_eq!(
        (c.channel_verified, c.username, c.email, c.groups),
        (None, None, None, None),
        "no principal claims on a lifecycle token"
    );
    assert!(c.channel_trust.is_none());
}

#[test]
fn an_other_typ_identity_shaped_token_has_the_right_aud_and_is_refused_only_for_its_typ() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_identity_with_other_typ(TYP_BROKER, "p", "docs", Duration::from_secs(60))
        .unwrap();
    let p = payload_json(&tok);
    assert_eq!(
        (p["typ"].as_str(), p["aud"].as_str()),
        (Some("broker"), Some("docs"))
    );
    let err = ring
        .verifying_only()
        .verify_identity(&tok, "docs")
        .unwrap_err()
        .to_string();
    assert!(err.contains("typ"), "refused for typ, not aud: {err}");
    assert!(ring
        .mint_identity_with_other_typ(TYP_IDENTITY, "p", "docs", Duration::from_secs(60))
        .is_err());
}

#[test]
fn a_lifecycle_identity_is_audience_pinned_and_lives_exactly_its_ttl() {
    let ring = KeyRing::generate("k1");
    let tok = ring
        .mint_lifecycle_identity("docs", Duration::from_secs(60))
        .unwrap();
    assert!(
        ring.verifying_only()
            .verify_identity(&tok, "other")
            .is_err(),
        "no cross-capability replay"
    );
    let exp = payload_json(&tok)["exp"].as_i64().unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    assert!(
        (exp - now - 60).abs() <= 2,
        "exp is now + 60: {}",
        exp - now
    );
    assert_eq!(payload_json(&tok)["purpose"], "lifecycle");
    assert_eq!(payload_json(&tok)["sub"], "kubeclaw-lifecycle");
}

#[derive(Serialize)]
struct OldShape {
    typ: String,
    aud: String,
    sub: String,
    channel_instance: String,
    conversation_ref: String,
    exp: i64,
}

#[derive(Serialize)]
struct FutureShape {
    typ: String,
    aud: String,
    sub: String,
    channel_instance: String,
    conversation_ref: String,
    exp: i64,
    some_future_claim: Vec<u8>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct OldVerifierView {
    typ: String,
    aud: String,
    sub: String,
    channel_instance: String,
    conversation_ref: String,
    exp: i64,
}

fn all_claims() -> PrincipalClaims {
    principal_claims_with(|c| {
        c.channel_verified = Some(true);
        c.channel_trust = Some("verified".to_string());
        c.username = Some("alice".to_string());
        c.email = Some(Some("alice@example.com".to_string()));
        c.groups = Some(vec![
            GroupClaim::new("authors", "local"),
            GroupClaim::new("authors", "oidc:https://idp.example"),
        ]);
        c.conversation_kind = None;
    })
}

/// `PrincipalClaims` is `#[non_exhaustive]`: build one from the default by assigning fields.
fn principal_claims_with(f: impl FnOnce(&mut PrincipalClaims)) -> PrincipalClaims {
    let mut c = PrincipalClaims::default();
    f(&mut c);
    c
}
