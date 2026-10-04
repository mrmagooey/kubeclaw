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
