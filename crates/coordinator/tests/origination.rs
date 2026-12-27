use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::schedule::handle_schedule_turn;
use kubeclaw_coordinator::turn::TurnContext;
use kubeclaw_store::conversation::load_or_create_conversation;
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

mod common;
use common::{
    due_schedule_fixture, due_schedule_fixture_with, grant_role, insert_channel, insert_user,
    schedule_resource, test_deps, WATCH_CONV,
};

/// A fresh, fully-migrated database of its own on the shared fixture server
/// (`kubeclaw-test-support`) -- this test's private namespace; concurrent
/// tests never see each other's tables or rows. Keep the guard alive for the
/// whole test.
async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Inserts a principal-scoped `quota_bucket` row for `kind`, with no
/// refill (`refill_per_second = 0.0`) so a test can drive it to exhaustion
/// deterministically -- no accrued credit ever masks the deny.
async fn insert_principal_bucket(pool: &PgPool, principal: Uuid, kind: &str, capacity: f64) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, $2, $3::float8::numeric, $3::float8::numeric, 0.0, now())",
    )
    .bind(principal)
    .bind(kind)
    .bind(capacity)
    .execute(pool)
    .await
    .expect("insert principal quota_bucket");
}

#[tokio::test]
async fn schedule_turn_pins_principal_conversation_and_channel_from_turn_context_not_arguments() {
    let (pool, _db) = test_pool().await;

    let real_principal = insert_user(&pool, "real-user").await;
    let attacker_principal = insert_user(&pool, "someone-else").await;
    insert_channel(&pool, "the-real-channel").await;
    let conversation = load_or_create_conversation(&pool, "the-real-channel", "the-real-conv")
        .await
        .expect("load_or_create_conversation");

    let ctx = TurnContext {
        started_via: None,

        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal: real_principal,
        channel_instance: "the-real-channel".to_string(),
        conversation_ref: "the-real-conv".to_string(),
        turn_id: TurnId("turn-1".to_string()),
    };

    // The model's tool-call arguments try to smuggle a different principal,
    // conversation and channel through the very fields the tool schema
    // exposes as free-form JSON. `at` is set to "now" so the resulting
    // schedule is immediately due, which lets this test inspect it via
    // `due_schedules` without depending on any cron-parsing behaviour.
    let now = chrono::Utc::now();
    let injected_args = serde_json::json!({
        "payload": "check the fare",
        "at": now.to_rfc3339(),
        "principal": attacker_principal.0.to_string(),
        "conversation_ref": "an-attacker-controlled-conversation",
        "channel_instance": "an-attacker-controlled-channel",
    });

    let result = handle_schedule_turn(&pool, &ctx, injected_args)
        .await
        .expect("handle_schedule_turn must succeed despite the extra fields");
    let schedule_id = result["schedule_id"]
        .as_str()
        .expect("result must carry a schedule_id");

    let due = kubeclaw_store::schedule::due_schedules(&pool, now + chrono::Duration::seconds(1))
        .await
        .expect("due_schedules");
    let row = due
        .iter()
        .find(|r| r.id.0.to_string() == schedule_id)
        .expect("the created schedule must be due");

    // This is the assertion the whole feature exists for: the row carries
    // the TURN's identity, never the arguments'.
    assert_eq!(
        row.principal, real_principal,
        "principal must be pinned from TurnContext, never taken from tool arguments"
    );
    assert_ne!(row.principal, attacker_principal);
    assert_eq!(row.channel_instance, "the-real-channel");
    assert_eq!(row.conversation_ref, "the-real-conv");
    assert_eq!(row.payload, "check the fare");
}

/// Review fix 1: quota must gate schedule CREATION, not just firing.
/// Positive control first (a call that succeeds while the bucket still has
/// tokens), so this cannot pass against an implementation that denies
/// everything -- only against one that denies once, and only once, quota is
/// exhausted.
#[tokio::test]
async fn schedule_create_is_denied_once_quota_is_exhausted_with_a_positive_control() {
    let (pool, _db) = test_pool().await;
    let principal = insert_user(&pool, "quota-create-user").await;
    insert_channel(&pool, "quota-create-channel").await;
    let conversation = load_or_create_conversation(&pool, "quota-create-channel", "quota-conv")
        .await
        .expect("load_or_create_conversation");
    // Capacity 1, zero refill: exactly one schedule_create call is allowed,
    // ever, for this principal.
    insert_principal_bucket(&pool, principal.0, "schedule_create", 1.0).await;

    let ctx = TurnContext {
        started_via: None,

        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal,
        channel_instance: "quota-create-channel".to_string(),
        conversation_ref: "quota-conv".to_string(),
        turn_id: TurnId("turn-quota-create".to_string()),
    };
    let now = chrono::Utc::now();
    let args = |payload: &str| serde_json::json!({ "payload": payload, "at": now.to_rfc3339() });

    // Positive control: the bucket starts full, so the first call succeeds.
    handle_schedule_turn(&pool, &ctx, args("first"))
        .await
        .expect("first schedule_turn call must succeed while quota remains");

    // The bucket is now empty and never refills: the second call must be
    // denied, as an error the model sees, and must not create a row.
    let err = handle_schedule_turn(&pool, &ctx, args("second"))
        .await
        .expect_err("second schedule_turn call must be denied once quota is exhausted");
    assert!(
        err.to_string().contains("quota exceeded"),
        "error must name quota, not fail for an unrelated reason: {err}"
    );

    let schedule_count: i64 = sqlx::query_scalar("SELECT count(*) FROM schedule")
        .fetch_one(&pool)
        .await
        .expect("count schedule rows");
    assert_eq!(
        schedule_count, 1,
        "the denied call must not have created a second schedule row"
    );
}

use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream};
use kubeclaw_coordinator::schedule::{
    fire_due_schedules, fire_due_schedules_and_wait, FireOutcome,
};
use kubeclaw_coordinator::turn::{OutboundSink, TurnDeps};
use kubeclaw_coordinator::LlmProvider;
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::schedule::create_schedule;
use std::collections::HashMap;
use std::sync::Arc;

async fn schedule_failed_reason(
    pool: &PgPool,
    id: kubeclaw_store::schedule::ScheduleId,
) -> Option<String> {
    sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .expect("schedule row must exist")
}

async fn deny_audit_row_exists(pool: &PgPool, principal: PrincipalId, resource: &str) -> bool {
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = $2 AND verdict = 'deny'",
    )
    .bind(principal.0)
    .bind(resource)
    .fetch_one(pool)
    .await
    .expect("query authz_audit");
    count > 0
}

async fn fire_now(
    deps: &Arc<TurnDeps>,
    schedule_id: kubeclaw_store::schedule::ScheduleId,
) -> FireOutcome {
    fire_at(
        deps,
        schedule_id,
        chrono::Utc::now() + chrono::Duration::seconds(1),
    )
    .await
}

/// `fire_now` with the poll's notion of "now" chosen by the caller.
///
/// Needed by the two tests that fire the same cron schedule twice.
/// `fire_one` advances `next_fire_at` to the first occurrence strictly
/// AFTER the instant it was polled at, so firing twice against two clock
/// readings taken microseconds apart finds nothing due the second time --
/// the schedule is correctly armed for the next second, which simply has
/// not arrived. Passing explicit, well-separated instants tests the
/// `pending_delivery` behaviour those tests are actually about without
/// making them sleep in real time.
async fn fire_at(
    deps: &Arc<TurnDeps>,
    schedule_id: kubeclaw_store::schedule::ScheduleId,
    when: chrono::DateTime<chrono::Utc>,
) -> FireOutcome {
    let results = fire_due_schedules_and_wait(deps, when)
        .await
        .expect("fire_due_schedules");
    results
        .into_iter()
        .find(|(id, _)| *id == schedule_id)
        .map(|(_, outcome)| outcome)
        .expect("the fixture schedule must be due")
}

#[tokio::test]
async fn a_due_schedule_with_no_pending_delivery_runs() {
    // The positive control for `suppressed_while_a_prior_result_is_pending`
    // below: without this test, a scheduler that suppressed EVERY firing
    // (not just ones with a pending result) would still pass that test.
    let (pool, _db) = test_pool().await;
    let (_principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert_eq!(outcome, FireOutcome::Ran);
}

#[tokio::test]
async fn suppressed_while_a_prior_result_is_pending() {
    let (pool, _db) = test_pool().await;
    let (principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    kubeclaw_store::schedule::set_pending_delivery(&pool, schedule_id, true)
        .await
        .expect("set_pending_delivery");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert_eq!(outcome, FireOutcome::Suppressed);

    // Suppression is not a deny: no audit row, and the schedule is not
    // marked failed. It is an expected, routine outcome (M2a spec §6.3).
    let resource = schedule_resource(schedule_id);
    assert!(!deny_audit_row_exists(&pool, principal, &resource).await);
    assert_eq!(schedule_failed_reason(&pool, schedule_id).await, None);
}

/// Reads `pending_delivery` straight from the row -- the fixtures above only
/// ever assert on `FireOutcome`, never on this column directly, which is
/// exactly how the wedge bug (Task 10) reached a live cluster undetected.
async fn pending_delivery(pool: &PgPool, id: kubeclaw_store::schedule::ScheduleId) -> bool {
    sqlx::query_scalar("SELECT pending_delivery FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .expect("schedule row must exist")
}

fn test_features() -> kubeclaw_proto::channel::Features {
    kubeclaw_proto::channel::Features {
        streaming: true,
        attachments: false,
        threads: false,
        reactions: false,
        max_message_bytes: 65_536,
        ..Default::default()
    }
}

/// Regression test for the Task 10 defect: `set_pending_delivery(.., true)`
/// was called at exactly one production site (just above, in `fire_one`)
/// and `set_pending_delivery(.., false)` was called nowhere in production
/// code -- so a schedule fired once and every poll after that logged
/// "suppressed" forever, permanently. `suppressed_while_a_prior_result_is_
/// pending` above only ever exercises the suppression half by setting the
/// flag manually; it would still pass against the broken build, which is
/// exactly why the bug reached a live cluster undetected. This test
/// exercises the other half: a schedule that actually fires, whose result
/// is actually delivered to a live channel connection (the real
/// `ConnectionRegistry`/`RegistryOutboundSink` production stack, not a
/// fake that always claims success), and then fires again.
#[tokio::test]
async fn a_delivered_result_clears_pending_delivery_and_the_schedule_fires_again() {
    let (pool, _db) = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    let sink: Arc<dyn OutboundSink> =
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));

    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;
    let deps = Arc::new(deps);

    let now = chrono::Utc::now();
    let first = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(first, FireOutcome::Ran);
    assert!(
        !pending_delivery(&pool, schedule_id).await,
        "a result actually delivered to a live connection must clear pending_delivery, \
         not leave the schedule wedged"
    );
    // The live connection really did receive the OutboundEnd -- not just a
    // fake claiming it did.
    let mut saw_end = false;
    while let Ok(msg) = rx.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(_)) =
            msg.unwrap().payload
        {
            saw_end = true;
        }
    }
    assert!(
        saw_end,
        "the fixture's own channel connection must have received an OutboundEnd"
    );

    // The wedge bug's signature: this second call would return `Suppressed`
    // forever on the broken build, because nothing ever cleared the flag
    // the first fire set.
    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Ran,
        "once the prior result was genuinely delivered, the schedule must be able to fire again"
    );
}

/// The other half of "suppress, never supersede": a result that is only
/// `Buffered` (channel genuinely disconnected) must leave `pending_delivery`
/// set, so a disconnected channel cannot accrue unbounded LLM/Job cost from
/// a schedule that keeps firing into the void.
#[tokio::test]
async fn a_buffered_not_delivered_result_leaves_pending_delivery_set() {
    let (pool, _db) = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    // A channel that was connected once, then went down -- `route_end` now
    // answers `Buffered`, never `Delivered`, exactly the "genuinely
    // disconnected" case this test exists to protect.
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let token = registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    registry.disconnect(&channel, &token);
    drop(rx);
    let sink: Arc<dyn OutboundSink> =
        Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));
    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;
    let deps = Arc::new(deps);

    let now = chrono::Utc::now();
    let outcome = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(outcome, FireOutcome::Ran);
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "an undelivered (never-connected) result must leave pending_delivery set"
    );

    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Suppressed,
        "a schedule whose only result was never delivered must stay suppressed"
    );
}

/// Fix A (final review round): a schedule's buffered result that is later
/// genuinely *redelivered* on reconnect must clear `pending_delivery` too
/// -- not just the immediate-delivery path
/// `a_delivered_result_clears_pending_delivery_and_the_schedule_fires_again`
/// above already covers. Before this fix, `ConnectionRegistry::attach`'s
/// redelivery of a buffered `OutboundEnd` was purely in-memory and never
/// reached this column: a schedule that fired once while its channel was
/// disconnected stayed `pending_delivery = true` forever, even after the
/// user genuinely received the message on reconnect -- every later
/// occurrence silently `Suppressed`, with `failed_reason` still NULL so
/// the row looked healthy and due.
#[tokio::test]
async fn a_redelivered_result_clears_pending_delivery_and_the_schedule_fires_again() {
    let (pool, _db) = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        // Every second: a recurring trigger, so a second occurrence exists
        // to fire at all. See `due_schedule_fixture_with`.
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());

    // Wire the exact hook `kubeclaw-coordinator`'s `run_server` wires in
    // production (Fix A): clear `pending_delivery` for whichever
    // schedule's `last_turn_id` names the redelivered turn.
    let hook_pool = pool.clone();
    registry.set_on_redelivered(Arc::new(move |turn_id: &str| {
        let pool = hook_pool.clone();
        let turn_id = turn_id.to_string();
        tokio::spawn(async move {
            kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&pool, &turn_id)
                .await
                .expect("clear_pending_delivery_by_last_turn_id");
        });
    }));

    // Attach once, then disconnect -- the channel is genuinely down when
    // the schedule fires below, so `route_end` (inside `fire_one`) answers
    // `Buffered`, never `Delivered`.
    let (tx, rx) = tokio::sync::mpsc::channel(16);
    let token = registry.attach(
        channel.clone(),
        test_features(),
        tx,
        "test-hash".to_string(),
    );
    registry.disconnect(&channel, &token);
    drop(rx);

    let sink: Arc<dyn OutboundSink> = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;
    let deps = Arc::new(deps);

    let now = chrono::Utc::now();
    let first = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(first, FireOutcome::Ran);
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "an undelivered (disconnected) result must leave pending_delivery set"
    );

    // Reconnect: a fresh sender for the same instance_id. `attach`'s drain
    // loop redelivers the buffered OutboundEnd and, per Fix A, fires the
    // hook registered above.
    let (tx2, mut rx2) = tokio::sync::mpsc::channel(16);
    registry.attach(
        channel.clone(),
        test_features(),
        tx2,
        "test-hash".to_string(),
    );

    // Positive control: the reconnected channel really did receive the
    // buffered OutboundEnd -- not just a fake claiming it did.
    let mut saw_end = false;
    while let Ok(msg) = rx2.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(_)) =
            msg.unwrap().payload
        {
            saw_end = true;
        }
    }
    assert!(
        saw_end,
        "the reconnected channel must actually receive the buffered OutboundEnd"
    );

    // The hook runs on a spawned task, not inline inside `attach` (a
    // synchronous, lock-holding call) -- give it a bounded number of
    // chances to run before concluding it never cleared the flag.
    let mut cleared = false;
    for _ in 0..50 {
        if !pending_delivery(&pool, schedule_id).await {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        cleared,
        "a result genuinely redelivered on reconnect must clear pending_delivery, \
         not leave the schedule wedged forever (Fix A)"
    );

    // Fix A's whole point: the schedule can fire again now that its prior
    // result has genuinely reached the channel, via redelivery rather than
    // immediate delivery.
    let second = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(30)).await;
    assert_eq!(
        second,
        FireOutcome::Ran,
        "once the buffered result was genuinely redelivered, the schedule must be able to fire again"
    );
}

/// #155: a scheduled result is durable for an `acks` instance. The schedule's conversation exists when the End is produced,
/// so the End is stored even though no adapter is attached; `pending_delivery` stays set (stored is not delivered), and
/// when an `acks` session attaches the stored End is redelivered and the redelivery hook clears the flag.
#[tokio::test]
async fn a_scheduled_result_for_an_acks_instance_is_stored_then_redelivered_and_clears_pending_delivery(
) {
    let (pool, _db) = test_pool().await;
    let (_principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;

    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    kubeclaw_coordinator::channel::outbox::wire(&registry, pool.clone());
    registry.set_instance_acks(&channel, true);
    let hook_pool = pool.clone();
    registry.set_on_redelivered(Arc::new(move |turn_id: &str| {
        let pool = hook_pool.clone();
        let turn_id = turn_id.to_string();
        tokio::spawn(async move {
            kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&pool, &turn_id)
                .await
                .expect("clear_pending_delivery_by_last_turn_id");
        });
    }));
    let sink = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(
        registry.clone(),
    ));
    sink.set_pool(pool.clone());
    let mut deps = test_deps(pool.clone());
    deps.outbound = sink;
    let deps = Arc::new(deps);

    let now = chrono::Utc::now();
    let first = fire_at(&deps, schedule_id, now + chrono::Duration::seconds(5)).await;
    assert_eq!(first, FireOutcome::Ran);
    let rows = kubeclaw_store::channel_outbound::pending_for_instance(&pool, &channel, 10)
        .await
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "the scheduled End was stored: its conversation existed"
    );
    assert_eq!(rows[0].conversation_ref, WATCH_CONV);
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "stored is not delivered: the schedule stays suppressed"
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let features = kubeclaw_proto::channel::Features {
        acks: true,
        ..test_features()
    };
    registry.attach(channel.clone(), features, tx, "h".to_string());
    let mut cleared = false;
    for _ in 0..100 {
        if !pending_delivery(&pool, schedule_id).await {
            cleared = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(cleared, "a redelivered stored End clears pending_delivery");
    let mut ends = 0;
    while let Ok(msg) = rx.try_recv() {
        if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::OutboundEnd(e)) =
            msg.unwrap().payload
        {
            assert_eq!(e.turn_id, rows[0].turn_id);
            ends += 1;
        }
    }
    assert_eq!(ends, 1, "delivered exactly once");
}

#[tokio::test]
async fn deny_case_revoked_grant() {
    let (pool, _db) = test_pool().await;
    let principal = insert_user(&pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(&pool, &channel).await;
    load_or_create_conversation(&pool, &channel, "watch-conv")
        .await
        .expect("load_or_create_conversation");
    let schedule_id = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv",
        "check the fare",
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
    .expect("create_schedule");
    // Deliberately no grant at all for this principal: this is the "grant
    // was revoked" case (indistinguishable, from `authorize()`'s point of
    // view, from a grant that was never given -- both are "no matching
    // role_permission row today", which is exactly the point: fire-time
    // authorization checks CURRENT state, not a snapshot from creation time).
    let resource = schedule_resource(schedule_id);
    grant_role(&pool, "channel_instance", &channel, "invoke", &resource).await;
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_narrowed_channel_ceiling() {
    let (pool, _db) = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Narrow the channel's ceiling out from under the already-granted
    // principal: delete the channel_instance's role_binding rows without
    // touching the principal's own grant.
    sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'channel_instance' AND subject_id = $1",
    )
    .bind(&channel)
    .execute(&pool)
    .await
    .expect("narrow the ceiling");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deactivated_principal() {
    let (pool, _db) = test_pool().await;
    let (principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(principal.0)
        .execute(&pool)
        .await
        .expect("deactivate principal");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_pending_principal() {
    let (pool, _db) = test_pool().await;
    let (principal, _channel, schedule_id) = due_schedule_fixture(&pool).await;
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(principal.0)
        .execute(&pool)
        .await
        .expect("make the principal pending");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deleted_channel_instance() {
    let (pool, _db) = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Delete the channel_instance row itself, leaving its role_binding
    // ceiling rows in place. This is deliberate: role_binding.subject_id has
    // no foreign key to channel_instance (crates/store/migrations/0002_rbac.sql),
    // so the stale grant would make `authorize()` alone say Allow. This test
    // exists specifically to catch a regression where the explicit
    // channel-existence check in `fire_one` is removed as "redundant" with
    // `authorize()` -- it is not redundant, and this is the proof.
    //
    // A plain `DELETE FROM channel_instance` is enough to reach this state:
    // `schedule.channel_instance_id` used to be `REFERENCES
    // channel_instance(id) ON DELETE CASCADE` (0006_schedule.sql), which
    // would have cascade-deleted this very schedule row -- silently, with
    // no audit row, before `fire_one` ever ran, and before this test's own
    // `fire_now` call. 0008_schedule_channel_fk_no_cascade.sql drops that FK
    // entirely (mirroring role_binding.subject_id's own no-FK precedent), so
    // the schedule row now survives its channel instance and this test
    // exercises the real production deletion path, not a
    // session_replication_role-manufactured stand-in for it.
    sqlx::query("DELETE FROM channel_instance WHERE id = $1")
        .bind(&channel)
        .execute(&pool)
        .await
        .expect("delete channel_instance");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());
}

#[tokio::test]
async fn deny_case_deleted_conversation_never_silently_recreated() {
    let (pool, _db) = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture(&pool).await;
    // Delete the conversation the schedule points at. If `fire_one` used
    // `load_or_create_conversation` instead of `load_conversation`, this
    // would silently succeed with a brand-new, history-free conversation --
    // exactly the "premise lost" failure M2a spec §6.2 calls out. Deleting
    // by (channel_instance, conversation_ref) rather than guessing an id
    // column keeps this test independent of the conversation table's
    // primary-key shape.
    sqlx::query(
        "DELETE FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&channel)
    .bind("watch-conv")
    .execute(&pool)
    .await
    .expect("delete conversation");
    let deps = Arc::new(test_deps(pool.clone()));

    let outcome = fire_now(&deps, schedule_id).await;
    assert!(matches!(outcome, FireOutcome::Denied(_)));
    let resource = schedule_resource(schedule_id);
    assert!(deny_audit_row_exists(&pool, principal, &resource).await);
    assert!(schedule_failed_reason(&pool, schedule_id).await.is_some());

    // The positive control for "never silently recreated": no new
    // conversation exists for this (channel_instance, conversation_ref)
    // pair after the denied fire attempt.
    let recreated: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&channel)
    .bind("watch-conv")
    .fetch_optional(&pool)
    .await
    .expect("query conversation");
    assert!(
        recreated.is_none(),
        "a denied fire must never recreate the conversation it was denied for"
    );
}

/// Review fix 1: quota must gate schedule FIRING too. Two due schedules for
/// the same principal, distinct `next_fire_at` so `due_schedules`' `ORDER
/// BY next_fire_at ASC` makes processing order deterministic, and a
/// principal bucket with capacity 1: the first firing is the positive
/// control (it must run while a token remains), the second must be denied
/// -- audited and marked failed, per §6.2's "never a silent drop", exactly
/// like the other deny cases -- not silently dropped and not silently
/// suppressed (suppression is `pending_delivery`-only, which this schedule
/// never sets).
#[tokio::test]
async fn schedule_fire_is_denied_once_quota_is_exhausted_with_a_positive_control() {
    let (pool, _db) = test_pool().await;
    let principal = insert_user(&pool, &format!("user-{}", Uuid::new_v4())).await;
    let channel = format!("channel-{}", Uuid::new_v4());
    insert_channel(&pool, &channel).await;
    load_or_create_conversation(&pool, &channel, "watch-conv-1")
        .await
        .expect("load_or_create_conversation 1");
    load_or_create_conversation(&pool, &channel, "watch-conv-2")
        .await
        .expect("load_or_create_conversation 2");

    let now = chrono::Utc::now();
    let schedule_1 = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv-1",
        "first",
        kubeclaw_store::schedule::Trigger::OneShot(now),
    )
    .await
    .expect("create_schedule 1");
    let schedule_2 = create_schedule(
        &pool,
        principal,
        &channel,
        "watch-conv-2",
        "second",
        kubeclaw_store::schedule::Trigger::OneShot(now + chrono::Duration::milliseconds(1)),
    )
    .await
    .expect("create_schedule 2");

    for id in [schedule_1, schedule_2] {
        let resource = schedule_resource(id);
        grant_role(&pool, "user", &principal.0.to_string(), "invoke", &resource).await;
        grant_role(&pool, "channel_instance", &channel, "invoke", &resource).await;
    }

    // Capacity 1, zero refill: exactly one schedule_fire call is allowed.
    insert_principal_bucket(&pool, principal.0, "schedule_fire", 1.0).await;
    let deps = Arc::new(test_deps(pool.clone()));

    let results = fire_due_schedules_and_wait(&deps, now + chrono::Duration::seconds(1))
        .await
        .expect("fire_due_schedules");
    let outcome_1 = results
        .iter()
        .find(|(id, _)| *id == schedule_1)
        .map(|(_, outcome)| outcome.clone())
        .expect("schedule_1 must be due");
    let outcome_2 = results
        .iter()
        .find(|(id, _)| *id == schedule_2)
        .map(|(_, outcome)| outcome.clone())
        .expect("schedule_2 must be due");

    assert_eq!(
        outcome_1,
        FireOutcome::Ran,
        "positive control: the first firing must run while the bucket still has a token"
    );
    assert!(
        matches!(outcome_2, FireOutcome::Denied(_)),
        "the second firing must be denied once schedule_fire quota is exhausted, got {outcome_2:?}"
    );

    let resource_2 = schedule_resource(schedule_2);
    assert!(
        deny_audit_row_exists(&pool, principal, &resource_2).await,
        "a quota-denied firing must write an audit row like every other deny case"
    );
    assert!(
        schedule_failed_reason(&pool, schedule_2).await.is_some(),
        "a quota-denied firing must mark the schedule failed, never a silent drop"
    );
}

/// Task 10 fix 1 (regression): `fire_due_schedules` used to propagate
/// `fire_one`'s `Err` with `?`, aborting the whole poll. `due_schedules`
/// orders by `next_fire_at ASC`, so a schedule that fails BEFORE
/// `advance_next_fire_at` has run for it stays first in the queue on every
/// subsequent poll too -- with the old `?`, every schedule ordered after it
/// would never get an attempt, forever (the exact "scheduler wedged
/// permanently" bug this task already fixed once by a different route).
///
/// The bad row is a `cron` schedule inserted directly via `sqlx::query`,
/// bypassing `create_schedule`'s validation (which would reject this cron
/// expression outright) -- the only way to get an invalid `cron_expr` into
/// the table at all. It reaches `authorize()` (granted, same as the good
/// schedule) and only then fails, inside `advance_next_fire_at`'s
/// `next_cron_occurrence` call.
#[tokio::test]
async fn one_bad_schedule_does_not_abort_the_rest_of_the_batch() {
    let (pool, _db) = test_pool().await;

    let poll_now = chrono::Utc::now();
    let bad_next_fire_at = poll_now - chrono::Duration::seconds(60);
    let good_next_fire_at = poll_now - chrono::Duration::seconds(30);

    let (principal, channel, good_id) = due_schedule_fixture_with(
        &pool,
        kubeclaw_store::schedule::Trigger::OneShot(good_next_fire_at),
    )
    .await;

    let bad_row_id: Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO schedule
            (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at)
        VALUES ($1, $2, 'watch-conv', 'bad payload', 'cron', $3, NULL, $4)
        RETURNING id
        "#,
    )
    .bind(principal.0)
    .bind(&channel)
    .bind("not a valid cron expression")
    .bind(bad_next_fire_at)
    .fetch_one(&pool)
    .await
    .expect("insert an invalid-cron schedule row directly, bypassing create_schedule");
    let bad_id = kubeclaw_store::schedule::ScheduleId(bad_row_id);

    let bad_resource = schedule_resource(bad_id);
    grant_role(
        &pool,
        "user",
        &principal.0.to_string(),
        "invoke",
        &bad_resource,
    )
    .await;
    grant_role(&pool, "channel_instance", &channel, "invoke", &bad_resource).await;

    // Make the ordering assumption explicit and verify it holds, rather
    // than trusting the chosen timestamps blindly: if the bad row sorted
    // SECOND, this test would pass even against the unfixed `?`-based
    // code, because the good row's outcome would already have been pushed
    // to `results` before the bad row's error ever aborted the loop.
    let due = kubeclaw_store::schedule::due_schedules(&pool, poll_now)
        .await
        .expect("due_schedules");
    assert_eq!(
        due.iter().map(|r| r.id).collect::<Vec<_>>(),
        vec![bad_id, good_id],
        "the bad schedule must sort before the good one for this test to prove anything"
    );

    let deps = Arc::new(test_deps(pool.clone()));
    let results = fire_due_schedules_and_wait(&deps, poll_now)
        .await
        .expect("fire_due_schedules must not abort the whole batch over one bad row");

    assert!(
        results.iter().all(|(id, _)| *id != bad_id),
        "the bad schedule produced no outcome (Task 10 decision: no new FireOutcome variant, \
         just absent from the Vec), but got {results:?}"
    );
    assert_eq!(
        results
            .iter()
            .find(|(id, _)| *id == good_id)
            .map(|(_, outcome)| outcome.clone()),
        Some(FireOutcome::Ran),
        "the good schedule, ordered strictly after the bad one, must still have run: {results:?}"
    );
}

/// Review fix 3: `kubeclaw/schedule_turn` must be reachable through the
/// same `BuiltinTool` seam (`TurnDeps.builtins`) every other coordinator
/// built-in uses, not just callable as a free function nothing wires up.
/// Positive-and-negative pair on the SAME builtins list and SAME policy
/// state, differing only in which principal is asked about, so this cannot
/// pass against an implementation that always shows (or always hides) the
/// tool regardless of authorization.
#[tokio::test]
async fn schedule_turn_builtin_is_visible_only_to_an_authorized_principal() {
    let (pool, _db) = test_pool().await;
    let authorized = insert_user(&pool, "authorized").await;
    let unauthorized = insert_user(&pool, "unauthorized").await;
    insert_channel(&pool, "builtin-channel").await;
    let conversation = load_or_create_conversation(&pool, "builtin-channel", "builtin-conv")
        .await
        .expect("load_or_create_conversation");

    let resource = format!(
        "tool:{}",
        kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL
    );
    grant_role(
        &pool,
        "user",
        &authorized.0.to_string(),
        "invoke",
        &resource,
    )
    .await;
    // The channel's own ceiling must also permit it -- effective access is
    // grants ∩ ceiling, never the user grant alone (architecture §7 step 6).
    grant_role(
        &pool,
        "channel_instance",
        "builtin-channel",
        "invoke",
        &resource,
    )
    .await;

    let policy = SqlPolicyEngine::new(pool.clone());
    let builtins: Vec<Arc<dyn kubeclaw_coordinator::turn::tools::BuiltinTool>> = vec![Arc::new(
        kubeclaw_coordinator::schedule::ScheduleTurnBuiltin::new(pool.clone()),
    )];

    let authorized_ctx = TurnContext {
        started_via: None,

        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal: authorized,
        channel_instance: "builtin-channel".to_string(),
        conversation_ref: "builtin-conv".to_string(),
        turn_id: TurnId("turn-authorized".to_string()),
    };
    let no_capabilities = kubeclaw_coordinator::FakeCapability::new(vec![], HashMap::new());
    let visible = kubeclaw_coordinator::turn::tools::visible_tool_list(
        &pool,
        &policy,
        &authorized_ctx,
        &builtins,
        &no_capabilities,
        None,
        std::time::Duration::from_secs(60),
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .expect("visible_tool_list for authorized principal");
    assert!(
        visible
            .iter()
            .any(|t| t.name == kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL),
        "schedule_turn must be visible to an authorized principal"
    );

    let unauthorized_ctx = TurnContext {
        started_via: None,

        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal: unauthorized,
        channel_instance: "builtin-channel".to_string(),
        conversation_ref: "builtin-conv".to_string(),
        turn_id: TurnId("turn-unauthorized".to_string()),
    };
    let visible = kubeclaw_coordinator::turn::tools::visible_tool_list(
        &pool,
        &policy,
        &unauthorized_ctx,
        &builtins,
        &no_capabilities,
        None,
        std::time::Duration::from_secs(60),
        &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    )
    .await
    .expect("visible_tool_list for unauthorized principal");
    assert!(
        !visible
            .iter()
            .any(|t| t.name == kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL),
        "schedule_turn must be invisible to an unauthorized (never-granted) principal"
    );
}

/// An `LlmProvider` that panics instead of answering. Same shape as
/// `channel_service.rs`'s `PanickingLlm` -- the only way to drive a real
/// panic through `fire_one` -> `run_turn` without an actual bug in
/// `run_turn`'s own call graph -- duplicated rather than imported because
/// each file under `tests/` compiles as its own crate and this repo has no
/// shared `tests/support` module for the two to import a common type from.
struct PanickingLlm;

#[async_trait::async_trait]
impl LlmProvider for PanickingLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        panic!("PanickingLlm: injected panic for run_scheduler's panic-recovery regression test");
    }
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout. Used only by the
/// regression test below, so it can assert on the exact "PANIC in
/// scheduler tick" line rather than on timing alone -- the loop merely not
/// having reached a second tick yet would look identical to a real
/// recovery if all this test checked was `!handle.is_finished()`.
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Task 10 fix-round-2 regression test for the highest-consequence of the
/// three Task 10 panic-recovery sites: `run_scheduler`'s `catch_unwind`
/// wrapping each poll tick. Before that fix, a panic mid-tick would unwind
/// straight through the `tokio::spawn`ed task with no `JoinHandle` kept by
/// `run_server`, silently ending scheduling for the rest of the process's
/// life while the gRPC port stayed up reporting healthy -- every schedule
/// in the deployment dead with nothing saying so.
///
/// `run_scheduler` moved from the `kubeclaw-coordinator` binary into this
/// library crate (see its doc comment in `src/schedule/mod.rs`) precisely
/// so this test, living in `tests/` and therefore only able to see the
/// library crate's public API, could call it directly -- a `src/bin/`
/// binary's private functions are otherwise unreachable from here.
///
/// Reuses `due_schedule_fixture` and `test_deps` from the rest of this
/// file, swapping in `PanickingLlm` for `llm` -- the same fixtures every
/// other `fire_one`/`fire_due_schedules` test in this file already uses.
#[tokio::test]
async fn a_panicking_scheduled_turn_is_contained_logged_and_releases_its_slot() {
    let log_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(CapturingWriter(log_buf.clone()))
        .with_ansi(false)
        .finish();
    let _tracing_guard = tracing::subscriber::set_default(subscriber);

    let (pool, _db) = test_pool().await;
    let (_principal, channel, _schedule_id) = due_schedule_fixture(&pool).await;
    let mut deps = test_deps(pool.clone());
    deps.llm = Arc::new(PanickingLlm);
    let deps = Arc::new(deps);

    kubeclaw_coordinator::schedule::scheduler_tick(&deps).await; // returns: the turn is detached
                                                                 // The detached turn panics on its own task: wait for its slot to be released (an event, not a sleep).
    let key = kubeclaw_coordinator::turn::control::SlotKey::new(&channel, WATCH_CONV);
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        deps.turn_control.wait_idle(&key),
    )
    .await
    .expect("the panicking turn's slot was released");
    let log = String::from_utf8(log_buf.lock().unwrap().clone()).expect("utf8 log output");
    assert!(
        log.contains("PANIC in a scheduled turn"),
        "the contained panic must be logged as the operational emergency it is; got: {log}"
    );
    // Positive control: the scheduler is still usable after the panic (the next tick runs normally).
    kubeclaw_coordinator::schedule::scheduler_tick(&deps).await;
}

/// A sink whose `bind_turn` panics: `prepare_fire` calls it AFTER taking the slot and BEFORE
/// spawning the turn, so the panic happens inside the scheduler tick itself.
struct PanicOnBind;

#[async_trait::async_trait]
impl OutboundSink for PanicOnBind {
    fn bind_turn(&self, _turn_id: &str, _instance_id: &str) {
        panic!("PanicOnBind: injected panic inside prepare_fire");
    }
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(
        &self,
        _t: &str,
        _text: &str,
        _e: Option<String>,
        _r: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        Ok(kubeclaw_coordinator::RouteOutcome::UnknownInstance)
    }
}

#[tokio::test]
async fn a_panic_while_preparing_a_fire_is_caught_by_the_tick_and_releases_the_slot() {
    let log_buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::fmt()
        .with_writer(CapturingWriter(log_buf.clone()))
        .with_ansi(false)
        .finish();
    let _tracing_guard = tracing::subscriber::set_default(subscriber);

    let (pool, _db) = test_pool().await;
    let (_principal, _channel, _schedule_id) = due_schedule_fixture(&pool).await;
    let mut deps = test_deps(pool.clone());
    deps.outbound = Arc::new(PanicOnBind);
    let deps = Arc::new(deps);

    // One tick: the panic inside `prepare_fire` must NOT propagate out of `scheduler_tick`.
    kubeclaw_coordinator::schedule::scheduler_tick(&deps).await;
    let log = String::from_utf8(log_buf.lock().unwrap().clone()).expect("utf8 log output");
    assert!(log.contains("PANIC in scheduler tick"), "got: {log}");
    assert!(
        deps.turn_control.snapshot().is_empty(),
        "the slot taken before the panic was released by the unwind"
    );
    // Positive control: the tick function is still callable afterwards (no poisoned state).
    kubeclaw_coordinator::schedule::scheduler_tick(&deps).await;
}

// ---------- G5a final fix F: cancelling a schedule-fired turn ----------

/// Fires the fixture's cron schedule (detached) behind a gated LLM, then cancels the running
/// scheduled turn as `by`, and checks the whole aftermath: refused for a stranger, cancelled for
/// the owner or an admin with the coded End delivered, the slot freed and, the finding behind
/// this test, `pending_delivery` cleared (a delivered cancelled End clears it exactly like any
/// other delivered End) so the schedule fires again.
async fn cancel_a_scheduled_turn(admin: bool) {
    use kubeclaw_coordinator::turn::control::{
        CancelReport, Canceller, Owner, SlotKey, TurnCancel,
    };
    use kubeclaw_proto::channel::coordinator_msg::Payload;

    let (pool, _db) = test_pool().await;
    let (principal, channel, schedule_id) = due_schedule_fixture_with(
        &pool,
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;
    let stranger = insert_user(&pool, "stranger").await;
    let registry = Arc::new(kubeclaw_coordinator::ConnectionRegistry::new());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach(channel.clone(), test_features(), tx, "h".to_string());
    let (llm, mut started, _release) = common::gated();
    let mut deps = test_deps(pool.clone());
    deps.llm = llm;
    deps.outbound = Arc::new(kubeclaw_coordinator::RegistryOutboundSink::new(registry));
    let deps = Arc::new(deps);
    let key = SlotKey::new(&channel, WATCH_CONV);

    let now = chrono::Utc::now();
    let outcomes = fire_due_schedules(&deps, now + chrono::Duration::seconds(5))
        .await
        .unwrap();
    assert_eq!(outcomes, vec![(schedule_id, FireOutcome::Ran)]);
    assert_eq!(
        started.recv().await,
        Some(1),
        "the scheduled turn reached the LLM"
    );
    assert!(
        pending_delivery(&pool, schedule_id).await,
        "positive control: the fire set pending_delivery"
    );
    let turn_id = deps.turn_control.snapshot().remove(0).turn_id;

    // A stranger (another principal) cannot cancel the schedule's turn.
    assert_eq!(
        deps.turn_control.cancel_for_owner(
            &key,
            &Owner::new(stranger, ""),
            Canceller::Principal(stranger)
        ),
        CancelReport::default()
    );
    assert!(deps.turn_control.snapshot().iter().all(|t| !t.cancelling));

    // The schedule's own principal (the owner) or an admin can.
    if admin {
        assert_eq!(
            deps.turn_control
                .cancel_turn(&turn_id, Canceller::Admin(stranger)),
            TurnCancel::Running
        );
    } else {
        assert_eq!(
            deps.turn_control.cancel_for_owner(
                &key,
                &Owner::new(principal, ""),
                Canceller::Principal(principal)
            ),
            CancelReport {
                running: true,
                queued: 0
            }
        );
    }
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        deps.turn_control.wait_idle(&key),
    )
    .await
    .expect("the cancelled scheduled turn released its slot");

    let mut end = None;
    while let Ok(msg) = rx.try_recv() {
        if let Some(Payload::OutboundEnd(e)) = msg.unwrap().payload {
            end = Some(e);
        }
    }
    let end = end.expect("the cancelled scheduled turn's End was delivered");
    assert_eq!(end.turn_id, turn_id);
    assert_eq!(
        end.error.expect("coded").code,
        kubeclaw_coordinator::turn::TURN_CANCELLED_CODE
    );
    assert!(
        !pending_delivery(&pool, schedule_id).await,
        "a cancelled scheduled turn must not leave pending_delivery set forever"
    );
    // The schedule is not suppressed: it fires again.
    let again = fire_due_schedules(&deps, now + chrono::Duration::seconds(30))
        .await
        .unwrap();
    assert_eq!(again, vec![(schedule_id, FireOutcome::Ran)]);
    assert_eq!(started.recv().await, Some(2));
    let second = deps.turn_control.snapshot().remove(0).turn_id;
    deps.turn_control
        .cancel_turn(&second, Canceller::Admin(stranger));
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        deps.turn_control.wait_idle(&key),
    )
    .await
    .expect("idle");
}

#[tokio::test]
async fn the_owner_cancelling_a_scheduled_turn_ends_it_and_the_schedule_fires_again() {
    cancel_a_scheduled_turn(false).await;
}

#[tokio::test]
async fn an_admin_cancelling_a_scheduled_turn_ends_it_and_the_schedule_fires_again() {
    cancel_a_scheduled_turn(true).await;
}

/// The 33rd active schedule of one principal is refused with the fixed model-facing text, spends the creation token, and
/// writes nothing.
#[tokio::test]
async fn the_cap_error_is_model_facing_and_spends_the_token() {
    let (pool, _db) = test_pool().await;
    let principal = insert_user(&pool, "cap-user").await;
    insert_channel(&pool, "cap-channel").await;
    let conversation = load_or_create_conversation(&pool, "cap-channel", "cap-conv")
        .await
        .expect("load_or_create_conversation");
    insert_principal_bucket(&pool, principal.0, "schedule_create", 5.0).await;
    for _ in 0..31 {
        kubeclaw_store::schedule::create_schedule(
            &pool,
            principal,
            "cap-channel",
            "cap-conv",
            "filler",
            kubeclaw_store::schedule::Trigger::Cron("0 0 * * * *".to_string()),
        )
        .await
        .expect("uncapped filler");
    }
    let ctx = TurnContext {
        started_via: None,
        kind: kubeclaw_coordinator::turn::TurnKind::Inbound,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal,
        channel_instance: "cap-channel".to_string(),
        conversation_ref: "cap-conv".to_string(),
        turn_id: TurnId("turn-cap".to_string()),
    };
    let args = serde_json::json!({ "payload": "p", "cron": "0 0 * * * *" });
    // Control: the 32nd is created.
    handle_schedule_turn(&pool, &ctx, args.clone())
        .await
        .expect("the 32nd schedule is created");
    let tokens = |pool: &PgPool| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'schedule_create'")
                .bind(principal.0)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let before = tokens(&pool).await;
    let err = handle_schedule_turn(&pool, &ctx, args)
        .await
        .expect_err("the 33rd is refused");
    assert_eq!(
        err.to_string(),
        kubeclaw_coordinator::schedule::SCHEDULE_CAP_REACHED
    );
    assert!(err.to_string().contains("32"));
    assert!(
        err.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>()
            .is_some(),
        "the refusal is a user-facing tool error"
    );
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM schedule")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 32);
    assert!(
        tokens(&pool).await < before,
        "the refused call spent its creation token"
    );
}

/// A context of `kind` in `conversation`, optionally started by a capability.
fn kind_ctx(
    kind: kubeclaw_coordinator::turn::TurnKind,
    started_via: Option<&str>,
    principal: PrincipalId,
    conversation: kubeclaw_coordinator::ids::ConversationId,
) -> TurnContext {
    TurnContext {
        started_via: started_via.map(Into::into),
        kind,
        native_identity: None,
        native_message_id: None,
        origin: Default::default(),
        conversation,
        principal,
        channel_instance: "offer-channel".to_string(),
        conversation_ref: "offer-conv".to_string(),
        turn_id: TurnId("turn-offer".to_string()),
    }
}

/// `schedule_turn` is offered only in a turn a person started; `list_schedules` and `cancel_schedule` keep their offer rules.
#[tokio::test]
async fn schedule_turn_is_offered_only_in_a_person_turn() {
    use kubeclaw_coordinator::schedule::lifecycle::{
        CancelScheduleBuiltin, ListSchedulesBuiltin, CANCEL_SCHEDULE_TOOL, LIST_SCHEDULES_TOOL,
    };
    use kubeclaw_coordinator::schedule::SCHEDULE_TURN_TOOL;
    use kubeclaw_coordinator::turn::TurnKind;
    let (pool, _db) = test_pool().await;
    let user = insert_user(&pool, "offer-user").await;
    insert_channel(&pool, "offer-channel").await;
    let conversation = load_or_create_conversation(&pool, "offer-channel", "offer-conv")
        .await
        .expect("load_or_create_conversation");
    for tool in [
        SCHEDULE_TURN_TOOL,
        LIST_SCHEDULES_TOOL,
        CANCEL_SCHEDULE_TOOL,
    ] {
        let resource = format!("tool:{tool}");
        grant_role(&pool, "user", &user.0.to_string(), "invoke", &resource).await;
        grant_role(
            &pool,
            "channel_instance",
            "offer-channel",
            "invoke",
            &resource,
        )
        .await;
    }
    let policy = SqlPolicyEngine::new(pool.clone());
    let builtins: Vec<Arc<dyn kubeclaw_coordinator::turn::tools::BuiltinTool>> = vec![
        Arc::new(kubeclaw_coordinator::schedule::ScheduleTurnBuiltin::new(
            pool.clone(),
        )),
        Arc::new(ListSchedulesBuiltin::new(pool.clone())),
        Arc::new(CancelScheduleBuiltin::new(pool.clone())),
    ];
    let none = kubeclaw_coordinator::FakeCapability::new(vec![], HashMap::new());
    let names = |ctx: TurnContext| {
        let (pool, policy, builtins, none) = (pool.clone(), &policy, &builtins, &none);
        async move {
            kubeclaw_coordinator::turn::tools::visible_tool_list(
                &pool,
                policy,
                &ctx,
                builtins,
                none,
                None,
                std::time::Duration::from_secs(60),
                &kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
            )
            .await
            .expect("visible_tool_list")
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
        }
    };
    let ctx = |kind, via| kind_ctx(kind, via, user, conversation);
    let person = names(ctx(TurnKind::Inbound, None)).await;
    assert!(person.iter().any(|n| n == SCHEDULE_TURN_TOOL), "{person:?}");
    for (label, listed) in [
        ("scheduled", names(ctx(TurnKind::Scheduled, None)).await),
        ("task result", names(ctx(TurnKind::TaskResult, None)).await),
        (
            "capability-started",
            names(ctx(TurnKind::Inbound, Some("capability:echo"))).await,
        ),
    ] {
        assert!(
            !listed.iter().any(|n| n == SCHEDULE_TURN_TOOL),
            "{label}: schedule_turn must not be offered: {listed:?}"
        );
        for keep in [LIST_SCHEDULES_TOOL, CANCEL_SCHEDULE_TOOL] {
            assert!(
                listed.iter().any(|n| n == keep),
                "{label}: {keep} keeps its offer rule: {listed:?}"
            );
        }
    }
}

/// A call in a turn no person started gets the fixed refusal, before the quota, and creates nothing.
#[tokio::test]
async fn a_call_in_a_scheduled_turn_gets_the_fixed_refusal_and_creates_nothing() {
    use kubeclaw_coordinator::turn::TurnKind;
    let (pool, _db) = test_pool().await;
    let user = insert_user(&pool, "refuse-user").await;
    insert_channel(&pool, "offer-channel").await;
    let conversation = load_or_create_conversation(&pool, "offer-channel", "offer-conv")
        .await
        .expect("load_or_create_conversation");
    insert_principal_bucket(&pool, user.0, "schedule_create", 5.0).await;
    let args = serde_json::json!({ "payload": "p", "cron": "0 0 * * * *" });
    let tokens = |pool: PgPool| async move {
        sqlx::query_scalar::<_, f64>(
            "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'schedule_create'",
        )
        .bind(user.0)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let count = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM schedule WHERE principal = $1")
            .bind(user.0)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = tokens(pool.clone()).await;
    for (kind, via) in [
        (TurnKind::Scheduled, None),
        (TurnKind::TaskResult, None),
        (TurnKind::Inbound, Some("capability:echo")),
    ] {
        let ctx = kind_ctx(kind, via, user, conversation);
        let err = handle_schedule_turn(&pool, &ctx, args.clone())
            .await
            .expect_err("refused");
        assert_eq!(
            err.to_string(),
            kubeclaw_coordinator::schedule::SCHEDULE_NOT_AVAILABLE
        );
        assert!(err
            .downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>()
            .is_some());
    }
    assert_eq!(count(pool.clone()).await, 0, "nothing was created");
    assert_eq!(
        tokens(pool.clone()).await,
        before,
        "the refusal is before the quota"
    );
    // Control: the same call in a person's turn creates a row.
    let ctx = kind_ctx(TurnKind::Inbound, None, user, conversation);
    handle_schedule_turn(&pool, &ctx, args)
        .await
        .expect("a person's turn creates the schedule");
    assert_eq!(count(pool.clone()).await, 1);
}
