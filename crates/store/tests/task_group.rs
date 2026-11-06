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

use kubeclaw_store::task_group::{self, JoinOutcome, JoinRefusal, GROUP_MAX_TASKS};

async fn join(w: &World, ids: &[TaskId]) -> JoinOutcome {
    task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, ids, 3600).await.unwrap()
}

async fn group_count(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_group").fetch_one(&w.pool).await.unwrap()
}

async fn grouped_count(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task WHERE group_id IS NOT NULL").fetch_one(&w.pool).await.unwrap()
}

#[test]
fn the_group_bounds_are_the_spec_constants_and_the_max_equals_the_running_task_cap() {
    assert_eq!((task_group::GROUP_MIN_TASKS, GROUP_MAX_TASKS), (2, 20));
    assert_eq!(GROUP_MAX_TASKS as i64, task::MAX_RUNNING_TASKS_PER_PRINCIPAL);
    assert_eq!(
        (task_group::GROUP_DEFAULT_WAIT_SECS, task_group::GROUP_MIN_WAIT_SECS, task_group::GROUP_MAX_WAIT_SECS),
        (3600, 60, 86400)
    );
}

#[tokio::test]
async fn joining_two_running_jobs_creates_an_open_group_with_the_size_the_wait_and_the_members() {
    let w = world().await;
    let (a, b, c) = (job(&w, "scan").await, job(&w, "scan").await, job(&w, "scan").await);
    let JoinOutcome::Joined { group } = join(&w, &[a, b]).await else { panic!("expected Joined") };
    let (status, size, ready, next, attempts, conv_ref, instance, wait_ok): (
        String, i16, Option<chrono::DateTime<chrono::Utc>>, Option<chrono::DateTime<chrono::Utc>>, i32, String, String, bool,
    ) = sqlx::query_as(
        "SELECT status, size, ready_at, next_attempt_at, delivery_attempts, conversation_ref, channel_instance_id, \
                wait_until BETWEEN now() + interval '3590 seconds' AND now() + interval '3601 seconds' \
         FROM task_group WHERE id = $1",
    )
    .bind(group)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!((status.as_str(), size, ready, next, attempts), ("open", 2, None, None, 0));
    assert_eq!((conv_ref.as_str(), instance.as_str(), wait_ok), ("c1", "chan-1", true));
    for id in [a, b] {
        assert_eq!(task::get_task(&w.pool, id).await.unwrap().unwrap().group_id, Some(group));
    }
    assert_eq!(task::get_task(&w.pool, c).await.unwrap().unwrap().group_id, None, "positive control: an unjoined task");
}

#[tokio::test]
async fn a_completed_pending_due_task_and_a_cancelled_one_are_joinable() {
    let w = world().await;
    let done = pending_job(&w, "scan").await;
    let cancelled = job(&w, "scan").await;
    end_with(&w, cancelled, "cancelled").await;
    assert!(matches!(join(&w, &[done, cancelled]).await, JoinOutcome::Joined { .. }));
    assert_eq!(grouped_count(&w).await, 2);
}

#[tokio::test]
async fn every_refusal_names_the_first_failing_id_with_its_reason_and_writes_nothing() {
    let w = world().await;
    let ok = job(&w, "scan").await;
    // another principal's task, another conversation's task
    let bob = PrincipalId(insert_user(&w.pool, "bob", None, "active").await);
    let bobs = job_in(&w.pool, bob, w.conv, "c1", "scan").await;
    let conv2 = load_or_create_conversation(&w.pool, "chan-1", "c2").await.unwrap();
    let elsewhere = job_in(&w.pool, w.principal, conv2, "c2", "scan").await;
    let ghost = TaskId(uuid::Uuid::new_v4());
    // already grouped
    let (g1, g2) = (job(&w, "scan").await, job(&w, "scan").await);
    assert!(matches!(join(&w, &[g1, g2]).await, JoinOutcome::Joined { .. }));
    let groups_before = group_count(&w).await;
    // delivered / undeliverable / refused / backing off
    let delivered = pending_job(&w, "scan").await;
    assert!(matches!(
        task::inject_result(&w.pool, delivered, w.conv, &serde_json::json!([]), &serde_json::json!([]), None).await.unwrap(),
        task::InjectOutcome::Injected { .. }
    ));
    let dead = pending_job(&w, "scan").await;
    assert!(task::mark_undeliverable(&w.pool, dead, "channel_gone").await.unwrap());
    let refused = pending_job(&w, "scan").await;
    assert!(task::mark_refused(&w.pool, refused, "authorization").await.unwrap());
    let backing = pending_job(&w, "scan").await;
    sqlx::query("UPDATE task SET next_attempt_at = now() + interval '1 hour' WHERE id = $1").bind(backing.0).execute(&w.pool).await.unwrap();

    let cases: [(TaskId, JoinRefusal); 8] = [
        (bobs, JoinRefusal::NoSuchTask),
        (elsewhere, JoinRefusal::NoSuchTask),
        (ghost, JoinRefusal::NoSuchTask),
        (g1, JoinRefusal::AlreadyGrouped),
        (delivered, JoinRefusal::Delivered),
        (dead, JoinRefusal::Undeliverable),
        (refused, JoinRefusal::Refused),
        (backing, JoinRefusal::InProgress),
    ];
    for (bad, want) in cases {
        // the failing id is SECOND, the valid one first: the refusal names `bad`, and nothing is written (all or nothing)
        assert_eq!(join(&w, &[ok, bad]).await, JoinOutcome::Refused { id: bad, reason: want }, "{want:?}");
        assert_eq!(group_count(&w).await, groups_before, "{want:?}: no group row survives a refusal");
        assert_eq!(task::get_task(&w.pool, ok).await.unwrap().unwrap().group_id, None, "{want:?}: the valid member is untouched");
    }
    // argument order: with two bad ids the FIRST in argument order is named
    assert_eq!(
        join(&w, &[ghost, delivered]).await,
        JoinOutcome::Refused { id: ghost, reason: JoinRefusal::NoSuchTask }
    );
    assert_eq!(
        join(&w, &[delivered, ghost]).await,
        JoinOutcome::Refused { id: delivered, reason: JoinRefusal::Delivered }
    );
    // positive control: the valid pair still joins
    let ok2 = job(&w, "scan").await;
    assert!(matches!(join(&w, &[ok, ok2]).await, JoinOutcome::Joined { .. }));
}

#[tokio::test]
async fn a_duplicate_id_never_joins_and_the_generic_retry_names_the_first_id() {
    let w = world().await;
    let (a, b) = (job(&w, "scan").await, job(&w, "scan").await);
    // `id = ANY($ids)` matches one row for a repeated id, so the count check fails; nothing in the classification explains it
    assert_eq!(join(&w, &[a, a, b]).await, JoinOutcome::Refused { id: a, reason: JoinRefusal::Retry });
    assert_eq!((group_count(&w).await, grouped_count(&w).await), (0, 0));
}

#[tokio::test]
async fn twenty_members_join_and_the_store_refuses_a_count_or_wait_outside_the_bounds() {
    let w = world().await;
    let mut ids = Vec::new();
    for _ in 0..20 {
        ids.push(job(&w, "scan").await);
    }
    let one = task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &ids[..1], 3600).await;
    assert!(one.is_err(), "one id is below GROUP_MIN_TASKS");
    let all21 = {
        // a 21st running job would hit the per-principal running cap; the store's length guard fires before any read
        let mut v = ids.clone();
        v.push(TaskId(uuid::Uuid::new_v4()));
        task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &v, 3600).await
    };
    assert!(all21.is_err(), "21 ids are above GROUP_MAX_TASKS");
    let out = task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &ids, 59).await;
    assert!(out.is_err(), "wait below 60 s");
    let out = task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &ids, 86_401).await;
    assert!(out.is_err(), "wait above 86400 s");
    assert!(matches!(join(&w, &ids).await, JoinOutcome::Joined { .. }), "twenty is the maximum");
    assert_eq!(grouped_count(&w).await, 20);
}

#[tokio::test]
async fn the_maximum_wait_of_24_hours_passes_the_check_constraint_and_one_second_more_is_refused() {
    let w = world().await;
    let (a, b, c, d) = (job(&w, "scan").await, job(&w, "scan").await, job(&w, "scan").await, job(&w, "scan").await);
    // wait_until = now() + 86400 s and created_at = now() in the same transaction: exactly created_at + 24 h, and the CHECK is `<=`
    let ok = task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &[a, b], task_group::GROUP_MAX_WAIT_SECS)
        .await
        .unwrap();
    let JoinOutcome::Joined { group } = ok else { panic!("{ok:?}") };
    let (gap, size): (f64, i16) = sqlx::query_as("SELECT EXTRACT(EPOCH FROM (wait_until - created_at))::float8, size FROM task_group WHERE id = $1")
        .bind(group)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!((gap, size), (86_400.0, 2), "wait_until is exactly 24 h after created_at and the row exists");
    // the store's own validation refuses one second more, before the CHECK could; nothing is written for [c, d]
    let over = task_group::join_group(&w.pool, w.principal, "chan-1", "c1", w.conv, &[c, d], task_group::GROUP_MAX_WAIT_SECS + 1).await;
    assert!(over.is_err(), "86401 s is refused by validation");
    assert_eq!((group_count(&w).await, grouped_count(&w).await), (1, 2));
}

#[tokio::test]
async fn two_overlapping_joins_race_and_exactly_one_wins() {
    let w = world().await;
    let (a, b, c) = (job(&w, "scan").await, job(&w, "scan").await, job(&w, "scan").await);
    let (p1, p2) = (w.pool.clone(), w.pool.clone());
    let (principal, conv) = (w.principal, w.conv);
    let t1 = tokio::spawn(async move { task_group::join_group(&p1, principal, "chan-1", "c1", conv, &[a, b], 3600).await.unwrap() });
    let t2 = tokio::spawn(async move { task_group::join_group(&p2, principal, "chan-1", "c1", conv, &[b, c], 3600).await.unwrap() });
    let (r1, r2) = (t1.await.unwrap(), t2.await.unwrap());
    let joined = [&r1, &r2].iter().filter(|r| matches!(r, JoinOutcome::Joined { .. })).count();
    assert_eq!(joined, 1, "{r1:?} / {r2:?}");
    assert_eq!((group_count(&w).await, grouped_count(&w).await), (1, 2), "one group, two members, the loser left no trace");
}
