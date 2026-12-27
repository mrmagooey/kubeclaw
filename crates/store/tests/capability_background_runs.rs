//! Migration 0120: `task.parent_task_id`, the `task_parent_shape` CHECK and the parent-ended cascade trigger
//! (docs/specs/2026-12-22-v2-capability-background-runs.md 5.3, B3, B7).

use kubeclaw_store::agent_run::{
    self, ApiStartGate, ChildRunState, NewRun, RunFilter, RunStatus, StartLockKind,
    StartLockTimeout, StartedBy,
};
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::task::{
    self, CreateOutcome, NewTask, ParentLink, ResultFiltered, ScopeStart, TaskId, TaskRow,
    TaskStatus,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    conv: ConversationId,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    insert_channel(&pool, "chan-1", "none").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "c1")
        .await
        .unwrap();
    World {
        pool,
        _g: g,
        principal,
        conv,
    }
}

async fn capability_task(w: &World, ext: &str) -> TaskRow {
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id: ext,
        principal: w.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "scan example.org",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: None,
    };
    match task::create_task(&w.pool, &nt).await.unwrap() {
        CreateOutcome::Created(r) => r,
        other => panic!("expected Created, got {other:?}"),
    }
}

/// A raw INSERT of a running `source = 'agent'` child of `parent` (the store function arrives later).
async fn insert_child(w: &World, parent: &TaskRow) -> sqlx::Result<TaskRow> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'child', now() + interval '1 hour', $5)",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .bind(parent.id.0)
    .execute(&w.pool)
    .await?;
    Ok(task::get_task(&w.pool, TaskId(id)).await.unwrap().unwrap())
}

/// A running `source 'capability'` parent and `n` running agent children linked to it.
async fn parent_with_children(w: &World, n: usize) -> (TaskRow, Vec<TaskRow>) {
    let parent = capability_task(w, "parent-1").await;
    let mut kids = Vec::new();
    for _ in 0..n {
        kids.push(insert_child(w, &parent).await.unwrap());
    }
    (parent, kids)
}

async fn reload(w: &World, id: TaskId) -> TaskRow {
    task::get_task(&w.pool, id).await.unwrap().unwrap()
}

async fn cascade_audits(w: &World, child: TaskId) -> Vec<(Option<Uuid>, String, String, String)> {
    sqlx::query_as(
        "SELECT principal, reason, via, verdict FROM authz_audit WHERE resource = $1 AND reason LIKE '%parent task ended%'",
    )
    .bind(format!("task:{}", child.0))
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

/// The shared assertion: every child is cancelled by the parent with exactly one audit row, an already-ended child is untouched
/// and the parent row is as the writer left it.
async fn assert_cascaded(w: &World, parent: &TaskRow, kids: &[TaskRow], ended: &TaskRow) {
    for k in kids {
        let r = reload(w, k.id).await;
        assert_eq!(
            r.status,
            TaskStatus::Cancelled,
            "child {} cancelled",
            k.id.0
        );
        assert_eq!(r.cancelled_by, Some(format!("task:{}", parent.id.0)));
        assert_eq!(r.cancel_reason.as_deref(), Some("parent_ended"));
        assert!(r.group_id.is_none() && r.ended_at.is_some());
        let audits = cascade_audits(w, k.id).await;
        assert_eq!(
            audits,
            vec![(
                None,
                "task cancelled: parent task ended".into(),
                "agent:general".into(),
                "allow".into()
            )],
            "exactly one audit row per child"
        );
    }
    let still = reload(w, ended.id).await;
    assert_eq!(
        still.cancelled_by.as_deref(),
        Some("test:earlier"),
        "an already-ended child is untouched"
    );
    assert!(cascade_audits(w, ended.id).await.is_empty());
}

/// `parent_with_children(2)` plus a third child that ended earlier.
async fn fixture(w: &World) -> (TaskRow, Vec<TaskRow>, TaskRow) {
    let (parent, kids) = parent_with_children(w, 2).await;
    let ended = insert_child(w, &parent).await.unwrap();
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test:earlier', cancel_reason = 'x' WHERE id = $1",
    )
    .bind(ended.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    (parent, kids, ended)
}

#[tokio::test]
async fn migration_adds_column_check_index_trigger() {
    let w = world().await;
    let col: (String, String) = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns WHERE table_name = 'task' AND column_name = 'parent_task_id'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(col, ("uuid".into(), "YES".into()));
    let n = |q: &'static str| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(q)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(n("SELECT count(*) FROM pg_constraint WHERE conname = 'task_parent_shape' AND contype = 'c'").await, 1);
    assert_eq!(n("SELECT count(*) FROM pg_indexes WHERE indexname = 'task_parent_idx' AND tablename = 'task'").await, 1);
    assert_eq!(n("SELECT count(*) FROM pg_trigger WHERE tgname = 'task_parent_ended' AND NOT tgisinternal").await, 1);
    assert_eq!(
        n("SELECT count(*) FROM pg_proc WHERE proname = 'task_cancel_children'").await,
        1
    );
}

#[tokio::test]
async fn parent_check_refuses_non_agent_child() {
    let w = world().await;
    let parent = capability_task(&w, "parent-1").await;
    let err = sqlx::query(
        "INSERT INTO task (source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, \
         origin_turn_id, description, deadline_at, parent_task_id) \
         VALUES ('capability', 'echo', 'x', 'x', $1, 'chan-1', 'c1', 't', 'd', now() + interval '1 hour', $2)",
    )
    .bind(w.principal.0)
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap_err();
    assert_eq!(
        err.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("23514")
    );
}

#[tokio::test]
async fn fk_cascade_deletes_children_with_the_parent() {
    let w = world().await;
    let (parent, _kids) = parent_with_children(&w, 2).await;
    sqlx::query("DELETE FROM task WHERE id = $1")
        .bind(parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE parent_task_id = $1")
        .bind(parent.id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn existing_rows_stay_valid() {
    let w = world().await;
    let row = capability_task(&w, "plain").await;
    assert_eq!(row.parent_task_id, None);
    assert_eq!(reload(&w, row.id).await.parent_task_id, None);
    let (parent, kids) = parent_with_children(&w, 1).await;
    assert_eq!(kids[0].parent_task_id, Some(parent.id.0));
}

#[tokio::test]
async fn trigger_on_cancel_owned_task() {
    let w = world().await;
    let (parent, kids, ended) = fixture(&w).await;
    let out = task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", parent.id)
        .await
        .unwrap();
    assert!(matches!(out, task::CancelTaskOutcome::Cancelled), "{out:?}");
    assert_cascaded(&w, &parent, &kids, &ended).await;
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn trigger_on_cancel_task_as() {
    let w = world().await;
    let (parent, kids, ended) = fixture(&w).await;
    let out = task::cancel_task_as(&w.pool, parent.id, w.principal, "admin")
        .await
        .unwrap();
    assert!(matches!(out, task::CancelTaskOutcome::Cancelled), "{out:?}");
    assert_cascaded(&w, &parent, &kids, &ended).await;
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn trigger_on_cancel_task_system() {
    let w = world().await;
    let (parent, kids, ended) = fixture(&w).await;
    assert!(task::cancel_task_system(&w.pool, parent.id, "test_reason")
        .await
        .unwrap());
    assert_cascaded(&w, &parent, &kids, &ended).await;
    let p = reload(&w, parent.id).await;
    assert_eq!(p.cancelled_by.as_deref(), Some("system:test_reason"));
}

#[tokio::test]
async fn trigger_on_timeout_overdue() {
    let w = world().await;
    let (parent, kids, ended) = fixture(&w).await;
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 s' WHERE id = $1")
        .bind(parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    // Only the parent is overdue: the children keep their own deadlines.
    let ids = task::timeout_overdue(&w.pool, 10).await.unwrap();
    assert_eq!(ids, vec![parent.id]);
    assert_cascaded(&w, &parent, &kids, &ended).await;
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::TimedOut);
}

async fn complete_parent(w: &World, is_error: bool) -> TaskRow {
    let (parent, kids, ended) = fixture(w).await;
    let out = task::complete_task(
        &w.pool,
        "capability",
        "echo",
        &parent.external_id,
        &json!([{"type": "text", "text": "x"}]),
        is_error,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(
        matches!(out, task::CompleteOutcome::Completed(_)),
        "{out:?}"
    );
    assert_cascaded(w, &parent, &kids, &ended).await;
    reload(w, parent.id).await
}

#[tokio::test]
async fn trigger_on_complete_task() {
    let w = world().await;
    assert_eq!(
        complete_parent(&w, false).await.status,
        TaskStatus::Completed
    );
}

#[tokio::test]
async fn trigger_on_failed_completion() {
    let w = world().await;
    assert_eq!(complete_parent(&w, true).await.status, TaskStatus::Failed);
}

#[tokio::test]
async fn trigger_on_sweep_cancel_removed_capabilities() {
    let w = world().await;
    let (parent, kids, ended) = fixture(&w).await;
    // No manifest row for `echo`: the sweep cancels the parent (it only selects `source = 'capability'`).
    assert_eq!(
        task::cancel_removed_capabilities(&w.pool, 10)
            .await
            .unwrap(),
        1
    );
    assert_cascaded(&w, &parent, &kids, &ended).await;
    assert_eq!(
        reload(&w, parent.id).await.cancelled_by.as_deref(),
        Some("system:capability_removed")
    );
}

#[tokio::test]
async fn trigger_on_principal_erase_update() {
    let w = world().await;
    let (parent, kids, _ended) = fixture(&w).await;
    let admin = PrincipalId(insert_user(&w.pool, "admin", None, "active").await);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    erase_principal_rows(&w.pool, w.principal.0, admin, "admin")
        .await
        .unwrap();
    // The erase's own UPDATE ends parent and children (one principal) in one statement; whichever row the statement reaches first
    // decides who wins, so a child ends under either label, never running, and the cascade never double-writes.
    let by_parent = format!("task:{}", parent.id.0);
    for k in &kids {
        let r = reload(&w, k.id).await;
        assert_eq!(r.status, TaskStatus::Cancelled);
        let by = r.cancelled_by.unwrap();
        assert!(by == by_parent || by == "system:principal_erased", "{by}");
        let audits = cascade_audits(&w, k.id).await;
        assert_eq!(audits.len(), usize::from(by == by_parent));
    }
}

#[tokio::test]
async fn trigger_on_conversation_delete() {
    let w = world().await;
    let (parent, kids, _ended) = fixture(&w).await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(w.conv.0)
        .execute(&w.pool)
        .await
        .unwrap();
    // Children carry the parent's conversation, so the 0072 conversation trigger ends them first; the `status = 'running'` guard of
    // `task_cancel_children` then finds nothing and writes no second audit row.
    for k in &kids {
        let r = reload(&w, k.id).await;
        assert_eq!(r.status, TaskStatus::Cancelled);
        assert_eq!(
            r.cancelled_by.as_deref(),
            Some("system:conversation_deleted")
        );
        assert!(
            cascade_audits(&w, k.id).await.is_empty(),
            "no parent-ended audit row"
        );
    }
    assert_eq!(
        reload(&w, parent.id).await.cancelled_by.as_deref(),
        Some("system:conversation_deleted")
    );
}

#[tokio::test]
async fn child_ending_fires_nothing() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 2).await;
    task::cancel_task_system(&w.pool, kids[0].id, "test_reason")
        .await
        .unwrap();
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE reason LIKE '%parent task ended%'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
    assert_eq!(
        reload(&w, kids[1].id).await.status,
        TaskStatus::Running,
        "the sibling is untouched"
    );
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Running);
}

#[tokio::test]
async fn conversation_id_set_null_does_not_fire() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 2).await;
    sqlx::query("UPDATE task SET conversation_id = NULL WHERE id = $1")
        .bind(parent.id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    for k in &kids {
        assert_eq!(reload(&w, k.id).await.status, TaskStatus::Running);
    }
}

// ---- Task 2: the atomic parent-linked start ------------------------------------------------------------------------------------

fn link(parent: &TaskRow, max_children: i64, max_nested_calls: i32) -> ParentLink<'static> {
    ParentLink {
        id: parent.id,
        capability: "echo",
        max_children,
        max_nested_calls,
        min_remaining_secs: 30,
        scope: ScopeStart::Inherit { required: false },
    }
}

/// Start an agent child of `parent` with the given id through the store function.
async fn start_child(
    w: &World,
    id: Uuid,
    link: ParentLink<'_>,
    deadline_seconds: u64,
    global_cap: i64,
) -> anyhow::Result<CreateOutcome> {
    start_child_on(
        &w.pool,
        (w.principal, w.conv),
        id,
        link,
        deadline_seconds,
        global_cap,
    )
    .await
}

async fn start_child_on(
    pool: &PgPool,
    (principal, conv): (PrincipalId, ConversationId),
    id: Uuid,
    link: ParentLink<'_>,
    deadline_seconds: u64,
    global_cap: i64,
) -> anyhow::Result<CreateOutcome> {
    let ext = format!("agent:{id}");
    let nt = NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "agent",
        id: Some(id),
        global_cap: Some(global_cap),
        capability: "general",
        external_id: &ext,
        principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: conv.0,
        origin_turn_id: "turn-1",
        description: "child",
        deadline_seconds,
        refuse: None,
        origin_tool: Some(task::AGENT_ORIGIN_TOOL),
        parent: Some(link),
    };
    task::create_task_supervised(pool, &nt, None, None).await
}

async fn task_count(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn set_parent_deadline(w: &World, parent: &TaskRow, interval: &str) {
    sqlx::query(&format!(
        "UPDATE task SET deadline_at = now() + interval '{interval}' WHERE id = $1"
    ))
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn end_child(w: &World, id: TaskId) {
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test:done', cancel_reason = 'x' WHERE id = $1",
    )
    .bind(id.0)
    .execute(&w.pool)
    .await
    .unwrap();
}

/// Poll `pg_stat_activity` until a backend running a query containing `fragment` waits on a lock (20 ms steps, 10 s cap).
async fn wait_blocked(pool: &PgPool, fragment: &str) {
    for _ in 0..500 {
        let n: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE $1 AND pid <> pg_backend_pid()",
        )
        .bind(format!("%{fragment}%"))
        .fetch_one(pool)
        .await
        .unwrap();
        if n > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no backend blocked on a lock in a query containing {fragment:?}");
}

async fn advisory_locks(w: &World) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' AND database = (SELECT oid FROM pg_database WHERE datname = current_database())")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn parent_start_success() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    set_parent_deadline(&w, &parent, "120 seconds").await;
    let parent = reload(&w, parent.id).await;
    let id = Uuid::new_v4();
    let out = start_child(&w, id, link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    let CreateOutcome::Created(row) = out else {
        panic!("expected Created, got {out:?}")
    };
    assert_eq!(row.id.0, id);
    assert_eq!(row.parent_task_id, Some(parent.id.0));
    assert!(
        row.deadline_at <= parent.deadline_at,
        "clamped to the parent"
    );
    assert!(
        row.deadline_at > parent.deadline_at - chrono::Duration::seconds(2),
        "and equal to it for a long request"
    );
    assert_eq!(
        reload(&w, parent.id).await.nested_calls,
        parent.nested_calls + 1
    );
}

#[derive(Debug, Clone, Copy)]
enum Case {
    EndedParent,
    NonCapabilityParent,
    WrongCapability,
    PastDeadline,
    TwentyNineSeconds,
    FullChildren,
    BudgetSpent,
    UserCap,
    GlobalCap,
}

async fn arrange(w: &World, case: Case) -> (TaskRow, ParentLink<'static>, i64) {
    let (parent, _) = parent_with_children(w, 0).await;
    let (mut max_children, mut max_nested, mut global) = (100, 100, 1000);
    match case {
        Case::EndedParent => end_child(w, parent.id).await,
        Case::NonCapabilityParent => {
            sqlx::query("UPDATE task SET source = 'agent', external_id = 'agent:' || id, external_key = 'agent:' || id WHERE id = $1")
                .bind(parent.id.0)
                .execute(&w.pool)
                .await
                .unwrap();
        }
        Case::WrongCapability => {
            sqlx::query("UPDATE task SET capability = 'other' WHERE id = $1")
                .bind(parent.id.0)
                .execute(&w.pool)
                .await
                .unwrap();
        }
        Case::PastDeadline => set_parent_deadline(w, &parent, "-5 seconds").await,
        Case::TwentyNineSeconds => set_parent_deadline(w, &parent, "20 seconds").await,
        Case::FullChildren => {
            for _ in 0..4 {
                insert_child(w, &parent).await.unwrap();
            }
            max_children = 4;
        }
        Case::BudgetSpent => {
            sqlx::query("UPDATE task SET nested_calls = 7 WHERE id = $1")
                .bind(parent.id.0)
                .execute(&w.pool)
                .await
                .unwrap();
            max_nested = 7;
        }
        Case::UserCap => {
            for _ in 0..(task::MAX_RUNNING_TASKS_PER_PRINCIPAL - 1) {
                insert_child(w, &parent).await.unwrap();
            }
        }
        Case::GlobalCap => {
            for _ in 0..2 {
                insert_child(w, &parent).await.unwrap();
            }
            global = 2;
        }
    }
    let parent = reload(w, parent.id).await;
    let l = link(&parent, max_children, max_nested);
    (parent, l, global)
}

#[tokio::test]
async fn parent_refusals_write_and_spend_nothing() {
    use Case::*;
    for case in [
        EndedParent,
        NonCapabilityParent,
        WrongCapability,
        PastDeadline,
        TwentyNineSeconds,
        FullChildren,
        BudgetSpent,
        UserCap,
        GlobalCap,
    ] {
        let w = world().await;
        let (parent, l, global) = arrange(&w, case).await;
        let (rows, nested) = (task_count(&w).await, parent.nested_calls);
        let out = start_child(&w, Uuid::new_v4(), l, 3600, global)
            .await
            .unwrap();
        let ok = match case {
            EndedParent | NonCapabilityParent | WrongCapability | PastDeadline => {
                matches!(out, CreateOutcome::ParentNotRunning)
            }
            TwentyNineSeconds => matches!(out, CreateOutcome::ParentDeadlineTooClose),
            FullChildren => matches!(out, CreateOutcome::TooManyChildren),
            BudgetSpent => matches!(out, CreateOutcome::TaskBudgetExceeded),
            UserCap => matches!(out, CreateOutcome::TaskLimit),
            GlobalCap => matches!(out, CreateOutcome::CapacityReached),
        };
        assert!(ok, "{case:?}: {out:?}");
        assert_eq!(task_count(&w).await, rows, "{case:?}: no new task row");
        let after = reload(&w, parent.id).await.nested_calls;
        // A refusal after the budget spend (user or global cap) also rolls the spend back.
        assert_eq!(after, nested, "{case:?}: nested_calls unchanged");
    }
}

#[tokio::test]
async fn thirty_second_floor() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    set_parent_deadline(&w, &parent, "32 seconds").await;
    let out = start_child(&w, Uuid::new_v4(), link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
    set_parent_deadline(&w, &parent, "28 seconds").await;
    let out = start_child(&w, Uuid::new_v4(), link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    assert!(
        matches!(out, CreateOutcome::ParentDeadlineTooClose),
        "{out:?}"
    );
}

#[test]
fn enough_time_left_is_exact() {
    assert!(task::enough_time_left(30.0, 30));
    assert!(task::enough_time_left(31.5, 30));
    assert!(!task::enough_time_left(29.999, 30));
    assert!(!task::enough_time_left(29.0, 30));
}

#[tokio::test]
async fn refused_start_does_not_burn_the_key() {
    // TooManyChildren: the same id succeeds once a child has finished.
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 4).await;
    let id = Uuid::new_v4();
    let out = start_child(&w, id, link(&parent, 4, 100), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TooManyChildren), "{out:?}");
    end_child(&w, kids[0].id).await;
    let out = start_child(&w, id, link(&parent, 4, 100), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");

    // TaskLimit: no born-cancelled row, so the same id succeeds once a slot frees.
    let w = world().await;
    let (parent, kids) =
        parent_with_children(&w, (task::MAX_RUNNING_TASKS_PER_PRINCIPAL - 1) as usize).await;
    let id = Uuid::new_v4();
    let out = start_child(&w, id, link(&parent, 100, 100), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TaskLimit), "{out:?}");
    assert!(task::get_task(&w.pool, TaskId(id)).await.unwrap().is_none());
    end_child(&w, kids[0].id).await;
    let out = start_child(&w, id, link(&parent, 100, 100), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
}

async fn race(w: &World, parent: &TaskRow, max_children: i64, max_nested: i32) -> Vec<String> {
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let pool = w.pool.clone();
        let (principal, conv, pid) = (w.principal, w.conv.0, parent.id);
        set.spawn(async move {
            let id = Uuid::new_v4();
            let ext = format!("agent:{id}");
            let nt = NewTask {
                scope_from: None,
                budget: None,
                max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
                chain_depth: 0,
                source: "agent",
                id: Some(id),
                global_cap: Some(100),
                capability: "general",
                external_id: &ext,
                principal,
                channel_instance: "chan-1",
                conversation_ref: "c1",
                conversation_id: conv,
                origin_turn_id: "turn-1",
                description: "child",
                deadline_seconds: 3600,
                refuse: None,
                origin_tool: None,
                parent: Some(ParentLink {
                    id: pid,
                    capability: "echo",
                    max_children,
                    max_nested_calls: max_nested,
                    min_remaining_secs: 30,
                    scope: ScopeStart::Inherit { required: false },
                }),
            };
            let out = task::create_task_supervised(&pool, &nt, None, None)
                .await
                .unwrap();
            format!("{out:?}")
                .split(['(', ' '])
                .next()
                .unwrap()
                .to_string()
        });
    }
    let mut v = Vec::new();
    while let Some(r) = set.join_next().await {
        v.push(r.unwrap());
    }
    v
}

#[tokio::test]
async fn concurrent_starts_are_exact() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let out = race(&w, &parent, 4, 100).await;
    assert_eq!(out.iter().filter(|o| *o == "Created").count(), 4, "{out:?}");
    assert_eq!(
        out.iter().filter(|o| *o == "TooManyChildren").count(),
        8,
        "{out:?}"
    );

    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let out = race(&w, &parent, 100, parent.nested_calls + 3).await;
    assert_eq!(out.iter().filter(|o| *o == "Created").count(), 3, "{out:?}");
    assert_eq!(
        out.iter().filter(|o| *o == "TaskBudgetExceeded").count(),
        9,
        "{out:?}"
    );
    assert_eq!(
        reload(&w, parent.id).await.nested_calls,
        parent.nested_calls + 3
    );
}

#[tokio::test]
async fn is_lock_failure_detects_40p01() {
    let w = world().await;
    let (a, _) = parent_with_children(&w, 0).await;
    let b = capability_task(&w, "parent-2").await;
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let run = |first: TaskId, second: TaskId| {
        let pool = w.pool.clone();
        let barrier = barrier.clone();
        async move {
            let mut tx = pool.begin().await?;
            sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
                .bind(first.0)
                .execute(&mut *tx)
                .await?;
            barrier.wait().await;
            sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
                .bind(second.0)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            anyhow::Ok(())
        }
    };
    let (r1, r2) = tokio::join!(run(a.id, b.id), run(b.id, a.id));
    let errs: Vec<_> = [r1, r2].into_iter().filter_map(Result::err).collect();
    assert_eq!(errs.len(), 1, "exactly one deadlock victim: {errs:?}");
    assert!(task::is_lock_failure(&errs[0]), "{:?}", errs[0]);
    assert!(!task::is_lock_failure(&anyhow::anyhow!("plain")));
}

#[tokio::test]
async fn interleave_conversation_delete_first() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let mut a = w.pool.begin().await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(w.conv.0)
        .execute(&mut *a)
        .await
        .unwrap();
    let rows = task_count(&w).await;
    let parent_c = parent.clone();
    let (pool, who) = (w.pool.clone(), (w.principal, w.conv));
    let h = tokio::spawn(async move {
        start_child_on(
            &pool,
            who,
            Uuid::new_v4(),
            link(&parent_c, 4, 10),
            3600,
            100,
        )
        .await
    });
    wait_blocked(&w.pool, "FROM conversation").await;
    a.commit().await.unwrap();
    let out = h.await.unwrap().unwrap();
    assert!(matches!(out, CreateOutcome::ParentNotRunning), "{out:?}");
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Cancelled);
    assert_eq!(task_count(&w).await, rows, "no new row");
    assert_eq!(advisory_locks(&w).await, 0);
}

#[tokio::test]
async fn interleave_start_first_then_delete() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let out = start_child(&w, Uuid::new_v4(), link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    let CreateOutcome::Created(child) = out else {
        panic!("{out:?}")
    };
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(w.conv.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let c = reload(&w, child.id).await;
    assert_eq!(c.status, TaskStatus::Cancelled);
    assert_eq!(
        c.cancelled_by.as_deref(),
        Some("system:conversation_deleted")
    );
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn interleave_principal_erase() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    // The erase's shape: the user row locked FOR UPDATE and the principal's tasks ended in one transaction.
    let mut a = w.pool.begin().await.unwrap();
    sqlx::query(r#"SELECT 1 FROM "user" WHERE id = $1 FOR UPDATE"#)
        .bind(w.principal.0)
        .execute(&mut *a)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:principal_erased', \
         cancel_reason = 'principal_erased' WHERE principal = $1 AND status = 'running'",
    )
    .bind(w.principal.0)
    .execute(&mut *a)
    .await
    .unwrap();
    let rows = task_count(&w).await;
    let (pool, who, l) = (w.pool.clone(), (w.principal, w.conv), link(&parent, 4, 10));
    let h =
        tokio::spawn(async move { start_child_on(&pool, who, Uuid::new_v4(), l, 3600, 100).await });
    wait_blocked(&w.pool, "FROM \"user\"").await;
    a.commit().await.unwrap();
    match h.await.unwrap() {
        Ok(CreateOutcome::ParentNotRunning) => {}
        Err(e) if task::is_lock_failure(&e) => {}
        other => panic!("expected ParentNotRunning or a lock failure, got {other:?}"),
    }
    assert_eq!(task_count(&w).await, rows, "no orphan child row");
    assert_eq!(
        advisory_locks(&w).await,
        0,
        "no leftover task_principal lock"
    );
}

#[tokio::test]
async fn interleave_parent_end_vs_start() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let mut a = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
        .bind(parent.id.0)
        .execute(&mut *a)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'admin:x', cancel_reason = 'cancelled' WHERE id = $1",
    )
    .bind(parent.id.0)
    .execute(&mut *a)
    .await
    .unwrap();
    let rows = task_count(&w).await;
    let (pool, who, l) = (w.pool.clone(), (w.principal, w.conv), link(&parent, 4, 10));
    let h =
        tokio::spawn(async move { start_child_on(&pool, who, Uuid::new_v4(), l, 3600, 100).await });
    wait_blocked(&w.pool, "status, source, capability").await;
    a.commit().await.unwrap();
    let out = h.await.unwrap().unwrap();
    assert!(matches!(out, CreateOutcome::ParentNotRunning), "{out:?}");
    assert_eq!(task_count(&w).await, rows);

    // Reverse order: the start commits first, then the parent's cancel ends the new child through the trigger.
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let out = start_child(&w, Uuid::new_v4(), link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    let CreateOutcome::Created(child) = out else {
        panic!("{out:?}")
    };
    let out = task::cancel_task_as(&w.pool, parent.id, w.principal, "admin")
        .await
        .unwrap();
    assert!(matches!(out, task::CancelTaskOutcome::Cancelled), "{out:?}");
    let c = reload(&w, child.id).await;
    assert_eq!(c.status, TaskStatus::Cancelled);
    assert_eq!(c.cancelled_by, Some(format!("task:{}", parent.id.0)));
}

#[tokio::test]
async fn existing_replay_spends_nothing() {
    let w = world().await;
    let (parent, _) = parent_with_children(&w, 0).await;
    let id = Uuid::new_v4();
    let out = start_child(&w, id, link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
    let spent = reload(&w, parent.id).await.nested_calls;
    let out = start_child(&w, id, link(&parent, 4, 10), 3600, 100)
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Existing(_)), "{out:?}");
    assert_eq!(reload(&w, parent.id).await.nested_calls, spent);
}

// ---- hidden children (Task 3) ----

const HOOK: &str = "kubeclaw.on_task_complete";

async fn subscriber(w: &World, name: &str) {
    sqlx::query(
        "INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config) \
         VALUES ($1, $2, $3, '{}'::text[], $4, '{}'::jsonb)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("http://{name}:8080/mcp"))
    .bind(vec![HOOK.to_string()])
    .execute(&w.pool)
    .await
    .unwrap();
}

async fn outbox_rows(w: &World, id: TaskId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM task_event_outbox WHERE task_id = $1")
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn complete_child(w: &World, child: &TaskRow) {
    task::complete_task(
        &w.pool,
        "agent",
        "general",
        &child.external_id,
        &json!([{"type": "text", "text": "big result"}]),
        false,
        ResultFiltered::None,
    )
    .await
    .unwrap();
}

async fn make_overdue(w: &World, id: TaskId) {
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(id.0)
        .execute(&w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn list_conversation_tasks_hides_children() {
    let w = world().await;
    let (parent, _kids) = parent_with_children(&w, 2).await;
    let rows = task::list_conversation_tasks(&w.pool, w.principal, "chan-1", "c1", 50)
        .await
        .unwrap();
    let ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![parent.id]);
}

#[tokio::test]
async fn cancel_owned_task_ignores_a_child_id() {
    let w = world().await;
    let (_parent, kids) = parent_with_children(&w, 1).await;
    let out = task::cancel_owned_task(&w.pool, w.principal, "chan-1", "c1", kids[0].id)
        .await
        .unwrap();
    assert_eq!(out, task::CancelTaskOutcome::NotFound);
    assert_eq!(reload(&w, kids[0].id).await.status, TaskStatus::Running);
}

#[tokio::test]
async fn join_group_ignores_children() {
    use kubeclaw_store::task_group::{join_group, JoinOutcome, JoinRefusal};
    let w = world().await;
    let (_parent, kids) = parent_with_children(&w, 1).await;
    let other = capability_task(&w, "other-1").await;
    let out = join_group(
        &w.pool,
        w.principal,
        "chan-1",
        "c1",
        w.conv,
        &[kids[0].id, other.id],
        60,
    )
    .await
    .unwrap();
    match out {
        JoinOutcome::Refused { id, reason } => {
            assert_eq!(id, kids[0].id);
            assert!(matches!(reason, JoinRefusal::NoSuchTask));
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(reload(&w, kids[0].id).await.group_id.is_none());
    assert!(reload(&w, other.id).await.group_id.is_none());
}

#[tokio::test]
async fn enqueue_in_tx_skips_children_and_keeps_parents() {
    let w = world().await;
    subscriber(&w, "watcher").await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    complete_child(&w, &kids[0]).await;
    assert_eq!(
        outbox_rows(&w, kids[0].id).await,
        0,
        "child writes no outbox row"
    );
    let mut tx = w.pool.begin().await.unwrap();
    let r = task::complete_task_in_tx(
        &mut tx,
        "capability",
        "echo",
        &parent.external_id,
        &json!([{"type": "text", "text": "ok"}]),
        false,
        None,
        ResultFiltered::None,
    )
    .await
    .unwrap();
    assert!(r.1);
    tx.commit().await.unwrap();
    assert_eq!(
        outbox_rows(&w, parent.id).await,
        1,
        "one row per subscribing manifest"
    );
}

#[tokio::test]
async fn timeout_overdue_writes_no_outbox_row_for_a_child() {
    let w = world().await;
    subscriber(&w, "watcher").await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    make_overdue(&w, kids[0].id).await;
    let ids = task::timeout_overdue(&w.pool, 10).await.unwrap();
    assert_eq!(ids, vec![kids[0].id]);
    assert_eq!(reload(&w, kids[0].id).await.status, TaskStatus::TimedOut);
    assert_eq!(outbox_rows(&w, kids[0].id).await, 0);
    make_overdue(&w, parent.id).await;
    let ids = task::timeout_overdue(&w.pool, 10).await.unwrap();
    assert_eq!(ids, vec![parent.id]);
    assert_eq!(
        outbox_rows(&w, parent.id).await,
        1,
        "an overdue parent still gets its rows"
    );
}

#[tokio::test]
async fn cancel_task_labelled_writes_status_and_audit() {
    let w = world().await;
    let (_parent, kids) = parent_with_children(&w, 1).await;
    let id = kids[0].id;
    let out = task::cancel_task_labelled(
        &w.pool,
        id,
        w.principal,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    assert_eq!(out, task::CancelTaskOutcome::Cancelled);
    let r = reload(&w, id).await;
    assert_eq!(r.status, TaskStatus::Cancelled);
    assert_eq!(r.cancelled_by.as_deref(), Some("capability:echo"));
    assert_eq!(r.cancel_reason.as_deref(), Some("cancelled"));
    let audit = |w: &World| {
        let pool = w.pool.clone();
        async move {
            sqlx::query_as::<_, (Option<Uuid>, String, String, String, String)>(
                "SELECT principal, verb, verdict, reason, via FROM authz_audit WHERE resource = $1 AND reason = 'task cancelled by capability'",
            )
            .bind(format!("task:{}", id.0))
            .fetch_all(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(
        audit(&w).await,
        vec![(
            Some(w.principal.0),
            "invoke".into(),
            "allow".into(),
            "task cancelled by capability".into(),
            "capability:echo".into()
        )]
    );
    let again = task::cancel_task_labelled(
        &w.pool,
        id,
        w.principal,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    assert_eq!(
        again,
        task::CancelTaskOutcome::AlreadyFinished(TaskStatus::Cancelled)
    );
    assert_eq!(audit(&w).await.len(), 1, "no audit row on the second call");
    let missing = task::cancel_task_labelled(
        &w.pool,
        TaskId(Uuid::new_v4()),
        w.principal,
        "capability:echo",
        "capability:echo",
    )
    .await
    .unwrap();
    assert_eq!(missing, task::CancelTaskOutcome::NotFound);
}

#[tokio::test]
async fn retention_prunes_child_result() {
    let w = world().await;
    let (_parent, kids) = parent_with_children(&w, 1).await;
    complete_child(&w, &kids[0]).await;
    sqlx::query(
        "UPDATE task SET delivery_status = 'undeliverable', delivery_reason = 'caller', ended_at = now() - interval '40 days' WHERE id = $1",
    )
    .bind(kids[0].id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let day = std::time::Duration::from_secs(86_400);
    let n = kubeclaw_store::retention::prune_task_results_batch(&w.pool, 30 * day, 100)
        .await
        .unwrap();
    assert_eq!(n, 1);
    let (nulled, pruned): (bool, bool) = sqlx::query_as(
        "SELECT result_content IS NULL, result_pruned_at IS NOT NULL FROM task WHERE id = $1",
    )
    .bind(kids[0].id.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(nulled && pruned);
    let preview: Option<String> =
        sqlx::query_scalar("SELECT result_preview FROM task WHERE id = $1")
            .bind(kids[0].id.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert!(preview.is_some());
}

// ---- Task 4: store reads for capability runs -----------------------------------------------------------------------------------

const OWNER: Uuid = Uuid::from_u128(7);
const LEASE: std::time::Duration = std::time::Duration::from_secs(60);

/// The `agent_run` row for the child task `kid` (the run id is the task id), started by capability `echo`.
async fn run_for(w: &World, kid: &TaskRow, started_via: Option<&str>) -> Uuid {
    let new = NewRun {
        id: Some(kid.id.0),
        profile: "general".into(),
        mode: "background".into(),
        principal: w.principal.0,
        conversation_id: w.conv.0,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: String::new(),
        task_id: Some(kid.id.0),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!([]),
        model: None,
        task_text: "do it".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: if started_via.is_some() {
            StartedBy::Capability
        } else {
            StartedBy::Model
        },
        started_via: started_via.map(str::to_string),
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    };
    agent_run::insert(&w.pool, &new, OWNER, LEASE, None)
        .await
        .unwrap()
}

async fn other_user(w: &World) -> Uuid {
    insert_user(&w.pool, "bob", None, "active").await
}

#[tokio::test]
async fn lock_kinds_do_not_block_each_other() {
    let w = world().await;
    let gate = ApiStartGate::new(4);
    let p = w.principal.0;
    let wait = std::time::Duration::from_millis(200);
    let api = agent_run::lock_start(&w.pool, &gate, StartLockKind::Api, p, wait)
        .await
        .unwrap()
        .unwrap();
    let cap = agent_run::lock_start(&w.pool, &gate, StartLockKind::Capability, p, wait)
        .await
        .unwrap()
        .unwrap();
    let again = agent_run::lock_start(&w.pool, &gate, StartLockKind::Capability, p, wait)
        .await
        .unwrap();
    assert_eq!(again.err(), Some(StartLockTimeout::SamePrincipal));
    let again_api = agent_run::lock_start(&w.pool, &gate, StartLockKind::Api, p, wait)
        .await
        .unwrap();
    assert_eq!(again_api.err(), Some(StartLockTimeout::SamePrincipal));
    api.unlock().await;
    cap.unlock().await;
    assert_eq!(gate.map_len(), 0);
}

#[tokio::test]
async fn capability_run_state_free_existing_burned() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    let p = w.principal.0;
    let id = kids[0].id.0;
    let state = |id, who| agent_run::capability_run_state(&w.pool, id, who, parent.id.0);
    assert!(matches!(
        state(Uuid::new_v4(), p).await.unwrap(),
        ChildRunState::Free
    ));
    // The child task exists but has no run row yet: its id is taken.
    assert!(matches!(state(id, p).await.unwrap(), ChildRunState::Burned));
    run_for(&w, &kids[0], Some("capability:echo")).await;
    match state(id, p).await.unwrap() {
        ChildRunState::Existing(r) => assert_eq!(r.id, id),
        other => panic!("expected Existing, got {other:?}"),
    }
    let bob = other_user(&w).await;
    assert!(matches!(
        state(id, bob).await.unwrap(),
        ChildRunState::Burned
    ));
    // Another parent task: the run is not this parent's, so it is never Existing.
    let other_parent = capability_task(&w, "parent-2").await;
    let wrong = agent_run::capability_run_state(&w.pool, id, p, other_parent.id.0)
        .await
        .unwrap();
    assert!(matches!(wrong, ChildRunState::Burned));
    sqlx::query("DELETE FROM agent_run WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(matches!(state(id, p).await.unwrap(), ChildRunState::Burned));
}

#[tokio::test]
async fn child_run_reads_the_childs_target_scope() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 2).await;
    let p = w.principal.0;
    let plain = run_for(&w, &kids[0], Some("capability:echo")).await;
    let scoped = run_for(&w, &kids[1], Some("capability:echo")).await;
    let scope = serde_json::json!({"targets": [{"host": "a.example.com", "ports": [80, 443]}]});
    sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
        .bind(kids[1].id.0)
        .bind(&scope)
        .execute(&w.pool)
        .await
        .unwrap();
    let get = |id| agent_run::child_run_owned(&w.pool, id, parent.id.0, p);
    assert_eq!(get(plain).await.unwrap().unwrap().target_scope, None);
    assert_eq!(
        get(scoped).await.unwrap().unwrap().target_scope,
        Some((kids[1].id.0, scope.clone()))
    );
    let listed = agent_run::list_child_runs(&w.pool, parent.id.0, p, None, None, 10)
        .await
        .unwrap();
    let of = |id| {
        listed
            .iter()
            .find(|c| c.run.row.id == id)
            .unwrap()
            .target_scope
            .clone()
    };
    assert_eq!(of(plain), None);
    assert_eq!(of(scoped), Some((kids[1].id.0, scope)));
}

#[tokio::test]
async fn child_run_owned_matrix() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    let p = w.principal.0;
    let id = run_for(&w, &kids[0], Some("capability:echo")).await;
    let own = agent_run::child_run_owned(&w.pool, id, parent.id.0, p)
        .await
        .unwrap()
        .expect("own child");
    assert_eq!(own.parent_external_id, "parent-1");
    assert!(!own.result_pruned);
    assert_eq!(own.run.row.id, id);
    assert_eq!(own.run.deadline_at, Some(kids[0].deadline_at));
    let other_parent = capability_task(&w, "parent-2").await;
    let none = |id, parent, who| agent_run::child_run_owned(&w.pool, id, parent, who);
    assert!(none(id, other_parent.id.0, p).await.unwrap().is_none());
    let bob = other_user(&w).await;
    assert!(none(id, parent.id.0, bob).await.unwrap().is_none());
    assert!(none(Uuid::new_v4(), parent.id.0, p)
        .await
        .unwrap()
        .is_none());
    // A model run with no parent.
    let model_task = insert_child_without_parent(&w).await;
    let model_run = run_for(&w, &model_task, None).await;
    assert!(none(model_run, parent.id.0, p).await.unwrap().is_none());
    // After retention the result is pruned.
    complete_child(&w, &kids[0]).await;
    sqlx::query(
        "UPDATE task SET delivery_status = 'undeliverable', delivery_reason = 'caller', ended_at = now() - interval '40 days' WHERE id = $1",
    )
    .bind(kids[0].id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let day = std::time::Duration::from_secs(86_400);
    kubeclaw_store::retention::prune_task_results_batch(&w.pool, 30 * day, 100)
        .await
        .unwrap();
    let pruned = none(id, parent.id.0, p).await.unwrap().unwrap();
    assert!(pruned.result_pruned);
}

async fn insert_child_without_parent(w: &World) -> TaskRow {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
         conversation_ref, conversation_id, origin_turn_id, description, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'chan-1', 'c1', $4, 'turn-1', 'model run', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.principal.0)
    .bind(w.conv.0)
    .execute(&w.pool)
    .await
    .unwrap();
    reload(w, TaskId(id)).await
}

async fn set_run_created(w: &World, id: Uuid, secs_ago: i64) {
    sqlx::query(
        "UPDATE agent_run SET created_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(secs_ago as f64)
    .execute(&w.pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn child_run_carries_the_child_tasks_progress_note() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    let p = w.principal.0;
    let id = run_for(&w, &kids[0], Some("capability:echo")).await;
    let own = agent_run::child_run_owned(&w.pool, id, parent.id.0, p)
        .await
        .unwrap()
        .unwrap();
    assert!(own.progress_note.is_none() && own.progress_at.is_none());
    task::set_run_progress_note(&w.pool, kids[0].id.0, "echo: 2 of 5")
        .await
        .unwrap();
    let own = agent_run::child_run_owned(&w.pool, id, parent.id.0, p)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(own.progress_note.as_deref(), Some("echo: 2 of 5"));
    assert!(own.progress_at.is_some());
    let listed = agent_run::list_child_runs(&w.pool, parent.id.0, p, None, None, 10)
        .await
        .unwrap();
    assert_eq!(listed[0].progress_note.as_deref(), Some("echo: 2 of 5"));
}

#[tokio::test]
async fn list_child_runs_keyset_and_status() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 3).await;
    let p = w.principal.0;
    let mut ids = Vec::new();
    for (i, k) in kids.iter().enumerate() {
        let id = run_for(&w, k, Some("capability:echo")).await;
        set_run_created(&w, id, 100 - 10 * i as i64).await;
        ids.push(id);
    }
    // Another parent's run is never listed.
    let other_parent = capability_task(&w, "parent-2").await;
    let stray = insert_child(&w, &other_parent).await.unwrap();
    run_for(&w, &stray, Some("capability:echo")).await;
    // Newest first: ids[2], ids[1], ids[0].
    let first = agent_run::list_child_runs(&w.pool, parent.id.0, p, None, None, 2)
        .await
        .unwrap();
    let got: Vec<_> = first.iter().map(|c| c.run.row.id).collect();
    assert_eq!(got, vec![ids[2], ids[1]]);
    let last = &first[1].run.row;
    let rest = agent_run::list_child_runs(
        &w.pool,
        parent.id.0,
        p,
        None,
        Some((last.created_at, last.id)),
        2,
    )
    .await
    .unwrap();
    assert_eq!(
        rest.iter().map(|c| c.run.row.id).collect::<Vec<_>>(),
        vec![ids[0]]
    );
    assert!(first.iter().all(|c| c.parent_external_id == "parent-1"));
    sqlx::query("UPDATE agent_run SET status = 'failed', ended_at = now() WHERE id = $1")
        .bind(ids[1])
        .execute(&w.pool)
        .await
        .unwrap();
    let failed =
        agent_run::list_child_runs(&w.pool, parent.id.0, p, Some(RunStatus::Failed), None, 10)
            .await
            .unwrap();
    assert_eq!(
        failed.iter().map(|c| c.run.row.id).collect::<Vec<_>>(),
        vec![ids[1]]
    );
    let bob = other_user(&w).await;
    let theirs = agent_run::list_child_runs(&w.pool, parent.id.0, bob, None, None, 10)
        .await
        .unwrap();
    assert!(theirs.is_empty());
}

#[tokio::test]
async fn run_filter_capability_and_parent_task() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 2).await;
    let a = run_for(&w, &kids[0], Some("capability:echo")).await;
    let b = run_for(&w, &kids[1], Some("capability:other")).await;
    let other_parent = capability_task(&w, "parent-2").await;
    let stray = insert_child(&w, &other_parent).await.unwrap();
    let c = run_for(&w, &stray, Some("capability:echo")).await;
    let loose = insert_child_without_parent(&w).await;
    let d = run_for(&w, &loose, None).await;
    let ids = |f: RunFilter| {
        let pool = w.pool.clone();
        async move {
            let mut v: Vec<_> = agent_run::list_page(&pool, &f, None, 100)
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.id)
                .collect();
            v.sort();
            v
        }
    };
    let sorted = |mut v: Vec<Uuid>| {
        v.sort();
        v
    };
    let by_cap = RunFilter {
        capability: Some("echo".into()),
        ..Default::default()
    };
    assert_eq!(ids(by_cap).await, sorted(vec![a, c]));
    let by_parent = RunFilter {
        parent_task: Some(parent.id.0),
        ..Default::default()
    };
    assert_eq!(ids(by_parent).await, sorted(vec![a, b]));
    let both = RunFilter {
        capability: Some("echo".into()),
        parent_task: Some(parent.id.0),
        ..Default::default()
    };
    assert_eq!(ids(both).await, vec![a]);
    assert_eq!(ids(RunFilter::default()).await, sorted(vec![a, b, c, d]));
}

#[tokio::test]
async fn task_links_of_any_channel() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 1).await;
    let child_run = run_for(&w, &kids[0], Some("capability:echo")).await;
    let loose = insert_child_without_parent(&w).await;
    let model_run = run_for(&w, &loose, None).await;
    let links = agent_run::task_links_of(&w.pool, &[child_run, model_run, Uuid::new_v4()])
        .await
        .unwrap();
    assert_eq!(links.len(), 2);
    let of = |id| links.iter().find(|l| l.run_id == id).unwrap();
    assert_eq!(
        of(child_run).parent,
        Some((parent.id.0, "parent-1".to_string()))
    );
    assert_eq!(of(child_run).deadline_at, kids[0].deadline_at);
    assert_eq!(of(model_run).parent, None);
    assert_eq!(of(model_run).deadline_at, loose.deadline_at);
}

#[tokio::test]
async fn list_tasks_admin_parent_filter_and_external_ids() {
    let w = world().await;
    let (parent, kids) = parent_with_children(&w, 2).await;
    let other = capability_task(&w, "parent-2").await;
    let of_parent = task::list_tasks_admin(
        &w.pool,
        None,
        None,
        100,
        None,
        Some(parent.id.0),
        None,
        None,
    )
    .await
    .unwrap();
    let mut got: Vec<_> = of_parent.iter().map(|t| t.id.0).collect();
    got.sort();
    let mut want: Vec<_> = kids.iter().map(|t| t.id.0).collect();
    want.sort();
    assert_eq!(got, want);
    let all = task::list_tasks_admin(&w.pool, None, None, 100, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(all.len(), 4);
    let ext = task::external_ids_of(&w.pool, &[parent.id.0, other.id.0, Uuid::new_v4()])
        .await
        .unwrap();
    let mut ext = ext;
    ext.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        ext,
        vec![
            (parent.id.0, "parent-1".to_string()),
            (other.id.0, "parent-2".to_string())
        ]
    );
}

// ---- Lock order: a parent ending against a conversation delete or a principal erase ----
//
// The parent-ended trigger locks the parent row and then its children. A writer that ends every running task in one statement locks
// them in scan order, so it may hold a child while it waits for the parent: a lock cycle. Both writers lock parents first.

async fn deadlock_count(pool: &PgPool) -> i64 {
    // The counter is flushed by the victim's backend when it goes idle: poll until two reads 600 ms apart agree (20 s cap).
    let read = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT deadlocks FROM pg_stat_database WHERE datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap()
    };
    let mut last = read().await;
    for _ in 0..33 {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        let now = read().await;
        if now == last {
            return now;
        }
        last = now;
    }
    last
}

/// A running parent with one running child where the parent's row version sits AFTER the child's in the heap, so a scan of the
/// conversation's running tasks reaches the child first. In a fresh database that order is deterministic: the non-HOT update (an
/// indexed key column changes) writes the parent's new tuple and index entry after the child's, and the scan follows them.
async fn parent_after_child(w: &World) -> (TaskRow, TaskRow) {
    let (parent, kids) = parent_with_children(w, 1).await;
    sqlx::query(
        "UPDATE task SET external_id = 'parent-moved', external_key = 'parent-moved' WHERE id = $1",
    )
    .bind(parent.id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    (parent, kids[0].clone())
}

/// The parent end lands while the other writer waits on the parent: `holder` holds the parent row, the writer runs and blocks, then the
/// holder ends the parent (its trigger takes the child). Returns the holder's own result.
async fn end_parent_while_writer_waits(
    w: &World,
    parent: &TaskRow,
    writer_fragment: &str,
    writer: tokio::task::JoinHandle<()>,
    holder: sqlx::Transaction<'static, sqlx::Postgres>,
) -> sqlx::Result<()> {
    wait_blocked(&w.pool, writer_fragment).await;
    let mut holder = holder;
    let ended = sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test:done', cancel_reason = 'x' \
         WHERE id = $1 AND status = 'running'",
    )
    .bind(parent.id.0)
    .execute(&mut *holder)
    .await;
    let out = match ended {
        Ok(_) => holder.commit().await,
        Err(e) => Err(e),
    };
    writer.await.unwrap();
    out
}

async fn hold_parent(w: &World, parent: &TaskRow) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut holder = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM task WHERE id = $1 FOR UPDATE")
        .bind(parent.id.0)
        .execute(&mut *holder)
        .await
        .unwrap();
    holder
}

#[tokio::test]
async fn parent_end_and_conversation_delete_do_not_deadlock() {
    let w = world().await;
    let (parent, child) = parent_after_child(&w).await;
    let before = deadlock_count(&w.pool).await;
    let holder = hold_parent(&w, &parent).await;
    let (pool, conv) = (w.pool.clone(), w.conv.0);
    let writer = tokio::spawn(async move {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("DELETE FROM conversation WHERE id = $1")
            .bind(conv)
            .execute(&mut *tx)
            .await
            .expect("conversation delete must not fail (40P01 deadlock)");
        tx.commit().await.unwrap();
    });
    let ended =
        end_parent_while_writer_waits(&w, &parent, "DELETE FROM conversation", writer, holder)
            .await;
    ended.expect("parent end must not fail (40P01 deadlock)");
    assert_eq!(
        deadlock_count(&w.pool).await,
        before,
        "no deadlock was detected"
    );
    assert_eq!(reload(&w, child.id).await.status, TaskStatus::Cancelled);
    assert_eq!(reload(&w, parent.id).await.status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn parent_end_and_principal_erase_do_not_deadlock() {
    let w = world().await;
    let (parent, child) = parent_after_child(&w).await;
    let admin = PrincipalId(insert_user(&w.pool, "admin", None, "active").await);
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.principal.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let before = deadlock_count(&w.pool).await;
    let holder = hold_parent(&w, &parent).await;
    let (pool, who) = (w.pool.clone(), w.principal.0);
    let writer = tokio::spawn(async move {
        // The erase retries a deadlock victim on its own; the deadlock counter below still shows that one happened.
        erase_principal_rows(&pool, who, admin, "admin")
            .await
            .expect("principal erase must succeed");
    });
    let ended = end_parent_while_writer_waits(
        &w,
        &parent,
        "ORDER BY (parent_task_id IS NOT NULL)",
        writer,
        holder,
    )
    .await;
    ended.expect("parent end must not fail (40P01 deadlock)");
    assert_eq!(
        deadlock_count(&w.pool).await,
        before,
        "no deadlock was detected"
    );
    assert_eq!(reload(&w, child.id).await.status, TaskStatus::Cancelled);
    assert_ne!(reload(&w, parent.id).await.status, TaskStatus::Running);
}

// ---- The child task and its run row start in ONE transaction -------------------------------------------------------------

fn atomic_task<'a>(
    w: &World,
    id: Uuid,
    ext: &'a str,
    parent: &TaskRow,
    max_children: i64,
) -> NewTask<'a> {
    NewTask {
        scope_from: None,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "agent",
        id: Some(id),
        global_cap: Some(100),
        capability: "general",
        external_id: ext,
        principal: w.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "child",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: None,
        parent: Some(link(parent, max_children, 8)),
    }
}

fn atomic_run(w: &World, id: Uuid, conversation: Uuid) -> NewRun {
    NewRun {
        id: Some(id),
        profile: "general".into(),
        mode: "background".into(),
        principal: w.principal.0,
        conversation_id: conversation,
        channel_instance_id: "chan-1".into(),
        conversation_ref: "c1".into(),
        parent_turn_id: "turn-1".into(),
        parent_tool_use_id: String::new(),
        task_id: Some(id),
        status: RunStatus::Pending,
        profile_snapshot: json!({"name": "general"}),
        effective_tools: json!([]),
        model: None,
        task_text: "do it".into(),
        chain_depth: 0,
        attachments: vec![],
        started_by: StartedBy::Capability,
        started_via: Some("capability:echo".into()),
        approval_reachable: false,
        run_depth: 0,
        parent_run_id: None,
        api_key: None,
    }
}

#[tokio::test]
async fn task_and_run_start_together() {
    let w = world().await;
    let parent = capability_task(&w, "parent-1").await;
    let id = Uuid::new_v4();
    let ext = task::agent_external_id(id);
    let out = task::create_task_with_run(
        &w.pool,
        &atomic_task(&w, id, &ext, &parent, 4),
        &atomic_run(&w, id, w.conv.0),
        OWNER,
        LEASE,
    )
    .await
    .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
    assert!(matches!(
        agent_run::capability_run_state(&w.pool, id, w.principal.0, parent.id.0)
            .await
            .unwrap(),
        ChildRunState::Existing(_)
    ));
}

#[tokio::test]
async fn a_failed_run_insert_leaves_no_task_and_spends_nothing() {
    let w = world().await;
    let parent = capability_task(&w, "parent-1").await;
    let id = Uuid::new_v4();
    let ext = task::agent_external_id(id);
    // The run names a conversation that does not exist: the foreign key refuses it, after the task row went in.
    let res = task::create_task_with_run(
        &w.pool,
        &atomic_task(&w, id, &ext, &parent, 4),
        &atomic_run(&w, id, Uuid::new_v4()),
        OWNER,
        LEASE,
    )
    .await;
    assert!(res.is_err());
    assert!(task::get_task(&w.pool, TaskId(id)).await.unwrap().is_none());
    assert_eq!(reload(&w, parent.id).await.nested_calls, 0);
    assert!(matches!(
        agent_run::capability_run_state(&w.pool, id, w.principal.0, parent.id.0)
            .await
            .unwrap(),
        ChildRunState::Free
    ));
}

#[tokio::test]
async fn a_refused_start_inserts_no_run() {
    let w = world().await;
    let parent = capability_task(&w, "parent-1").await;
    let id = Uuid::new_v4();
    let ext = task::agent_external_id(id);
    let out = task::create_task_with_run(
        &w.pool,
        &atomic_task(&w, id, &ext, &parent, 0),
        &atomic_run(&w, id, w.conv.0),
        OWNER,
        LEASE,
    )
    .await
    .unwrap();
    assert!(matches!(out, CreateOutcome::TooManyChildren), "{out:?}");
    let runs: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(runs, 0);
}
