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

/// Regression test for the count-then-fetch race: `conversation_history`
/// used to run `SELECT count(*)` and the row fetch as two separate
/// queries, leaving a window in which a concurrent `append_message` (M2a
/// Task 7: a fired schedule and an inbound message can both append to the
/// same conversation) could land between them and slip more than `cap`
/// rows back to the caller *without* an error -- the exact silent-overrun
/// the cap exists to prevent.
///
/// A single race is inherently non-deterministic to force from outside, so
/// this runs many trials of "append one more message" concurrently with
/// "read history capped at `cap`" and asserts the invariant that must hold
/// regardless of which side the database serializes first: any `Ok` result
/// must never carry more than `cap` rows. Under the old two-query
/// implementation this assertion was reachable to fail (a message landing
/// between the count and the fetch would slip through as this exact
/// success case); under the current single-query (`LIMIT cap + 1`,
/// evaluated against one statement snapshot) implementation it cannot,
/// because the returned rows and the count that would trigger the cap
/// error always come from the same query.
#[tokio::test]
async fn conversation_history_never_returns_more_than_cap_rows_under_concurrent_append() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let cap = 3usize;

    for i in 0..20 {
        let conv = load_or_create_conversation(&pool, "chan-1", &format!("C-race-{i}"))
            .await
            .unwrap();
        for j in 0..cap {
            append_message(
                &pool,
                conv,
                "user",
                &serde_json::json!({"text": format!("seed {j}")}),
            )
            .await
            .expect("seed message");
        }

        let append_pool = pool.clone();
        let read_pool = pool.clone();
        let append_fut = async move {
            append_message(
                &append_pool,
                conv,
                "user",
                &serde_json::json!({"text": "the concurrent (cap+1)th message"}),
            )
            .await
            .expect("concurrent append")
        };
        let read_fut = async move { conversation_history(&read_pool, conv, cap).await };

        let (_, result) = tokio::join!(append_fut, read_fut);
        if let Ok(rows) = result {
            assert!(
                rows.len() <= cap,
                "iteration {i}: conversation_history returned {} rows against a cap of {cap} -- \
                 a concurrent append slipped past the cap check unerrored",
                rows.len()
            );
        }
    }
}
