//! Task groups (docs/specs/2026-10-30-v2-task-join.md): migration 0062, the join transaction, readiness, injection and erasure.
//! Real Postgres via the shared fixture; nothing sleeps.
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskId};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) =
        kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1").await.unwrap();
    World { pool, _g: g, principal, conv }
}

/// A running JOB row of `tool` for `principal` in `(chan-1, conv_ref)`, exactly as the start sequence writes it.
async fn job_in(pool: &PgPool, principal: PrincipalId, conv: ConversationId, conv_ref: &str, tool: &str) -> TaskId {
    let id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(id);
    match task::create_task(
        pool,
        &NewTask {
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: tool,
            external_id: &ext,
            principal,
            channel_instance: "chan-1",
            conversation_ref: conv_ref,
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "background tool x",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

async fn job(w: &World, tool: &str) -> TaskId {
    job_in(&w.pool, w.principal, w.conv, "c1", tool).await
}

/// A terminal status without `complete_task` (the CHECKs of migration 0029 decide the other columns).
async fn end_with(w: &World, id: TaskId, status: &str) {
    let (is_error, preview): (Option<bool>, Option<&str>) = match status {
        "completed" => (Some(false), Some("ok")),
        "failed" => (Some(true), Some("boom")),
        _ => (None, None),
    };
    sqlx::query(
        "UPDATE task SET status = $2::text, ended_at = now(), \
                delivery_status = CASE WHEN $2::text = 'cancelled' THEN 'none' ELSE 'pending' END, \
                next_attempt_at = CASE WHEN $2::text = 'cancelled' THEN NULL ELSE now() END, \
                result_is_error = $3, result_preview = $4, \
                result_content = CASE WHEN $2::text IN ('completed','failed') THEN '[{\"type\":\"text\",\"text\":\"r\"}]'::jsonb END, \
                cancelled_by = CASE WHEN $2::text = 'cancelled' THEN 'system:test' END, \
                cancel_reason = CASE WHEN $2::text = 'cancelled' THEN 'cancelled' END WHERE id = $1",
    )
    .bind(id.0)
    .bind(status)
    .bind(is_error)
    .bind(preview)
    .execute(&w.pool)
    .await
    .unwrap();
}

/// A job that ended `completed`: delivery `pending`, due now.
async fn pending_job(w: &World, tool: &str) -> TaskId {
    let id = job(w, tool).await;
    end_with(w, id, "completed").await;
    id
}

async fn raw_group(w: &World, size: i16) -> sqlx::Result<uuid::Uuid> {
    sqlx::query_scalar(
        "INSERT INTO task_group (principal, conversation_id, channel_instance_id, conversation_ref, size, wait_until) \
         VALUES ($1, $2, 'chan-1', 'c1', $3, now() + interval '1 hour') RETURNING id",
    )
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(size)
    .fetch_one(&w.pool)
    .await
}

#[tokio::test]
async fn migration_0062_creates_task_group_with_its_checks_and_the_member_fk() {
    let w = world().await;
    let v: Option<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE version = 62")
        .fetch_optional(&w.pool)
        .await
        .unwrap();
    assert_eq!(v, Some(62), "0062 is applied");
    // size 2..=20
    for bad in [1i16, 21] {
        assert!(raw_group(&w, bad).await.is_err(), "size {bad} is refused");
    }
    let g = raw_group(&w, 2).await.expect("size 2 is the positive control");
    assert!(raw_group(&w, 20).await.is_ok(), "size 20 is accepted");
    // status vocabulary
    assert!(sqlx::query("UPDATE task_group SET status = 'bogus' WHERE id = $1").bind(g).execute(&w.pool).await.is_err());
    // ready shape: any status but 'open' needs ready_at
    assert!(sqlx::query("UPDATE task_group SET status = 'delivered' WHERE id = $1").bind(g).execute(&w.pool).await.is_err());
    assert!(sqlx::query("UPDATE task_group SET status = 'delivered', ready_at = now() WHERE id = $1")
        .bind(g)
        .execute(&w.pool)
        .await
        .is_ok());
    // the 24 h wait bound
    let over = sqlx::query(
        "INSERT INTO task_group (principal, conversation_id, channel_instance_id, conversation_ref, size, wait_until) \
         VALUES ($1, $2, 'chan-1', 'c1', 2, now() + interval '25 hours')",
    )
    .bind(w.principal.0)
    .bind(w.conv.0)
    .execute(&w.pool)
    .await;
    assert!(over.is_err(), "wait_until beyond created_at + 24 h is refused");
    // the member FK is ON DELETE SET NULL
    let t = job(&w, "scan").await;
    sqlx::query("UPDATE task SET group_id = $1 WHERE id = $2").bind(g).bind(t.0).execute(&w.pool).await.unwrap();
    sqlx::query("DELETE FROM task_group WHERE id = $1").bind(g).execute(&w.pool).await.unwrap();
    let after: Option<uuid::Uuid> = sqlx::query_scalar("SELECT group_id FROM task WHERE id = $1")
        .bind(t.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(after, None, "the task survives its group with group_id NULL");
}

#[tokio::test]
async fn the_task_row_carries_its_group_id() {
    let w = world().await;
    let (a, b) = (job(&w, "scan").await, job(&w, "scan").await);
    let g = raw_group(&w, 2).await.unwrap();
    sqlx::query("UPDATE task SET group_id = $1 WHERE id = $2").bind(g).bind(a.0).execute(&w.pool).await.unwrap();
    assert_eq!(task::get_task(&w.pool, a).await.unwrap().unwrap().group_id, Some(g));
    assert_eq!(task::get_task(&w.pool, b).await.unwrap().unwrap().group_id, None, "positive control: an ungrouped row");
}
