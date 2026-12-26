//! Durable capability cancel notices: migration 0129 and the store functions behind the sweep
//! (docs/specs/2026-12-26-v2-guard-coverage.md GC10 to GC14).

use kubeclaw_store::task::{self, TaskId};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use uuid::Uuid;

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let principal = insert_user(&pool, "alice", None, "active").await;
    insert_channel(&pool, "chan-1", "none").await;
    World {
        pool,
        _g: g,
        principal,
    }
}

/// What a test chooses about a row; everything else is fixed.
struct Row<'a> {
    name: &'a str,
    source: &'a str,
    status: &'a str,
    ended_hours_ago: f64,
    attempts: i32,
    /// Seconds from now (negative = past) for `cap_notify_next_at`.
    next_at_secs: Option<i64>,
    closed: bool,
}

fn row(name: &str) -> Row<'_> {
    Row {
        name,
        source: "capability",
        status: "cancelled",
        ended_hours_ago: 1.0 / 60.0,
        attempts: 0,
        next_at_secs: None,
        closed: false,
    }
}

async fn insert(w: &World, r: Row<'_>) -> TaskId {
    let running = r.status == "running";
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
                           conversation_ref, origin_turn_id, description, status, delivery_status, \
                           deadline_at, created_at, ended_at, cancelled_by, cap_notify_attempts, \
                           cap_notify_next_at, cap_notified_at, result_preview, result_is_error) \
         VALUES ($10, $1, 'echo', CASE WHEN $1 = 'job' THEN 'job:' || $10::text ELSE $2 END, \
                 CASE WHEN $1 = 'job' THEN 'job:' || $10::text ELSE $2 END, $3, 'chan-1', 'c1', 't', 'scan', $4, \
                 CASE WHEN $4 IN ('running', 'cancelled') THEN 'none' ELSE 'undeliverable' END, \
                 now() + interval '1 hour', now() - interval '3 days', \
                 CASE WHEN $5 THEN NULL ELSE now() - make_interval(secs => $6) END, \
                 CASE WHEN $4 = 'cancelled' THEN 'system:test' END, $7, \
                 CASE WHEN $8::bigint IS NULL THEN NULL ELSE now() + make_interval(secs => $8::bigint) END, \
                 CASE WHEN $9 THEN now() END, \
                 CASE WHEN $4 IN ('completed', 'failed') THEN 'ok' END, \
                 CASE WHEN $4 IN ('completed', 'failed') THEN false END) \
         RETURNING id",
    )
    .bind(r.source)
    .bind(r.name)
    .bind(w.principal)
    .bind(r.status)
    .bind(running)
    .bind(r.ended_hours_ago * 3600.0)
    .bind(r.attempts)
    .bind(r.next_at_secs)
    .bind(r.closed)
    .bind(Uuid::new_v4())
    .fetch_one(&w.pool)
    .await
    .unwrap();
    TaskId(id)
}

async fn due(w: &World, limit: i64) -> Vec<TaskId> {
    task::pending_capability_notices(&w.pool, limit)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.id)
        .collect()
}

async fn closed(w: &World, id: TaskId) -> bool {
    sqlx::query_scalar("SELECT cap_notified_at IS NOT NULL FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0129_adds_the_column_and_replaces_the_index() {
    let w = world().await;
    let (ty, nullable): (String, String) = sqlx::query_as(
        "SELECT data_type, is_nullable FROM information_schema.columns \
         WHERE table_name = 'task' AND column_name = 'cap_notify_next_at'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(ty, "timestamp with time zone");
    assert_eq!(nullable, "YES");
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'task_cap_notify_idx'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(def.contains("cap_notified_at IS NULL"), "{def}");
    assert!(!def.contains("cap_notify_attempts"), "{def}");
}

#[tokio::test]
async fn due_rows_follow_the_window_and_next_at() {
    let w = world().await;
    let fresh = insert(&w, row("fresh")).await;
    let future = insert(
        &w,
        Row {
            next_at_secs: Some(3600),
            ..row("future")
        },
    )
    .await;
    let past = insert(
        &w,
        Row {
            next_at_secs: Some(-60),
            ..row("past")
        },
    )
    .await;
    let old = insert(
        &w,
        Row {
            ended_hours_ago: 25.0,
            ..row("old")
        },
    )
    .await;
    let shut = insert(
        &w,
        Row {
            closed: true,
            ..row("shut")
        },
    )
    .await;
    let completed = insert(
        &w,
        Row {
            status: "completed",
            ..row("completed")
        },
    )
    .await;
    let job = insert(
        &w,
        Row {
            source: "job",
            ..row("job")
        },
    )
    .await;
    let running = insert(
        &w,
        Row {
            status: "running",
            ..row("running")
        },
    )
    .await;
    let timed_out = insert(
        &w,
        Row {
            status: "timed_out",
            ..row("timed")
        },
    )
    .await;
    let got = due(&w, 50).await;
    for (id, name) in [(fresh, "fresh"), (past, "past"), (timed_out, "timed_out")] {
        assert!(got.contains(&id), "{name} is due");
    }
    for (id, name) in [
        (future, "future next_at"),
        (old, "outside the window"),
        (shut, "closed"),
        (completed, "completed"),
        (job, "job row"),
        (running, "running"),
    ] {
        assert!(!got.contains(&id), "{name} is not due");
    }
    assert_eq!(got.len(), 3);
}

#[tokio::test]
async fn a_row_left_at_three_attempts_by_an_older_leader_is_due_again() {
    let w = world().await;
    let id = insert(
        &w,
        Row {
            attempts: 3,
            ended_hours_ago: 1.0,
            ..row("spent")
        },
    )
    .await;
    assert_eq!(due(&w, 10).await, vec![id]);
}

#[tokio::test]
async fn ordering_is_by_next_at_or_ended_at_among_due_rows() {
    let w = world().await;
    // Pushed into the future: absent, so it cannot take a slot from the later due rows.
    let blocked = insert(
        &w,
        Row {
            ended_hours_ago: 5.0,
            next_at_secs: Some(3600),
            ..row("blocked")
        },
    )
    .await;
    let a = insert(
        &w,
        Row {
            ended_hours_ago: 3.0,
            ..row("a")
        },
    )
    .await;
    let b = insert(
        &w,
        Row {
            ended_hours_ago: 2.0,
            ..row("b")
        },
    )
    .await;
    let got = due(&w, 2).await;
    assert_eq!(got, vec![a, b]);
    assert!(!got.contains(&blocked));
    // Ordering key is coalesce(next_at, ended_at): c ended long ago but retries now-ish (next_at 10 s ago),
    // so it sorts after a and b (ended 3 h and 2 h ago).
    let c = insert(
        &w,
        Row {
            ended_hours_ago: 10.0,
            next_at_secs: Some(-10),
            ..row("c")
        },
    )
    .await;
    assert_eq!(
        due(&w, 10).await,
        vec![a, b, c],
        "by coalesce(next_at, ended_at), not ended_at"
    );
}

#[tokio::test]
async fn a_failure_sets_attempts_and_next_at_on_the_database_clock() {
    let w = world().await;
    let id = insert(&w, row("f")).await;
    let attempts = task::record_capability_notify_failure(&w.pool, id, 40)
        .await
        .unwrap();
    assert_eq!(attempts, 1);
    let off: f64 = sqlx::query_scalar(
        "SELECT abs(extract(epoch FROM (cap_notify_next_at - (now() + interval '40 seconds'))))::float8 \
         FROM task WHERE id = $1",
    )
    .bind(id.0)
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert!(off < 1.0, "next_at is about now() + 40 s, off by {off}");
    assert!(due(&w, 10).await.is_empty(), "pushed out of the due set");
    assert_eq!(
        task::record_capability_notify_failure(&w.pool, id, 5)
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn a_failure_on_a_closed_row_changes_nothing() {
    let w = world().await;
    let id = insert(
        &w,
        Row {
            closed: true,
            attempts: 2,
            ..row("c")
        },
    )
    .await;
    assert_eq!(
        task::record_capability_notify_failure(&w.pool, id, 5)
            .await
            .unwrap(),
        0
    );
    let (attempts, next): (i32, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT cap_notify_attempts, cap_notify_next_at FROM task WHERE id = $1")
            .bind(id.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 2);
    assert!(next.is_none());
}

#[tokio::test]
async fn expiry_closes_each_old_row_exactly_once() {
    let w = world().await;
    let a = insert(
        &w,
        Row {
            ended_hours_ago: 25.0,
            ..row("a")
        },
    )
    .await;
    let b = insert(
        &w,
        Row {
            ended_hours_ago: 30.0,
            status: "timed_out",
            ..row("b")
        },
    )
    .await;
    assert_eq!(
        task::expire_capability_notices(&w.pool, 500).await.unwrap(),
        2
    );
    assert!(closed(&w, a).await && closed(&w, b).await);
    assert_eq!(
        task::expire_capability_notices(&w.pool, 500).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn expiry_respects_the_batch_limit_and_touches_only_old_undelivered_capability_rows() {
    let w = world().await;
    let o1 = insert(
        &w,
        Row {
            ended_hours_ago: 26.0,
            ..row("o1")
        },
    )
    .await;
    let o2 = insert(
        &w,
        Row {
            ended_hours_ago: 25.0,
            ..row("o2")
        },
    )
    .await;
    let recent = insert(
        &w,
        Row {
            ended_hours_ago: 23.0,
            ..row("recent")
        },
    )
    .await;
    let delivered = insert(
        &w,
        Row {
            ended_hours_ago: 30.0,
            closed: true,
            ..row("delivered")
        },
    )
    .await;
    let completed = insert(
        &w,
        Row {
            ended_hours_ago: 30.0,
            status: "completed",
            ..row("completed")
        },
    )
    .await;
    let job = insert(
        &w,
        Row {
            ended_hours_ago: 30.0,
            source: "job",
            ..row("job")
        },
    )
    .await;
    let running = insert(
        &w,
        Row {
            status: "running",
            ..row("running")
        },
    )
    .await;
    let before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT cap_notified_at FROM task WHERE id = $1")
            .bind(delivered.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(
        task::expire_capability_notices(&w.pool, 1).await.unwrap(),
        1
    );
    assert!(closed(&w, o1).await, "the oldest goes first");
    assert!(!closed(&w, o2).await);
    assert_eq!(
        task::expire_capability_notices(&w.pool, 500).await.unwrap(),
        1
    );
    assert!(closed(&w, o2).await);
    for (id, name) in [
        (recent, "recent"),
        (completed, "completed"),
        (job, "job"),
        (running, "running"),
    ] {
        assert!(!closed(&w, id).await, "{name} untouched");
    }
    let after: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT cap_notified_at FROM task WHERE id = $1")
            .bind(delivered.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(before, after, "an already closed row keeps its time");
}
