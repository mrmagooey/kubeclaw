//! `/stop` as row flags, and the cancel flags of queued rows (HA R7 Task 4): a stop on one replica flags the owner's running and queued
//! turns on every replica; an owner's poll leaves a queued row to its waiter. Real Postgres and signal buses; the model holds every
//! call until released. Process-global metrics are serialised by `SERIAL`.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::time::Duration;

use kubeclaw_coordinator::turn::cancel_poll;
use kubeclaw_store::turn as turn_store;
use slot_world::{error_code, until, World, ALICE_NATIVE, BOB_NATIVE};
use sqlx::PgPool;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ROOM: &str = "room";
const CANCELLED: &str = "turn_cancelled";

fn id_of(turn: &str) -> Uuid {
    Uuid::parse_str(turn).unwrap()
}

async fn row_of(pool: &PgPool, id: Uuid) -> turn_store::TurnRow {
    turn_store::get(pool, id).await.unwrap().expect("row")
}

async fn flagged(pool: &PgPool, id: Uuid) -> bool {
    row_of(pool, id).await.cancel_requested_at.is_some()
}

#[tokio::test]
async fn stop_on_b_cancels_the_owners_running_and_queued_turns_on_a_and_not_another_owners() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let running = a.say(ALICE_NATIVE, ROOM, "k1", "alice-running").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "alice-queued").await;
    let bobs = a.say(BOB_NATIVE, ROOM, "k3", "bob-queued").await;
    w.wait_queued(ROOM, 2).await;
    // B has no turn of the conversation: its own cancel finds nothing, the row flags carry the stop.
    let stop = b.stop(ALICE_NATIVE, ROOM, "ks").await;
    let end = b.end_of(&stop).await;
    assert!(end.error.is_none(), "the stop is acknowledged: {end:?}");
    assert!(flagged(&w.pool, id_of(&running)).await);
    assert!(flagged(&w.pool, id_of(&queued)).await);
    assert!(
        !flagged(&w.pool, id_of(&bobs)).await,
        "another owner's turn is not flagged"
    );
    // The owner's side applies the flags: the cancel poll cancels the running turn, its waiter ends the queued row.
    assert_eq!(
        cancel_poll::pass(&w.pool, a.id, &a.control).await.unwrap(),
        1
    );
    for turn in [&running, &queued] {
        let end = a.end_of(turn).await;
        assert_eq!(error_code(&end).as_deref(), Some(CANCELLED), "{turn}");
    }
    // An owner's stop is audited as the owner's own cancel (`invoke`), whichever replica the turn runs on and whether it ran or queued.
    for turn in [&running, &queued] {
        until("the cancel is audited", || async {
            sqlx::query_scalar::<_, String>("SELECT verb FROM authz_audit WHERE resource = $1")
                .bind(format!("turn:{turn}"))
                .fetch_optional(&w.pool)
                .await
                .unwrap()
                .as_deref()
                == Some("invoke")
        })
        .await;
    }
    // Bob's message is next in line and runs.
    w.llm.release(2);
    assert!(a.end_of(&bobs).await.error.is_none());
    assert_eq!(
        row_of(&w.pool, id_of(&bobs)).await.end_reason,
        Some(turn_store::EndReason::Completed)
    );
}

#[tokio::test]
async fn an_anonymous_stop_cannot_cancel_another_anonymous_subjects_turn_on_another_replica() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    // Two unlinked identities: both are the one anonymous principal, told apart by their subject.
    let first = a.say("anon-1", ROOM, "k1", "anon-1-running").await;
    w.llm.wait_started(1).await;
    let second = a.say("anon-2", ROOM, "k2", "anon-2-queued").await;
    w.wait_queued(ROOM, 1).await;
    // A third stranger has nothing to stop: nothing is flagged, nothing is acknowledged.
    let nothing = b.stop("anon-3", ROOM, "ks3").await;
    let end = b.end_of(&nothing).await;
    assert_eq!(
        error_code(&end).as_deref(),
        Some(kubeclaw_coordinator::channel::NOTHING_TO_CANCEL_CODE)
    );
    assert!(!flagged(&w.pool, id_of(&first)).await);
    assert!(!flagged(&w.pool, id_of(&second)).await);
    // anon-2's stop flags anon-2's turn only.
    let stop = b.stop("anon-2", ROOM, "ks2").await;
    assert!(b.end_of(&stop).await.error.is_none());
    assert!(flagged(&w.pool, id_of(&second)).await);
    assert!(
        !flagged(&w.pool, id_of(&first)).await,
        "anon-1's running turn on A is not flagged by anon-2"
    );
    let end = a.end_of(&second).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED));
    w.llm.release(1);
    assert!(a.end_of(&first).await.error.is_none());
}

#[tokio::test]
async fn cancel_poll_leaves_queued_rows_to_their_waiters() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    // A long poll and dropped notifications: the waiter wakes only when told to, so the pass runs first.
    let a = w.node_with_poll(true, Duration::from_secs(3600)).await;
    a.bus.drop_notifications(true);
    a.say(ALICE_NATIVE, ROOM, "k1", "held").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "queued").await;
    w.wait_queued(ROOM, 1).await;
    let slots = a.slots.clone().unwrap();
    until("the waiter's first pass", || async { slots.passes() >= 1 }).await;
    turn_store::request_cancel(&w.pool, id_of(&queued), w.bob)
        .await
        .unwrap();
    assert_eq!(
        cancel_poll::pass(&w.pool, a.id, &a.control).await.unwrap(),
        0,
        "the pass leaves a queued row to its waiter"
    );
    let row = row_of(&w.pool, id_of(&queued)).await;
    assert_eq!(
        row.state,
        turn_store::TurnState::Queued,
        "the pass wrote nothing"
    );
    // The waiter, woken, ends the row with its End and an audit row.
    slots.wake_all();
    let end = a.end_of(&queued).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED));
    let row = row_of(&w.pool, id_of(&queued)).await;
    assert_eq!(row.end_reason, Some(turn_store::EndReason::Cancelled));
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("turn:{queued}"))
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(audits, 1);
}

#[tokio::test]
async fn an_admin_cancel_of_a_queued_turn_on_another_replica_ends_it_cancelled_with_an_audit_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, _b) = (w.node(true).await, w.node(true).await);
    a.say(ALICE_NATIVE, ROOM, "k1", "held").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "queued").await;
    w.wait_queued(ROOM, 1).await;
    // The admin route on a replica that does not know the turn flags its row (`cancel_remote`).
    turn_store::request_cancel(&w.pool, id_of(&queued), w.bob)
        .await
        .unwrap();
    let end = a.end_of(&queued).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED));
    let row = row_of(&w.pool, id_of(&queued)).await;
    assert_eq!(row.end_reason, Some(turn_store::EndReason::Cancelled));
    let (verb, principal): (String, Option<Uuid>) =
        sqlx::query_as("SELECT verb, principal FROM authz_audit WHERE resource = $1")
            .bind(format!("turn:{queued}"))
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((verb.as_str(), principal), ("admin", Some(w.bob)));
    // The running turn is untouched.
    assert_eq!(w.running_rows(ROOM).await, 1);
}

#[tokio::test]
async fn single_mode_stop_flags_rows_and_the_reply_is_unchanged() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(false).await;
    // Nothing to stop: the same error as always, and nothing flagged.
    let nothing = a.stop(ALICE_NATIVE, ROOM, "ks0").await;
    let end = a.end_of(&nothing).await;
    assert_eq!(
        error_code(&end).as_deref(),
        Some(kubeclaw_coordinator::channel::NOTHING_TO_CANCEL_CODE)
    );
    let running = a.say(ALICE_NATIVE, ROOM, "k1", "running").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "queued").await;
    w.wait_queued(ROOM, 1).await;
    let stop = a.stop(ALICE_NATIVE, ROOM, "ks1").await;
    let end = a.end_of(&stop).await;
    assert!(end.error.is_none(), "acknowledged as before: {end:?}");
    // The in-memory cancel ends both turns; the rows carry the flags as well, by the owner.
    for turn in [&running, &queued] {
        let end = a.end_of(turn).await;
        assert_eq!(error_code(&end).as_deref(), Some(CANCELLED), "{turn}");
        let row = row_of(&w.pool, id_of(turn)).await;
        assert_eq!(row.cancel_requested_by, Some(w.alice), "{turn}");
        assert!(row.cancel_requested_at.is_some());
    }
}
