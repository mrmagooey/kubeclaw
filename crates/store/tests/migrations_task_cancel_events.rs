//! Migration 0132 (docs/specs/2026-12-29-v2-task-cancel-events.md 4.4): the outbox status CHECK accepts `cancelled`, and the
//! conversation-delete trigger writes the event rows of the tasks it cancels.
use kubeclaw_store::task_event_outbox::hook_names;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(4))
        .await
}

async fn trigger_source(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT prosrc FROM pg_proc WHERE proname = 'cancel_tasks_of_conversation'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_migration_file_is_0132_and_applied() {
    let (pool, _g) = pool().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 132")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("task cancel events"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0132_task_cancel_events.sql")
        .is_file());
}

#[tokio::test]
async fn the_outbox_status_check_accepts_cancelled_and_refuses_running_and_unknown() {
    let (pool, _g) = pool().await;
    let checks: Vec<String> = sqlx::query_scalar(
        "SELECT conname FROM pg_constraint WHERE conrelid = 'task_event_outbox'::regclass AND contype = 'c' ORDER BY conname",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(checks, ["task_event_outbox_status_check"]);
    let principal = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-1", "none").await;
    let task: Uuid = sqlx::query_scalar(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
                           origin_turn_id, description, deadline_at) \
         VALUES ('capability', 'echo', 'e1', 'e1', $1, 'chan-1', 'c1', 't1', 'd', now() + interval '1 hour') RETURNING id",
    )
    .bind(principal)
    .fetch_one(&pool)
    .await
    .unwrap();
    let insert = |status: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query(
                "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
                 VALUES (gen_random_uuid(), $1, $2, 'x', $3, now())",
            )
            .bind(task)
            .bind(principal)
            .bind(status)
            .execute(&pool)
            .await
        }
    };
    for ok in ["completed", "failed", "timed_out", "cancelled"] {
        insert(ok).await.unwrap_or_else(|e| panic!("{ok}: {e}"));
    }
    for bad in ["running", "bogus"] {
        let err = insert(bad).await.expect_err(bad);
        let code = err
            .as_database_error()
            .and_then(|d| d.code())
            .map(|c| c.into_owned());
        assert_eq!(code.as_deref(), Some("23514"), "{bad}: {err}");
    }
}

#[tokio::test]
async fn the_trigger_function_is_the_new_body() {
    let (pool, _g) = pool().await;
    let src = trigger_source(&pool).await;
    for needle in [
        "task_event_outbox",
        "kubeclaw.on_task_complete",
        "kubeclaw/on_task_complete",
        "egress_workload",
        "parent_task_id IS NULL",
        "authz_audit",
        "group_id = NULL",
        "ORDER BY (parent_task_id IS NOT NULL), id",
    ] {
        assert!(src.contains(needle), "{needle} missing from:\n{src}");
    }
}

#[tokio::test]
async fn the_trigger_spellings_are_the_hook_names() {
    let (pool, _g) = pool().await;
    let src = trigger_source(&pool).await;
    let start = src.find("ARRAY[").expect("the hook array literal");
    let end = start + src[start..].find(']').unwrap();
    let literals: Vec<&str> = src[start + "ARRAY[".len()..end]
        .split(',')
        .map(|s| s.trim().trim_matches('\''))
        .collect();
    assert_eq!(literals, hook_names());
    assert_eq!(
        src.matches("ARRAY[").count(),
        1,
        "one hook array in the body"
    );
}
