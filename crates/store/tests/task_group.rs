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

async fn joined(w: &World, ids: &[TaskId]) -> uuid::Uuid {
    match join(w, ids).await {
        JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    }
}

async fn rewind_wait(w: &World, group: uuid::Uuid) {
    // `wait_until` may move backwards freely: the 24 h CHECK is an upper bound
    sqlx::query("UPDATE task_group SET wait_until = now() - interval '1 second' WHERE id = $1")
        .bind(group)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_group_is_ready_only_when_every_member_is_terminal_and_cancelled_counts() {
    let w = world().await;
    let (a, b) = (job(&w, "scan").await, job(&w, "scan").await);
    let g = joined(&w, &[a, b]).await;
    assert!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap().is_empty(), "two running members: not ready");
    end_with(&w, a, "completed").await;
    assert!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap().is_empty(), "one still running: not ready");
    assert!(task_group::due_groups(&w.pool, 20).await.unwrap().is_empty(), "an unready group is never due");
    end_with(&w, b, "cancelled").await;
    assert_eq!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap(), vec![g], "completed + cancelled: ready");
    let row = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert!(row.ready_at.is_some() && row.next_attempt_at.is_some() && row.status == "open");
    assert!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap().is_empty(), "ready once");
    let due = task_group::due_groups(&w.pool, 20).await.unwrap();
    assert_eq!(due.iter().map(|d| d.id).collect::<Vec<_>>(), vec![g]);
    // both members stay grouped (a cancelled one keeps its group id for the header's `cancelled:` list)
    assert_eq!(task::get_task(&w.pool, b).await.unwrap().unwrap().group_id, Some(g));
}

#[tokio::test]
async fn wait_expiry_makes_the_group_ready_and_detaches_only_the_running_members() {
    let w = world().await;
    let (done, running) = (job(&w, "scan").await, job(&w, "scan").await);
    let g = joined(&w, &[done, running]).await;
    end_with(&w, done, "completed").await;
    assert!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap().is_empty(), "wait not over, one running");
    rewind_wait(&w, g).await;
    assert_eq!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap(), vec![g]);
    assert_eq!(task::get_task(&w.pool, done).await.unwrap().unwrap().group_id, Some(g), "the finished member stays");
    assert_eq!(task::get_task(&w.pool, running).await.unwrap().unwrap().group_id, None, "the running member leaves");
    // the detached member is an ordinary row again: it completes into the per-row queue
    end_with(&w, running, "completed").await;
    let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 20).await.unwrap().into_iter().map(|r| r.id).collect();
    assert_eq!(queue, vec![running], "only the detached row is in the per-row queue; the grouped one waits for its group");
}

#[tokio::test]
async fn detach_never_leaves_a_running_member_grouped_whatever_the_interleaving() {
    // The detach is ONE statement filtered on status = 'running' and the completion locks the row: whichever commits first, a
    // ready group never holds a running member and a member is never both detached and completed-into-the-group.
    let w = world().await;
    for round in 0..15 {
        let (a, b) = (job(&w, "scan").await, job(&w, "scan").await);
        let g = joined(&w, &[a, b]).await;
        end_with(&w, a, "completed").await;
        rewind_wait(&w, g).await;
        let (p1, p2) = (w.pool.clone(), w.pool.clone());
        let finishing = tokio::spawn(async move {
            sqlx::query(
                "UPDATE task SET status = 'completed', ended_at = now(), delivery_status = 'pending', next_attempt_at = now(), \
                        result_is_error = false, result_preview = 'ok', result_content = '[]'::jsonb WHERE id = $1 AND status = 'running'",
            )
            .bind(b.0)
            .execute(&p1)
            .await
            .unwrap();
        });
        let readying = tokio::spawn(async move { task_group::mark_ready_groups(&p2, 20).await.unwrap() });
        finishing.await.unwrap();
        assert_eq!(readying.await.unwrap(), vec![g], "round {round}");
        let (running_grouped,): (i64,) = sqlx::query_as("SELECT count(*) FROM task WHERE group_id IS NOT NULL AND status = 'running'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
        assert_eq!(running_grouped, 0, "round {round}: no running member stays grouped");
        // The two outcomes are each internally consistent, and only one of them is possible per round:
        //  - detach committed first: b has group_id NULL, completed afterwards as an ordinary row, so it IS in the per-row queue;
        //  - completion committed first: b is terminal, keeps group_id = g and is NOT in the per-row queue (it waits for its group).
        let rb = task::get_task(&w.pool, b).await.unwrap().unwrap();
        let ra = task::get_task(&w.pool, a).await.unwrap().unwrap();
        let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 100).await.unwrap().into_iter().map(|r| r.id).collect();
        assert_eq!(ra.group_id, Some(g), "round {round}: the member that was terminal at readiness keeps the group id");
        assert!(!queue.contains(&a), "round {round}: a terminal grouped member never appears in the per-row queue");
        match rb.group_id {
            None => assert!(queue.contains(&b), "round {round}: detached first, so b delivers alone and is queued"),
            Some(grp) => {
                assert_eq!(grp, g, "round {round}");
                assert!(!queue.contains(&b), "round {round}: completed into the group, so b is not queued alone");
            }
        }
    }
}

#[tokio::test]
async fn a_grouped_row_never_delivers_alone_and_its_stale_lease_fails() {
    let w = world().await;
    let (a, b) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    let free = pending_job(&w, "scan").await;
    let _g = joined(&w, &[a, b]).await;
    let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 20).await.unwrap().into_iter().map(|r| r.id).collect();
    assert_eq!(queue, vec![free], "positive control: the ungrouped row is queued, the grouped ones are not");
    assert!(!task::lease_delivery(&w.pool, a, 600).await.unwrap(), "a stale batch cannot lease a grouped row");
    assert!(task::lease_delivery(&w.pool, free, 600).await.unwrap(), "positive control: the ungrouped row leases");
}

#[tokio::test]
async fn a_join_that_loses_the_lease_race_is_refused_and_one_that_wins_fails_the_stale_lease() {
    let w = world().await;
    let (a, b) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    // the per-row path leased `a` first
    assert!(task::lease_delivery(&w.pool, a, 600).await.unwrap());
    assert_eq!(join(&w, &[a, b]).await, JoinOutcome::Refused { id: a, reason: JoinRefusal::InProgress });
    assert_eq!(group_count(&w).await, 0);
    // a due pending row joins; its stale per-row lease then fails
    let (c, d) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    assert!(matches!(join(&w, &[c, d]).await, JoinOutcome::Joined { .. }));
    assert!(!task::lease_delivery(&w.pool, c, 600).await.unwrap());
}

#[tokio::test]
async fn group_members_come_back_in_creation_order_without_result_content() {
    let w = world().await;
    let (a, b, c) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    let g = joined(&w, &[c, a, b]).await; // argument order is not creation order
    let rows = task_group::group_members(&w.pool, g).await.unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a, b, c]);
    assert!(rows.iter().all(|r| r.result_content.is_none() && r.group_id == Some(g)), "metadata only");
}

#[tokio::test]
async fn defer_lease_and_end_are_conditional_cas_steps() {
    let w = world().await;
    let (a, b) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    let g = joined(&w, &[a, b]).await;
    assert_eq!(task_group::defer_group(&w.pool, g).await.unwrap(), Some(1), "defer works on an open group (it counts an attempt)");
    assert!(!task_group::lease_group(&w.pool, g, 600).await.unwrap(), "an unready group cannot be leased");
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let ready = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert_eq!(ready.delivery_attempts, 1);
    assert!(task_group::lease_group(&w.pool, g, 600).await.unwrap(), "a due ready group leases");
    assert!(!task_group::lease_group(&w.pool, g, 600).await.unwrap(), "the second lease is not due: exactly one worker wins");
    let leased = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert_eq!(leased.delivery_attempts, 1, "a lease is not an attempt");
    assert!(leased.next_attempt_at.unwrap() > chrono::Utc::now() + chrono::Duration::seconds(590));
    assert!(task_group::due_groups(&w.pool, 20).await.unwrap().is_empty(), "a leased group is not due");
    // backoff doubles: 5 s, then 10 s
    assert_eq!(task_group::defer_group(&w.pool, g).await.unwrap(), Some(2));
    let d = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    let wait = (d.next_attempt_at.unwrap() - chrono::Utc::now()).num_seconds();
    assert!((8..=10).contains(&wait), "5 s * 2^1 = 10 s, got {wait}");
    // end: conditional on open; a second end and a stale defer are no-ops
    assert!(task_group::end_group(&w.pool, g, "empty").await.unwrap());
    assert!(!task_group::end_group(&w.pool, g, "refused").await.unwrap());
    assert_eq!(task_group::defer_group(&w.pool, g).await.unwrap(), None);
    assert_eq!(task_group::get_group(&w.pool, g).await.unwrap().unwrap().status, "empty");
}

#[tokio::test]
async fn end_group_on_an_unready_group_is_a_no_op() {
    let w = world().await;
    let (a, b) = (job(&w, "scan").await, job(&w, "scan").await);
    let g = joined(&w, &[a, b]).await;
    assert!(!task_group::end_group(&w.pool, g, "empty").await.unwrap(), "never ready: nothing to end, no CHECK error");
    let row = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert!(row.status == "open" && row.ready_at.is_none());
    // positive control: once ready, the same call ends it
    end_with(&w, a, "completed").await;
    end_with(&w, b, "completed").await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    assert!(task_group::end_group(&w.pool, g, "empty").await.unwrap());
}

#[tokio::test]
async fn an_expired_group_lease_is_retakeable() {
    let w = world().await;
    let (a, b) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    let g = joined(&w, &[a, b]).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    assert!(task_group::lease_group(&w.pool, g, 600).await.unwrap());
    assert!(!task_group::lease_group(&w.pool, g, 600).await.unwrap(), "live lease: second worker loses");
    sqlx::query("UPDATE task_group SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(g)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(task_group::lease_group(&w.pool, g, 600).await.unwrap(), "expired lease: retaken");
}
