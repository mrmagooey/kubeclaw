//! Migration 0126: `message.sender_principal_id` is a nullable column with no foreign key and a partial index on the non-null values, and rows written before it read NULL.

use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn db_at(version: i64) -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) =
        kubeclaw_test_support::empty_db_with(PgPoolOptions::new().max_connections(5)).await;
    let mut m = sqlx::migrate!("./migrations");
    m.migrations = m
        .migrations
        .iter()
        .filter(|x| x.version <= version)
        .cloned()
        .collect::<Vec<_>>()
        .into();
    m.run(&pool).await.expect("partial migrate");
    (pool, g)
}

#[tokio::test]
async fn the_column_is_nullable_unconstrained_and_partially_indexed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (ty, nullable): (String, String) = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns WHERE table_name = 'message' AND column_name = 'sender_principal_id'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((ty.as_str(), nullable.as_str()), ("uuid", "YES"));
    let fks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM pg_constraint c JOIN pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = ANY (c.conkey) \
         WHERE c.conrelid = 'message'::regclass AND c.contype = 'f' AND a.attname = 'sender_principal_id'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        fks, 0,
        "no foreign key: erasing a principal must not be blocked or cascade into history"
    );
    let index: Vec<(String,)> = sqlx::query_as(
        "SELECT indexdef FROM pg_indexes WHERE tablename = 'message' AND indexname = 'message_sender_principal_idx'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        index.len(),
        1,
        "the erase scrub needs an index on the column"
    );
    assert!(
        index[0].0.contains("(sender_principal_id)")
            && index[0]
                .0
                .contains("WHERE (sender_principal_id IS NOT NULL)"),
        "partial index on the non-null values: {}",
        index[0].0
    );
}

#[tokio::test]
async fn rows_from_before_the_migration_read_null() {
    let (pool, _g) = db_at(125).await;
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('t', 'registry.example/c@sha256:0000000000000000000000000000000000000000000000000000000000000000', 'brokered', 'none', '{}'::jsonb)")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config) VALUES ('c', 't', '{}'::jsonb)")
        .execute(&pool)
        .await
        .unwrap();
    let conv: uuid::Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('c', 'r') RETURNING id")
        .fetch_one(&pool).await.unwrap();
    sqlx::query("INSERT INTO message (conversation_id, role, content, native_identity) VALUES ($1, 'user', '\"old\"'::jsonb, 'someone')")
        .bind(conv).execute(&pool).await.unwrap();
    sqlx::migrate!("./migrations").run(&pool).await.unwrap();
    let sender: Option<uuid::Uuid> =
        sqlx::query_scalar("SELECT sender_principal_id FROM message WHERE conversation_id = $1")
            .bind(conv)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(sender, None);
    let loaded = kubeclaw_store::conversation::load_context(
        &pool,
        kubeclaw_store::conversation::ConversationId(conv),
    )
    .await
    .unwrap();
    assert_eq!(loaded.messages.len(), 1);
    assert_eq!(
        (
            loaded.messages[0].sender_principal_id,
            loaded.messages[0].sender_username.clone()
        ),
        (None, None)
    );
}
