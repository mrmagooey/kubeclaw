//! The outbound side of the drain (HA R11 Task 7, HA-D22): a draining replica starts no unsolicited work and claims no outbox row whose
//! target session is not open on it, so a peer sends what it stored. Races are forced with a halt hook, never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::collections::HashSet;
use std::time::Duration;

use chrono::Utc;
use kubeclaw_proto::channel::{Features, OutboundEnd};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::FrameKind;
use outbound_world::{until, world, Attached, Replica, World, HASH, REF};
use sqlx::PgPool;

const LONG: Duration = Duration::from_secs(600);

fn features(acks: bool) -> Features {
    Features {
        acks,
        streaming: true,
        ..Features::default()
    }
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

/// `(kind, state, claimed)` of the instance's rows in id order.
async fn rows(pool: &PgPool, instance: &str) -> Vec<(String, String, bool)> {
    sqlx::query_as("SELECT kind, state, claimed_by IS NOT NULL FROM channel_outbound WHERE channel_instance_id = $1 ORDER BY id")
        .bind(instance)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// What the drain does to the replica's sessions: the registry closes every one (no instance is busy).
async fn close_all(r: &Replica) {
    r.registry
        .close_sessions_except(&HashSet::new(), "draining")
        .await;
}

async fn current_is(w: &World, r: &Replica) {
    let pool = w.pool.clone();
    let id = r.id;
    until("the table names the replica's session", || {
        let pool = pool.clone();
        async move {
            kubeclaw_store::channel_session::current(&pool, "c1")
                .await
                .unwrap()
                .map(|s| s.instance)
                == Some(id)
        }
    })
    .await;
}

#[tokio::test]
async fn a_draining_replica_fires_no_schedule_task_follow_up_or_notice() {
    let w = world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let _sa = a.attach("c1", features(false)).await;
    let due = Utc::now() - chrono::Duration::seconds(60);
    // Before the drain A holds the current session: it answers yes to every unsolicited-work gate, B no.
    assert!(a.active.session_here("c1").await);
    assert!(a.active.may_fire_schedule("c1", due).await);
    assert!(!b.active.session_here("c1").await);
    assert!(!b.active.may_fire_schedule("c1", due).await);
    // The drain starts. Its session is still attached (the instance has a running turn): nothing unsolicited starts here any more.
    a.active.set_draining();
    assert!(!a.active.session_here("c1").await);
    assert!(!a.active.may_fire_schedule("c1", due).await);
    // The session closes and moves to the peer, which now fires (once: the rule names one replica).
    close_all(a).await;
    let _sb = b.attach("c1", features(false)).await;
    current_is(&w, b).await;
    assert!(b.active.session_here("c1").await);
    assert!(b.active.may_fire_schedule("c1", due).await);
    assert!(!a.active.may_fire_schedule("c1", due).await);
}

async fn end_during_drain(acks: bool) {
    let w = world(2, LONG).await;
    w.set_acks("c1", acks);
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let sa = a.attach("c1", features(acks)).await;
    // The turn ends while A drains and A cannot reach its session (it is closing): the End is only stored.
    a.active.set_draining();
    drop(sa);
    close_all(a).await;
    let out = a
        .active
        .enqueue("c1", "t1", REF, FrameKind::End, end_frame("t1"), false)
        .await
        .unwrap();
    assert!(matches!(
        out,
        kubeclaw_store::channel_outbound::Enqueued::Stored { .. }
    ));
    assert_eq!(a.active.drain("c1").await.sent, 0);
    // A peer's adapter session picks it up: exactly one End, on the peer.
    let mut sb: Attached = b.attach("c1", features(acks)).await;
    assert_eq!(b.active.drain("c1").await.sent, 1);
    assert_eq!(sb.received(), vec!["end:t1"]);
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert_eq!(a.active.drain("c1").await.sent, 0);
    let state = rows(&w.pool, "c1").await;
    assert_eq!(state.len(), 1, "{state:?}");
    assert_eq!(state[0].0, "end");
}

#[tokio::test]
async fn a_turn_that_ends_during_the_drain_has_its_end_delivered_by_a_peer_after_its_session_closes(
) {
    end_during_drain(false).await;
    end_during_drain(true).await;
}

#[tokio::test]
async fn a_draining_replica_claims_no_row_whose_target_session_is_not_open_here() {
    let w = world(2, LONG).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut sa = a.attach("c1", features(false)).await;
    a.active
        .enqueue("c1", "t1", REF, FrameKind::End, end_frame("t1"), false)
        .await
        .unwrap();
    // A's outbox drain has read its rows and holds its snapshot of open sessions; the halt hook stops it right there.
    let (reached, release) = a.active.pause_drain_after_read();
    let a2 = a.active.clone();
    let task = tokio::spawn(async move { a2.drain("c1").await });
    reached.notified().await;
    // The replica's drain takes the session's presence row away first (what `close_sessions_except` does before it closes the stream:
    // the stream is still open for a moment), then the halted outbox drain goes on.
    a.active.set_draining();
    a.presence.unregister_now(sa.local).await;
    release.notify_one();
    let report = task.await.unwrap();
    assert_eq!(report.sent, 0, "a closed session's row is not sent");
    assert!(sa.received().is_empty());
    close_all(a).await;
    assert_eq!(
        rows(&w.pool, "c1").await,
        vec![("end".into(), "pending".into(), false)],
        "the row is unclaimed"
    );
    // The peer sends it.
    let mut sb = b.attach("c1", features(false)).await;
    assert_eq!(b.active.drain("c1").await.sent, 1);
    assert_eq!(sb.received(), vec!["end:t1"]);
    let _ = HASH;
}

#[tokio::test]
async fn the_claim_fence_skips_a_row_whose_session_row_is_gone_while_the_local_mapping_stays() {
    // HA R11 fix wave I6: with the local mapping still in place, only the `EXISTS` on `channel_session` in `claim_on_session` stops
    // the draining replica from claiming the row (a plain `claim` would send it into the closing stream).
    let w = world(2, LONG).await;
    let a = &w.replicas[0];
    let mut sa = a.attach("c1", features(false)).await;
    a.active
        .enqueue("c1", "t1", REF, FrameKind::End, end_frame("t1"), false)
        .await
        .unwrap();
    let (reached, release) = a.active.pause_drain_after_read();
    let a2 = a.active.clone();
    let task = tokio::spawn(async move { a2.drain("c1").await });
    reached.notified().await;
    a.active.set_draining();
    let row = a
        .presence
        .uuid_of(sa.local)
        .expect("the session has a presence row");
    kubeclaw_store::channel_session::unregister(&w.pool, row)
        .await
        .unwrap();
    assert_eq!(
        a.presence.uuid_of(sa.local),
        Some(row),
        "the local mapping stays"
    );
    release.notify_one();
    let report = task.await.unwrap();
    assert_eq!(
        report.sent, 0,
        "a row whose session row is gone is not sent"
    );
    assert!(sa.received().is_empty());
    assert_eq!(
        rows(&w.pool, "c1").await,
        vec![("end".into(), "pending".into(), false)],
        "the row stays pending and unclaimed"
    );
}

#[tokio::test]
async fn a_locked_session_row_does_not_hold_the_session_close() {
    // HA R11 fix wave I3: the presence-row delete of each closing session is bounded; the stream still closes.
    let w = world(1, LONG).await;
    let a = &w.replicas[0];
    let sa = a.attach("c1", features(false)).await;
    let mut locker = w.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM channel_session WHERE channel_instance_id = 'c1' FOR UPDATE")
        .execute(&mut *locker)
        .await
        .unwrap();
    let closed = tokio::time::timeout(
        Duration::from_secs(30),
        a.registry
            .close_sessions_except(&HashSet::new(), "draining"),
    )
    .await
    .expect("the close returns while the row delete is blocked");
    assert_eq!(closed, 1);
    assert!(sa.token.is_cancelled(), "the stream is closed");
    locker.rollback().await.unwrap();
}
