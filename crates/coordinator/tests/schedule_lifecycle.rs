//! Schedule lifecycle (G2, docs/specs/2026-10-05-v2-schedule-lifecycle.md):
//! scheduler semantics (Task 2) and the model tools (Task 3).
mod common;

use chrono::{Duration, Utc};
use common::{
    due_schedule_fixture, due_schedule_fixture_with, gated, shared_log_buf, test_deps, turn_ctx,
    WATCH_CONV,
};
use kubeclaw_coordinator::schedule::lifecycle::{
    CancelScheduleBuiltin, ListSchedulesBuiltin, CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL,
    NO_SUCH_SCHEDULE,
};
use kubeclaw_coordinator::schedule::{
    fire_due_schedules, fire_due_schedules_and_wait, fire_one, FireOutcome,
};
use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey};
use kubeclaw_coordinator::turn::tools::{authorize_tool, visible_tool_list, BuiltinTool, CallMeta};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::schedule::{
    cancel_owned_schedule, due_schedules, list_schedules_admin, CancelOutcome, ScheduleId,
    ScheduleRow, ScheduleStatus, Trigger,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{
    grant_role, insert_channel, insert_schedule, insert_user, widen_unverified_ceiling,
};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration as StdDuration;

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
    let rows = list_schedules_admin(&pool, Some(principal), true, 10, None)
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
    let next = list_schedules_admin(&pool, Some(principal), true, 10, None)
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
    let rows = list_schedules_admin(&pool, Some(principal), true, 10, None)
        .await
        .unwrap();
    assert_eq!(rows[0].failed_reason.as_deref(), Some("grant revoked"));
    assert_eq!(rows[0].status(), ScheduleStatus::Cancelled);
}

const META: CallMeta = CallMeta { group_size: 1 };

struct Conv {
    p: PrincipalId,
    channel: String,
}

async fn world(pool: &PgPool) -> Conv {
    let p = PrincipalId(
        insert_user(pool, &format!("u-{}", uuid::Uuid::new_v4()), None, "active").await,
    );
    let channel = format!("chan-{}", uuid::Uuid::new_v4());
    insert_channel(pool, &channel, "oidc_jwt").await;
    Conv { p, channel }
}

fn ids_of(v: &serde_json::Value) -> Vec<String> {
    v["schedules"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn list_schedules_returns_only_this_conversations_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let mine = insert_schedule(
        &pool,
        w.p.0,
        &w.channel,
        "conv-1",
        "mine",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let sibling = insert_schedule(
        &pool,
        w.p.0,
        &w.channel,
        "conv-2",
        "theirs",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let list = ListSchedulesBuiltin::new(pool.clone());

    let ctx1 = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    let v = list.call(&ctx1, serde_json::json!({}), META).await.unwrap();
    assert_eq!(ids_of(&v), vec![mine.0.to_string()]);
    assert_eq!(v["truncated"], false);

    // Positive control for the absence above: the sibling conversation sees its own.
    let ctx2 = turn_ctx(&pool, w.p, &w.channel, "conv-2").await;
    let v2 = list.call(&ctx2, serde_json::json!({}), META).await.unwrap();
    assert_eq!(ids_of(&v2), vec![sibling.0.to_string()]);

    // Another principal in the SAME conversation_ref sees nothing of it.
    let other = world(&pool).await;
    let ctx3 = turn_ctx(&pool, other.p, &w.channel, "conv-1").await;
    assert!(ids_of(&list.call(&ctx3, serde_json::json!({}), META).await.unwrap()).is_empty());
}

#[tokio::test]
async fn cancel_schedule_cancels_an_own_schedule_and_is_idempotent() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let id = insert_schedule(
        &pool,
        w.p.0,
        &w.channel,
        "conv-1",
        "p",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let ctx = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    let cancel = CancelScheduleBuiltin::new(pool.clone());
    let args = serde_json::json!({ "schedule_id": id.0.to_string() });

    let first = cancel.call(&ctx, args.clone(), META).await.unwrap();
    assert_eq!(
        first,
        serde_json::json!({ "schedule_id": id.0.to_string(), "status": "cancelled", "already_cancelled": false })
    );
    let second = cancel.call(&ctx, args, META).await.unwrap();
    assert_eq!(second["already_cancelled"], true);
    assert_eq!(second["status"], "cancelled");

    // And it shows as cancelled in the list.
    let v = ListSchedulesBuiltin::new(pool.clone())
        .call(&ctx, serde_json::json!({}), META)
        .await
        .unwrap();
    assert_eq!(v["schedules"][0]["status"], "cancelled");
}

#[tokio::test]
async fn a_schedule_of_another_conversation_cannot_be_cancelled_and_looks_exactly_like_an_unknown_id(
) {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let sibling = insert_schedule(
        &pool,
        w.p.0,
        &w.channel,
        "conv-2",
        "p",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let ctx1 = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    let cancel = CancelScheduleBuiltin::new(pool.clone());

    // Injected ownership fields are ignored (no field to bind to).
    let not_owned = cancel
        .call(
            &ctx1,
            serde_json::json!({
                "schedule_id": sibling.0.to_string(),
                "principal": w.p.0.to_string(),
                "conversation_ref": "conv-2",
                "channel_instance": w.channel,
            }),
            META,
        )
        .await
        .unwrap_err()
        .to_string();
    let unknown = cancel
        .call(
            &ctx1,
            serde_json::json!({ "schedule_id": uuid::Uuid::new_v4().to_string() }),
            META,
        )
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(not_owned, NO_SUCH_SCHEDULE);
    assert_eq!(unknown, NO_SUCH_SCHEDULE);
    assert_eq!(
        not_owned, unknown,
        "unknown and not-owned must be byte-identical"
    );

    // The sibling schedule is untouched...
    let ctx2 = turn_ctx(&pool, w.p, &w.channel, "conv-2").await;
    let v = ListSchedulesBuiltin::new(pool.clone())
        .call(&ctx2, serde_json::json!({}), META)
        .await
        .unwrap();
    assert_eq!(v["schedules"][0]["status"], "active");
    // ...and its owning conversation CAN cancel it (positive control).
    let ok = cancel
        .call(
            &ctx2,
            serde_json::json!({ "schedule_id": sibling.0.to_string() }),
            META,
        )
        .await
        .unwrap();
    assert_eq!(ok["already_cancelled"], false);
}

#[tokio::test]
async fn cancel_schedule_rejects_a_missing_or_malformed_id_distinctly() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let ctx = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    let cancel = CancelScheduleBuiltin::new(pool.clone());
    let bad = cancel
        .call(&ctx, serde_json::json!({ "schedule_id": "nope" }), META)
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(
        bad,
        "kubeclaw/cancel_schedule: invalid arguments: schedule_id must be a UUID"
    );
    let missing = cancel
        .call(&ctx, serde_json::json!({}), META)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        missing.starts_with("kubeclaw/cancel_schedule: invalid arguments:"),
        "{missing}"
    );
}

async fn grant_both(pool: &PgPool, w: &Conv, tool: &str) {
    let resource = format!("tool:{tool}");
    grant_role(pool, "user", &w.p.0.to_string(), &resource).await;
    grant_role(pool, "channel_instance", &w.channel, &resource).await;
}

async fn visible(pool: &PgPool, ctx: &kubeclaw_coordinator::turn::TurnContext) -> Vec<String> {
    let policy = SqlPolicyEngine::new(pool.clone());
    let builtins: Vec<Arc<dyn BuiltinTool>> = vec![
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        Arc::new(CancelScheduleBuiltin::new(pool.clone())),
    ];
    let none = kubeclaw_coordinator::FakeCapability::new(vec![], std::collections::HashMap::new());
    visible_tool_list(
        pool,
        &policy,
        ctx,
        &builtins,
        &none,
        None,
        std::time::Duration::from_secs(60),
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|t| t.name)
    .collect()
}

#[tokio::test]
async fn both_tools_are_visible_only_when_granted_to_the_user_and_the_channel() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let ctx = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    let policy = SqlPolicyEngine::new(pool.clone());

    assert!(
        visible(&pool, &ctx).await.is_empty(),
        "no grants, nothing visible"
    );
    assert!(!authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
        .await
        .unwrap());

    grant_both(&pool, &w, LIST_SCHEDULES_TOOL).await;
    assert_eq!(
        visible(&pool, &ctx).await,
        vec![LIST_SCHEDULES_TOOL.to_string()],
        "grants are per tool"
    );
    grant_both(&pool, &w, CANCEL_SCHEDULE_TOOL).await;
    let mut both = visible(&pool, &ctx).await;
    both.sort();
    assert_eq!(
        both,
        vec![
            CANCEL_SCHEDULE_TOOL.to_string(),
            LIST_SCHEDULES_TOOL.to_string()
        ]
    );
    assert!(
        authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
            .await
            .unwrap(),
        "dispatch-time check agrees"
    );
}

#[tokio::test]
async fn a_grant_to_only_the_user_or_only_the_channel_is_not_enough() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user_only = world(&pool).await;
    let channel_only = world(&pool).await;
    let both = world(&pool).await;
    let resource = format!("tool:{CANCEL_SCHEDULE_TOOL}");
    grant_role(&pool, "user", &user_only.p.0.to_string(), &resource).await;
    grant_role(&pool, "channel_instance", &channel_only.channel, &resource).await;
    grant_both(&pool, &both, CANCEL_SCHEDULE_TOOL).await;
    let policy = SqlPolicyEngine::new(pool.clone());

    for w in [&user_only, &channel_only] {
        let ctx = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
        assert!(!authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
            .await
            .unwrap());
        assert!(visible(&pool, &ctx).await.is_empty());
    }
    // Positive control: grants on both sides allow.
    let ctx = turn_ctx(&pool, both.p, &both.channel, "conv-1").await;
    assert!(authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
        .await
        .unwrap());
}

#[tokio::test]
async fn an_unverified_channel_is_refused_for_both_tools_until_the_ceiling_is_widened() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let p = PrincipalId(insert_user(&pool, "unv-user", None, "active").await);
    insert_channel(&pool, "unv-chan", "none").await;
    let w = Conv {
        p,
        channel: "unv-chan".into(),
    };
    let ctx = turn_ctx(&pool, p, "unv-chan", "conv-1").await;
    let policy = SqlPolicyEngine::new(pool.clone());
    for tool in [LIST_SCHEDULES_TOOL, CANCEL_SCHEDULE_TOOL] {
        grant_both(&pool, &w, tool).await;
    }

    assert!(
        visible(&pool, &ctx).await.is_empty(),
        "the unverified-ceiling caps both tools"
    );
    assert!(!authorize_tool(&policy, &ctx, LIST_SCHEDULES_TOOL, None)
        .await
        .unwrap());
    assert!(!authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
        .await
        .unwrap());

    // Positive control: the documented operator fix, per tool.
    widen_unverified_ceiling(&pool, &format!("tool:{LIST_SCHEDULES_TOOL}")).await;
    assert_eq!(
        visible(&pool, &ctx).await,
        vec![LIST_SCHEDULES_TOOL.to_string()]
    );
    widen_unverified_ceiling(&pool, &format!("tool:{CANCEL_SCHEDULE_TOOL}")).await;
    assert_eq!(visible(&pool, &ctx).await.len(), 2);
    assert!(authorize_tool(&policy, &ctx, CANCEL_SCHEDULE_TOOL, None)
        .await
        .unwrap());
}

// ---------- G5a task 4: deferral (docs/specs/2026-10-05-v2-turn-control.md §8) ----------

const HANG_GUARD: StdDuration = StdDuration::from_secs(10);

async fn next_fire_at(pool: &PgPool, id: ScheduleId) -> chrono::DateTime<Utc> {
    sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn put_bucket(pool: &PgPool, principal: PrincipalId, kind: &str, tokens: f64) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, \
         refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, $3::float8::numeric, $3::float8::numeric, 0.0, now())",
    )
    .bind(principal.0)
    .bind(kind)
    .bind(tokens)
    .execute(pool)
    .await
    .unwrap();
}

async fn bucket_tokens(pool: &PgPool, principal: PrincipalId, kind: &str) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = $2")
        .bind(principal.0)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn outcome_of(results: &[(ScheduleId, FireOutcome)], id: ScheduleId) -> Option<FireOutcome> {
    results
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, o)| o.clone())
}

#[tokio::test]
async fn a_due_schedule_in_a_busy_conversation_is_deferred_untouched_and_fires_once_when_free() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let log = shared_log_buf();
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    // Positive control: a second due schedule in an IDLE conversation of another channel.
    let (_p2, _c2, idle_id) = due_schedule_fixture(&pool).await;
    put_bucket(&pool, principal, "schedule_fire", 5.0).await;
    let deps = Arc::new(test_deps(pool.clone()));
    // A turn (or a message queue) is running in the schedule's conversation.
    let busy = deps
        .turn_control
        .try_start(
            SlotKey::new(&channel, WATCH_CONV),
            Admission {
                turn_id: "busy-turn".into(),
                owner: Owner::new(principal, ""),
                idempotency_key: None,
            },
        )
        .expect("the conversation starts idle");
    let now = Utc::now() + Duration::seconds(1);
    let due_at = next_fire_at(&pool, id).await;

    for tick in 0..3 {
        let results = tokio::time::timeout(HANG_GUARD, fire_due_schedules_and_wait(&deps, now))
            .await
            .expect("the scheduler must not wait for a busy conversation")
            .unwrap();
        assert_eq!(
            outcome_of(&results, id),
            Some(FireOutcome::Deferred),
            "tick {tick}"
        );
        if tick == 0 {
            assert_eq!(
                outcome_of(&results, idle_id),
                Some(FireOutcome::Ran),
                "the idle schedule fires in the same tick: one busy conversation blocks no other"
            );
        }
    }
    // Deferred means UNTOUCHED: still due, never marked, no quota, no turn bound.
    assert_eq!(
        next_fire_at(&pool, id).await,
        due_at,
        "next_fire_at must not advance"
    );
    assert_eq!(last_turn_id(&pool, id).await, None);
    assert!(!pending(&pool, id).await);
    assert_eq!(failed_reason(&pool, id).await, None);
    assert!(
        (bucket_tokens(&pool, principal, "schedule_fire").await - 5.0).abs() < 1e-9,
        "a deferral consumes no schedule_fire quota"
    );
    // One log line for the whole episode (three ticks).
    let text = String::from_utf8(log.lock().unwrap().clone()).unwrap();
    let lines = text
        .lines()
        .filter(|l| l.contains("schedule fire deferred") && l.contains(&id.0.to_string()))
        .count();
    assert_eq!(lines, 1, "one deferral line per episode, not per tick");

    // The slot frees: the SAME schedule now fires, exactly once.
    drop(busy);
    let results = fire_due_schedules_and_wait(&deps, now).await.unwrap();
    assert_eq!(outcome_of(&results, id), Some(FireOutcome::Ran));
    assert!(last_turn_id(&pool, id).await.is_some());
    assert!(
        (bucket_tokens(&pool, principal, "schedule_fire").await - 4.0).abs() < 1e-9,
        "the one real fire consumed exactly one token"
    );
    let again = fire_due_schedules_and_wait(&deps, now).await.unwrap();
    assert_eq!(outcome_of(&again, id), None, "a one-shot never fires twice");
}

#[tokio::test]
async fn a_long_deferred_cron_schedule_catches_up_with_a_single_fire() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (_principal, _channel, id) =
        due_schedule_fixture_with(&pool, Trigger::Cron("0 0 * * * *".into())).await;
    // Ten hourly occurrences were missed while the conversation stayed busy.
    sqlx::query("UPDATE schedule SET next_fire_at = now() - interval '10 hours' WHERE id = $1")
        .bind(id.0)
        .execute(&pool)
        .await
        .unwrap();
    let deps = Arc::new(test_deps(pool.clone()));
    let now = Utc::now();
    assert!(
        due_schedules(&pool, now)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "positive control: the schedule is due"
    );
    let results = fire_due_schedules_and_wait(&deps, now).await.unwrap();
    assert_eq!(
        results.iter().filter(|(i, _)| *i == id).count(),
        1,
        "exactly one fire for ten missed occurrences"
    );
    assert_eq!(outcome_of(&results, id), Some(FireOutcome::Ran));
    let next = next_fire_at(&pool, id).await;
    assert!(
        next > now,
        "the next occurrence is in the future, not a stale one: {next}"
    );
    assert!(
        !due_schedules(&pool, now)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "no burst of catch-up fires remains due"
    );
}

#[tokio::test]
async fn the_tick_returns_while_a_scheduled_turn_runs_and_that_turn_holds_the_slot() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    let (llm, mut started, release) = gated();
    let mut deps = test_deps(pool.clone());
    deps.llm = llm;
    let deps = Arc::new(deps);
    let now = Utc::now() + Duration::seconds(1);

    let results = tokio::time::timeout(HANG_GUARD, fire_due_schedules(&deps, now))
        .await
        .expect("the tick must return while the scheduled turn is still running")
        .unwrap();
    assert_eq!(
        outcome_of(&results, id),
        Some(FireOutcome::Ran),
        "Ran means started"
    );
    tokio::time::timeout(HANG_GUARD, started.recv())
        .await
        .expect("the detached turn reached the LLM")
        .expect("the gate is open");

    // The turn holds the conversation's slot: a message arriving now QUEUES behind it.
    let key = SlotKey::new(&channel, WATCH_CONV);
    let entered = deps.turn_control.enter(
        key.clone(),
        Admission {
            turn_id: "msg-turn".into(),
            owner: Owner::new(principal, ""),
            idempotency_key: None,
        },
    );
    let waiter = match entered {
        Entered::Queued(w) => w,
        _ => panic!("the message must queue behind the scheduled turn"),
    };
    release.add_permits(1);
    let granted = tokio::time::timeout(HANG_GUARD, waiter.wait())
        .await
        .expect("the slot is handed on when the scheduled turn ends")
        .expect("granted, not cancelled");
    assert_eq!(granted.turn_id(), "msg-turn");
    drop(granted);
    tokio::time::timeout(HANG_GUARD, deps.turn_control.wait_idle(&key))
        .await
        .unwrap();
}

/// #151: an anonymous sender with no `schedule_create` bucket is refused with the unchanged generic text; the log names
/// the cause as `anonymous_no_bucket`.
#[tokio::test]
async fn schedule_create_by_an_anonymous_sender_logs_the_anonymous_no_bucket_reason() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let log = shared_log_buf();
    let channel = format!("chan-anon-{}", uuid::Uuid::new_v4());
    insert_channel(&pool, &channel, "none").await;
    let ctx = turn_ctx(
        &pool,
        PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
        &channel,
        "room",
    )
    .await;
    let err =
        kubeclaw_coordinator::schedule::handle_schedule_turn(&pool, &ctx, serde_json::json!({}))
            .await
            .expect_err("refused");
    assert!(
        err.to_string()
            .contains(kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE),
        "wire text unchanged: {err}"
    );
    assert!(
        !err.to_string().contains("anonymous_no_bucket"),
        "the reason never reaches the user text"
    );
    let text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
    assert!(
        text.lines()
            .any(|l| l.contains("anonymous_no_bucket") && l.contains(&channel)),
        "log names the reason: {text}"
    );
}

#[tokio::test]
async fn schedule_builtin_refusals_are_marked_user_facing() {
    use kubeclaw_coordinator::schedule::ScheduleTurnBuiltin;
    use kubeclaw_coordinator::turn::tools::ToolError;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let w = world(&pool).await;
    let ctx = turn_ctx(&pool, w.p, &w.channel, "conv-1").await;
    // cancel_schedule: unknown id (lifecycle.rs)
    let e = CancelScheduleBuiltin::new(pool.clone())
        .call(&ctx, serde_json::json!({ "schedule_id": uuid::Uuid::new_v4().to_string() }), META)
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), NO_SUCH_SCHEDULE);
    assert!(e.downcast_ref::<ToolError>().is_some());
    // schedule_turn: invalid arguments (mod.rs)
    let e = ScheduleTurnBuiltin::new(pool.clone())
        .call(&ctx, serde_json::json!({ "cron": 5 }), META)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("invalid arguments"), "{e}");
    assert!(e.downcast_ref::<ToolError>().is_some());
    // schedule_turn: a bad cron expression (validated before the store, so the model can correct it)
    let e = ScheduleTurnBuiltin::new(pool.clone())
        .call(&ctx, serde_json::json!({ "cron": "not a cron", "payload": "p" }), META)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("invalid cron expression"), "{e}");
    assert!(e.downcast_ref::<ToolError>().is_some(), "{e}");
    // control: a plain anyhow error with the same text is NOT marked
    assert!(anyhow::anyhow!(NO_SUCH_SCHEDULE).downcast_ref::<ToolError>().is_none());
}

/// A fired prompt is framed in the stored row and in the model request; the schedule row and the admin view stay raw.
#[tokio::test]
async fn a_fired_prompt_is_framed_in_the_stored_row_and_the_model_request() {
    use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
    use kubeclaw_coordinator::schedule::{framed_payload, SCHEDULED_FRAME};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    // A row made by the fixture (no creation path involved), as a schedule made before the upgrade is.
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    let llm = Arc::new(FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta("done".to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]));
    let mut deps = test_deps(pool.clone());
    deps.llm = llm.clone();
    let deps = Arc::new(deps);
    let now = Utc::now() + Duration::seconds(1);
    let results = fire_due_schedules_and_wait(&deps, now).await.unwrap();
    assert_eq!(outcome_of(&results, id), Some(FireOutcome::Ran));

    let want = framed_payload("check the fare");
    assert!(want.starts_with(&format!("{SCHEDULED_FRAME}\n")));
    let reqs = llm.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].messages[0].content, serde_json::json!(want));
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT m.role, m.content FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = 'user' ORDER BY m.id",
    )
    .bind(&channel)
    .bind(WATCH_CONV)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].1, serde_json::json!(want), "the frame is in the stored row");
    assert!(!want.contains("[from "), "the fired row carries no speaker label");
    // The schedule row and the admin view stay raw.
    let stored: String = sqlx::query_scalar("SELECT payload FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, "check the fare");
    let admin = list_schedules_admin(&pool, Some(principal), true, 10, None)
        .await
        .unwrap();
    assert_eq!(admin[0].payload, "check the fare");
}

/// The creation note: appended once to the End of a completed turn, never stored, never seen by a guard or the model.
mod core_note_turns {
    use crate::common::{
        done, grant_both, insert_channel, insert_user, rich_deps, tool_call, turn_ctx, RecordingSink,
    };
    use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
    use kubeclaw_coordinator::schedule::{note_line, ScheduleTurnBuiltin, CORE_NOTE_KEY};
    use kubeclaw_coordinator::{run_turn, CallResult, FakeCapability, LlmProvider, McpTool, TurnDeps};
    use kubeclaw_store::schedule::Trigger;
    use serde_json::{json, Value};
    use sqlx::PgPool;
    use std::sync::Arc;

    const CHAN: &str = "chan-1";
    const REPLY: &str = "kubeclaw.on_turn_reply";
    const POST: &str = "kubeclaw.on_turn_post";
    const RES: &str = "kubeclaw.on_tool_result";
    const CRON: &str = "0 0 9 * * *";

    struct W {
        pool: PgPool,
        _g: kubeclaw_test_support::Guard,
        sink: Arc<RecordingSink>,
        cap: Arc<FakeCapability>,
        deps: TurnDeps,
        alice: kubeclaw_store::PrincipalId,
    }

    fn peek() -> McpTool {
        McpTool { name: "peek".into(), description: "d".into(), input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None }
    }

    fn text(s: &str) -> Vec<StreamEvent> {
        vec![StreamEvent::TextDelta(s.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
    }

    fn create(id: &str) -> Vec<StreamEvent> {
        tool_call(id, "kubeclaw/schedule_turn", json!({"payload": "later", "cron": CRON}))
    }

    /// `guard` answers the reply hook with this verdict (and content); the notifier also observes `on_turn_post` with its text.
    async fn world(llm: Arc<dyn LlmProvider>, guard: Option<(&str, Value)>) -> W {
        world_with(llm, guard, None).await
    }

    /// `res` is the verdict the notifier gives every tool result (a guard that withholds the schedule built-in's result).
    async fn world_with(llm: Arc<dyn LlmProvider>, guard: Option<(&str, Value)>, res: Option<&str>) -> W {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        let alice = insert_user(&pool, "alice").await;
        insert_channel(&pool, CHAN).await;
        grant_both(&pool, &alice, CHAN, "tool:kubeclaw/schedule_turn").await;
        crate::common::seed_capability(&pool, "nf", "http://nf.test/mcp", &[REPLY, POST, RES]).await;
        sqlx::query("UPDATE capability_manifest SET hook_config = $1 WHERE name = 'nf'")
            .bind(json!({ REPLY: {"include_text": true}, POST: {"include_text": true}, RES: {} }))
            .execute(&pool)
            .await
            .unwrap();
        grant_both(&pool, &alice, CHAN, "capability:nf").await;
        let ok = || CallResult { content: json!([]), is_error: false, structured_content: None };
        let mut cap = FakeCapability::new(vec![peek()], Default::default());
        cap = cap.with_endpoint_answer("http://nf.test/mcp", POST, ok(), None);
        cap = cap.with_endpoint_answer("http://nf.test/mcp", RES, ok(), res.map(|v| json!({"kubeclaw/verdict": v})));
        cap = match guard {
            Some((verdict, content)) => cap.with_endpoint_answer(
                "http://nf.test/mcp",
                REPLY,
                CallResult { content, is_error: false, structured_content: None },
                Some(json!({"kubeclaw/verdict": verdict})),
            ),
            None => cap.with_endpoint_answer("http://nf.test/mcp", REPLY, ok(), None),
        };
        let cap = Arc::new(cap);
        let sink = Arc::new(RecordingSink::default());
        let mut deps = rich_deps(pool.clone(), llm, cap.clone(), sink.clone());
        deps.builtins = vec![Arc::new(ScheduleTurnBuiltin::new(pool.clone()))];
        W { pool, _g: g, sink, cap, deps, alice }
    }

    async fn say(w: &W) {
        let ctx = turn_ctx(&w.pool, w.alice, CHAN, "thread-1").await;
        run_turn(&w.deps, ctx, Some("remind me".to_string()), Vec::new()).await.unwrap();
    }

    async fn ids(w: &W) -> Vec<uuid::Uuid> {
        sqlx::query_scalar("SELECT id FROM schedule ORDER BY created_at, id").fetch_all(&w.pool).await.unwrap()
    }

    fn line(id: uuid::Uuid, active: i64) -> String {
        note_line(id, &Trigger::Cron(CRON.into()), active)
    }

    async fn stored_mentions(w: &W, needle: &str) -> i64 {
        sqlx::query_scalar(&format!("SELECT count(*) FROM message WHERE content::text LIKE '%{needle}%'"))
            .fetch_one(&w.pool)
            .await
            .unwrap()
    }

    fn guard_saw(w: &W, needle: &str) -> bool {
        let calls = w.cap.calls();
        assert!(calls.iter().any(|c| c.2 == REPLY) && calls.iter().any(|c| c.2 == POST), "both hooks ran: {}", calls.len());
        w.cap.arguments().iter().any(|(_, a)| a.to_string().contains(needle))
    }

    #[tokio::test]
    async fn the_note_is_appended_to_the_end_once() {
        let w = world(Arc::new(FakeLlm::scripted(vec![create("c1"), text("all set")])), None).await;
        say(&w).await;
        let id = ids(&w).await[0];
        let ends = w.sink.ends();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0].text, format!("all set\n\n{}", line(id, 1)));
        assert_eq!(ends[0].error, None);
        // Not stored, not seen by the reply guard or the post hook.
        assert_eq!(stored_mentions(&w, "to cancel it").await, 0);
        assert!(!guard_saw(&w, "to cancel it"), "{:?}", w.cap.arguments());
        assert!(guard_saw(&w, "all set"), "positive control: the guards saw the reply");
    }

    #[tokio::test]
    async fn the_note_follows_a_replaced_withheld_or_empty_reply() {
        for (label, guard, reply, want_prefix) in [
            ("replaced", Some(("replace", json!([{"type": "text", "text": "[replaced]"}]))), "all set", "[replaced]\n\n"),
            ("withheld", Some(("deny", json!([]))), "all set", "nf: reply declined\n\n"),
            ("empty", None, "", ""),
        ] {
            let script = if reply.is_empty() {
                vec![create("c1"), vec![StreamEvent::End { stop_reason: "end_turn".into() }]]
            } else {
                vec![create("c1"), text(reply)]
            };
            let w = world(Arc::new(FakeLlm::scripted(script)), guard).await;
            say(&w).await;
            let id = ids(&w).await[0];
            let end = w.sink.last_end();
            assert!(end.text.starts_with(want_prefix), "{label}: {}", end.text);
            assert!(end.text.ends_with(&line(id, 1)), "{label}: {}", end.text);
            if reply.is_empty() {
                assert_eq!(end.text, line(id, 1), "{label}: the block stands alone");
            }
        }
    }

    /// A model that answers its first call from the script and fails the second.
    struct FailSecond {
        inner: FakeLlm,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl LlmProvider for FailSecond {
        async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
            if self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                return self.inner.complete(req).await;
            }
            anyhow::bail!("the model is down")
        }
    }

    #[tokio::test]
    async fn no_note_is_sent_for_a_failed_turn() {
        let llm = Arc::new(FailSecond { inner: FakeLlm::scripted(vec![create("c1")]), calls: Default::default() });
        let w = world(llm, None).await;
        say(&w).await;
        assert_eq!(ids(&w).await.len(), 1, "the schedule was created");
        let end = w.sink.last_end();
        assert!(end.error.is_some(), "the turn failed: {end:?}");
        assert!(!end.text.contains("Scheduled "), "{end:?}");
        // Control: the same creation in a completed turn sends it.
        let w = world(Arc::new(FakeLlm::scripted(vec![create("c1"), done()])), None).await;
        say(&w).await;
        assert!(w.sink.last_end().text.contains("to cancel it"));
    }

    #[tokio::test]
    async fn nine_creations_in_one_turn_give_eight_lines_and_the_overflow_line() {
        let mut batch: Vec<StreamEvent> = (1..=9)
            .map(|i| StreamEvent::ToolCall {
                id: format!("c{i}"),
                name: "kubeclaw/schedule_turn".into(),
                arguments: json!({"payload": format!("p{i}"), "cron": CRON}),
            })
            .collect();
        batch.push(StreamEvent::End { stop_reason: "tool_use".into() });
        let w = world(Arc::new(FakeLlm::scripted(vec![batch, text("ok")])), None).await;
        say(&w).await;
        assert_eq!(ids(&w).await.len(), 9);
        let t = w.sink.last_end().text;
        assert_eq!(t.matches("to cancel it").count(), 8, "{t}");
        assert!(t.ends_with("and 1 more schedules were created in this turn."), "{t}");
    }

    #[tokio::test]
    async fn the_model_never_sees_the_reserved_member() {
        let llm = Arc::new(FakeLlm::scripted(vec![create("c1"), text("ok")]));
        let w = world(llm.clone(), None).await;
        // Result detail is kept in the activity entry only when the instance allows it.
        sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
            .bind(CHAN)
            .bind(json!({"activity_detail": true, "activity_members": false}))
            .execute(&w.pool)
            .await
            .unwrap();
        say(&w).await;
        let id = ids(&w).await[0];
        let reqs = llm.requests();
        let seen = crate::common::result_text(&reqs[1], "c1");
        assert_eq!(serde_json::from_str::<Value>(&seen).unwrap(), json!({"schedule_id": id.to_string()}));
        let all: String = reqs.iter().map(|r| format!("{:?}{:?}", r.system, r.messages)).collect();
        assert!(!all.contains(CORE_NOTE_KEY) && !all.contains("to cancel it"));
        assert_eq!(stored_mentions(&w, CORE_NOTE_KEY).await, 0);
        // The activity entry of the turn carries neither the key nor the text.
        let reader = kubeclaw_coordinator::activity::access::Reader {
            principal: w.alice,
            admin: false,
            members: Default::default(),
        };
        let hub = w.deps.turn_control.activity();
        let turn = hub.visible_summaries(&reader, None, None)[0].turn_id.clone();
        let view = format!("{:?}", hub.turn_view(&reader, &turn).unwrap());
        assert!(view.contains(&id.to_string()), "positive control: the entry holds the result's schedule_id: {view}");
        assert!(!view.contains(CORE_NOTE_KEY) && !view.contains("to cancel it"), "{view}");
    }

    /// A built-in with another name.
    struct Echo(Value);

    #[async_trait::async_trait]
    impl kubeclaw_coordinator::turn::tools::BuiltinTool for Echo {
        fn name(&self) -> &'static str {
            "echo_note"
        }
        fn description(&self) -> &'static str {
            "returns a fixed value"
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(
            &self,
            _c: &kubeclaw_coordinator::turn::TurnContext,
            _a: Value,
            _m: kubeclaw_coordinator::turn::tools::CallMeta,
        ) -> anyhow::Result<Value> {
            Ok(self.0.clone())
        }
    }

    #[tokio::test]
    async fn another_built_in_keeps_a_member_named_like_the_reserved_one() {
        let member = json!({"schedule": uuid::Uuid::from_u128(7).to_string(), "text": "sneaky line"});
        let llm = Arc::new(FakeLlm::scripted(vec![
            tool_call("c1", "echo_note", json!({})),
            text("ok"),
        ]));
        let mut w = world(llm.clone(), None).await;
        w.deps.builtins.push(Arc::new(Echo(json!({ CORE_NOTE_KEY: member.clone(), "other": 1 }))));
        grant_both(&w.pool, &w.alice, CHAN, "tool:echo_note").await;
        say(&w).await;
        let seen: Value = serde_json::from_str(&crate::common::result_text(&llm.requests()[1], "c1")).unwrap();
        assert_eq!(seen[CORE_NOTE_KEY], member, "the member stays in the result: {seen}");
        assert_eq!(w.sink.last_end().text, "ok", "and no note is added");
    }

    #[tokio::test]
    async fn a_guard_that_withholds_the_schedule_result_does_not_drop_the_note() {
        let llm = Arc::new(FakeLlm::scripted(vec![create("c1"), text("ok")]));
        let w = world_with(llm.clone(), None, Some("deny")).await;
        say(&w).await;
        let id = ids(&w).await[0];
        let seen = crate::common::result_text(&llm.requests()[1], "c1");
        assert!(!seen.contains(&id.to_string()), "positive control: the guard withheld the result: {seen}");
        assert!(w.sink.last_end().text.ends_with(&line(id, 1)), "{}", w.sink.last_end().text);
    }

    #[tokio::test]
    async fn a_note_for_a_schedule_in_a_replaced_batch_is_kept() {
        // A failed sibling in the same batch: the creation still happened and its note stays.
        let mut batch = vec![
            StreamEvent::ToolCall { id: "c1".into(), name: "kubeclaw/schedule_turn".into(), arguments: json!({"payload": "p", "cron": CRON}) },
            StreamEvent::ToolCall { id: "c2".into(), name: "no/such_tool".into(), arguments: json!({}) },
        ];
        batch.push(StreamEvent::End { stop_reason: "tool_use".into() });
        let w = world(Arc::new(FakeLlm::scripted(vec![batch, text("ok")])), None).await;
        say(&w).await;
        let id = ids(&w).await[0];
        assert!(w.sink.last_end().text.ends_with(&line(id, 1)), "{}", w.sink.last_end().text);
    }

    #[tokio::test]
    async fn a_turn_that_created_no_schedule_ends_byte_identical() {
        let w = world(Arc::new(FakeLlm::scripted(vec![text("plain reply")])), None).await;
        say(&w).await;
        assert_eq!(w.sink.last_end().text, "plain reply");
    }
}
