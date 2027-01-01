//! The database slot waiter against a real Postgres and a real signal bus (HA R7 Task 3): promotion on the `kc_queue` signal, by the
//! poll, by the first read; cancel flags, takeovers, shutdown, the local slot behind a promoted row, and the wiring order. Races are
//! forced with a held row lock (read through `pg_locks`), never with timing. Process-global loop names are serialised by `SERIAL`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_coordinator::signal_bus::{CancelTopic, QueueTopic, SignalBus, Topic};
use kubeclaw_coordinator::turn::control::{
    Admission, Canceller, Denied, Grant, Owner, SlotKey, TurnControl,
};
use kubeclaw_coordinator::turn::db_slots::DbSlots;
use kubeclaw_store::fence::Fence;
use kubeclaw_store::signal::{Channel, Event, Listener};
use kubeclaw_store::turn::{self, EndReason, NewTurn, TurnKind, TurnState};
use kubeclaw_store::turn_slot::{admit_active, key_hash, Admit, Caps};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::json;
use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[path = "common/server_world.rs"]
mod server_world;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ME: Uuid = Uuid::from_u128(1);
const OTHER: Uuid = Uuid::from_u128(2);
const CAPS: Caps = Caps {
    per_key: 8,
    per_owner: 4,
    force_queued: false,
};
const HOUR: Duration = Duration::from_secs(3600);
const WITHIN: Duration = Duration::from_secs(10);

struct World {
    url: String,
    pool: PgPool,
    user: Uuid,
    bus: Arc<SignalBus>,
    control: Arc<TurnControl>,
    slots: Arc<DbSlots>,
    _trigger: Trigger,
    _g: kubeclaw_test_support::Guard,
}

/// A database, a connected bus and a slot waiter with `poll`. The control carries the waiter, as the wiring builds it.
async fn world(poll: Duration) -> World {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    insert_channel(&pool, "c1", "none").await;
    let user = insert_user(&pool, "alice", None, "active").await;
    let (trigger, shutdown) = Shutdown::channel();
    let bus = SignalBus::new();
    bus.spawn(url.clone(), shutdown.clone());
    until("the bus connects", || async { bus.connected() }).await;
    let slots = DbSlots::new(pool.clone(), &bus, poll, shutdown);
    let control = Arc::new(TurnControl::default().with_db_slots(slots.clone(), Uuid::new_v4()));
    World {
        url,
        pool,
        user,
        bus,
        control,
        slots,
        _trigger: trigger,
        _g: g,
    }
}

fn trusting() -> Arc<dyn kubeclaw_coordinator::gateway::token_review::TokenReviewer> {
    kubeclaw_coordinator::gateway::token_review::FakeTokenReviewer::trusting()
}

async fn until<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f().await {
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn new_turn(user: Uuid, conversation: &str) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: "c1".into(),
        conversation_ref: conversation.into(),
        principal_id: user,
        conversation_id: None,
        source_ref: None,
        payload: Some(json!({"text": "hi"})),
        owner: ME,
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: Some(ME),
        owner_subject: None,
    }
}

/// Admits a row of `conversation` through the store (`running` when the key is free, else `queued`).
async fn admit(w: &World, conversation: &str) -> (NewTurn, Admit) {
    let row = new_turn(w.user, conversation);
    let mut tx = w.pool.begin().await.unwrap();
    let out = admit_active(&mut tx, None, &row, CAPS).await.unwrap();
    tx.commit().await.unwrap();
    (row, out)
}

/// A key with a running row and a queued one behind it.
async fn running_and_queued(w: &World, conversation: &str) -> (NewTurn, NewTurn) {
    let (a, out) = admit(w, conversation).await;
    assert_eq!(out, Admit::Running);
    let (b, out) = admit(w, conversation).await;
    assert!(matches!(out, Admit::Queued { .. }), "{out:?}");
    (a, b)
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

async fn state_of(pool: &PgPool, id: Uuid) -> TurnState {
    turn::get(pool, id).await.unwrap().unwrap().state
}

fn key_of(row: &NewTurn) -> SlotKey {
    SlotKey::new(&row.channel_instance_id, &row.conversation_ref)
}

fn admission(w: &World, row: &NewTurn) -> Admission {
    Admission {
        turn_id: row.id.to_string(),
        owner: Owner::new(PrincipalId(w.user), "native"),
        idempotency_key: None,
    }
}

fn spawn_wait(w: &World, row: &NewTurn) -> JoinHandle<Grant> {
    let (slots, control) = (w.slots.clone(), w.control.clone());
    let (key, fence, adm) = (key_of(row), Fence::fresh(row.id, ME), admission(w, row));
    tokio::spawn(async move { slots.wait(&control, key, fence, adm).await })
}

async fn finished(h: JoinHandle<Grant>) -> Grant {
    tokio::time::timeout(WITHIN, h)
        .await
        .expect("the waiter finishes in time")
        .unwrap()
}

#[tokio::test]
async fn every_store_notify_payload_parses_as_its_topic() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let mut listener = Listener::connect(&w.url).await.unwrap();
    let (a, b) = running_and_queued(&w, "room").await;
    // A cancel request notifies `kc_cancel` with the turn id; the end of the running row notifies `kc_queue` with the key hash.
    let mut tx = w.pool.begin().await.unwrap();
    turn::request_cancel_on(&mut tx, b.id, None).await.unwrap();
    tx.commit().await.unwrap();
    end_row(&w.pool, a.id).await;
    let (mut cancel, mut queue) = (None, None);
    let deadline = Instant::now() + Duration::from_secs(30);
    while cancel.is_none() || queue.is_none() {
        assert!(Instant::now() < deadline, "no notify");
        if let Event::Notification { channel, payload } = listener.recv().await.unwrap() {
            match channel {
                Channel::Cancel => cancel = CancelTopic::parse(&payload),
                Channel::Queue => queue = QueueTopic::parse(&payload),
                _ => {}
            }
        }
    }
    assert_eq!(cancel, Some(b.id));
    assert_eq!(queue, Some(key_hash("c1", "room")));
    // and `encode` is what a sender would put on the wire for them
    assert_eq!(CancelTopic::encode(&b.id), b.id.to_string());
    assert_eq!(
        QueueTopic::encode(&key_hash("c1", "room")),
        key_hash("c1", "room")
    );
}

#[tokio::test]
async fn a_waiter_is_promoted_on_the_kc_queue_signal_before_its_poll() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (a, b) = running_and_queued(&w, "room").await;
    // The first pass finds the key held and the waiter parks on a 1 h poll: only the signal can end the wait.
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.passes() == 1 }).await;
    assert!(!waiter.is_finished());
    end_row(&w.pool, a.id).await;
    let guard = finished(waiter).await.expect("promoted by the signal");
    assert_eq!(guard.turn_id(), b.id.to_string());
    assert_eq!(state_of(&w.pool, b.id).await, TurnState::Running);
}

#[tokio::test]
async fn a_waiter_is_promoted_by_its_poll_when_notifications_are_dropped() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_millis(500)).await;
    w.bus.drop_notifications(true);
    let (a, b) = running_and_queued(&w, "room").await;
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.passes() == 1 }).await;
    end_row(&w.pool, a.id).await;
    let guard = finished(waiter).await.expect("promoted by the poll");
    assert_eq!(guard.turn_id(), b.id.to_string());
}

#[tokio::test]
async fn a_waiter_whose_row_changed_between_registering_and_its_first_wait_is_served_by_its_first_read(
) {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    w.bus.drop_notifications(true);
    let (a, b) = running_and_queued(&w, "room").await;
    // The previous turn's end (and its notify) happened before any waiter existed: nothing runs, B is queued.
    end_row(&w.pool, a.id).await;
    assert_eq!(state_of(&w.pool, b.id).await, TurnState::Queued);
    let guard = finished(spawn_wait(&w, &b))
        .await
        .expect("the first read promotes");
    assert_eq!(guard.turn_id(), b.id.to_string());
}

#[tokio::test]
async fn a_dead_dispatcher_costs_latency_only() {
    let _s = SERIAL.lock().await;
    let w = world(Duration::from_millis(300)).await;
    w.slots.abort_dispatchers();
    let (a, b) = running_and_queued(&w, "room").await;
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.passes() == 1 }).await;
    end_row(&w.pool, a.id).await;
    assert_eq!(
        finished(waiter)
            .await
            .expect("promoted by the poll")
            .turn_id(),
        b.id.to_string()
    );
}

#[tokio::test]
async fn a_flagged_queued_row_ends_cancelled_and_denies_cancelled_with_the_requester() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let admin = Uuid::new_v4();
    for (conversation, by) in [
        ("by-admin", Some(admin)),
        ("by-owner", Some(w.user)),
        ("by-none", None),
    ] {
        let (_a, b) = running_and_queued(&w, conversation).await;
        let mut tx = w.pool.begin().await.unwrap();
        turn::request_cancel_on(&mut tx, b.id, by).await.unwrap();
        tx.commit().await.unwrap();
        match finished(spawn_wait(&w, &b)).await {
            Err(Denied::Cancelled(c)) => assert_eq!(
                c,
                match (conversation, by) {
                    ("by-admin", _) => Canceller::Admin(PrincipalId(admin)),
                    ("by-owner", _) => Canceller::Principal(PrincipalId(w.user)),
                    _ => Canceller::Channel("c1".into()),
                },
                "{conversation}"
            ),
            other => panic!("{conversation}: {other:?}"),
        }
        let row = turn::get(&w.pool, b.id).await.unwrap().unwrap();
        assert_eq!(row.state, TurnState::Ended, "{conversation}");
        assert_eq!(row.end_reason, Some(EndReason::Cancelled), "{conversation}");
    }
}

#[tokio::test]
async fn a_row_taken_over_by_a_peer_denies_fenced_and_writes_nothing() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (a, b) = running_and_queued(&w, "room").await;
    // A peer claimed B (owner and execution changed); then the slot frees.
    sqlx::query("UPDATE turn SET owner_instance = $2, admitted_by = $2, execution = execution + 1 WHERE id = $1")
        .bind(b.id)
        .bind(OTHER)
        .execute(&w.pool)
        .await
        .unwrap();
    end_row(&w.pool, a.id).await;
    let before = turn::get(&w.pool, b.id).await.unwrap().unwrap();
    assert!(matches!(
        finished(spawn_wait(&w, &b)).await,
        Err(Denied::Fenced)
    ));
    let after = turn::get(&w.pool, b.id).await.unwrap().unwrap();
    assert_eq!(
        (after.state, after.owner_instance, after.execution),
        (before.state, OTHER, 1)
    );
    assert_eq!(after.state, TurnState::Queued, "nothing was written");
}

#[tokio::test]
async fn shutdown_denies_shutdown_and_leaves_the_row_queued() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (_a, b) = running_and_queued(&w, "room").await;
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.passes() == 1 }).await;
    w.control.shutdown();
    assert!(matches!(finished(waiter).await, Err(Denied::Shutdown)));
    assert_eq!(state_of(&w.pool, b.id).await, TurnState::Queued);
    assert_eq!(w.slots.waiting(), 0, "the waiter left the count");
    // and a wait that starts after the shutdown refuses at once
    assert!(matches!(
        finished(spawn_wait(&w, &b)).await,
        Err(Denied::Shutdown)
    ));
}

#[tokio::test]
async fn a_promoted_waiter_waits_for_the_local_slot_without_a_second_row() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (a, b) = running_and_queued(&w, "room").await;
    // A's guard is still held locally although its row is about to end.
    let held = match w.control.enter(key_of(&a), admission(&w, &a)) {
        kubeclaw_coordinator::turn::control::Entered::Running(g) => g,
        other => panic!("{other:?}"),
    };
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.waiting() == 1 }).await;
    end_row(&w.pool, a.id).await;
    until("B is promoted in the database", || async {
        state_of(&w.pool, b.id).await == TurnState::Running
    })
    .await;
    assert!(!waiter.is_finished(), "the local slot is still held");
    let unfinished: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM turn WHERE conversation_ref = 'room' AND state <> 'ended'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(unfinished, 1, "one row for the key, no second one");
    drop(held);
    let guard = finished(waiter)
        .await
        .expect("granted once the local slot is released");
    assert_eq!(guard.turn_id(), b.id.to_string());
}

#[tokio::test]
async fn a_flag_set_after_promotion_cancels_the_turn_through_the_gate() {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (a, b) = running_and_queued(&w, "room").await;
    end_row(&w.pool, a.id).await;
    let guard = finished(spawn_wait(&w, &b)).await.expect("promoted");
    let token = w
        .control
        .running_token(guard.turn_id())
        .expect("registered in memory");
    // No flag yet: the gate leaves the turn alone.
    w.slots.gate_flag(&w.control, guard.turn_id()).await;
    assert!(!token.is_cancelled());
    let mut tx = w.pool.begin().await.unwrap();
    turn::request_cancel_on(&mut tx, b.id, Some(w.user))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    w.slots.gate_flag(&w.control, guard.turn_id()).await;
    assert!(
        token.is_cancelled(),
        "the flag written after registration cancels the turn"
    );
}

/// The wiring keeps the stage's egress profiles handle: the admin state (whose handle the reload loop installs into) shares it, so an
/// install through the stage's handle is what every later admin decision reads. (`main` passes the same handle to the Kubernetes runner.)
#[tokio::test]
async fn the_wiring_shares_the_stage_egress_profiles_handle() {
    use kubeclaw_broker::{Catalog, KeyRing};
    use kubeclaw_coordinator::server::{build_wiring, Base, Externals};
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let mut cfg = server_world::config();
    cfg.database_url = url.clone();
    let handle = kubeclaw_coordinator::egress::EgressProfilesHandle::default();
    let wiring = build_wiring(
        Base {
            params: server_world::params(cfg),
            pool: pool.clone(),
            readiness: kubeclaw_coordinator::readiness::Readiness::new(
                kubeclaw_coordinator::readiness::CHECK_INTERVAL,
            ),
            singleton: None,
            replica: None,
            early_health: None,
            catalog: Catalog::default(),
            keyring: KeyRing::generate("k1"),
            egress_profiles: handle.clone(),
        },
        Externals {
            jobs: Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(
                Default::default(),
            )),
            token_reviewer: trusting(),
            llm: Arc::new(kubeclaw_coordinator::llm::FakeLlm::scripted(vec![])),
        },
    )
    .await
    .unwrap();
    let installed = Arc::new(
        kubeclaw_coordinator::egress::EgressProfiles::parse(
            &json!({"profiles": [{"name": "scan", "tools": [{"name": "t", "image": "i"}]}]})
                .to_string(),
        )
        .unwrap(),
    );
    handle.install(installed.clone());
    assert!(
        Arc::ptr_eq(&wiring.admin_state.egress_profiles.snapshot(), &installed),
        "one shared handle"
    );
}

#[tokio::test]
async fn build_components_creates_the_bus_before_the_turn_control() {
    use kubeclaw_broker::{Catalog, KeyRing};
    use kubeclaw_coordinator::config::CoordinatorMode;
    use kubeclaw_coordinator::replica::{open_instance_session, Replica};
    use kubeclaw_coordinator::server::{build_wiring, Base, Externals};
    let _s = SERIAL.lock().await;
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = g.connect(sqlx::postgres::PgPoolOptions::new()).await;
    let mut cfg = server_world::config();
    cfg.database_url = url.clone();
    cfg.signal_poll = HOUR;
    // Single mode: no waiter.
    let single = server_world::wiring(pool.clone(), cfg.clone(), Catalog::default(), trusting())
        .await
        .unwrap();
    assert!(single.turn_control.db_slots().is_none());
    // Active mode: the waiter exists and subscribed to the Wiring's own bus (a signal on it reaches the waiter's registry).
    let id = Uuid::new_v4();
    let session = open_instance_session(&url, id)
        .await
        .unwrap()
        .open_leader(&url)
        .await
        .unwrap();
    let replica = Replica::register(
        &pool,
        session.take().await.unwrap(),
        &cfg,
        CoordinatorMode::Active,
    )
    .await
    .unwrap();
    let wiring = build_wiring(
        Base {
            params: server_world::params(cfg),
            pool: pool.clone(),
            readiness: kubeclaw_coordinator::readiness::Readiness::new(
                kubeclaw_coordinator::readiness::CHECK_INTERVAL,
            ),
            singleton: None,
            replica: Some(replica),
            early_health: None,
            catalog: Catalog::default(),
            keyring: KeyRing::generate("k1"),
            egress_profiles: Default::default(),
        },
        Externals {
            jobs: Arc::new(kubeclaw_coordinator::jobs::FakeJobRunner::new(
                Default::default(),
            )),
            token_reviewer: trusting(),
            llm: Arc::new(kubeclaw_coordinator::llm::FakeLlm::scripted(vec![])),
        },
    )
    .await
    .unwrap();
    let slots = wiring
        .turn_control
        .db_slots()
        .expect("active mode has the waiter");
    let (trigger, shutdown) = Shutdown::channel();
    slots.start(shutdown);
    // The waiter's poll is 1 h (the config's `signal_poll`) and the Wiring's bus has no connection, so only a signal published on
    // THE WIRING'S bus can promote the row: the waiter shares it.
    let user = insert_user(&pool, "bob", None, "active").await;
    insert_channel(&pool, "c1", "none").await;
    let mut running = new_turn(user, "room");
    running.owner = wiring.replica.as_ref().unwrap().id();
    let mut queued = new_turn(user, "room");
    queued.owner = running.owner;
    queued.admitted_by = Some(running.owner);
    running.admitted_by = Some(running.owner);
    for r in [&running, &queued] {
        let mut tx = pool.begin().await.unwrap();
        admit_active(&mut tx, None, r, CAPS).await.unwrap();
        tx.commit().await.unwrap();
    }
    let owner = running.owner;
    let probe = slots.clone();
    let (slots, control) = (slots.clone(), wiring.turn_control.clone());
    let adm = Admission {
        turn_id: queued.id.to_string(),
        owner: Owner::new(PrincipalId(user), "n"),
        idempotency_key: None,
    };
    let key = key_of(&queued);
    let waiter = tokio::spawn(async move {
        slots
            .wait(&control, key, Fence::fresh(queued.id, owner), adm)
            .await
    });
    until("the first pass ran", || async { probe.passes() == 1 }).await;
    assert_eq!(
        wiring.turn_control.counts().queued,
        1,
        "the waiting row is in the queued gauge"
    );
    end_row(&pool, running.id).await;
    wiring
        .signal_bus
        .publish(Channel::Queue, &key_hash("c1", "room"));
    let guard = finished(waiter)
        .await
        .expect("promoted through the Wiring's bus");
    assert_eq!(guard.turn_id(), queued.id.to_string());
    drop((guard, trigger));
    if let Some(r) = wiring.replica {
        r.stop(&pool).await;
    }
}

#[tokio::test]
async fn a_cancel_while_waiting_for_the_local_slot_denies_cancelled_even_when_the_database_write_would_fail(
) {
    let _s = SERIAL.lock().await;
    let w = world(HOUR).await;
    let (a, b) = running_and_queued(&w, "room").await;
    let held = match w.control.enter(key_of(&a), admission(&w, &a)) {
        kubeclaw_coordinator::turn::control::Entered::Running(g) => g,
        other => panic!("{other:?}"),
    };
    let waiter = spawn_wait(&w, &b);
    until("the first pass ran", || async { w.slots.passes() == 1 }).await;
    end_row(&w.pool, a.id).await;
    until("B is promoted in the database", || async {
        state_of(&w.pool, b.id).await == TurnState::Running
    })
    .await;
    // Every database write fails from here on; the in-memory cancel of the waiting turn still reaches the caller.
    w.pool.close().await;
    let by = Canceller::Principal(PrincipalId(w.user));
    let report = w.control.cancel_for_owner(
        &key_of(&b),
        &Owner::new(PrincipalId(w.user), "native"),
        by.clone(),
    );
    assert_eq!(report.queued, 1);
    match finished(waiter).await {
        Err(Denied::Cancelled(c)) => assert_eq!(c, by),
        other => panic!("the user must get the cancelled outcome, not a silent drop: {other:?}"),
    }
    drop(held);
}
