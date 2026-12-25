//! Group memberships sourced from a channel instance's own `oidc` override: `purge_group_source` and the purge the instance write
//! and delete run in their own transaction, plus the stored-override expectation the roles guard relies on.

use kubeclaw_store::identity::{oidc_source, purge_group_source, reconcile_groups, SOURCE_LOCAL};
use kubeclaw_store::registry::{
    delete_channel_instance_expecting, put_channel_instance_expecting, ChannelInstancePutOutcome,
    OidcExpectation, OidcOverrideChanged,
};
use kubeclaw_store::{GroupPolicy, PrincipalId};
use serde_json::{json, Value};
use sqlx::PgPool;

const INSTALL: &str = "https://install.example";
const OVERRIDE: &str = "https://idp.example";
const OTHER: &str = "https://idp2.example";

async fn user(pool: &PgPool, name: &str) -> PrincipalId {
    let id: uuid::Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap();
    PrincipalId(id)
}

async fn sources(pool: &PgPool) -> Vec<(String, String)> {
    sqlx::query_as(
        r#"SELECT g.name, gm.source FROM group_member gm JOIN "group" g ON g.id = gm.group_id ORDER BY g.name, gm.source"#,
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

fn ov(issuer: &str, groups: Option<bool>) -> Value {
    let mut v =
        json!({"issuer": issuer, "audience": "tenant", "jwks_url": "https://idp.example/jwks"});
    if let Some(g) = groups {
        v["groups"] = json!(g);
    }
    v
}

async fn setup() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ('http', $1, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(format!("ghcr.io/x/http@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .unwrap();
    (pool, g)
}

/// Memberships of three sources for three users: the override issuer's, the install issuer's and a local one.
async fn seed_memberships(pool: &PgPool) {
    let (a, b) = (user(pool, "alice").await, user(pool, "bob").await);
    reconcile_groups(pool, a, OVERRIDE, &["ops".to_string(), "dev".to_string()])
        .await
        .unwrap();
    reconcile_groups(pool, b, OVERRIDE, &["ops".to_string()])
        .await
        .unwrap();
    reconcile_groups(pool, a, INSTALL, &["staff".to_string()])
        .await
        .unwrap();
    reconcile_groups(pool, b, OTHER, &["other".to_string()])
        .await
        .unwrap();
    let local: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('localgrp') RETURNING id"#)
            .fetch_one(pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, $3)")
        .bind(local)
        .bind(a.0)
        .bind(SOURCE_LOCAL)
        .execute(pool)
        .await
        .unwrap();
}

async fn put(
    pool: &PgPool,
    oidc: Option<&Value>,
    expected: &OidcExpectation,
) -> anyhow::Result<ChannelInstancePutOutcome> {
    put_channel_instance_expecting(
        pool,
        "inst",
        "http",
        &json!({}),
        None,
        None,
        None,
        oidc,
        None,
        GroupPolicy::DmOnly,
        &Default::default(),
        None,
        expected,
    )
    .await
}

fn purged(o: &ChannelInstancePutOutcome) -> u64 {
    match o {
        ChannelInstancePutOutcome::Created {
            purged_group_memberships,
            ..
        }
        | ChannelInstancePutOutcome::Updated {
            purged_group_memberships,
            ..
        } => *purged_group_memberships,
    }
}

#[tokio::test]
async fn purge_group_source_deletes_only_that_exact_source() {
    let (pool, _g) = setup().await;
    seed_memberships(&pool).await;
    let mut conn = pool.acquire().await.unwrap();
    let n = purge_group_source(&mut conn, &oidc_source(OVERRIDE))
        .await
        .unwrap();
    assert_eq!(n, 3, "alice in ops and dev, bob in ops");
    let left = sources(&pool).await;
    assert_eq!(
        left,
        vec![
            ("localgrp".to_string(), SOURCE_LOCAL.to_string()),
            ("other".to_string(), oidc_source(OTHER)),
            ("staff".to_string(), oidc_source(INSTALL)),
        ]
    );
    assert_eq!(
        purge_group_source(&mut conn, &oidc_source(OVERRIDE))
            .await
            .unwrap(),
        0,
        "nothing left to purge"
    );
}

#[tokio::test]
async fn a_put_that_sets_changes_or_clears_the_override_purges_in_its_transaction() {
    let (pool, _g) = setup().await;
    seed_memberships(&pool).await;

    // Created with groups off: the new issuer's rows go, everything else stays.
    let o = put(
        &pool,
        Some(&ov(OVERRIDE, None)),
        &OidcExpectation::Stored(None),
    )
    .await
    .unwrap();
    assert!(matches!(o, ChannelInstancePutOutcome::Created { .. }));
    assert_eq!(purged(&o), 3);
    let left = sources(&pool).await;
    assert!(
        left.iter().all(|(_, s)| *s != oidc_source(OVERRIDE)),
        "{left:?}"
    );
    assert_eq!(
        left.len(),
        3,
        "install, other and local rows survive: {left:?}"
    );

    // Opting in keeps whatever the issuer vouches for from now on.
    let a = user(&pool, "carol").await;
    let on = ov(OVERRIDE, Some(true));
    let o = put(&pool, Some(&on), &OidcExpectation::Any).await.unwrap();
    assert_eq!(
        purged(&o),
        0,
        "groups: true over a groups-off override of the same issuer purges nothing"
    );
    reconcile_groups(&pool, a, OVERRIDE, &["ops".to_string()])
        .await
        .unwrap();
    let o = put(&pool, Some(&on), &OidcExpectation::Any).await.unwrap();
    assert_eq!(
        purged(&o),
        0,
        "re-sending with groups: true keeps the memberships"
    );
    assert_eq!(sources(&pool).await.len(), 4);

    // Changing the issuer purges the old issuer's rows; install and local rows stay.
    let o = put(
        &pool,
        Some(&ov(OTHER, Some(true))),
        &OidcExpectation::Stored(Some(on.clone())),
    )
    .await
    .unwrap();
    assert_eq!(
        purged(&o),
        1,
        "carol's membership sourced from the old issuer"
    );
    let left = sources(&pool).await;
    assert!(
        left.iter().all(|(_, s)| *s != oidc_source(OVERRIDE)),
        "{left:?}"
    );
    assert!(
        left.contains(&("staff".to_string(), oidc_source(INSTALL))),
        "{left:?}"
    );
    assert!(
        left.contains(&("localgrp".to_string(), SOURCE_LOCAL.to_string())),
        "{left:?}"
    );
    assert!(
        left.contains(&("other".to_string(), oidc_source(OTHER))),
        "the new issuer's rows are kept on groups: true"
    );

    // Re-sending with groups false purges the new issuer's rows too.
    let o = put(&pool, Some(&ov(OTHER, Some(false))), &OidcExpectation::Any)
        .await
        .unwrap();
    assert_eq!(purged(&o), 1);
    assert!(sources(&pool)
        .await
        .iter()
        .all(|(_, s)| *s != oidc_source(OTHER)));

    // Clearing purges the last issuer's rows (re-seeded) and nothing else.
    reconcile_groups(&pool, a, OTHER, &["x".to_string()])
        .await
        .unwrap();
    let o = put(&pool, None, &OidcExpectation::Any).await.unwrap();
    assert_eq!(purged(&o), 1);
    let left = sources(&pool).await;
    assert!(
        left.iter().all(|(_, s)| *s != oidc_source(OTHER)),
        "{left:?}"
    );
    assert!(
        left.contains(&("staff".to_string(), oidc_source(INSTALL))),
        "{left:?}"
    );
}

#[tokio::test]
async fn a_put_without_any_override_change_leaves_every_membership() {
    let (pool, _g) = setup().await;
    seed_memberships(&pool).await;
    let before = sources(&pool).await;
    let o = put(&pool, None, &OidcExpectation::Stored(None))
        .await
        .unwrap();
    assert_eq!(purged(&o), 0);
    let o = put(&pool, None, &OidcExpectation::Stored(None))
        .await
        .unwrap();
    assert_eq!(purged(&o), 0);
    assert_eq!(sources(&pool).await, before);
}

#[tokio::test]
async fn deleting_an_instance_purges_its_override_issuer_rows() {
    let (pool, _g) = setup().await;
    put(
        &pool,
        Some(&ov(OVERRIDE, Some(true))),
        &OidcExpectation::Any,
    )
    .await
    .unwrap();
    seed_memberships(&pool).await;
    let (existed, n) = delete_channel_instance_expecting(&pool, "inst", &OidcExpectation::Any)
        .await
        .unwrap();
    assert!(existed);
    assert_eq!(n, 3);
    let left = sources(&pool).await;
    assert!(
        left.iter().all(|(_, s)| *s != oidc_source(OVERRIDE)),
        "{left:?}"
    );
    assert_eq!(left.len(), 3);
    assert_eq!(
        delete_channel_instance_expecting(&pool, "inst", &OidcExpectation::Any)
            .await
            .unwrap(),
        (false, 0)
    );
}

/// The roles guard decides from the override it read; the write refuses when the stored one is no longer that.
#[tokio::test]
async fn a_write_refuses_when_the_stored_override_is_not_the_one_the_guard_read() {
    let (pool, _g) = setup().await;
    put(&pool, None, &OidcExpectation::Any).await.unwrap();
    seed_memberships(&pool).await;
    // Another request sets an override after the guard read "none".
    let set = ov(OVERRIDE, Some(true));
    sqlx::query("UPDATE channel_instance SET oidc = $1 WHERE id = 'inst'")
        .bind(&set)
        .execute(&pool)
        .await
        .unwrap();
    let before = sources(&pool).await;

    let e = put(&pool, None, &OidcExpectation::Stored(None))
        .await
        .unwrap_err();
    assert!(e.downcast_ref::<OidcOverrideChanged>().is_some(), "{e:#}");
    let e = put(
        &pool,
        Some(&ov(OTHER, None)),
        &OidcExpectation::Stored(None),
    )
    .await
    .unwrap_err();
    assert!(e.downcast_ref::<OidcOverrideChanged>().is_some(), "{e:#}");
    let e = delete_channel_instance_expecting(&pool, "inst", &OidcExpectation::Stored(None))
        .await
        .unwrap_err();
    assert!(e.downcast_ref::<OidcOverrideChanged>().is_some(), "{e:#}");
    let stored: Option<Value> =
        sqlx::query_scalar("SELECT oidc FROM channel_instance WHERE id = 'inst'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        stored,
        Some(set.clone()),
        "the refused writes changed nothing"
    );
    assert_eq!(sources(&pool).await, before);

    // The matching expectation goes through.
    assert!(put(&pool, None, &OidcExpectation::Stored(Some(set)))
        .await
        .is_ok());
    // A create over a row that is not there still checks the expectation.
    let (pool2, _g2) = setup().await;
    let e = put(
        &pool2,
        None,
        &OidcExpectation::Stored(Some(ov(OVERRIDE, None))),
    )
    .await
    .unwrap_err();
    assert!(e.downcast_ref::<OidcOverrideChanged>().is_some());
}
