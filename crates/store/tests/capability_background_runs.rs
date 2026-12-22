//! Migration 0120: `task.parent_task_id`, the `task_parent_shape` CHECK and the parent-ended cascade trigger
//! (docs/specs/2026-12-22-v2-capability-background-runs.md 5.3, B3, B7).

use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::principal_erase::erase_principal_rows;
use kubeclaw_store::task::{
    self, CreateOutcome, NewTask, ResultFiltered, TaskId, TaskRow, TaskStatus,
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
