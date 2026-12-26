//! Migration 0125 and the copy of a target scope to the tasks started under a scoped run
//! (docs/specs/2026-12-24-v2-task-target-scope.md TS4, TS6, TS8).
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::task::{self, CreateOutcome, NewTask, TaskRow};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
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

fn nt<'a>(w: &'a World, external_id: &'a str, scope_from: Option<Uuid>) -> NewTask<'a> {
    NewTask {
        chain_depth: 0,
        source: "capability",
        id: None,
        global_cap: None,
        capability: "echo",
        external_id,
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
        scope_from,
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
    }
}

async fn created(w: &World, external_id: &str, scope_from: Option<Uuid>) -> TaskRow {
    match task::create_task(&w.pool, &nt(w, external_id, scope_from))
        .await
        .unwrap()
    {
        CreateOutcome::Created(row) => row,
        other => panic!("expected Created, got {other:?}"),
    }
}

fn scope(n: usize) -> Value {
    let targets: Vec<Value> = (0..n)
        .map(|i| json!({"host": format!("h{i}.example.com"), "ports": [80, 443]}))
        .collect();
    json!({ "targets": targets })
}

async fn set_scope(pool: &PgPool, id: Uuid, scope: &Value) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1")
        .bind(id)
        .bind(scope)
        .execute(pool)
        .await
        .map(|_| ())
}

fn sqlstate(e: &sqlx::Error) -> Option<String> {
    e.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.to_string())
}

async fn columns(pool: &PgPool, id: Uuid) -> (Option<Value>, Option<Uuid>) {
    sqlx::query_as("SELECT target_scope, target_scope_root FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0125_columns_check_and_trigger() {
    let w = world().await;
    let row = created(&w, "m-1", None).await;
    let id = row.id.0;
    assert_eq!(columns(&w.pool, id).await, (None, None));

    // The CHECK: both columns or neither, an object with 1..=16 targets.
    let only_root = sqlx::query("UPDATE task SET target_scope_root = id WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&only_root).as_deref(), Some("23514"));
    let only_scope = sqlx::query("UPDATE task SET target_scope = $2 WHERE id = $1")
        .bind(id)
        .bind(scope(1))
        .execute(&w.pool)
        .await
        .unwrap_err();
    assert_eq!(sqlstate(&only_scope).as_deref(), Some("23514"));
    for bad in [
        json!([1]),
        json!({"targets": []}),
        json!({"targets": "x"}),
        scope(17),
    ] {
        let e = set_scope(&w.pool, id, &bad).await.unwrap_err();
        assert_eq!(sqlstate(&e).as_deref(), Some("23514"), "{bad}");
    }
    assert_eq!(columns(&w.pool, id).await, (None, None));

    // A first set must name the row's own id as the root.
    let e = sqlx::query(
        "UPDATE task SET target_scope = $2, target_scope_root = gen_random_uuid() WHERE id = $1",
    )
    .bind(id)
    .bind(scope(1))
    .execute(&w.pool)
    .await
    .unwrap_err();
    assert_eq!(sqlstate(&e).as_deref(), Some("23514"));
    assert!(e.to_string().contains("first set on its root"), "{e}");

    // The first set with root = id is allowed.
    set_scope(&w.pool, id, &scope(2)).await.unwrap();
    assert_eq!(columns(&w.pool, id).await, (Some(scope(2)), Some(id)));

    // Immutable afterwards, even to the identical value.
    for again in [scope(2), scope(3)] {
        let e = set_scope(&w.pool, id, &again).await.unwrap_err();
        assert_eq!(sqlstate(&e).as_deref(), Some("23514"));
        assert!(e.to_string().contains("immutable"), "{e}");
    }
    let e =
        sqlx::query("UPDATE task SET target_scope = NULL, target_scope_root = NULL WHERE id = $1")
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap_err();
    assert_eq!(sqlstate(&e).as_deref(), Some("23514"));
    assert_eq!(columns(&w.pool, id).await, (Some(scope(2)), Some(id)));

    // Ordinary updates on a scoped row never fire the trigger.
    sqlx::query("UPDATE task SET nested_calls = nested_calls + 1 WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:test', cancel_reason = 'test' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(columns(&w.pool, id).await, (Some(scope(2)), Some(id)));
}

/// A compact scope of this size is within the exact 2048-byte limit the parser enforces, but PostgreSQL's jsonb text adds a space after
/// every `:` and `,`, so the CHECK is a coarse 4096-byte backstop.
fn compact_scope_of(host_len: usize) -> Value {
    let host = "a".repeat(host_len);
    let targets: Vec<Value> = (0..16)
        .map(|_| json!({"host": host, "ports": [80, 443]}))
        .collect();
    json!({ "targets": targets })
}

#[tokio::test]
async fn scope_check_accepts_a_compact_2040_byte_scope_that_renders_over_2048_as_jsonb_text() {
    let w = world().await;
    let row = created(&w, "b-1", None).await;
    let v = compact_scope_of(98);
    let compact = serde_json::to_string(&v).unwrap().len();
    assert!(
        (2040..=2048).contains(&compact),
        "compact length {compact} is not a boundary case"
    );
    let rendered: i32 = sqlx::query_scalar("SELECT octet_length($1::jsonb::text)")
        .bind(&v)
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(rendered > 2048, "jsonb text {rendered} must exceed 2048");
    set_scope(&w.pool, row.id.0, &v).await.unwrap();

    // Over the backstop the CHECK refuses.
    let row2 = created(&w, "b-2", None).await;
    let huge = compact_scope_of(300);
    let e = set_scope(&w.pool, row2.id.0, &huge).await.unwrap_err();
    assert_eq!(sqlstate(&e).as_deref(), Some("23514"));
}

#[tokio::test]
async fn create_task_copies_scope_and_root_from_the_named_row() {
    let w = world().await;
    let root = created(&w, "c-root", None).await;
    set_scope(&w.pool, root.id.0, &scope(2)).await.unwrap();
    let child = created(&w, "c-child", Some(root.id.0)).await;
    assert_eq!(
        columns(&w.pool, child.id.0).await,
        (Some(scope(2)), Some(root.id.0))
    );
}

#[tokio::test]
async fn scope_from_none_copies_nothing() {
    let w = world().await;
    let root = created(&w, "n-root", None).await;
    set_scope(&w.pool, root.id.0, &scope(1)).await.unwrap();
    let other = created(&w, "n-other", None).await;
    assert_eq!(columns(&w.pool, other.id.0).await, (None, None));
}

#[tokio::test]
async fn scope_from_naming_an_unscoped_or_missing_row_copies_null() {
    let w = world().await;
    let unscoped = created(&w, "u-root", None).await;
    let a = created(&w, "u-a", Some(unscoped.id.0)).await;
    assert_eq!(columns(&w.pool, a.id.0).await, (None, None));
    let b = created(&w, "u-b", Some(Uuid::new_v4())).await;
    assert_eq!(columns(&w.pool, b.id.0).await, (None, None));
}

#[tokio::test]
async fn a_started_child_keeps_the_root_not_its_parent_id() {
    let w = world().await;
    let root = created(&w, "k-root", None).await;
    set_scope(&w.pool, root.id.0, &scope(3)).await.unwrap();
    let child = created(&w, "k-child", Some(root.id.0)).await;
    let grandchild = created(&w, "k-grand", Some(child.id.0)).await;
    assert_eq!(
        columns(&w.pool, grandchild.id.0).await,
        (Some(scope(3)), Some(root.id.0))
    );
    assert_ne!(grandchild.id.0, root.id.0);
}

// ---- the start under the parent lock ----

use kubeclaw_store::task::ScopeStart;

/// Start an agent child of `parent` through the store function, with `start` as the scope decision. The child copies from the parent.
async fn start(
    pool: &PgPool,
    w: &World,
    parent: &TaskRow,
    start: ScopeStart<'_>,
) -> anyhow::Result<CreateOutcome> {
    let id = Uuid::new_v4();
    let ext = format!("agent:{id}");
    let nt = NewTask {
        scope_from: Some(parent.id.0),
        budget: None,
        max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
        chain_depth: 0,
        source: "agent",
        id: Some(id),
        global_cap: Some(100),
        capability: "general",
        external_id: &ext,
        principal: w.principal,
        channel_instance: "chan-1",
        conversation_ref: "c1",
        conversation_id: w.conv.0,
        origin_turn_id: "turn-1",
        description: "child",
        deadline_seconds: 3600,
        refuse: None,
        origin_tool: Some(task::AGENT_ORIGIN_TOOL),
        parent: Some(link_of(parent, start)),
    };
    task::create_task_supervised(pool, &nt, None, None).await
}

fn link_of<'a>(parent: &TaskRow, scope: ScopeStart<'a>) -> task::ParentLink<'a> {
    task::ParentLink {
        id: parent.id,
        capability: "echo",
        max_children: 8,
        max_nested_calls: 8,
        min_remaining_secs: 30,
        scope,
    }
}

async fn nested_calls(w: &World, id: Uuid) -> i32 {
    sqlx::query_scalar("SELECT nested_calls FROM task WHERE id = $1")
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

async fn count(w: &World, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(&w.pool).await.unwrap()
}

fn created_row(o: CreateOutcome) -> TaskRow {
    match o {
        CreateOutcome::Created(r) => r,
        other => panic!("expected Created, got {other:?}"),
    }
}

#[tokio::test]
async fn first_scope_set_happens_under_the_parent_lock() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let s = scope(2);
    let child = created_row(
        start(&w.pool, &w, &parent, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    assert_eq!(
        columns(&w.pool, parent.id.0).await,
        (Some(s.clone()), Some(parent.id.0))
    );
    assert_eq!(
        columns(&w.pool, child.id.0).await,
        (Some(s.clone()), Some(parent.id.0))
    );
    assert_eq!(
        task::target_scope_of(&w.pool, parent.id).await.unwrap(),
        Some((parent.id.0, s))
    );
}

#[tokio::test]
async fn equal_scope_on_a_later_start_is_inherited_and_a_different_one_conflicts() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let s = scope(2);
    created_row(
        start(&w.pool, &w, &parent, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    // Same members, object members in another order: equal as values.
    let reordered: Value = serde_json::from_str(&serde_json::to_string(&s).unwrap().replace(
        r#"{"host":"h0.example.com","ports":[80,443]}"#,
        r#"{"ports":[80,443],"host":"h0.example.com"}"#,
    ))
    .unwrap();
    let c2 = created_row(
        start(&w.pool, &w, &parent, ScopeStart::Set(&reordered))
            .await
            .unwrap(),
    );
    assert_eq!(columns(&w.pool, c2.id.0).await.0, Some(s.clone()));
    let c3 = created_row(
        start(&w.pool, &w, &parent, ScopeStart::Inherit { required: true })
            .await
            .unwrap(),
    );
    assert_eq!(columns(&w.pool, c3.id.0).await.0, Some(s.clone()));
    let other = scope(3);
    let out = start(&w.pool, &w, &parent, ScopeStart::Set(&other))
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeConflict), "{out:?}");
    assert_eq!(columns(&w.pool, parent.id.0).await.0, Some(s));
}

#[tokio::test]
async fn scope_after_an_unscoped_run_is_too_late_even_when_that_run_ended() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let c1 = created_row(
        start(
            &w.pool,
            &w,
            &parent,
            ScopeStart::Inherit { required: false },
        )
        .await
        .unwrap(),
    );
    task::cancel_task_system(&w.pool, c1.id, "test_reason")
        .await
        .unwrap();
    let s = scope(1);
    let out = start(&w.pool, &w, &parent, ScopeStart::Set(&s))
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeTooLate), "{out:?}");
    assert_eq!(columns(&w.pool, parent.id.0).await, (None, None));
}

/// The spec counts "any agent child row". A job or capability task whose `scope_from` names the unscoped root has no `parent_task_id`
/// and is not a child row, so it does not count; a run is the only way such a task comes to exist under the root, and that run is
/// itself an agent child row, so the refusal is not weakened.
#[tokio::test]
async fn job_and_capability_tasks_created_under_the_root_do_not_count_for_too_late() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let cap = created(&w, "k-cap", Some(parent.id.0)).await;
    let job_id = Uuid::new_v4();
    let ext = format!("job:{job_id}");
    let mut njob = nt(&w, &ext, Some(parent.id.0));
    njob.source = "job";
    njob.id = Some(job_id);
    njob.global_cap = Some(100);
    let job = created_row(task::create_task(&w.pool, &njob).await.unwrap());
    assert_eq!(columns(&w.pool, cap.id.0).await, (None, None));
    assert_eq!(columns(&w.pool, job.id.0).await, (None, None));
    let s = scope(1);
    let out = start(&w.pool, &w, &parent, ScopeStart::Set(&s))
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::Created(_)), "{out:?}");
    // The earlier copies stay unscoped: a scope is not applied retroactively.
    assert_eq!(columns(&w.pool, cap.id.0).await, (None, None));
    assert_eq!(columns(&w.pool, job.id.0).await, (None, None));
}

#[tokio::test]
async fn scoped_entry_without_a_scope_is_refused_and_writes_nothing() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let out = start(&w.pool, &w, &parent, ScopeStart::Inherit { required: true })
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeRequired), "{out:?}");
    assert_eq!(count(&w, "SELECT count(*) FROM task").await, 1);
    assert_eq!(nested_calls(&w, parent.id.0).await, 0);
    assert_eq!(columns(&w.pool, parent.id.0).await, (None, None));
}

#[tokio::test]
async fn a_refused_start_spends_no_nested_call_budget() {
    let w = world().await;
    let s = scope(1);
    let other = scope(2);
    // required
    let p1 = created(&w, "k-p1", None).await;
    let out = start(&w.pool, &w, &p1, ScopeStart::Inherit { required: true })
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeRequired));
    // conflict
    let p2 = created(&w, "k-p2", None).await;
    created_row(start(&w.pool, &w, &p2, ScopeStart::Set(&s)).await.unwrap());
    // too late
    let p3 = created(&w, "k-p3", None).await;
    created_row(
        start(&w.pool, &w, &p3, ScopeStart::Inherit { required: false })
            .await
            .unwrap(),
    );
    let (n2, n3) = (
        nested_calls(&w, p2.id.0).await,
        nested_calls(&w, p3.id.0).await,
    );
    let rows = count(&w, "SELECT count(*) FROM task").await;
    let runs = count(&w, "SELECT count(*) FROM agent_run").await;
    let out = start(&w.pool, &w, &p2, ScopeStart::Set(&other))
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeConflict));
    let out = start(&w.pool, &w, &p3, ScopeStart::Set(&s)).await.unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeTooLate));
    assert_eq!(nested_calls(&w, p1.id.0).await, 0);
    assert_eq!(nested_calls(&w, p2.id.0).await, n2);
    assert_eq!(nested_calls(&w, p3.id.0).await, n3);
    assert_eq!(
        count(&w, "SELECT count(*) FROM task").await,
        rows,
        "no child row"
    );
    assert_eq!(count(&w, "SELECT count(*) FROM agent_run").await, runs);
    assert_eq!(columns(&w.pool, p3.id.0).await, (None, None));
}

async fn check(w: &World, parent: &TaskRow, s: ScopeStart<'_>) -> Option<CreateOutcome> {
    let l = link_of(parent, s);
    task::precheck_parent(&w.pool, w.principal, w.conv.0, "chan-1", "c1", &l)
        .await
        .unwrap()
        .err()
}

#[tokio::test]
async fn precheck_parent_mirrors_the_three_refusals() {
    let w = world().await;
    let s = scope(1);
    let other = scope(2);
    let unscoped = created(&w, "k-u", None).await;
    assert!(matches!(
        check(&w, &unscoped, ScopeStart::Inherit { required: true }).await,
        Some(CreateOutcome::TargetScopeRequired)
    ));
    assert!(
        check(&w, &unscoped, ScopeStart::Inherit { required: false })
            .await
            .is_none()
    );
    assert!(check(&w, &unscoped, ScopeStart::Set(&s)).await.is_none());
    // read-only: nothing was set.
    assert_eq!(columns(&w.pool, unscoped.id.0).await, (None, None));
    created_row(
        start(
            &w.pool,
            &w,
            &unscoped,
            ScopeStart::Inherit { required: false },
        )
        .await
        .unwrap(),
    );
    assert!(matches!(
        check(&w, &unscoped, ScopeStart::Set(&s)).await,
        Some(CreateOutcome::TargetScopeTooLate)
    ));
    let scoped = created(&w, "k-s", None).await;
    created_row(
        start(&w.pool, &w, &scoped, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    assert!(matches!(
        check(&w, &scoped, ScopeStart::Set(&other)).await,
        Some(CreateOutcome::TargetScopeConflict)
    ));
    assert!(check(&w, &scoped, ScopeStart::Set(&s)).await.is_none());
    assert!(check(&w, &scoped, ScopeStart::Inherit { required: true })
        .await
        .is_none());
}

#[tokio::test]
async fn concurrent_first_starts_one_scoped_one_unscoped_end_consistently() {
    for scoped_first in [true, false] {
        let w = world().await;
        let parent = created(&w, "k-parent", None).await;
        let s = scope(1);
        let scoped = start(&w.pool, &w, &parent, ScopeStart::Set(&s));
        let plain = start(
            &w.pool,
            &w,
            &parent,
            ScopeStart::Inherit { required: false },
        );
        let (ra, rb) = if scoped_first {
            tokio::join!(scoped, plain)
        } else {
            let (rb, ra) = tokio::join!(plain, scoped);
            (ra, rb)
        };
        let (ra, rb) = (ra.unwrap(), rb.unwrap());
        let parent_scope = columns(&w.pool, parent.id.0).await.0;
        let kids: Vec<(Option<Value>,)> =
            sqlx::query_as("SELECT target_scope FROM task WHERE parent_task_id = $1")
                .bind(parent.id.0)
                .fetch_all(&w.pool)
                .await
                .unwrap();
        match (&ra, &rb) {
            // The scoped start won: the unscoped start inherits it.
            (CreateOutcome::Created(_), CreateOutcome::Created(_)) => {
                assert_eq!(parent_scope, Some(s.clone()));
                assert_eq!(kids.len(), 2);
                assert!(kids.iter().all(|k| k.0 == Some(s.clone())), "{kids:?}");
            }
            // The unscoped start won: the scope arrives too late.
            (CreateOutcome::TargetScopeTooLate, CreateOutcome::Created(_)) => {
                assert_eq!(parent_scope, None);
                assert_eq!(kids.len(), 1);
                assert!(kids[0].0.is_none());
            }
            other => panic!("inconsistent end state {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_capability_task_started_under_a_scoped_run_keeps_the_root() {
    let w = world().await;
    let parent = created(&w, "k-parent", None).await;
    let s = scope(2);
    let child = created_row(
        start(&w.pool, &w, &parent, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    // A task a run creates names the run's task as the scope source: it keeps the root, not the run's id.
    let grand = created(&w, "k-grand", Some(child.id.0)).await;
    assert_eq!(
        columns(&w.pool, grand.id.0).await,
        (Some(s), Some(parent.id.0))
    );
}

#[tokio::test]
async fn target_scope_of_reads_root_and_value() {
    let w = world().await;
    let unscoped = created(&w, "k-u", None).await;
    assert_eq!(
        task::target_scope_of(&w.pool, unscoped.id).await.unwrap(),
        None
    );
    assert_eq!(
        task::target_scope_of(&w.pool, task::TaskId(Uuid::new_v4()))
            .await
            .unwrap(),
        None
    );
    let s = scope(2);
    let root = created(&w, "k-r", None).await;
    set_scope(&w.pool, root.id.0, &s).await.unwrap();
    let child = created(&w, "k-c", Some(root.id.0)).await;
    assert_eq!(
        task::target_scope_of(&w.pool, child.id).await.unwrap(),
        Some((root.id.0, s))
    );
}

#[tokio::test]
async fn a_run_started_under_a_scoped_copy_parent_keeps_the_root() {
    let w = world().await;
    let root = created(&w, "k-root", None).await;
    let s = scope(2);
    created_row(
        start(&w.pool, &w, &root, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    // A capability task a scoped run created: a scoped copy whose root is the ancestor, not itself.
    let copy = created(&w, "k-copy", Some(root.id.0)).await;
    assert_eq!(
        columns(&w.pool, copy.id.0).await,
        (Some(s.clone()), Some(root.id.0))
    );
    let c1 = created_row(
        start(&w.pool, &w, &copy, ScopeStart::Inherit { required: true })
            .await
            .unwrap(),
    );
    assert_eq!(
        columns(&w.pool, c1.id.0).await,
        (Some(s.clone()), Some(root.id.0))
    );
    let c2 = created_row(
        start(&w.pool, &w, &copy, ScopeStart::Set(&s))
            .await
            .unwrap(),
    );
    assert_eq!(
        columns(&w.pool, c2.id.0).await,
        (Some(s.clone()), Some(root.id.0))
    );
    let other = scope(3);
    let out = start(&w.pool, &w, &copy, ScopeStart::Set(&other))
        .await
        .unwrap();
    assert!(matches!(out, CreateOutcome::TargetScopeConflict), "{out:?}");
    assert_eq!(
        columns(&w.pool, copy.id.0).await,
        (Some(s), Some(root.id.0))
    );
}
