//! Tool approval (spec 4.4): `send_ephemeral_reply` delivers a one-shot Start+End on a fresh turn id, live only, pinned to
//! the running turn's originating session, never stored in `channel_outbound`.

use std::sync::Arc;

use kubeclaw_coordinator::channel::outbox::wire;
use kubeclaw_coordinator::channel::registry::SessionId;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink};
use kubeclaw_coordinator::{ConnectionRegistry, RegistryOutboundSink, RouteOutcome};
use kubeclaw_proto::channel::{
    coordinator_msg, CoordinatorMsg, Features, OutboundEnd, OutboundOrigin, OutboundStart,
};
use kubeclaw_store::conversation::load_or_create_conversation;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tonic::Status;

type Rx = mpsc::Receiver<Result<CoordinatorMsg, Status>>;
const REF: &str = "conv-1";

fn plain() -> Features {
    Features {
        streaming: true,
        max_message_bytes: 65_536,
        ..Default::default()
    }
}

fn acking() -> Features {
    Features {
        acks: true,
        ..plain()
    }
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential("cred"))
        .execute(pool)
        .await
        .unwrap();
}

struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
}

async fn world(acks: bool) -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan").await;
    load_or_create_conversation(&pool, "chan", REF)
        .await
        .unwrap();
    let registry = Arc::new(ConnectionRegistry::new());
    wire(&registry, pool.clone());
    registry.set_instance_acks("chan", acks);
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    sink.set_pool(pool.clone());
    World {
        pool,
        _g: g,
        registry,
        sink,
    }
}

fn attach(
    reg: &ConnectionRegistry,
    f: Features,
) -> (Arc<tokio_util::sync::CancellationToken>, SessionId, Rx) {
    let (tx, rx) = mpsc::channel(16);
    let (t, id) = reg.attach_session("chan".to_string(), f, tx, "h".to_string());
    (t, id, rx)
}

#[derive(Debug)]
enum Frame {
    Start(OutboundStart),
    End(OutboundEnd),
}

fn drain(rx: &mut Rx) -> Vec<Frame> {
    let mut v = Vec::new();
    while let Ok(m) = rx.try_recv() {
        match m.unwrap().payload {
            Some(coordinator_msg::Payload::OutboundStart(s)) => v.push(Frame::Start(s)),
            Some(coordinator_msg::Payload::OutboundEnd(e)) => v.push(Frame::End(e)),
            _ => {}
        }
    }
    v
}

fn bind_running(w: &World, session: SessionId) {
    w.sink.bind_turn("run", "chan");
    w.sink.pin_turn("run", session);
}

#[tokio::test]
async fn ephemeral_reply_goes_to_the_pinned_session_even_with_another_attached() {
    let w = world(false).await;
    let (_ta, a, mut rx_a) = attach(&w.registry, plain());
    let (_tb, _b, mut rx_b) = attach(&w.registry, plain());
    bind_running(&w, a);
    let outcome = w
        .sink
        .send_ephemeral_reply("run", "fresh", REF, "hello")
        .await;
    assert_eq!(outcome, RouteOutcome::Delivered);
    let frames = drain(&mut rx_a);
    assert_eq!(frames.len(), 2, "{frames:?}");
    match (&frames[0], &frames[1]) {
        (Frame::Start(s), Frame::End(e)) => {
            assert_eq!(s.turn_id, "fresh");
            assert_eq!(s.conversation_ref, REF);
            assert_eq!(s.origin, OutboundOrigin::OriginReply as i32);
            assert_eq!(s.idempotency_key, "");
            assert_eq!(e.turn_id, "fresh");
            assert_eq!(e.text, "hello");
            assert!(e.error.is_none());
        }
        other => panic!("unexpected frames {other:?}"),
    }
    assert!(drain(&mut rx_b).is_empty(), "the other session saw nothing");
}

#[tokio::test]
async fn ephemeral_reply_is_never_stored() {
    let w = world(true).await;
    let (token, a, mut rx) = attach(&w.registry, acking());
    bind_running(&w, a);
    let outcome = w
        .sink
        .send_ephemeral_reply("run", "fresh", REF, "hello")
        .await;
    assert_eq!(outcome, RouteOutcome::Delivered);
    assert_eq!(drain(&mut rx).len(), 2);
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM channel_outbound WHERE turn_id = 'fresh'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 0);
    // Reconnect: nothing is replayed.
    w.registry.disconnect("chan", &token);
    let (_t2, _a2, mut rx2) = attach(&w.registry, acking());
    assert!(
        drain(&mut rx2).is_empty(),
        "nothing replayed after reconnect"
    );
}

#[tokio::test]
async fn running_turn_bindings_are_untouched() {
    let w = world(false).await;
    let (_ta, a, mut rx_a) = attach(&w.registry, plain());
    let (_tb, _b, mut rx_b) = attach(&w.registry, plain());
    bind_running(&w, a);
    assert_eq!(
        w.sink
            .send_ephemeral_reply("run", "fresh", REF, "hello")
            .await,
        RouteOutcome::Delivered
    );
    drain(&mut rx_a);
    let out = w
        .sink
        .send_end("run", "done", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(out, RouteOutcome::Delivered);
    let frames = drain(&mut rx_a);
    assert!(
        matches!(&frames[..], [Frame::End(e)] if e.turn_id == "run" && e.text == "done"),
        "{frames:?}"
    );
    assert!(drain(&mut rx_b).is_empty());
    // The fresh turn's binding and state were released.
    let late = w
        .sink
        .send_end("fresh", "x", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(late, RouteOutcome::UnknownInstance);
}

#[tokio::test]
async fn running_turn_keeps_its_pin_after_an_ephemeral_reply() {
    let w = world(false).await;
    let (_ta, a, mut rx_a) = attach(&w.registry, plain());
    let (_tb, _b, mut rx_b) = attach(&w.registry, plain());
    bind_running(&w, a);
    // Two prompts in one turn, distinct fresh ids, both to A.
    for id in ["f1", "f2"] {
        assert_eq!(
            w.sink.send_ephemeral_reply("run", id, REF, "p").await,
            RouteOutcome::Delivered
        );
    }
    assert_eq!(drain(&mut rx_a).len(), 4);
    assert!(drain(&mut rx_b).is_empty());
}

#[tokio::test]
async fn non_delivered_outcomes() {
    let w = world(false).await;
    // Never bound.
    assert_eq!(
        w.sink
            .send_ephemeral_reply("ghost", "fresh", REF, "x")
            .await,
        RouteOutcome::UnknownInstance
    );
    // Bound, but the session is gone.
    let (t, a, rx) = attach(&w.registry, plain());
    bind_running(&w, a);
    w.registry.disconnect("chan", &t);
    drop(rx);
    assert_eq!(
        w.sink.send_ephemeral_reply("run", "fresh", REF, "x").await,
        RouteOutcome::Dropped
    );
    // Nothing was queued for a later session either.
    let (_t2, _a2, mut rx2) = attach(&w.registry, plain());
    assert!(drain(&mut rx2).is_empty(), "no orphan Start replayed");
}

#[test]
fn unbuffered_start_with_no_session_is_dropped_and_never_replayed() {
    let registry = ConnectionRegistry::new();
    let start = OutboundStart {
        turn_id: "fresh".into(),
        ..Default::default()
    };
    let (t0, _id0, _rx0) = attach(&registry, plain());
    registry.disconnect("chan", &t0);
    // Non-acks instance, nobody attached: `route_start_to` would queue; the unbuffered route must not.
    assert_eq!(
        registry.route_start_unbuffered_to("chan", start, None),
        RouteOutcome::Dropped
    );
    let (_t, _id, mut rx) = attach(&registry, plain());
    assert!(
        drain(&mut rx).is_empty(),
        "no orphan Start replayed on attach"
    );
}
