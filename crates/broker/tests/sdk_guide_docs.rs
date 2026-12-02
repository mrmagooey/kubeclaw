//! The capability author guide's identity-token claims table and pinned test vector against the SDK. These tests read
//! `docs/capability-author-guide.md`, which is not part of the packaged `kubeclaw-capability-sdk` crate, so they live here (the
//! broker depends on the SDK) and not in the SDK's own test suite.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::SigningKey;
use kubeclaw_capability_sdk::*;

const GUIDE: &str = include_str!("../../../docs/capability-author-guide.md");

/// The text of the guide's `### <heading>` subsection, up to the next heading.
fn guide_subsection(heading: &str) -> &'static str {
    let marker = format!("### {heading}\n");
    let start = GUIDE
        .find(&marker)
        .unwrap_or_else(|| panic!("guide has no '### {heading}' subsection"))
        + marker.len();
    let rest = &GUIDE[start..];
    let end = rest.find("\n#").unwrap_or(rest.len());
    &rest[..end]
}

/// `(claim name, required?)` for every row of the guide's wire-claims table.
fn documented_claims() -> Vec<(String, bool)> {
    guide_subsection("Identity token claims on the wire")
        .lines()
        .filter_map(|l| {
            let cells: Vec<&str> = l.split('|').map(str::trim).collect();
            let name = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
            Some((name.to_string(), cells.get(3)?.starts_with("yes")))
        })
        .collect()
}

/// `label: value` lines from the guide's pinned vector.
fn vector_field(label: &str) -> String {
    let prefix = format!("{label}: ");
    guide_subsection("Pinned test vector")
        .lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("pinned vector has no '{label}' line"))
        .trim()
        .to_string()
}

fn wire_claims_full() -> IdentityTokenClaims {
    IdentityTokenClaims {
        typ: TYP_IDENTITY.into(),
        aud: "echo".into(),
        sub: "0b0e5a52-9c5e-4c0e-8a53-6f3c2f1d7a11".into(),
        channel_instance: "web-1".into(),
        conversation_ref: "conv-42".into(),
        exp: 4102444800,
        channel_verified: Some(true),
        channel_trust: Some("verified".into()),
        username: Some("alice".into()),
        email: Some(Some("alice@example.com".into())),
        groups: Some(vec![GroupClaim::new("staff", "local")]),
        conversation_kind: Some("direct".into()),
        purpose: Some("probe".into()),
    }
}

fn keys_of(c: &IdentityTokenClaims) -> std::collections::BTreeSet<String> {
    serde_json::to_value(c)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect()
}

#[test]
fn the_guides_claim_table_lists_exactly_the_serialized_identity_claims() {
    let mut minimal = wire_claims_full();
    minimal.channel_verified = None;
    minimal.channel_trust = None;
    minimal.username = None;
    minimal.email = None;
    minimal.groups = None;
    minimal.conversation_kind = None;
    minimal.purpose = None;
    let required = keys_of(&minimal);
    let all = keys_of(&wire_claims_full());
    // Positive control: the probe can see an optional claim, so an empty difference would be a real finding.
    assert!(all.len() > required.len());

    let doc = documented_claims();
    let doc_all: std::collections::BTreeSet<String> = doc.iter().map(|(n, _)| n.clone()).collect();
    let doc_required: std::collections::BTreeSet<String> = doc
        .iter()
        .filter(|(_, r)| *r)
        .map(|(n, _)| n.clone())
        .collect();
    assert_eq!(
        doc_all, all,
        "the guide's claim table drifted from IdentityTokenClaims"
    );
    assert_eq!(
        doc_required, required,
        "the guide's required/optional column drifted"
    );
    // The post-verification Rust field name is not a wire claim.
    assert!(!doc_all.contains("principal"));
    assert!(!doc_all.contains("iat") && !doc_all.contains("nbf"));
}

#[test]
fn the_guides_pinned_vector_verifies_and_is_reproducible() {
    let seed: [u8; 32] = URL_SAFE_NO_PAD
        .decode(vector_field("seed (base64url)"))
        .unwrap()
        .try_into()
        .unwrap();
    let kid = vector_field("kid");
    let public = vector_field("public key (base64url)");
    let token = vector_field("token");
    assert_eq!(
        URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes()),
        public,
        "the documented public key is not the documented seed's"
    );

    let ring: VerifyingKeyRing =
        serde_json::from_value(serde_json::json!({ "verifying_keys": { kid.clone(): public } }))
            .unwrap();
    let verified = ring
        .verify_identity(&token, "echo")
        .expect("the documented token must verify");
    assert_eq!(verified.principal, "0b0e5a52-9c5e-4c0e-8a53-6f3c2f1d7a11");
    assert_eq!(verified.channel_instance, "web-1");
    assert_eq!(verified.conversation_ref, "conv-42");
    assert_eq!(verified.channel_verified, Some(true));
    assert_eq!(verified.channel_trust.as_deref(), Some("verified"));
    assert_eq!(verified.username.as_deref(), Some("alice"));
    assert_eq!(verified.email, Some(Some("alice@example.com".to_string())));
    assert_eq!(
        verified.groups,
        Some(vec![GroupClaim::new("staff", "local")])
    );
    assert_eq!(verified.purpose, None);

    // Negative controls prove the verifier is actually looking: wrong audience, tampered payload.
    assert!(ring.verify_identity(&token, "other").is_err());
    let mut parts: Vec<String> = token.split('.').map(str::to_string).collect();
    parts[1] = URL_SAFE_NO_PAD.encode(br#"{"typ":"identity","aud":"echo","sub":"x","channel_instance":"","conversation_ref":"","exp":4102444800}"#);
    assert!(ring.verify_identity(&parts.join("."), "echo").is_err());

    // The documented claims JSON is the token's payload, and signing it with the documented seed gives the
    // documented token byte for byte (Ed25519 is deterministic).
    let documented: serde_json::Value = serde_json::from_str(&vector_field("claims")).unwrap();
    let payload: serde_json::Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(documented, payload);
    let header: serde_json::Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').next().unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        header,
        serde_json::from_str::<serde_json::Value>(&vector_field("header")).unwrap()
    );
    let ring = KeyRing::from_json(
        &serde_json::json!({
            "active_kid": kid,
            "signing_key_seed": URL_SAFE_NO_PAD.encode(seed),
            "verifying_keys": { kid.clone(): vector_field("public key (base64url)") },
        })
        .to_string(),
    )
    .unwrap();
    let wire: IdentityTokenClaims = serde_json::from_value(documented).unwrap();
    assert_eq!(ring.sign(&wire).unwrap(), token);
}
