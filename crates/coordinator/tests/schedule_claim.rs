//! Active-mode schedule claim (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D7; HA R4 task 2): the row is claimed (`FOR UPDATE SKIP
//! LOCKED`) before the running-row check, the slot and quota, and every write of a held claim rides the claim's connection.
mod common;

use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::schedule::{fire_due_schedules, fire_one, FireOutcome};
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::schedule::{claim_due, due_schedules, ScheduleId, ScheduleRow};
use kubeclaw_store::turn::{insert_running, NewTurn, TurnKind};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(10);

fn active_deps(pool: &PgPool) -> Arc<TurnDeps> {
    let mut deps = test_deps(pool.clone());
    deps.background = Arc::new(
        BackgroundJobs::new(BackgroundConfig::default())
            .with_instance_id(Uuid::new_v4())
            .with_singletons(Singletons::new(
                LeaderGate::always(),
                CoordinatorMode::Active,
                Arc::new(NoProbe),
            )),
    );
    Arc::new(deps)
}

fn later() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::seconds(1)
}

async fn snapshot(pool: &PgPool, id: ScheduleId) -> ScheduleRow {
    due_schedules(pool, later())
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.id == id)
        .expect("the schedule is due")
}

async fn bucket(pool: &PgPool, principal: PrincipalId) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'schedule_fire', 10, 10, 0.0, now())",
    )
    .bind(principal.0)
    .execute(pool)
    .await
    .unwrap();
}

async fn tokens(pool: &PgPool, principal: PrincipalId) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'schedule_fire'",
    )
    .bind(principal.0)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn audit_rows(pool: &PgPool, id: ScheduleId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND verdict = 'deny'")
        .bind(schedule_resource(id))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn all_audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn next_fire(pool: &PgPool, id: ScheduleId) -> String {
    sqlx::query_scalar("SELECT next_fire_at::text FROM schedule WHERE id = $1")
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

async fn scheduled_turns(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM turn WHERE kind = 'scheduled'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn two_deps_racing_one_due_schedule_fire_it_exactly_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    bucket(&pool, principal).await;
    let (a, b) = (active_deps(&pool), active_deps(&pool));
    let row = snapshot(&pool, id).await;
    let now = later();
    let (x, y) = tokio::time::timeout(HANG * 3, async {
        tokio::join!(fire_one(&a, &row, now), fire_one(&b, &row, now))
    })
    .await
    .unwrap();
    let mut outcomes = vec![x.unwrap(), y.unwrap()];
    outcomes.sort_by_key(|o| format!("{o:?}"));
    assert_eq!(outcomes, vec![FireOutcome::Deferred, FireOutcome::Ran]);
    assert_eq!(scheduled_turns(&pool).await, 1);
    assert_eq!(
        tokens(&pool, principal).await,
        9.0,
        "ScheduleFire consumed once"
    );
    assert_eq!(next_fire(&pool, id).await, "infinity");
}

#[tokio::test]
async fn a_claim_held_elsewhere_defers_without_consuming_anything() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    bucket(&pool, principal).await;
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    let (audit, next) = (all_audit_rows(&pool).await, next_fire(&pool, id).await);

    let mut held = pool.begin().await.unwrap();
    claim_due(&mut held, id, row.next_fire_at).await.unwrap();
    let out = tokio::time::timeout(HANG, fire_one(&deps, &row, later()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out, FireOutcome::Deferred);
    assert_eq!(tokens(&pool, principal).await, 10.0);
    assert_eq!(all_audit_rows(&pool).await, audit);
    assert_eq!(next_fire(&pool, id).await, next);

    held.rollback().await.unwrap();
    let out = tokio::time::timeout(HANG, fire_one(&deps, &row, later()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(out, FireOutcome::Ran);
}

#[tokio::test]
async fn a_conversation_running_on_a_peer_defers_over_several_ticks_and_consumes_nothing() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    bucket(&pool, principal).await;
    let deps = active_deps(&pool);
    let conv = load_or_create_conversation(&pool, &channel, WATCH_CONV)
        .await
        .unwrap();
    let foreign = NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: channel.clone(),
        conversation_ref: WATCH_CONV.into(),
        principal_id: principal.0,
        conversation_id: Some(conv.0),
        source_ref: None,
        payload: None,
        owner: Uuid::new_v4(),
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    insert_running(&mut pool.acquire().await.unwrap(), &foreign)
        .await
        .unwrap();
    let last_turn: Option<String> =
        sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    let (audit, next) = (all_audit_rows(&pool).await, next_fire(&pool, id).await);
    for _ in 0..5 {
        let out = fire_due_schedules(&deps, later()).await.unwrap();
        assert_eq!(out, vec![(id, FireOutcome::Deferred)]);
        assert_eq!(tokens(&pool, principal).await, 10.0);
        assert_eq!(all_audit_rows(&pool).await, audit);
        assert_eq!(next_fire(&pool, id).await, next);
        let now_last: Option<String> =
            sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
                .bind(id.0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(now_last, last_turn);
    }
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(foreign.id)
    .execute(&pool)
    .await
    .unwrap();
    let out = fire_due_schedules(&deps, later()).await.unwrap();
    assert_eq!(out, vec![(id, FireOutcome::Ran)]);
}

#[tokio::test]
async fn a_deny_in_active_mode_marks_failed_and_audits_without_deadlocking() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(principal.0)
        .execute(&pool)
        .await
        .unwrap();
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    let out = tokio::time::timeout(HANG, fire_one(&deps, &row, later()))
        .await
        .expect("no deadlock")
        .unwrap();
    assert_eq!(out, FireOutcome::Denied("principal was deactivated".into()));
    assert!(failed_reason(&pool, id).await.is_some());
    assert_eq!(audit_rows(&pool, id).await, 1);
}

#[tokio::test]
async fn an_authorize_deny_in_active_mode_marks_failed_once_without_deadlocking() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    // Revoke the principal's own grant: `authorize()` denies.
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
        .bind(principal.0.to_string())
        .execute(&pool)
        .await
        .unwrap();
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    let out = tokio::time::timeout(HANG, fire_one(&deps, &row, later()))
        .await
        .expect("no deadlock")
        .unwrap();
    assert!(matches!(out, FireOutcome::Denied(_)), "{out:?}");
    assert!(failed_reason(&pool, id).await.is_some());
    assert_eq!(audit_rows(&pool, id).await, 1);
}

#[tokio::test]
async fn a_cancelled_snapshot_is_skipped_cancelled_in_active_mode() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    sqlx::query("UPDATE schedule SET cancelled_at = now(), cancelled_by = $2 WHERE id = $1")
        .bind(id.0)
        .bind(principal.0)
        .execute(&pool)
        .await
        .unwrap();
    let audit = all_audit_rows(&pool).await;
    let out = fire_one(&deps, &row, later()).await.unwrap();
    assert_eq!(out, FireOutcome::SkippedCancelled);
    assert!(failed_reason(&pool, id).await.is_none());
    assert_eq!(all_audit_rows(&pool).await, audit);
}

#[tokio::test]
async fn a_pending_delivery_set_by_a_peer_after_the_snapshot_is_suppressed() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    bucket(&pool, principal).await;
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    sqlx::query("UPDATE schedule SET pending_delivery = true WHERE id = $1")
        .bind(id.0)
        .execute(&pool)
        .await
        .unwrap();
    let out = fire_one(&deps, &row, later()).await.unwrap();
    assert_eq!(out, FireOutcome::Suppressed);
    assert_eq!(tokens(&pool, principal).await, 10.0);
}

#[tokio::test]
async fn a_quota_exceeded_schedule_in_active_mode_is_denied_without_blocking_or_consuming() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, _channel, id) = due_schedule_fixture(&pool).await;
    // An exhausted bucket that never refills.
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'schedule_fire', 0.5, 10, 0.0, now())",
    )
    .bind(principal.0)
    .execute(&pool)
    .await
    .unwrap();
    let deps = active_deps(&pool);
    let row = snapshot(&pool, id).await;
    let out = tokio::time::timeout(HANG, fire_one(&deps, &row, later()))
        .await
        .expect("no deadlock")
        .unwrap();
    match out {
        FireOutcome::Denied(reason) => assert!(reason.starts_with("quota exceeded"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(tokens(&pool, principal).await, 0.5, "nothing consumed");
    assert_eq!(audit_rows(&pool, id).await, 1, "one deny audit row");
    assert!(failed_reason(&pool, id).await.is_some());
    assert_eq!(scheduled_turns(&pool).await, 0);
}
