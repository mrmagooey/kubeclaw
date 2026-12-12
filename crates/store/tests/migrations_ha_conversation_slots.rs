//! Migration 0114 (HA-D9, HA-D10): the conversation slot index, `queue_seq`, the hand-off columns, the `maintenance` kind and the
//! `kc_queue` trigger. The dedupe pre-step runs against real duplicate and NULL data seeded at version 113.

use chrono::{DateTime, Duration as Dur, Utc};
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{self, EndReason};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgListener, PgPoolOptions};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const OWNER: Uuid = Uuid::from_u128(7);

/// The Rust twin of the trigger's payload (`<octet_length(instance)>:<instance>:<ref>`, SHA-256, lowercase hex).
fn key_hash(instance: &str, conversation_ref: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}:{instance}:{conversation_ref}", instance.len()));
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

async fn migrate_to(pool: &PgPool, version: i64) {
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version <= version)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(pool).await.expect("partial migrate");
}

async fn migrate_all(pool: &PgPool) {
    sqlx::migrate!("./migrations")
        .run(pool)
        .await
        .expect("full migrate");
}

/// A database at version 113 with one channel instance and one user.
async fn db_at_113() -> (PgPool, kubeclaw_test_support::Guard, Uuid) {
    let (pool, g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    migrate_to(&pool, 113).await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    (pool, g, user)
}

/// A turn row as version 113 knows it (no 0114 column), with explicit times.
async fn seed_113(
    pool: &PgPool,
    user: Uuid,
    id: Uuid,
    conv: &str,
    state: &str,
    created: DateTime<Utc>,
    started: Option<DateTime<Utc>>,
) {
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, payload, state, end_reason, owner_instance, \
                           lease_until, created_at, started_at, ended_at) \
         VALUES ($1, 'inbound', 'c1', $2, $3, '{\"text\":\"hi\"}'::jsonb, $4, CASE WHEN $4 = 'ended' THEN 'completed' END, $5, \
                 now() + interval '1 minute', $6, $7, CASE WHEN $4 = 'ended' THEN $6 END)",
    )
    .bind(id)
    .bind(conv)
    .bind(user)
    .bind(state)
    .bind(OWNER)
    .bind(created)
    .bind(started)
    .execute(pool)
    .await
    .unwrap();
}

async fn state_of(pool: &PgPool, id: Uuid) -> (String, Option<String>, bool, bool) {
    sqlx::query_as(
        "SELECT state, end_reason, ended_at IS NOT NULL, payload IS NULL FROM turn WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn id(n: u128) -> Uuid {
    Uuid::from_u128(n)
}

#[tokio::test]
async fn the_dedupe_pre_step_ends_older_duplicate_running_rows_and_keeps_the_newest() {
    let (pool, _g, user) = db_at_113().await;
    let now = Utc::now();
    let t = |mins: i64| now - Dur::minutes(mins);
    // Key "a": three running rows; the newest by started_at is id 3.
    seed_113(&pool, user, id(1), "a", "running", t(90), Some(t(60))).await;
    seed_113(&pool, user, id(2), "a", "running", t(80), Some(t(50))).await;
    seed_113(&pool, user, id(3), "a", "running", t(70), Some(t(40))).await;
    // Key "b": one running row, untouched.
    seed_113(&pool, user, id(4), "b", "running", t(70), Some(t(40))).await;
    // Key "c": a running row whose started_at is NULL falls back to created_at (older than the other's started_at): it ends.
    seed_113(&pool, user, id(5), "c", "running", t(120), None).await;
    seed_113(&pool, user, id(6), "c", "running", t(100), Some(t(30))).await;
    // Key "d": equal started_at; the larger id is kept.
    let same = t(20);
    seed_113(&pool, user, id(7), "d", "running", t(25), Some(same)).await;
    seed_113(&pool, user, id(8), "d", "running", t(25), Some(same)).await;
    // Key "e": queued and ended rows next to one running row are never touched.
    seed_113(&pool, user, id(9), "e", "running", t(10), Some(t(9))).await;
    seed_113(&pool, user, id(10), "e", "queued", t(8), None).await;
    seed_113(&pool, user, id(11), "e", "ended", t(30), Some(t(29))).await;

    migrate_all(&pool).await;

    for n in [1, 2, 5, 7] {
        let (state, reason, ended_at, payload_null) = state_of(&pool, id(n)).await;
        assert_eq!(state, "ended", "row {n}");
        assert_eq!(reason.as_deref(), Some("interrupted"), "row {n}");
        assert!(ended_at, "row {n} ended_at");
        assert!(payload_null, "row {n} payload");
    }
    for n in [3, 4, 6, 8, 9] {
        let (state, reason, _, payload_null) = state_of(&pool, id(n)).await;
        assert_eq!(state, "running", "row {n}");
        assert_eq!(reason, None, "row {n}");
        assert!(!payload_null, "row {n} payload kept");
    }
    assert_eq!(state_of(&pool, id(10)).await.0, "queued");
    let (s, r, _, _) = state_of(&pool, id(11)).await;
    assert_eq!((s.as_str(), r.as_deref()), ("ended", Some("completed")));
    let idx: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_indexes WHERE indexname = 'turn_one_running_per_conversation_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(idx, 1);
}

async fn insert_state(pool: &PgPool, conv: &str, state: &str) -> Result<(), sqlx::Error> {
    let user: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" LIMIT 1"#)
        .fetch_one(pool)
        .await?;
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, end_reason, owner_instance, lease_until) \
         VALUES ($1, 'inbound', 'c1', $2, $3, $4, CASE WHEN $4 = 'ended' THEN 'completed' END, $5, now() + interval '1 minute')",
    )
    .bind(Uuid::new_v4())
    .bind(conv)
    .bind(user)
    .bind(state)
    .bind(OWNER)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn world() -> (PgPool, kubeclaw_test_support::Guard, Uuid) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    (pool, g, user)
}

#[tokio::test]
async fn a_second_running_row_for_one_conversation_is_refused_but_queued_and_ended_rows_are_not() {
    let (pool, _g, _) = world().await;
    insert_state(&pool, "room", "running").await.unwrap();
    let err = insert_state(&pool, "room", "running").await.unwrap_err();
    let code = err
        .as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("23505"), "{err}");
    for _ in 0..20 {
        insert_state(&pool, "room", "queued").await.unwrap();
        insert_state(&pool, "room", "ended").await.unwrap();
    }
    // Another key is independent.
    insert_state(&pool, "other", "running").await.unwrap();
}

#[tokio::test]
async fn queue_seq_backfills_in_created_at_order_and_new_rows_get_increasing_values() {
    let (pool, _g, user) = db_at_113().await;
    let now = Utc::now();
    // Inserted in an order that differs from both created_at and id order; two rows share a created_at (id breaks the tie).
    let rows = [
        (id(30), now - Dur::minutes(1)),
        (id(10), now - Dur::minutes(30)),
        (id(21), now - Dur::minutes(10)),
        (id(20), now - Dur::minutes(10)),
    ];
    for (i, (rid, created)) in rows.iter().enumerate() {
        seed_113(
            &pool,
            user,
            *rid,
            &format!("k{i}"),
            "queued",
            *created,
            None,
        )
        .await;
    }
    migrate_all(&pool).await;
    let order: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM turn ORDER BY queue_seq")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(order, vec![id(10), id(20), id(21), id(30)]);
    insert_state(&pool, "later1", "queued").await.unwrap();
    insert_state(&pool, "later2", "queued").await.unwrap();
    let seqs: Vec<i64> = sqlx::query_scalar("SELECT queue_seq FROM turn ORDER BY queue_seq")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(seqs.len(), 6);
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert_eq!(&seqs[..4], &[1, 2, 3, 4]);
}

#[tokio::test]
async fn the_kind_check_accepts_maintenance_and_refuses_an_unknown_kind() {
    let (pool, _g, user) = world().await;
    let ins = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
                 VALUES ($1, $2, 'c1', $3, $4, 'running', $5, now() + interval '1 minute')",
            )
            .bind(Uuid::new_v4())
            .bind(kind)
            .bind(kind)
            .bind(user)
            .bind(OWNER)
            .execute(&pool)
            .await
        }
    };
    for kind in [
        "inbound",
        "scheduled",
        "task_result",
        "task_group_result",
        "maintenance",
    ] {
        ins(kind).await.unwrap_or_else(|e| panic!("{kind}: {e}"));
    }
    let err = ins("bogus").await.unwrap_err();
    let code = err
        .as_database_error()
        .and_then(|d| d.code().map(|c| c.to_string()));
    assert_eq!(code.as_deref(), Some("23514"), "{err}");
}

#[tokio::test]
async fn the_new_columns_are_null_on_existing_rows() {
    let (pool, _g, user) = db_at_113().await;
    seed_113(&pool, user, id(1), "a", "queued", Utc::now(), None).await;
    seed_113(&pool, user, id(2), "b", "ended", Utc::now(), None).await;
    migrate_all(&pool).await;
    let (n, nulls): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE admitted_by IS NULL AND owner_subject IS NULL) FROM turn",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((n, nulls), (2, 2));
    for col in ["admitted_by", "owner_subject"] {
        let fks: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM information_schema.key_column_usage k \
             JOIN information_schema.table_constraints c USING (constraint_name, table_schema) \
             WHERE k.table_name = 'turn' AND k.column_name = $1 AND c.constraint_type = 'FOREIGN KEY'",
        )
        .bind(col)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(fks, 0, "{col} must have no foreign key");
    }
}

/// Notifications on `kc_queue` up to and including a sentinel sent after the work: everything the work produced, in commit order.
async fn heard_until_sentinel(pool: &PgPool, l: &mut PgListener) -> Vec<String> {
    sqlx::query("SELECT pg_notify('kc_queue', 'sentinel')")
        .execute(pool)
        .await
        .unwrap();
    let mut got = Vec::new();
    loop {
        let n = tokio::time::timeout(Duration::from_secs(15), l.recv())
            .await
            .expect("sentinel")
            .unwrap();
        if n.payload() == "sentinel" {
            return got;
        }
        got.push(n.payload().to_string());
    }
}

async fn listener(pool: &PgPool) -> PgListener {
    let mut l = PgListener::connect_with(pool).await.unwrap();
    l.listen("kc_queue").await.unwrap();
    l
}

async fn new_row(pool: &PgPool, user: Uuid, conv: &str, state: &str) -> Uuid {
    let rid = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, started_at) \
         VALUES ($1, 'inbound', 'c1', $2, $3, $4, $5, now() + interval '1 minute', CASE WHEN $4 = 'running' THEN now() END)",
    )
    .bind(rid)
    .bind(conv)
    .bind(user)
    .bind(state)
    .bind(OWNER)
    .execute(pool)
    .await
    .unwrap();
    rid
}

async fn force_end(pool: &PgPool, rid: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(rid)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_slot_trigger_notifies_kc_queue_on_running_to_ended_queued_to_ended_and_delete_only() {
    let (pool, _g, user) = world().await;
    let mut l = listener(&pool).await;
    let want = key_hash("c1", "room");

    // Nothing on insert, on queued -> running, on a lease renewal or on an ended row's later update.
    let q = new_row(&pool, user, "room", "queued").await;
    sqlx::query("UPDATE turn SET state = 'running', started_at = now() WHERE id = $1")
        .bind(q)
        .execute(&pool)
        .await
        .unwrap();
    turn::renew_leases(&pool, OWNER, Duration::from_secs(60))
        .await
        .unwrap();
    assert!(heard_until_sentinel(&pool, &mut l).await.is_empty());

    // running -> ended.
    force_end(&pool, q).await;
    assert_eq!(
        heard_until_sentinel(&pool, &mut l).await,
        vec![want.clone()]
    );
    // An update of an ended row, and a delete of an ended row: nothing.
    sqlx::query("UPDATE turn SET end_routed_at = now() WHERE id = $1")
        .bind(q)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM turn WHERE id = $1")
        .bind(q)
        .execute(&pool)
        .await
        .unwrap();
    assert!(heard_until_sentinel(&pool, &mut l).await.is_empty());

    // queued -> ended, and the delete of a queued and of a running row.
    let q2 = new_row(&pool, user, "room", "queued").await;
    force_end(&pool, q2).await;
    let q3 = new_row(&pool, user, "room", "queued").await;
    let r = new_row(&pool, user, "other", "running").await;
    for rid in [q3, r] {
        sqlx::query("DELETE FROM turn WHERE id = $1")
            .bind(rid)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(
        heard_until_sentinel(&pool, &mut l).await,
        vec![want.clone(), want, key_hash("c1", "other")]
    );
}

#[tokio::test]
async fn the_slot_hash_covers_empty_refs_and_multibyte_text_by_byte_length() {
    let (pool, _g, user) = world().await;
    let mut l = listener(&pool).await;
    let mut want = Vec::new();
    for conv in ["", "a:b", "héllo ☃"] {
        let rid = new_row(&pool, user, conv, "running").await;
        force_end(&pool, rid).await;
        want.push(key_hash("c1", conv));
    }
    assert_eq!(heard_until_sentinel(&pool, &mut l).await, want);
}

#[tokio::test]
async fn the_slot_notify_is_sent_on_commit_only() {
    let (pool, _g, user) = world().await;
    let mut l = listener(&pool).await;
    let rid = new_row(&pool, user, "room", "running").await;
    let want = key_hash("c1", "room");

    // Rolled back: nothing.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(rid)
    .execute(&mut *tx)
    .await
    .unwrap();
    tx.rollback().await.unwrap();
    assert!(heard_until_sentinel(&pool, &mut l).await.is_empty());

    // Open: the sentinel (committed) arrives alone; the notify follows the commit.
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(rid)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(heard_until_sentinel(&pool, &mut l).await.is_empty());
    tx.commit().await.unwrap();
    assert_eq!(heard_until_sentinel(&pool, &mut l).await, vec![want]);
}

#[tokio::test]
async fn single_mode_turn_end_sends_a_queue_notify_nobody_hears() {
    let (pool, _g, user) = world().await;
    // Through the store's own end(), as a single-replica coordinator does, with no subscriber: nothing fails.
    let a = new_row(&pool, user, "room", "running").await;
    assert!(
        turn::end(&pool, &Fence::fresh(a, OWNER), EndReason::Completed)
            .await
            .unwrap()
    );
    // The same path with a subscriber shows the trigger fired exactly once for it.
    let mut l = listener(&pool).await;
    let b = new_row(&pool, user, "room", "running").await;
    assert!(turn::end(&pool, &Fence::fresh(b, OWNER), EndReason::Failed)
        .await
        .unwrap());
    assert_eq!(
        heard_until_sentinel(&pool, &mut l).await,
        vec![key_hash("c1", "room")]
    );
}
