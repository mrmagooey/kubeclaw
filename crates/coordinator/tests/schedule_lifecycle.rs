//! Schedule lifecycle (G2, docs/specs/2026-10-05-v2-schedule-lifecycle.md):
//! scheduler semantics (Task 2) and the model tools (Task 3).
mod common;

use chrono::{Duration, Utc};
use common::{due_schedule_fixture, test_deps, WATCH_CONV};
use kubeclaw_coordinator::schedule::{fire_one, FireOutcome};
use kubeclaw_store::schedule::{
    cancel_owned_schedule, due_schedules, list_schedules_admin, CancelOutcome, ScheduleId,
    ScheduleRow, ScheduleStatus,
};
use sqlx::PgPool;

async fn snapshot(pool: &PgPool, id: ScheduleId, now: chrono::DateTime<Utc>) -> ScheduleRow {
    due_schedules(pool, now)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .expect("the fixture schedule must be due")
}

/// Replaces the fixture's ad-hoc grant roles with the production ones
/// (`grant_schedule_invoke`, named `schedule-invoke-<id>-<kind>`). A real
/// cancel revokes exactly those by name; the fixture's `test-role-*` roles
/// would survive it, so a test of refusal-at-reauthorization needs the real
/// shape.
async fn production_grants(
    pool: &PgPool,
    principal: kubeclaw_store::PrincipalId,
    channel: &str,
    id: ScheduleId,
) {
    sqlx::query(
        "DELETE FROM role WHERE id IN (SELECT role_id FROM role_permission WHERE resource = $1)",
    )
    .bind(format!("schedule:{}", id.0))
    .execute(pool)
    .await
    .unwrap();
    kubeclaw_store::schedule::grant_schedule_invoke(pool, id, principal, channel)
        .await
        .unwrap();
}

async fn audit_count(pool: &PgPool, id: ScheduleId, verdict: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = $2")
        .bind(format!("schedule:{}", id.0))
        .bind(verdict)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn last_turn_id(pool: &PgPool, id: ScheduleId) -> Option<String> {
    sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn failed_reason(pool: &PgPool, id: ScheduleId) -> Option<String> {
    sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn pending(pool: &PgPool, id: ScheduleId) -> bool {
    sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_fire_racing_a_cancel_is_refused_at_reauth_and_the_schedule_is_not_marked_failed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    let (cp, cc, control) = due_schedule_fixture(&pool).await; // positive control, never cancelled
    production_grants(&pool, principal, &channel, id).await;
    production_grants(&pool, cp, &cc, control).await;
    let deps = test_deps(pool.clone());
    let now = Utc::now() + Duration::seconds(1);

    // The batch already holds both rows when the cancel commits.
    let row = snapshot(&pool, id, now).await;
    let control_row = snapshot(&pool, control, now).await;
    assert_eq!(
        cancel_owned_schedule(&pool, principal, &channel, WATCH_CONV, id)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );

    assert_eq!(
        fire_one(&deps, &row, now).await.unwrap(),
        FireOutcome::SkippedCancelled
    );

    assert_eq!(
        failed_reason(&pool, id).await,
        None,
        "cancelled wins: never marked failed"
    );
    let rows = list_schedules_admin(&pool, Some(principal), true, 10, 0)
        .await
        .unwrap();
    assert_eq!(rows[0].status(), ScheduleStatus::Cancelled);
    assert_eq!(last_turn_id(&pool, id).await, None, "no turn was bound");
    assert!(!pending(&pool, id).await);
    // Refused at re-authorization BECAUSE the roles are gone: one deny row,
    // no allow row. (Skipping role revocation would flip these two.)
    assert_eq!(audit_count(&pool, id, "deny").await, 1);
    assert_eq!(audit_count(&pool, id, "allow").await, 0);

    // Positive control, same test, same deps: the identical fire on the
    // uncancelled snapshot runs, binds a turn and sets the pending flag.
    assert_eq!(
        fire_one(&deps, &control_row, now).await.unwrap(),
        FireOutcome::Ran
    );
    assert!(last_turn_id(&pool, control).await.is_some());
    assert!(pending(&pool, control).await);
    assert_eq!(audit_count(&pool, control, "allow").await, 1);
}

/// The second backstop: authorization still ALLOWS (roles intact -- the
/// cancel is simulated by setting the column directly) but the advance's SQL
/// predicate stops the fire before any side effect.
#[tokio::test]
async fn a_cancel_between_authorize_and_advance_stops_the_fire_before_any_side_effect() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    let (_cp, _cc, control) = due_schedule_fixture(&pool).await;
    let deps = test_deps(pool.clone());
    let now = Utc::now() + Duration::seconds(1);
    let row = snapshot(&pool, id, now).await;
    let control_row = snapshot(&pool, control, now).await;
    sqlx::query(
        "UPDATE schedule SET cancelled_at = now(), cancelled_by = 'test:backstop' WHERE id = $1",
    )
    .bind(id.0)
    .execute(&pool)
    .await
    .unwrap();

    assert_eq!(
        fire_one(&deps, &row, now).await.unwrap(),
        FireOutcome::SkippedCancelled
    );

    assert_eq!(
        audit_count(&pool, id, "allow").await,
        1,
        "authorize allowed: only the advance predicate stopped it"
    );
    assert_eq!(last_turn_id(&pool, id).await, None);
    assert!(!pending(&pool, id).await);
    let next = list_schedules_admin(&pool, Some(principal), true, 10, 0)
        .await
        .unwrap()[0]
        .next_fire_at;
    assert!(
        next.is_some(),
        "a cancelled one-shot is not retired to infinity"
    );

    // Positive control: the uncancelled schedule runs through the same path.
    assert_eq!(
        fire_one(&deps, &control_row, now).await.unwrap(),
        FireOutcome::Ran
    );
    assert!(last_turn_id(&pool, control).await.is_some());
    assert!(pending(&pool, control).await);
}

/// `deny()` (the direct-audit path) on a cancelled schedule writes nothing.
#[tokio::test]
async fn deny_on_a_cancelled_schedule_writes_no_scheduler_audit_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    let (_gp, gchannel, control) = due_schedule_fixture(&pool).await;
    let deps = test_deps(pool.clone());
    let now = Utc::now() + Duration::seconds(1);
    let row = snapshot(&pool, id, now).await;
    let control_row = snapshot(&pool, control, now).await;
    // Make fire_one take a deny() path for both: the conversation is gone.
    for chan in [&channel, &gchannel] {
        sqlx::query(
            "DELETE FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
        )
        .bind(chan)
        .bind(WATCH_CONV)
        .execute(&pool)
        .await
        .unwrap();
    }
    cancel_owned_schedule(&pool, principal, &channel, WATCH_CONV, id)
        .await
        .unwrap();

    assert_eq!(
        fire_one(&deps, &row, now).await.unwrap(),
        FireOutcome::SkippedCancelled
    );
    assert_eq!(
        audit_count(&pool, id, "deny").await,
        0,
        "no scheduler-written failure audit"
    );
    assert_eq!(failed_reason(&pool, id).await, None);

    // Positive control: the identical deny path on the UNcancelled schedule
    // audits and fails it.
    assert!(matches!(
        fire_one(&deps, &control_row, now).await.unwrap(),
        FireOutcome::Denied(_)
    ));
    assert_eq!(audit_count(&pool, control, "deny").await, 1);
    assert!(failed_reason(&pool, control).await.is_some());
}

/// A cancelled-AND-failed row (the cancel raced a fire-time deny that had
/// already committed) reads `cancelled` in both views.
#[tokio::test]
async fn a_row_that_is_both_failed_and_cancelled_reads_cancelled() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    assert_eq!(
        kubeclaw_store::schedule::mark_schedule_failed(&pool, id, "grant revoked")
            .await
            .unwrap(),
        kubeclaw_store::schedule::ScheduleWrite::Applied
    );
    cancel_owned_schedule(&pool, principal, &channel, WATCH_CONV, id)
        .await
        .unwrap();
    let rows = list_schedules_admin(&pool, Some(principal), true, 10, 0)
        .await
        .unwrap();
    assert_eq!(rows[0].failed_reason.as_deref(), Some("grant revoked"));
    assert_eq!(rows[0].status(), ScheduleStatus::Cancelled);
}
