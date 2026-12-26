//! #155 (durable channel delivery): the coordinator side that stores `OutboundEnd` frames for instances whose adapter
//! declared `Features.acks` and delivers them through the registry: live, on attach, and never twice.
//!
//! Part one drives the real `RegistryOutboundSink` + `ConnectionRegistry` + Postgres in process (no gRPC); part two goes
//! through the real gRPC service (`Register` handling, redelivery on attach, a real turn).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::outbox::{redeliver_pending, wire};
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::{OutboundRich, OutboundSink, TurnDeps};
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink, RouteOutcome,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    Register,
};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::{enqueue, pending_for_instance, EnqueueOutcome};
use kubeclaw_store::conversation::load_or_create_conversation;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::{Request, Status};

type Rx = mpsc::Receiver<Result<CoordinatorMsg, Status>>;
const REF: &str = "room-1";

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

async fn insert_channel(pool: &PgPool, id: &str, credential: &str) {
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
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential(credential))
    .execute(pool)
    .await
    .unwrap();
}

/// A pool, a registry with the redelivery hook wired, and a sink with the pool set, for instance `chan-a` (acks flag
/// on, conversation `REF` existing) and `chan-plain` (flag off).
struct World {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    registry: Arc<ConnectionRegistry>,
    sink: Arc<RegistryOutboundSink>,
}

async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    for i in ["chan-a", "chan-plain"] {
        insert_channel(&pool, i, "cred").await;
        load_or_create_conversation(&pool, i, REF).await.unwrap();
    }
    let registry = Arc::new(ConnectionRegistry::new());
    wire(&registry, pool.clone());
    registry.set_instance_acks("chan-a", true);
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
    instance: &str,
    f: Features,
    cap: usize,
) -> (
    Arc<tokio_util::sync::CancellationToken>,
    kubeclaw_coordinator::channel::registry::SessionId,
    Rx,
) {
    let (tx, rx) = mpsc::channel(cap);
    let (t, id) = reg.attach_session(instance.to_string(), f, tx, "h".to_string());
    (t, id, rx)
}

/// The turn's terminal message through the sink, exactly as a finished turn produces it.
async fn finish_turn(
    sink: &RegistryOutboundSink,
    instance: &str,
    turn: &str,
    conv_ref: &str,
    text: &str,
) -> RouteOutcome {
    sink.bind_turn(turn, instance);
    sink.send_start(turn, conv_ref).await.unwrap();
    sink.send_end(turn, text, None, OutboundRich::default())
        .await
        .unwrap()
}

fn drain_ends(rx: &mut Rx) -> Vec<OutboundEnd> {
    let mut v = Vec::new();
    while let Ok(m) = rx.try_recv() {
        if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.unwrap().payload {
            v.push(e);
        }
    }
    v
}

async fn row_count(pool: &PgPool, instance: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM channel_outbound WHERE channel_instance_id = $1")
        .bind(instance)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn wait_for<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    for _ in 0..200 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_finished_turn_is_stored_and_delivered_live_to_an_acks_session() {
    let w = world().await;
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    let outcome = finish_turn(&w.sink, "chan-a", "t1", REF, "hello").await;
    assert_eq!(outcome, RouteOutcome::Delivered);
    let ends = drain_ends(&mut rx);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].text, "hello");
    let rows = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows.len(), 1, "stored before it was acked");
    assert_eq!(rows[0].turn_id, "t1");
    assert_eq!(rows[0].conversation_ref, REF);
    assert_eq!(
        OutboundEnd::decode(rows[0].end_frame.as_slice()).unwrap(),
        ends[0]
    );
}

#[tokio::test]
async fn an_end_with_no_live_session_is_stored_only_then_redelivered_when_an_acks_session_attaches()
{
    let w = world().await;
    let outcome = finish_turn(&w.sink, "chan-a", "t1", REF, "while away").await;
    assert_eq!(outcome, RouteOutcome::Buffered);
    assert_eq!(row_count(&w.pool, "chan-a").await, 1);

    let fired = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let f = fired.clone();
    w.registry.set_on_redelivered(Arc::new(move |t: &str| {
        f.lock().unwrap().push(t.to_string())
    }));

    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery mark_sent", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let ends = drain_ends(&mut rx);
    assert_eq!(ends.len(), 1, "exactly one copy");
    assert_eq!(ends[0].turn_id, "t1");
    assert_eq!(ends[0].text, "while away");
    assert_eq!(
        *fired.lock().unwrap(),
        vec!["t1".to_string()],
        "on_redelivered fires for a redelivered end"
    );
    assert_eq!(
        row_count(&w.pool, "chan-a").await,
        1,
        "still stored until acked"
    );
}

#[tokio::test]
async fn nothing_is_held_in_memory_for_an_acks_instance_and_a_start_with_no_session_is_dropped() {
    let w = world().await;
    let (token, _id, rx) = attach(&w.registry, "chan-a", acking(), 8);
    w.registry.disconnect("chan-a", &token);
    drop(rx);
    finish_turn(&w.sink, "chan-a", "t1", REF, "x").await;
    // A new acks session gets the stored end via the database redelivery path, once (not also from a memory queue).
    let (_t, _id, mut rx2) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let msgs: Vec<_> = std::iter::from_fn(|| rx2.try_recv().ok()).collect();
    assert_eq!(msgs.len(), 1, "one End, and no replayed Start: {msgs:?}");
}

#[tokio::test]
async fn the_originating_session_pin_is_ignored_and_a_plain_session_never_gets_a_stored_end() {
    let w = world().await;
    let (_ta, _acks_id, mut rx_acks) = attach(&w.registry, "chan-a", acking(), 8);
    let (_tp, plain_id, mut rx_plain) = attach(&w.registry, "chan-a", plain(), 8);
    // The turn came in on the (newer) plain session.
    w.sink.bind_turn("t1", "chan-a");
    w.sink.pin_turn("t1", plain_id);
    w.sink.send_start("t1", REF).await.unwrap();
    let outcome = w
        .sink
        .send_end("t1", "answer", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(outcome, RouteOutcome::Delivered);
    assert_eq!(drain_ends(&mut rx_acks).len(), 1);
    assert!(
        drain_ends(&mut rx_plain).is_empty(),
        "stored ends never reach a non-acks session"
    );
    assert_eq!(row_count(&w.pool, "chan-a").await, 1);
}

#[tokio::test]
async fn with_only_plain_sessions_live_the_end_is_stored_and_nothing_is_sent() {
    let w = world().await;
    let (_tp, _id, mut rx_plain) = attach(&w.registry, "chan-a", plain(), 8);
    let outcome = finish_turn(&w.sink, "chan-a", "t1", REF, "x").await;
    assert_eq!(outcome, RouteOutcome::Buffered);
    assert!(drain_ends(&mut rx_plain).is_empty());
    assert_eq!(row_count(&w.pool, "chan-a").await, 1);
    // When an acks session finally attaches it receives it.
    let (_ta, _id, mut rx_acks) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    assert_eq!(drain_ends(&mut rx_acks).len(), 1);
    assert!(drain_ends(&mut rx_plain).is_empty());
}

#[tokio::test]
async fn an_end_for_a_conversation_that_does_not_exist_is_live_only_and_never_stored() {
    let w = world().await;
    // With a live session: delivered, nothing stored.
    let (token, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    let outcome = finish_turn(&w.sink, "chan-a", "t1", "never-created", "refused").await;
    assert_eq!(outcome, RouteOutcome::Delivered);
    assert_eq!(drain_ends(&mut rx).len(), 1);
    // Without one: dropped, nothing stored, nothing queued in memory.
    w.registry.disconnect("chan-a", &token);
    drop(rx);
    let outcome = finish_turn(&w.sink, "chan-a", "t2", "never-created", "refused").await;
    assert_eq!(outcome, RouteOutcome::Dropped);
    assert_eq!(row_count(&w.pool, "chan-a").await, 0);
    let (_t, _id, mut rx2) = attach(&w.registry, "chan-a", acking(), 8);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        drain_ends(&mut rx2).is_empty(),
        "the dropped end is not replayed"
    );
}

#[tokio::test]
async fn a_turn_finishing_after_its_conversation_was_erased_does_not_restore_its_reply() {
    let w = world().await;
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    w.sink.bind_turn("t1", "chan-a");
    w.sink.send_start("t1", REF).await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE channel_instance_id = 'chan-a'")
        .execute(&w.pool)
        .await
        .unwrap();
    let outcome = w
        .sink
        .send_end("t1", "private reply", None, OutboundRich::default())
        .await
        .unwrap();
    assert_eq!(
        outcome,
        RouteOutcome::Delivered,
        "still sent live to the connected adapter"
    );
    assert_eq!(drain_ends(&mut rx).len(), 1);
    assert_eq!(
        row_count(&w.pool, "chan-a").await,
        0,
        "reply text must not be re-stored"
    );
}

#[tokio::test]
async fn a_database_error_on_enqueue_falls_back_to_the_in_memory_path_and_keeps_the_live_send() {
    let w = world().await;
    sqlx::query("DROP TABLE channel_outbound")
        .execute(&w.pool)
        .await
        .unwrap();
    // Live: still delivered.
    let (token, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    let outcome = finish_turn(&w.sink, "chan-a", "t1", REF, "live").await;
    assert_eq!(outcome, RouteOutcome::Delivered);
    assert_eq!(drain_ends(&mut rx).len(), 1);
    // Away: buffered in memory (today's path), redelivered by the registry's own drain on attach.
    w.registry.disconnect("chan-a", &token);
    drop(rx);
    let outcome = finish_turn(&w.sink, "chan-a", "t2", REF, "away").await;
    assert_eq!(outcome, RouteOutcome::Buffered);
    let (_t, _id, mut rx2) = attach(&w.registry, "chan-a", acking(), 8);
    let ends = drain_ends(&mut rx2);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].turn_id, "t2");
}

#[tokio::test]
async fn a_non_acks_instance_is_unchanged_nothing_stored_and_the_memory_buffer_redelivers() {
    let w = world().await;
    let outcome = finish_turn(&w.sink, "chan-plain", "t1", REF, "x").await;
    // Never attached in this process: unknown instance, exactly as before.
    assert_eq!(outcome, RouteOutcome::UnknownInstance);
    let (token, _id, rx) = attach(&w.registry, "chan-plain", plain(), 8);
    w.registry.disconnect("chan-plain", &token);
    drop(rx);
    let outcome = finish_turn(&w.sink, "chan-plain", "t2", REF, "y").await;
    assert_eq!(outcome, RouteOutcome::Buffered);
    assert_eq!(
        row_count(&w.pool, "chan-plain").await,
        0,
        "nothing stored for a non-acks instance"
    );
    let (_t, _id, mut rx2) = attach(&w.registry, "chan-plain", plain(), 8);
    let ends = drain_ends(&mut rx2);
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].turn_id, "t2");
}

#[tokio::test]
async fn the_live_send_and_the_attach_redelivery_of_one_stored_end_deliver_once() {
    let w = world().await;
    let (_t, id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    // Redelivery first, then the live route of the same end (the race, in both orders).
    for (turn, redelivery_first) in [("t1", true), ("t2", false)] {
        let end = OutboundEnd {
            turn_id: turn.into(),
            text: turn.into(),
            conversation_ref: REF.into(),
            ..Default::default()
        };
        assert_eq!(
            enqueue(&w.pool, "chan-a", turn, REF, &end.encode_to_vec())
                .await
                .unwrap(),
            EnqueueOutcome::Stored
        );
        if redelivery_first {
            redeliver_pending(&w.pool, &w.registry, "chan-a", id)
                .await
                .unwrap();
            assert_eq!(
                w.registry.route_stored_end("chan-a", end, None),
                RouteOutcome::Deduped
            );
        } else {
            assert_eq!(
                w.registry.route_stored_end("chan-a", end, None),
                RouteOutcome::Delivered
            );
            redeliver_pending(&w.pool, &w.registry, "chan-a", id)
                .await
                .unwrap();
        }
    }
    let got: Vec<String> = drain_ends(&mut rx).into_iter().map(|e| e.turn_id).collect();
    assert_eq!(got.iter().filter(|t| *t == "t1").count(), 1, "{got:?}");
    assert_eq!(got.iter().filter(|t| *t == "t2").count(), 1, "{got:?}");
}

#[tokio::test]
async fn redelivery_sends_in_id_order_stops_at_a_full_channel_and_resumes_past_what_went_out() {
    let w = world().await;
    let (_t, id, mut rx) = attach(&w.registry, "chan-a", acking(), 2);
    // Let the attach-time pass (which found nothing) finish before rows exist, so the passes below are the only ones.
    tokio::time::sleep(Duration::from_millis(200)).await;
    for t in ["t1", "t2", "t3", "t4", "t5"] {
        let end = OutboundEnd {
            turn_id: t.into(),
            conversation_ref: REF.into(),
            ..Default::default()
        };
        enqueue(&w.pool, "chan-a", t, REF, &end.encode_to_vec())
            .await
            .unwrap();
    }
    let mut passes = Vec::new();
    for _ in 0..4 {
        let sent = redeliver_pending(&w.pool, &w.registry, "chan-a", id)
            .await
            .unwrap();
        passes.push((
            sent,
            drain_ends(&mut rx)
                .into_iter()
                .map(|e| e.turn_id)
                .collect::<Vec<_>>(),
        ));
    }
    assert_eq!(
        passes[0],
        (2, vec!["t1".to_string(), "t2".to_string()]),
        "stops at the full channel: {passes:?}"
    );
    assert_eq!(
        passes[1],
        (2, vec!["t3".to_string(), "t4".to_string()]),
        "resumes past what went out: {passes:?}"
    );
    assert_eq!(passes[2], (1, vec!["t5".to_string()]), "{passes:?}");
    assert_eq!(
        passes[3],
        (0, vec![]),
        "everything went out exactly once: {passes:?}"
    );
    let rows = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert!(
        rows.iter().all(|r| r.attempts == 1),
        "each recorded as sent once"
    );
}

fn rich_with_attachment() -> OutboundRich {
    OutboundRich {
        attachments: vec![kubeclaw_proto::channel::AttachmentRef {
            uri: format!("blob:sha256:{}", "a".repeat(64)),
            mime: "image/png".into(),
            size: 3,
            sha256: "a".repeat(64),
            ..Default::default()
        }],
        consulted_links: vec![kubeclaw_proto::channel::Link {
            uri: "https://example.test".into(),
            title: "t".into(),
        }],
        ..Default::default()
    }
}

async fn finish_with_rich(w: &World, turn: &str) -> RouteOutcome {
    w.sink.bind_turn(turn, "chan-a");
    w.sink.send_start(turn, REF).await.unwrap();
    w.sink
        .send_end(turn, "body", None, rich_with_attachment())
        .await
        .unwrap()
}

#[tokio::test]
async fn an_end_stored_with_no_session_keeps_its_rich_content_and_is_gated_by_the_attaching_session(
) {
    let w = world().await;
    assert_eq!(finish_with_rich(&w, "t1").await, RouteOutcome::Buffered);
    let stored = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    let stored = OutboundEnd::decode(stored[0].end_frame.as_slice()).unwrap();
    assert_eq!(
        stored.attachments.len(),
        1,
        "stored whole, not gated by default features"
    );
    assert_eq!(stored.consulted_links.len(), 1);
    // A session declaring attachments and links receives it whole.
    let (_t, _id, mut rx) = attach(
        &w.registry,
        "chan-a",
        Features {
            attachments: true,
            consulted_links: true,
            ..acking()
        },
        8,
    );
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let got = drain_ends(&mut rx);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].attachments.len(), 1);
    assert_eq!(got[0].consulted_links.len(), 1);
    assert_eq!(got[0].text, "body");
}

#[tokio::test]
async fn the_same_stored_end_goes_to_a_session_without_attachments_as_a_note() {
    let w = world().await;
    assert_eq!(finish_with_rich(&w, "t1").await, RouteOutcome::Buffered);
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let got = drain_ends(&mut rx);
    assert_eq!(got.len(), 1);
    assert!(got[0].attachments.is_empty() && got[0].consulted_links.is_empty());
    assert!(
        got[0].text.starts_with("body\n\n"),
        "note appended: {:?}",
        got[0].text
    );
    // The row still holds the whole end for a later, richer session.
    let stored = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(
        OutboundEnd::decode(stored[0].end_frame.as_slice())
            .unwrap()
            .attachments
            .len(),
        1
    );
}

#[tokio::test]
async fn a_live_send_counts_as_a_send_attempts_one_and_the_resend_is_backed_off() {
    let w = world().await;
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    assert_eq!(
        finish_turn(&w.sink, "chan-a", "t1", REF, "x").await,
        RouteOutcome::Delivered
    );
    assert_eq!(drain_ends(&mut rx).len(), 1);
    let rows = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows[0].attempts, 1);
    let due = kubeclaw_store::channel_outbound::due_resends(&w.pool, chrono::Utc::now(), 10)
        .await
        .unwrap();
    assert!(
        due.is_empty(),
        "next_resend_at is in the future after a live send"
    );
    // A racing ack that already deleted the row makes the bookkeeping a no-op.
    assert!(
        kubeclaw_store::channel_outbound::ack(&w.pool, "chan-a", "t1")
            .await
            .unwrap()
    );
    assert!(
        !kubeclaw_store::channel_outbound::mark_sent_by_turn(&w.pool, "chan-a", "t1")
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn an_end_sent_live_to_a_session_that_dropped_unacked_is_redelivered_once_to_the_next_acks_session(
) {
    let w = world().await;
    let (t1, _id, mut rx1) = attach(&w.registry, "chan-a", acking(), 8);
    assert_eq!(
        finish_turn(&w.sink, "chan-a", "t1", REF, "x").await,
        RouteOutcome::Delivered
    );
    assert_eq!(drain_ends(&mut rx1).len(), 1);
    w.registry.disconnect("chan-a", &t1);
    drop(rx1);
    let (_t2, _id2, mut rx2) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        drain_ends(&mut rx2).len(),
        1,
        "exactly once to the new session"
    );
}

#[tokio::test]
async fn a_resend_before_the_ack_goes_to_the_pinned_session_not_the_newest() {
    let w = world().await;
    let (_ta, a, mut rx_a) = attach(&w.registry, "chan-a", acking(), 8);
    let (_tb, _b, mut rx_b) = attach(&w.registry, "chan-a", acking(), 8);
    w.sink.bind_turn("t1", "chan-a");
    w.sink.pin_turn("t1", a);
    w.sink.send_start("t1", REF).await.unwrap();
    assert_eq!(
        w.sink
            .send_end("t1", "for A", None, OutboundRich::default())
            .await
            .unwrap(),
        RouteOutcome::Delivered
    );
    assert_eq!(drain_ends(&mut rx_a).len(), 1);
    // A resend tick falls due before A has acked.
    let report = kubeclaw_coordinator::channel::outbox::resend_pass(&w.pool, &w.registry, later())
        .await
        .unwrap();
    assert_eq!(report.resent, 1);
    let got = drain_ends(&mut rx_a);
    assert_eq!(got.len(), 1, "the resend goes back to A");
    assert_eq!(got[0].text, "for A");
    assert!(
        drain_ends(&mut rx_b).is_empty(),
        "B never holds A's reply"
    );
}

// ---------------- part two: the real gRPC service ----------------

struct Server_ {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    registry: Arc<ConnectionRegistry>,
    addr: std::net::SocketAddr,
}

async fn spawn(llm: FakeLlm) -> Server_ {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-a", "cred").await;
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry.clone(), deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    Server_ {
        pool,
        _g: g,
        registry,
        addr,
    }
}

fn register(instance: &str, features: Features) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".to_string(),
            features: Some(features),
        })),
    }
}

async fn connect(
    s: &Server_,
    features: Features,
) -> (
    mpsc::Sender<ChannelMsg>,
    tonic::Streaming<CoordinatorMsg>,
    kubeclaw_proto::channel::Registered,
) {
    let mut client = ChannelServiceClient::connect(format!("http://{}", s.addr))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register("chan-a", features)).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Some(coordinator_msg::Payload::Registered(r)) = first.payload else {
        panic!("expected Registered first, got {first:?}");
    };
    (tx, stream, r)
}

async fn next_end(stream: &mut tonic::Streaming<CoordinatorMsg>) -> OutboundEnd {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = stream.message().await.unwrap().expect("stream ended");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                return e;
            }
        }
    })
    .await
    .expect("an OutboundEnd within 10s")
}

async fn acks_column(pool: &PgPool) -> bool {
    sqlx::query_scalar("SELECT acks FROM channel_instance WHERE id = 'chan-a'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn register_stores_the_declared_acks_flag_updates_the_cache_and_echoes_it() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    assert!(!s.registry.instance_acks("chan-a"));
    let (_tx, _stream, registered) = connect(&s, acking()).await;
    assert!(
        registered.effective_features.unwrap().acks,
        "Registered.effective_features echoes acks"
    );
    assert!(acks_column(&s.pool).await);
    assert!(s.registry.instance_acks("chan-a"));
    let (_tx2, _stream2, registered2) = connect(&s, plain()).await;
    assert!(!registered2.effective_features.unwrap().acks);
    assert!(!acks_column(&s.pool).await, "latest Register wins");
    assert!(!s.registry.instance_acks("chan-a"));
}

#[tokio::test]
async fn flipping_acks_true_to_false_expires_the_pending_rows_and_they_are_never_sent() {
    // Process-global counter, parallel tests: assert it rose by at least this row.
    let gave_up_before = kubeclaw_coordinator::outbox_metrics::gave_up_total("channel_outbound");
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    let (tx, stream, _r) = connect(&s, acking()).await;
    drop((tx, stream));
    wait_for("session end", || async {
        !s.registry.has_session("chan-a")
    })
    .await;
    let end = OutboundEnd {
        turn_id: "old".into(),
        text: "stale".into(),
        conversation_ref: REF.into(),
        ..Default::default()
    };
    enqueue(&s.pool, "chan-a", "old", REF, &end.encode_to_vec())
        .await
        .unwrap();
    let (_tx, mut stream, _r) = connect(&s, plain()).await;
    let expired: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM channel_outbound WHERE channel_instance_id = 'chan-a' AND state = 'expired' AND end_frame IS NULL",
    )
    .fetch_one(&s.pool)
    .await
    .unwrap();
    assert_eq!(expired, 1);
    assert!(kubeclaw_coordinator::outbox_metrics::gave_up_total("channel_outbound") > gave_up_before);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), stream.message())
            .await
            .is_err(),
        "a non-acks session receives nothing"
    );
}

#[tokio::test]
async fn a_plain_register_with_no_stored_rows_changes_nothing_else() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    let (_tx, _stream, _r) = connect(&s, plain()).await;
    assert_eq!(row_count(&s.pool, "chan-a").await, 0);
    assert!(!acks_column(&s.pool).await);
}

#[tokio::test]
async fn an_acks_session_that_registers_receives_the_stored_ends_once_over_the_wire() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    for t in ["t1", "t2"] {
        let end = OutboundEnd {
            turn_id: t.into(),
            text: format!("reply {t}"),
            conversation_ref: REF.into(),
            ..Default::default()
        };
        enqueue(&s.pool, "chan-a", t, REF, &end.encode_to_vec())
            .await
            .unwrap();
    }
    let (_tx, mut stream, _r) = connect(&s, acking()).await;
    assert_eq!(next_end(&mut stream).await.turn_id, "t1");
    assert_eq!(next_end(&mut stream).await.turn_id, "t2");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), stream.message())
            .await
            .is_err(),
        "each stored end exactly once"
    );
}

#[tokio::test]
async fn a_real_turn_on_an_acks_session_is_stored_and_delivered_once() {
    let s = spawn(FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]))
    .await;
    // Anonymous quota fails closed with no bucket: provision the channel's own.
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES (NULL, 'chan-a', 'llm_turn', 100.0, 100.0, 1.0, now())",
    )
    .execute(&s.pool)
    .await
    .unwrap();
    let (tx, mut stream, _r) = connect(&s, acking()).await;
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "ghost".to_string(),
            text: "hi".to_string(),
            idempotency_key: "k1".to_string(),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    let end = next_end(&mut stream).await;
    assert_eq!(end.text, "hello alice");
    assert_eq!(end.conversation_ref, "conv-1");
    let rows = pending_for_instance(&s.pool, "chan-a", 10).await.unwrap();
    assert_eq!(
        rows.len(),
        1,
        "the end stays stored until the adapter acks it"
    );
    assert_eq!(rows[0].turn_id, end.turn_id);
    assert_eq!(
        OutboundEnd::decode(rows[0].end_frame.as_slice()).unwrap(),
        end
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), next_end(&mut stream))
            .await
            .is_err(),
        "no second copy"
    );
}

#[tokio::test]
async fn a_plain_register_while_an_acks_session_is_live_keeps_the_stored_rows() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    let (_tx_new, _stream_new, _r) = connect(&s, acking()).await;
    let end = OutboundEnd {
        turn_id: "keep".into(),
        conversation_ref: REF.into(),
        ..Default::default()
    };
    enqueue(&s.pool, "chan-a", "keep", REF, &end.encode_to_vec())
        .await
        .unwrap();
    // An old replica reconnects without acks: latest Register wins for the flag, but the live acks session still owns the row.
    let (_tx_old, _stream_old, _r) = connect(&s, plain()).await;
    assert!(!acks_column(&s.pool).await);
    let rows = pending_for_instance(&s.pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows.len(), 1, "not expired while an acks session is live");
}

#[tokio::test]
async fn the_previous_flag_comes_from_the_database_not_the_cache() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    // The column says true (e.g. written by a previous process) but this process's cache never heard of it.
    kubeclaw_store::registry::set_acks(&s.pool, "chan-a", true)
        .await
        .unwrap();
    assert!(!s.registry.instance_acks("chan-a"));
    let end = OutboundEnd {
        turn_id: "old".into(),
        conversation_ref: REF.into(),
        ..Default::default()
    };
    enqueue(&s.pool, "chan-a", "old", REF, &end.encode_to_vec())
        .await
        .unwrap();
    let (_tx, _stream, _r) = connect(&s, plain()).await;
    assert!(pending_for_instance(&s.pool, "chan-a", 10)
        .await
        .unwrap()
        .is_empty());
}

// ---------------- Task 3: Ack handling and the resend worker ----------------

use kubeclaw_coordinator::channel::outbox::{handle_ack, resend_pass, spawn_worker, sweep};
use kubeclaw_proto::channel::{Ack, Error as WireError};

fn ok_ack(turn: &str) -> Ack {
    Ack {
        turn_id: turn.into(),
        ..Default::default()
    }
}

fn err_ack(turn: &str, code: &str, message: &str) -> Ack {
    Ack {
        turn_id: turn.into(),
        error: Some(WireError {
            code: code.into(),
            message: message.into(),
        }),
        ..Default::default()
    }
}

fn ack_msg(ack: Ack) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Ack(ack)),
    }
}

async fn audit_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE reason LIKE 'channel_delivery_failed%' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn state_of(pool: &PgPool, instance: &str, turn: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT state FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2",
    )
    .bind(instance)
    .bind(turn)
    .fetch_optional(pool)
    .await
    .unwrap()
}

/// A stored end delivered once to an attached acks session (attempts = 1), channel drained.
async fn stored_and_sent(
    w: &World,
    turn: &str,
) -> (Rx, kubeclaw_coordinator::channel::registry::SessionId) {
    finish_turn(&w.sink, "chan-a", turn, REF, "reply").await;
    let (_t, id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10)
            .await
            .unwrap()
            .iter()
            .any(|r| r.turn_id == turn && r.attempts >= 1)
    })
    .await;
    assert_eq!(drain_ends(&mut rx).len(), 1);
    (rx, id)
}

fn later() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now() + chrono::Duration::hours(2)
}

#[tokio::test]
async fn an_ack_deletes_the_row_prunes_the_sent_mark_and_stops_resends() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "t1").await;
    assert_eq!(w.registry.stored_sent_len("chan-a"), 1);
    assert!(handle_ack(&w.pool, &w.registry, "chan-a", ok_ack("t1"), false)
        .await
        .unwrap());
    assert_eq!(row_count(&w.pool, "chan-a").await, 0);
    assert_eq!(
        w.registry.stored_sent_len("chan-a"),
        0,
        "stored_sent is pruned on ack"
    );
    assert_eq!(
        resend_pass(&w.pool, &w.registry, later())
            .await
            .unwrap()
            .resent,
        0
    );
    assert!(drain_ends(&mut rx).is_empty());
}

#[tokio::test]
async fn an_unknown_or_repeated_ack_is_a_no_op() {
    let w = world().await;
    let (_rx, _id) = stored_and_sent(&w, "t1").await;
    assert!(!handle_ack(&w.pool, &w.registry, "chan-a", ok_ack("nope"), false)
        .await
        .unwrap());
    assert_eq!(row_count(&w.pool, "chan-a").await, 1);
    assert!(handle_ack(&w.pool, &w.registry, "chan-a", ok_ack("t1"), false)
        .await
        .unwrap());
    assert!(!handle_ack(&w.pool, &w.registry, "chan-a", ok_ack("t1"), false)
        .await
        .unwrap());
    // A repeated error ack for a turn that already failed audits nothing more.
    finish_turn(&w.sink, "chan-a", "t2", REF, "reply").await;
    assert!(
        handle_ack(&w.pool, &w.registry, "chan-a", err_ack("t2", "x", "m"), false)
            .await
            .unwrap()
    );
    assert!(
        !handle_ack(&w.pool, &w.registry, "chan-a", err_ack("t2", "x", "m"), false)
            .await
            .unwrap()
    );
    assert!(!handle_ack(&w.pool, &w.registry, "chan-a", ok_ack("t2"), false)
        .await
        .unwrap());
    assert_eq!(audit_rows(&w.pool).await.len(), 1);
}

#[tokio::test]
async fn an_ack_error_fails_the_row_audits_once_with_the_code_only_and_stops_resends() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "t1").await;
    assert!(handle_ack(
        &w.pool,
        &w.registry,
        "chan-a",
        err_ack("t1", "recipient_gone", "user \u{7}said SECRET-DETAIL"),
        false
    )
    .await
    .unwrap());
    assert_eq!(
        state_of(&w.pool, "chan-a", "t1").await.as_deref(),
        Some("failed")
    );
    let (code, msg, frame_null): (String, String, bool) = sqlx::query_as(
        "SELECT failure_code, failure_message, end_frame IS NULL FROM channel_outbound WHERE turn_id = 't1'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(code, "recipient_gone");
    assert_eq!(
        msg, "user said SECRET-DETAIL",
        "control characters removed, stored in the database only"
    );
    assert!(frame_null);
    let audits = audit_rows(&w.pool).await;
    assert_eq!(audits.len(), 1);
    assert!(audits[0].contains("instance=chan-a") && audits[0].contains("turn=t1"));
    assert!(audits[0].contains("code=recipient_gone"));
    assert!(
        !audits[0].contains("SECRET-DETAIL"),
        "the message never reaches the audit"
    );
    assert_eq!(w.registry.stored_sent_len("chan-a"), 0);
    assert_eq!(
        resend_pass(&w.pool, &w.registry, later())
            .await
            .unwrap()
            .resent,
        0
    );
    assert!(drain_ends(&mut rx).is_empty());
}

#[tokio::test]
async fn an_invalid_code_becomes_invalid_and_a_long_message_is_cut_to_512_chars() {
    let w = world().await;
    let (_rx, _id) = stored_and_sent(&w, "t1").await;
    let long = "é".repeat(600);
    handle_ack(
        &w.pool,
        &w.registry,
        "chan-a",
        err_ack("t1", "Bad Code!\n", &long),
        false,
    )
    .await
    .unwrap();
    let (code, msg): (String, String) = sqlx::query_as(
        "SELECT failure_code, failure_message FROM channel_outbound WHERE turn_id = 't1'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(code, "invalid");
    assert_eq!(msg.chars().count(), 512);
    assert!(audit_rows(&w.pool).await[0].ends_with("code=invalid"));
}

#[tokio::test]
async fn an_ack_never_touches_another_instances_rows() {
    let w = world().await;
    let (_rx, _id) = stored_and_sent(&w, "t1").await;
    // chan-plain's session names chan-a's turn: scoped by the session's own instance, so nothing happens.
    assert!(
        !handle_ack(&w.pool, &w.registry, "chan-plain", ok_ack("t1"), false)
            .await
            .unwrap()
    );
    assert!(
        !handle_ack(&w.pool, &w.registry, "chan-plain", err_ack("t1", "x", "m"), false)
            .await
            .unwrap()
    );
    assert_eq!(
        state_of(&w.pool, "chan-a", "t1").await.as_deref(),
        Some("pending")
    );
    assert!(audit_rows(&w.pool).await.is_empty());
}

#[tokio::test]
async fn a_never_acked_row_is_resent_to_an_attached_acks_session_after_its_backoff() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "t1").await;
    // Not due yet.
    assert_eq!(
        resend_pass(&w.pool, &w.registry, chrono::Utc::now())
            .await
            .unwrap()
            .resent,
        0
    );
    let report = resend_pass(&w.pool, &w.registry, later()).await.unwrap();
    assert_eq!(report.resent, 1);
    let ends = drain_ends(&mut rx);
    assert_eq!(ends.len(), 1, "the resend bypasses the per-process dedupe");
    assert_eq!(ends[0].turn_id, "t1");
    let rows = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(rows[0].attempts, 2);
}

#[tokio::test]
async fn nothing_is_resent_without_a_live_acks_session() {
    let w = world().await;
    finish_turn(&w.sink, "chan-a", "t1", REF, "x").await;
    assert_eq!(
        resend_pass(&w.pool, &w.registry, later())
            .await
            .unwrap()
            .resent,
        0
    );
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", plain(), 8);
    assert_eq!(
        resend_pass(&w.pool, &w.registry, later())
            .await
            .unwrap()
            .resent,
        0
    );
    assert!(
        drain_ends(&mut rx).is_empty(),
        "a plain session never gets a stored end"
    );
}

#[tokio::test]
async fn the_resend_backoff_is_30s_doubling_to_a_cap_of_one_hour() {
    let w = world().await;
    finish_turn(&w.sink, "chan-a", "t1", REF, "x").await;
    let id: i64 = sqlx::query_scalar("SELECT id FROM channel_outbound WHERE turn_id = 't1'")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    for (attempts, expect) in [(0, 30), (1, 60), (2, 120), (6, 1920), (7, 3600), (20, 3600)] {
        sqlx::query("UPDATE channel_outbound SET attempts = $1 WHERE id = $2")
            .bind(attempts)
            .bind(id)
            .execute(&w.pool)
            .await
            .unwrap();
        kubeclaw_store::channel_outbound::mark_sent(&w.pool, id)
            .await
            .unwrap();
        let secs: f64 = sqlx::query_scalar(
            "SELECT EXTRACT(EPOCH FROM (next_resend_at - now()))::float8 FROM channel_outbound WHERE id = $1",
        )
        .bind(id)
        .fetch_one(&w.pool)
        .await
        .unwrap();
        assert!(
            (secs - expect as f64).abs() < 5.0,
            "attempts {attempts}: {secs} vs {expect}"
        );
    }
}

#[tokio::test]
async fn sweep_expires_old_pending_rows_and_prunes_old_done_rows() {
    let w = world().await;
    let (_rx, _id) = stored_and_sent(&w, "old").await;
    finish_turn(&w.sink, "chan-a", "fresh", REF, "x").await;
    sqlx::query(
        "UPDATE channel_outbound SET enqueued_at = now() - interval '8 days' WHERE turn_id = 'old'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sweep(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(
        state_of(&w.pool, "chan-a", "old").await.as_deref(),
        Some("expired")
    );
    assert_eq!(
        state_of(&w.pool, "chan-a", "fresh").await.as_deref(),
        Some("pending")
    );
    assert!(
        audit_rows(&w.pool).await.is_empty(),
        "expiry is not audited"
    );
    // A done row 6 days old stays; 8 days old goes.
    sqlx::query(
        "UPDATE channel_outbound SET done_at = now() - interval '6 days' WHERE turn_id = 'old'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sweep(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .unwrap();
    assert!(state_of(&w.pool, "chan-a", "old").await.is_some());
    sqlx::query(
        "UPDATE channel_outbound SET done_at = now() - interval '8 days' WHERE turn_id = 'old'",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    sweep(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .unwrap();
    assert!(state_of(&w.pool, "chan-a", "old").await.is_none());
    assert_eq!(
        state_of(&w.pool, "chan-a", "fresh").await.as_deref(),
        Some("pending")
    );
}

#[tokio::test]
async fn a_failing_prune_does_not_stop_the_resend_pass() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "due").await;
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 second' WHERE turn_id = 'due'")
        .execute(&w.pool)
        .await
        .unwrap();
    while rx.try_recv().is_ok() {}
    // Make every DELETE on the table fail, so the prune errors.
    sqlx::query("CREATE FUNCTION boom_delete() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'boom'; END $$")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("CREATE TRIGGER boom BEFORE DELETE ON channel_outbound FOR EACH STATEMENT EXECUTE FUNCTION boom_delete()")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .expect("a failing prune must not fail the sweep");
    assert_eq!(report.resent, 1, "the due row was still resent");
    assert!(rx.try_recv().is_ok(), "the resent end reached the session");
}

#[tokio::test]
async fn expiry_forgets_the_sent_mark() {
    let w = world().await;
    let (_rx, _id) = stored_and_sent(&w, "old").await;
    assert_eq!(w.registry.stored_sent_len("chan-a"), 1);
    sqlx::query("UPDATE channel_outbound SET enqueued_at = now() - interval '8 days'")
        .execute(&w.pool)
        .await
        .unwrap();
    sweep(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(w.registry.stored_sent_len("chan-a"), 0);
}

#[tokio::test]
async fn the_worker_runs_a_sweep_at_startup_and_resends_what_is_due() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "due").await;
    finish_turn(&w.sink, "chan-a", "stale", REF, "x").await;
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 second' WHERE turn_id = 'due'")
        .execute(&w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channel_outbound SET enqueued_at = now() - interval '8 days' WHERE turn_id = 'stale'")
        .execute(&w.pool)
        .await
        .unwrap();
    drain_ends(&mut rx); // the live send of "stale"
                         // A one-hour tick: only the immediate startup sweep can do any of this inside the test.
    let handle = spawn_worker(
        w.pool.clone(),
        w.registry.clone(),
        Duration::from_secs(3600),
    );
    wait_for("startup sweep", || async {
        state_of(&w.pool, "chan-a", "stale").await.as_deref() == Some("expired")
    })
    .await;
    wait_for("startup resend", || async {
        pending_for_instance(&w.pool, "chan-a", 10)
            .await
            .unwrap()
            .iter()
            .any(|r| r.turn_id == "due" && r.attempts == 2)
    })
    .await;
    assert_eq!(
        drain_ends(&mut rx)
            .iter()
            .filter(|e| e.turn_id == "due")
            .count(),
        1
    );
    handle.abort();
}

// ---- over the wire: the session read loop ----

async fn xmin(pool: &PgPool, turn: &str) -> String {
    sqlx::query_scalar("SELECT xmin::text FROM channel_outbound WHERE turn_id = $1")
        .bind(turn)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn store_row(s: &Server_, turn: &str) {
    let end = OutboundEnd {
        turn_id: turn.into(),
        text: "r".into(),
        conversation_ref: REF.into(),
        ..Default::default()
    };
    enqueue(&s.pool, "chan-a", turn, REF, &end.encode_to_vec())
        .await
        .unwrap();
}

#[tokio::test]
async fn an_ack_over_the_wire_from_an_acks_session_deletes_the_row_and_an_error_ack_fails_it() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    store_row(&s, "ok").await;
    store_row(&s, "bad").await;
    let (tx, mut stream, _r) = connect(&s, acking()).await;
    next_end(&mut stream).await;
    next_end(&mut stream).await;
    tx.send(ack_msg(ok_ack("ok"))).await.unwrap();
    tx.send(ack_msg(err_ack("bad", "recipient_gone", "gone")))
        .await
        .unwrap();
    wait_for("ack applied", || async {
        state_of(&s.pool, "chan-a", "ok").await.is_none()
            && state_of(&s.pool, "chan-a", "bad").await.as_deref() == Some("failed")
    })
    .await;
    assert_eq!(audit_rows(&s.pool).await.len(), 1);
}

#[tokio::test]
async fn a_non_acks_sessions_ack_causes_no_database_write() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    // Session 1 (acks) is live and owns the row; session 2 (plain) sends Acks naming it.
    store_row(&s, "t1").await;
    let (_tx1, mut stream1, _r) = connect(&s, acking()).await;
    next_end(&mut stream1).await;
    // The attach redelivery's own bookkeeping (mark_sent) must be done before the row's version is sampled.
    wait_for("redelivery bookkeeping", || async {
        pending_for_instance(&s.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let (tx2, _stream2, _r) = connect(&s, plain()).await;
    let before = xmin(&s.pool, "t1").await;
    tx2.send(ack_msg(ok_ack("t1"))).await.unwrap();
    tx2.send(ack_msg(err_ack("t1", "x", "m"))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        state_of(&s.pool, "chan-a", "t1").await.as_deref(),
        Some("pending")
    );
    assert_eq!(
        xmin(&s.pool, "t1").await,
        before,
        "the row was not written at all"
    );
    assert!(audit_rows(&s.pool).await.is_empty());
}

#[tokio::test]
async fn an_offline_instance_with_a_full_batch_of_due_rows_does_not_starve_a_live_one() {
    let w = world().await;
    w.registry.set_instance_acks("chan-plain", true);
    // chan-a sorts first and stays offline, with more due rows than one batch.
    sqlx::query(
        "INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame) \
         SELECT 'chan-a', 'bulk-' || g, 'room-1', '\\x00'::bytea FROM generate_series(1, 1100) g",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    finish_turn(&w.sink, "chan-plain", "live1", REF, "x").await;
    let (_t, _id, mut rx) = attach(&w.registry, "chan-plain", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-plain", 10)
            .await
            .unwrap()[0]
            .attempts
            == 1
    })
    .await;
    drain_ends(&mut rx);
    sqlx::query("UPDATE channel_outbound SET next_resend_at = now() - interval '1 second' WHERE turn_id = 'live1'")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = resend_pass(&w.pool, &w.registry, chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(report.resent, 1);
    assert_eq!(drain_ends(&mut rx).len(), 1);
}

#[tokio::test]
async fn an_undecodable_stored_end_is_failed_once_not_retried_every_tick() {
    let w = world().await;
    let (mut rx, _id) = stored_and_sent(&w, "ok").await;
    // 0xFF is not a valid protobuf tag stream.
    sqlx::query(
        "INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame) \
         VALUES ('chan-a', 'bad', 'room-1', '\\xffffffffff'::bytea)",
    )
    .execute(&w.pool)
    .await
    .unwrap();
    resend_pass(&w.pool, &w.registry, later()).await.unwrap();
    assert_eq!(
        state_of(&w.pool, "chan-a", "bad").await.as_deref(),
        Some("failed")
    );
    let code: String =
        sqlx::query_scalar("SELECT failure_code FROM channel_outbound WHERE turn_id = 'bad'")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(code, "undecodable");
    // The good row is still resent and the bad one is not touched again.
    assert_eq!(drain_ends(&mut rx).len(), 1);
    assert_eq!(
        resend_pass(&w.pool, &w.registry, later())
            .await
            .unwrap()
            .resent,
        1
    );
}

#[tokio::test]
async fn a_flood_of_acks_from_one_session_is_all_processed() {
    let s = spawn(FakeLlm::scripted(vec![])).await;
    load_or_create_conversation(&s.pool, "chan-a", REF)
        .await
        .unwrap();
    for i in 0..100 {
        store_row(&s, &format!("f{i}")).await;
    }
    let (tx, mut stream, _r) = connect(&s, acking()).await;
    for _ in 0..100 {
        next_end(&mut stream).await;
    }
    for i in 0..100 {
        tx.send(ack_msg(ok_ack(&format!("f{i}")))).await.unwrap();
    }
    wait_for("all acks applied", || async {
        row_count(&s.pool, "chan-a").await == 0
    })
    .await;
}

fn one_failure() -> Vec<kubeclaw_proto::channel::ToolFailure> {
    vec![kubeclaw_proto::channel::ToolFailure {
        tool: "mail__peek".into(),
        code: "capability_error".into(),
        message: "a service this tool depends on reported an error".into(),
    }]
}

async fn finish_with_failures(w: &World, turn: &str) -> RouteOutcome {
    w.sink.bind_turn(turn, "chan-a");
    w.sink.send_start(turn, REF).await.unwrap();
    w.sink
        .send_end(turn, "body", None, OutboundRich { tool_failures: one_failure(), ..Default::default() })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_stored_end_keeps_its_tool_failures_and_is_gated_by_the_attaching_session() {
    // A session that did not declare tool_events gets none; the stored row keeps them.
    let w = world().await;
    assert_eq!(finish_with_failures(&w, "t1").await, RouteOutcome::Buffered);
    let stored = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(OutboundEnd::decode(stored[0].end_frame.as_slice()).unwrap().tool_failures, one_failure(), "stored whole");
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", acking(), 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let got = drain_ends(&mut rx);
    assert_eq!(got.len(), 1);
    assert!(got[0].tool_failures.is_empty(), "not declared: cleared at replay");
    let stored = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    assert_eq!(OutboundEnd::decode(stored[0].end_frame.as_slice()).unwrap().tool_failures.len(), 1, "the row still holds them");

    // A declaring session receives them (positive control, fresh world).
    let w = world().await;
    assert_eq!(finish_with_failures(&w, "t1").await, RouteOutcome::Buffered);
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", Features { tool_events: true, ..acking() }, 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let got = drain_ends(&mut rx);
    assert_eq!(got[0].tool_failures, one_failure());
    assert_eq!(got[0].text, "body");
}

#[tokio::test]
async fn a_stored_coded_end_keeps_its_tool_failures() {
    let w = world().await;
    w.sink.bind_turn("t2", "chan-a");
    w.sink.send_start("t2", REF).await.unwrap();
    let outcome = w
        .sink
        .send_end_coded_with_failures("t2", "turn_cancelled", "this turn was cancelled", one_failure())
        .await
        .unwrap();
    assert_eq!(outcome, RouteOutcome::Buffered);
    let stored = pending_for_instance(&w.pool, "chan-a", 10).await.unwrap();
    let end = OutboundEnd::decode(stored[0].end_frame.as_slice()).unwrap();
    assert_eq!((end.error.unwrap().code.as_str(), end.tool_failures.len()), ("turn_cancelled", 1));
    let (_t, _id, mut rx) = attach(&w.registry, "chan-a", Features { tool_events: true, ..acking() }, 8);
    wait_for("redelivery", || async {
        pending_for_instance(&w.pool, "chan-a", 10).await.unwrap()[0].attempts == 1
    })
    .await;
    let got = drain_ends(&mut rx);
    assert_eq!((got[0].error.clone().unwrap().code.as_str(), got[0].tool_failures.len()), ("turn_cancelled", 1));
}
