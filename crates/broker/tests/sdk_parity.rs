//! Parity of the broker's tokens with the capability SDK's verifier (extension-SDK spec section 7, "Wire safety" 3): every
//! token the broker mints is handed to the SDK as a STRING, so only the wire format connects them. The SDK has no dependency
//! on the broker; this crate depends on the SDK, so the check lives here.

use std::time::Duration;

use kubeclaw_broker::token::SecretAdminVerify;
use kubeclaw_broker::{
    secret_admin_op_hash, CredentialId, DelegationClaims, DelegationMode, KeyRing,
    VerifyingKeyRing, TYP_BROKER, TYP_DELEGATION, TYP_IDENTITY, TYP_TUNNEL,
};
use kubeclaw_capability_sdk as sdk;

const AUD: &str = "cap";
const TTL: Duration = Duration::from_secs(60);

fn sdk_keys(ring: &KeyRing) -> sdk::VerifyingKeyRing {
    // The broker serves `/keys` as JSON; a capability reads it as the SDK type.
    let json = serde_json::to_string(&ring.verifying_only()).unwrap();
    serde_json::from_str(&json).unwrap()
}

fn text<T, E: std::fmt::Display>(r: Result<T, E>) -> String {
    match r {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.to_string(),
    }
}

fn delegation() -> DelegationClaims {
    DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
        sub: "11111111-1111-1111-1111-111111111111".to_string(),
        via: "capability:rag".to_string(),
        mode: DelegationMode::Turn,
        turn_id: Some("t-1".to_string()),
        channel_instance: Some("chan-1".to_string()),
        conversation_ref: Some("conv-1".to_string()),
        depth: 1,
        epoch: None,
        task_id: None,
        agent_run: None,
        guard_hops: None,
    }
}

#[test]
fn the_broker_and_the_sdk_share_one_verifying_key_ring_type() {
    fn takes_sdk(_: &sdk::VerifyingKeyRing) {}
    let ring = KeyRing::generate("k1");
    let broker_side: VerifyingKeyRing = ring.verifying_only();
    takes_sdk(&broker_side);
    // Both old paths resolve to the same items.
    let _: kubeclaw_broker::token::VerifyingKeyRing = broker_side;
    assert_eq!(kubeclaw_broker::TYP_IDENTITY, sdk::TYP_IDENTITY);
    assert_eq!(kubeclaw_broker::token::PROBE_PURPOSE, sdk::PROBE_PURPOSE);
    assert_eq!(kubeclaw_broker::LIFECYCLE_SUBJECT, sdk::LIFECYCLE_SUBJECT);
    assert_eq!(
        kubeclaw_broker::token::TASK_EVENT_PURPOSE,
        sdk::TASK_EVENT_PURPOSE
    );
    let _: kubeclaw_broker::GroupClaim = sdk::GroupClaim::new("g", "local");
    let _: Option<kubeclaw_broker::token::PrincipalClaims> = Some(sdk::PrincipalClaims::default());
}

#[test]
fn an_identity_token_minted_by_the_broker_verifies_in_the_sdk_with_every_claim() {
    let ring = KeyRing::generate("k1");
    let claims = principal_claims_with(|c| {
        c.channel_verified = Some(true);
        c.channel_trust = Some("verified".into());
        c.username = Some("alice".into());
        c.email = Some(None);
        c.groups = Some(vec![sdk::GroupClaim::new("ops", "local")]);
        c.conversation_kind = Some("group".into());
    });
    let token = ring
        .mint_identity_with("p", "ci", "cr", AUD, &claims, TTL)
        .unwrap();
    let got = sdk_keys(&ring).verify_identity(&token, AUD).unwrap();
    assert_eq!(got.principal, "p");
    assert_eq!(got.channel_trust.as_deref(), Some("verified"));
    assert_eq!(got.email, Some(None));
    assert_eq!(got.groups, claims.groups);
    assert_eq!(got.conversation_kind.as_deref(), Some("group"));
    // And the purposed mints reach the purpose-specific verifiers.
    let keys = sdk_keys(&ring);
    assert!(keys
        .verify_probe(&ring.mint_probe_identity(AUD, TTL).unwrap(), AUD)
        .is_ok());
    assert!(keys
        .verify_lifecycle(&ring.mint_lifecycle_identity(AUD, TTL).unwrap(), AUD)
        .is_ok());
    let task = ring
        .mint_identity_with_purpose(
            "p",
            "ci",
            "",
            AUD,
            &claims,
            Some(sdk::TASK_EVENT_PURPOSE),
            TTL,
        )
        .unwrap();
    assert!(keys.verify_task_event(&task, AUD).is_ok());
    assert!(keys.verify_call(&task, AUD).is_err());
}

#[test]
fn every_other_broker_token_kind_is_refused_by_the_sdk_with_the_typ_text() {
    let ring = KeyRing::generate("k1");
    let keys = sdk_keys(&ring);
    let creds = [CredentialId("c".to_string())];
    let op = secret_admin_op_hash("PUT", None, "k", None, Some("v"));

    // Each is audience-pinned to something else or absent, so the SDK stops at the first failing check; for the kinds that
    // carry no `aud` the failure is jsonwebtoken's missing-claim error, never an accepted identity.
    let broker = ring
        .mint(
            "w",
            "p",
            &creds,
            TTL,
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
        .unwrap();
    let tunnel = ring.mint_tunnel("w", "p", &creds, TTL).unwrap();
    let delegation_token = ring.mint_delegation(&delegation(), TTL).unwrap();
    let secret_admin = ring.mint_secret_admin(&op).unwrap();
    for (token, name) in [
        (&broker, "broker"),
        (&tunnel, "tunnel"),
        (&delegation_token, "delegation"),
        (&secret_admin, "secret-admin"),
    ] {
        assert!(
            keys.verify_identity(token, AUD).is_err(),
            "a {name} token must not verify as an identity token"
        );
    }

    // With the audience they ARE pinned to, the typ text is what refuses them (a delegation token carries one).
    let e = text(keys.verify_identity(&delegation_token, "kubeclaw-gateway"));
    assert_eq!(
        e,
        format!("token typ '{TYP_DELEGATION}' is not an identity token")
    );
    // The secret-admin wire struct has no `sub`, so the SDK decode fails before the typ check; refused either way.
    let e = text(keys.verify_identity(&secret_admin, "broker-internal"));
    assert!(e.contains("missing field"), "{e}");

    // Broker, tunnel and the others are not interchangeable with identity tokens the other way round either.
    let identity = ring.mint_identity("p", "ci", "cr", AUD, TTL).unwrap();
    assert!(ring.verify(&identity).is_err());
    assert!(ring.verify_tunnel(&identity).is_err());
    assert!(ring.verify_delegation(&identity).is_err());
    assert!(ring
        .verifying_only()
        .verify_secret_admin(&identity)
        .is_err());
    let _ = (TYP_BROKER, TYP_TUNNEL, TYP_IDENTITY);
}

#[test]
fn sdk_verify_identity_errors_are_the_documented_strings() {
    let ring = KeyRing::generate("k1");
    let keys = sdk_keys(&ring);
    let token = ring.mint_identity("p", "ci", "cr", AUD, TTL).unwrap();

    // unknown kid
    let other = KeyRing::generate("k2");
    let foreign = other.mint_identity("p", "ci", "cr", AUD, TTL).unwrap();
    assert_eq!(
        text(keys.verify_identity(&foreign, AUD)),
        "unknown signing key id: k2"
    );

    // wrong audience
    assert!(text(keys.verify_identity(&token, "someone-else")).contains("InvalidAudience"));

    // wrong typ
    let typed = ring
        .mint_identity_with_other_typ(TYP_BROKER, "p", AUD, TTL)
        .unwrap();
    assert_eq!(
        text(keys.verify_identity(&typed, AUD)),
        "token typ 'broker' is not an identity token"
    );

    // tampered payload
    let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
    let attacker = ring
        .mint_identity("attacker", "ci", "cr", AUD, TTL)
        .unwrap();
    parts[1] = attacker.split('.').nth(1).unwrap().to_string();
    assert!(text(keys.verify_identity(&parts.join("."), AUD)).contains("InvalidSignature"));

    // expired: a broker-side mint with an exp in the past is not an identity token, so use the SDK's own wire struct signed
    // through the broker ring's hidden signer.
    let expired = ring
        .sign(&sdk::IdentityTokenClaims {
            typ: TYP_IDENTITY.to_string(),
            aud: AUD.to_string(),
            sub: "p".to_string(),
            channel_instance: "ci".to_string(),
            conversation_ref: "cr".to_string(),
            exp: 1,
            channel_verified: None,
            channel_trust: None,
            username: None,
            email: None,
            groups: None,
            conversation_kind: None,
            purpose: None,
        })
        .unwrap();
    assert!(text(keys.verify_identity(&expired, AUD)).contains("ExpiredSignature"));
}

#[test]
fn the_keys_endpoint_json_reads_back_as_the_sdk_type_and_the_jwks_agree() {
    let mut ring = KeyRing::generate("k1");
    ring.rotate("k2");
    let broker_json = serde_json::to_value(ring.verifying_only()).unwrap();
    let parsed: sdk::VerifyingKeyRing = serde_json::from_value(broker_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed).unwrap(), broker_json);
    assert_eq!(parsed.to_jwks(), ring.verifying_only().to_jwks());
}

/// `sdk::PrincipalClaims` is `#[non_exhaustive]`: build one from the default by assigning fields.
fn principal_claims_with(f: impl FnOnce(&mut sdk::PrincipalClaims)) -> sdk::PrincipalClaims {
    let mut c = sdk::PrincipalClaims::default();
    f(&mut c);
    c
}
