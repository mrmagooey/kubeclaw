//! Migration 0135 (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D5): the binding columns of `agent_run`, their shape check and
//! their indexes.
use kubeclaw_store::registry::{self, API_CHANNEL_INSTANCE};
use kubeclaw_test_support::fixtures::insert_user;
use sqlx::PgPool;
use uuid::Uuid;

#[tokio::test]
async fn the_migration_file_is_0135_and_applied() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let desc: Option<String> =
        sqlx::query_scalar("SELECT description FROM _sqlx_migrations WHERE version = 135")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(desc.as_deref(), Some("tool call binding"));
    assert!(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations/0135_tool_call_binding.sql")
        .is_file());
}

/// A raw run row with the given binding columns and `started_by`.
async fn insert(
    pool: &PgPool,
    principal: Uuid,
    started_by: &str,
    binding: (Option<Uuid>, Option<Uuid>, Option<&str>, Option<&str>),
) -> Result<(), sqlx::Error> {
    let conv: Uuid = sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(API_CHANNEL_INSTANCE)
    .bind(Uuid::new_v4().to_string())
    .bind(principal)
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, parent_turn_id, \
            parent_tool_use_id, status, profile_snapshot, effective_tools, task_text, started_by, started_via, \
            subject_principal, bound_task_id, bound_task_capability, bound_task_external_id) \
         VALUES (gen_random_uuid(), 'p', 'background', $1, $2, $3, 'r', 't', '', 'pending', '{}'::jsonb, '[]'::jsonb, 'x', $4, \
            CASE WHEN $4 = 'capability' THEN 'capability:echo' END, $5, $6, $7, $8)",
    )
    .bind(principal)
    .bind(conv)
    .bind(API_CHANNEL_INSTANCE)
    .bind(started_by)
    .bind(binding.0)
    .bind(binding.1)
    .bind(binding.2)
    .bind(binding.3)
    .execute(pool)
    .await
    .map(|_| ())
}

fn is_check(e: &sqlx::Error) -> bool {
    e.as_database_error().and_then(|d| d.constraint()) == Some("agent_run_binding_shape")
}

#[tokio::test]
async fn the_check_refuses_partial_bindings_and_a_binding_on_a_non_api_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    registry::ensure_api_channel(&pool).await.unwrap();
    let key = insert_user(&pool, "key", None, "active").await;
    let subject = insert_user(&pool, "subject", None, "active").await;
    let task = Uuid::new_v4();
    insert(&pool, key, "api", (None, None, None, None))
        .await
        .unwrap();
    insert(
        &pool,
        key,
        "api",
        (Some(subject), Some(task), Some("echo"), Some("E-1")),
    )
    .await
    .unwrap();
    for partial in [
        (Some(subject), None, None, None),
        (None, Some(task), Some("echo"), Some("E-1")),
        (Some(subject), Some(task), None, Some("E-1")),
        (Some(subject), Some(task), Some("echo"), None),
    ] {
        let err = insert(&pool, key, "api", partial).await.unwrap_err();
        assert!(is_check(&err), "{partial:?}: {err}");
    }
    for by in ["model", "capability"] {
        let err = insert(
            &pool,
            key,
            by,
            (Some(subject), Some(task), Some("echo"), Some("E-1")),
        )
        .await
        .unwrap_err();
        assert!(is_check(&err), "{by}: {err}");
    }
}

#[tokio::test]
async fn the_binding_indexes_exist() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for name in ["agent_run_subject_idx", "agent_run_bound_task_idx"] {
        let def: Option<String> =
            sqlx::query_scalar("SELECT indexdef FROM pg_indexes WHERE indexname = $1")
                .bind(name)
                .fetch_optional(&pool)
                .await
                .unwrap();
        assert!(
            def.as_deref().is_some_and(|d| d.contains("WHERE")),
            "{name}: {def:?}"
        );
    }
}
