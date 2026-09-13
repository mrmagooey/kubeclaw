use kubeclaw_store::conversation::{
    append_message, conversation_history, load_conversation, load_or_create_conversation, Role,
};
use kubeclaw_store::run_migrations;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::ContainerAsync;

async fn test_pool() -> (PgPool, ContainerAsync<Postgres>) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("get mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");
    (pool, container)
}

/// A conversation needs a registered channel_instance to attach to
/// (migration 0005's FK), which in turn needs a channel_manifest row
/// (migration 0003). Sets both up with a throwaway "test-channel" type.
async fn seed_channel_instance(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verified_identity)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                   'brokered', false)
           ON CONFLICT DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("seed channel_manifest");

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(instance_id)
    .execute(pool)
    .await
    .expect("seed channel_instance");
}

#[tokio::test]
async fn load_or_create_conversation_is_idempotent_under_the_same_key() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;

    let first = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .expect("create");
    let second = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .expect("load existing");

    assert_eq!(
        first, second,
        "the same (channel_instance, conversation_ref) key must resolve to one row"
    );
}

#[tokio::test]
async fn load_conversation_denies_rather_than_creates_a_missing_conversation() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;

    let missing = load_conversation(&pool, "chan-1", "C-never-created")
        .await
        .expect("query must succeed");
    assert!(
        missing.is_none(),
        "an originated turn must see a missing conversation as absent, never auto-created"
    );

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "load_conversation must never insert a row as a side effect"
    );
}

#[tokio::test]
async fn conversation_history_errors_rather_than_truncates_past_the_cap() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .unwrap();

    for i in 0..5 {
        append_message(
            &pool,
            conv,
            "user",
            &serde_json::json!({"text": format!("message {i}")}),
        )
        .await
        .expect("append message");
    }

    let under_cap = conversation_history(&pool, conv, 10)
        .await
        .expect("must succeed under the cap");
    assert_eq!(under_cap.len(), 5);
    assert_eq!(under_cap[0].role, Role::User);
    assert_eq!(
        under_cap[0].content,
        serde_json::json!({"text": "message 0"}),
        "history must come back oldest first"
    );

    let over_cap = conversation_history(&pool, conv, 3).await;
    assert!(
        over_cap.is_err(),
        "5 messages against a cap of 3 must error, never silently return only 3 (M2a spec §2)"
    );
}

#[tokio::test]
async fn message_role_is_constrained_to_known_values() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .unwrap();

    let rejected = sqlx::query(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'system', '{}'::jsonb)",
    )
    .bind(conv.0)
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "role must be constrained to user|assistant|tool"
    );
}
