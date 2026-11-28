//! Conversation roster storage (docs/specs/2026-11-27-v2-activity.md section 10, errata E12-E15).

use kubeclaw_store::conversation::{claim_or_load, erase, record_kind, Claimed, ConversationId};
use kubeclaw_store::roster::{member_conversations, replace_roster, RosterReplace};
use kubeclaw_store::{resolve_principal, resolve_principals, ANONYMOUS_PRINCIPAL};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::collections::HashSet;
use uuid::Uuid;

const INST: &str = "sig";
const GROUP: &str = "group-1";

/// An `adapter_attested` instance `sig` with `group_policy = 'members'`.
async fn seeded() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, INST, "adapter_attested").await;
    sqlx::query("UPDATE channel_instance SET group_policy = 'members' WHERE id = $1")
        .bind(INST)
        .execute(&pool)
        .await
        .unwrap();
    (pool, g)
}

async fn conversation(pool: &PgPool, conv_ref: &str, kind: Option<i32>) -> Uuid {
    let owner = insert_user(pool, &format!("owner-{conv_ref}"), None, "active").await;
    let Claimed::Owned(row) = claim_or_load(pool, INST, conv_ref, owner, false).await.unwrap() else {
        panic!("conversation")
    };
    if let Some(k) = kind {
        record_kind(pool, ConversationId(row.id.0), k).await.unwrap();
    }
    row.id.0
}

/// A human user linked to `("channel:sig", subject)`.
async fn member(pool: &PgPool, name: &str) -> Uuid {
    let u = insert_user(pool, name, None, "active").await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{INST}"))
        .bind(format!("id-{name}"))
        .bind(u)
        .execute(pool)
        .await
        .unwrap();
    u
}

async fn rows(pool: &PgPool, conv: Uuid) -> HashSet<Uuid> {
    sqlx::query_scalar::<_, Uuid>("SELECT principal FROM conversation_member WHERE conversation_id = $1")
        .bind(conv)
        .fetch_all(pool)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

async fn stamp_age_secs(pool: &PgPool, conv: Uuid) -> Option<f64> {
    sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM (now() - roster_reported_at))::float8 FROM conversation WHERE id = $1")
        .bind(conv)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn set(v: &[Uuid]) -> HashSet<Uuid> {
    v.iter().copied().collect()
}

#[tokio::test]
async fn migration_0087_shape() {
    let (pool, _g) = seeded().await;
    let cols: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT table_name, column_name, is_nullable FROM information_schema.columns \
         WHERE (table_name = 'conversation_member') OR (table_name = 'conversation' AND column_name = 'roster_reported_at') \
         ORDER BY table_name, column_name",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        cols,
        vec![
            ("conversation".into(), "roster_reported_at".into(), "YES".into()),
            ("conversation_member".into(), "conversation_id".into(), "NO".into()),
            ("conversation_member".into(), "principal".into(), "NO".into()),
            ("conversation_member".into(), "reported_at".into(), "NO".into()),
        ]
    );
    let pk: Vec<String> = sqlx::query_scalar(
        "SELECT a.attname FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
         WHERE i.indrelid = 'conversation_member'::regclass AND i.indisprimary ORDER BY a.attname",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(pk, vec!["conversation_id".to_string(), "principal".to_string()]);
    let fks: Vec<(String, String)> = sqlx::query_as(
        "SELECT confrelid::regclass::text, confdeltype::text FROM pg_constraint \
         WHERE conrelid = 'conversation_member'::regclass AND contype = 'f' ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(fks, vec![("\"user\"".into(), "c".into()), ("conversation".into(), "c".into())]);

    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    assert_eq!(rows(&pool, conv).await, set(&[a]));
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#).bind(a).execute(&pool).await.unwrap();
    assert!(rows(&pool, conv).await.is_empty());
}

#[tokio::test]
async fn replace_stamps_and_inserts() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
    let out = replace_roster(&pool, INST, GROUP, &[a, b]).await.unwrap();
    assert_eq!(out, RosterReplace::Replaced { conversation_id: conv, members: 2 });
    assert_eq!(rows(&pool, conv).await, set(&[a, b]));
    let age = stamp_age_secs(&pool, conv).await.expect("stamped");
    assert!((0.0..1.0).contains(&age), "{age}");
}

#[tokio::test]
async fn replace_removes_members_who_left() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
    replace_roster(&pool, INST, GROUP, &[a, b]).await.unwrap();
    replace_roster(&pool, INST, GROUP, &[b]).await.unwrap();
    assert_eq!(rows(&pool, conv).await, set(&[b]));
}

#[tokio::test]
async fn replace_empty_clears_and_stamps() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    let out = replace_roster(&pool, INST, GROUP, &[]).await.unwrap();
    assert_eq!(out, RosterReplace::Replaced { conversation_id: conv, members: 0 });
    assert!(rows(&pool, conv).await.is_empty());
    assert!(stamp_age_secs(&pool, conv).await.is_some());
}

#[tokio::test]
async fn replace_is_idempotent_and_advances_stamp() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    let first: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT roster_reported_at FROM conversation WHERE id = $1").bind(conv).fetch_one(&pool).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    let second: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT roster_reported_at FROM conversation WHERE id = $1").bind(conv).fetch_one(&pool).await.unwrap();
    assert!(second > first);
    assert_eq!(rows(&pool, conv).await, set(&[a]));
}

#[tokio::test]
async fn replace_for_direct_conversation_is_not_group() {
    let (pool, _g) = seeded().await;
    let direct = conversation(&pool, "dm", Some(1)).await;
    let unknown = conversation(&pool, "unk", None).await;
    let a = member(&pool, "a").await;
    for (r, c) in [("dm", direct), ("unk", unknown)] {
        assert_eq!(replace_roster(&pool, INST, r, &[a]).await.unwrap(), RosterReplace::NotGroup);
        assert!(rows(&pool, c).await.is_empty());
        assert!(stamp_age_secs(&pool, c).await.is_none());
    }
}

#[tokio::test]
async fn replace_unknown_ref_is_no_conversation() {
    let (pool, _g) = seeded().await;
    let a = member(&pool, "a").await;
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation").fetch_one(&pool).await.unwrap();
    assert_eq!(replace_roster(&pool, INST, "nope", &[a]).await.unwrap(), RosterReplace::NoConversation);
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation").fetch_one(&pool).await.unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn replace_after_erase_is_no_conversation() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    erase(&pool, INST, GROUP).await.unwrap().expect("erased");
    assert_eq!(replace_roster(&pool, INST, GROUP, &[a]).await.unwrap(), RosterReplace::NoConversation);
    assert!(rows(&pool, conv).await.is_empty());
}

#[tokio::test]
async fn replace_skips_erased_and_non_human_users() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let ok = member(&pool, "ok").await;
    let erased = member(&pool, "erased").await;
    sqlx::query(r#"UPDATE "user" SET erased_at = now() WHERE id = $1"#).bind(erased).execute(&pool).await.unwrap();
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:roster', 'active', 'service') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let out = replace_roster(&pool, INST, GROUP, &[ok, erased, svc, ANONYMOUS_PRINCIPAL]).await.unwrap();
    assert_eq!(out, RosterReplace::Replaced { conversation_id: conv, members: 1 });
    assert_eq!(rows(&pool, conv).await, set(&[ok]));
}

#[tokio::test]
async fn replace_is_atomic_for_concurrent_readers() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let (a, b, c) = (member(&pool, "a").await, member(&pool, "b").await, member(&pool, "c").await);
    replace_roster(&pool, INST, GROUP, &[a, b]).await.unwrap();
    let reader_pool = pool.clone();
    let reader = tokio::spawn(async move {
        let mut seen = Vec::new();
        for _ in 0..200 {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_member WHERE conversation_id = $1")
                .bind(conv)
                .fetch_one(&reader_pool)
                .await
                .unwrap();
            seen.push(n);
        }
        seen
    });
    for i in 0..20 {
        let list = if i % 2 == 0 { [a, c] } else { [a, b] };
        replace_roster(&pool, INST, GROUP, &list).await.unwrap();
    }
    for n in reader.await.unwrap() {
        assert_eq!(n, 2, "reader saw a partial replace");
    }
}

#[tokio::test]
async fn resolve_principals_matches_resolve_principal() {
    let (pool, _g) = seeded().await;
    let provider = format!("channel:{INST}");
    let linked = member(&pool, "linked").await;
    let relink = member(&pool, "relink").await;
    sqlx::query("UPDATE identity SET needs_relink = true WHERE user_id = $1").bind(relink).execute(&pool).await.unwrap();
    // A non-human user cannot hold an identity row (trigger `refuse_service_principal`), so that clause is unreachable here.
    let subjects: Vec<String> =
        ["id-linked", "id-relink", "id-unknown", "id-linked"].iter().map(|s| s.to_string()).collect();
    let batch: HashSet<Uuid> =
        resolve_principals(&pool, &provider, &subjects).await.unwrap().into_iter().map(|p| p.0).collect();
    let mut single = HashSet::new();
    for s in &subjects {
        if let Some(p) = resolve_principal(&pool, &provider, s).await.unwrap() {
            single.insert(p.0);
        }
    }
    assert_eq!(batch, single);
    assert_eq!(batch, set(&[linked]));
    let n = resolve_principals(&pool, &provider, &subjects).await.unwrap().len();
    assert_eq!(n, 1, "deduplicated");
}

#[tokio::test]
async fn member_conversations_respects_age() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    assert!(member_conversations(&pool, a, 1800).await.unwrap().is_empty());
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    assert_eq!(member_conversations(&pool, a, 1800).await.unwrap(), set(&[conv]));
    sqlx::query("UPDATE conversation SET roster_reported_at = now() - interval '2 hours' WHERE id = $1")
        .bind(conv)
        .execute(&pool)
        .await
        .unwrap();
    assert!(member_conversations(&pool, a, 1800).await.unwrap().is_empty());
    assert_eq!(member_conversations(&pool, a, 86400).await.unwrap(), set(&[conv]));
    sqlx::query("UPDATE conversation SET roster_reported_at = NULL WHERE id = $1").bind(conv).execute(&pool).await.unwrap();
    assert!(member_conversations(&pool, a, 86400).await.unwrap().is_empty());
}

#[tokio::test]
async fn member_conversations_requires_members_policy_and_attestation() {
    let (pool, _g) = seeded().await;
    let conv = conversation(&pool, GROUP, Some(2)).await;
    let a = member(&pool, "a").await;
    replace_roster(&pool, INST, GROUP, &[a]).await.unwrap();
    assert_eq!(member_conversations(&pool, a, 1800).await.unwrap(), set(&[conv]));
    sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1").bind(INST).execute(&pool).await.unwrap();
    assert!(member_conversations(&pool, a, 1800).await.unwrap().is_empty());
    sqlx::query("UPDATE channel_instance SET group_policy = 'members' WHERE id = $1").bind(INST).execute(&pool).await.unwrap();
    assert_eq!(member_conversations(&pool, a, 1800).await.unwrap(), set(&[conv]));
    sqlx::query("UPDATE channel_manifest SET verification = 'none' WHERE type = $1")
        .bind(format!("{INST}-type"))
        .execute(&pool)
        .await
        .unwrap();
    assert!(member_conversations(&pool, a, 1800).await.unwrap().is_empty());
}

#[tokio::test]
async fn member_conversations_only_for_that_principal() {
    let (pool, _g) = seeded().await;
    let c1 = conversation(&pool, GROUP, Some(2)).await;
    let c2 = conversation(&pool, "group-2", Some(2)).await;
    let (a, b) = (member(&pool, "a").await, member(&pool, "b").await);
    replace_roster(&pool, INST, GROUP, &[a, b]).await.unwrap();
    replace_roster(&pool, INST, "group-2", &[b]).await.unwrap();
    assert_eq!(member_conversations(&pool, a, 1800).await.unwrap(), set(&[c1]));
    assert_eq!(member_conversations(&pool, b, 1800).await.unwrap(), set(&[c1, c2]));
    let nobody = insert_user(&pool, "nobody", None, "active").await;
    assert!(member_conversations(&pool, nobody, 1800).await.unwrap().is_empty());
}
