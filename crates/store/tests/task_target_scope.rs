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
