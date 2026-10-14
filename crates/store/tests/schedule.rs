use chrono::{SubsecRound, TimeZone, Utc};
use kubeclaw_store::schedule::{
    admin_cancel_schedule, advance_next_fire_at, cancel_owned_schedule, create_schedule,
    due_schedules, grant_schedule_invoke, list_conversation_schedules, list_schedules_admin,
    mark_schedule_failed, set_pending_delivery, CancelOutcome, ScheduleId, ScheduleStatus,
    ScheduleWrite, Trigger,
};
use kubeclaw_store::seed_admin;
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_schedule, insert_user};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(5)).await
}

async fn seed_channel_instance(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test@sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd',
                   'brokered', 'none')
           ON CONFLICT DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("seed channel_manifest");

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(instance_id)
    .execute(pool)
    .await
    .expect("seed channel_instance");
}

#[tokio::test]
async fn one_shot_schedule_round_trips_pinned_context_and_becomes_due() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    // Truncated to microseconds: Postgres TIMESTAMPTZ has microsecond
    // precision, so a nanosecond-precision `Utc::now()` would never compare
    // equal to what comes back from `due_schedules` after the round trip.
    let at = (Utc::now() - chrono::Duration::seconds(1)).trunc_subsecs(6); // already due
    let id = create_schedule(
        &pool,
        principal,
        "chan-1",
        "C-1",
        "check the fare",
        Trigger::OneShot(at),
    )
    .await
    .expect("create one-shot schedule");

    let due = due_schedules(&pool, Utc::now())
        .await
        .expect("query due schedules");
    let row = due
        .iter()
        .find(|r| r.id == id)
        .expect("the schedule must be due");
    assert_eq!(
        row.principal, principal,
        "principal must be exactly what was pinned at creation"
    );
    assert_eq!(row.channel_instance, "chan-1");
    assert_eq!(row.conversation_ref, "C-1");
    assert_eq!(row.payload, "check the fare");
    assert_eq!(row.trigger, Trigger::OneShot(at));
    assert!(!row.pending_delivery);
    assert!(row.failed_reason.is_none());
}

/// `payload` is model-supplied (`create_schedule`'s own doc comment) and
/// binds to a TEXT column -- PostgreSQL rejects a raw NUL byte (U+0000) in
/// TEXT outright at INSERT time, which used to mean the whole scheduled
/// turn silently failed to be created. See `kubeclaw_store::text`'s
/// `scrub_nul_str`.
#[tokio::test]
async fn create_schedule_scrubs_a_nul_byte_in_the_payload_to_the_replacement_character() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-nul").await;
    let principal = seed_admin(&pool, "admin-nul", "correct horse battery staple")
        .await
        .unwrap();
    let at = (Utc::now() - chrono::Duration::seconds(1)).trunc_subsecs(6);

    let id = create_schedule(
        &pool,
        principal,
        "chan-nul",
        "C-1",
        "bad\u{0}payload",
        Trigger::OneShot(at),
    )
    .await
    .expect("a NUL byte must be scrubbed, not fail the insert");

    let due = due_schedules(&pool, Utc::now())
        .await
        .expect("query due schedules");
    let row = due.iter().find(|r| r.id == id).expect("must be due");
    assert_eq!(row.payload, "bad\u{FFFD}payload");
}

/// Control for the test above: a payload with no NUL byte round-trips
/// byte-identical -- the scrub must not touch ordinary text.
#[tokio::test]
async fn create_schedule_with_no_nul_byte_round_trips_the_payload_unchanged() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-nul-control").await;
    let principal = seed_admin(&pool, "admin-nul-control", "correct horse battery staple")
        .await
        .unwrap();
    let at = (Utc::now() - chrono::Duration::seconds(1)).trunc_subsecs(6);

    let id = create_schedule(
        &pool,
        principal,
        "chan-nul-control",
        "C-1",
        "ordinary payload",
        Trigger::OneShot(at),
    )
    .await
    .unwrap();

    let due = due_schedules(&pool, Utc::now())
        .await
        .expect("query due schedules");
    let row = due.iter().find(|r| r.id == id).expect("must be due");
    assert_eq!(row.payload, "ordinary payload");
}

#[tokio::test]
async fn a_cron_schedule_computes_a_future_next_fire_at() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    let before = Utc::now();
    let id = create_schedule(
        &pool,
        principal,
        "chan-1",
        "C-1",
        "hourly check",
        Trigger::Cron("0 0 * * * *".to_string()),
    )
    .await
    .expect("create cron schedule");

    // An hourly cron's next occurrence is always in the future relative to
    // creation time, so it must not show up as due yet.
    let due_now = due_schedules(&pool, before).await.unwrap();
    assert!(
        !due_now.iter().any(|r| r.id == id),
        "a freshly created hourly cron must not be immediately due"
    );
}

#[tokio::test]
async fn a_far_future_one_shot_schedule_is_not_due_yet() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    let far_future = Utc.with_ymd_and_hms(2099, 1, 1, 0, 0, 0).unwrap();
    create_schedule(
        &pool,
        principal,
        "chan-1",
        "C-1",
        "p",
        Trigger::OneShot(far_future),
    )
    .await
    .unwrap();

    let due = due_schedules(&pool, Utc::now()).await.unwrap();
    assert!(
        due.is_empty(),
        "a schedule due in 2099 must not be reported due now"
    );
}

#[tokio::test]
async fn mark_schedule_failed_permanently_removes_it_from_due_schedules() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();
    let at = Utc::now() - chrono::Duration::seconds(1);
    let id = create_schedule(&pool, principal, "chan-1", "C-1", "p", Trigger::OneShot(at))
        .await
        .unwrap();
    set_pending_delivery(&pool, id, true).await.unwrap();

    assert_eq!(
        mark_schedule_failed(&pool, id, "conversation was deleted")
            .await
            .expect("mark failed"),
        ScheduleWrite::Applied
    );

    let due = due_schedules(&pool, Utc::now()).await.unwrap();
    assert!(
        !due.iter().any(|r| r.id == id),
        "a failed schedule must never be reported due again"
    );

    // Positive control: failed_reason and the pending_delivery reset are
    // both visible via raw SQL, proving mark_schedule_failed actually wrote
    // them rather than due_schedules' filter merely hiding a stale row.
    let (reason, pending): (Option<String>, bool) =
        sqlx::query_as("SELECT failed_reason, pending_delivery FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("conversation was deleted"));
    assert!(!pending, "a failed schedule has nothing left to deliver");
}

#[tokio::test]
async fn set_pending_delivery_round_trips_the_at_most_one_undelivered_flag() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();
    let at = Utc::now() - chrono::Duration::seconds(1);
    let id = create_schedule(&pool, principal, "chan-1", "C-1", "p", Trigger::OneShot(at))
        .await
        .unwrap();

    set_pending_delivery(&pool, id, true).await.unwrap();
    let due = due_schedules(&pool, Utc::now()).await.unwrap();
    assert!(due.iter().find(|r| r.id == id).unwrap().pending_delivery);

    set_pending_delivery(&pool, id, false).await.unwrap();
    let due = due_schedules(&pool, Utc::now()).await.unwrap();
    assert!(!due.iter().find(|r| r.id == id).unwrap().pending_delivery);
}

/// Regression test for Task 10's second defect: `next_fire_at` was never
/// advanced anywhere in the codebase, so a fired schedule stayed "due"
/// forever and `due_schedules` kept returning it on every single poll.
#[tokio::test]
async fn advance_next_fire_at_moves_a_cron_schedule_to_its_next_occurrence() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    let trigger = Trigger::Cron("0 0 * * * *".to_string()); // hourly, on the hour
    let id = create_schedule(&pool, principal, "chan-1", "C-1", "p", trigger.clone())
        .await
        .unwrap();

    // Force it due right now, exactly as `fire_one` would find it mid-hour.
    sqlx::query("UPDATE schedule SET next_fire_at = $2 WHERE id = $1")
        .bind(id.0)
        .bind(Utc::now() - chrono::Duration::seconds(1))
        .execute(&pool)
        .await
        .unwrap();
    let now = Utc::now();
    assert!(
        due_schedules(&pool, now)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "the fixture must be due before advancing"
    );

    assert_eq!(
        kubeclaw_store::schedule::advance_next_fire_at(&pool, id, &trigger, now)
            .await
            .expect("advance_next_fire_at"),
        ScheduleWrite::Applied
    );

    // An hourly cron's next occurrence after `now` is always in the future,
    // so the schedule must no longer be due at `now` -- the exact property
    // that was missing before this task: nothing ever moved it forward.
    assert!(
        !due_schedules(&pool, now)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "advancing to the cron's next occurrence must take it out of due_schedules"
    );
}

#[tokio::test]
async fn advance_next_fire_at_retires_a_one_shot_schedule_permanently() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    let trigger = Trigger::OneShot(Utc::now() - chrono::Duration::seconds(1));
    let id = create_schedule(&pool, principal, "chan-1", "C-1", "p", trigger.clone())
        .await
        .unwrap();
    let now = Utc::now();
    assert!(
        due_schedules(&pool, now)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "the fixture must be due before advancing"
    );

    assert_eq!(
        kubeclaw_store::schedule::advance_next_fire_at(&pool, id, &trigger, now)
            .await
            .expect("advance_next_fire_at"),
        ScheduleWrite::Applied
    );

    // Decades in the future, not just "later than now" -- proves this is a
    // genuine, permanent retirement (`next_fire_at` = Postgres `infinity`),
    // not merely a next-occurrence value that happens to be far off.
    let far_future = now + chrono::Duration::days(365 * 50);
    assert!(
        !due_schedules(&pool, far_future)
            .await
            .unwrap()
            .iter()
            .any(|r| r.id == id),
        "a retired one-shot schedule must never become due again"
    );

    // Retirement is success, not failure: `mark_schedule_failed` is a
    // distinct, deny-only path that this function must never touch.
    let failed_reason: Option<String> =
        sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        failed_reason, None,
        "retiring a one-shot must not touch failed_reason -- that column means a fire-time deny"
    );
}

#[tokio::test]
async fn schedule_trigger_kind_must_match_its_populated_columns() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let principal = seed_admin(&pool, "admin", "correct horse battery staple")
        .await
        .unwrap();

    let bad_cron = sqlx::query(
        r#"INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at)
           VALUES ($1, 'chan-1', 'C-1', 'p', 'cron', NULL, NULL, now())"#,
    )
    .bind(principal.0)
    .execute(&pool)
    .await;
    assert!(
        bad_cron.is_err(),
        "trigger_kind='cron' with no cron_expr must violate the CHECK constraint"
    );

    let bad_one_shot = sqlx::query(
        r#"INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at)
           VALUES ($1, 'chan-1', 'C-1', 'p', 'one_shot', '0 0 * * * *', NULL, now())"#,
    )
    .bind(principal.0)
    .execute(&pool)
    .await;
    assert!(
        bad_one_shot.is_err(),
        "trigger_kind='one_shot' must carry run_at, not cron_expr, per the CHECK constraint"
    );
}

/// Fix round 1 (TOCTOU) regression test. `delete_channel_instance`
/// (`kubeclaw_store::registry`) refuses to delete while a `schedule` row
/// references the instance, checked via `EXISTS` under the
/// `channel_instance:<id>` advisory lock -- but `schedule.channel_instance_id`
/// carries no FK (migration 0008 dropped it), so before this fix
/// `create_schedule` took no lock at all, and a schedule could be inserted
/// in the window between that EXISTS check and the delete's commit.
///
/// A fully deterministic interleaving against a real concurrent
/// `delete_channel_instance` is hard to force from outside the two
/// connections involved, so this test observes the mechanism directly
/// instead: holding the SAME advisory lock open on one connection (without
/// committing) must block a concurrent `create_schedule` call (which runs
/// on a second, independent pool connection) until the lock is released.
///
/// fu-3 (review follow-up): rewritten deterministic, mirroring
/// `crates/store/tests/rbac_bindings.rs`'s
/// `delete_binding_blocks_on_the_role_admin_lock_then_the_lockout_invariant_holds`
/// -- the previous version only asserted `!handle.is_finished()` after a
/// bare 300ms sleep ("still blocked after 300ms" is timing, not proof), so
/// a slow-but-lock-free `create_schedule` could pass by coincidence on a
/// loaded box. This version instead polls `pg_locks` (bounded 5s, never a
/// bare sleep) for a NOT-granted advisory-lock row -- direct proof the
/// spawned call is blocked waiting on an advisory lock, not merely slow for
/// some unrelated reason. Mutation that must make the BLOCKED assertion
/// fail: remove the `pg_advisory_xact_lock`/transaction from
/// `create_schedule` -- the spawned task then never requests any advisory
/// lock at all, so `pg_locks` never shows a not-granted row and the poll
/// runs out its deadline with `blocked` still `false`.
#[tokio::test]
async fn create_schedule_blocks_while_the_channel_instances_advisory_lock_is_held() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-lock").await;
    let principal = seed_admin(&pool, "lock-admin", "correct horse battery staple")
        .await
        .unwrap();

    // Hold the exact same advisory lock create_schedule/delete_channel_instance
    // take (same key derivation), on its own connection, without committing.
    let mut lock_tx = pool.begin().await.expect("begin lock-holding tx");
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind("channel_instance:chan-lock")
        .execute(&mut *lock_tx)
        .await
        .expect("acquire advisory lock");

    let pool2 = pool.clone();
    let handle = tokio::spawn(async move {
        create_schedule(
            &pool2,
            principal,
            "chan-lock",
            "C-lock",
            "payload",
            Trigger::OneShot(Utc::now() + chrono::Duration::seconds(60)),
        )
        .await
    });

    // Poll pg_locks for a NOT-granted advisory-lock row -- direct proof the
    // spawned create_schedule is blocked waiting on an advisory lock, not
    // just slow. Bounded deadline, never a bare sleep.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut blocked = false;
    while std::time::Instant::now() < deadline {
        let waiting: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        if waiting {
            blocked = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(
        blocked,
        "create_schedule must be observed blocked in pg_locks waiting on the channel_instance \
         advisory lock while it is held elsewhere -- if it never shows up, it never took the \
         lock at all"
    );

    // Release the lock; create_schedule must now proceed and succeed.
    lock_tx.commit().await.expect("release advisory lock");
    tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("create_schedule must complete shortly after the lock is released")
        .expect("task join")
        .expect("create_schedule must succeed once the lock is free");
}

async fn role_count(pool: &PgPool, id: ScheduleId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM role WHERE name LIKE $1")
        .bind(format!("schedule-invoke-{}-%", id.0))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// role_permission rows for the schedule's own resource -- proves the role
/// delete cascaded rather than leaving orphaned grants.
async fn permission_count(pool: &PgPool, id: ScheduleId) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM role_permission WHERE resource = $1")
        .bind(format!("schedule:{}", id.0))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn set_created_at(pool: &PgPool, id: ScheduleId, minutes_ago: i64) {
    sqlx::query(
        "UPDATE schedule SET created_at = now() - make_interval(mins => $2::int) WHERE id = $1",
    )
    .bind(id.0)
    .bind(minutes_ago as i32)
    .execute(pool)
    .await
    .unwrap();
}

fn due_trigger() -> Trigger {
    Trigger::OneShot((Utc::now() - chrono::Duration::seconds(5)).trunc_subsecs(6))
}

async fn user(pool: &PgPool, name: &str) -> PrincipalId {
    PrincipalId(insert_user(pool, name, None, "active").await)
}

#[tokio::test]
async fn cancel_revokes_both_roles_and_removes_the_schedule_from_due() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let id = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;

    // Positive controls: before the cancel the roles exist and it is due.
    assert_eq!(role_count(&pool, id).await, 2);
    assert_eq!(permission_count(&pool, id).await, 2);
    assert!(due_schedules(&pool, Utc::now())
        .await
        .unwrap()
        .iter()
        .any(|r| r.id == id));

    let out = cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
        .await
        .unwrap();
    assert_eq!(out, CancelOutcome::Cancelled);

    assert_eq!(
        role_count(&pool, id).await,
        0,
        "both schedule-invoke roles are revoked"
    );
    assert_eq!(
        permission_count(&pool, id).await,
        0,
        "and their permissions cascade"
    );
    assert!(!due_schedules(&pool, Utc::now())
        .await
        .unwrap()
        .iter()
        .any(|r| r.id == id));
    let by: String = sqlx::query_scalar("SELECT cancelled_by FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(by, format!("tool:{}", alice.0));
}

#[tokio::test]
async fn cancel_requires_the_full_ownership_tuple() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let id = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;

    // Each attempt differs from the owner's tuple in exactly one field.
    for (who, chan, conv) in [
        (bob, "chan-a", "conv-1"),   // other principal
        (alice, "chan-b", "conv-1"), // other channel instance
        (alice, "chan-a", "conv-2"), // other conversation (cross-conversation)
        (alice, "", "conv-1"),       // empty is an equality predicate, not a wildcard
        (alice, "chan-a", ""),
    ] {
        let out = cancel_owned_schedule(&pool, who, chan, conv, id)
            .await
            .unwrap();
        assert_eq!(
            out,
            CancelOutcome::NotFound,
            "({}, {chan:?}, {conv:?})",
            who.0
        );
    }
    let cancelled: bool =
        sqlx::query_scalar("SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(!cancelled, "no foreign attempt may cancel it");
    assert_eq!(role_count(&pool, id).await, 2, "nor revoke its roles");

    // Positive control: the exact owner tuple cancels it.
    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );
}

#[tokio::test]
async fn an_unknown_id_and_a_not_owned_id_are_the_same_outcome() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let owned_by_alice =
        insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;

    let not_owned = cancel_owned_schedule(&pool, bob, "chan-a", "conv-1", owned_by_alice)
        .await
        .unwrap();
    let unknown = cancel_owned_schedule(
        &pool,
        bob,
        "chan-a",
        "conv-1",
        ScheduleId(uuid::Uuid::new_v4()),
    )
    .await
    .unwrap();
    assert_eq!(not_owned, unknown);
    assert_eq!(unknown, CancelOutcome::NotFound);
}

#[tokio::test]
async fn cancelling_twice_is_idempotent_and_role_revocation_is_delete_if_exists() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let id = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;

    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );
    let first: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT cancelled_at FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();

    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
            .await
            .unwrap(),
        CancelOutcome::AlreadyCancelled
    );
    let second: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT cancelled_at FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(first, second, "a repeat cancel must not move cancelled_at");

    // Simulate a half-applied earlier cancel: roles reappear; a repeat cancel
    // converges by deleting them (and does not error on the missing ones).
    grant_schedule_invoke(&pool, id, alice, "chan-a")
        .await
        .unwrap();
    assert_eq!(role_count(&pool, id).await, 2);
    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
            .await
            .unwrap(),
        CancelOutcome::AlreadyCancelled
    );
    assert_eq!(role_count(&pool, id).await, 0);
    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
            .await
            .unwrap(),
        CancelOutcome::AlreadyCancelled
    );
}

#[tokio::test]
async fn the_conversation_list_is_scoped_newest_first_and_carries_status() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let a = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "oldest", due_trigger()).await;
    let b = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "middle", due_trigger()).await;
    let c = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-1",
        "newest",
        Trigger::Cron("0 0 * * * *".into()),
    )
    .await;
    let sibling = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-2",
        "other conversation",
        due_trigger(),
    )
    .await;
    set_created_at(&pool, a, 30).await;
    set_created_at(&pool, b, 20).await;
    set_created_at(&pool, c, 10).await;

    // Make b failed, a cancelled, retire a one-shot's next_fire_at.
    assert_eq!(
        mark_schedule_failed(&pool, b, "grant revoked")
            .await
            .unwrap(),
        ScheduleWrite::Applied
    );
    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", a)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );

    let rows = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 50)
        .await
        .unwrap();
    let ids: Vec<ScheduleId> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, vec![c, b, a], "newest first");
    assert!(
        !ids.contains(&sibling),
        "a sibling conversation's schedule is not listed"
    );
    // Positive control for the absence assertion above: the sibling's own listing has it.
    let sib = list_conversation_schedules(&pool, alice, "chan-a", "conv-2", 50)
        .await
        .unwrap();
    assert_eq!(sib.iter().map(|r| r.id).collect::<Vec<_>>(), vec![sibling]);

    assert_eq!(rows[0].status(), ScheduleStatus::Active);
    assert_eq!(rows[1].status(), ScheduleStatus::Failed);
    assert_eq!(rows[1].failed_reason.as_deref(), Some("grant revoked"));
    assert_eq!(rows[2].status(), ScheduleStatus::Cancelled);
    assert!(matches!(rows[0].trigger, Trigger::Cron(_)));

    // limit
    let two = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 2)
        .await
        .unwrap();
    assert_eq!(two.iter().map(|r| r.id).collect::<Vec<_>>(), vec![c, b]);
}

#[tokio::test]
async fn cancelled_rows_never_crowd_a_live_schedule_out_of_the_capped_list() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let old_active = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-1",
        "old but live",
        due_trigger(),
    )
    .await;
    set_created_at(&pool, old_active, 10_000).await;
    let mut cancelled = Vec::new();
    for i in 0..50 {
        let id = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "gone", due_trigger()).await;
        set_created_at(&pool, id, 1 + i).await; // all far newer than old_active
        assert_eq!(
            cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", id)
                .await
                .unwrap(),
            CancelOutcome::Cancelled
        );
        cancelled.push(id);
    }
    // The model's fetch size is 51; the old live schedule must be first.
    let rows = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 51)
        .await
        .unwrap();
    assert_eq!(rows.len(), 51);
    assert_eq!(
        rows[0].id, old_active,
        "live rows sort before cancelled ones"
    );
    assert_eq!(rows[0].status(), ScheduleStatus::Active);
    // Cancelled rows follow, newest first.
    assert_eq!(rows[1].id, cancelled[0]);
    // Within the 50-row cap the live row is still present.
    let capped = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 50)
        .await
        .unwrap();
    assert!(capped.iter().any(|r| r.id == old_active));
    // Positive control: the admin list (purely newest-first) would NOT put it first.
    let admin = list_schedules_admin(&pool, Some(alice), true, 100, None)
        .await
        .unwrap();
    assert_eq!(admin.last().unwrap().id, old_active);
}

#[tokio::test]
async fn a_retired_one_shot_lists_with_no_next_fire_at() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let at = (Utc::now() - chrono::Duration::seconds(5)).trunc_subsecs(6);
    let id = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-1",
        "p",
        Trigger::OneShot(at),
    )
    .await;

    let before = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 50)
        .await
        .unwrap();
    assert_eq!(
        before[0].next_fire_at,
        Some(at),
        "positive control: a live one-shot has its time"
    );

    assert_eq!(
        advance_next_fire_at(&pool, id, &Trigger::OneShot(at), Utc::now())
            .await
            .unwrap(),
        ScheduleWrite::Applied
    );
    let after = list_conversation_schedules(&pool, alice, "chan-a", "conv-1", 50)
        .await
        .unwrap();
    assert_eq!(
        after[0].next_fire_at, None,
        "'infinity' must read back as None, not fail to decode"
    );
    assert_eq!(after[0].status(), ScheduleStatus::Active);
}

#[tokio::test]
async fn the_admin_list_filters_paginates_and_hides_cancelled_by_default() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let bob = user(&pool, "bob").await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let owner = if i % 2 == 0 { alice } else { bob };
        let id = insert_schedule(
            &pool,
            owner.0,
            "chan-a",
            &format!("conv-{i}"),
            "p",
            due_trigger(),
        )
        .await;
        set_created_at(&pool, id, 100 - i as i64).await; // i=4 is newest
        ids.push(id);
    }
    assert_eq!(
        admin_cancel_schedule(&pool, ids[4], alice).await.unwrap(),
        CancelOutcome::Cancelled
    );

    // Default hides the cancelled one; include_cancelled shows it (positive control).
    let live = list_schedules_admin(&pool, None, false, 100, None)
        .await
        .unwrap();
    assert_eq!(live.len(), 4);
    assert!(!live.iter().any(|r| r.id == ids[4]));
    let all = list_schedules_admin(&pool, None, true, 100, None)
        .await
        .unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].id, ids[4], "newest first");

    // Keyset pagination in pages of 2 covers every row once, in order.
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = list_schedules_admin(&pool, None, true, 2, after)
            .await
            .unwrap();
        if page.is_empty() {
            break;
        }
        let last = page.last().unwrap();
        after = Some((last.created_at, last.id.0));
        seen.extend(page.into_iter().map(|r| r.id));
    }
    assert_eq!(seen, all.iter().map(|r| r.id).collect::<Vec<_>>());

    // Principal filter.
    let bobs = list_schedules_admin(&pool, Some(bob), true, 100, None)
        .await
        .unwrap();
    assert!(bobs.iter().all(|r| r.principal == bob) && bobs.len() == 2);
    assert_eq!(bobs[0].username, "bob");
}

#[tokio::test]
async fn admin_cancel_is_unscoped_records_the_operator_and_reports_unknown_ids() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let op = user(&pool, "operator").await;
    let id = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;

    assert_eq!(
        admin_cancel_schedule(&pool, id, op).await.unwrap(),
        CancelOutcome::Cancelled
    );
    let by: String = sqlx::query_scalar("SELECT cancelled_by FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(by, format!("admin:{}", op.0));
    assert_eq!(role_count(&pool, id).await, 0);
    assert_eq!(
        admin_cancel_schedule(&pool, id, op).await.unwrap(),
        CancelOutcome::AlreadyCancelled
    );
    assert_eq!(
        admin_cancel_schedule(&pool, ScheduleId(uuid::Uuid::new_v4()), op)
            .await
            .unwrap(),
        CancelOutcome::NotFound
    );
}

#[tokio::test]
async fn cancelled_schedules_do_not_block_channel_deletion_but_active_and_failed_ones_do() {
    use kubeclaw_store::registry::{delete_channel_instance, ScheduleInUse};
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    insert_channel(&pool, "chan-del", "oidc_jwt").await;
    let id = insert_schedule(&pool, alice.0, "chan-del", "conv-1", "p", due_trigger()).await;

    // Active blocks.
    let err = delete_channel_instance(&pool, "chan-del")
        .await
        .unwrap_err();
    assert!(err.downcast_ref::<ScheduleInUse>().is_some());
    // Failed (not cancelled) still blocks.
    assert_eq!(
        mark_schedule_failed(&pool, id, "grant revoked")
            .await
            .unwrap(),
        ScheduleWrite::Applied
    );
    let err = delete_channel_instance(&pool, "chan-del")
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<ScheduleInUse>().is_some(),
        "a failed schedule is visible and cancellable, so it blocks"
    );
    // Cancelled does not.
    assert_eq!(
        admin_cancel_schedule(&pool, id, alice).await.unwrap(),
        CancelOutcome::Cancelled
    );
    assert!(delete_channel_instance(&pool, "chan-del").await.unwrap());

    // Non-vacuous due-exclusion: a row that is cancelled but NEVER failed
    // (so only the new `cancelled_at IS NULL` filter can exclude it), next to
    // an uncancelled, unfailed control that IS due at the same instant.
    insert_channel(&pool, "chan-del2", "oidc_jwt").await;
    let cancelled_only =
        insert_schedule(&pool, alice.0, "chan-del2", "conv-1", "p", due_trigger()).await;
    let control = insert_schedule(&pool, alice.0, "chan-keep", "conv-1", "p", due_trigger()).await;
    assert_eq!(
        admin_cancel_schedule(&pool, cancelled_only, alice)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );
    assert!(
        delete_channel_instance(&pool, "chan-del2").await.unwrap(),
        "cancelled-only does not block either"
    );
    let later = Utc::now() + chrono::Duration::days(1);
    let due: Vec<ScheduleId> = due_schedules(&pool, later)
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert!(
        due.contains(&control),
        "positive control: an uncancelled, unfailed row is due"
    );
    assert!(
        !due.contains(&cancelled_only),
        "a cancelled (never failed) row is not due"
    );
    assert!(!due.contains(&id));

    // The cancelled rows are kept (orphaned) after their channels are gone.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM schedule WHERE id = ANY($1)")
        .bind(vec![id.0, cancelled_only.0])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 2);
}

#[tokio::test]
async fn mark_failed_on_a_cancelled_schedule_is_a_noop_cancelled_wins() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let active = insert_schedule(&pool, alice.0, "chan-a", "conv-1", "p", due_trigger()).await;
    let cancelled = insert_schedule(&pool, alice.0, "chan-a", "conv-2", "p", due_trigger()).await;
    assert_eq!(
        cancel_owned_schedule(&pool, alice, "chan-a", "conv-2", cancelled)
            .await
            .unwrap(),
        CancelOutcome::Cancelled
    );

    // Positive control: an active schedule is failed as before.
    assert_eq!(
        mark_schedule_failed(&pool, active, "grant revoked")
            .await
            .unwrap(),
        ScheduleWrite::Applied
    );
    let reason: Option<String> =
        sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
            .bind(active.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason.as_deref(), Some("grant revoked"));

    // The property: a cancelled schedule is never marked failed.
    assert_eq!(
        mark_schedule_failed(&pool, cancelled, "grant revoked")
            .await
            .unwrap(),
        ScheduleWrite::SkippedCancelled
    );
    let reason: Option<String> =
        sqlx::query_scalar("SELECT failed_reason FROM schedule WHERE id = $1")
            .bind(cancelled.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason, None);
    let rows = list_schedules_admin(&pool, Some(alice), true, 100, None)
        .await
        .unwrap();
    let c = rows.iter().find(|r| r.id == cancelled).unwrap();
    assert_eq!(c.status(), ScheduleStatus::Cancelled);

    // A missing id is reported, not swallowed.
    assert_eq!(
        mark_schedule_failed(&pool, ScheduleId(uuid::Uuid::new_v4()), "x")
            .await
            .unwrap(),
        ScheduleWrite::Missing
    );
}

#[tokio::test]
async fn advance_on_a_cancelled_schedule_is_a_noop_for_cron_and_one_shot() {
    let (pool, _g) = test_pool().await;
    let alice = user(&pool, "alice").await;
    let at = (Utc::now() - chrono::Duration::seconds(5)).trunc_subsecs(6);
    let one_shot = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-1",
        "p",
        Trigger::OneShot(at),
    )
    .await;
    let cron_trigger = Trigger::Cron("0 0 * * * *".into());
    let cron = insert_schedule(
        &pool,
        alice.0,
        "chan-a",
        "conv-2",
        "p",
        cron_trigger.clone(),
    )
    .await;
    let next_before: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
            .bind(cron.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    cancel_owned_schedule(&pool, alice, "chan-a", "conv-1", one_shot)
        .await
        .unwrap();
    cancel_owned_schedule(&pool, alice, "chan-a", "conv-2", cron)
        .await
        .unwrap();

    let far = Utc::now() + chrono::Duration::days(3);
    assert_eq!(
        advance_next_fire_at(&pool, one_shot, &Trigger::OneShot(at), far)
            .await
            .unwrap(),
        ScheduleWrite::SkippedCancelled
    );
    assert_eq!(
        advance_next_fire_at(&pool, cron, &cron_trigger, far)
            .await
            .unwrap(),
        ScheduleWrite::SkippedCancelled
    );

    let one_next: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
            .bind(one_shot.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        one_next, at,
        "a cancelled one-shot is not retired to infinity"
    );
    let cron_next: chrono::DateTime<Utc> =
        sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
            .bind(cron.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        cron_next, next_before,
        "a cancelled cron schedule's next_fire_at does not move"
    );

    // Missing id.
    assert_eq!(
        advance_next_fire_at(&pool, ScheduleId(uuid::Uuid::new_v4()), &cron_trigger, far)
            .await
            .unwrap(),
        ScheduleWrite::Missing
    );
}
