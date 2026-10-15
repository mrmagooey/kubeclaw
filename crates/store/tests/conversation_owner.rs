//! #51: conversation ownership (docs/specs/2026-10-15-v2-deferred-adapter-issues.md S1, D6-D12).
use kubeclaw_store::conversation::{
    claim_or_load, conversation_owner, list_conversations, load_or_create_conversation, set_owner,
    Claimed, OwnerFilter, SetOwner,
};
use sqlx::PgPool;
use uuid::Uuid;

async fn db() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8))
        .await
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
        .bind(&ty).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id).bind(&ty).execute(pool).await.unwrap();
}

async fn make_oidc(pool: &PgPool, id: &str) {
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = $1")
        .bind(format!("{id}-type"))
        .execute(pool)
        .await
        .unwrap();
}

async fn user(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn owner_of(pool: &PgPool, instance: &str, r: &str) -> Option<Uuid> {
    sqlx::query_scalar("SELECT owner_principal FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
        .bind(instance).bind(r).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn insert_with_claim_sets_the_owner_and_the_same_principal_loads_it() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let a = user(&pool, "a").await;
    let Claimed::Owned(row) = claim_or_load(&pool, "c1", "ref", a, true).await.unwrap() else {
        panic!("owned")
    };
    assert_eq!(owner_of(&pool, "c1", "ref").await, Some(a));
    let Claimed::Owned(again) = claim_or_load(&pool, "c1", "ref", a, true).await.unwrap() else {
        panic!("owned")
    };
    assert_eq!(row.id, again.id);
    assert_eq!(
        conversation_owner(&pool, "c1", "ref").await.unwrap(),
        Some(a)
    );
    assert_eq!(
        conversation_owner(&pool, "c1", "missing").await.unwrap(),
        None
    );
}

#[tokio::test]
async fn a_different_principal_is_not_owned_and_the_owner_is_never_rewritten() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let (a, b) = (user(&pool, "a").await, user(&pool, "b").await);
    claim_or_load(&pool, "c1", "ref", a, true).await.unwrap();
    assert!(matches!(
        claim_or_load(&pool, "c1", "ref", b, true).await.unwrap(),
        Claimed::NotOwned
    ));
    assert!(
        matches!(
            claim_or_load(&pool, "c1", "ref", b, false).await.unwrap(),
            Claimed::NotOwned
        ),
        "a non-claiming principal is also refused"
    );
    assert_eq!(owner_of(&pool, "c1", "ref").await, Some(a));
}

#[tokio::test]
async fn a_non_claiming_create_leaves_the_conversation_shared() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let (a, b) = (user(&pool, "a").await, user(&pool, "b").await);
    assert!(matches!(
        claim_or_load(&pool, "c1", "room", a, false).await.unwrap(),
        Claimed::Owned(_)
    ));
    assert_eq!(owner_of(&pool, "c1", "room").await, None);
    assert!(
        matches!(
            claim_or_load(&pool, "c1", "room", b, true).await.unwrap(),
            Claimed::Owned(_)
        ),
        "a second speaker is fine"
    );
    assert_eq!(
        owner_of(&pool, "c1", "room").await,
        None,
        "an existing NULL-owner row is never claimed (D12)"
    );
}

#[tokio::test]
async fn a_legacy_row_stays_shared_and_unclaimed() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let a = user(&pool, "a").await;
    load_or_create_conversation(&pool, "c1", "legacy")
        .await
        .unwrap();
    assert!(matches!(
        claim_or_load(&pool, "c1", "legacy", a, true).await.unwrap(),
        Claimed::Owned(_)
    ));
    assert_eq!(owner_of(&pool, "c1", "legacy").await, None);
}

#[tokio::test]
async fn claim_or_load_race_exactly_one_owner() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let users: Vec<Uuid> = futures::future::join_all((0..6).map(|i| {
        let pool = pool.clone();
        async move { user(&pool, &format!("u{i}")).await }
    }))
    .await;
    let results = futures::future::join_all(users.iter().map(|u| {
        let pool = pool.clone();
        let u = *u;
        async move {
            claim_or_load(&pool, "c1", "contested", u, true)
                .await
                .unwrap()
        }
    }))
    .await;
    let owned = results
        .iter()
        .filter(|r| matches!(r, Claimed::Owned(_)))
        .count();
    assert_eq!(owned, 1, "exactly one principal wins the new ref");
    let owner = owner_of(&pool, "c1", "contested").await.expect("owner set");
    assert!(users.contains(&owner));
}

#[tokio::test]
async fn deleting_the_owner_user_row_cascades_the_conversation_and_its_messages() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let a = user(&pool, "a").await;
    let Claimed::Owned(row) = claim_or_load(&pool, "c1", "ref", a, true).await.unwrap() else {
        panic!()
    };
    kubeclaw_store::conversation::append_message(
        &pool,
        row.id,
        "user",
        &serde_json::json!("hi"),
        None,
    )
    .await
    .unwrap();
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    let m: i64 = sqlx::query_scalar("SELECT count(*) FROM message")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!((n, m), (0, 0));
}

#[tokio::test]
async fn set_owner_only_on_null_and_audits() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    make_oidc(&pool, "c1").await;
    let (a, admin) = (user(&pool, "a").await, user(&pool, "admin").await);
    let id = load_or_create_conversation(&pool, "c1", "legacy")
        .await
        .unwrap()
        .0;
    assert_eq!(set_owner(&pool, id, a, admin).await.unwrap(), SetOwner::Set);
    assert_eq!(owner_of(&pool, "c1", "legacy").await, Some(a));
    let reasons: Vec<String> =
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE principal = $1 AND resource = $2")
            .bind(admin)
            .bind(format!("conversation:{id}"))
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(reasons.len(), 1);
    assert!(reasons[0].contains("old=NULL"), "{}", reasons[0]);
    assert_eq!(
        set_owner(&pool, id, admin, admin).await.unwrap(),
        SetOwner::AlreadyOwned
    );
    assert_eq!(owner_of(&pool, "c1", "legacy").await, Some(a));
}

#[tokio::test]
async fn set_owner_unknown_conversation_is_not_found() {
    let (pool, _g) = db().await;
    let a = user(&pool, "a").await;
    assert_eq!(
        set_owner(&pool, Uuid::new_v4(), a, a).await.unwrap(),
        SetOwner::NotFound
    );
}

#[tokio::test]
async fn list_filters_owner_none_user_and_ref_with_keyset_paging() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    insert_channel(&pool, "c2").await;
    let (a, b) = (user(&pool, "a").await, user(&pool, "b").await);
    claim_or_load(&pool, "c1", "r1", a, true).await.unwrap();
    claim_or_load(&pool, "c1", "r2", a, true).await.unwrap();
    claim_or_load(&pool, "c1", "r3", b, true).await.unwrap();
    claim_or_load(&pool, "c1", "shared1", a, false)
        .await
        .unwrap();
    claim_or_load(&pool, "c2", "shared2", a, false)
        .await
        .unwrap();

    let none = list_conversations(&pool, None, &OwnerFilter::None, None, None, 50)
        .await
        .unwrap();
    let mut refs: Vec<_> = none.iter().map(|r| r.conversation_ref.as_str()).collect();
    refs.sort();
    assert_eq!(refs, ["shared1", "shared2"]);
    assert!(none.iter().all(|r| r.owner_username.is_none()));

    let mine = list_conversations(&pool, None, &OwnerFilter::User(a), None, None, 50)
        .await
        .unwrap();
    assert_eq!(mine.len(), 2);
    assert!(mine
        .iter()
        .all(|r| r.owner_username.as_deref() == Some("a")));

    let by_ref = list_conversations(&pool, Some("c1"), &OwnerFilter::Any, Some("r3"), None, 50)
        .await
        .unwrap();
    assert_eq!(by_ref.len(), 1);
    assert_eq!(by_ref[0].owner_username.as_deref(), Some("b"));

    let all = list_conversations(&pool, None, &OwnerFilter::Any, None, None, 50)
        .await
        .unwrap();
    assert_eq!(all.len(), 5);
    let page1 = list_conversations(&pool, None, &OwnerFilter::Any, None, None, 2)
        .await
        .unwrap();
    let last = page1.last().unwrap();
    let page2 = list_conversations(
        &pool,
        None,
        &OwnerFilter::Any,
        None,
        Some((last.created_at, last.id)),
        2,
    )
    .await
    .unwrap();
    let last2 = page2.last().unwrap();
    let page3 = list_conversations(
        &pool,
        None,
        &OwnerFilter::Any,
        None,
        Some((last2.created_at, last2.id)),
        2,
    )
    .await
    .unwrap();
    let paged: Vec<Uuid> = page1
        .iter()
        .chain(&page2)
        .chain(&page3)
        .map(|r| r.id)
        .collect();
    assert_eq!(paged, all.iter().map(|r| r.id).collect::<Vec<_>>());
}

#[tokio::test]
async fn claim_by_a_disabled_principal_inserts_nothing() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let a = user(&pool, "a").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        claim_or_load(&pool, "c1", "ref", a, true).await.unwrap(),
        Claimed::PrincipalInactive
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "no conversation row for an inactive claimant");
    // An unknown principal is likewise inactive.
    assert_eq!(
        claim_or_load(&pool, "c1", "ref2", Uuid::new_v4(), true).await.unwrap(),
        Claimed::PrincipalInactive
    );
}

#[tokio::test]
async fn set_owner_refuses_non_oidc_instances_and_inactive_targets() {
    let (pool, _g) = db().await;
    insert_channel(&pool, "c1").await;
    let (a, admin) = (user(&pool, "a").await, user(&pool, "admin").await);
    let id = load_or_create_conversation(&pool, "c1", "legacy").await.unwrap().0;
    assert_eq!(set_owner(&pool, id, a, admin).await.unwrap(), SetOwner::NotOidc);
    make_oidc(&pool, "c1").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(a)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(set_owner(&pool, id, a, admin).await.unwrap(), SetOwner::OwnerInactive);
    assert_eq!(owner_of(&pool, "c1", "legacy").await, None);
}
