//! G5b sweeper, capability notifications and the deletion cascade
//! (docs/specs/2026-10-06-v2-background-tasks.md §10, §14.2). One `task_tick_and_wait` = sweep, then deliver.
mod common;

use common::*;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::task_tick_and_wait;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{CallResult, FakeCapability};
use kubeclaw_store::conversation::ConversationId;
use kubeclaw_store::task::{self, CompleteOutcome, DeliveryStatus, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

const HANG: Duration = Duration::from_secs(30);

struct S {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    deps: Arc<TurnDeps>,
    cap: Arc<FakeCapability>,
    llm: Arc<FakeLlm>,
    conv: ConversationId,
}

async fn world(replies: usize) -> S {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let (principal, conv) = (t.principal, t.conv);
    let llm = Arc::new(FakeLlm::scripted(
        (0..replies)
            .map(|i| {
                vec![
                    StreamEvent::TextDelta(format!("reply {i}")),
                    StreamEvent::End {
                        stop_reason: "end_turn".into(),
                    },
                ]
            })
            .collect(),
    ));
    let sink = Arc::new(RecordingSink::default());
    let mut results = HashMap::new();
    results.insert(
        "noop".to_string(),
        CallResult {
            content: json!([]),
            is_error: false, structured_content: None,
        },
    );
    let cap = Arc::new(FakeCapability::new(vec![], results));
    let deps = Arc::new(rich_deps(
        pool.clone(),
        llm.clone(),
        cap.clone(),
        sink.clone(),
    ));
    S {
        pool,
        _g: g,
        principal,
        deps,
        cap,
        llm,
        conv,
    }
}

/// A running task of `echo` in (chan-1, c1) (the shared `common::running_task`).
async fn running(s: &S, ext: &str) -> TaskRow {
    running_task(&s.pool, s.principal, "c1", ext).await
}

async fn tick(s: &S) -> Vec<(task::TaskId, DeliveryOutcome)> {
    tokio::time::timeout(HANG, task_tick_and_wait(&s.deps))
        .await
        .expect("a tick must not hang")
}

async fn fresh(s: &S, id: task::TaskId) -> TaskRow {
    task::get_task(&s.pool, id).await.unwrap().unwrap()
}

async fn overdue(s: &S, id: task::TaskId) {
    sqlx::query("UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1")
        .bind(id.0)
        .execute(&s.pool)
        .await
        .unwrap();
}

/// Mutation 18: an overdue task times out, a timeout follow-up is delivered IN THE SAME tick (the sweep runs
/// first), and the capability is told.
#[tokio::test]
async fn an_overdue_task_times_out_delivers_a_timeout_follow_up_and_notifies_the_capability() {
    let s = world(1).await;
    let late = running(&s, "late").await;
    let fine = running(&s, "fine").await; // positive control: not overdue, untouched
    overdue(&s, late.id).await;
    assert_eq!(tick(&s).await, vec![(late.id, DeliveryOutcome::Started)]);
    assert_eq!(fresh(&s, late.id).await.status, TaskStatus::TimedOut);
    assert_eq!(fresh(&s, late.id).await.delivery, DeliveryStatus::Delivered);
    assert_eq!(fresh(&s, fine.id).await.status, TaskStatus::Running);
    let seen = result_text(
        &s.llm.requests()[0],
        &format!("toolu_task_{}", late.id.0.simple()),
    );
    assert!(
        seen.contains("finished: timed_out;")
            && seen.ends_with(kubeclaw_coordinator::task::TASK_TIMEOUT_RESULT_TEXT),
        "{seen}"
    );
    // The capability heard about it (best effort), with an identity token for ITS audience naming the task's principal.
    let notices = s.cap.task_notices();
    assert_eq!(notices.len(), 1);
    let (endpoint, token, ext, status) = &notices[0];
    assert_eq!(
        (endpoint.as_str(), ext.as_str(), status.as_str()),
        ("http://echo.test/mcp", "late", "timed_out")
    );
    let claims = s
        .deps
        .keyring
        .as_ref()
        .unwrap()
        .verifying_only()
        .verify_identity(token, "echo")
        .expect("an identity token for the capability");
    assert_eq!(
        (claims.principal.as_str(), claims.channel_instance.as_str()),
        (s.principal.0.to_string().as_str(), "chan-1")
    );
    assert!(fresh(&s, late.id).await.cap_notified_at.is_some());
    // The system timeout is audited under the task resource (principal NULL = the coordinator).
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task timed out: deadline passed'")
        .bind(format!("task:{}", late.id.0)).fetch_one(&s.pool).await.unwrap();
    assert_eq!(audited, 1);
    // Idempotent: another tick does nothing more.
    assert!(tick(&s).await.is_empty());
    assert_eq!(s.cap.task_notices().len(), 1);
}

/// Final fix E: removing `uses.tasks` from a capability's manifest (the manifest stays) cancels its RUNNING tasks on
/// the next sweep: audited, and the capability (still registered) is told. A completed task is untouched.
#[tokio::test]
async fn a_capability_that_stops_declaring_tasks_has_its_running_tasks_cancelled_audited_and_notified(
) {
    let s = world(0).await;
    let t = running(&s, "undeclared").await;
    assert!(tick(&s).await.is_empty());
    assert_eq!(
        fresh(&s, t.id).await.status,
        TaskStatus::Running,
        "positive control: still declared, still running"
    );
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'echo'"#)
        .execute(&s.pool)
        .await
        .unwrap();
    assert!(
        tick(&s).await.is_empty(),
        "a cancelled task has no follow-up"
    );
    let r = fresh(&s, t.id).await;
    assert_eq!(
        (
            r.status,
            r.cancelled_by.as_deref(),
            r.cancel_reason.as_deref()
        ),
        (
            TaskStatus::Cancelled,
            Some("system:tasks_undeclared"),
            Some("tasks_undeclared")
        )
    );
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task cancelled by system: tasks_undeclared' AND via = 'capability:echo'")
        .bind(format!("task:{}", t.id.0)).fetch_one(&s.pool).await.unwrap();
    assert_eq!(audited, 1);
    let notices = s.cap.task_notices();
    assert_eq!(
        notices
            .iter()
            .map(|(_, _, e, st)| (e.as_str(), st.as_str()))
            .collect::<Vec<_>>(),
        [("undeclared", "cancelled")],
        "the capability still exists, so it is told"
    );
    // Idempotent.
    assert!(tick(&s).await.is_empty());
    assert_eq!(s.cap.task_notices().len(), 1);
}

#[tokio::test]
async fn a_removed_capability_cancels_its_running_tasks_and_nobody_is_notified() {
    let s = world(0).await;
    let t = running(&s, "orphan").await;
    seed_capability_with_uses(
        &s.pool,
        "other",
        "http://other.test/mcp",
        json!({"tasks": true}),
    )
    .await;
    let kept = create_task_row(&s.pool, s.principal, "chan-1", "c1", "other", "kept", None).await;
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&s.pool)
        .await
        .unwrap();
    assert!(
        tick(&s).await.is_empty(),
        "a cancelled task has no follow-up"
    );
    let r = fresh(&s, t.id).await;
    assert_eq!(
        (r.status, r.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:capability_removed"))
    );
    assert_eq!(
        fresh(&s, kept.id).await.status,
        TaskStatus::Running,
        "another capability's task is untouched"
    );
    assert!(
        s.cap.task_notices().is_empty(),
        "the manifest is gone: nothing to tell, and nothing is retried forever"
    );
    assert!(fresh(&s, t.id).await.cap_notified_at.is_some());
}

#[tokio::test]
async fn cancelled_and_born_cancelled_tasks_are_notified_once_and_a_completed_task_never_is() {
    let s = world(1).await;
    let cancelled = running(&s, "cancelled").await;
    task::cancel_owned_task(&s.pool, s.principal, "chan-1", "c1", cancelled.id)
        .await
        .unwrap();
    let born = create_task_row(
        &s.pool,
        s.principal,
        "chan-1",
        "c1",
        "echo",
        "born",
        Some("quota"),
    )
    .await;
    assert_eq!(born.status, TaskStatus::Cancelled, "born cancelled");
    completed_task(&s.pool, s.principal, "c1", "done", json!([]), false).await;
    tick(&s).await; // delivers `done`'s follow-up (its own turn) and notifies the two cancelled ones
    let mut got: Vec<(String, String)> = s
        .cap
        .task_notices()
        .into_iter()
        .map(|(_, _, e, st)| (e, st))
        .collect();
    got.sort();
    assert_eq!(
        got,
        vec![
            ("born".to_string(), "cancelled".to_string()),
            ("cancelled".to_string(), "cancelled".to_string())
        ],
        "both cancelled rows were notified; the COMPLETED task `done` was not"
    );
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 2, "exactly once each");
}

/// Mutation (notification marked done on failure): a failing capability is retried after its delay and not before.
#[tokio::test]
async fn a_failing_notification_is_retried_after_its_delay_and_not_before() {
    let s = world(0).await;
    s.cap.set_notices_failing(true);
    let t = running(&s, "flaky").await;
    task::cancel_owned_task(&s.pool, s.principal, "chan-1", "c1", t.id)
        .await
        .unwrap();
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 1, "the first attempt was made");
    let row = fresh(&s, t.id).await;
    assert_eq!(row.cap_notify_attempts, 1);
    assert!(row.cap_notified_at.is_none(), "a failed notification is NOT closed");
    assert!(
        row.cap_notify_next_at.is_some_and(|at| at > chrono::Utc::now()),
        "the next attempt is in the future"
    );
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 1, "an immediate second tick makes no attempt");
    sqlx::query("UPDATE task SET cap_notify_next_at = now() - interval '1 second' WHERE id = $1")
        .bind(t.id.0)
        .execute(&s.pool)
        .await
        .unwrap();
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 2, "the second attempt follows once it is due");
    assert_eq!(fresh(&s, t.id).await.cap_notify_attempts, 2);
    // Positive control: once the capability answers, a NEW cancelled task is notified at once.
    s.cap.set_notices_failing(false);
    let u = running(&s, "healthy").await;
    task::cancel_owned_task(&s.pool, s.principal, "chan-1", "c1", u.id)
        .await
        .unwrap();
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 3);
    assert!(fresh(&s, u.id).await.cap_notified_at.is_some());
}

/// Mutation 19: the conversation trigger. Deleting the conversation cancels its running tasks (completion
/// becomes a final 409) and the capability is told; another conversation's task is untouched.
#[tokio::test]
async fn deleting_the_conversation_cancels_its_running_tasks() {
    let s = world(0).await;
    let doomed = running(&s, "doomed").await;
    let survivor = running_task(&s.pool, s.principal, "c2", "survivor").await;
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(s.conv.0)
        .execute(&s.pool)
        .await
        .unwrap();
    let r = fresh(&s, doomed.id).await;
    assert_eq!(
        (r.status, r.cancelled_by.as_deref()),
        (TaskStatus::Cancelled, Some("system:conversation_deleted"))
    );
    assert_eq!(fresh(&s, survivor.id).await.status, TaskStatus::Running);
    assert!(matches!(
        task::complete_task(&s.pool, "capability", "echo", "doomed", &json!([]), false, task::ResultFiltered::None)
            .await
            .unwrap(),
        CompleteOutcome::NotRunning
    ));
    let audited: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND principal IS NULL AND reason = 'task cancelled by system: conversation_deleted'")
        .bind(format!("task:{}", doomed.id.0)).fetch_one(&s.pool).await.unwrap();
    assert_eq!(
        audited, 1,
        "the trigger audits the system cancellation (R9)"
    );
    tick(&s).await;
    assert_eq!(
        s.cap
            .task_notices()
            .iter()
            .map(|n| n.2.clone())
            .collect::<Vec<_>>(),
        vec!["doomed".to_string()]
    );
}

#[tokio::test]
async fn deleting_the_channel_instance_cancels_its_tasks_through_the_cascade() {
    let s = world(0).await;
    let t = running(&s, "chan-task").await;
    assert!(
        kubeclaw_store::registry::delete_channel_instance(&s.pool, "chan-1")
            .await
            .unwrap()
    );
    let r = fresh(&s, t.id).await;
    assert_eq!(
        (r.status, r.cancelled_by.as_deref(), r.conversation_id),
        (
            TaskStatus::Cancelled,
            Some("system:conversation_deleted"),
            None
        )
    );
    assert!(matches!(
        task::complete_task(
            &s.pool,
            "capability",
            "echo",
            "chan-task",
            &json!([]),
            false
        , task::ResultFiltered::None)
        .await
        .unwrap(),
        CompleteOutcome::NotRunning
    ));
    // The row outlives the channel (no foreign key, the 0008 precedent): the capability is still told.
    tick(&s).await;
    assert_eq!(s.cap.task_notices().len(), 1);
}

/// Final fix G (Task 6): a notification whose bookkeeping fails (here a trigger makes marking a `poison-*` row
/// notified fail) counts as a failed attempt, so after one the row is not due and leaves the oldest-first batch of ten, and the
/// row behind it is notified on the next tick (no head-of-line blocking).
#[tokio::test]
async fn a_notification_whose_bookkeeping_fails_is_counted_and_does_not_block_the_rows_behind_it() {
    let s = world(0).await;
    sqlx::query("CREATE FUNCTION poison_notified() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'poisoned'; END $$ LANGUAGE plpgsql")
        .execute(&s.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER poison BEFORE UPDATE OF cap_notified_at ON task FOR EACH ROW WHEN (NEW.cap_notified_at IS NOT NULL AND NEW.external_id LIKE 'poison-%') EXECUTE FUNCTION poison_notified()")
        .execute(&s.pool).await.unwrap();
    // Ten poison rows (the whole batch, oldest first) and one good row behind them. Born cancelled = notification owed.
    for i in 0..10 {
        let r = create_task_row(
            &s.pool,
            s.principal,
            "chan-1",
            "c1",
            "echo",
            &format!("poison-{i}"),
            Some("quota"),
        )
        .await;
        assert_eq!(r.status, TaskStatus::Cancelled);
    }
    let good = create_task_row(
        &s.pool,
        s.principal,
        "chan-1",
        "c1",
        "echo",
        "good",
        Some("quota"),
    )
    .await;
    assert!(tick(&s).await.is_empty());
    assert!(
        fresh(&s, good.id).await.cap_notified_at.is_none(),
        "the good row is still behind the ten poison rows in the first batch"
    );
    let rows: Vec<(i32, bool)> = sqlx::query_as(
        "SELECT cap_notify_attempts, cap_notify_next_at > now() FROM task WHERE external_id LIKE 'poison-%'",
    )
    .fetch_all(&s.pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![(1, true); 10], "each failure counted once, with a future next attempt");
    assert!(tick(&s).await.is_empty());
    assert!(
        fresh(&s, good.id).await.cap_notified_at.is_some(),
        "the poison rows are not due: the good row is notified"
    );
}

/// An upstream capability never learns of a task end: it cannot own a task, and a notification would need the KubeClaw identity
/// token the upstream is never given. The row is marked notified so it is not retried.
#[tokio::test]
async fn an_overdue_task_of_an_upstream_capability_sends_no_notification() {
    let s = world(1).await;
    sqlx::query("UPDATE capability_manifest SET upstream = '{\"credential\": \"mcp-static\"}'::jsonb WHERE name = 'echo'")
        .execute(&s.pool)
        .await
        .unwrap();
    let late = running(&s, "late").await;
    overdue(&s, late.id).await;
    tick(&s).await;
    assert_eq!(fresh(&s, late.id).await.status, TaskStatus::TimedOut);
    assert!(s.cap.task_notices().is_empty(), "{:?}", s.cap.task_notices());
    assert!(fresh(&s, late.id).await.cap_notified_at.is_some(), "marked notified, not left to retry");
}
