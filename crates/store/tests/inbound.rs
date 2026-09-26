use kubeclaw_store::inbound::{mark_inbound_seen, prune_inbound_seen, release_inbound_seen};
use kubeclaw_store::run_migrations;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;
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
                   'ghcr.io/kubeclaw/test@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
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

/// Fix round 1: `release_inbound_seen` undoes a `mark_inbound_seen` row, so
/// a pre-turn failure (e.g. `load_or_create_conversation` erroring after
/// the gate) doesn't permanently drop a legitimate redelivery.
#[tokio::test]
async fn released_key_can_be_marked_seen_again() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-release").await;

    let first = mark_inbound_seen(&pool, "chan-release", "event-r")
        .await
        .expect("query must succeed");
    assert!(first, "the first sighting of a key must proceed");

    release_inbound_seen(&pool, "chan-release", "event-r")
        .await
        .expect("release must succeed");

    let after_release = mark_inbound_seen(&pool, "chan-release", "event-r")
        .await
        .expect("query must succeed");
    assert!(
        after_release,
        "a released key must be seen again as a first sighting"
    );
}

/// Releasing a key that was never marked (or already released) is a no-op,
/// not an error -- the coordinator's pre-turn failure path calls this
/// unconditionally whenever it computed a dedupe key, regardless of
/// exactly how far the `mark_inbound_seen` call got.
#[tokio::test]
async fn releasing_an_unmarked_key_is_a_harmless_no_op() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-release-noop").await;

    release_inbound_seen(&pool, "chan-release-noop", "never-marked")
        .await
        .expect("releasing an unmarked key must not error");

    // Control: the key is still available for a first sighting afterward,
    // i.e. the no-op release didn't leave behind a phantom row.
    let first = mark_inbound_seen(&pool, "chan-release-noop", "never-marked")
        .await
        .expect("query must succeed");
    assert!(first);
}

/// Releasing a key under one instance must not affect the same key under
/// another -- `release_inbound_seen` is scoped by the same
/// `(channel_instance_id, dedupe_key)` primary key `mark_inbound_seen` is.
#[tokio::test]
async fn releasing_a_key_under_one_instance_does_not_affect_another() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-rel-a").await;
    seed_channel_instance(&pool, "chan-rel-b").await;

    mark_inbound_seen(&pool, "chan-rel-a", "shared-key")
        .await
        .expect("query must succeed");
    mark_inbound_seen(&pool, "chan-rel-b", "shared-key")
        .await
        .expect("query must succeed");

    release_inbound_seen(&pool, "chan-rel-a", "shared-key")
        .await
        .expect("release must succeed");

    let a_again = mark_inbound_seen(&pool, "chan-rel-a", "shared-key")
        .await
        .expect("query must succeed");
    assert!(a_again, "chan-rel-a's key must have been released");

    let b_still_seen = mark_inbound_seen(&pool, "chan-rel-b", "shared-key")
        .await
        .expect("query must succeed");
    assert!(
        !b_still_seen,
        "chan-rel-b's key must be untouched by releasing chan-rel-a's"
    );
}

/// Inserts an `inbound_seen` row with an explicit `seen_at`, bypassing
/// `mark_inbound_seen` (which always stamps `now()`) -- the only way to
/// deterministically put a row on either side of `prune_inbound_seen`'s
/// cutoff without a test that depends on wall-clock timing.
async fn seed_inbound_seen_at(
    pool: &PgPool,
    channel_instance_id: &str,
    dedupe_key: &str,
    seen_at: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO inbound_seen (channel_instance_id, dedupe_key, seen_at) VALUES ($1, $2, $3)",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .bind(seen_at)
    .execute(pool)
    .await
    .expect("seed inbound_seen row");
}

async fn inbound_seen_row_exists(
    pool: &PgPool,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> bool {
    let row: Option<String> = sqlx::query_scalar(
        "SELECT dedupe_key FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .fetch_optional(pool)
    .await
    .expect("query inbound_seen");
    row.is_some()
}

/// Bulk-inserts `count` old `inbound_seen` rows under `channel_instance_id`,
/// all stamped with the same `seen_at`, in a single round trip via
/// `generate_series` -- the only practical way to seed thousands of rows
/// for the multi-batch prune test below without one INSERT per row.
async fn seed_many_inbound_seen_at(
    pool: &PgPool,
    channel_instance_id: &str,
    count: i64,
    seen_at: chrono::DateTime<chrono::Utc>,
) {
    sqlx::query(
        "INSERT INTO inbound_seen (channel_instance_id, dedupe_key, seen_at)
         SELECT $1, 'bulk-' || gs, $3 FROM generate_series(1, $2) AS gs",
    )
    .bind(channel_instance_id)
    .bind(count)
    .bind(seen_at)
    .execute(pool)
    .await
    .expect("bulk seed inbound_seen rows");
}

/// A row older than the retention window is pruned; a fresh row is a
/// positive control proving `prune_inbound_seen` doesn't just wipe the
/// whole table -- it must differ from the pruned row only in `seen_at`.
#[tokio::test]
async fn prune_deletes_a_row_older_than_the_window_and_keeps_a_fresh_one() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-prune").await;

    let window = Duration::from_secs(3600); // 1h
    let old_seen_at = chrono::Utc::now() - chrono::Duration::hours(2);
    seed_inbound_seen_at(&pool, "chan-prune", "old-event", old_seen_at).await;

    // Control: a fresh row (seen "now", well inside the window).
    let fresh = mark_inbound_seen(&pool, "chan-prune", "fresh-event")
        .await
        .expect("mark fresh row");
    assert!(fresh);

    let pruned = prune_inbound_seen(&pool, window)
        .await
        .expect("prune must succeed");
    assert_eq!(
        pruned, 1,
        "exactly the one row older than the window must be pruned"
    );

    assert!(
        !inbound_seen_row_exists(&pool, "chan-prune", "old-event").await,
        "the row older than the window must be gone"
    );
    assert!(
        inbound_seen_row_exists(&pool, "chan-prune", "fresh-event").await,
        "control: a fresh row within the window must survive"
    );
}

/// Fix round 1 (quality review): `prune_inbound_seen` batches its `DELETE`
/// (`PRUNE_BATCH_SIZE` rows per statement in `crates/store/src/inbound.rs`,
/// looping until a batch deletes fewer than that) instead of one unbounded
/// `DELETE` over a potentially huge backlog. `5001` -- one more than
/// `PRUNE_BATCH_SIZE` (5000, a private implementation constant not
/// reachable from this external integration-test crate; this literal must
/// be kept in sync with it) -- forces at least two loop iterations, so this
/// is the load-bearing test for the loop actually looping, not just for a
/// single batch happening to cover everything. A fresh row is the control
/// proving the loop still stops at the retention boundary rather than
/// wiping the whole table regardless of age.
#[tokio::test]
async fn prune_batches_across_more_than_one_batch_size_and_keeps_a_fresh_row() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-prune-batch").await;

    const BATCH_PLUS_ONE: i64 = 5001;
    let old_seen_at = chrono::Utc::now() - chrono::Duration::hours(2);
    seed_many_inbound_seen_at(&pool, "chan-prune-batch", BATCH_PLUS_ONE, old_seen_at).await;

    let fresh = mark_inbound_seen(&pool, "chan-prune-batch", "fresh-event")
        .await
        .expect("mark fresh row");
    assert!(fresh);

    let pruned = prune_inbound_seen(&pool, Duration::from_secs(3600))
        .await
        .expect("prune must succeed");
    assert_eq!(
        pruned, BATCH_PLUS_ONE as u64,
        "every old row across both batches must be counted in the total"
    );

    let remaining: i64 =
        sqlx::query_scalar("SELECT count(*) FROM inbound_seen WHERE channel_instance_id = $1")
            .bind("chan-prune-batch")
            .fetch_one(&pool)
            .await
            .expect("count remaining rows");
    assert_eq!(remaining, 1, "only the fresh row must survive pruning");

    assert!(
        inbound_seen_row_exists(&pool, "chan-prune-batch", "fresh-event").await,
        "control: the fresh row specifically must be the survivor, not merely some row"
    );
}

/// `older_than: Duration::ZERO` is the sharpest, most deterministic case:
/// the cutoff is "now", so any row already committed (however recently) is
/// strictly older than it and must be pruned -- proving the comparison is
/// `seen_at < now() - older_than`, not accidentally inverted.
#[tokio::test]
async fn prune_with_a_zero_window_deletes_every_existing_row() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-prune-zero").await;

    mark_inbound_seen(&pool, "chan-prune-zero", "event-a")
        .await
        .expect("mark event-a");
    mark_inbound_seen(&pool, "chan-prune-zero", "event-b")
        .await
        .expect("mark event-b");

    let pruned = prune_inbound_seen(&pool, Duration::ZERO)
        .await
        .expect("prune must succeed");
    assert_eq!(pruned, 2, "a zero-width window prunes every existing row");

    assert!(!inbound_seen_row_exists(&pool, "chan-prune-zero", "event-a").await);
    assert!(!inbound_seen_row_exists(&pool, "chan-prune-zero", "event-b").await);
}
