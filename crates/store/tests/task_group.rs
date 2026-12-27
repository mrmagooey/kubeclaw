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
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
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
            parent: None,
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
        task::inject_result(&w.pool, delivered, w.conv, &serde_json::json!([]), &serde_json::json!([]), None, None).await.unwrap(),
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
    assert!(task_group::due_groups(&w.pool, 20, None).await.unwrap().is_empty(), "an unready group is never due");
    end_with(&w, b, "cancelled").await;
    assert_eq!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap(), vec![g], "completed + cancelled: ready");
    let row = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert!(row.ready_at.is_some() && row.next_attempt_at.is_some() && row.status == "open");
    assert!(task_group::mark_ready_groups(&w.pool, 20).await.unwrap().is_empty(), "ready once");
    let due = task_group::due_groups(&w.pool, 20, None).await.unwrap();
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
    let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 20, None).await.unwrap().into_iter().map(|r| r.id).collect();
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
        let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 100, None).await.unwrap().into_iter().map(|r| r.id).collect();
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
    let queue: Vec<TaskId> = task::pending_deliveries(&w.pool, 20, None).await.unwrap().into_iter().map(|r| r.id).collect();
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
    assert!(task_group::due_groups(&w.pool, 20, None).await.unwrap().is_empty(), "a leased group is not due");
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

use kubeclaw_store::task::{InjectOutcome, OutputFlip};
use kubeclaw_store::task_output as out;
use serde_json::json;
use sha2::Digest;

fn sha_of(bytes: &[u8]) -> String {
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// A running job that uploaded and FINISHED `bytes`, then ended `completed` (delivery pending, due).
async fn job_with_output(w: &World, bytes: &[u8]) -> (TaskId, String) {
    let id = job(w, "scan").await;
    out::stage_chunk(&w.pool, id, 0, bytes, 32 * 1024 * 1024).await.unwrap();
    assert!(matches!(out::finish_output(&w.pool, id).await.unwrap(), out::FinishOutcome::Finished { .. }));
    end_with(w, id, "completed").await;
    (id, sha_of(bytes))
}

fn contents(ids: &[TaskId]) -> (serde_json::Value, Vec<serde_json::Value>) {
    let uses: Vec<_> = ids
        .iter()
        .map(|i| json!({"type": "tool_use", "id": format!("toolu_task_{}", i.0.simple()), "name": "kubeclaw/task_result", "input": {"task_id": i.0.to_string()}}))
        .collect();
    let results: Vec<_> = ids
        .iter()
        .map(|i| json!([{"type": "tool_result", "tool_use_id": format!("toolu_task_{}", i.0.simple()), "content": format!("framed {}", i.0), "is_error": false}]))
        .collect();
    (json!(uses), results)
}

async fn roles(w: &World) -> Vec<String> {
    sqlx::query_scalar("SELECT role FROM message WHERE conversation_id = $1 ORDER BY id")
        .bind(w.conv.0)
        .fetch_all(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn inject_group_results_records_the_resume_state_and_nothing_on_already_handled() {
    use kubeclaw_store::turn::{get, insert_running, NewTurn, ResumePhase, TurnKind, TurnLink};
    let w = world().await;
    let mut turns = Vec::new();
    for _ in 0..2 {
        let id = uuid::Uuid::new_v4();
        let row = NewTurn {
            id,
            kind: TurnKind::TaskGroupResult,
            channel_instance_id: "chan-1".into(),
            // One running row per conversation key (migration 0114).
            conversation_ref: format!("c1-{id}"),
            principal_id: w.principal.0,
            conversation_id: Some(w.conv.0),
            source_ref: None,
            payload: None,
            owner: uuid::Uuid::from_u128(1),
            lease: std::time::Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        };
        let mut conn = w.pool.acquire().await.unwrap();
        insert_running(&mut conn, &row).await.unwrap();
        turns.push(id);
    }
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    let link = |id| TurnLink { id, kind: TurnKind::TaskGroupResult, started_via: None, owner: uuid::Uuid::from_u128(1), execution: 0 };
    let InjectOutcome::Injected { .. } =
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, Some(link(turns[0])))
            .await
            .unwrap()
    else {
        panic!("expected Injected")
    };
    let last: i64 = sqlx::query_scalar("SELECT max(id) FROM message WHERE conversation_id = $1")
        .bind(w.conv.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    let rec = get(&w.pool, turns[0]).await.unwrap().unwrap().resume_record().unwrap();
    assert_eq!(rec.phase, ResumePhase::Input);
    assert_eq!(
        (rec.input_last_id, rec.task_ids, rec.group_id),
        (Some(last), vec![ids[0].0, ids[1].0], Some(g)),
        "the last injected row, the members in injection order, the group"
    );
    assert!(task_group::is_delivered(&w.pool, g).await.unwrap());
    assert!(kubeclaw_store::task::all_delivered(&w.pool, &[ids[0].0, ids[1].0]).await.unwrap());
    assert!(!kubeclaw_store::task::all_delivered(&w.pool, &[ids[0].0, uuid::Uuid::new_v4()]).await.unwrap());
    assert!(!kubeclaw_store::task::all_delivered(&w.pool, &[]).await.unwrap());
    // AlreadyHandled writes nothing.
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, Some(link(turns[1])))
            .await
            .unwrap(),
        InjectOutcome::AlreadyHandled
    ));
    assert!(get(&w.pool, turns[1]).await.unwrap().unwrap().resume.is_none());
}

#[tokio::test]
async fn inject_group_results_persists_one_assistant_row_and_one_tool_row_per_member() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    let InjectOutcome::Injected { assistant_id, tool_id } =
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap()
    else {
        panic!("expected Injected")
    };
    assert_eq!(roles(&w).await, vec!["assistant", "tool", "tool", "tool"], "one assistant, one Tool row per result (Ruling 1)");
    let rows: Vec<(i64, String, serde_json::Value)> =
        sqlx::query_as("SELECT id, role, content FROM message WHERE conversation_id = $1 ORDER BY id")
            .bind(w.conv.0)
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert_eq!(rows[0].0, assistant_id);
    assert_eq!(rows[1].0, tool_id, "tool_id is the first tool row");
    assert_eq!(rows[0].2.as_array().unwrap().len(), 3, "the assistant row holds all three tool_use blocks, in creation order");
    for (i, id) in ids.iter().enumerate() {
        assert_eq!(rows[0].2[i]["input"]["task_id"], id.0.to_string());
        let block = &rows[i + 1].2[0];
        assert_eq!(rows[i + 1].2.as_array().unwrap().len(), 1, "exactly one tool_result per Tool row");
        assert_eq!(block["tool_use_id"], rows[0].2[i]["id"], "each result pairs with its own tool_use");
    }
    let delivered: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE group_id = $1 AND delivery_status = 'delivered' AND result_content IS NULL")
        .bind(g)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(delivered, 3);
    assert_eq!(task_group::get_group(&w.pool, g).await.unwrap().unwrap().status, "delivered");
    // exactly once: the second call adds nothing
    assert_eq!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::AlreadyHandled
    );
    assert_eq!(roles(&w).await.len(), 4);
}

#[tokio::test]
async fn one_member_that_cannot_flip_rolls_back_the_whole_group() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    // the SECOND member was delivered alone behind our back (cannot happen through the API; the flip must still hold)
    sqlx::query("UPDATE task SET delivery_status = 'delivered', delivered_at = now(), result_content = NULL WHERE id = $1")
        .bind(ids[1].0)
        .execute(&w.pool)
        .await
        .unwrap();
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    assert_eq!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::AlreadyHandled
    );
    assert!(roles(&w).await.is_empty(), "no message row");
    let first = task::get_task(&w.pool, ids[0]).await.unwrap().unwrap();
    assert_eq!(first.delivery, task::DeliveryStatus::Pending, "the first member's flip rolled back");
    assert!(task::load_result_content(&w.pool, ids[0]).await.unwrap().is_some(), "and its content is intact");
    assert_eq!(task_group::get_group(&w.pool, g).await.unwrap().unwrap().status, "open");
}

#[tokio::test]
async fn a_member_of_another_group_or_conversation_never_flips() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    let stranger = pending_job(&w, "scan").await; // ungrouped
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&[ids[0], stranger]);
    let members = vec![(ids[0], None), (stranger, None)];
    assert_eq!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::AlreadyHandled,
        "an ungrouped row is not this group's member"
    );
    let other = load_or_create_conversation(&w.pool, "chan-1", "c2").await.unwrap();
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    assert_eq!(
        task_group::inject_group_results(&w.pool, g, other, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::AlreadyHandled,
        "a wrong conversation inserts nothing"
    );
    assert!(roles(&w).await.is_empty());
    // positive control
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
}

#[tokio::test]
async fn outputs_flip_per_member_and_bind_distinct_blobs_to_the_assistant_row_in_order() {
    let w = world().await;
    let (a, sha_a) = job_with_output(&w, b"first report").await;
    let (b, sha_b) = job_with_output(&w, b"second report").await;
    let (c, sha_c) = job_with_output(&w, b"first report").await; // identical bytes: one blob, one ord
    let plain = pending_job(&w, "scan").await;
    assert_eq!(sha_a, sha_c);
    let ids = [a, b, c, plain];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members = vec![
        (a, Some(OutputFlip { sha256: &sha_a, bind: true })),
        (b, Some(OutputFlip { sha256: &sha_b, bind: true })),
        (c, Some(OutputFlip { sha256: &sha_c, bind: true })),
        (plain, None),
    ];
    let bind = vec![sha_a.clone(), sha_b.clone()];
    let InjectOutcome::Injected { assistant_id, .. } =
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &bind, &asst, &tools, None).await.unwrap()
    else {
        panic!("expected Injected")
    };
    let bound: Vec<(i64, String, i32)> = sqlx::query_as("SELECT message_id, sha256, ord FROM message_attachment ORDER BY ord")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(bound, vec![(assistant_id, sha_a.clone(), 0), (assistant_id, sha_b.clone(), 1)], "distinct shas in creation order");
    let cleared: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE group_id = $1 AND output_sha256 IS NULL AND output_size IS NULL")
        .bind(g)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(cleared, 4, "every member's output columns are cleared");
}

#[tokio::test]
async fn an_output_that_changed_since_the_read_makes_the_whole_group_already_handled_and_clears_nothing() {
    let w = world().await;
    let (a, sha_a) = job_with_output(&w, b"report a").await;
    let (b, sha_b) = job_with_output(&w, b"report b").await;
    let g = joined(&w, &[a, b]).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    // member b's output was replaced after the preview was read: the flip compares the sha and finds another
    sqlx::query("UPDATE task SET output_sha256 = $2 WHERE id = $1").bind(b.0).bind("e".repeat(64)).execute(&w.pool).await.unwrap();
    let (asst, tools) = contents(&[a, b]);
    let members = vec![(a, Some(OutputFlip { sha256: &sha_a, bind: true })), (b, Some(OutputFlip { sha256: &sha_b, bind: true }))];
    let bind = vec![sha_a.clone(), sha_b.clone()];
    assert_eq!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &bind, &asst, &tools, None).await.unwrap(),
        InjectOutcome::AlreadyHandled
    );
    assert!(roles(&w).await.is_empty());
    let still: Option<String> = sqlx::query_scalar("SELECT output_sha256 FROM task WHERE id = $1").bind(a.0).fetch_one(&w.pool).await.unwrap();
    assert_eq!(still.as_deref(), Some(sha_a.as_str()), "member a's output is NOT cleared or marked delivered by a failed group injection");
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM message_attachment").fetch_one(&w.pool).await.unwrap(), 0);
    assert_eq!(task::get_task(&w.pool, a).await.unwrap().unwrap().delivery, task::DeliveryStatus::Pending);
}

#[tokio::test]
async fn nul_bytes_in_the_framed_text_are_scrubbed_like_inject_result() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, mut tools) = contents(&ids);
    tools[0][0]["content"] = json!("a\u{0}b");
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
    let text: String = sqlx::query_scalar("SELECT content->0->>'content' FROM message WHERE role = 'tool' ORDER BY id LIMIT 1")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    // `scrub_nul` (crates/store/src/text.rs, the fn `inject_result` uses) REPLACES each NUL with U+FFFD; it does not drop it
    assert_eq!(text, "a\u{FFFD}b");
}

#[tokio::test]
async fn duplicate_bind_shas_bind_once_and_a_bind_false_member_still_clears_its_columns() {
    let w = world().await;
    let (a, sha_a) = job_with_output(&w, b"same bytes").await;
    let (b, _) = job_with_output(&w, b"same bytes").await;
    let (c, sha_c) = job_with_output(&w, b"withheld").await;
    let ids = [a, b, c];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members = vec![
        (a, Some(OutputFlip { sha256: &sha_a, bind: true })),
        (b, Some(OutputFlip { sha256: &sha_a, bind: true })),
        (c, Some(OutputFlip { sha256: &sha_c, bind: false })),
    ];
    let bind = vec![sha_a.clone(), sha_a.clone()]; // not distinct on purpose: the function de-duplicates
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &bind, &asst, &tools, None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
    let bound: Vec<(String, i32)> = sqlx::query_as("SELECT sha256, ord FROM message_attachment ORDER BY ord")
        .fetch_all(&w.pool)
        .await
        .unwrap();
    assert_eq!(bound, vec![(sha_a.clone(), 0)], "one binding; the bind=false member's blob is not bound");
    let cleared: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE group_id = $1 AND output_sha256 IS NULL AND output_size IS NULL")
        .bind(g)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(cleared, 3, "bind=false still clears the columns");
}

#[tokio::test]
async fn a_missing_blob_rolls_back_the_whole_injection() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    let err = task_group::inject_group_results(&w.pool, g, w.conv, &members, &["f".repeat(64)], &asst, &tools, None).await.unwrap_err();
    assert!(err.downcast_ref::<kubeclaw_store::attachment::BlobGone>().is_some(), "{err:#}");
    assert!(roles(&w).await.is_empty());
    assert_eq!(task::get_task(&w.pool, ids[0]).await.unwrap().unwrap().delivery, task::DeliveryStatus::Pending);
    assert_eq!(task_group::get_group(&w.pool, g).await.unwrap().unwrap().status, "open");
    // positive control
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
}

#[tokio::test]
async fn shape_mismatches_and_orphaned_members_are_errors_that_write_nothing() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let all: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    // too few tool rows
    assert!(task_group::inject_group_results(&w.pool, g, w.conv, &all, &[], &asst, &tools[..2], None).await.is_err());
    // assistant row with the wrong number of tool_use blocks
    let (short_asst, _) = contents(&ids[..2]);
    assert!(task_group::inject_group_results(&w.pool, g, w.conv, &all, &[], &short_asst, &tools, None).await.is_err());
    // no members
    assert!(task_group::inject_group_results(&w.pool, g, w.conv, &[], &[], &asst, &[], None).await.is_err());
    // a strict subset leaves a pending member behind
    let (sub_asst, sub_tools) = contents(&ids[..2]);
    assert!(task_group::inject_group_results(&w.pool, g, w.conv, &all[..2], &[], &sub_asst, &sub_tools, None).await.is_err());
    assert!(roles(&w).await.is_empty());
    assert_eq!(task::get_task(&w.pool, ids[0]).await.unwrap().unwrap().delivery, task::DeliveryStatus::Pending);
    assert_eq!(task_group::get_group(&w.pool, g).await.unwrap().unwrap().status, "open");
    // positive control
    assert!(matches!(
        task_group::inject_group_results(&w.pool, g, w.conv, &all, &[], &asst, &tools, None).await.unwrap(),
        InjectOutcome::Injected { .. }
    ));
}

#[tokio::test]
async fn an_erase_holding_the_conversation_lock_cannot_deadlock_the_flip() {
    let w = world().await;
    let ids = [pending_job(&w, "scan").await, pending_job(&w, "scan").await];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    // the erase side: conversation FOR UPDATE first, as `erase_core` does
    let mut erase_tx = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE").bind(w.conv.0).execute(&mut *erase_tx).await.unwrap();
    let (pool, conv) = (w.pool.clone(), w.conv);
    let (asst, tools) = contents(&ids);
    let members: Vec<_> = ids.iter().map(|i| (*i, None)).collect();
    let flip = tokio::spawn(async move { task_group::inject_group_results(&pool, g, conv, &members, &[], &asst, &tools, None).await });
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert!(!flip.is_finished(), "the flip waits for the conversation lock instead of taking task locks first");
    // the erase locks the tasks (what would deadlock if the flip already held them), deletes the conversation and commits
    sqlx::query("SELECT id FROM task WHERE conversation_id = $1 ORDER BY id FOR UPDATE").bind(w.conv.0).execute(&mut *erase_tx).await.unwrap();
    sqlx::query("DELETE FROM task_group WHERE conversation_id = $1").bind(w.conv.0).execute(&mut *erase_tx).await.unwrap();
    sqlx::query("DELETE FROM task WHERE conversation_id = $1").bind(w.conv.0).execute(&mut *erase_tx).await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(w.conv.0).execute(&mut *erase_tx).await.unwrap();
    erase_tx.commit().await.unwrap();
    assert_eq!(flip.await.unwrap().unwrap(), InjectOutcome::AlreadyHandled);
    let msgs: i64 = sqlx::query_scalar("SELECT count(*) FROM message").fetch_one(&w.pool).await.unwrap();
    assert_eq!(msgs, 0);
}

// ---------- retraction interactions (gap 7, Task 14) ----------

/// Blocks (bounded) until at least `n` backends of this database wait on a lock (the pattern of `retraction_locking.rs`).
async fn wait_blocked(pool: &PgPool, n: i64) {
    for _ in 0..500 {
        let blocked: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND pid <> pg_backend_pid() AND datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if blocked >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("fewer than {n} backends ever blocked on a lock");
}

/// Spec 5b / A1 with the REAL functions, deterministic: the injection is paused right after its `conversation FOR SHARE` (its
/// first member's task row is held), the matched-pending persist then runs while sharing that member's output blob, and the
/// pause is released. Under the specified order (pending consumed, conversation FOR UPDATE, only THEN insert and blob lock) the
/// persist waits for the conversation holding no blob, the injection binds the blob and commits, the persist finishes. Under the
/// forbidden order (insert + blob lock first) the persist holds the blob while it waits for the conversation, the injection then
/// wants that blob: a 40P01 (the wrong-order control lives in `retraction_locking.rs`).
#[tokio::test]
async fn persist_matching_pending_vs_inject_group_results_on_a_shared_blob_does_not_deadlock() {
    use kubeclaw_store::conversation::{append_user_row, retract_message, NewUserRow, RetractOutcome};
    use std::time::Duration;
    use tokio::time::timeout;
    let w = world().await;
    let (a, sha_a) = job_with_output(&w, b"shared report").await;
    let b = pending_job(&w, "scan").await; // a group needs at least 2 members (GROUP_MIN_TASKS); the second has no output
    let ids = [a, b];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    assert_eq!(retract_message(&w.pool, "chan-1", "c1", "n1").await.unwrap(), RetractOutcome::Pending);

    // pause the injection after its conversation FOR SHARE: it blocks on its first statement over the member's task row
    let mut hold = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM task WHERE id = $1 FOR UPDATE").bind(a.0).fetch_one(&mut *hold).await.unwrap();
    let (asst, tools) = contents(&ids);
    let (pool, conv, sha) = (w.pool.clone(), w.conv, sha_a.clone());
    let inject = tokio::spawn(async move {
        let members = vec![(a, Some(OutputFlip { sha256: &sha, bind: true })), (b, None)];
        task_group::inject_group_results(&pool, g, conv, &members, &[sha.clone()], &asst, &tools, None).await
    });
    wait_blocked(&w.pool, 1).await;
    assert!(!inject.is_finished(), "precondition: the injection holds the conversation FOR SHARE and waits for the task row");

    let (pool, shas) = (w.pool.clone(), vec![sha_a.clone()]);
    let content = json!([{"type": "text", "text": "report?"}, {"type": "kubeclaw_attachment", "sha256": sha_a, "mime": "text/plain", "size": 13}]);
    let persist = tokio::spawn(async move {
        append_user_row(
            &pool,
            NewUserRow {
                conversation: conv,
                instance: "chan-1",
                conversation_ref: "c1",
                content: &content,
                attachment_shas: &shas,
                native_identity: None,
                anonymous_inbound: false,
                sender_principal: None,
                native_message_id: Some("n1"),
                retained: &[],
            },
        )
        .await
    });
    wait_blocked(&w.pool, 2).await;
    assert!(!persist.is_finished(), "the persist consumed the pending row and waits for conversation FOR UPDATE, holding no blob lock");

    hold.commit().await.unwrap();
    let outcome = timeout(Duration::from_secs(20), inject).await.expect("the injection must finish (no deadlock)").unwrap().unwrap();
    assert!(matches!(outcome, InjectOutcome::Injected { .. }), "{outcome:?}");
    let user_id = timeout(Duration::from_secs(20), persist).await.expect("the persist must finish (no deadlock)").unwrap().unwrap();

    let (content, retracted): (serde_json::Value, bool) =
        sqlx::query_as("SELECT content, retracted_at IS NOT NULL FROM message WHERE id = $1").bind(user_id).fetch_one(&w.pool).await.unwrap();
    assert_eq!((content, retracted), (json!(""), true), "stored already tombstoned");
    let bound: Vec<(String, String)> =
        sqlx::query_as("SELECT m.role, ma.sha256 FROM message_attachment ma JOIN message m ON m.id = ma.message_id").fetch_all(&w.pool).await.unwrap();
    assert_eq!(bound, vec![("assistant".to_string(), sha_a.clone())], "only the injection's binding remains");
    let blob: i64 = sqlx::query_scalar("SELECT count(*) FROM blob WHERE sha256 = $1").bind(&sha_a).fetch_one(&w.pool).await.unwrap();
    assert_eq!(blob, 1, "the blob survives: the assistant row still references it");
}

/// Spec 7.4: the rows a group injection writes (one assistant row with N tool_use blocks, one tool row per result, an output blob bound
/// to the assistant row) are never retraction targets, even if an adapter-supplied id collides with them. A retraction naming such an
/// id parks as pending and changes nothing. RED if `retract_message` stops filtering on `role = 'user'`.
#[tokio::test]
async fn group_injection_rows_are_never_retraction_targets() {
    use kubeclaw_store::conversation::{retract_message, RetractOutcome};
    let w = world().await;
    let (a, sha_a) = job_with_output(&w, b"group report").await;
    let b = pending_job(&w, "scan").await;
    let ids = [a, b];
    let g = joined(&w, &ids).await;
    task_group::mark_ready_groups(&w.pool, 20).await.unwrap();
    let (asst, tools) = contents(&ids);
    let members = vec![(a, Some(OutputFlip { sha256: &sha_a, bind: true })), (b, None)];
    let InjectOutcome::Injected { .. } =
        task_group::inject_group_results(&w.pool, g, w.conv, &members, &[sha_a.clone()], &asst, &tools, None).await.unwrap()
    else {
        panic!("expected Injected")
    };
    // simulate an id collision: the injected rows carry the id a (hostile or buggy) adapter later retracts
    sqlx::query("UPDATE message SET native_message_id = 'grp-n' WHERE conversation_id = $1 AND role IN ('assistant', 'tool')")
        .bind(w.conv.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(retract_message(&w.pool, "chan-1", "c1", "grp-n").await.unwrap(), RetractOutcome::Pending, "no USER row matches");
    let retracted: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE retracted_at IS NOT NULL").fetch_one(&w.pool).await.unwrap();
    assert_eq!(retracted, 0, "no assistant or tool row was tombstoned");
    let bound: i64 = sqlx::query_scalar("SELECT count(*) FROM message_attachment").fetch_one(&w.pool).await.unwrap();
    assert_eq!(bound, 1, "the output blob stays bound to the assistant row");
    let epoch: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1").bind(w.conv.0).fetch_one(&w.pool).await.unwrap();
    assert_eq!(epoch, 0, "nothing was tombstoned, so the epoch did not move");
}

#[tokio::test]
async fn a_due_only_group_deferral_counts_once_per_due_window() {
    let w = world().await;
    let (a, b) = (pending_job(&w, "scan").await, pending_job(&w, "scan").await);
    let g = joined(&w, &[a, b]).await;
    sqlx::query("UPDATE task_group SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(g)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(task_group::defer_group_if_due(&w.pool, g).await.unwrap(), Some(1));
    let first = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert_eq!(task_group::defer_group_if_due(&w.pool, g).await.unwrap(), None, "not due: a peer already deferred it");
    let again = task_group::get_group(&w.pool, g).await.unwrap().unwrap();
    assert_eq!((again.delivery_attempts, again.next_attempt_at), (1, first.next_attempt_at));
    // Due again: the second step of the backoff (the open-only condition is the one `defer_group` shares, tested above).
    sqlx::query("UPDATE task_group SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(g)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(task_group::defer_group_if_due(&w.pool, g).await.unwrap(), Some(2));
}
