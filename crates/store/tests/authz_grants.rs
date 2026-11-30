//! `kubeclaw_store::authz_grants` (the policy engine's loaders) and `rbac::user_active_status`. The policy crate's own
//! suites (crates/policy/tests) cover the decisions built on them.
use kubeclaw_store::authz_grants::{
    channel_ceiling_grants, channel_ceiling_role_override, channel_verification,
    named_role_permissions, user_and_group_grants,
};
use kubeclaw_test_support::fixtures::{add_member, grant_role_verb, insert_channel, insert_user};
use sqlx::PgPool;

async fn group_id(pool: &PgPool, name: &str) -> String {
    sqlx::query_scalar(r#"SELECT id::text FROM "group" WHERE name = $1"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn sorted(mut v: Vec<(String, String)>) -> Vec<(String, String)> {
    v.sort();
    v
}

fn rows(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(v, r)| (v.to_string(), r.to_string()))
        .collect()
}

#[tokio::test]
async fn user_and_group_grants_is_the_union_of_direct_and_group_bindings() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let direct = insert_user(&pool, "direct", None, "active").await;
    let member = insert_user(&pool, "member", None, "active").await;
    let both = insert_user(&pool, "both", None, "active").await;
    let off = insert_user(&pool, "off", None, "disabled").await;
    let none = insert_user(&pool, "none", None, "active").await;
    add_member(&pool, member, "devs", "local").await;
    add_member(&pool, both, "devs", "local").await;
    add_member(&pool, off, "devs", "local").await;
    let devs = group_id(&pool, "devs").await;

    grant_role_verb(&pool, "user", &direct.to_string(), "invoke", "tool:a").await;
    grant_role_verb(&pool, "group", &devs, "read", "tool:g").await;
    grant_role_verb(&pool, "user", &both.to_string(), "admin", "admin:users").await;
    grant_role_verb(&pool, "user", &off.to_string(), "invoke", "tool:off").await;
    // Bindings for other subject kinds with a matching id string are not the user's.
    grant_role_verb(
        &pool,
        "channel_instance",
        &direct.to_string(),
        "invoke",
        "tool:ci",
    )
    .await;

    let grants = |u: uuid::Uuid| {
        let pool = pool.clone();
        async move { sorted(user_and_group_grants(&pool, &u.to_string()).await.unwrap()) }
    };
    assert_eq!(
        grants(direct).await,
        rows(&[("invoke", "tool:a")]),
        "user grant only"
    );
    assert_eq!(
        grants(member).await,
        rows(&[("read", "tool:g")]),
        "group grant only"
    );
    assert_eq!(
        grants(both).await,
        rows(&[("admin", "admin:users"), ("read", "tool:g")]),
        "both"
    );
    // Status is not this loader's concern: a disabled user's nominal grants still load (authorize() denies first).
    assert_eq!(
        grants(off).await,
        rows(&[("invoke", "tool:off"), ("read", "tool:g")])
    );
    assert!(grants(none).await.is_empty());

    assert_eq!(
        kubeclaw_store::rbac::user_active_status(&pool, &direct.to_string())
            .await
            .unwrap(),
        Some(true)
    );
    assert_eq!(
        kubeclaw_store::rbac::user_active_status(&pool, &off.to_string())
            .await
            .unwrap(),
        Some(false)
    );
    let unknown = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        kubeclaw_store::rbac::user_active_status(&pool, &unknown)
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn channel_loaders_join_the_manifest_and_read_the_ceiling() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "ch-signed", "signed_webhook").await;
    insert_channel(&pool, "ch-none", "none").await;
    assert_eq!(
        channel_verification(&pool, "ch-signed")
            .await
            .unwrap()
            .as_deref(),
        Some("signed_webhook")
    );
    assert_eq!(
        channel_verification(&pool, "ch-none")
            .await
            .unwrap()
            .as_deref(),
        Some("none")
    );
    assert_eq!(
        channel_verification(&pool, "ch-missing").await.unwrap(),
        None
    );

    assert_eq!(
        channel_ceiling_role_override(&pool, "ch-none")
            .await
            .unwrap(),
        Some(None)
    );
    assert_eq!(
        channel_ceiling_role_override(&pool, "ch-missing")
            .await
            .unwrap(),
        None
    );
    sqlx::query(
        "UPDATE channel_instance SET ceiling_role = 'attested-ceiling' WHERE id = 'ch-none'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        channel_ceiling_role_override(&pool, "ch-none")
            .await
            .unwrap(),
        Some(Some("attested-ceiling".to_string()))
    );

    grant_role_verb(&pool, "channel_instance", "ch-none", "invoke", "tool:x").await;
    grant_role_verb(&pool, "channel_instance", "ch-none", "read", "tool:y").await;
    grant_role_verb(&pool, "user", "ch-none", "invoke", "tool:not-a-ceiling").await;
    assert_eq!(
        sorted(channel_ceiling_grants(&pool, "ch-none").await.unwrap()),
        rows(&[("invoke", "tool:x"), ("read", "tool:y")])
    );
    assert!(channel_ceiling_grants(&pool, "ch-signed")
        .await
        .unwrap()
        .is_empty());

    // By name, not by binding: the seeded cap role starts empty; a permission added to it shows up.
    assert!(named_role_permissions(&pool, "unverified-ceiling")
        .await
        .unwrap()
        .is_empty());
    kubeclaw_test_support::fixtures::widen_unverified_ceiling(&pool, "tool:x").await;
    assert_eq!(
        named_role_permissions(&pool, "unverified-ceiling")
            .await
            .unwrap(),
        rows(&[("invoke", "tool:x")])
    );
    assert!(named_role_permissions(&pool, "no-such-role")
        .await
        .unwrap()
        .is_empty());
}
