//! `IdentityClaimsDecl` decode, normal form and fail-closed DB decode (spec §3.2, §4.6).
use kubeclaw_store::registry::{identity_claims_from_db, GroupsForm, IdentityClaimsDecl};
use std::collections::BTreeSet;

fn decl(v: serde_json::Value) -> IdentityClaimsDecl {
    serde_json::from_value(v).expect("decl")
}
fn set(v: &[&str]) -> Option<BTreeSet<String>> {
    Some(v.iter().map(|s| s.to_string()).collect())
}

#[test]
fn the_normal_form_maps_every_groups_shape() {
    assert_eq!(decl(serde_json::json!({})).groups_form(), GroupsForm::None);
    assert_eq!(
        decl(serde_json::json!({"groups": false})).groups_form(),
        GroupsForm::None
    );
    assert_eq!(
        decl(serde_json::json!({"groups": true})).groups_form(),
        GroupsForm::All
    );
    assert_eq!(
        decl(serde_json::json!({"groups": {"prefixes": ["b", "a", "a"]}})).groups_form(),
        GroupsForm::Filtered {
            prefixes: set(&["a", "b"]),
            sources: None
        }
    );
    assert_eq!(
        decl(serde_json::json!({"groups": {"sources": ["local"]}})).groups_form(),
        GroupsForm::Filtered {
            prefixes: None,
            sources: set(&["local"])
        }
    );
    // An object with neither key never reaches the DB through the admin route; if it
    // does (seed, hand edit) it discloses NOTHING rather than everything.
    assert_eq!(
        decl(serde_json::json!({"groups": {}})).groups_form(),
        GroupsForm::None
    );
}

#[test]
fn is_empty_is_true_only_when_nothing_is_declared() {
    assert!(IdentityClaimsDecl::default().is_empty());
    assert!(
        decl(serde_json::json!({"username": false, "email": false, "groups": false})).is_empty()
    );
    assert!(!decl(serde_json::json!({"username": true})).is_empty());
    assert!(!decl(serde_json::json!({"email": true})).is_empty());
    assert!(!decl(serde_json::json!({"groups": true})).is_empty());
}

#[test]
fn a_declaration_round_trips_through_json_unchanged() {
    let v = serde_json::json!({"username": true, "email": false, "groups": {"prefixes": ["team-"], "sources": ["local"]}});
    assert_eq!(serde_json::to_value(decl(v.clone())).unwrap(), v);
    let flag = serde_json::json!({"username": false, "email": true, "groups": true});
    assert_eq!(serde_json::to_value(decl(flag.clone())).unwrap(), flag);
}

#[test]
fn sql_null_declares_nothing_and_a_malformed_value_fails_closed() {
    assert_eq!(identity_claims_from_db("tool", "t", None), None);
    let ok = identity_claims_from_db("tool", "t", Some(serde_json::json!({"username": true})));
    assert_eq!(ok.map(|d| d.username), Some(true));
    assert_eq!(
        identity_claims_from_db("tool", "t", Some(serde_json::json!("garbage"))),
        None
    );
    assert_eq!(
        identity_claims_from_db("tool", "t", Some(serde_json::json!({"typo": true}))),
        None
    );
    assert_eq!(
        identity_claims_from_db("tool", "t", Some(serde_json::Value::Null)),
        None
    );
}

#[test]
fn conversation_kind_parses_and_denies_unknown_keys_still() {
    let d = decl(serde_json::json!({"conversation_kind": true}));
    assert!(d.conversation_kind);
    assert!(!decl(serde_json::json!({})).conversation_kind, "absent = false");
    assert!(!decl(serde_json::json!({"conversation_kind": false})).conversation_kind);
    // deny_unknown_fields still holds (positive control above, then the refusal)
    assert!(serde_json::from_value::<IdentityClaimsDecl>(serde_json::json!({"conversation_kind": true, "status": true})).is_err());
    // a TRUE value round-trips (and a false one is not written: the existing round-trip tests stay byte-identical)
    let v = serde_json::json!({"username": false, "email": false, "conversation_kind": true});
    assert_eq!(serde_json::to_value(decl(v.clone())).unwrap(), v);
    let off = serde_json::to_value(decl(serde_json::json!({"username": true}))).unwrap();
    assert!(off.get("conversation_kind").is_none(), "false is omitted, so stored declarations of existing manifests do not change: {off}");
}

#[test]
fn is_empty_requires_no_conversation_kind() {
    assert!(IdentityClaimsDecl::default().is_empty());
    assert!(!decl(serde_json::json!({"conversation_kind": true})).is_empty(), "a kind-only declaration mints a token");
}

#[test]
fn reads_principal_attributes_ignores_conversation_kind() {
    assert!(!IdentityClaimsDecl::default().reads_principal_attributes());
    assert!(!decl(serde_json::json!({"conversation_kind": true})).reads_principal_attributes(), "a conversation fact needs no principal lookup");
    assert!(decl(serde_json::json!({"username": true})).reads_principal_attributes());
    assert!(decl(serde_json::json!({"email": true, "conversation_kind": true})).reads_principal_attributes());
    assert!(decl(serde_json::json!({"groups": true})).reads_principal_attributes());
    assert!(!decl(serde_json::json!({"groups": false})).reads_principal_attributes());
    assert!(!decl(serde_json::json!({"groups": {}})).reads_principal_attributes(), "an empty filter discloses nothing, so it reads nothing");
}
