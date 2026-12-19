//! Drain admission and no claiming while draining (HA R11 Task 6, HA-D22, the R7 carry): two replicas on one database. An inbound that
//! reaches a draining replica is stored `queued` with no admitter and run by a peer; a draining replica claims, promotes, delivers,
//! fires and starts maintenance for nothing; a queued row is listed as waited before its admission commits. Real Postgres, real signal
//! buses, a model that holds every call until released. Races are forced with halt hooks, never with timing.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::sync::Arc;
use std::time::Duration;

use common::*;
use kubeclaw_coordinator::readiness::Readiness;
use kubeclaw_coordinator::schedule::{fire_due_schedules, FireOutcome};
use kubeclaw_coordinator::server::drain::{run_with, Targets};
use kubeclaw_coordinator::task::delivery::{deliver_pending, DeliveryOutcome};
use kubeclaw_coordinator::turn::control::SlotKey;
use kubeclaw_coordinator::turn::maintenance;
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery, RecoveryCounts};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::turn::{self as turn_store, EndReason, TurnRow, TurnState};
use serde_json::json;
use slot_world::{until, Node, World, ALICE_NATIVE, BOB_NATIVE};
use sqlx::PgPool;
use uuid::Uuid;

const ROOM: &str = "room";
const HANG: Duration = Duration::from_secs(30);

fn id_of(turn: &str) -> Uuid {
    Uuid::parse_str(turn).unwrap()
}

async fn row(w: &World, id: Uuid) -> TurnRow {
    turn_store::get(&w.pool, id).await.unwrap().expect("row")
}

async fn until_ended(w: &World, id: Uuid) -> TurnRow {
    until(&format!("turn {id} ends"), || async {
        row(w, id).await.state == TurnState::Ended
    })
    .await;
    row(w, id).await
}

fn recovery(node: &Node) -> Recovery {
    Recovery::new(
        node.deps.clone(),
        node.sink.clone(),
        Duration::from_secs(900),
    )
}

async fn age(w: &World, id: Uuid, secs: i64) {
    sqlx::query("UPDATE turn SET created_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// Two active replicas, both registered alive.
async fn two(w: &World) -> (Node, Node) {
    let (a, b) = (w.node(true).await, w.node(true).await);
    w.register_alive(a.id).await;
    w.register_alive(b.id).await;
    (a, b)
}

/// Sends `text` to the draining `node` and returns its turn id (learned from the Start, which must say queued).
async fn say_draining(node: &Node, native: &str, key: &str, text: &str) -> Uuid {
    node.send(Node::inbound(native, ROOM, key, text)).await;
    let start = node.start_of(key).await;
    assert!(start.queued, "a drained inbound is answered as queued");
    id_of(&start.turn_id)
}

#[tokio::test]
async fn an_inbound_during_the_drain_is_stored_queued_with_no_admitter_and_not_run_here() {
    let w = World::new().await;
    let (a, _b) = two(&w).await;
    a.control.begin_drain();
    let id = say_draining(&a, ALICE_NATIVE, "k1", "m1").await;
    let r = row(&w, id).await;
    assert_eq!(
        (r.state, r.admitted_by, r.owner_instance),
        (TurnState::Queued, None, a.id),
        "free key, yet stored queued and unclaimed"
    );
    assert_eq!(w.seen_count().await, 1, "the dedupe key is recorded");
    // Nothing runs or waits here: no waiter, no slot, and a recovery pass of the draining replica claims nothing.
    assert_eq!(a.control.counts().queued, 0);
    assert!(a.control.snapshot().is_empty());
    assert!(!a.slots.as_ref().unwrap().is_waiting(id));
    assert_eq!(
        recover_pass(&recovery(&a)).await.unwrap(),
        RecoveryCounts::default()
    );
    assert_eq!(row(&w, id).await.state, TurnState::Queued);
    assert!(w.llm.started().is_empty());
}

#[tokio::test]
async fn a_peer_claims_and_runs_the_drained_replicas_queued_rows_in_queue_seq_order() {
    let w = World::new().await;
    let (a, b) = two(&w).await;
    a.control.begin_drain();
    let mut ids = Vec::new();
    for (n, text) in ["q1", "q2", "q3"].iter().enumerate() {
        ids.push(say_draining(&a, ALICE_NATIVE, &format!("k{n}"), text).await);
    }
    assert_eq!(
        recover_pass(&recovery(&b)).await.unwrap().resumed,
        3,
        "the peer claims all three"
    );
    for id in &ids {
        let r = row(&w, *id).await;
        assert_eq!(
            (r.owner_instance, r.admitted_by, r.execution),
            (b.id, Some(b.id), 1),
            "{r:?}"
        );
    }
    for (n, text) in ["q1", "q2", "q3"].iter().enumerate() {
        w.llm.wait_started(n + 1).await;
        assert!(w.llm.started()[n].contains(text), "{:?}", w.llm.started());
        w.llm.release(1);
        let r = until_ended(&w, ids[n]).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
        assert_eq!(r.owner_instance, b.id);
    }
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn an_inbound_for_a_conversation_running_here_queues_behind_it_and_runs_on_a_peer_after_it_ends(
) {
    let w = World::new().await;
    let (a, b) = two(&w).await;
    let first = id_of(&a.say(ALICE_NATIVE, ROOM, "k1", "m1").await);
    w.llm.wait_started(1).await;
    a.control.begin_drain();
    let second = say_draining(&a, ALICE_NATIVE, "k2", "m2").await;
    let r = row(&w, second).await;
    assert_eq!((r.state, r.admitted_by), (TurnState::Queued, None));
    assert_eq!(
        row(&w, first).await.state,
        TurnState::Running,
        "the running turn keeps running here"
    );
    recover_pass(&recovery(&b)).await.unwrap();
    assert_eq!(w.llm.started().len(), 1, "queued behind the running turn");
    w.llm.release(1);
    assert!(until_ended(&w, first).await.owner_instance == a.id);
    w.llm.wait_started(2).await;
    assert!(w.llm.started()[1].contains("m2"));
    w.llm.release(1);
    let r = until_ended(&w, second).await;
    assert_eq!(
        (r.end_reason, r.owner_instance),
        (Some(EndReason::Completed), b.id)
    );
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn a_queued_waiter_on_a_draining_replica_stops_promoting() {
    let w = World::new().await;
    let (a, b) = two(&w).await;
    let first = id_of(&a.say(ALICE_NATIVE, ROOM, "k1", "m1").await);
    w.llm.wait_started(1).await;
    let second = id_of(&a.say(BOB_NATIVE, ROOM, "k2", "m2").await);
    w.wait_queued(ROOM, 1).await;
    let slots = a.slots.clone().unwrap();
    until("the waiter's first pass ran", || async {
        slots.passes() >= 1
    })
    .await;
    a.control.begin_drain();
    w.llm.release(1);
    until_ended(&w, first).await;
    // The key is free now. Two more passes of the waiter (woken by the queue signal or its poll) promote nothing.
    let seen = slots.passes();
    until("two more passes ran", || async {
        slots.passes() >= seen + 2
    })
    .await;
    assert_eq!(row(&w, second).await.state, TurnState::Queued);
    assert_eq!(w.llm.started().len(), 1);
    // The drain's clear frees the row for a peer; the local waiter leaves and the peer runs it.
    kubeclaw_store::turn_slot::clear_admitted_by(&w.pool, a.id)
        .await
        .unwrap();
    recover_pass(&recovery(&b)).await.unwrap();
    until("the draining waiter left", || async {
        slots.waiting() == 0
    })
    .await;
    w.llm.wait_started(2).await;
    w.llm.release(1);
    let r = until_ended(&w, second).await;
    assert_eq!(r.owner_instance, b.id);
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queued_row_is_listed_as_waited_before_its_admission_commits() {
    let w = World::new().await;
    let a = w.node(true).await;
    w.register_alive(a.id).await;
    a.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    w.llm.wait_started(1).await;
    let slots = a.slots.clone().unwrap();
    let (reached, release) = a.control.pause_admission_before_commit();
    a.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "m2")).await;
    reached.notified().await;
    // Parked before the commit: the row does not exist yet, and its id is already listed.
    let listed = slots.waiting_ids();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let id = listed[0];
    assert!(turn_store::get(&w.pool, id).await.unwrap().is_none());
    release.notify_one();
    w.wait_queued(ROOM, 1).await;
    assert!(slots.is_waiting(id));
    // Afterwards (not the race pin, which is the hook-time assertion above): the sweep leaves a listed, committed row alone.
    age(&w, id, 120).await;
    let rec = recovery(&a);
    for _ in 0..3 {
        recover_pass(&rec).await.unwrap();
    }
    assert_eq!(row(&w, id).await.state, TurnState::Queued);
    w.llm.release(2);
    until_ended(&w, id).await;
}

#[tokio::test]
async fn a_dead_owners_row_that_appears_during_the_drain_is_claimed_by_a_peer_not_the_draining_replica(
) {
    let w = World::new().await;
    let (a, b) = two(&w).await;
    a.control.begin_drain();
    // A row of a dead owner (no `coordinator_instance` row) appears now.
    let dead = Uuid::new_v4();
    let row_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until, admitted_by, payload) \
         SELECT $1, 'inbound', $2, $3, $4, 'queued', $5, now() - interval '10 seconds', $5, NULL",
    )
    .bind(row_id)
    .bind(&w.instance)
    .bind(ROOM)
    .bind(w.alice)
    .bind(dead)
    .execute(&w.pool)
    .await
    .unwrap();
    let before = row(&w, row_id).await;
    assert_eq!(
        recover_pass(&recovery(&a)).await.unwrap(),
        RecoveryCounts::default()
    );
    let after = row(&w, row_id).await;
    assert_eq!(
        (after.owner_instance, after.execution),
        (dead, before.execution),
        "the draining replica took nothing"
    );
    recover_pass(&recovery(&b)).await.unwrap();
    let after = row(&w, row_id).await;
    assert_ne!(after.owner_instance, dead, "a peer claimed it: {after:?}");
    assert_ne!(after.owner_instance, a.id, "{after:?}");
}

/// A due schedule, a pending task delivery and a maintenance request on one wiring.
struct Work {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    llm: Arc<GatedLlm>,
    sink: Arc<RecordingSink>,
    task_world: TaskWorld,
}

async fn work_world() -> Work {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let t = task_world(&pool, json!({"tasks": true}), true).await;
    let (llm, _started, release) = gated();
    release.add_permits(64);
    due_schedule_fixture(&pool).await;
    Work {
        pool,
        _g: g,
        llm,
        sink: Arc::new(RecordingSink::default()),
        task_world: t,
    }
}

impl Work {
    fn deps(&self) -> Arc<TurnDeps> {
        Arc::new(rich_deps(
            self.pool.clone(),
            self.llm.clone(),
            Arc::new(FakeCapability::new(
                vec![],
                std::collections::HashMap::new(),
            )),
            self.sink.clone(),
        ))
    }
}

#[tokio::test]
async fn a_draining_replica_starts_no_delivery_fire_or_maintenance() {
    let w = work_world().await;
    let deps = w.deps();
    let id = completed_task(
        &w.pool,
        w.task_world.principal,
        "c1",
        "t1",
        json!([{"type": "text", "text": "t1"}]),
        false,
    )
    .await
    .id;
    deps.turn_control.begin_drain();
    let now = chrono::Utc::now() + chrono::Duration::seconds(1);
    // Delivery: nothing attempted, the row untouched.
    let out = tokio::time::timeout(HANG, deliver_pending(&deps, now))
        .await
        .unwrap()
        .unwrap();
    assert!(out.is_empty(), "{out:?}");
    let t = kubeclaw_store::task::get_task(&w.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(t.delivery_attempts, 0);
    // Fire: the schedule stays due.
    let out = fire_due_schedules(&deps, now).await.unwrap();
    assert!(out.is_empty(), "{out:?}");
    let fired: i64 = sqlx::query_scalar("SELECT count(*) FROM turn WHERE kind = 'scheduled'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(fired, 0);
    // Maintenance: busy.
    let key = SlotKey::new("chan-1", "c1");
    assert!(
        maintenance::acquire(&deps.turn_control, &key, "retention", true)
            .await
            .is_none()
    );
    // The same work starts on a wiring that does not drain.
    let peer = w.deps();
    let out = fire_due_schedules(&peer, now).await.unwrap();
    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].1, FireOutcome::Ran), "{out:?}");
    let out = tokio::time::timeout(HANG, deliver_pending(&peer, now))
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.iter()
            .any(|(i, o)| *i == id
                && matches!(o, DeliveryOutcome::Started | DeliveryOutcome::Deferred)),
        "{out:?}"
    );
    let slot = maintenance::acquire(
        &peer.turn_control,
        &SlotKey::new("chan-x", "cx"),
        "retention",
        true,
    )
    .await;
    assert!(slot.is_some());
}

#[tokio::test]
async fn with_no_peer_the_drained_queued_rows_wait_for_the_next_start() {
    let w = World::new().await;
    let a = w.node(true).await;
    a.control.begin_drain();
    let id = say_draining(&a, ALICE_NATIVE, "k1", "m1").await;
    age(&w, id, 120).await;
    // However many passes the draining replica makes, the row stays queued: no claim, and no orphan sweep ends it.
    let rec = recovery(&a);
    for _ in 0..4 {
        assert_eq!(recover_pass(&rec).await.unwrap(), RecoveryCounts::default());
    }
    let r = row(&w, id).await;
    assert_eq!((r.state, r.execution), (TurnState::Queued, 0), "{r:?}");
    assert_eq!(w.seen_count().await, 1, "its dedupe key is kept");
    // The next start (a new replica; the old one is dead) runs it.
    let next = w.node(true).await;
    w.register_alive(next.id).await;
    recover_pass(&recovery(&next)).await.unwrap();
    w.llm.wait_started(1).await;
    w.llm.release(1);
    let r = until_ended(&w, id).await;
    assert_eq!(
        (r.end_reason, r.owner_instance),
        (Some(EndReason::Completed), next.id)
    );
}

#[tokio::test]
async fn single_mode_admission_is_unchanged() {
    let w = World::new().await;
    let a = w.node(false).await;
    let first = a.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    w.llm.wait_started(1).await;
    a.send(Node::inbound(BOB_NATIVE, ROOM, "k2", "m2")).await;
    let second = a.start_of("k2").await;
    assert!(second.queued, "queued in memory behind the running turn");
    assert_eq!(a.control.counts().queued, 1);
    assert_eq!(w.llm.started().len(), 1);
    w.llm.release(1);
    assert!(a.end_of(&first).await.error.is_none());
    w.llm.wait_started(2).await;
    assert!(w.llm.started()[1].contains("m2"));
    w.llm.release(1);
    assert!(a.end_of(&second.turn_id).await.error.is_none());
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_pass_in_flight_cannot_claim_past_the_drains_final_clear() {
    let w = World::new().await;
    let a = w.node(true).await;
    w.register_alive(a.id).await;
    // A live peer's queued row behind its running turn, with nobody holding it: claimable by any replica.
    let peer = w.node(true).await;
    w.register_alive(peer.id).await;
    peer.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    w.llm.wait_started(1).await;
    let queued = id_of(&peer.say(BOB_NATIVE, ROOM, "k2", "m2").await);
    w.wait_queued(ROOM, 1).await;
    sqlx::query("UPDATE turn SET admitted_by = NULL WHERE id = $1")
        .bind(queued)
        .execute(&w.pool)
        .await
        .unwrap();
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let mut rec = recovery(&a);
    rec.claim_pause = Some((reached.clone(), release.clone()));
    let readiness = Readiness::new(Duration::from_secs(3));
    let t = Targets {
        pool: &w.pool,
        control: &a.control,
        registry: &a.registry,
        outbound: None,
        readiness: &readiness,
        replica: None,
        me: Some(a.id),
    };
    let drive = async {
        // The pass checked the flag and is parked inside its batch; the drain starts now.
        reached.notified().await;
        let drain = run_with(&t, Duration::from_millis(400));
        tokio::pin!(drain);
        // With the guard the drain parks waiting for the pass; without it the drain simply finishes first.
        let early = tokio::select! {
            r = &mut drain => Some(r),
            () = a.control.admissions_settle_parked() => None,
        };
        release.notify_one();
        match early {
            Some(report) => report,
            None => drain.await,
        }
    };
    let (pass, _report) = tokio::join!(recover_pass(&rec), drive);
    assert_eq!(pass.unwrap().resumed, 1, "the pass claimed the row");
    let admitters: Vec<Option<Uuid>> = sqlx::query_scalar(
        "SELECT admitted_by FROM turn WHERE state = 'queued' AND owner_instance = $1",
    )
    .bind(a.id)
    .fetch_all(&w.pool)
    .await
    .unwrap();
    assert_eq!(
        admitters,
        vec![None],
        "a queued row kept admitted_by = me after the drain"
    );
    w.llm.release(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_startup_claim_retry_stops_waiting_once_the_drain_starts() {
    // HA R11 fix wave M6: a failed startup claim waits before its retry while holding the in-flight guard; the drain flag ends that
    // wait, so the drain's wait for admissions is not held by it.
    let w = World::new().await;
    let a = w.node(true).await;
    w.register_alive(a.id).await;
    let failures = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let mut rec = recovery(&a);
    // A retry wait far longer than any bound below: only the drain flag can end it.
    rec.retry_base = Duration::from_secs(600);
    let seen = failures.clone();
    rec.claim_fault = Some(Arc::new(move || {
        seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    }));
    let startup = tokio::spawn(async move {
        kubeclaw_coordinator::turn::recovery::recover_startup(
            &rec,
            kubeclaw_coordinator::turn::durable::Phase1Gate::new().signal(),
        )
        .await
    });
    until("the first startup claim failed", || async {
        failures.load(std::sync::atomic::Ordering::SeqCst) >= 1
    })
    .await;
    a.control.begin_drain();
    tokio::time::timeout(HANG, a.control.admissions_settled())
        .await
        .expect("the retry wait released the in-flight guard");
    let result = tokio::time::timeout(HANG, startup)
        .await
        .expect("the startup pass returned")
        .unwrap();
    assert!(result.is_err(), "the failed claim is still reported");
    assert_eq!(
        failures.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "no retry after the drain flag"
    );
}
