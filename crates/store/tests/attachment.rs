//! Task 1 (docs/specs/2026-09-27-v2-attachments.md A1, A5, A6, A7):
//! blob storage, ownership lookup, message binding, orphan sweep.

use kubeclaw_store::attachment::{
    bind_attachments, fetch_blob_bytes, fetch_owned_blob, insert_blob, sweep_orphaned_blobs,
};
use kubeclaw_store::conversation::{
    append_user_message_with_attachments, load_or_create_conversation,
};
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[tokio::test]
async fn insert_blob_dedupes_on_the_same_instance_and_sha256() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-dedupe").await;
    let first = insert_blob(&pool, "chan-dedupe", SHA_A, "image/png", 3, b"abc")
        .await
        .expect("first insert");
    // Positive control: distinguishable inputs so a bug that always
    // returned the FIRST insert's row (rather than genuinely deduping)
    // would be caught -- the second call's mime/size differ but must be
    // ignored in favor of the already-stored row (A3: dedupe by
    // (instance, sha256), not by the newly-presented metadata).
    let second = insert_blob(&pool, "chan-dedupe", SHA_A, "image/gif", 999, b"xyz")
        .await
        .expect("second insert (dedupe)");
    assert_eq!(first, second);
    assert_eq!(second.mime, "image/png");
    assert_eq!(second.size, 3);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM blob")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "a dedupe must not create a second row");
}

#[tokio::test]
async fn fetch_owned_blob_refuses_a_different_instance_control_the_owner_succeeds() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-owner").await;
    insert_channel(&pool, "chan-other").await;
    insert_blob(&pool, "chan-owner", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    assert!(fetch_owned_blob(&pool, "chan-other", SHA_A)
        .await
        .unwrap()
        .is_none());
    let owned = fetch_owned_blob(&pool, "chan-owner", SHA_A).await.unwrap();
    assert!(owned.is_some(), "the actual owner must still resolve it");
}

#[tokio::test]
async fn fetch_blob_bytes_returns_exactly_what_was_stored() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-bytes").await;
    insert_blob(&pool, "chan-bytes", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let bytes = fetch_blob_bytes(&pool, "chan-bytes", SHA_A).await.unwrap();
    assert_eq!(bytes, Some(b"abc".to_vec()));
    assert_eq!(
        fetch_blob_bytes(&pool, "chan-bytes", "not-a-real-sha")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_referenced_blob_survives_the_sweep_and_an_unreferenced_one_past_grace_is_swept() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-sweep").await;
    insert_blob(&pool, "chan-sweep", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let conv = load_or_create_conversation(&pool, "chan-sweep", "conv-1")
        .await
        .unwrap();
    let content = serde_json::json!([{"type": "kubeclaw_attachment", "sha256": SHA_A, "mime": "image/png", "size": 3}]);
    append_user_message_with_attachments(&pool, conv, &content, "chan-sweep", &[SHA_A.to_string()])
        .await
        .unwrap();
    // Backdate created_at past the 1h grace so the sweep's age check
    // alone doesn't hide the reference check under test.
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 = $1")
        .bind(SHA_A)
        .execute(&pool)
        .await
        .unwrap();
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 0, "a still-referenced blob must not be swept");
    assert!(fetch_owned_blob(&pool, "chan-sweep", SHA_A)
        .await
        .unwrap()
        .is_some());

    // Delete the referencing message row directly in SQL -- standing in
    // for a future conversation-delete, since none exists yet (A7's own
    // honest retention statement) -- which cascades message_attachment
    // and frees the blob to be swept.
    sqlx::query("DELETE FROM message WHERE conversation_id = $1")
        .bind(conv.0)
        .execute(&pool)
        .await
        .unwrap();
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 1);
    assert!(fetch_owned_blob(&pool, "chan-sweep", SHA_A)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn the_orphan_sweep_respects_the_one_hour_grace() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-grace").await;
    insert_blob(&pool, "chan-grace", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    // Fresh, unreferenced upload -- must survive a sweep run immediately
    // after (the grace period for an upload never followed by an
    // inbound, A7).
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 0);
    assert!(fetch_owned_blob(&pool, "chan-grace", SHA_A)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn bind_attachments_records_ord_in_the_given_order() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-ord").await;
    insert_blob(&pool, "chan-ord", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let sha_b = "b".repeat(64);
    insert_blob(&pool, "chan-ord", &sha_b, "image/png", 3, b"def")
        .await
        .unwrap();
    let conv = load_or_create_conversation(&pool, "chan-ord", "conv-2")
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let message_id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    bind_attachments(
        &mut tx,
        message_id,
        "chan-ord",
        &[SHA_A.to_string(), sha_b.clone()],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let ords: Vec<(String, i32)> = sqlx::query_as(
        "SELECT sha256, ord FROM message_attachment WHERE message_id = $1 ORDER BY ord",
    )
    .bind(message_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(ords, vec![(SHA_A.to_string(), 0), (sha_b, 1)]);
}
