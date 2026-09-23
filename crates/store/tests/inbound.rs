use kubeclaw_store::inbound::mark_inbound_seen;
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
        .max_connections(10)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");
    (pool, container)
}

/// A dedupe key is scoped under `channel_instance`, which is itself scoped
/// under `channel_manifest.type` (migration 0003) -- this seeds both with a
/// throwaway type, mirroring `crates/store/tests/conversation.rs`'s
/// `seed_channel_instance`.
async fn seed_channel_instance(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                   'brokered', 'none')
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
async fn the_first_sighting_of_a_key_proceeds_a_repeat_is_dropped_a_different_key_proceeds() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;

    let first = mark_inbound_seen(&pool, "chan-1", "event-a")
        .await
        .expect("query must succeed");
    assert!(first, "the first sighting of a key must proceed");

    let repeat = mark_inbound_seen(&pool, "chan-1", "event-a")
        .await
        .expect("query must succeed");
    assert!(!repeat, "a repeat of the same key must be a duplicate");

    // Control: a different key on the same instance is unaffected.
    let different_key = mark_inbound_seen(&pool, "chan-1", "event-b")
        .await
        .expect("query must succeed");
    assert!(
        different_key,
        "a different key must not be blocked by an unrelated key's row"
    );
}

/// Twenty rounds of two concurrent inserts racing the same key -- the gate
/// must be atomic (the single `INSERT ... ON CONFLICT DO NOTHING RETURNING`
/// statement, not a check-then-insert with a TOCTOU window), so exactly one
/// of each pair sees `true` no matter how the race lands.
#[tokio::test]
async fn concurrent_calls_on_the_same_key_yield_exactly_one_true_per_round() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-concurrent").await;

    for round in 0..20 {
        let key = format!("event-{round}");
        let (a, b) = tokio::join!(
            mark_inbound_seen(&pool, "chan-concurrent", &key),
            mark_inbound_seen(&pool, "chan-concurrent", &key),
        );
        let (a, b) = (
            a.expect("query must succeed"),
            b.expect("query must succeed"),
        );
        assert_eq!(
            (a as u8) + (b as u8),
            1,
            "round {round}: exactly one of two concurrent calls on the same key must win, got a={a} b={b}"
        );
    }
}

#[tokio::test]
async fn a_key_seen_under_one_instance_does_not_block_the_same_key_under_another() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-a").await;
    seed_channel_instance(&pool, "chan-b").await;

    let under_a = mark_inbound_seen(&pool, "chan-a", "shared-key")
        .await
        .expect("query must succeed");
    assert!(under_a);

    let under_b = mark_inbound_seen(&pool, "chan-b", "shared-key")
        .await
        .expect("query must succeed");
    assert!(
        under_b,
        "the same dedupe_key under a different channel_instance_id must not be blocked"
    );
}
