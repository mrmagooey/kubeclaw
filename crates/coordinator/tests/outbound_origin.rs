//! Fix wave A of HA R9 (migration 0118): a turn's frames are delivered on the session the turn arrived on (its origin session) while that
//! session's replica is alive, else on the instance's current session; ordering and the stop at an unsendable row are per target session;
//! the drain reserves on the row's own target; a new conversation's Start and End are stored through the turn row. Every race is forced,
//! never timed.
mod common;
#[path = "common/outbound_world.rs"]
mod outbound_world;

use std::time::Duration;

use kubeclaw_coordinator::channel::outbound_route::{Outgoing, StreamTarget};
use kubeclaw_coordinator::channel::registry::RouteOutcome;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_proto::channel::{Approval, ApprovalRequest, Features, OutboundEnd, OutboundStart};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::FrameKind;
use kubeclaw_test_support::fixtures::insert_user;
use outbound_world::{make_dead, world, Replica, World, HASH, REF};
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Long enough that no poll wakes a watch or a drain inside a test; every pass is driven by the test.
const LONG: Duration = Duration::from_secs(600);

fn streaming() -> Features {
    Features {
        streaming: true,
        ..Features::default()
    }
}

fn approvals() -> Features {
    Features {
        streaming: true,
        approvals: true,
        ..Features::default()
    }
}

fn request() -> ApprovalRequest {
    ApprovalRequest {
        approval: Some(Approval {
            id: Uuid::new_v4().to_string(),
            conversation_ref: REF.into(),
            ..Default::default()
        }),
        arguments_json: "{}".into(),
        prompt_text: "prompt".into(),
    }
}

async fn quiet(n: usize) -> World {
    world(n, LONG).await
}

/// A turn of `c1` on `owner`, pinned to the session it arrived on (`None`: an unsolicited turn).
fn bind(
    owner: &Replica,
    turn: &str,
    pin: Option<kubeclaw_coordinator::channel::registry::SessionId>,
) {
    owner.sink.bind_turn(turn, "c1");
    if let Some(s) = pin {
        owner.sink.pin_turn(turn, s);
    }
}

async fn end(owner: &Replica, turn: &str) -> RouteOutcome {
    owner
        .sink
        .send_end(turn, "done", None, OutboundRich::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_turns_frames_go_to_the_session_it_arrived_on_not_the_newest_one() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    // S1 (older, with approvals) is on A where the message arrives; S2 (newer, none) is the current session on B.
    let mut s1 = a.attach("c1", approvals()).await;
    let mut s2 = b.attach("c1", streaming()).await;
    bind(a, "t1", Some(s1.local));
    a.sink.send_start("t1", REF).await.unwrap();
    assert!(
        a.sink.approvals_enabled_for("t1").await,
        "the origin session declared approvals"
    );
    assert_eq!(
        a.sink.send_approval_request("t1", "f1", request()).await,
        RouteOutcome::Delivered
    );
    a.sink.send_chunk("t1", "hello").await.unwrap();
    assert_eq!(end(a, "t1").await, RouteOutcome::Delivered);
    assert_eq!(
        s1.received(),
        vec!["start:t1", "approval_request", "chunk:t1", "end:t1"]
    );
    // B drains what is on its table too: nothing is for S2.
    assert_eq!(b.active.drain("c1").await.sent, 0);
    assert!(s2.received().is_empty());
}

#[tokio::test]
async fn an_origin_session_that_died_falls_back_to_the_current_session() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let s1 = a.attach("c1", streaming()).await;
    let mut s2 = b.attach("c1", streaming()).await;
    // The Start and the End of one turn are stored for S1, and A (S1's replica) never drains them.
    let origin = a.active.origin_of(Some(s1.local));
    assert!(origin.is_some());
    for (kind, frame) in [
        (
            FrameKind::Start,
            OutboundStart {
                turn_id: "t1".into(),
                conversation_ref: REF.into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
        (
            FrameKind::End,
            OutboundEnd {
                turn_id: "t1".into(),
                text: "done".into(),
                conversation_ref: REF.into(),
                ..Default::default()
            }
            .encode_to_vec(),
        ),
    ] {
        let out = Outgoing {
            instance: "c1",
            turn_id: "t1",
            conversation_ref: REF,
            kind,
            frame: &frame,
            require_session: false,
            require_approvals: false,
            origin,
        };
        a.active.enqueue_in_own_tx(&out).await.unwrap();
    }
    assert_eq!(
        b.active.drain("c1").await.sent,
        0,
        "the rows are S1's while A is alive"
    );
    make_dead(&w.pool, a.id).await;
    assert_eq!(b.active.drain("c1").await.sent, 2);
    assert_eq!(s2.received(), vec!["start:t1", "end:t1"]);
}

#[tokio::test]
async fn an_unpinned_turn_goes_to_the_current_session() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut s1 = a.attach("c1", streaming()).await;
    let mut s2 = b.attach("c1", streaming()).await;
    // A schedule's turn arrives on no session.
    bind(a, "t1", None);
    a.sink.send_start("t1", REF).await.unwrap();
    assert_eq!(end(a, "t1").await, RouteOutcome::Buffered);
    assert_eq!(b.active.drain("c1").await.sent, 2);
    assert_eq!(s2.received(), vec!["start:t1", "end:t1"]);
    assert!(s1.received().is_empty());
}

#[tokio::test]
async fn a_row_for_a_session_that_cannot_take_it_does_not_block_another_sessions_rows() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    // S1's channel holds one frame nobody read: it is full. S2 is the current session.
    let mut s1 = r.attach_sized("c1", streaming(), HASH, 1).await;
    let mut s2 = r.attach("c1", streaming()).await;
    r.registry.route_chunk_to(
        "c1",
        kubeclaw_proto::channel::OutboundChunk::default(),
        Some(s1.local),
    );
    bind(r, "t1", Some(s1.local));
    bind(r, "t2", None);
    // S1's Start is older than S2's, and cannot be sent.
    r.sink.send_start("t1", REF).await.unwrap();
    r.sink.send_start("t2", REF).await.unwrap();
    assert_eq!(s2.received(), vec!["start:t2"]);
    let report = r.active.drain("c1").await;
    assert_eq!((report.sent, report.waiting), (0, 1), "{report:?}");
    // S1 reads its chunk; its row goes.
    assert_eq!(s1.received(), vec!["chunk:"]);
    assert_eq!(r.active.drain("c1").await.sent, 1);
    assert_eq!(s1.received(), vec!["start:t1"]);
}

#[tokio::test]
async fn the_drain_reserves_on_the_rows_target_when_the_registry_pointer_and_the_table_disagree() {
    let w = quiet(1).await;
    let r = &w.replicas[0];
    let mk = || mpsc::channel(16);
    let ((tx2, mut rx2), (tx1, _rx1)) = (mk(), mk());
    // The registry's routing pointer is the most recent local attach (L1); the table's current session is the higher attach_seq (L2).
    let (_t2, l2) = r
        .registry
        .attach_session("c1".into(), streaming(), tx2, HASH.into());
    let (_t1, l1) = r
        .registry
        .attach_session("c1".into(), streaming(), tx1, HASH.into());
    r.presence
        .register("c1", l1, &streaming(), HASH)
        .await
        .unwrap();
    r.presence
        .register("c1", l2, &streaming(), HASH)
        .await
        .unwrap();
    assert_eq!(r.registry.current_session_id("c1"), Some(l1));
    assert_eq!(r.presence.current_local(&r.registry, "c1").await, Some(l2));
    bind(r, "t1", None);
    r.sink.send_start("t1", REF).await.unwrap();
    assert_eq!(end(r, "t1").await, RouteOutcome::Delivered);
    let mut got = Vec::new();
    while let Ok(m) = rx2.try_recv() {
        got.push(outbound_world::label(&m.unwrap()));
    }
    assert_eq!(got, vec!["start:t1", "end:t1"]);
}

async fn turn_row(pool: &PgPool, id: Uuid, conv_ref: &str) {
    let user = insert_user(pool, &format!("u-{id}"), None, "active").await;
    sqlx::query(
        "INSERT INTO turn (id, kind, channel_instance_id, conversation_ref, principal_id, state, owner_instance, lease_until) \
         VALUES ($1, 'inbound', 'c1', $2, $3, 'running', $4, now() + interval '1 minute')",
    )
    .bind(id)
    .bind(conv_ref)
    .bind(user)
    .bind(Uuid::from_u128(9))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test]
async fn the_first_message_of_a_brand_new_conversation_streams_once_to_its_origin_session() {
    let w = quiet(2).await;
    let (a, b) = (&w.replicas[0], &w.replicas[1]);
    let mut s1 = a.attach("c1", streaming()).await;
    let mut s2 = b.attach("c1", streaming()).await;
    // No conversation row exists for this reference; the turn row does (R7 admission inserts it before the Start is sent).
    let turn = Uuid::new_v4();
    turn_row(&w.pool, turn, "brand-new").await;
    let t = turn.to_string();
    bind(a, &t, Some(s1.local));
    a.sink.send_start(&t, "brand-new").await.unwrap();
    // run_turn sends the Start again: it dedupes and does not reset the streaming state.
    a.sink.send_start(&t, "brand-new").await.unwrap();
    assert_eq!(
        a.active.streams.target(&t),
        StreamTarget::Route(Some(s1.local))
    );
    a.sink.send_chunk(&t, "hi").await.unwrap();
    assert_eq!(end(a, &t).await, RouteOutcome::Delivered);
    assert_eq!(
        s1.received(),
        vec![
            format!("start:{t}"),
            format!("chunk:{t}"),
            format!("end:{t}")
        ]
    );
    assert!(s2.received().is_empty());
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_outbound")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(n, 2, "one Start row and one End row");
}
