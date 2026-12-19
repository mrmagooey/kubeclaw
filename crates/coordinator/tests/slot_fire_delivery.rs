//! Schedule fire and task delivery lose the conversation slot to the admission lock and the slot index (HA R7 Task 5, the R4 carry):
//! a busy lock or an occupied key is `Deferred` with nothing consumed, and the unique violation is the backstop. Races are forced with
//! `tokio::join!` and held transactions (read through `pg_locks`), never with timing.
mod common;

use common::*;
use kubeclaw_coordinator::config::{BackgroundConfig, CoordinatorMode};
use kubeclaw_coordinator::leader::LeaderGate;
use kubeclaw_coordinator::schedule::{fire_one, FireOutcome};
use kubeclaw_coordinator::singletons::Singletons;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::task::delivery::{deliver_pending_collect, DeliveryOutcome};
use kubeclaw_coordinator::task::{task_tick_and_wait, task_tick_groups_and_wait};
use kubeclaw_coordinator::turn::dead_owner::NoProbe;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::conversation::{load_or_create_conversation, ConversationId};
use kubeclaw_store::schedule::{due_schedules, ScheduleId, ScheduleRow};
use kubeclaw_store::task::{self, TaskId};
use kubeclaw_store::task_group::{self, JoinOutcome};
use kubeclaw_store::turn::{insert_running, NewTurn, TurnKind};
use kubeclaw_store::turn_slot::{admit_active, try_lock_admission, Admit, Caps};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const HANG: Duration = Duration::from_secs(30);

fn background(active: bool) -> Arc<BackgroundJobs> {
    let jobs = BackgroundJobs::new(BackgroundConfig::default()).with_instance_id(Uuid::new_v4());
    if !active {
        return Arc::new(jobs);
    }
    Arc::new(jobs.with_singletons(Singletons::new(
        LeaderGate::always(),
        CoordinatorMode::Active,
        Arc::new(NoProbe),
    )))
}

fn later() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::seconds(1)
}

/// Polls until a statement of another connection waits on a lock (a blocked index insert or a blocked lock).
async fn until_blocked(pool: &PgPool) {
    let deadline = tokio::time::Instant::now() + HANG;
    loop {
        let blocked: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_locks WHERE NOT granted")
            .fetch_one(pool)
            .await
            .unwrap();
        if blocked > 0 {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "nothing blocked");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn new_turn(instance: &str, conversation: &str, principal: Uuid, conv: Uuid) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: instance.into(),
        conversation_ref: conversation.into(),
        principal_id: principal,
        conversation_id: Some(conv),
        source_ref: None,
        payload: None,
        owner: Uuid::new_v4(),
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

async fn end_row(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn turn_count(pool: &PgPool, kind: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM turn WHERE kind = $1")
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---- schedule fire ----

struct Fire {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    channel: String,
    id: ScheduleId,
    conv: ConversationId,
}

async fn fire_world() -> Fire {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, id) = due_schedule_fixture(&pool).await;
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES ($1, NULL, 'schedule_fire', 10, 10, 0.0, now())",
    )
    .bind(principal.0)
    .execute(&pool)
    .await
    .unwrap();
    let conv = load_or_create_conversation(&pool, &channel, WATCH_CONV)
        .await
        .unwrap();
    Fire {
        pool,
        _g: g,
        principal,
        channel,
        id,
        conv,
    }
}

impl Fire {
    fn deps(&self, active: bool) -> Arc<TurnDeps> {
        let mut deps = test_deps(self.pool.clone());
        deps.background = background(active);
        Arc::new(deps)
    }

    async fn snapshot(&self) -> ScheduleRow {
        due_schedules(&self.pool, later())
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.id == self.id)
            .expect("the schedule is due")
    }

    async fn tokens(&self) -> f64 {
        sqlx::query_scalar(
            "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'schedule_fire'",
        )
        .bind(self.principal.0)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn next_fire(&self) -> String {
        sqlx::query_scalar("SELECT next_fire_at::text FROM schedule WHERE id = $1")
            .bind(self.id.0)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn last_turn(&self) -> (Option<String>, bool) {
        sqlx::query_as("SELECT last_turn_id, pending_delivery FROM schedule WHERE id = $1")
            .bind(self.id.0)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    fn foreign(&self) -> NewTurn {
        new_turn(&self.channel, WATCH_CONV, self.principal.0, self.conv.0)
    }

    /// Everything a deferred fire must leave exactly as it found it.
    async fn state(&self) -> (f64, String, (Option<String>, bool), i64) {
        (
            self.tokens().await,
            self.next_fire().await,
            self.last_turn().await,
            audit_count(&self.pool).await,
        )
    }

    async fn fire(&self, deps: &Arc<TurnDeps>) -> FireOutcome {
        let row = self.snapshot().await;
        tokio::time::timeout(HANG, fire_one(deps, &row, later()))
            .await
            .unwrap()
            .unwrap()
    }
}

#[tokio::test]
async fn a_fire_whose_admission_lock_is_held_is_deferred_and_consumes_nothing() {
    let w = fire_world().await;
    let deps = w.deps(true);
    let before = w.state().await;
    let mut held = w.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, &w.channel, WATCH_CONV)
        .await
        .unwrap());
    assert_eq!(w.fire(&deps).await, FireOutcome::Deferred);
    assert_eq!(
        w.state().await,
        before,
        "nothing consumed, advanced or audited"
    );
    assert_eq!(turn_count(&w.pool, "scheduled").await, 0);
    held.rollback().await.unwrap();
    assert_eq!(w.fire(&deps).await, FireOutcome::Ran, "it stayed due");
}

#[tokio::test]
async fn a_fire_with_a_queued_row_ahead_is_deferred() {
    let w = fire_world().await;
    let deps = w.deps(true);
    let running = w.foreign();
    insert_running(&mut w.pool.acquire().await.unwrap(), &running)
        .await
        .unwrap();
    let mut tx = w.pool.begin().await.unwrap();
    let caps = Caps {
        per_key: 8,
        per_owner: 4,
        force_queued: false,
    };
    let queued = w.foreign();
    let admit = admit_active(&mut tx, None, &queued, caps).await.unwrap();
    assert!(matches!(admit, Admit::Queued { .. }), "{admit:?}");
    tx.commit().await.unwrap();
    end_row(&w.pool, running.id).await;
    let before = w.state().await;
    assert_eq!(w.fire(&deps).await, FireOutcome::Deferred);
    assert_eq!(w.state().await, before);
    assert_eq!(turn_count(&w.pool, "scheduled").await, 0);
}

#[tokio::test]
async fn a_fire_that_loses_the_index_race_rolls_back_the_advance_and_stays_due() {
    let w = fire_world().await;
    let deps = w.deps(true);
    let (tokens, next, last, audit) = w.state().await;
    // An uncommitted `running` insert without the admission lock: the fire sees a free key, takes the lock, consumes its quota and
    // blocks on the index at its own insert. The commit makes it a unique violation.
    let mut foreign = w.pool.begin().await.unwrap();
    insert_running(&mut foreign, &w.foreign()).await.unwrap();
    let row = w.snapshot().await;
    let fire = async { fire_one(&deps, &row, later()).await };
    let release = async {
        until_blocked(&w.pool).await;
        foreign.commit().await.unwrap();
    };
    let (out, ()) = tokio::time::timeout(HANG, async { tokio::join!(fire, release) })
        .await
        .unwrap();
    assert_eq!(out.unwrap(), FireOutcome::Deferred);
    // The advance, `last_turn_id` and the pending flag rolled back; the one quota unit consumed before the insert is the documented
    // price of the backstop-only path (the lock keeps every covered path from reaching it).
    assert_eq!(w.next_fire().await, next);
    assert_eq!(w.last_turn().await, last);
    // `authorize` ran before the insert and audited its allow; like the quota unit it is the backstop-only path's price.
    assert_eq!(audit_count(&w.pool).await, audit + 1);
    assert_eq!(w.tokens().await, tokens - 1.0);
    assert_eq!(turn_count(&w.pool, "scheduled").await, 0);
}

#[tokio::test]
async fn two_replicas_firing_one_schedule_for_one_busy_conversation_defer_both() {
    let w = fire_world().await;
    let (a, b) = (w.deps(true), w.deps(true));
    insert_running(&mut w.pool.acquire().await.unwrap(), &w.foreign())
        .await
        .unwrap();
    let before = w.state().await;
    let row = w.snapshot().await;
    let now = later();
    let (x, y) = tokio::time::timeout(HANG, async {
        tokio::join!(fire_one(&a, &row, now), fire_one(&b, &row, now))
    })
    .await
    .unwrap();
    assert_eq!(
        (x.unwrap(), y.unwrap()),
        (FireOutcome::Deferred, FireOutcome::Deferred)
    );
    assert_eq!(w.state().await, before);
    assert_eq!(turn_count(&w.pool, "scheduled").await, 0);
}

#[tokio::test]
async fn single_mode_fire_defers_on_a_slot_conflict_instead_of_erroring() {
    let w = fire_world().await;
    let deps = w.deps(false);
    let (tokens, next, last, audit) = w.state().await;
    insert_running(&mut w.pool.acquire().await.unwrap(), &w.foreign())
        .await
        .unwrap();
    // Single mode keeps today's order (quota first, no lock); only the conflict's outcome changed, from an error to `Deferred`.
    assert_eq!(w.fire(&deps).await, FireOutcome::Deferred);
    assert_eq!(w.next_fire().await, next);
    assert_eq!(w.last_turn().await, last);
    assert_eq!(
        audit_count(&w.pool).await,
        audit + 1,
        "authorize audited its allow"
    );
    assert_eq!(w.tokens().await, tokens - 1.0);
}

#[tokio::test]
async fn single_mode_fire_ignores_a_held_admission_lock_as_before() {
    let w = fire_world().await;
    let deps = w.deps(false);
    let mut held = w.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, &w.channel, WATCH_CONV)
        .await
        .unwrap());
    assert_eq!(w.fire(&deps).await, FireOutcome::Ran);
    held.rollback().await.unwrap();
}

// ---- task delivery ----

struct Deliver {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    principal: PrincipalId,
    llm: Arc<GatedLlm>,
    release: Arc<tokio::sync::Semaphore>,
    conv: ConversationId,
    sink: Arc<RecordingSink>,
}

async fn deliver_world() -> Deliver {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let (llm, _started, release) = gated();
    // The receiver of `started` is dropped: the sends are ignored.
    Deliver {
        pool,
        _g: g,
        principal: t.principal,
        llm,
        release,
        conv: t.conv,
        sink: Arc::new(RecordingSink::default()),
    }
}

impl Deliver {
    fn deps(&self, active: bool) -> Arc<TurnDeps> {
        let mut deps = rich_deps(
            self.pool.clone(),
            self.llm.clone(),
            Arc::new(FakeCapability::new(vec![], HashMap::new())),
            self.sink.clone(),
        );
        deps.background = background(active);
        Arc::new(deps)
    }

    fn foreign(&self) -> NewTurn {
        new_turn("chan-1", "c1", self.principal.0, self.conv.0)
    }

    async fn task(&self, ext: &str) -> TaskId {
        completed_task(
            &self.pool,
            self.principal,
            "c1",
            ext,
            json!([{"type": "text", "text": ext}]),
            false,
        )
        .await
        .id
    }

    async fn deferred_once(&self, id: TaskId) {
        let r = task::get_task(&self.pool, id).await.unwrap().unwrap();
        assert_eq!(r.delivery_attempts, 1, "counted as a deferral");
        assert!(r.next_attempt_at.is_some_and(|t| t > chrono::Utc::now()));
        assert_eq!(r.delivery, kubeclaw_store::task::DeliveryStatus::Pending);
    }

    async fn make_due(&self, id: TaskId) {
        sqlx::query("UPDATE task SET next_attempt_at = now() - interval '1 second' WHERE id = $1")
            .bind(id.0)
            .execute(&self.pool)
            .await
            .unwrap();
    }

    /// Lets every parked turn finish.
    fn open_gate(&self) {
        self.release.add_permits(64);
    }

    async fn follow_ups(&self) -> i64 {
        turn_count(&self.pool, "task_result").await
    }
}

#[tokio::test]
async fn a_delivery_with_the_lock_held_defers_before_any_lease() {
    let d = deliver_world().await;
    let deps = d.deps(true);
    let id = d.task("a").await;
    let before = audit_count(&d.pool).await;
    let mut held = d.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, "chan-1", "c1").await.unwrap());
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Deferred)]);
    assert_eq!(
        audit_count(&d.pool).await,
        before,
        "no authorization was attempted"
    );
    assert_eq!(d.follow_ups().await, 0);
    d.deferred_once(id).await;
    held.rollback().await.unwrap();

    d.open_gate();
    d.make_due(id).await;
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Started)]);
}

#[tokio::test]
async fn a_delivery_that_loses_the_slot_after_the_lease_defers_like_a_busy_slot() {
    let d = deliver_world().await;
    let deps = d.deps(true);
    let id = d.task("a").await;
    // An uncommitted `running` insert the lock does not cover: the delivery passes every check, leases, and blocks on the index.
    let mut foreign = d.pool.begin().await.unwrap();
    insert_running(&mut foreign, &d.foreign()).await.unwrap();
    let release = async {
        until_blocked(&d.pool).await;
        foreign.commit().await.unwrap();
    };
    let (out, ()) = tokio::time::timeout(HANG, async {
        tokio::join!(task_tick_and_wait(&deps), release)
    })
    .await
    .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Deferred)]);
    assert_eq!(d.follow_ups().await, 0, "no follow-up row");
    d.deferred_once(id).await;
    assert_eq!(d.llm.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_group_delivery_that_loses_the_slot_defers_the_group() {
    let d = deliver_world().await;
    let deps = d.deps(true);
    let ids = [d.task("a").await, d.task("b").await];
    let conv = d.conv;
    let group = match task_group::join_group(&d.pool, d.principal, "chan-1", "c1", conv, &ids, 3600)
        .await
        .unwrap()
    {
        JoinOutcome::Joined { group } => group,
        other => panic!("{other:?}"),
    };
    let mut foreign = d.pool.begin().await.unwrap();
    insert_running(&mut foreign, &d.foreign()).await.unwrap();
    let release = async {
        until_blocked(&d.pool).await;
        foreign.commit().await.unwrap();
    };
    let ((_, per_group), ()) = tokio::time::timeout(HANG, async {
        tokio::join!(task_tick_groups_and_wait(&deps), release)
    })
    .await
    .unwrap();
    assert_eq!(per_group, vec![(group, DeliveryOutcome::Deferred)]);
    assert_eq!(d.follow_ups().await, 0);
    let row = task_group::get_group(&d.pool, group)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.delivery_attempts, 1);
    assert!(row.next_attempt_at.is_some_and(|t| t > chrono::Utc::now()));
    assert_eq!(row.status, "open");
}

#[tokio::test]
async fn two_deliveries_to_one_conversation_on_two_wirings_start_one_follow_up() {
    let d = deliver_world().await;
    let (a, b) = (d.deps(true), d.deps(true));
    let ids = [d.task("a").await, d.task("b").await];
    let now = chrono::Utc::now();
    let (x, y) = tokio::time::timeout(HANG, async {
        tokio::join!(
            deliver_pending_collect(&a, now),
            deliver_pending_collect(&b, now)
        )
    })
    .await
    .unwrap();
    let (x, y) = (x.unwrap(), y.unwrap());
    let outcomes: Vec<DeliveryOutcome> =
        x.0.iter()
            .chain(y.0.iter())
            .map(|(_, o)| o.clone())
            .collect();
    let started = outcomes
        .iter()
        .filter(|o| **o == DeliveryOutcome::Started)
        .count();
    // A loser's deferral backs the row off, so the winner's lease can miss it too: zero or one start, never two.
    assert!(started <= 1, "{outcomes:?}");
    assert!(outcomes
        .iter()
        .all(|o| matches!(o, DeliveryOutcome::Started | DeliveryOutcome::Deferred)));
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM turn WHERE kind = 'task_result' AND state = 'running'",
    )
    .fetch_one(&d.pool)
    .await
    .unwrap();
    assert_eq!(
        running, started as i64,
        "one follow-up row per start, at most one"
    );
    for id in ids {
        let r = task::get_task(&d.pool, id).await.unwrap().unwrap();
        assert_eq!(r.delivery, kubeclaw_store::task::DeliveryStatus::Pending);
        assert!(r.next_attempt_at.is_some_and(|t| t > chrono::Utc::now()));
    }
    d.open_gate();
    for turn in x.2.into_iter().chain(y.2) {
        let _ = turn.await;
    }
}

/// The deterministic half of the exactly-one claim: wiring A's follow-up holds a committed `running` row and the admission lock is
/// free, so wiring B's delivery is `Deferred` and counted (the `join!` test above proves only "at most one").
#[tokio::test]
async fn a_delivery_on_b_defers_while_a_committed_running_row_of_a_holds_the_key() {
    let d = deliver_world().await;
    let (a, b) = (d.deps(true), d.deps(true));
    let id = d.task("a").await;
    let mut conn = d.pool.acquire().await.unwrap();
    let mut row = d.foreign();
    row.kind = TurnKind::TaskResult;
    row.owner = a.background.instance_id();
    insert_running(&mut conn, &row).await.unwrap();
    drop(conn);
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&b))
        .await
        .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Deferred)]);
    d.deferred_once(id).await;
    assert_eq!(d.follow_ups().await, 1, "only A's row exists");
    assert_eq!(d.llm.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[tokio::test]
async fn single_mode_delivery_ignores_a_held_admission_lock_as_before() {
    let d = deliver_world().await;
    let deps = d.deps(false);
    let id = d.task("a").await;
    let mut held = d.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, "chan-1", "c1").await.unwrap());
    d.open_gate();
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Started)]);
    held.rollback().await.unwrap();
}

/// Single mode, pinned: no admission lock is taken (a held one is ignored), the fire consumes its quota before the insert as before,
/// and the delivery keeps its in-memory slot as the only gate. The only change is a slot conflict's outcome (`Deferred`, not an error).
#[tokio::test]
async fn single_mode_fire_and_delivery_order_is_unchanged() {
    let w = fire_world().await;
    let deps = w.deps(false);
    let tokens = w.tokens().await;
    let mut held = w.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, &w.channel, WATCH_CONV)
        .await
        .unwrap());
    assert_eq!(w.fire(&deps).await, FireOutcome::Ran);
    assert_eq!(w.tokens().await, tokens - 1.0);
    held.rollback().await.unwrap();
    let d = deliver_world().await;
    let deps = d.deps(false);
    let id = d.task("a").await;
    let mut held = d.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, "chan-1", "c1").await.unwrap());
    d.open_gate();
    let out = tokio::time::timeout(HANG, task_tick_and_wait(&deps))
        .await
        .unwrap();
    assert_eq!(out, vec![(id, DeliveryOutcome::Started)]);
    held.rollback().await.unwrap();
}
