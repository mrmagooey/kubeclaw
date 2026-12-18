//! Inbound admission through the database slot (HA R7 Task 4): two coordinator replicas on one database admit, queue, promote and
//! recover the messages of a conversation. Real Postgres, real signal buses, a model that holds every call until released. Races are
//! forced with `tokio::join!` and held locks (read through `pg_locks`), never with timing. Process-global metrics are serialised by
//! `SERIAL`.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::time::Duration;

use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload};
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery};
use kubeclaw_proto::channel::ConversationKind;
use kubeclaw_store::turn::{self as turn_store, NewTurn, TurnKind};
use kubeclaw_store::turn_slot::admission_key;
use slot_world::{error_code, until, Node, World, ALICE_NATIVE, BOB_NATIVE};
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ROOM: &str = "room";

fn id_of(turn: &str) -> Uuid {
    Uuid::parse_str(turn).unwrap()
}

async fn row_of(pool: &PgPool, id: Uuid) -> turn_store::TurnRow {
    turn_store::get(pool, id).await.unwrap().expect("row")
}

/// Polls until `id` reaches `state`.
async fn until_state(pool: &PgPool, id: Uuid, state: turn_store::TurnState) {
    until(&format!("{id} is {state:?}"), || async {
        row_of(pool, id).await.state == state
    })
    .await;
}

/// A `running` row of `conversation` that no turn of this process holds (a stale row, or a peer's).
fn foreign_running(user: Uuid, conversation: &str) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: String::new(),
        conversation_ref: conversation.into(),
        principal_id: user,
        conversation_id: None,
        source_ref: None,
        payload: None,
        owner: Uuid::new_v4(),
        lease: Duration::from_secs(60),
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

async fn end_row_sql(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// Polls until a statement of another backend is blocked on a lock.
async fn until_a_lock_wait(pool: &PgPool) {
    until("a backend waits for a lock", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_locks WHERE NOT granted")
            .fetch_one(pool)
            .await
            .unwrap()
            > 0
    })
    .await;
}

#[tokio::test]
async fn an_inbound_on_b_while_a_runs_the_conversation_is_queued_with_its_key_recorded_once() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let first = a.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    w.llm.wait_started(1).await;
    let second_start = {
        b.send(Node::inbound(ALICE_NATIVE, ROOM, "k2", "m2")).await;
        b.start_of("k2").await
    };
    assert!(second_start.queued, "B's Start says the message is queued");
    let second = id_of(&second_start.turn_id);
    w.wait_queued(ROOM, 1).await;
    let row = row_of(&w.pool, second).await;
    assert_eq!(row.state, turn_store::TurnState::Queued);
    assert_eq!(row.admitted_by, Some(b.id), "B's waiter holds the row");
    assert_eq!(row.owner_instance, b.id);
    assert_eq!(
        row_of(&w.pool, id_of(&first)).await.state,
        turn_store::TurnState::Running
    );
    assert_eq!(w.seen_count().await, 2, "each key is recorded exactly once");
    assert!(
        b.control.snapshot().is_empty(),
        "B's in-memory slot was never granted"
    );
    assert_eq!(
        b.control.counts().queued,
        1,
        "the gauge counts the database wait"
    );
    w.llm.release(2);
    assert!(b.end_of(&second_start.turn_id).await.error.is_none());
    assert!(a.end_of(&first).await.error.is_none());
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn two_inbounds_for_one_conversation_on_two_wirings_never_run_at_once() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let (x, y) = tokio::join!(
        a.say(ALICE_NATIVE, ROOM, "k1", "m1"),
        b.say(ALICE_NATIVE, ROOM, "k2", "m2")
    );
    // Exactly one runs, the other waits: checked at every step of the model.
    w.llm.wait_started(1).await;
    w.wait_queued(ROOM, 1).await;
    assert_eq!(w.running_rows(ROOM).await, 1);
    w.llm.release(1);
    w.llm.wait_started(2).await;
    assert_eq!(w.running_rows(ROOM).await, 1);
    w.llm.release(1);
    assert!(a.end_of(&x).await.error.is_none());
    assert!(b.end_of(&y).await.error.is_none());
    assert_eq!(w.running_rows(ROOM).await, 0);
    assert_eq!(
        w.llm.max_in_flight(),
        1,
        "the model never answered two at once"
    );
    assert_eq!(w.seen_count().await, 2);
}

#[tokio::test]
async fn queue_order_follows_queue_seq_across_replicas() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    a.say(ALICE_NATIVE, ROOM, "k1", "first-held").await;
    w.llm.wait_started(1).await;
    // Admitted one after the other across the replicas: A, B, A.
    a.say(ALICE_NATIVE, ROOM, "k2", "second").await;
    w.wait_queued(ROOM, 1).await;
    b.say(ALICE_NATIVE, ROOM, "k3", "third").await;
    w.wait_queued(ROOM, 2).await;
    a.say(ALICE_NATIVE, ROOM, "k4", "fourth").await;
    w.wait_queued(ROOM, 3).await;
    w.llm.release(4);
    w.llm.wait_started(4).await;
    until("every turn ended", || async {
        w.rows(ROOM).await.iter().all(|r| r.1 == "ended")
    })
    .await;
    let order = w.llm.started();
    for (i, text) in ["first-held", "second", "third", "fourth"]
        .iter()
        .enumerate()
    {
        assert!(order[i].contains(text), "start {i} is {text}: {order:?}");
    }
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn a_newcomer_does_not_pass_a_queued_head_across_replicas() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    a.say(ALICE_NATIVE, ROOM, "k1", "running").await;
    w.llm.wait_started(1).await;
    let head = id_of(&b.say(ALICE_NATIVE, ROOM, "k2", "head").await);
    w.wait_queued(ROOM, 1).await;
    // Hold the head's row lock: its promotion blocks, so the slot is free but the head is not promoted.
    let mut held = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM turn WHERE id = $1 FOR UPDATE")
        .bind(head)
        .fetch_one(&mut *held)
        .await
        .unwrap();
    w.llm.release(1);
    until("the first turn's row ended", || async {
        w.running_rows(ROOM).await == 0
    })
    .await;
    until_a_lock_wait(&w.pool).await;
    // A newcomer on A queues behind the head instead of taking the free slot.
    let newcomer_start = {
        a.send(Node::inbound(ALICE_NATIVE, ROOM, "k3", "newcomer"))
            .await;
        a.start_of("k3").await
    };
    assert!(newcomer_start.queued);
    w.wait_queued(ROOM, 2).await;
    assert_eq!(w.running_rows(ROOM).await, 0, "nobody took the free slot");
    assert_eq!(
        row_of(&w.pool, id_of(&newcomer_start.turn_id)).await.state,
        turn_store::TurnState::Queued
    );
    held.rollback().await.unwrap();
    w.llm.release(2);
    w.llm.wait_started(3).await;
    let order = w.llm.started();
    assert!(
        order[1].contains("head") && order[2].contains("newcomer"),
        "{order:?}"
    );
}

#[tokio::test]
async fn a_forced_unique_violation_demotes_to_queued_and_never_runs_without_a_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    // An uncommitted `running` row of the key: the admission sees none, tries its own insert and blocks on the unique index.
    let mut stale = foreign_running(w.alice, ROOM);
    stale.channel_instance_id = w.instance.clone();
    let mut raw = w.pool.begin().await.unwrap();
    assert_eq!(
        turn_store::insert_running(&mut raw, &stale).await.unwrap(),
        turn_store::InsertRunning::Inserted
    );
    let (turn, _) = tokio::join!(a.say(ALICE_NATIVE, ROOM, "k1", "m1"), async {
        until_a_lock_wait(&w.pool).await;
        raw.commit().await.unwrap();
    });
    let row = row_of(&w.pool, id_of(&turn)).await;
    assert_eq!(row.state, turn_store::TurnState::Queued, "demoted, not run");
    assert!(a.start_of("k1").await.queued);
    assert!(w.llm.started().is_empty(), "no turn started without a slot");
    assert_eq!(a.control.counts().running, 0);
    // The stale row ends: the queued message is promoted and runs.
    end_row_sql(&w.pool, stale.id).await;
    w.llm.release(1);
    assert!(a.end_of(&turn).await.error.is_none());
    assert_eq!(w.seen_count().await, 1);
}

#[tokio::test]
async fn a_timed_out_admission_lock_answers_busy_records_no_key_and_starts_nothing() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    // The admission lock is held past the 2 s lock timeout: the key is busy (not "identity unavailable"), and nothing is recorded.
    let mut held = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(admission_key(&w.instance, ROOM))
        .execute(&mut *held)
        .await
        .unwrap();
    let turn = a.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    let end = a.end_of(&turn).await;
    assert_eq!(
        error_code(&end).as_deref(),
        Some(kubeclaw_coordinator::channel::CONVERSATION_BUSY_CODE)
    );
    assert_eq!(w.seen_count().await, 0, "no dedupe key recorded");
    assert!(w.rows(ROOM).await.is_empty(), "no row");
    assert!(w.llm.started().is_empty(), "nothing started");
    held.rollback().await.unwrap();
    // The same message, redelivered with the lock free, is admitted normally.
    a.send(Node::inbound(ALICE_NATIVE, ROOM, "k1", "m1")).await;
    until("the redelivery's Start", || async { a.starts().len() == 2 }).await;
    let again = a.starts().pop().unwrap();
    assert!(!again.queued);
    w.llm.release(1);
    assert!(a.end_of(&again.turn_id).await.error.is_none());
    assert_eq!(w.seen_count().await, 1);
}

#[tokio::test]
async fn a_queue_full_or_owner_cap_refusal_answers_busy_and_records_no_key() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    a.say(ALICE_NATIVE, ROOM, "k0", "held").await;
    w.llm.wait_started(1).await;
    for (who, prefix) in [(ALICE_NATIVE, "a"), (BOB_NATIVE, "b")] {
        for n in 0..4 {
            a.say(who, ROOM, &format!("{prefix}{n}"), "queued").await;
        }
    }
    w.wait_queued(ROOM, 8).await;
    let seen = w.seen_count().await;
    assert_eq!(seen, 9);
    // The owner's fifth message is refused by the owner cap, then (the key full) by the queue cap.
    let refused = a.say(ALICE_NATIVE, ROOM, "a-over", "over").await;
    let end = a.end_of(&refused).await;
    assert_eq!(
        error_code(&end).as_deref(),
        Some(kubeclaw_coordinator::channel::CONVERSATION_BUSY_CODE)
    );
    let refused = a.say(BOB_NATIVE, ROOM, "b-over", "over").await;
    let end = a.end_of(&refused).await;
    assert_eq!(
        error_code(&end).as_deref(),
        Some(kubeclaw_coordinator::channel::CONVERSATION_BUSY_CODE)
    );
    assert_eq!(w.seen_count().await, seen, "a refusal records no key");
    assert!(w.rows(ROOM).await.iter().all(|r| r.0 != id_of(&refused)));
}

fn queued_payload(user: Uuid, text: &str, hash: &str) -> InboundTurnPayload {
    InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: text.to_string(),
        attachments: vec![],
        weak_sender: None,
        direct: true,
        native_identity: ALICE_NATIVE.to_string(),
        conversation_kind: ConversationKind::Direct as i32,
        native_message_id: String::new(),
        claim: true,
        verified_hash: hash.to_string(),
    }
}

/// A `queued` inbound row of a dead owner (lapsed lease), `age_secs` old.
async fn seed_dead_queued(w: &World, text: &str, age_secs: f64) -> Uuid {
    let (id, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let hash = kubeclaw_store::registry::hash_credential(&w.cred);
    let mut row = inbound_row(
        dead,
        id,
        &w.instance,
        ROOM,
        w.alice,
        &queued_payload(w.alice, text, &hash),
    );
    row.admitted_by = Some(dead);
    let mut tx = w.pool.begin().await.unwrap();
    kubeclaw_store::turn_slot::admit_active(
        &mut tx,
        None,
        &row,
        kubeclaw_store::turn_slot::Caps {
            per_key: 8,
            per_owner: 4,
            force_queued: false,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds', created_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(age_secs)
        .execute(&w.pool)
        .await
        .unwrap();
    id
}

/// A live `running` row of the key that holds the slot (a peer's turn).
async fn hold_slot(w: &World) -> Uuid {
    let mut held = foreign_running(w.alice, ROOM);
    held.channel_instance_id = w.instance.clone();
    w.register_alive(held.owner).await;
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &held).await.unwrap();
    held.id
}

#[tokio::test]
async fn a_recovered_queued_row_waits_on_the_database_slot_in_queue_seq_order() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    let holder = hold_slot(&w).await;
    // Admitted r1, r2, r3 (queue_seq order); the oldest by age is r3, so recovery claims them in reverse.
    let ids = [
        seed_dead_queued(&w, "r1", 10.0).await,
        seed_dead_queued(&w, "r2", 20.0).await,
        seed_dead_queued(&w, "r3", 30.0).await,
    ];
    let rec = Recovery::new(a.deps.clone(), a.sink.clone(), Duration::from_secs(3600));
    recover_pass(&rec).await.unwrap();
    for id in ids {
        let row = row_of(&w.pool, id).await;
        assert_eq!(
            row.state,
            turn_store::TurnState::Queued,
            "waits for the slot"
        );
        assert_eq!(row.owner_instance, a.id);
        assert_eq!(row.admitted_by, Some(a.id));
    }
    let slots = a.slots.clone().unwrap();
    until("the three recovered rows wait in the database", || async {
        slots.waiting() == 3
    })
    .await;
    assert!(w.llm.started().is_empty());
    end_row_sql(&w.pool, holder).await;
    w.llm.release(3);
    w.llm.wait_started(3).await;
    until("every recovered turn ended", || async {
        let mut ended = true;
        for id in ids {
            ended &= row_of(&w.pool, id).await.state == turn_store::TurnState::Ended;
        }
        ended
    })
    .await;
    let order = w.llm.started();
    for (i, text) in ["r1", "r2", "r3"].iter().enumerate() {
        assert!(order[i].contains(text), "start {i} is {text}: {order:?}");
    }
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn a_queued_row_whose_admitter_is_fenced_by_a_takeover_runs_exactly_once() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    // A is alive but frozen (only its row's lease lapses): recovery may claim that row and nothing else of A's.
    w.register_alive(a.id).await;
    a.say(ALICE_NATIVE, ROOM, "k1", "held").await;
    w.llm.wait_started(1).await;
    let queued_start = {
        a.send(Node::inbound(ALICE_NATIVE, ROOM, "k2", "once"))
            .await;
        a.start_of("k2").await
    };
    let queued = id_of(&queued_start.turn_id);
    w.wait_queued(ROOM, 1).await;
    let a_slots = a.slots.clone().unwrap();
    until("A's waiter ran its first pass", || async {
        a_slots.passes() >= 1
    })
    .await;
    // A freezes (its lease lapses); B's recovery claims the row, which bumps its execution and makes A's promotion stale.
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds' WHERE id = $1")
        .bind(queued)
        .execute(&w.pool)
        .await
        .unwrap();
    let rec = Recovery::new(b.deps.clone(), b.sink.clone(), Duration::from_secs(3600));
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 0, "only the queued row was claimed");
    let claimed = row_of(&w.pool, queued).await;
    assert_eq!(claimed.owner_instance, b.id);
    assert_eq!(claimed.admitted_by, Some(b.id));
    assert_eq!(claimed.execution, 1);
    until("A's waiter saw the takeover and gave up", || async {
        a_slots.waiting() == 0
    })
    .await;
    assert_eq!(
        row_of(&w.pool, queued).await.state,
        turn_store::TurnState::Queued,
        "the stale waiter wrote nothing"
    );
    // The slot frees: B runs the row, once.
    w.llm.release(2);
    until_state(&w.pool, queued, turn_store::TurnState::Ended).await;
    let ran = w
        .llm
        .started()
        .iter()
        .filter(|t| t.contains("once"))
        .count();
    assert_eq!(ran, 1, "the message ran exactly once");
    let ends = |n: &Node| {
        n.ends()
            .iter()
            .filter(|e| e.turn_id == queued_start.turn_id)
            .count()
    };
    assert_eq!(ends(&a) + ends(&b), 1, "one End in all");
    assert_eq!(ends(&a), 0, "the fenced admitter sent none");
}

#[tokio::test]
async fn single_mode_slot_conflict_stays_key_only() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(false).await;
    // A stale `running` row of a not-yet-recovered dead owner holds the unique index; the in-memory slot is free.
    let mut stale = foreign_running(w.alice, ROOM);
    stale.channel_instance_id = w.instance.clone();
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &stale).await.unwrap();
    drop(conn);
    let turn = a.say(ALICE_NATIVE, ROOM, "k1", "m1").await;
    w.llm.wait_started(1).await;
    assert_eq!(w.seen_count().await, 1, "the key is recorded");
    assert!(
        w.rows(ROOM).await.iter().all(|r| r.0 != id_of(&turn)),
        "the turn runs without a durable record"
    );
    w.llm.release(1);
    assert!(a.end_of(&turn).await.error.is_none());
}

#[tokio::test]
async fn a_row_granted_while_a_local_turn_still_holds_the_slot_waits_for_it_and_runs() {
    use kubeclaw_coordinator::turn::control::{Admission, Entered, Owner, SlotKey};
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    // A local turn whose row is already gone but whose in-memory slot is not released yet.
    let held = match a.control.enter(
        SlotKey::new(&w.instance, ROOM),
        Admission {
            turn_id: Uuid::new_v4().to_string(),
            owner: Owner::new(kubeclaw_store::PrincipalId(w.alice), ALICE_NATIVE),
            idempotency_key: None,
        },
    ) {
        Entered::Running(g) => g,
        other => panic!("{other:?}"),
    };
    a.send(Node::inbound(ALICE_NATIVE, ROOM, "k1", "m1")).await;
    let start = a.start_of("k1").await;
    assert!(start.queued, "it waits for the local slot");
    let id = id_of(&start.turn_id);
    assert_eq!(
        row_of(&w.pool, id).await.state,
        turn_store::TurnState::Running
    );
    assert!(w.llm.started().is_empty());
    drop(held);
    w.llm.release(1);
    assert!(a.end_of(&start.turn_id).await.error.is_none());
    assert_eq!(w.llm.started().len(), 1);
}

#[tokio::test]
async fn a_shutdown_between_the_database_grant_and_the_local_slot_releases_the_row_and_the_key() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    let mut held = w.pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(admission_key(&w.instance, ROOM))
        .execute(&mut *held)
        .await
        .unwrap();
    let (turn, _) = tokio::join!(a.say(ALICE_NATIVE, ROOM, "k1", "m1"), async {
        until_a_lock_wait(&w.pool).await;
        a.control.shutdown();
        held.rollback().await.unwrap();
    });
    let end = a.end_of(&turn).await;
    assert!(
        end.error.is_some(),
        "the shutdown answers with an error End"
    );
    assert_eq!(w.seen_count().await, 0, "the dedupe key is released");
    assert!(
        w.rows(ROOM).await.iter().all(|r| r.1 == "ended"),
        "no unfinished row is left: {:?}",
        w.rows(ROOM).await
    );
    assert!(w.llm.started().is_empty());
}

#[tokio::test]
async fn a_panicking_turn_followed_by_a_fast_inbound_for_the_same_key_queues_or_runs_and_never_errors(
) {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    w.llm.panic_next();
    let first = a.say(ALICE_NATIVE, ROOM, "k1", "boom").await;
    let end = a.end_of(&first).await;
    assert!(end.error.is_some(), "the panicked turn ends with an error");
    // Straight away, while the panicked turn's row may still be ending asynchronously.
    let second = a.say(ALICE_NATIVE, ROOM, "k2", "after").await;
    w.llm.release(1);
    let end = a.end_of(&second).await;
    assert!(
        end.error.is_none(),
        "the next message is not refused: {end:?}"
    );
}
