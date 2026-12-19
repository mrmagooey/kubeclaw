//! The R7 carries closed by HA R9 Task 6: a resumed turn's End with no adapter attached since process start (a), a second End of a turn and
//! its audit (b), a claimer's End reaching the admitter's adapter session (c). Real Postgres. Every ordering here is forced by the test (a
//! drain it calls, a second recovery pass), never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::outbox::handle_ack;
use kubeclaw_coordinator::channel::registry::RouteOutcome;
use kubeclaw_coordinator::turn::control::SlotKey;
use kubeclaw_coordinator::turn::durable::{inbound_row, InboundTurnPayload};
use kubeclaw_coordinator::turn::recovery::{recover_pass, Recovery};
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TurnDeps};
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink};
use kubeclaw_proto::channel::{
    coordinator_msg::Payload, Ack, CoordinatorMsg, Error as WireError, Features,
};
use kubeclaw_store::turn as turn_store;
use outbound_world::{world, Replica, World, HASH, REF};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Long enough that no poll wakes a watch or a drain inside a test; every pass is driven by the test.
const LONG: Duration = Duration::from_secs(600);

fn acks() -> Features {
    Features {
        acks: true,
        streaming: true,
        ..Features::default()
    }
}

/// A single-mode sink over an empty registry and the database: no adapter has attached since "process start".
fn fresh_single_sink(pool: &PgPool) -> (Arc<ConnectionRegistry>, Arc<RegistryOutboundSink>) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    (registry, sink)
}

async fn end_rows(pool: &PgPool, instance: &str) -> Vec<(String, String)> {
    sqlx::query_as("SELECT turn_id, state FROM channel_outbound WHERE channel_instance_id = $1 AND kind = 'end' ORDER BY id")
        .bind(instance)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn cancel_audits(pool: &PgPool, turn: Uuid) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1")
        .bind(format!("turn:{turn}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

/// What an adapter receives, as `end:<turn>` labels.
fn ends(rx: &mut mpsc::Receiver<Result<CoordinatorMsg, tonic::Status>>) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Some(Payload::OutboundEnd(m)) = frame.expect("no stream error").payload {
            out.push(format!("end:{}", m.turn_id));
        }
    }
    out
}

// ---------- (a) a resumed turn's End before any attach ----------

#[tokio::test]
async fn a_resumed_turns_end_is_buffered_when_no_session_has_attached_yet() {
    let w = world(1, LONG).await;
    let (registry, sink) = fresh_single_sink(&w.pool);
    // Before the fix: a plain `bind_turn` on an instance the registry has never seen routes to `UnknownInstance` and the End is dropped.
    sink.bind_turn("t-old", "c1");
    sink.send_start("t-old", REF).await.unwrap();
    assert_eq!(
        sink.send_end("t-old", "done", None, OutboundRich::default())
            .await
            .unwrap(),
        RouteOutcome::UnknownInstance
    );
    sink.bind_resumed("t1", "c1");
    sink.send_start("t1", REF).await.unwrap();
    let outcome = sink
        .send_end("t1", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(outcome, RouteOutcome::Buffered);
    let (tx, mut rx) = mpsc::channel(16);
    registry.attach("c1".into(), Features::default(), tx, HASH.into());
    assert_eq!(ends(&mut rx), vec!["end:t1"], "the next attach receives it");
}

#[tokio::test]
async fn a_resumed_turns_end_is_stored_for_an_acks_instance_with_no_session() {
    let w = world(1, LONG).await;
    let (registry, sink) = fresh_single_sink(&w.pool);
    sink.bind_resumed("t1", "c1");
    registry.set_instance_acks("c1", true);
    sink.send_start("t1", REF).await.unwrap();
    let outcome = sink
        .send_end("t1", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(outcome, RouteOutcome::Buffered);
    assert_eq!(
        end_rows(&w.pool, "c1").await,
        vec![("t1".to_string(), "pending".to_string())],
        "the End is stored for the next attach"
    );
}

#[tokio::test]
async fn a_resumed_body_buffers_its_end_on_an_empty_registry_and_the_next_attach_receives_it() {
    use kubeclaw_coordinator::turn::durable::Phase1Gate;
    use kubeclaw_coordinator::turn::recovery::recover_startup;
    use kubeclaw_store::turn::{ResumePatch, ResumePhase};
    // The whole path: recovery takes the dead owner's row over, `run_resumed` runs `resume_body`, whose `bind_resumed` is the call site
    // under test. The registry is empty (no adapter attached since "process start"), so the End must be buffered, not dropped.
    let w = world(1, LONG).await;
    let (registry, sink) = fresh_single_sink(&w.pool);
    let turn = seed_running(&w.pool, "conv-r", false).await;
    let stored = kubeclaw_store::turn::get(&w.pool, turn)
        .await
        .unwrap()
        .expect("the seeded row");
    let conversation =
        kubeclaw_store::conversation::ConversationId(stored.conversation_id.unwrap());
    let input = kubeclaw_store::conversation::append_message(
        &w.pool,
        conversation,
        "user",
        &serde_json::json!([{"type": "text", "text": "do the thing"}]),
        None,
    )
    .await
    .unwrap();
    let patch = ResumePatch {
        phase: Some(ResumePhase::Input),
        input_last_id: Some(input),
        user_message_id: Some(input),
        direct: Some(false),
        conversation_kind: Some(0),
        native_identity: Some("alice-native".into()),
        ..Default::default()
    };
    let fence = kubeclaw_store::fence::Fence::fresh(turn, stored.owner_instance);
    assert!(turn_store::merge_resume(&w.pool, &fence, &patch)
        .await
        .unwrap());
    let deps = Arc::new(TurnDeps {
        outbound: sink.clone(),
        ..common::test_deps(w.pool.clone())
    });
    let control = deps.turn_control.clone();
    let rec = Recovery::new(deps, sink.clone(), Duration::from_secs(900))
        .with_resume(3, Duration::from_secs(3600));
    recover_startup(&rec, Phase1Gate::new().signal())
        .await
        .unwrap();
    // The resumed turn holds its conversation slot until `run_resumed` returns, which is after its End was routed: once the key is idle
    // the End has been buffered or dropped, so the attach below decides it without any timing.
    control.wait_idle(&SlotKey::new("c1", "conv-r")).await;
    let stored = kubeclaw_store::turn::get(&w.pool, turn)
        .await
        .unwrap()
        .expect("the row");
    assert_eq!(
        stored.resume_count, 1,
        "recovery resumed the row: {stored:?}"
    );
    // The body ran past `bind_resumed` and completed: a refused body would also buffer an End (the coded `coordinator_restarted` one, through
    // `end_recovered`), which would make the buffering check below pass for the wrong reason.
    assert_eq!(
        stored.end_reason,
        Some(kubeclaw_store::turn::EndReason::Completed),
        "the resumed body completed, it was not refused: {stored:?}"
    );
    let (tx, mut rx) = mpsc::channel(16);
    registry.attach("c1".into(), Features::default(), tx, HASH.into());
    let mut received = Vec::new();
    while let Ok(frame) = rx.try_recv() {
        if let Some(Payload::OutboundEnd(m)) = frame.expect("no stream error").payload {
            received.push(m);
        }
    }
    assert_eq!(
        received.len(),
        1,
        "the resumed End was buffered, not dropped: the next attach receives it once"
    );
    let end = &received[0];
    assert_eq!(end.turn_id, turn.to_string());
    assert!(end.error.is_none(), "a normal End, not a refusal: {end:?}");
    assert_eq!(
        end.text, "the fare is unchanged",
        "the model's reply of the resumed body"
    );
}

// ---------- recovery fixtures ----------

/// A `running` inbound row of a dead owner on `c1`, in its own conversation, optionally carrying an admin cancel flag.
async fn seed_running(pool: &PgPool, conv_ref: &str, flagged: bool) -> Uuid {
    seed_row(pool, conv_ref, flagged, true).await
}

/// [`seed_running`] with the row's state chosen: `running`, or `queued` (a stale head).
async fn seed_row(pool: &PgPool, conv_ref: &str, flagged: bool, running: bool) -> Uuid {
    let user = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user)
        .bind(format!("user-{user}"))
        .execute(pool)
        .await
        .unwrap();
    let conv = match kubeclaw_store::conversation::claim_or_load(pool, "c1", conv_ref, user, true)
        .await
        .unwrap()
    {
        kubeclaw_store::conversation::Claimed::Owned(row) => row.id,
        other => panic!("{other:?}"),
    };
    let (id, dead) = (Uuid::new_v4(), Uuid::new_v4());
    let payload = InboundTurnPayload {
        owner_principal: user,
        owner_anon_subject: None,
        principal: user,
        idem: None,
        text: "gone".into(),
        attachments: vec![],
        weak_sender: None,
        direct: false,
        native_identity: "alice-native".into(),
        conversation_kind: 0,
        native_message_id: "native-1".into(),
        claim: true,
        verified_hash: HASH.into(),
    };
    let row = inbound_row(dead, id, "c1", conv_ref, user, &payload);
    let mut tx = pool.begin().await.unwrap();
    turn_store::admit_inbound_turn(&mut tx, "c1", None, &row, running)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let fence = kubeclaw_store::fence::Fence::fresh(id, dead);
    if running {
        turn_store::null_payload(pool, &fence).await.unwrap();
        turn_store::set_conversation_id(pool, &fence, conv.0)
            .await
            .unwrap();
    }
    sqlx::query("UPDATE turn SET lease_until = now() - interval '10 seconds', created_at = now() - interval '5 seconds', cancel_requested_at = CASE WHEN $2 THEN now() END WHERE id = $1")
        .bind(id)
        .bind(flagged)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// A recovery of a replica of the world: its sink is the replica's.
fn recovery_of(w: &World, replica: &Replica) -> Recovery {
    let deps = Arc::new(TurnDeps {
        outbound: replica.sink.clone(),
        ..common::test_deps(w.pool.clone())
    });
    Recovery::new(deps, replica.sink.clone(), Duration::from_secs(900))
}

// ---------- (b) a second End and its audit ----------

#[tokio::test]
async fn a_second_end_for_a_turn_with_an_end_row_is_deduped_and_writes_no_audit() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let turn = seed_running(&w.pool, "conv-a", true).await;
    let rec = recovery_of(&w, r);
    recover_pass(&rec).await.unwrap();
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 1);
    assert_eq!(
        cancel_audits(&w.pool, turn).await,
        1,
        "the cancel is audited with the End it stored"
    );
    // A second End of the turn (a frozen owner's, a second claimer's): first wins, no audit.
    let second = r
        .sink
        .end_recovered("c1", &turn.to_string(), "conv-a", WireError::default())
        .await;
    assert_eq!(second, RouteOutcome::Deduped);
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 1);
    assert_eq!(cancel_audits(&w.pool, turn).await, 1);
    // A cancelled row whose End already exists when the gate settles it is not audited a second time.
    let turn2 = seed_running(&w.pool, "conv-b", true).await;
    let frame = kubeclaw_proto::channel::OutboundEnd {
        turn_id: turn2.to_string(),
        conversation_ref: "conv-b".into(),
        ..Default::default()
    };
    use kubeclaw_proto::prost::Message as _;
    let stored = r
        .active
        .enqueue(
            "c1",
            &turn2.to_string(),
            "conv-b",
            kubeclaw_store::channel_outbound::FrameKind::End,
            frame.encode_to_vec(),
            false,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            stored,
            kubeclaw_store::channel_outbound::Enqueued::Stored { .. }
        ),
        "{stored:?}"
    );
    recover_pass(&rec).await.unwrap();
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 2);
    assert_eq!(
        cancel_audits(&w.pool, turn2).await,
        0,
        "a running row with an End row settles completed: no audit follows it"
    );
    // A queued head the gate cancels while its End already exists: the End dedupes, and the cancel is not audited a second time.
    let turn3 = seed_row(&w.pool, "conv-c", true, false).await;
    let stored = r
        .active
        .enqueue(
            "c1",
            &turn3.to_string(),
            "conv-c",
            kubeclaw_store::channel_outbound::FrameKind::End,
            frame.encode_to_vec(),
            false,
        )
        .await
        .unwrap();
    assert!(
        matches!(
            stored,
            kubeclaw_store::channel_outbound::Enqueued::Stored { .. }
        ),
        "{stored:?}"
    );
    recover_pass(&rec).await.unwrap();
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 3);
    assert_eq!(
        cancel_audits(&w.pool, turn3).await,
        0,
        "the End deduped: no audit follows it"
    );
}

#[tokio::test]
async fn a_second_end_after_the_ack_is_deduped_by_the_tombstone() {
    let w = world(1, LONG).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", acks()).await;
    r.sink.bind_turn("t1", "c1");
    r.sink.send_start("t1", REF).await.unwrap();
    let first = r
        .sink
        .send_end("t1", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(first, RouteOutcome::Delivered);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    let ack = Ack {
        turn_id: "t1".into(),
        ..Default::default()
    };
    assert!(handle_ack(&w.pool, &r.registry, "c1", ack, true)
        .await
        .unwrap());
    let second = r
        .sink
        .end_recovered("c1", "t1", REF, WireError::default())
        .await;
    assert_eq!(
        second,
        RouteOutcome::Deduped,
        "the tombstone keeps the unique key"
    );
    assert_eq!(
        end_rows(&w.pool, "c1").await,
        vec![("t1".to_string(), "sent".to_string())]
    );
    assert!(r.active.drain("c1").await.sent == 0 && a.received().is_empty());
}

#[tokio::test]
async fn a_second_replicas_recovery_of_an_already_ended_flagged_row_adds_no_end_and_no_audit() {
    let w = world(2, LONG).await;
    let turn = seed_running(&w.pool, "conv-a", true).await;
    recover_pass(&recovery_of(&w, &w.replicas[0]))
        .await
        .unwrap();
    recover_pass(&recovery_of(&w, &w.replicas[1]))
        .await
        .unwrap();
    let second = w.replicas[1]
        .sink
        .end_recovered("c1", &turn.to_string(), "conv-a", WireError::default())
        .await;
    assert_eq!(second, RouteOutcome::Deduped);
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 1);
    assert_eq!(cancel_audits(&w.pool, turn).await, 1);
}

#[tokio::test]
async fn a_fenced_owners_end_is_refused_and_the_claimers_is_the_only_one_stored() {
    use kubeclaw_coordinator::turn::live::LiveTurns;
    let w = world(2, LONG).await;
    let (owner, claimer) = (&w.replicas[0], &w.replicas[1]);
    let live = Arc::new(LiveTurns::with_lease_clock(Default::default()));
    owner.sink.set_live_turns(live.clone());
    let _guard = live
        .register("t1", kubeclaw_store::PrincipalId(Uuid::new_v4()), 0, 1)
        .unwrap();
    owner.sink.bind_turn("t1", "c1");
    owner.sink.send_start("t1", REF).await.unwrap();
    // The claimer took the turn over; the frozen owner thaws, is fenced, and its End is refused at the owner admission.
    assert!(live.fence_turn("t1"));
    let refused = owner
        .sink
        .send_end("t1", "late", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(refused, RouteOutcome::Dropped);
    assert!(
        end_rows(&w.pool, "c1").await.is_empty(),
        "no second End exists to dedupe"
    );
    let theirs = claimer
        .sink
        .end_recovered("c1", "t1", REF, WireError::default())
        .await;
    assert_ne!(theirs, RouteOutcome::Deduped);
    assert_eq!(end_rows(&w.pool, "c1").await.len(), 1);
}

// ---------- (c) a claimer's End reaches the admitter's session ----------

#[tokio::test]
async fn a_claimers_end_for_a_stale_head_reaches_the_admitters_adapter_session() {
    let w = world(2, LONG).await;
    let (admitter, claimer) = (&w.replicas[0], &w.replicas[1]);
    let mut adapter = admitter.attach("c1", acks()).await;
    let turn = seed_running(&w.pool, "conv-a", false).await;
    // The claimer settles the dead owner's row; the End is stored (the claimer holds no session) and the admitter's drain sends it.
    recover_pass(&recovery_of(&w, claimer)).await.unwrap();
    assert!(claimer.active.drain("c1").await.sent == 0 && adapter.received().is_empty());
    assert_eq!(admitter.active.drain("c1").await.sent, 1);
    assert_eq!(adapter.received(), vec![format!("end:{turn}")]);
    assert_eq!(admitter.active.drain("c1").await.sent, 0);
    assert!(adapter.received().is_empty(), "once");
}
