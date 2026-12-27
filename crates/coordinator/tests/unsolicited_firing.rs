//! Unsolicited work fires on a session-holding replica (HA R9 Task 7, HA-D17): a schedule fires where the current session of its instance
//! is, or on any replica once it has been due 10 s on the database clock when no session exists anywhere; task follow-ups and the notice
//! loops need "the current session is here" with no escape. Every race is forced (a halted watch, explicit passes), never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use common::{completed_task, grant_role, insert_user, task_world, test_deps};
use kubeclaw_coordinator::channel::sink::RegistryOutboundSink;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::hook_notice::run_hook_notice_pass;
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::schedule::{fire_due_schedules_and_wait, FireOutcome};
use kubeclaw_coordinator::secrets::notice::run_notice_pass;
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
use kubeclaw_coordinator::task::{task_tick_and_wait, task_tick_groups_and_wait};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::{OutboundSink, TurnDeps};
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_proto::channel::Features;
use kubeclaw_store::schedule::{create_schedule, ScheduleId, Trigger};
use outbound_world::{world, World, REF};
use sqlx::PgPool;
use uuid::Uuid;

const LONG: Duration = Duration::from_secs(600);
/// A fire that was going to block (on a lock it must not take) is a failure after this long.
const HANG: Duration = Duration::from_secs(10);

fn deps_for(pool: &PgPool, sink: Arc<dyn OutboundSink>) -> Arc<TurnDeps> {
    Arc::new(TurnDeps {
        outbound: sink,
        ..test_deps(pool.clone())
    })
}

/// [`deps_for`] in active mode: a fire first claims its schedule row (HA-D7), which the single-mode deps never do.
/// The replica's own id is the background instance id, as in production (`server/wiring.rs`): the delivery batch filters by it.
fn active_deps_for(pool: &PgPool, replica: &outbound_world::Replica) -> Arc<TurnDeps> {
    Arc::new(TurnDeps {
        outbound: replica.sink.clone(),
        background: Arc::new(
            BackgroundJobs::new(BackgroundConfig::default())
                .with_instance_id(replica.id)
                .with_singletons(Singletons::new(
                    LeaderGate::always(),
                    CoordinatorMode::Active,
                    Arc::new(NoProbe),
                )),
        ),
        ..test_deps(pool.clone())
    })
}

async fn halted(n: usize) -> World {
    let w = world(n, LONG).await;
    for r in &w.replicas {
        r.watch.halt_for_test().await;
    }
    w
}

/// A one-shot schedule of `instance` (conversation [`REF`]), granted as the production fixture does, due `secs_ago` seconds ago by the database clock.
async fn due_schedule(
    pool: &PgPool,
    instance: &str,
    secs_ago: i64,
) -> (kubeclaw_store::PrincipalId, ScheduleId) {
    let principal = insert_user(pool, &format!("user-{}", Uuid::new_v4())).await;
    let id = create_schedule(
        pool,
        principal,
        instance,
        REF,
        "check",
        Trigger::OneShot(Utc::now()),
    )
    .await
    .unwrap();
    let resource = format!("schedule:{}", id.0);
    grant_role(pool, "user", &principal.0.to_string(), "invoke", &resource).await;
    grant_role(pool, "channel_instance", instance, "invoke", &resource).await;
    sqlx::query("UPDATE schedule SET next_fire_at = now() - ($2::bigint * interval '1 second') WHERE id = $1")
        .bind(id.0)
        .bind(secs_ago)
        .execute(pool)
        .await
        .unwrap();
    (principal, id)
}

/// The schedule row's `xmin`: it changes with any write, so equality proves no claim touched the row.
async fn xmin(pool: &PgPool, id: ScheduleId) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM schedule WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn fire(deps: &Arc<TurnDeps>) -> Vec<(ScheduleId, FireOutcome)> {
    fire_due_schedules_and_wait(deps, Utc::now() + chrono::Duration::seconds(1))
        .await
        .unwrap()
}

fn ran(results: &[(ScheduleId, FireOutcome)], id: ScheduleId) -> bool {
    results
        .iter()
        .any(|(i, o)| *i == id && *o == FireOutcome::Ran)
}

#[tokio::test]
async fn a_due_schedule_is_fired_only_by_the_replica_holding_a_session_of_its_instance() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _s = b.attach("c1", Features::default()).await;
    let (_p, id) = due_schedule(&w.pool, "c1", 0).await;
    let before = xmin(&w.pool, id).await;
    let (da, db) = (
        deps_for(&w.pool, a.sink.clone()),
        deps_for(&w.pool, b.sink.clone()),
    );

    assert!(fire(&da).await.is_empty(), "A holds no session of c1");
    assert_eq!(
        xmin(&w.pool, id).await,
        before,
        "A wrote nothing to the schedule row"
    );
    assert!(ran(&fire(&db).await, id), "B holds the session and fires");
    assert_ne!(xmin(&w.pool, id).await, before);
}

#[tokio::test]
async fn a_replica_that_may_not_fire_consumes_no_quota_and_takes_no_claim() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _s = b.attach("c1", Features::default()).await;
    let (principal, id) = due_schedule(&w.pool, "c1", 0).await;
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'schedule_fire', 5, 5, 0.0, now())",
    )
    .bind(principal.0)
    .execute(&w.pool)
    .await
    .unwrap();
    let bucket = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>("SELECT xmin::text || ':' || tokens::text FROM quota_bucket WHERE kind = 'schedule_fire'")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let (row_before, bucket_before) = (xmin(&w.pool, id).await, bucket(w.pool.clone()).await);

    // The test holds the conversation's admission lock in an open transaction. A replica that did claim the row would find the lock busy
    // and answer `Deferred`; the one that may not fire answers nothing at all, and without waiting.
    let mut held = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(kubeclaw_store::turn_slot::admission_key("c1", REF))
        .execute(&mut *held)
        .await
        .unwrap();
    let da = active_deps_for(&w.pool, a);
    let from_a = tokio::time::timeout(HANG, fire(&da))
        .await
        .expect("A's fire did not block");
    assert!(
        from_a.is_empty(),
        "A neither claimed nor deferred: {from_a:?}"
    );
    // Control: the replica that holds the session does reach the claim, and meets the held lock.
    let db = active_deps_for(&w.pool, b);
    let from_b = tokio::time::timeout(HANG, fire(&db))
        .await
        .expect("B's fire did not block");
    assert_eq!(
        from_b,
        vec![(id, FireOutcome::Deferred)],
        "the same call on the session holder claims and finds the lock busy"
    );
    held.rollback().await.unwrap();

    assert_eq!(xmin(&w.pool, id).await, row_before, "no claim");
    assert_eq!(bucket(w.pool.clone()).await, bucket_before, "no quota");
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("schedule:{}", id.0))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(audits, 0, "no authorization was even attempted");
    let turns: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE kind <> 'maintenance'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(turns, 0, "no turn was admitted");
}

#[tokio::test]
async fn a_schedule_of_an_instance_with_no_session_anywhere_waits_ten_seconds_then_fires_on_any_replica(
) {
    let w = halted(2).await;
    let young = due_schedule(&w.pool, "c1", 5).await.1;
    let old = due_schedule(&w.pool, "c2", 11).await.1;
    let before = xmin(&w.pool, young).await;
    let da = deps_for(&w.pool, w.replicas[0].sink.clone());

    let results = fire(&da).await;
    assert!(
        ran(&results, old),
        "due 11 s on the database clock: any replica fires it"
    );
    assert!(
        !results.iter().any(|(i, _)| *i == young),
        "due 5 s: it waits"
    );
    assert_eq!(xmin(&w.pool, young).await, before);

    // The 5 s schedule crosses the 10 s mark on the database clock: the other replica takes it.
    sqlx::query("UPDATE schedule SET next_fire_at = now() - interval '11 seconds' WHERE id = $1")
        .bind(young.0)
        .execute(&w.pool)
        .await
        .unwrap();
    assert!(ran(
        &fire(&deps_for(&w.pool, w.replicas[1].sink.clone())).await,
        young
    ));
}

#[tokio::test]
async fn single_mode_schedules_fire_without_a_session_as_before() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_test_support::fixtures::insert_channel(&pool, "c1", "none").await;
    kubeclaw_store::conversation::load_or_create_conversation(&pool, "c1", REF)
        .await
        .unwrap();
    let (_p, id) = due_schedule(&pool, "c1", 0).await;
    let single: Arc<dyn OutboundSink> = Arc::new(RegistryOutboundSink::new(Arc::new(
        ConnectionRegistry::new(),
    )));
    assert!(single.may_fire_schedule("c1", Utc::now()).await);
    assert!(
        ran(&fire(&deps_for(&pool, single)).await, id),
        "no session, due now: fires"
    );
}

/// The task world on `w`'s database: one completed task of conversation `c1` on `chan-1`, whose stored credential is the fixture hash (a
/// session registers only after the credential re-check).
async fn task_on_chan1(
    w: &World,
) -> (
    kubeclaw_store::task::TaskRow,
    kubeclaw_store::conversation::ConversationId,
) {
    let t = task_world(&w.pool, serde_json::json!({"tasks": true}), true).await;
    sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'chan-1'")
        .bind(outbound_world::HASH)
        .execute(&w.pool)
        .await
        .unwrap();
    let row = completed_task(
        &w.pool,
        t.principal,
        "c1",
        "x1",
        serde_json::json!([{"type": "text", "text": "r"}]),
        false,
    )
    .await;
    (row, t.conv)
}

/// `(delivery_attempts, next_attempt_at, xmin)` of a task row: the xmin changes with any write.
async fn delivery_state(
    pool: &PgPool,
    id: kubeclaw_store::task::TaskId,
) -> (i32, Option<chrono::DateTime<Utc>>, String) {
    sqlx::query_as("SELECT delivery_attempts, next_attempt_at, xmin::text FROM task WHERE id = $1")
        .bind(id.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_replica_without_the_session_leaves_a_due_task_untouched_and_the_holder_delivers_it_on_its_next_tick(
) {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (row, _) = task_on_chan1(&w).await;
    let _s = b.attach("chan-1", Features::default()).await;
    let before = delivery_state(&w.pool, row.id).await;
    assert_eq!(before.0, 0);

    // A holds no session of chan-1 and B does: A does not even read the row (its batch holds only rows whose session is here or
    // nowhere), so the row stays exactly as it was (no attempt, no backoff, no write).
    let (da, db) = (active_deps_for(&w.pool, a), active_deps_for(&w.pool, b));
    for _ in 0..3 {
        assert_eq!(
            tokio::time::timeout(HANG, task_tick_and_wait(&da))
                .await
                .unwrap(),
            vec![]
        );
    }
    assert_eq!(
        delivery_state(&w.pool, row.id).await,
        before,
        "A wrote nothing to the row"
    );
    // B's very next tick delivers it: nothing pushed the row out of the due window.
    assert_eq!(
        tokio::time::timeout(HANG, task_tick_and_wait(&db))
            .await
            .unwrap(),
        vec![(row.id, DeliveryOutcome::Started)]
    );
    let (attempts, _, _) = delivery_state(&w.pool, row.id).await;
    assert_eq!(attempts, 0, "delivered with no attempt spent");
}

#[tokio::test]
async fn a_replica_without_the_session_leaves_a_due_task_group_untouched_and_the_holder_delivers_it(
) {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (first, conv) = task_on_chan1(&w).await;
    let second = completed_task(
        &w.pool,
        first.principal,
        "c1",
        "x2",
        serde_json::json!([{"type": "text", "text": "s"}]),
        false,
    )
    .await;
    let group = match kubeclaw_store::task_group::join_group(
        &w.pool,
        first.principal,
        "chan-1",
        "c1",
        conv,
        &[first.id, second.id],
        3600,
    )
    .await
    .unwrap()
    {
        kubeclaw_store::task_group::JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    };
    let _s = b.attach("chan-1", Features::default()).await;
    let state = |pool: PgPool| async move {
        sqlx::query_as::<_, (i32, Option<chrono::DateTime<Utc>>, String)>(
            "SELECT delivery_attempts, next_attempt_at, xmin::text FROM task_group WHERE id = $1",
        )
        .bind(group)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (da, db) = (active_deps_for(&w.pool, a), active_deps_for(&w.pool, b));
    // The first pass marks the group ready (a write any replica may make); A never reads the group itself.
    let (_, groups) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&da))
        .await
        .unwrap();
    assert_eq!(groups, vec![]);
    let before = state(w.pool.clone()).await;
    assert_eq!(before.0, 0);
    let (_, groups) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&da))
        .await
        .unwrap();
    assert_eq!(groups, vec![]);
    assert_eq!(
        state(w.pool.clone()).await,
        before,
        "A wrote nothing to the group"
    );
    let (_, groups) = tokio::time::timeout(HANG, task_tick_groups_and_wait(&db))
        .await
        .unwrap();
    assert_eq!(groups, vec![(group, DeliveryOutcome::Started)]);
    assert_eq!(
        state(w.pool.clone()).await.0,
        0,
        "delivered with no attempt spent"
    );
}

#[tokio::test]
async fn with_no_session_anywhere_a_task_defers_without_an_escape_and_the_session_holder_then_delivers(
) {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (row, _) = task_on_chan1(&w).await;
    let make_due = || async {
        sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 hour' WHERE id = $1")
            .bind(row.id.0)
            .execute(&w.pool)
            .await
            .unwrap();
    };
    // No session anywhere: it defers (one counted attempt), with no 10 s escape however old it is.
    make_due().await;
    assert_eq!(
        task_tick_and_wait(&active_deps_for(&w.pool, a)).await,
        vec![(row.id, DeliveryOutcome::Deferred)]
    );
    assert_eq!(delivery_state(&w.pool, row.id).await.0, 1);
    // A session on B: B starts the follow-up once the row is due again.
    let _s = b.attach("chan-1", Features::default()).await;
    make_due().await;
    assert_eq!(
        task_tick_and_wait(&active_deps_for(&w.pool, b)).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
}

#[tokio::test]
async fn with_no_session_anywhere_two_replicas_that_both_read_the_due_row_count_one_attempt() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (row, _) = task_on_chan1(&w).await;
    let (da, db) = (active_deps_for(&w.pool, a), active_deps_for(&w.pool, b));
    // The test holds the row lock, so both replicas read the row as due and then wait at the deferral's row lock: the order of two
    // ticks that start together, forced.
    let mut blocker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM task WHERE id = $1 FOR UPDATE")
        .bind(row.id.0)
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let both = async { tokio::join!(task_tick_and_wait(&da), task_tick_and_wait(&db)) };
    let release = async {
        outbound_world::until("both deferrals to wait on the row lock", || async {
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%FROM task WHERE id = $1%FOR UPDATE%'",
            )
            .fetch_one(&w.pool)
            .await
            .unwrap();
            n >= 2
        })
        .await;
        blocker.commit().await.unwrap();
    };
    let ((one, two), ()) = tokio::time::timeout(HANG, async { tokio::join!(both, release) })
        .await
        .unwrap();
    assert_eq!(one, vec![(row.id, DeliveryOutcome::Deferred)]);
    assert_eq!(two, vec![(row.id, DeliveryOutcome::Deferred)]);
    let (attempts, next, _) = delivery_state(&w.pool, row.id).await;
    assert_eq!(
        attempts, 1,
        "one attempt per due window, as one replica would count"
    );
    let backoff = next.unwrap() - Utc::now();
    assert!(
        backoff <= chrono::Duration::seconds(5),
        "the first backoff step, not a doubled one: {backoff}"
    );
}

#[tokio::test]
async fn single_mode_task_deliveries_defer_without_a_session_and_start_with_one() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, serde_json::json!({"tasks": true}), true).await;
    let row = completed_task(
        &pool,
        t.principal,
        "c1",
        "x1",
        serde_json::json!([{"type": "text", "text": "r"}]),
        false,
    )
    .await;
    let registry = Arc::new(ConnectionRegistry::new());
    let deps = deps_for(&pool, Arc::new(RegistryOutboundSink::new(registry.clone())));
    assert_eq!(
        task_tick_and_wait(&deps).await,
        vec![(row.id, DeliveryOutcome::Deferred)]
    );
    let attempts: i32 = sqlx::query_scalar("SELECT delivery_attempts FROM task WHERE id = $1")
        .bind(row.id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 1);
    let (tx, _rx) = tokio::sync::mpsc::channel(16);
    registry.attach(
        "chan-1".to_string(),
        Features::default(),
        tx,
        "h".to_string(),
    );
    sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
        .bind(row.id.0)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        task_tick_and_wait(&deps).await,
        vec![(row.id, DeliveryOutcome::Started)]
    );
}

#[tokio::test]
async fn each_notice_loop_selects_only_instances_whose_session_is_here() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _sa = a.attach("c1", Features::default()).await;
    let _sb = b.attach("c2", Features::default()).await;
    let owner = insert_user(&w.pool, "alice").await.0;
    for (i, instance) in ["c1", "c2"].into_iter().enumerate() {
        kubeclaw_store::hook_notice::enqueue(
            &w.pool,
            &[kubeclaw_store::hook_notice::NewNotice {
                principal: owner,
                capability: "echo".into(),
                hook: "kubeclaw/on_tool_result".into(),
                channel_instance: instance.into(),
                conversation_ref: REF.into(),
                turn_ref: None,
                text: "found".into(),
                dedupe_key: format!("k{i}"),
            }],
        )
        .await
        .unwrap();
        let service = Uuid::new_v4();
        sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, origin_instance, origin_conversation, created_by, created_at, updated_at) VALUES ($1,$4,$2,'per_user','api.acme.test',443,'','{\"type\":\"bearer\"}'::jsonb,'active',$3,$5,'test',now(),now())")
            .bind(service).bind(owner).bind(instance).bind(format!("svc{i}")).bind(REF).execute(&w.pool).await.unwrap();
        kubeclaw_store::service_notice::enqueue(
            &w.pool,
            service,
            kubeclaw_store::service_notice::NoticeOutcome::Approved,
        )
        .await
        .unwrap();
    }
    let sent_hook = |pool: PgPool| async move {
        sqlx::query_scalar::<_, String>(
            "SELECT channel_instance FROM hook_notice WHERE sent_at IS NOT NULL ORDER BY 1",
        )
        .fetch_all(&pool)
        .await
        .unwrap()
    };

    // The shared selection, then the two loops that are cheap to seed (the parked loop uses the same selection call).
    let all = || vec!["c1".to_string(), "c2".to_string()];
    assert_eq!(a.sink.filter_session_here(all()).await, ["c1"]);
    assert_eq!(b.sink.filter_session_here(all()).await, ["c2"]);
    assert_eq!(
        run_hook_notice_pass(
            &w.pool,
            a.sink.as_ref(),
            &kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(
        sent_hook(w.pool.clone()).await,
        ["c1"],
        "A sent only its own instance's notice"
    );
    assert_eq!(run_notice_pass(&w.pool, a.sink.as_ref()).await.unwrap(), 1);
    assert_eq!(
        run_hook_notice_pass(
            &w.pool,
            b.sink.as_ref(),
            &kubeclaw_policy::SqlPolicyEngine::new(w.pool.clone())
        )
        .await
        .unwrap(),
        1
    );
    assert_eq!(run_notice_pass(&w.pool, b.sink.as_ref()).await.unwrap(), 1);
    assert_eq!(sent_hook(w.pool.clone()).await, ["c1", "c2"]);
}

#[tokio::test]
async fn a_session_moving_to_another_replica_moves_the_firing_with_it() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _sa = a.attach("c1", Features::default()).await;
    let (_p, id) = due_schedule(&w.pool, "c1", 0).await;
    let (da, db) = (
        deps_for(&w.pool, a.sink.clone()),
        deps_for(&w.pool, b.sink.clone()),
    );
    assert!(a.sink.may_fire_schedule("c1", Utc::now()).await);
    assert!(!b.sink.may_fire_schedule("c1", Utc::now()).await);
    assert!(
        fire(&db).await.is_empty(),
        "B does not hold the current session yet"
    );

    // A newer session on B takes the current role (the older one stays attached).
    let _sb = b.attach("c1", Features::default()).await;
    assert!(!a.sink.may_fire_schedule("c1", Utc::now()).await);
    assert!(
        fire(&da).await.is_empty(),
        "A kept its session but is no longer current"
    );
    assert!(ran(&fire(&db).await, id));
}

/// Moves `ids` (task rows) to channel instance `c1` (no foreign key: the 0008 precedent) and makes them the oldest results.
async fn retarget_old(pool: &PgPool, table: &str, ids: &[Uuid]) {
    let when = if table == "task" {
        "ended_at"
    } else {
        "ready_at"
    };
    sqlx::query(&format!(
        "UPDATE {table} SET channel_instance_id = 'c1', {when} = now() - interval '1 hour' WHERE id = ANY($1)"
    ))
    .bind(ids)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn rows_left_to_another_holder_never_hide_a_due_row_of_this_replica_from_its_batch() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (mine, _) = task_on_chan1(&w).await;
    // More than a batch of older due rows on c1, whose current session is on B (a holder that does not process them: draining or wedged).
    let mut theirs = Vec::new();
    for i in 0..(kubeclaw_coordinator::task::delivery::DELIVERY_BATCH + 1) {
        let row = completed_task(
            &w.pool,
            mine.principal,
            "c1",
            &format!("old-{i}"),
            serde_json::json!([{"type": "text", "text": "o"}]),
            false,
        )
        .await;
        theirs.push(row.id.0);
    }
    retarget_old(&w.pool, "task", &theirs).await;
    let _sb = b.attach("c1", Features::default()).await;
    let _sa = a.attach("chan-1", Features::default()).await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&active_deps_for(&w.pool, a)))
        .await
        .unwrap();
    assert!(
        out.contains(&(mine.id, DeliveryOutcome::Started)),
        "A's own due row is in its batch and starts: {out:?}"
    );
    assert!(
        out.iter().all(|(id, _)| !theirs.contains(&id.0)),
        "rows whose session is on B are not read by A at all: {out:?}"
    );
}

#[tokio::test]
async fn groups_left_to_another_holder_never_hide_a_due_group_of_this_replica_from_its_batch() {
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (first, conv) = task_on_chan1(&w).await;
    let mut n = 0;
    let mut group_of = |w: &World| {
        n += 1;
        let k = n;
        let principal = first.principal;
        let pool = w.pool.clone();
        async move {
            let mut ids = Vec::new();
            for e in ["x", "y"] {
                ids.push(
                    completed_task(
                        &pool,
                        principal,
                        "c1",
                        &format!("g{k}-{e}"),
                        serde_json::json!([{"type": "text", "text": e}]),
                        false,
                    )
                    .await
                    .id,
                );
            }
            match kubeclaw_store::task_group::join_group(
                &pool, principal, "chan-1", "c1", conv, &ids, 3600,
            )
            .await
            .unwrap()
            {
                kubeclaw_store::task_group::JoinOutcome::Joined { group } => group,
                other => panic!("{other:?}"),
            }
        }
    };
    let mut theirs = Vec::new();
    for _ in 0..(kubeclaw_coordinator::task::delivery::GROUP_BATCH + 1) {
        theirs.push(group_of(&w).await);
    }
    let mine = group_of(&w).await;
    kubeclaw_store::task_group::mark_ready_groups(&w.pool, 100)
        .await
        .unwrap();
    retarget_old(&w.pool, "task_group", &theirs).await;
    let _sb = b.attach("c1", Features::default()).await;
    let _sa = a.attach("chan-1", Features::default()).await;
    let (_, groups) = tokio::time::timeout(
        HANG,
        task_tick_groups_and_wait(&active_deps_for(&w.pool, a)),
    )
    .await
    .unwrap();
    assert!(
        groups.contains(&(mine, DeliveryOutcome::Started)),
        "A's own due group is in its batch and starts: {groups:?}"
    );
    assert!(
        groups.iter().all(|(id, _)| !theirs.contains(id)),
        "{groups:?}"
    );
}

#[tokio::test]
async fn the_in_attempt_place_check_leaves_a_row_it_read_before_the_session_moved_untouched() {
    // The batch filter and the attempt read the place in two statements; a session that moves between them leaves the row with a replica
    // that no longer holds it. A replica whose batch is unfiltered (single-mode deps over the active sink) stands for that race: the
    // attempt itself answers `NotHere` and writes nothing.
    let w = halted(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let (row, _) = task_on_chan1(&w).await;
    let _s = b.attach("chan-1", Features::default()).await;
    let before = delivery_state(&w.pool, row.id).await;
    assert_eq!(
        tokio::time::timeout(HANG, task_tick_and_wait(&deps_for(&w.pool, a.sink.clone())))
            .await
            .unwrap(),
        vec![(row.id, DeliveryOutcome::NotHere)]
    );
    assert_eq!(delivery_state(&w.pool, row.id).await, before, "no write");
    assert_eq!(
        tokio::time::timeout(HANG, task_tick_and_wait(&active_deps_for(&w.pool, b)))
            .await
            .unwrap(),
        vec![(row.id, DeliveryOutcome::Started)]
    );
}
