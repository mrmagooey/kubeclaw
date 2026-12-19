//! Maintenance slots, conversation delete and principal erase as row flags (HA R7 Task 6): two coordinator replicas on one database.
//! Real Postgres, real signal buses, a model that holds every call until released. Races are forced with `tokio::join!`, held
//! locks (read through `pg_locks`) and held row locks, never with timing. The process-global metrics are serialised by `SERIAL`.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::delete::{acquire_slot, delete_conversation};
use kubeclaw_coordinator::channel::history::INSTANCE_HEADER;
use kubeclaw_coordinator::principal_erase::{erase_principal, EraseActor, EraseDeps, EraseError};
use kubeclaw_coordinator::retention::{
    run_conversation_pass, ConversationOptions, ConversationReport,
};
use kubeclaw_coordinator::secrets::writer::UnconfiguredSecretWriter;
use kubeclaw_coordinator::turn::cancel_poll;
use kubeclaw_coordinator::turn::control::{Canceller, SlotKey};
use kubeclaw_coordinator::turn::maintenance;
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery};
use kubeclaw_proto::channel::DeleteConversationRequest;
use kubeclaw_store::conversation::{append_message, claim_or_load, Claimed};
use kubeclaw_store::turn::{self as turn_store, NewTurn, TurnKind};
use kubeclaw_store::turn_slot::{admit_active, try_lock_admission, Admit, Caps};
use kubeclaw_store::PrincipalId;
use serde_json::json;
use slot_world::{error_code, until, Node, World, ALICE_NATIVE};
use sqlx::PgPool;
use tonic::metadata::MetadataValue;
use tonic::{Code, Request};
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ROOM: &str = "room";
const CANCELLED: &str = "turn_cancelled";
const POLL: Duration = Duration::from_millis(50);

fn id_of(turn: &str) -> Uuid {
    Uuid::parse_str(turn).unwrap()
}

/// Runs the owner's cancel poll of `node` every 50 ms until dropped (the production loop is not part of a `Node`).
struct CancelPoller(tokio::task::JoinHandle<()>);

impl CancelPoller {
    fn start(w: &World, node: &Node) -> CancelPoller {
        let (pool, id, control) = (w.pool.clone(), node.id, node.control.clone());
        CancelPoller(tokio::spawn(async move {
            loop {
                let _ = cancel_poll::pass(&pool, id, &control).await;
                tokio::time::sleep(POLL).await;
            }
        }))
    }
}

impl Drop for CancelPoller {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `DeleteConversation` of `ROOM` through `node`'s deps, as the channel service answers it.
async fn delete(node: &Node, w: &World, busy_wait: Duration) -> Result<(), Code> {
    let mut req = Request::new(DeleteConversationRequest {
        conversation_ref: ROOM.to_string(),
    });
    req.metadata_mut().insert(
        INSTANCE_HEADER,
        MetadataValue::try_from(w.instance.as_str()).unwrap(),
    );
    req.metadata_mut().insert(
        CRED_HEADER,
        MetadataValue::try_from(w.cred.as_str()).unwrap(),
    );
    delete_conversation(&node.deps, busy_wait, req)
        .await
        .map(|_| ())
        .map_err(|s| s.code())
}

/// A conversation of `ROOM` exists and nothing runs: one message answered to the end.
async fn seed_conversation(w: &World, a: &Node) {
    let turn = a.say(ALICE_NATIVE, ROOM, "k0", "first").await;
    w.llm.release(1);
    assert!(a.end_of(&turn).await.error.is_none());
    until("the first row ended", || async {
        w.running_rows(ROOM).await == 0
    })
    .await;
}

async fn conversation_ids(w: &World, conversation: &str) -> Vec<Uuid> {
    sqlx::query_scalar(
        "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&w.instance)
    .bind(conversation)
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

async fn maintenance_rows(pool: &PgPool) -> Vec<(String, Uuid, Option<String>, String, Uuid)> {
    sqlx::query_as(
        "SELECT kind::text, owner_instance, source_ref, state::text, principal_id FROM turn WHERE kind = 'maintenance' ORDER BY created_at",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Polls until `n` lock waits are blocked.
async fn until_blocked(pool: &PgPool, n: i64) {
    until(&format!("{n} backends wait for a lock"), || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pg_locks WHERE NOT granted")
            .fetch_one(pool)
            .await
            .unwrap()
            >= n
    })
    .await;
}

/// A `running` row of the key held by a peer that never ends it (nothing of this process knows it).
async fn peer_running(w: &World) -> Uuid {
    let mut row = peer_row(w, "running");
    w.register_alive(row.owner).await;
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
    row.admitted_by = None;
    row.id
}

fn peer_row(w: &World, _what: &str) -> NewTurn {
    NewTurn {
        id: Uuid::new_v4(),
        kind: TurnKind::Inbound,
        channel_instance_id: w.instance.clone(),
        conversation_ref: ROOM.into(),
        principal_id: w.alice,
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

async fn end_sql(pool: &PgPool, id: Uuid) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn delete_on_b_flags_and_cancels_a_running_and_a_queued_turn_on_a_then_erases() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let _poll = CancelPoller::start(&w, &a);
    let running = a.say(ALICE_NATIVE, ROOM, "k1", "running").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "queued").await;
    w.wait_queued(ROOM, 1).await;
    delete(&b, &w, Duration::from_secs(10)).await.unwrap();
    for turn in [&running, &queued] {
        let end = a.end_of(turn).await;
        assert_eq!(error_code(&end).as_deref(), Some(CANCELLED), "{turn}");
    }
    assert!(
        w.rows(ROOM).await.is_empty(),
        "no turn row of the key remains"
    );
    assert!(
        conversation_ids(&w, ROOM).await.is_empty(),
        "the conversation is gone"
    );
    assert_eq!(w.llm.started().len(), 1, "the queued message never ran");
    assert!(maintenance_rows(&w.pool).await.is_empty());
}

#[tokio::test]
async fn a_maintenance_row_is_running_during_the_erase_and_gone_after() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    seed_conversation(&w, &a).await;
    let key = SlotKey::new(&w.instance, ROOM);
    let slot = acquire_slot(
        &b.control,
        &w.pool,
        &key,
        Canceller::Channel(w.instance.clone()),
        "delete",
        Duration::from_secs(10),
        POLL,
    )
    .await
    .expect("the slot is free");
    let rows = maintenance_rows(&w.pool).await;
    assert_eq!(rows.len(), 1);
    let (kind, owner, source, state, principal) = &rows[0];
    assert_eq!((kind.as_str(), state.as_str()), ("maintenance", "running"));
    assert_eq!((*owner, source.as_deref()), (b.id, Some("delete")));
    assert_eq!(*principal, kubeclaw_store::ANONYMOUS_PRINCIPAL);
    assert_eq!(
        Some(rows_id(&w).await),
        slot.row_id(),
        "the row id is the in-memory turn id"
    );
    assert!(b.control.is_live(&slot.row_id().unwrap().to_string()));
    // A peer's holder sees the key taken, in memory or not.
    assert!(maintenance::acquire(&a.control, &key, "retention", true)
        .await
        .is_none());
    kubeclaw_store::conversation::erase(&w.pool, &w.instance, ROOM)
        .await
        .unwrap()
        .expect("erased");
    assert!(
        maintenance_rows(&w.pool).await.is_empty(),
        "the erase took the row with the rest"
    );
    slot.finish().await;
    assert!(w.rows(ROOM).await.is_empty());
}

async fn rows_id(w: &World) -> Uuid {
    sqlx::query_scalar("SELECT id FROM turn WHERE kind = 'maintenance'")
        .fetch_one(&w.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_message_admitted_during_a_delete_queues_behind_the_maintenance_row_and_runs_after_the_erase(
) {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    seed_conversation(&w, &a).await;
    let old = conversation_ids(&w, ROOM).await;
    let key = SlotKey::new(&w.instance, ROOM);
    let slot = acquire_slot(
        &b.control,
        &w.pool,
        &key,
        Canceller::Channel(w.instance.clone()),
        "delete",
        Duration::from_secs(10),
        POLL,
    )
    .await
    .expect("the slot is free");
    let start = {
        a.send(Node::inbound(ALICE_NATIVE, ROOM, "k1", "after"))
            .await;
        a.start_of("k1").await
    };
    assert!(
        start.queued,
        "the message queues behind the maintenance row"
    );
    w.wait_queued(ROOM, 1).await;
    assert_eq!(
        w.llm.started().len(),
        1,
        "nothing ran while the holder had the slot"
    );
    kubeclaw_store::conversation::erase(&w.pool, &w.instance, ROOM)
        .await
        .unwrap()
        .expect("erased");
    assert_eq!(
        w.count("SELECT count(*) FROM turn WHERE state = 'queued'")
            .await,
        1,
        "the queued message survives the erase"
    );
    slot.finish().await;
    w.llm.release(1);
    w.llm.wait_started(2).await;
    assert!(a.end_of(&start.turn_id).await.error.is_none());
    let fresh = conversation_ids(&w, ROOM).await;
    assert_eq!(fresh.len(), 1);
    assert!(!old.contains(&fresh[0]), "it ran on a fresh conversation");
}

#[tokio::test]
async fn a_delete_racing_an_admit_never_leaves_an_unflagged_older_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let _poll = CancelPoller::start(&w, &a);
    let running = a.say(ALICE_NATIVE, ROOM, "k1", "running").await;
    w.llm.wait_started(1).await;
    // The admission lock is held: the admit of k2 waits for it first, the delete's flag second (a lock's waiters are served in order).
    let mut held = w.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, &w.instance, ROOM)
        .await
        .unwrap());
    a.send(Node::inbound(ALICE_NATIVE, ROOM, "k2", "older"))
        .await;
    until_blocked(&w.pool, 1).await;
    let (deps, instance, cred) = (b.deps.clone(), w.instance.clone(), w.cred.clone());
    let deleter = tokio::spawn(async move {
        let mut req = Request::new(DeleteConversationRequest {
            conversation_ref: ROOM.to_string(),
        });
        req.metadata_mut().insert(
            INSTANCE_HEADER,
            MetadataValue::try_from(instance.as_str()).unwrap(),
        );
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from(cred.as_str()).unwrap());
        delete_conversation(&deps, Duration::from_secs(10), req)
            .await
            .map(|_| ())
            .map_err(|s| s.code())
    });
    until_blocked(&w.pool, 2).await;
    held.rollback().await.unwrap();
    deleter.await.unwrap().unwrap();
    let older = a.start_of("k2").await.turn_id;
    for turn in [&running, &older] {
        assert_eq!(
            error_code(&a.end_of(turn).await).as_deref(),
            Some(CANCELLED),
            "{turn}"
        );
    }
    assert!(w.rows(ROOM).await.is_empty());
    // The later message runs on a fresh conversation.
    let later = a.say(ALICE_NATIVE, ROOM, "k3", "later").await;
    w.llm.release(1);
    assert!(a.end_of(&later).await.error.is_none());
}

#[tokio::test]
async fn a_delete_that_cannot_get_the_slot_answers_aborted_at_the_busy_wait() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let b = w.node(true).await;
    let peer = peer_running(&w).await;
    let started = std::time::Instant::now();
    let err = delete(&b, &w, Duration::from_millis(600))
        .await
        .unwrap_err();
    assert_eq!(err, Code::Aborted);
    assert!(started.elapsed() >= Duration::from_millis(600));
    let row = turn_store::get(&w.pool, peer).await.unwrap().unwrap();
    assert!(
        row.cancel_requested_at.is_some(),
        "the peer's row was flagged"
    );
    assert_eq!(row.state, turn_store::TurnState::Running);
    assert!(
        maintenance_rows(&w.pool).await.is_empty(),
        "nothing was left behind"
    );
    // The refused holder released the in-memory slot as well.
    let key = SlotKey::new(&w.instance, ROOM);
    end_sql(&w.pool, peer).await;
    let slot = maintenance::acquire(&b.control, &key, "retention", true).await;
    assert!(slot.is_some());
}

/// Alice has a running and a queued turn on A; B erases her. Without the owner's cancel poll the erase times out busy with the rows
/// flagged by `actor`; with it the erase completes and A sends both Ends.
async fn erase_flags_every_replica(w: &World, actor: EraseActor, flagger: Uuid) {
    let (a, b) = (w.node(true).await, w.node(true).await);
    let running = a.say(ALICE_NATIVE, ROOM, "k1", "running").await;
    w.llm.wait_started(1).await;
    let queued = a.say(ALICE_NATIVE, ROOM, "k2", "queued").await;
    w.wait_queued(ROOM, 1).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(w.alice)
        .execute(&w.pool)
        .await
        .unwrap();
    let deps = EraseDeps {
        pool: w.pool.clone(),
        turns: b.control.clone(),
        jobs: None,
        secret_writer: Arc::new(UnconfiguredSecretWriter),
        busy_wait: Duration::from_millis(700),
        request_conversation: None,
    };
    let busy = erase_principal(&deps, PrincipalId(w.alice), actor).await;
    assert!(
        matches!(busy, Err(EraseError::ConversationBusy)),
        "{busy:?}"
    );
    for turn in [&running, &queued] {
        let row = turn_store::get(&w.pool, id_of(turn))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cancel_requested_by, Some(flagger), "{turn}");
    }
    let _poll = CancelPoller::start(w, &a);
    let deps = EraseDeps {
        busy_wait: Duration::from_secs(10),
        ..deps
    };
    let report = erase_principal(&deps, PrincipalId(w.alice), actor)
        .await
        .unwrap();
    assert_eq!(report.conversations_erased, 1);
    for turn in [&running, &queued] {
        assert_eq!(
            error_code(&a.end_of(turn).await).as_deref(),
            Some(CANCELLED),
            "{turn}"
        );
    }
    assert!(w.rows(ROOM).await.is_empty());
}

#[tokio::test]
async fn erase_flags_the_principals_turns_on_every_replica_and_waits_for_them() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    erase_flags_every_replica(&w, EraseActor::Admin(PrincipalId(w.bob)), w.bob).await;
}

#[tokio::test]
async fn a_self_erase_flags_with_the_users_own_id() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    erase_flags_every_replica(&w, EraseActor::SelfErase(PrincipalId(w.alice)), w.alice).await;
}

async fn old_conversation(w: &World, conversation: &str, with_orphan: bool) -> Uuid {
    let Claimed::Owned(row) = claim_or_load(&w.pool, &w.instance, conversation, w.alice, false)
        .await
        .unwrap()
    else {
        panic!("owned")
    };
    let id = row.id;
    for (role, content) in [
        ("user", json!([{"type": "text", "text": "hello"}])),
        ("assistant", json!([{"type": "text", "text": "hi"}])),
    ] {
        append_message(&w.pool, id, role, &content, None)
            .await
            .unwrap();
    }
    if with_orphan {
        append_message(
            &w.pool,
            id,
            "assistant",
            &json!([{"type": "tool_use", "id": "tu-1", "name": "mail__send", "input": {}}]),
            None,
        )
        .await
        .unwrap();
    }
    sqlx::query("UPDATE conversation SET created_at = now() - interval '100 days' WHERE id = $1")
        .bind(id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE message SET created_at = now() - interval '99 days' WHERE conversation_id = $1",
    )
    .bind(id.0)
    .execute(&w.pool)
    .await
    .unwrap();
    id.0
}

async fn retention(node: &Node) -> ConversationReport {
    run_conversation_pass(&node.deps, 30, ConversationOptions::PRODUCTION, &|| false).await
}

async fn exists(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM conversation WHERE id = $1)")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn retention_skips_a_conversation_with_a_running_or_queued_row_on_any_replica() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    let conv = old_conversation(&w, ROOM, false).await;
    // A peer's running row.
    let running = peer_running(&w).await;
    let r = retention(&a).await;
    assert_eq!((r.erased, r.busy), (0, 1), "{r:?}");
    // Only a queued row of a peer remains: the holder needs the key empty.
    let mut queued = peer_row(&w, "queued");
    queued.admitted_by = Some(queued.owner);
    let mut tx = w.pool.begin().await.unwrap();
    let admitted = admit_active(
        &mut tx,
        None,
        &queued,
        Caps {
            per_key: 8,
            per_owner: 4,
            force_queued: false,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(admitted, Admit::Queued { .. }), "{admitted:?}");
    end_sql(&w.pool, running).await;
    let r = retention(&a).await;
    assert_eq!((r.erased, r.busy), (0, 1), "{r:?}");
    assert!(exists(&w.pool, conv).await);
    end_sql(&w.pool, queued.id).await;
    let r = retention(&a).await;
    assert_eq!(r.erased, 1, "{r:?}");
    assert!(!exists(&w.pool, conv).await);
}

#[tokio::test]
async fn retention_holds_a_maintenance_row_for_its_erase() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    let conv = old_conversation(&w, ROOM, false).await;
    // The erase locks the conversation row first: a held row lock stops it after the holder's row exists.
    let mut held = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM conversation WHERE id = $1 FOR UPDATE")
        .bind(conv)
        .execute(&mut *held)
        .await
        .unwrap();
    let pass = retention(&a);
    let observe = async {
        until_blocked(&w.pool, 1).await;
        let rows = maintenance_rows(&w.pool).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        let (kind, owner, source, state, _) = &rows[0];
        assert_eq!((kind.as_str(), state.as_str()), ("maintenance", "running"));
        assert_eq!((*owner, source.as_deref()), (a.id, Some("retention")));
        held.rollback().await.unwrap();
    };
    let (report, ()) = tokio::join!(pass, observe);
    assert_eq!(report.erased, 1, "{report:?}");
    assert!(maintenance_rows(&w.pool).await.is_empty());
    assert!(!exists(&w.pool, conv).await);
}

/// A dead owner's `running` inbound row of `conv_ref`, whose history ends in an unanswered `tool_use`.
async fn dead_running_row(w: &World, conv: Uuid, conv_ref: &str) -> Uuid {
    let mut row = peer_row(w, "dead");
    row.conversation_ref = conv_ref.into();
    row.conversation_id = Some(conv);
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &row).await.unwrap();
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds' WHERE id = $1")
        .bind(row.id)
        .execute(&w.pool)
        .await
        .unwrap();
    row.id
}

async fn tool_rows(pool: &PgPool, conv: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1 AND role = 'tool'")
        .bind(conv)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_orphan_heal_takes_a_maintenance_row_and_is_skipped_when_the_key_is_occupied() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(true).await;
    let conv = old_conversation(&w, "heal-room", true).await;
    let rec = Recovery::new(a.deps.clone(), a.sink.clone(), Duration::from_secs(3600));
    // Occupied: an admission of the key is in flight (its lock is held), so the heal is skipped; the dead row is settled regardless.
    let first = dead_running_row(&w, conv, "heal-room").await;
    let mut held = w.pool.begin().await.unwrap();
    assert!(try_lock_admission(&mut held, &w.instance, "heal-room")
        .await
        .unwrap());
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    held.rollback().await.unwrap();
    assert_eq!(tool_rows(&w.pool, conv).await, 0, "the heal was skipped");
    assert!(maintenance_rows(&w.pool).await.is_empty());
    let first = turn_store::get(&w.pool, first).await.unwrap().unwrap();
    assert_eq!(first.state, turn_store::TurnState::Ended);
    // Free: the next dead row heals under a maintenance row, which ends with the heal.
    dead_running_row(&w, conv, "heal-room").await;
    let counts = recover_pass(&rec).await.unwrap();
    assert_eq!(counts.interrupted, 1);
    assert_eq!(
        tool_rows(&w.pool, conv).await,
        1,
        "the orphan tool_use was healed"
    );
    let rows = maintenance_rows(&w.pool).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].2.as_deref(), rows[0].3.as_str()),
        (Some("heal"), "ended")
    );
    assert_eq!(rows[0].1, a.id);
}

#[tokio::test]
async fn two_maintenance_holders_for_one_key_exclude_each_other() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    let key = SlotKey::new(&w.instance, ROOM);
    let (x, y) = tokio::join!(
        maintenance::acquire(&a.control, &key, "retention", true),
        maintenance::acquire(&b.control, &key, "delete", true)
    );
    assert_eq!(
        x.is_some() as u8 + y.is_some() as u8,
        1,
        "exactly one holder"
    );
    assert_eq!(maintenance_rows(&w.pool).await.len(), 1);
    // The winner's end frees the key for the other.
    let (winner, loser) = if let Some(s) = x {
        (s, &b)
    } else {
        (y.unwrap(), &a)
    };
    winner.finish().await;
    assert!(
        maintenance::acquire(&loser.control, &key, "retention", true)
            .await
            .is_some()
    );
}

#[tokio::test]
async fn single_mode_delete_flags_rows_and_writes_no_maintenance_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(false).await;
    let peer = peer_running(&w).await;
    // Single mode never waits on a peer's row (the in-memory slot is its whole story): the delete proceeds, finds no conversation,
    // and has flagged the row all the same.
    let err = delete(&a, &w, Duration::from_millis(400))
        .await
        .unwrap_err();
    assert_eq!(err, Code::NotFound);
    let row = turn_store::get(&w.pool, peer).await.unwrap().unwrap();
    assert!(
        row.cancel_requested_at.is_some(),
        "the flag is written in single mode too"
    );
    assert!(maintenance_rows(&w.pool).await.is_empty());
    // With the peer gone the delete takes the in-memory slot only and writes no row.
    end_sql(&w.pool, peer).await;
    let key = SlotKey::new(&w.instance, ROOM);
    let slot = acquire_slot(
        &a.control,
        &w.pool,
        &key,
        Canceller::Channel(w.instance.clone()),
        "delete",
        Duration::from_secs(5),
        POLL,
    )
    .await
    .unwrap();
    assert_eq!(slot.row_id(), None);
    assert!(maintenance_rows(&w.pool).await.is_empty());
}

#[tokio::test]
async fn single_mode_retention_and_heal_write_no_maintenance_row() {
    let _s = SERIAL.lock().await;
    let w = World::new().await;
    let a = w.node(false).await;
    let conv = old_conversation(&w, ROOM, false).await;
    let r = retention(&a).await;
    assert_eq!(r.erased, 1, "{r:?}");
    assert!(!exists(&w.pool, conv).await);
    let heal = old_conversation(&w, "heal-room", true).await;
    dead_running_row(&w, heal, "heal-room").await;
    let rec = Recovery::new(a.deps.clone(), a.sink.clone(), Duration::from_secs(3600));
    assert_eq!(recover_pass(&rec).await.unwrap().interrupted, 1);
    assert_eq!(tool_rows(&w.pool, heal).await, 1, "healed as before");
    assert!(maintenance_rows(&w.pool).await.is_empty());
}
