use chrono::{SubsecRound, TimeZone, Utc};
use kubeclaw_store::schedule::{
    create_schedule, due_schedules, mark_schedule_failed, set_pending_delivery, Trigger,
};
use kubeclaw_store::{run_migrations, seed_admin};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use testcontainers_modules::postgres::Postgres;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::ContainerAsync;

async fn test_pool() -> (PgPool, ContainerAsync<Postgres>) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("get mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(5)
        .connect(&url)
        .await
        .expect("connect to postgres");
    run_migrations(&pool).await.expect("run migrations");
    (pool, container)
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

    mark_schedule_failed(&pool, id, "conversation was deleted")
        .await
        .expect("mark failed");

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

    kubeclaw_store::schedule::advance_next_fire_at(&pool, id, &trigger, now)
        .await
        .expect("advance_next_fire_at");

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

    kubeclaw_store::schedule::advance_next_fire_at(&pool, id, &trigger, now)
        .await
        .expect("advance_next_fire_at");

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
            "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND NOT granted)",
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
