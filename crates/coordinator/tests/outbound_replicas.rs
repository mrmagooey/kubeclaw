//! The outbox as the delivery path of active mode (HA R9 Task 4, HA-D16): must-deliver frames are rows, the replica holding the instance's
//! current session sends them in id order, claim-before-send for every non-`redeliver` row, best-effort frames only on the owner's own
//! session after its Start was sent there. Every race here is forced (a held row lock, a full channel, an explicit drain), never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use kubeclaw_coordinator::channel::outbound_route::{ActiveOutbound, StreamTarget};
use kubeclaw_coordinator::channel::outbox::{handle_ack, sweep_active};
use kubeclaw_coordinator::channel::registry::RouteOutcome;
use kubeclaw_coordinator::channel::sink::RegistryOutboundSink;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_coordinator::ConnectionRegistry;
use kubeclaw_proto::channel::{Ack, Features, OutboundEnd, OutboundStart};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::{Enqueued, FrameKind, MAX_WAITING_PER_INSTANCE};
use outbound_world::{until, world, Replica, World, HASH, REF};
use sqlx::PgPool;
use uuid::Uuid;

/// Long enough that no poll wakes a watch or a drain inside a test; every pass is driven by the test.
const LONG: Duration = Duration::from_secs(600);

fn streaming() -> Features {
    Features {
        streaming: true,
        presence: true,
        ..Features::default()
    }
}

fn acks() -> Features {
    Features {
        acks: true,
        streaming: true,
        ..Features::default()
    }
}

/// One turn of `instance` on `owner`: bound, its Start stored (and drained here when this replica holds the current session).
async fn begin(owner: &Replica, turn: &str, instance: &str) {
    owner.sink.bind_turn(turn, instance);
    owner.sink.send_start(turn, REF).await.unwrap();
}

/// The turn is bound to `instance` and no Start was sent, so the turn has no conversation (best-effort only).
fn bind(owner: &Replica, turn: &str, instance: &str) {
    owner.sink.bind_turn(turn, instance);
}

async fn end(owner: &Replica, turn: &str) -> RouteOutcome {
    owner
        .sink
        .send_end(turn, "done", None, OutboundRich::default())
        .await
        .unwrap()
}

/// `(turn_id, kind, state, sent_at set, claimed_by)` of the instance's rows in id order.
async fn rows(pool: &PgPool, instance: &str) -> Vec<(String, String, String, bool, Option<Uuid>)> {
    sqlx::query_as("SELECT turn_id, kind, state, sent_at IS NOT NULL, claimed_by FROM channel_outbound WHERE channel_instance_id = $1 ORDER BY id")
        .bind(instance)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn put(r: &Replica, instance: &str, turn: &str, kind: FrameKind, frame: Vec<u8>) -> Enqueued {
    r.active
        .enqueue(instance, turn, REF, kind, frame, false)
        .await
        .unwrap()
}

fn start_frame(turn: &str) -> Vec<u8> {
    OutboundStart {
        turn_id: turn.into(),
        conversation_ref: REF.into(),
        ..Default::default()
    }
    .encode_to_vec()
}

fn end_frame(turn: &str) -> Vec<u8> {
    OutboundEnd {
        turn_id: turn.into(),
        text: "done".into(),
        conversation_ref: REF.into(),
        ..Default::default()
    }
    .encode_to_vec()
}

/// A world whose watches never run a pass of their own after the first (the tests drive everything).
async fn quiet(n: usize) -> World {
    world(n, LONG).await
}

#[tokio::test]
async fn no_newer_start_is_sent_while_an_older_row_of_the_instance_is_unsent() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach_sized("c1", streaming(), HASH, 1).await;
    // One frame the adapter has not read fills its channel.
    r.registry
        .route_chunk("c1", kubeclaw_proto::channel::OutboundChunk::default());
    put(r, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    put(r, "c1", "t2", FrameKind::Start, start_frame("t2")).await;
    let report = r.active.drain("c1").await;
    assert_eq!((report.sent, report.waiting), (0, 2));
    let state = rows(&w.pool, "c1").await;
    assert!(
        state
            .iter()
            .all(|(_, _, s, sent, claimed)| s == "pending" && !sent && claimed.is_none()),
        "{state:?}"
    );
    // The adapter reads its chunk: the End (the older row) goes first; the Start waits behind the then full channel.
    assert_eq!(a.received(), vec!["chunk:"]);
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(a.received(), vec!["end:t1"]);
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(a.received(), vec!["start:t2"]);
}

#[tokio::test]
async fn a_full_session_channel_leaves_the_row_unclaimed() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach_sized("c1", streaming(), HASH, 1).await;
    r.registry
        .route_chunk("c1", kubeclaw_proto::channel::OutboundChunk::default());
    put(r, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    assert_eq!(r.active.drain("c1").await.sent, 0);
    assert_eq!(
        rows(&w.pool, "c1").await,
        vec![("t1".into(), "end".into(), "pending".into(), false, None)]
    );
    a.received();
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(a.received(), vec!["end:t1"]);
}

#[tokio::test]
async fn a_non_acks_row_is_claimed_before_it_is_sent_and_is_not_replayed_after_a_simulated_crash() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _sa = a.attach("c1", streaming()).await;
    put(a, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    // The state a crash leaves: the permit held and the row claimed, the frame never written.
    let slot = a.registry.reserve_current("c1").expect("a slot");
    let id: i64 = sqlx::query_scalar("SELECT id FROM channel_outbound WHERE turn_id = 't1'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert!(kubeclaw_store::channel_outbound::claim(&w.pool, id, a.id)
        .await
        .unwrap()
        .is_some());
    drop(slot);
    // The replica is gone; a successor session on another replica never gets the frame.
    a.presence.unregister(_sa.local);
    drop(_sa);
    let mut sb = b.attach("c1", streaming()).await;
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert!(sb.received().is_empty());
    let state = rows(&w.pool, "c1").await;
    assert_eq!((state[0].2.as_str(), state[0].4), ("sent", Some(a.id)));
}

#[tokio::test]
async fn an_acks_end_is_sent_then_marked_and_stays_pending_until_acked() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", acks()).await;
    begin(r, "t1", "c1").await;
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    let state = rows(&w.pool, "c1").await;
    // The End: sent, recorded, still pending, not claimed.
    assert_eq!(
        (
            state[1].1.as_str(),
            state[1].2.as_str(),
            state[1].3,
            state[1].4
        ),
        ("end", "pending", true, None)
    );
    let attempts: i32 =
        sqlx::query_scalar("SELECT attempts FROM channel_outbound WHERE kind = 'end'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
    let ack = Ack {
        turn_id: "t1".into(),
        ..Default::default()
    };
    assert!(handle_ack(&w.pool, &r.registry, "c1", ack, true)
        .await
        .unwrap());
    assert_eq!(rows(&w.pool, "c1").await[1].2, "sent");
}

#[tokio::test]
async fn an_acks_row_sent_to_a_session_without_acks_is_claimed_first() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", streaming()).await;
    // The row was stored as `redeliver` (the instance declared `acks` when it was written); the session that sends it did not.
    w.set_acks("c1", true);
    begin(r, "t1", "c1").await;
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    let state = rows(&w.pool, "c1").await;
    assert_eq!(
        (state[1].1.as_str(), state[1].2.as_str(), state[1].4),
        ("end", "sent", Some(r.id))
    );
}

#[tokio::test]
async fn the_resend_pass_sends_only_for_instances_whose_current_session_is_here() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sa = a.attach("c1", acks()).await;
    let mut sb = b.attach("c2", acks()).await;
    w.set_acks("c1", true);
    w.set_acks("c2", true);
    for (owner, instance, turn) in [(a, "c1", "t1"), (b, "c2", "t2")] {
        begin(owner, turn, instance).await;
        assert_eq!(end(owner, turn).await, RouteOutcome::Delivered);
    }
    assert_eq!(sa.received(), vec!["start:t1", "end:t1"]);
    assert_eq!(sb.received(), vec!["start:t2", "end:t2"]);
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 minute'")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep_active(&w.pool, &a.active, &a.registry, Utc::now())
        .await
        .unwrap();
    assert_eq!(report.resent, 1);
    assert_eq!(sa.received(), vec!["end:t1"]);
    assert!(sb.received().is_empty());
}

#[tokio::test]
async fn a_drain_on_a_replica_whose_session_is_not_current_sends_nothing() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sa = a.attach("c1", streaming()).await;
    let mut sb = b.attach("c1", streaming()).await;
    put(a, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    // B's session attached last: it is current. A's older session stays attached and receives nothing.
    assert_eq!(a.active.drain("c1").await.sent, 0);
    assert!(sa.received().is_empty());
    assert_eq!(b.active.drain("c1").await.sent, 1);
    assert_eq!(sb.received(), vec!["end:t1"]);
    assert!(!sa.token.is_cancelled());
}

#[tokio::test]
async fn two_drains_of_one_instance_send_each_row_once() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut s = r.attach("c1", streaming()).await;
    put(r, "c1", "t1", FrameKind::Start, start_frame("t1")).await;
    put(r, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    // A second drain object over the same registry (another process would be the same): its own lock does not serialise with the first.
    let second = ActiveOutbound::new(w.pool.clone(), r.id, r.registry.clone(), r.presence.clone());
    let mut blocker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT id FROM channel_outbound WHERE kind = 'start' FOR UPDATE")
        .fetch_one(&mut *blocker)
        .await
        .unwrap();
    let both = async { tokio::join!(r.active.drain("c1"), second.drain("c1")) };
    let release = async {
        // Both drains hold a slot and wait for the row lock of the Start's claim.
        until("both claims to wait", || async {
            let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND query LIKE '%UPDATE channel_outbound%'")
                .fetch_one(&w.pool)
                .await
                .unwrap();
            n >= 2
        })
        .await;
        blocker.commit().await.unwrap();
    };
    let ((one, two), ()) = tokio::join!(both, release);
    assert_eq!(one.sent + two.sent, 2, "each row exactly once");
    assert_eq!(s.received(), vec!["start:t1", "end:t1"]);
}

#[tokio::test]
async fn best_effort_frames_are_dropped_when_the_owner_holds_no_session_and_write_no_rows() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    bind(r, "t1", "c1");
    r.sink.send_start("t1", REF).await.unwrap();
    r.sink.send_chunk("t1", "x").await.unwrap();
    r.sink.send_presence("t1", true).await.unwrap();
    r.sink.send_thinking("t1", Default::default()).await;
    r.sink
        .send_tool_activity("t1", kubeclaw_store::ToolLevel::Status, Default::default())
        .await;
    // Only the Start is a row.
    assert_eq!(rows(&w.pool, "c1").await.len(), 1);
    assert_eq!(r.active.streams.target("t1"), StreamTarget::Drop);
}

#[tokio::test]
async fn chunks_follow_only_a_start_sent_on_the_owners_own_session() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", streaming()).await;
    bind(r, "t1", "c1");
    bind(r, "t2", "c1");
    r.sink.send_chunk("t2", "before any start").await.unwrap();
    r.sink.send_start("t1", REF).await.unwrap();
    r.sink.send_chunk("t1", "hello").await.unwrap();
    r.sink.send_presence("t1", true).await.unwrap();
    assert_eq!(a.received(), vec!["start:t1", "chunk:t1", "presence:t1"]);
}

#[tokio::test]
async fn streaming_for_a_turn_stops_when_its_start_was_delivered_by_another_replica() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut old = a.attach("c1", streaming()).await;
    let mut cur = b.attach("c1", streaming()).await;
    bind(a, "t1", "c1");
    a.sink.send_start("t1", REF).await.unwrap();
    assert_eq!(
        b.active.drain("c1").await.started,
        vec![("t1".to_string(), cur.local)]
    );
    a.sink.send_chunk("t1", "hello").await.unwrap();
    assert_eq!(cur.received(), vec!["start:t1"]);
    assert!(
        old.received().is_empty(),
        "the owner's older session is not a stream target"
    );
    assert_eq!(a.active.streams.target("t1"), StreamTarget::Drop);
}

#[tokio::test]
async fn the_end_releases_the_stream_state_and_a_late_chunk_is_dropped() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", streaming()).await;
    bind(r, "t1", "c1");
    r.sink.send_start("t1", REF).await.unwrap();
    assert_ne!(r.active.streams.target("t1"), StreamTarget::Drop);
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    assert_eq!(r.active.streams.target("t1"), StreamTarget::Drop);
    r.sink.send_chunk("t1", "late").await.unwrap();
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
}

#[tokio::test]
async fn a_non_acks_row_with_no_session_waits_unclaimed_and_the_next_attach_claims_it() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    begin(r, "t1", "c1").await;
    assert_eq!(end(r, "t1").await, RouteOutcome::Buffered);
    let state = rows(&w.pool, "c1").await;
    assert!(
        state.iter().all(|s| s.2 == "pending" && s.4.is_none()),
        "{state:?}"
    );
    let mut a = r.attach("c1", streaming()).await;
    assert_eq!(r.active.drain("c1").await.sent, 2);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    assert!(rows(&w.pool, "c1").await.iter().all(|s| s.4 == Some(r.id)));
}

#[tokio::test]
async fn the_257th_waiting_row_drops_the_oldest() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    for i in 0..=MAX_WAITING_PER_INSTANCE {
        let turn = format!("t{i}");
        assert!(matches!(
            put(r, "c1", &turn, FrameKind::Start, start_frame(&turn)).await,
            Enqueued::Stored { .. }
        ));
    }
    let state = rows(&w.pool, "c1").await;
    assert_eq!(
        state.iter().filter(|s| s.2 == "pending").count() as i64,
        MAX_WAITING_PER_INSTANCE
    );
    assert_eq!(state[0].2, "expired");
}

#[tokio::test]
async fn a_conversationless_end_stays_live_only_and_writes_no_row() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", streaming()).await;
    bind(r, "t1", "c1");
    r.sink
        .send_start("t1", "no-such-conversation")
        .await
        .unwrap();
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    assert!(rows(&w.pool, "c1").await.is_empty());
}

#[tokio::test]
async fn the_active_ack_leaves_a_tombstone_and_a_second_end_is_deduped() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", acks()).await;
    begin(r, "t1", "c1").await;
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    let ack = Ack {
        turn_id: "t1".into(),
        ..Default::default()
    };
    assert!(handle_ack(&w.pool, &r.registry, "c1", ack, true)
        .await
        .unwrap());
    begin(r, "t1", "c1").await;
    assert_eq!(end(r, "t1").await, RouteOutcome::Deduped);
    assert_eq!(a.received(), vec!["start:t1", "end:t1"]);
    let state = rows(&w.pool, "c1").await;
    assert_eq!((state.len(), state[1].2.as_str()), (2, "sent"));
}

#[tokio::test]
async fn single_mode_sink_never_writes_a_non_acks_outbound_row() {
    let w = quiet(1).await;
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = RegistryOutboundSink::new(registry.clone());
    sink.set_pool(w.pool.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    registry.attach_session("c1".into(), streaming(), tx, HASH.into());
    sink.bind_turn("t1", "c1");
    sink.send_start("t1", REF).await.unwrap();
    sink.send_chunk("t1", "hi").await.unwrap();
    assert_eq!(
        sink.send_end("t1", "done", None, OutboundRich::default())
            .await
            .unwrap(),
        RouteOutcome::Delivered
    );
    let mut got = 0;
    while rx.try_recv().is_ok() {
        got += 1;
    }
    assert_eq!(got, 3);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_outbound")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn a_session_on_b_receives_start_prompt_and_end_of_a_turn_owned_by_a_in_order_and_no_chunks()
{
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sb = b.attach("c1", streaming()).await;
    bind(a, "t1", "c1");
    a.sink.send_start("t1", REF).await.unwrap();
    a.sink.send_chunk("t1", "streamed").await.unwrap();
    assert_eq!(end(a, "t1").await, RouteOutcome::Buffered);
    assert_eq!(b.active.drain("c1").await.sent, 2);
    assert_eq!(sb.received(), vec!["start:t1", "end:t1"]);
}

#[tokio::test]
async fn an_adapter_moving_to_c_mid_turn_gets_the_end_once_non_acks() {
    let w = quiet(3).await;
    let (a, b, c) = (&w.replicas[0], &w.replicas[1], &w.replicas[2]);
    let mut sb = b.attach("c1", streaming()).await;
    bind(a, "t1", "c1");
    a.sink.send_start("t1", REF).await.unwrap();
    assert_eq!(b.active.drain("c1").await.sent, 1);
    let mut sc = c.attach("c1", streaming()).await;
    assert_eq!(end(a, "t1").await, RouteOutcome::Buffered);
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert_eq!(c.active.drain("c1").await.sent, 1);
    assert_eq!(c.active.drain("c1").await.sent, 0);
    assert_eq!(sb.received(), vec!["start:t1"]);
    assert_eq!(sc.received(), vec!["end:t1"]);
}

/// An acks adapter: applies each turn's End once (it dedupes by turn id) and answers every End with an ack.
fn adapter_applies(frames: Vec<String>, applied: &mut HashSet<String>) -> Vec<String> {
    let mut acked = Vec::new();
    for f in frames {
        if let Some(turn) = f.strip_prefix("end:") {
            applied.insert(turn.to_string());
            acked.push(turn.to_string());
        }
    }
    acked
}

#[tokio::test]
async fn an_acks_adapter_moving_to_c_gets_the_end_until_it_acks_and_never_after() {
    let w = quiet(3).await;
    let (a, b, c) = (&w.replicas[0], &w.replicas[1], &w.replicas[2]);
    w.set_acks("c1", true);
    let mut sb = b.attach("c1", acks()).await;
    w.set_acks("c1", true);
    begin(a, "t1", "c1").await;
    assert_eq!(end(a, "t1").await, RouteOutcome::Buffered);
    assert_eq!(b.active.drain("c1").await.sent, 2);
    let mut applied = HashSet::new();
    // B's adapter got the End but never acked: it moves to C.
    assert_eq!(adapter_applies(sb.received(), &mut applied), vec!["t1"]);
    b.presence.unregister(sb.local);
    drop(sb);
    let mut sc = c.attach("c1", acks()).await;
    w.set_acks("c1", true);
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 minute'")
        .execute(&w.pool)
        .await
        .unwrap();
    // Nothing is unsent; the resend pass of the replica holding the current session sends the unacked End.
    assert_eq!(c.active.drain("c1").await.sent, 0);
    assert_eq!(
        sweep_active(&w.pool, &a.active, &a.registry, Utc::now())
            .await
            .unwrap()
            .resent,
        0
    );
    assert_eq!(
        sweep_active(&w.pool, &c.active, &c.registry, Utc::now())
            .await
            .unwrap()
            .resent,
        1
    );
    let got = sc.received();
    assert_eq!(got, vec!["end:t1"]);
    for turn in adapter_applies(got, &mut applied) {
        let ack = Ack {
            turn_id: turn,
            ..Default::default()
        };
        assert!(handle_ack(&w.pool, &c.registry, "c1", ack, true)
            .await
            .unwrap());
    }
    assert_eq!(applied.len(), 1, "applied once");
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 minute'")
        .execute(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        sweep_active(&w.pool, &c.active, &c.registry, Utc::now())
            .await
            .unwrap()
            .resent,
        0
    );
    assert!(sc.received().is_empty());
    assert_eq!(rows(&w.pool, "c1").await[0].2, "sent");
}

#[tokio::test]
async fn two_sessions_of_one_instance_on_two_replicas_route_to_the_highest_attach_seq() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sa = a.attach("c1", streaming()).await;
    let mut sb = b.attach("c1", streaming()).await;
    put(a, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    assert_eq!(a.active.drain("c1").await.sent, 0);
    assert_eq!(b.active.drain("c1").await.sent, 1);
    assert!(sa.received().is_empty());
    assert_eq!(sb.received(), vec!["end:t1"]);
    // Nothing was closed: the older session is attached, routing just moved.
    assert!(!sa.token.is_cancelled() && !sb.token.is_cancelled());
    b.presence.unregister(sb.local);
    b.registry.disconnect("c1", &sb.token);
    until("the current session to move back", || async {
        a.presence.current_local(&a.registry, "c1").await == Some(sa.local)
    })
    .await;
    put(a, "c1", "t2", FrameKind::End, end_frame("t2")).await;
    assert_eq!(a.active.drain("c1").await.sent, 1);
    assert_eq!(sa.received(), vec!["end:t2"]);
}

#[tokio::test]
async fn a_session_dying_with_a_waiting_row_leaves_the_row_for_its_successor() {
    let w = quiet(2).await;
    let (b, c) = (&w.replicas[0], &w.replicas[1]);
    let sb = b.attach("c1", streaming()).await;
    b.presence.unregister(sb.local);
    b.registry.disconnect("c1", &sb.token);
    drop(sb);
    until("the row to go", || async {
        b.presence.current_local(&b.registry, "c1").await.is_none()
    })
    .await;
    put(b, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert_eq!(rows(&w.pool, "c1").await[0].2, "pending");
    let mut sc = c.attach("c1", streaming()).await;
    assert_eq!(c.active.drain("c1").await.sent, 1);
    assert_eq!(sc.received(), vec!["end:t1"]);
}

#[tokio::test]
async fn a_notify_wakes_the_session_replica_without_waiting_for_the_poll() {
    let w = world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sb = b.attach("c1", streaming()).await;
    until("the listener to connect", || async { b.bus.connected() }).await;
    put(a, "c1", "t0", FrameKind::End, end_frame("t0")).await;
    b.active
        .spawn_drain(b.watch.clone(), &b.bus, LONG, w.shutdown.clone());
    // The loop's start scan sends t0 (a row written before the loop existed); from then on only a signal can wake it.
    let mut got = Vec::new();
    until("the start scan to send t0", || {
        got.extend(sb.received());
        let seen = got == vec!["end:t0"];
        async move { seen }
    })
    .await;
    put(a, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    let end_at = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut got = Vec::new();
    while got.is_empty() && tokio::time::Instant::now() < end_at {
        tokio::time::sleep(Duration::from_millis(25)).await;
        got = sb.received();
    }
    assert_eq!(
        got,
        vec!["end:t1"],
        "woken by kc_outbox, not by the 10 minute poll"
    );
}

#[tokio::test]
async fn the_resend_pass_never_sends_a_never_sent_row_and_never_repeats_what_the_drain_just_sent() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", acks()).await;
    w.set_acks("c1", true);
    // Stored, not drained: the drain's row, even when it is due.
    put(r, "c1", "t1", FrameKind::End, end_frame("t1")).await;
    let later = Utc::now() + chrono::Duration::hours(2);
    assert_eq!(
        sweep_active(&w.pool, &r.active, &r.registry, later)
            .await
            .unwrap()
            .resent,
        0
    );
    assert!(a.received().is_empty());
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(a.received(), vec!["end:t1"]);
    // Just sent: its next resend is in the future.
    assert_eq!(
        sweep_active(&w.pool, &r.active, &r.registry, Utc::now())
            .await
            .unwrap()
            .resent,
        0
    );
    assert_eq!(
        sweep_active(&w.pool, &r.active, &r.registry, later)
            .await
            .unwrap()
            .resent,
        1
    );
    assert_eq!(a.received(), vec!["end:t1"]);
}

#[tokio::test]
async fn approval_and_redact_rows_are_dropped_for_a_session_without_the_feature_and_sent_with_it() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut plain = r.attach("c1", streaming()).await;
    for (turn, kind) in [
        ("t1", FrameKind::ApprovalRequest),
        ("t2", FrameKind::Redact),
        ("t3", FrameKind::ApprovalResolved),
    ] {
        put(r, "c1", turn, kind, Vec::new()).await;
    }
    assert_eq!(r.active.drain("c1").await.sent, 0);
    assert!(plain.received().is_empty());
    assert!(rows(&w.pool, "c1")
        .await
        .iter()
        .all(|s| s.2 == "sent" && s.4 == Some(r.id)));
    let capable = Features {
        approvals: true,
        redaction: true,
        ..Features::default()
    };
    let mut full = r.attach("c1", capable).await;
    for (turn, kind) in [
        ("t4", FrameKind::ApprovalRequest),
        ("t5", FrameKind::Redact),
        ("t6", FrameKind::ApprovalResolved),
    ] {
        put(r, "c1", turn, kind, Vec::new()).await;
    }
    assert_eq!(r.active.drain("c1").await.sent, 3);
    assert_eq!(
        full.received(),
        vec!["approval_request", "redact", "approval_resolved"]
    );
}

#[tokio::test]
async fn a_start_and_an_end_sent_by_the_loops_drain_first_still_stream_and_answer_delivered() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mut a = r.attach("c1", streaming()).await;
    let sink = r.sink.clone();
    // The loop's drain is in flight (it holds the instance's drain lock) when the sink enqueues; it sends the Start before the sink's own
    // drain gets the lock, so the sink's own drain reports nothing.
    let held = r.active.hold_drain_for_test("c1").await;
    let turn = {
        let sink = sink.clone();
        tokio::spawn(async move {
            sink.bind_turn("t1", "c1");
            sink.send_start("t1", REF).await.unwrap();
        })
    };
    until("the Start row", || async {
        rows(&w.pool, "c1").await.len() == 1
    })
    .await;
    assert_eq!(
        r.active.drain_while_held_for_test("c1", &held).await.sent,
        1
    );
    drop(held);
    turn.await.unwrap();
    sink.send_chunk("t1", "hello").await.unwrap();
    assert_eq!(a.received(), vec!["start:t1", "chunk:t1"]);
    // The same for the End.
    let held = r.active.hold_drain_for_test("c1").await;
    let finish = {
        let sink = sink.clone();
        tokio::spawn(async move {
            sink.send_end("t1", "done", None, OutboundRich::default())
                .await
                .unwrap()
        })
    };
    until("the End row", || async {
        rows(&w.pool, "c1").await.len() == 2
    })
    .await;
    assert_eq!(
        r.active.drain_while_held_for_test("c1", &held).await.sent,
        1
    );
    drop(held);
    assert_eq!(finish.await.unwrap(), RouteOutcome::Delivered);
    assert_eq!(a.received(), vec!["end:t1"]);
}

#[tokio::test]
async fn an_end_sent_on_another_replica_clears_the_schedules_pending_delivery() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let user =
        kubeclaw_test_support::fixtures::insert_user(&w.pool, "sched-user", None, "active").await;
    let id = kubeclaw_test_support::fixtures::insert_schedule(
        &w.pool,
        user,
        "c1",
        REF,
        "p",
        kubeclaw_store::schedule::Trigger::Cron("0 0 9 * * *".into()),
    )
    .await;
    sqlx::query("UPDATE schedule SET last_turn_id = 't1', pending_delivery = true WHERE id = $1")
        .bind(id.0)
        .execute(&w.pool)
        .await
        .unwrap();
    let mut sb = b.attach("c1", streaming()).await;
    begin(a, "t1", "c1").await;
    assert_eq!(end(a, "t1").await, RouteOutcome::Buffered);
    let pending = || async {
        sqlx::query_scalar::<_, bool>("SELECT pending_delivery FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    assert!(
        pending().await,
        "the End is stored, not delivered: the schedule still waits"
    );
    assert_eq!(b.active.drain("c1").await.sent, 2);
    until("pending_delivery to clear", || async { !pending().await }).await;
    assert_eq!(sb.received(), vec!["start:t1", "end:t1"]);
}

#[tokio::test]
async fn an_owner_whose_adapter_is_on_another_replica_sees_that_adapters_features() {
    use kubeclaw_proto::channel::Features;
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _s = b
        .attach(
            "c1",
            Features {
                attachments: true,
                presence: true,
                ..Features::default()
            },
        )
        .await;
    bind(a, "t1", "c1");
    // No local session on A at all: the answers come from the table's current row.
    assert!(a.sink.accepts_attachments_for("t1", "c1").await);
    assert!(a.sink.presence_enabled_for("t1").await);
    let declared = a
        .sink
        .declared_features_for("t1")
        .await
        .expect("B's features");
    assert!(declared.attachments && declared.presence);
    // A plain adapter that attaches later is the current one, and the answers follow it.
    let _plain = b.attach("c1", Features::default()).await;
    assert!(!a.sink.accepts_attachments_for("t1", "c1").await);
    assert!(!a.sink.presence_enabled_for("t1").await);
    // Its own local session is read directly.
    let _own = a
        .attach(
            "c1",
            Features {
                attachments: true,
                ..Features::default()
            },
        )
        .await;
    assert!(a.sink.accepts_attachments_for("t1", "c1").await);
}
