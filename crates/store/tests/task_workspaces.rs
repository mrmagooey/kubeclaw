//! Task-scoped warm sandbox rows: `kubeclaw_store::warm_sandbox` keys by an optional task
//! (docs/specs/2026-12-23-v2-task-workspaces.md TW4, TW5, TW14).

use kubeclaw_store::warm_sandbox::{
    self as warm, CapKind, Caps, Claim, NewWarm, StartError, WarmRow,
};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

const LEASE: Duration = Duration::from_secs(60);
const LIFE: Duration = Duration::from_secs(3600);
const CAPS: Caps = Caps {
    per_principal: 10,
    task_per_principal: 10,
    total: 50,
};

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    user: Uuid,
    conv: Uuid,
    me: Uuid,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let conv = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES ($1, 'c1', $1::text)",
    )
    .bind(conv)
    .execute(&pool)
    .await
    .unwrap();
    World {
        pool,
        _g: g,
        user,
        conv,
        me: Uuid::new_v4(),
    }
}

/// A running task of the world's user and conversation.
async fn running_task(w: &World) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, status, deadline_at) \
         VALUES ($1, 'agent', 'general', $2, $2, $3, 'c1', 'ref', $4, 't1', 'subagent', 'running', now() + interval '1 hour')",
    )
    .bind(id)
    .bind(format!("agent:{id}"))
    .bind(w.user)
    .bind(w.conv)
    .execute(&w.pool)
    .await
    .unwrap();
    id
}

async fn end_task(w: &World, id: Uuid, status: &str) {
    let sql = match status {
        "completed" => {
            "UPDATE task SET status = 'completed', ended_at = now(), result_preview = 'ok', result_is_error = false, delivery_status = 'pending' WHERE id = $1"
        }
        "cancelled" => {
            "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'test' WHERE id = $1"
        }
        other => panic!("unsupported status {other}"),
    };
    sqlx::query(sql).bind(id).execute(&w.pool).await.unwrap();
}

async fn start_in(
    w: &World,
    sandbox: &str,
    task: Option<Uuid>,
    caps: Caps,
) -> Result<WarmRow, StartError> {
    let id = Uuid::new_v4();
    let pod = format!("warm-{id}");
    warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox,
            principal: w.user,
            conversation_id: w.conv,
            task_id: task,
            pod_name: &pod,
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        caps,
        w.me,
        LEASE,
    )
    .await
}

async fn make_ready(w: &World, r: &WarmRow) {
    assert!(warm::mark_busy(&w.pool, r.id, w.me, LEASE).await.unwrap());
    assert!(warm::release(&w.pool, r.id, w.me, None).await.unwrap());
}

async fn count(w: &World, table: &str) -> i64 {
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_conversation_row_and_a_task_row_of_one_sandbox_coexist_and_never_claim_each_other() {
    let w = world().await;
    let (t1, t2) = (running_task(&w).await, running_task(&w).await);
    let conv_row = start_in(&w, "box", None, CAPS).await.unwrap();
    let r1 = start_in(&w, "box", Some(t1), CAPS).await.unwrap();
    let r2 = start_in(&w, "box", Some(t2), CAPS).await.unwrap();
    assert_eq!(conv_row.task_id, None);
    assert_eq!(r1.task_id, Some(t1));
    assert_eq!(
        (conv_row.generation, r1.generation, r2.generation),
        (1, 1, 1)
    );
    for r in [&conv_row, &r1, &r2] {
        make_ready(&w, r).await;
    }
    for (task, want) in [(None, conv_row.id), (Some(t1), r1.id), (Some(t2), r2.id)] {
        let Claim::Claimed(c) =
            warm::claim(&w.pool, "box", w.user, w.conv, task, "fp1", w.me, LEASE)
                .await
                .unwrap()
        else {
            panic!("not claimed for {task:?}");
        };
        assert_eq!(c.id, want);
        assert_eq!(c.task_id, task);
        let peeked = warm::peek(&w.pool, "box", w.user, w.conv, task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(peeked.id, want);
    }
    let other = Uuid::new_v4();
    assert!(warm::peek(&w.pool, "box", w.user, w.conv, Some(other))
        .await
        .unwrap()
        .is_none());
    assert_eq!(
        warm::claim(
            &w.pool,
            "box",
            w.user,
            w.conv,
            Some(other),
            "fp1",
            w.me,
            LEASE
        )
        .await
        .unwrap(),
        Claim::None
    );
}

#[tokio::test]
async fn start_row_refuses_a_task_that_is_not_running() {
    let w = world().await;
    let done = running_task(&w).await;
    end_task(&w, done, "completed").await;
    let cancelled = running_task(&w).await;
    end_task(&w, cancelled, "cancelled").await;
    for task in [Uuid::new_v4(), done, cancelled] {
        let r = start_in(&w, "box", Some(task), CAPS).await;
        assert!(matches!(r, Err(StartError::TaskEnded)), "{task}: {r:?}");
    }
    assert_eq!(count(&w, "warm_sandbox").await, 0);
    assert_eq!(count(&w, "warm_sandbox_scope").await, 0);

    // A missing conversation stays the distinct `Gone`.
    let id = Uuid::new_v4();
    let r = warm::start_row(
        &w.pool,
        &NewWarm {
            id,
            sandbox: "box",
            principal: w.user,
            conversation_id: Uuid::new_v4(),
            task_id: None,
            pod_name: "p",
            fingerprint: "fp1",
            lifetime: LIFE,
        },
        CAPS,
        w.me,
        LEASE,
    )
    .await;
    assert!(matches!(r, Err(StartError::Gone)), "{r:?}");
    assert_eq!(StartError::TaskEnded.to_string(), "the task has ended");
}

#[tokio::test]
async fn the_per_principal_cap_counts_task_rows_and_conversation_rows_separately() {
    let w = world().await;
    let caps = Caps {
        per_principal: 1,
        task_per_principal: 2,
        total: 10,
    };
    let tasks = [
        running_task(&w).await,
        running_task(&w).await,
        running_task(&w).await,
    ];
    start_in(&w, "box", None, caps).await.unwrap();
    let first = start_in(&w, "box", Some(tasks[0]), caps).await.unwrap();
    start_in(&w, "box", Some(tasks[1]), caps).await.unwrap();
    let third = start_in(&w, "box", Some(tasks[2]), caps).await;
    assert!(
        matches!(third, Err(StartError::CapExceeded(CapKind::PerPrincipal))),
        "{third:?}"
    );
    // A stopping task row still counts.
    assert!(warm::mark_stopping(&w.pool, first.id, "idle")
        .await
        .unwrap());
    let third = start_in(&w, "box", Some(tasks[2]), caps).await;
    assert!(
        matches!(third, Err(StartError::CapExceeded(CapKind::PerPrincipal))),
        "{third:?}"
    );
    // The conversation cap is its own.
    let second_conv = start_in(&w, "other", None, caps).await;
    assert!(
        matches!(
            second_conv,
            Err(StartError::CapExceeded(CapKind::PerPrincipal))
        ),
        "{second_conv:?}"
    );

    // `total` counts both kinds.
    let w = world().await;
    let caps = Caps {
        per_principal: 10,
        task_per_principal: 10,
        total: 3,
    };
    let (a, b, c) = (
        running_task(&w).await,
        running_task(&w).await,
        running_task(&w).await,
    );
    start_in(&w, "box", None, caps).await.unwrap();
    start_in(&w, "box", Some(a), caps).await.unwrap();
    start_in(&w, "box", Some(b), caps).await.unwrap();
    for task in [Some(c), None] {
        let sandbox = if task.is_some() { "box" } else { "other" };
        let r = start_in(&w, sandbox, task, caps).await;
        assert!(
            matches!(r, Err(StartError::CapExceeded(CapKind::Total))),
            "{task:?}: {r:?}"
        );
    }
}

#[tokio::test]
async fn the_ceiling_clause_applies_only_to_conversation_rows() {
    let w = world().await;
    let t = running_task(&w).await;
    let conv_row = start_in(&w, "box", None, CAPS).await.unwrap();
    let task_row = start_in(&w, "box", Some(t), CAPS).await.unwrap();
    for r in [&conv_row, &task_row] {
        make_ready(&w, r).await;
    }
    sqlx::query(
        "UPDATE warm_sandbox SET created_at = now() - interval '5 hours', expires_at = now() + interval '19 hours'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    let stopped = warm::stop_idle_and_expired(&w.pool, Duration::from_secs(4 * 3600))
        .await
        .unwrap();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].id, conv_row.id);
    assert_eq!(stopped[0].reason, "expired");
    let task_state = warm::get(&w.pool, task_row.id)
        .await
        .unwrap()
        .unwrap()
        .state;
    assert_eq!(task_state, "ready");

    // The `expires_at` clause still applies to a task row.
    sqlx::query("UPDATE warm_sandbox SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(task_row.id)
        .execute(&w.pool)
        .await
        .unwrap();
    let stopped = warm::stop_idle_and_expired(&w.pool, Duration::from_secs(4 * 3600))
        .await
        .unwrap();
    assert_eq!(stopped.len(), 1, "{stopped:?}");
    assert_eq!(stopped[0].id, task_row.id);
    assert_eq!(stopped[0].reason, "expired");
}

#[tokio::test]
async fn drop_stale_scopes_keeps_a_task_scope_that_has_a_row_and_ignores_other_tasks() {
    let w = world().await;
    let (live, gone) = (running_task(&w).await, Uuid::new_v4());
    start_in(&w, "box", Some(live), CAPS).await.unwrap();
    for (sandbox, task) in [("lonely", None), ("box", Some(gone))] {
        sqlx::query(
            "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, task_id, generation) VALUES ($1, $2, $3, $4, 1)",
        )
        .bind(sandbox)
        .bind(w.user)
        .bind(w.conv)
        .bind(task)
        .execute(&w.pool)
        .await
        .unwrap();
    }
    // A conversation row of the same sandbox must not keep the task scope of another task alive either.
    start_in(&w, "box", None, CAPS).await.unwrap();
    sqlx::query("UPDATE warm_sandbox_scope SET touched_at = now() - interval '31 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    let dropped = warm::drop_stale_scopes(&w.pool, Duration::from_secs(30 * 86400))
        .await
        .unwrap();
    assert_eq!(dropped, 2);
    let left: Vec<(String, Option<Uuid>)> = sqlx::query_as(
        "SELECT sandbox, task_id FROM warm_sandbox_scope ORDER BY task_id NULLS FIRST",
    )
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        left,
        vec![("box".to_string(), None), ("box".to_string(), Some(live))]
    );
}

#[derive(Debug)]
struct Stub(&'static str);

impl std::fmt::Display for Stub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "stub {}", self.0)
    }
}

impl std::error::Error for Stub {}

impl sqlx::error::DatabaseError for Stub {
    fn message(&self) -> &str {
        "stub"
    }
    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0.into())
    }
    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }
    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }
    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

#[test]
fn a_deadlock_or_serialization_failure_is_the_retryable_busy_variant() {
    for code in ["40P01", "40001"] {
        let e = StartError::from(sqlx::Error::Database(Box::new(Stub(code))));
        assert!(matches!(e, StartError::Busy), "{code}: {e:?}");
    }
    let other = StartError::from(sqlx::Error::Database(Box::new(Stub("23503"))));
    assert!(matches!(other, StartError::Db(_)), "{other:?}");
    assert_eq!(StartError::Busy.to_string(), "the database was busy");
}
