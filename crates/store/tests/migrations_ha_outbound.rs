//! Migration 0117 (HA-D15, HA-D16, HA-D18): `channel_session`, the widened `channel_outbound` and `credential_generation`. The outbound
//! backfill runs against rows seeded at version 116.

use kubeclaw_test_support::fixtures::insert_channel;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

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

async fn insert_replica(pool: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, schema_version, mode) \
         VALUES (gen_random_uuid(), 'p', '10.0.0.1', 1, 2, 3, false, '0.1.0', 117, 'active') RETURNING id",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn insert_session(pool: &PgPool, channel: &str, replica: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO channel_session (session_id, channel_instance_id, instance, features, credential_hash) \
         VALUES (gen_random_uuid(), $1, $2, '{}'::jsonb, 'h')",
    )
    .bind(channel)
    .bind(replica)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn fresh() -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    migrate_to(&pool, 117).await;
    insert_channel(&pool, "c1", "none").await;
    (pool, g)
}

#[tokio::test]
async fn old_outbound_rows_keep_their_meaning_after_the_migration() {
    let (pool, _g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    migrate_to(&pool, 116).await;
    insert_channel(&pool, "c1", "none").await;
    for (turn, attempts) in [("never", 0), ("sent-once", 1), ("sent-often", 5)] {
        sqlx::query(
            "INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame, attempts, enqueued_at) \
             VALUES ('c1', $1, 'r', '\\x01', $2, now() - interval '1 hour')",
        )
        .bind(turn)
        .bind(attempts)
        .execute(&pool)
        .await
        .unwrap();
    }
    migrate_to(&pool, 117).await;
    let rows: Vec<(String, String, i32, bool, bool)> = sqlx::query_as(
        "SELECT turn_id, kind, seq, redeliver, sent_at IS NOT NULL AND sent_at = enqueued_at FROM channel_outbound ORDER BY turn_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![
            ("never".into(), "end".into(), 0, true, false),
            ("sent-often".into(), "end".into(), 0, true, true),
            ("sent-once".into(), "end".into(), 0, true, true),
        ]
    );
    let unsent: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_outbound WHERE sent_at IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(unsent, 1);
}

#[tokio::test]
async fn the_unique_key_is_instance_turn_kind_seq() {
    let (pool, _g) = fresh().await;
    let insert = |kind: &'static str, seq: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame, kind, seq) \
                 VALUES ('c1', 't1', 'r', '\\x01', $1, $2)",
            )
            .bind(kind)
            .bind(seq)
            .execute(&pool)
            .await
        }
    };
    insert("start", 0).await.unwrap();
    insert("end", 0).await.unwrap();
    insert("approval_request", 1).await.unwrap();
    insert("approval_request", 2).await.unwrap();
    assert!(insert("end", 0).await.is_err());
    assert!(insert("bogus", 0).await.is_err());
}

#[tokio::test]
async fn a_channel_session_needs_its_instance_row_and_cascades_with_the_channel_instance() {
    let (pool, _g) = fresh().await;
    let replica = insert_replica(&pool).await;
    assert!(
        insert_session(&pool, "missing", replica).await.is_err(),
        "no channel instance"
    );
    assert!(
        insert_session(&pool, "c1", Uuid::new_v4()).await.is_err(),
        "no replica row"
    );
    insert_session(&pool, "c1", replica).await.unwrap();
    sqlx::query("DELETE FROM channel_instance WHERE id = 'c1'")
        .execute(&pool)
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_session")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_replica_row_with_sessions_cannot_be_deleted() {
    let (pool, _g) = fresh().await;
    let replica = insert_replica(&pool).await;
    insert_session(&pool, "c1", replica).await.unwrap();
    let res = sqlx::query("DELETE FROM coordinator_instance WHERE id = $1")
        .bind(replica)
        .execute(&pool)
        .await;
    assert!(res.is_err());
    sqlx::query("DELETE FROM channel_session")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM coordinator_instance WHERE id = $1")
        .bind(replica)
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn the_state_check_admits_sent() {
    let (pool, _g) = fresh().await;
    sqlx::query(
        "INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame) VALUES ('c1', 't', 'r', '\\x01')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("UPDATE channel_outbound SET state = 'sent', end_frame = NULL")
        .execute(&pool)
        .await
        .unwrap();
    let res = sqlx::query("UPDATE channel_outbound SET state = 'bogus'")
        .execute(&pool)
        .await;
    assert!(res.is_err());
    let gen: i64 =
        sqlx::query_scalar("SELECT credential_generation FROM channel_instance WHERE id = 'c1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(gen, 0);
}
