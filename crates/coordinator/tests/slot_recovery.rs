//! Recovery of the conversation-slot state (HA R7 Task 7): the resume gate (a cancel flag that outlived its owner), flagged and unowned
//! or dead-admitter `queued` rows, the stale head, and a dead owner's maintenance row. Real Postgres, real signal buses, a model that
//! holds every call until released. "Dead" is an owner with no `coordinator_instance` row; every node that owns rows is registered
//! alive. Races are forced with `tokio::join!` and held rows, never with timing.

mod common;
#[path = "common/slot_world.rs"]
mod slot_world;

use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::delete::delete_conversation;
use kubeclaw_coordinator::channel::history::INSTANCE_HEADER;
use kubeclaw_coordinator::turn::control::{Admission, Owner, SlotKey};
use kubeclaw_coordinator::turn::db_slots::DbWait;
use kubeclaw_coordinator::turn::durable::{inbound_row, mark_running, InboundTurnPayload};
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery, RecoveryCounts};
use kubeclaw_proto::channel::DeleteConversationRequest;
use kubeclaw_store::approval_request::{self as ar, NewApproval};
use kubeclaw_store::conversation::{append_message, claim_or_load, Claimed};
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{
    self as turn_store, EndReason, NewTurn, ResumePatch, ResumePhase, TurnKind, TurnRow, TurnState,
};
use kubeclaw_store::turn_slot::{admit_active, promote, Admit, Caps};
use kubeclaw_store::ANONYMOUS_PRINCIPAL;
use serde_json::json;
use slot_world::{error_code, until, Node, World, ALICE_NATIVE};
use tonic::metadata::MetadataValue;
use tonic::{Code, Request};
use uuid::Uuid;

const ROOM: &str = "room";
const CANCELLED: &str = "turn_cancelled";
const LEASE: Duration = Duration::from_secs(60);

fn payload(w: &World, text: &str, key: &str) -> InboundTurnPayload {
    InboundTurnPayload {
        owner_principal: w.alice,
        owner_anon_subject: None,
        principal: w.alice,
        idem: Some(key.to_string()),
        text: text.to_string(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: ALICE_NATIVE.to_string(),
        conversation_kind: 0,
        native_message_id: format!("native-{key}"),
        claim: true,
        verified_hash: kubeclaw_store::registry::hash_credential(&w.cred),
    }
}

/// Admits an inbound row of `conv` as the database slot does: `running` when the key is free, else `queued` behind what holds it.
async fn admit(
    w: &World,
    conv: &str,
    owner: Uuid,
    admitted_by: Option<Uuid>,
    text: &str,
) -> (Uuid, Admit) {
    let id = Uuid::new_v4();
    let key = format!("key-{id}");
    let mut row = inbound_row(
        owner,
        id,
        &w.instance,
        conv,
        w.alice,
        &payload(w, text, &key),
    );
    row.admitted_by = admitted_by;
    let caps = Caps {
        per_key: 8,
        per_owner: 8,
        force_queued: false,
    };
    let mut tx = w.pool.begin().await.unwrap();
    let out = admit_active(&mut tx, Some(&key), &row, caps).await.unwrap();
    tx.commit().await.unwrap();
    (id, out)
}

async fn flag(w: &World, id: Uuid, by: Option<Uuid>) {
    let mut tx = w.pool.begin().await.unwrap();
    turn_store::request_cancel_on(&mut tx, id, by)
        .await
        .unwrap();
    tx.commit().await.unwrap();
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

async fn end_sql(w: &World, id: Uuid, ended_secs_ago: f64) {
    sqlx::query(
        "UPDATE turn SET state = 'ended', end_reason = 'completed', ended_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(id)
    .bind(ended_secs_ago)
    .execute(&w.pool)
    .await
    .unwrap();
}

fn recovery(node: &Node) -> Recovery {
    Recovery::new(
        node.deps.clone(),
        node.sink.clone(),
        Duration::from_secs(900),
    )
}

fn recovery_with_resume(node: &Node) -> Recovery {
    recovery(node).with_resume(3, Duration::from_secs(3600))
}

/// A `running` inbound row of the dead `owner` whose input is committed (a resumable turn), its lease lapsed.
async fn seed_resumable(w: &World, conv_ref: &str, owner: Uuid) -> Uuid {
    let conv = match claim_or_load(&w.pool, &w.instance, conv_ref, w.alice, true)
        .await
        .unwrap()
    {
        Claimed::Owned(r) => r.id,
        other => panic!("{other:?}"),
    };
    let input = append_message(
        &w.pool,
        conv,
        "user",
        &json!([{"type": "text", "text": "do the thing"}]),
        None,
    )
    .await
    .unwrap();
    let id = Uuid::new_v4();
    let new = inbound_row(
        owner,
        id,
        &w.instance,
        conv_ref,
        w.alice,
        &payload(w, "gone", "gone"),
    );
    let mut tx = w.pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, &w.instance, None, &new, true)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let f = Fence::fresh(id, owner);
    turn_store::null_payload(&w.pool, &f).await.unwrap();
    turn_store::set_conversation_id(&w.pool, &f, conv.0)
        .await
        .unwrap();
    let patch = ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(input),
        user_message_id: Some(input),
        direct: Some(false),
        conversation_kind: Some(0),
        native_identity: Some(ALICE_NATIVE.into()),
        ..Default::default()
    };
    assert!(turn_store::merge_resume(&w.pool, &f, &patch).await.unwrap());
    lapse(w, id).await;
    id
}

async fn lapse(w: &World, id: Uuid) {
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds' WHERE id = $1")
        .bind(id)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A key held by a live peer that never ends its `running` row (nothing of this process knows it).
async fn peer_running(w: &World, conv: &str) -> Uuid {
    let peer = Uuid::new_v4();
    w.register_alive(peer).await;
    let (id, out) = admit(w, conv, peer, Some(peer), "peer").await;
    assert_eq!(out, Admit::Running);
    id
}

async fn audits(w: &World, id: Uuid) -> Vec<(Option<Uuid>, String, String)> {
    sqlx::query_as(
        "SELECT principal, verb, reason FROM authz_audit WHERE resource = $1 ORDER BY created_at",
    )
    .bind(format!("turn:{id}"))
    .fetch_all(&w.pool)
    .await
    .unwrap()
}

fn approval(w: &World, turn_id: &str) -> NewApproval {
    NewApproval {
        id: Uuid::new_v4(),
        principal: w.alice,
        turn_id: turn_id.to_string(),
        channel_instance: w.instance.clone(),
        conversation_ref: ROOM.to_string(),
        tool: "mail__send".into(),
        source: json!({"kind": "registry"}),
        reasons: json!([{"kind": "approval_tools"}]),
        rewritten_by: None,
        arguments_sha256: "ab".repeat(32),
        rationale: None,
        expires_at: chrono::Utc::now() + chrono::Duration::minutes(5),
        required_resources: None,
        channel_code_hash: None,
        owner_subject: None,
    }
}

#[tokio::test]
async fn a_flagged_running_turn_of_a_dead_owner_ends_cancelled_instead_of_resuming() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let id = seed_resumable(&w, ROOM, Uuid::new_v4()).await;
    let pending = approval(&w, &id.to_string());
    ar::insert(&w.pool, &pending).await.unwrap();
    flag(&w, id, Some(w.alice)).await;

    recover_pass(&recovery_with_resume(&b)).await.unwrap();

    let r = until_ended(&w, id).await;
    assert_eq!(r.end_reason, Some(EndReason::Cancelled), "{r:?}");
    assert_eq!(r.resume_count, 0, "a flagged row is never resumed");
    let end = b.end_of(&id.to_string()).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED), "{end:?}");
    let a = audits(&w, id).await;
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!((a[0].0, a[0].1.as_str()), (Some(w.alice), "invoke"));
    let state = ar::get(&w.pool, pending.id).await.unwrap().unwrap().state;
    assert_ne!(state, "pending", "its approvals are cancelled");
    assert!(w.llm.started().is_empty(), "the turn did not run");
}

#[tokio::test]
async fn a_flagged_queued_row_of_a_dead_admitter_ends_cancelled_and_is_never_run() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let peer = peer_running(&w, ROOM).await;
    let dead = Uuid::new_v4();
    let (queued, out) = admit(&w, ROOM, dead, Some(dead), "never").await;
    assert!(matches!(out, Admit::Queued { .. }));
    flag(&w, queued, Some(w.bob)).await;

    recover_pass(&recovery(&b)).await.unwrap();

    let r = until_ended(&w, queued).await;
    assert_eq!(r.end_reason, Some(EndReason::Cancelled), "{r:?}");
    let end = b.end_of(&queued.to_string()).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED), "{end:?}");
    let a = audits(&w, queued).await;
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!((a[0].0, a[0].1.as_str()), (Some(w.bob), "admin"));
    assert_eq!(row(&w, peer).await.state, TurnState::Running);
    assert!(w.llm.started().is_empty());
}

#[tokio::test]
async fn a_flag_set_by_the_erase_with_no_requester_ends_cancelled_with_a_channel_audit() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    peer_running(&w, ROOM).await;
    let dead = Uuid::new_v4();
    let (queued, _) = admit(&w, ROOM, dead, Some(dead), "never").await;
    flag(&w, queued, None).await;

    recover_pass(&recovery(&b)).await.unwrap();

    let r = until_ended(&w, queued).await;
    assert_eq!(r.end_reason, Some(EndReason::Cancelled), "{r:?}");
    let a = audits(&w, queued).await;
    assert_eq!(a.len(), 1, "{a:?}");
    assert_eq!(a[0].0, None, "a channel cancel names no principal");
    assert!(a[0].2.contains(&format!("channel {}", w.instance)), "{a:?}");
    let end = b.end_of(&queued.to_string()).await;
    assert_eq!(error_code(&end).as_deref(), Some(CANCELLED));
}

#[tokio::test]
async fn an_unowned_queued_row_is_claimed_and_run_by_a_peer_in_queue_seq_order() {
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    w.register_alive(a.id).await;
    w.register_alive(b.id).await;
    // A live owner's running row holds the key; three queued rows nobody holds (`admitted_by` NULL) wait behind it.
    let live = Uuid::new_v4();
    w.register_alive(live).await;
    let (holder, _) = admit(&w, ROOM, live, Some(live), "holder").await;
    let mut ids = Vec::new();
    for text in ["q1", "q2", "q3"] {
        let (id, out) = admit(&w, ROOM, live, None, text).await;
        assert!(matches!(out, Admit::Queued { .. }), "{out:?}");
        ids.push(id);
    }

    let (rec_a, rec_b) = (recovery(&a), recovery(&b));
    let (ra, rb) = tokio::join!(recover_pass(&rec_a), recover_pass(&rec_b));
    assert_eq!(ra.unwrap().resumed + rb.unwrap().resumed, 3);
    for id in &ids {
        let r = row(&w, *id).await;
        assert!([a.id, b.id].contains(&r.owner_instance), "{r:?}");
        assert_eq!(r.admitted_by, Some(r.owner_instance), "{r:?}");
        assert_eq!(r.execution, 1, "claimed once: {r:?}");
    }
    // The holder ends; the rows run one at a time in queue order whichever replica holds each.
    end_sql(&w, holder, 0.0).await;
    for (n, text) in ["q1", "q2", "q3"].iter().enumerate() {
        w.llm.wait_started(n + 1).await;
        assert!(w.llm.started()[n].contains(text), "{:?}", w.llm.started());
        w.llm.release(1);
        let r = until_ended(&w, ids[n]).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
    }
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn a_dead_admitters_queued_head_moves_to_a_peer_and_runs_after_the_resumed_running_turn() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let dead = Uuid::new_v4();
    let running = seed_resumable(&w, ROOM, dead).await;
    let mut queued = Vec::new();
    for text in ["q1", "q2"] {
        let (id, out) = admit(&w, ROOM, dead, Some(dead), text).await;
        assert!(matches!(out, Admit::Queued { .. }), "{out:?}");
        queued.push(id);
    }

    recover_pass(&recovery_with_resume(&b)).await.unwrap();

    // The resumed turn holds the slot (its model call is the only one); the dead admitter's rows are b's now and wait.
    w.llm.wait_started(1).await;
    assert!(w.llm.started()[0].contains("do the thing"));
    for id in &queued {
        let r = row(&w, *id).await;
        assert_eq!(
            (r.state, r.owner_instance, r.admitted_by),
            (TurnState::Queued, b.id, Some(b.id))
        );
    }
    assert_eq!(w.llm.started().len(), 1);
    w.llm.release(1);
    until_ended(&w, running).await;
    for (n, text) in ["q1", "q2"].iter().enumerate() {
        w.llm.wait_started(n + 2).await;
        assert!(w.llm.started()[n + 1].contains(text));
        w.llm.release(1);
        let r = until_ended(&w, queued[n]).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
    }
    assert_eq!(w.llm.max_in_flight(), 1);
}

/// A key whose slot has been free for `free_secs`, with a live admitter's queued head (execution 0) behind it.
async fn stale_head_world(w: &World, free_secs: f64) -> (Uuid, Uuid) {
    let live = Uuid::new_v4();
    w.register_alive(live).await;
    let (first, _) = admit(w, ROOM, live, Some(live), "first").await;
    let (head, out) = admit(w, ROOM, live, Some(live), "head").await;
    assert!(matches!(out, Admit::Queued { .. }));
    end_sql(w, first, free_secs).await;
    (head, live)
}

#[tokio::test]
async fn a_stale_head_with_a_live_admitter_is_claimed_after_five_seconds_of_free_slot() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    // The clock is the data: the slot became free 6 s ago, past `STALE_HEAD`.
    let (head, live) = stale_head_world(&w, 6.0).await;
    let counts = recover_pass(&recovery(&b)).await.unwrap();
    assert_eq!(counts.resumed, 1, "{counts:?}");
    assert_ne!(row(&w, head).await.owner_instance, live);
    w.llm.wait_started(1).await;
    assert!(w.llm.started()[0].contains("head"));
    w.llm.release(1);
    let r = until_ended(&w, head).await;
    assert_eq!(r.owner_instance, b.id);
    assert_eq!(r.end_reason, Some(EndReason::Completed));
}

#[tokio::test]
async fn a_live_admitters_fresh_queued_row_is_never_claimed() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    // The slot became free 1 s ago: the head is not stale yet.
    let (head, live) = stale_head_world(&w, 1.0).await;
    // A second row behind a head that is not stale, and a live admitter's row behind a running one, are never claimed either.
    let (second, _) = admit(&w, ROOM, live, Some(live), "second").await;
    let counts = recover_pass(&recovery(&b)).await.unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    for id in [head, second] {
        let r = row(&w, id).await;
        assert_eq!(
            (r.state, r.owner_instance, r.execution),
            (TurnState::Queued, live, 0)
        );
    }
    assert!(w.llm.started().is_empty());
}

#[tokio::test]
async fn a_stale_head_one_replica_claimed_is_not_claimed_back_by_another() {
    let w = World::new().await;
    let (b, c) = (w.node(true).await, w.node(true).await);
    w.register_alive(b.id).await;
    w.register_alive(c.id).await;
    let (head, _) = stale_head_world(&w, 6.0).await;
    assert_eq!(recover_pass(&recovery(&b)).await.unwrap().resumed, 1);
    let claimed = row(&w, head).await;
    assert_eq!(claimed.owner_instance, b.id);
    // The next replica's pass, after the first one's commit, leaves the row with its claimant (no ping-pong between replicas).
    let counts = recover_pass(&recovery(&c)).await.unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    let after = row(&w, head).await;
    assert_eq!(
        (after.owner_instance, after.execution),
        (b.id, claimed.execution)
    );
}

#[tokio::test]
async fn a_claim_racing_the_admitters_own_promotion_has_one_winner() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let (head, live) = stale_head_world(&w, 6.0).await;
    let fence = Fence::of(&row(&w, head).await);
    let rec = recovery(&b);
    let (promoted, counts) = tokio::join!(promote(&w.pool, &fence, LEASE), recover_pass(&rec));
    let (promoted, counts) = (promoted.unwrap(), counts.unwrap());
    let r = row(&w, head).await;
    if counts.resumed == 1 {
        // The claim won: the admitter's promotion is fenced, and the row runs once, on b.
        assert_eq!(promoted, kubeclaw_store::turn_slot::Promote::Fenced);
        assert_eq!((r.owner_instance, r.execution), (b.id, 1));
        w.llm.wait_started(1).await;
        w.llm.release(1);
        until_ended(&w, head).await;
        assert_eq!(w.llm.started().len(), 1);
    } else {
        // The promotion won: the row is `running` under the admitter, untouched by the claim.
        assert_eq!(promoted, kubeclaw_store::turn_slot::Promote::Promoted);
        assert_eq!(
            (r.state, r.owner_instance, r.execution),
            (TurnState::Running, live, 0)
        );
        assert!(w.llm.started().is_empty());
    }
}

/// A `running` maintenance row of the dead `owner` on `ROOM`, its lease lapsed.
async fn dead_maintenance(w: &World, owner: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    let new = NewTurn {
        id,
        kind: TurnKind::Maintenance,
        channel_instance_id: w.instance.clone(),
        conversation_ref: ROOM.into(),
        principal_id: ANONYMOUS_PRINCIPAL,
        conversation_id: None,
        source_ref: Some("delete".into()),
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    };
    let mut conn = w.pool.acquire().await.unwrap();
    turn_store::insert_running(&mut conn, &new).await.unwrap();
    drop(conn);
    lapse(w, id).await;
    id
}

#[tokio::test]
async fn a_dead_owners_maintenance_row_is_ended_interrupted_with_no_end_frame_no_heal() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let id = dead_maintenance(&w, Uuid::new_v4()).await;

    let counts = recover_pass(&recovery_with_resume(&b)).await.unwrap();

    assert_eq!(counts.interrupted, 1, "{counts:?}");
    let r = row(&w, id).await;
    assert_eq!(r.state, TurnState::Ended);
    assert_eq!(r.end_reason, Some(EndReason::Interrupted), "{r:?}");
    assert!(b.ends().is_empty(), "no End frame: {:?}", b.ends());
    let rows = w
        .count("SELECT count(*) FROM turn WHERE kind = 'maintenance'")
        .await;
    assert_eq!(rows, 1, "no heal holder wrote a row of its own");
}

#[tokio::test]
async fn a_key_blocked_by_a_dead_maintenance_row_admits_again_after_recovery() {
    let w = World::new().await;
    let (a, b) = (w.node(true).await, w.node(true).await);
    w.register_alive(a.id).await;
    w.register_alive(b.id).await;
    let maintenance = dead_maintenance(&w, Uuid::new_v4()).await;
    // The message queues behind the dead holder's row and waits in the database.
    let turn = a.say(ALICE_NATIVE, ROOM, "k1", "after").await;
    w.wait_queued(ROOM, 1).await;
    assert!(w.llm.started().is_empty());

    recover_pass(&recovery(&b)).await.unwrap();

    assert_eq!(
        until_ended(&w, maintenance).await.end_reason,
        Some(EndReason::Interrupted)
    );
    w.llm.wait_started(1).await;
    w.llm.release(1);
    assert!(a.end_of(&turn).await.error.is_none());
}

#[tokio::test]
async fn a_resumed_turn_on_another_replica_holds_the_database_slot_and_new_inbounds_queue_against_it(
) {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let resumed = seed_resumable(&w, ROOM, Uuid::new_v4()).await;

    recover_pass(&recovery_with_resume(&b)).await.unwrap();
    w.llm.wait_started(1).await;
    assert_eq!(row(&w, resumed).await.owner_instance, b.id);

    let turn = b.say(ALICE_NATIVE, ROOM, "k9", "new").await;
    w.wait_queued(ROOM, 1).await;
    assert_eq!(w.running_rows(ROOM).await, 1);
    assert_eq!(w.llm.started().len(), 1, "the new message waits");
    w.llm.release(1);
    until_ended(&w, resumed).await;
    w.llm.wait_started(2).await;
    w.llm.release(1);
    assert!(b.end_of(&turn).await.error.is_none());
    assert_eq!(w.llm.max_in_flight(), 1);
}

#[tokio::test]
async fn single_mode_recovery_of_queued_and_running_rows_is_unchanged() {
    let w = World::new().await;
    let a = w.node(false).await;
    w.register_alive(a.id).await;
    // A live replica's unowned queued row is not claimable in single mode (nobody else exists to hold it).
    let live = Uuid::new_v4();
    w.register_alive(live).await;
    let (_, _) = admit(&w, "other", live, Some(live), "holder").await;
    let (unowned, _) = admit(&w, "other", live, None, "unowned").await;
    // A dead owner's queued row and running row recover as before.
    let dead = Uuid::new_v4();
    let running = seed_resumable(&w, ROOM, dead).await;
    let new = inbound_row(
        dead,
        Uuid::new_v4(),
        &w.instance,
        "queued-room",
        w.alice,
        &payload(&w, "queued", "kq"),
    );
    let queued = new.id;
    let mut tx = w.pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, &w.instance, Some("kq"), &new, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    lapse(&w, queued).await;

    recover_pass(&recovery_with_resume(&a)).await.unwrap();

    w.llm.wait_started(2).await;
    w.llm.release(2);
    for id in [running, queued] {
        let r = until_ended(&w, id).await;
        assert_eq!(r.end_reason, Some(EndReason::Completed), "{r:?}");
        assert_eq!(r.owner_instance, a.id);
    }
    let r = row(&w, unowned).await;
    assert_eq!(
        (r.state, r.owner_instance, r.execution),
        (TurnState::Queued, live, 0)
    );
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

#[tokio::test]
async fn a_flagged_queued_row_of_a_dead_admitter_blocks_a_delete_until_recovery_ends_it() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    // A conversation exists (one answered message), then a dead admitter's flagged queued row is all that is left of the key.
    let first = b.say(ALICE_NATIVE, ROOM, "k0", "first").await;
    w.llm.release(1);
    assert!(b.end_of(&first).await.error.is_none());
    until("the first row ended", || async {
        w.running_rows(ROOM).await == 0
    })
    .await;
    let peer = peer_running(&w, ROOM).await;
    let dead = Uuid::new_v4();
    let (queued, _) = admit(&w, ROOM, dead, Some(dead), "never").await;
    flag(&w, queued, None).await;
    end_sql(&w, peer, 0.0).await;

    // No replica owns the flagged row, so nobody ends it and the delete cannot take the key.
    let busy = delete(&b, &w, Duration::from_millis(300)).await;
    assert_eq!(busy, Err(Code::Aborted));

    recover_pass(&recovery(&b)).await.unwrap();

    assert_eq!(
        until_ended(&w, queued).await.end_reason,
        Some(EndReason::Cancelled)
    );
    delete(&b, &w, Duration::from_secs(10)).await.unwrap();
}

async fn age(w: &World, id: Uuid, secs: i64) {
    sqlx::query("UPDATE turn SET created_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(id)
        .bind(secs as f64)
        .execute(&w.pool)
        .await
        .unwrap();
}

/// A queued row of this replica's own, held back by `peer`'s running row, with a database waiter for it.
async fn own_queued_with_waiter(
    w: &World,
    b: &Node,
    peer: Uuid,
) -> (Uuid, Uuid, tokio::task::JoinHandle<()>) {
    let (first, _) = admit(w, ROOM, peer, Some(peer), "first").await;
    let (queued, out) = admit(w, ROOM, b.id, Some(b.id), "queued").await;
    assert!(matches!(out, Admit::Queued { .. }));
    age(w, queued, 120).await;
    let slots = b.deps.turn_control.db_slots().expect("active").clone();
    let wait = DbWait::row(
        slots.clone(),
        b.deps.turn_control.clone(),
        SlotKey::new(&w.instance, ROOM),
        Fence::fresh(queued, b.id),
        Admission {
            turn_id: queued.to_string(),
            owner: Owner::new(kubeclaw_store::PrincipalId(w.alice), ""),
            idempotency_key: None,
        },
    );
    let task = tokio::spawn(async move {
        let _ = wait.wait().await;
    });
    until("the wait is registered", || async {
        slots.is_waiting(queued)
    })
    .await;
    (first, queued, task)
}

#[tokio::test]
async fn a_queued_row_whose_waiter_is_gone_is_ended_by_the_orphan_sweep_and_the_key_runs_again() {
    let w = World::new().await;
    let b = w.node(true).await;
    let peer = Uuid::new_v4();
    w.register_alive(b.id).await;
    w.register_alive(peer).await;
    let (first, queued, task) = own_queued_with_waiter(&w, &b, peer).await;
    let rec = recovery(&b);
    // A live waiter keeps its row: any number of passes leave it queued.
    for _ in 0..3 {
        recover_pass(&rec).await.unwrap();
    }
    assert_eq!(row(&w, queued).await.state, TurnState::Queued);
    // The waiter's task is lost. The first pass that misses it only remembers the row; the second ends it.
    task.abort();
    let _ = task.await;
    assert!(!b.deps.turn_control.db_slots().unwrap().is_waiting(queued));
    recover_pass(&rec).await.unwrap();
    assert_eq!(row(&w, queued).await.state, TurnState::Queued);
    recover_pass(&rec).await.unwrap();
    let r = row(&w, queued).await;
    assert_eq!(
        (r.state, r.end_reason),
        (TurnState::Ended, Some(EndReason::Interrupted))
    );
    assert_eq!(
        w.seen_count().await,
        1,
        "the dedupe key of the ended row is released"
    );
    // The key is free of it: once the peer's turn ends, a new message runs.
    end_sql(&w, first, 0.0).await;
    let (_, out) = admit(&w, ROOM, b.id, Some(b.id), "next").await;
    assert!(matches!(out, Admit::Running), "{out:?}");
}

async fn queued_of_a_live_peer(
    w: &World,
    admitted_by: Option<Uuid>,
    age_secs: i64,
) -> (Uuid, Uuid) {
    let live = Uuid::new_v4();
    w.register_alive(live).await;
    let (_first, _) = admit(w, ROOM, live, Some(live), "first").await;
    let (queued, out) = admit(w, ROOM, live, admitted_by, "queued").await;
    assert!(matches!(out, Admit::Queued { .. }));
    age(w, queued, age_secs).await;
    (queued, live)
}

#[tokio::test]
async fn an_unowned_queued_row_older_than_the_recovery_age_is_not_claimed() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let (queued, live) = queued_of_a_live_peer(&w, None, 1000).await;
    let counts = recover_pass(&recovery(&b)).await.unwrap();
    assert_eq!(counts, RecoveryCounts::default());
    let r = row(&w, queued).await;
    assert_eq!(
        (r.state, r.owner_instance, r.execution),
        (TurnState::Queued, live, 0),
        "left to its live owner, not expired by a claimant"
    );
}

#[tokio::test]
async fn with_a_zero_recovery_age_no_queued_row_is_claimed() {
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let (queued, live) = queued_of_a_live_peer(&w, None, 1).await;
    let rec = Recovery::new(b.deps.clone(), b.sink.clone(), Duration::ZERO);
    assert_eq!(recover_pass(&rec).await.unwrap(), RecoveryCounts::default());
    let r = row(&w, queued).await;
    assert_eq!((r.state, r.owner_instance), (TurnState::Queued, live));
}

#[tokio::test]
async fn a_queued_to_running_write_that_the_slot_index_refuses_is_retried_then_degrades_to_queued()
{
    let w = World::new().await;
    let b = w.node(true).await;
    w.register_alive(b.id).await;
    let peer = Uuid::new_v4();
    w.register_alive(peer).await;
    let (first, _) = admit(&w, ROOM, peer, Some(peer), "first").await;
    let (queued, _) = admit(&w, ROOM, b.id, Some(b.id), "queued").await;
    // The peer holds the slot throughout: the write is retried (bounded) and the row stays queued (no panic, no hang).
    mark_running(&b.deps, &queued.to_string()).await;
    assert_eq!(row(&w, queued).await.state, TurnState::Queued);
    // The holder ends while the write is retrying: the retry then succeeds.
    let queued_id = queued.to_string();
    let (_, ()) = tokio::join!(mark_running(&b.deps, &queued_id), async {
        end_sql(&w, first, 0.0).await
    });
    assert_eq!(row(&w, queued).await.state, TurnState::Running);
}
