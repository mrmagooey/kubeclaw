//! `load_principal_attributes` (spec §4.1): one row per principal, memberships with their source.
use kubeclaw_store::identity::load_principal_attributes;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{add_member, insert_user};
use uuid::Uuid;

#[tokio::test]
async fn returns_username_email_status_and_every_membership_with_its_source() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "alice", Some("alice@example.com"), "active").await;
    add_member(&pool, u, "authors", "oidc:https://idp.example").await;
    add_member(&pool, u, "ops", "local").await;
    let a = load_principal_attributes(&pool, PrincipalId(u))
        .await
        .unwrap()
        .expect("exists");
    assert_eq!(
        (a.username.as_str(), a.email.as_deref(), a.status.as_str()),
        ("alice", Some("alice@example.com"), "active")
    );
    assert!(a.is_active());
    let mut groups = a.groups.clone();
    groups.sort();
    assert_eq!(
        groups,
        vec![
            (
                "authors".to_string(),
                "oidc:https://idp.example".to_string()
            ),
            ("ops".to_string(), "local".to_string()),
        ]
    );
}

#[tokio::test]
async fn a_user_with_no_groups_and_no_email_has_empty_collections_and_none() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let u = insert_user(&pool, "bob", None, "active").await;
    let a = load_principal_attributes(&pool, PrincipalId(u))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.email, None);
    assert!(
        a.groups.is_empty(),
        "LEFT JOIN with no rows must not produce a phantom group: {:?}",
        a.groups
    );
}

#[tokio::test]
async fn an_unknown_principal_is_none_and_a_disabled_one_is_returned_with_its_status() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    assert!(
        load_principal_attributes(&pool, PrincipalId(Uuid::new_v4()))
            .await
            .unwrap()
            .is_none()
    );
    let u = insert_user(&pool, "carol", Some("c@example.com"), "disabled").await;
    let a = load_principal_attributes(&pool, PrincipalId(u))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(a.status, "disabled");
    assert!(
        !a.is_active(),
        "the CALLER decides; the loader just reports the status"
    );
}

#[tokio::test]
async fn a_service_principal_has_its_svc_username_no_email_and_no_groups() {
    let (pool, _c) = kubeclaw_test_support::fresh_db().await;
    let sp = kubeclaw_store::identity::create_service_principal(&pool, "echo")
        .await
        .unwrap();
    let a = load_principal_attributes(&pool, PrincipalId(sp.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (a.username.as_str(), a.email, a.groups.len()),
        ("svc:echo", None, 0)
    );
}
