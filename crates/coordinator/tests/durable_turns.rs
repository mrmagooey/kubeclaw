//! Durable turns, lifecycle half (docs/specs/2026-11-30-v2-durable-turns.md T3, T4, T5, T10, T11, T12; plan task T2): every turn
//! source leaves a `turn` row that follows the turn from admission to its end. Real Postgres. Inbound turns go through the in-process
//! gRPC service (helpers duplicated from `channel_service.rs`: every `tests/*.rs` is its own binary); scheduled turns and task
//! follow-ups use the `common` fixtures. Row writes happen just AFTER the End goes out, so every assertion on a row polls.

mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use common::gated;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::llm::{FakeLlm, StreamEvent};
use kubeclaw_coordinator::turn::control::{Canceller, RestartPolicy, TurnCancel};
use kubeclaw_coordinator::turn::durable::Phase1Gate;
use kubeclaw_coordinator::turn::recovery::{recover_startup, Recovery};
use kubeclaw_coordinator::turn::{
    TurnDeps, MAX_TURN_ITERATIONS, TURN_CANCELLED_CODE, TURN_ROUND_TRIP_LIMIT_CODE,
};
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    OutboundStart, Register,
};
use kubeclaw_store::turn::{self as turn_store, EndReason, TurnKind, TurnRow, TurnState};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

// ---------- row helpers ----------

async fn row_of(pool: &PgPool, turn_id: &str) -> Option<TurnRow> {
    turn_store::get(pool, Uuid::parse_str(turn_id).unwrap())
        .await
        .unwrap()
}

/// Polls until the row satisfies `ok` (the row writes trail the End by a database round trip), then returns it.
async fn until_row(pool: &PgPool, turn_id: &str, ok: impl Fn(&TurnRow) -> bool) -> TurnRow {
    let mut last = None;
    for _ in 0..500 {
        if let Some(r) = row_of(pool, turn_id).await {
            if ok(&r) {
                return r;
            }
            last = Some(r);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("turn row {turn_id} never reached the expected state; last: {last:?}");
}

async fn ended_with(pool: &PgPool, turn_id: &str, reason: EndReason) -> TurnRow {
    let r = until_row(pool, turn_id, |r| r.state == TurnState::Ended).await;
    assert_eq!(r.end_reason, Some(reason), "{r:?}");
    assert!(r.payload.is_none(), "an ended row keeps no payload: {r:?}");
    r
}

async fn turn_row_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM turn")
        .fetch_one(pool)
        .await
        .unwrap()
}

// ---------- gRPC harness (from channel_service.rs) ----------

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
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential(credential))
        .execute(pool)
        .await
        .unwrap();
}

async fn link_identity(pool: &PgPool, channel_instance_id: &str, native_identity: &str) -> Uuid {
    let user_id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{channel_instance_id}"))
        .bind(native_identity)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    user_id
}

async fn spawn_server(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
) -> (Arc<TurnDeps>, Arc<ConnectionRegistry>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        outbound: sink.clone(),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        ..common::test_deps(pool)
    });
    let service = ChannelServiceImpl::new(registry.clone(), deps.clone(), sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (deps, registry, addr)
}

fn register_msg(instance_id: &str) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance_id.to_string(),
            channel_type: format!("{instance_id}-type"),
            version: "0.0.0".to_string(),
            features: Some(Features {
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    }
}

async fn connect_and_register(
    addr: SocketAddr,
    instance_id: &str,
    credential: &str,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg(instance_id)).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        matches!(first.payload, Some(coordinator_msg::Payload::Registered(_))),
        "{first:?}"
    );
    (tx, stream)
}

fn inbound(conversation_ref: &str, key: &str) -> Inbound {
    Inbound {
        conversation_ref: conversation_ref.to_string(),
        native_identity: "alice-native".to_string(),
        text: "hi there".to_string(),
        idempotency_key: key.to_string(),
        ..Default::default()
    }
}

async fn send_in(tx: &mpsc::Sender<ChannelMsg>, inbound: Inbound) {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(inbound)),
    })
    .await
    .unwrap();
}

async fn recv_matching<T>(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    pick: impl Fn(coordinator_msg::Payload) -> Option<T>,
) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end");
            if let Some(found) = msg.payload.and_then(&pick) {
                return found;
            }
        }
    })
    .await
    .expect("the expected message never arrived")
}

async fn recv_start(stream: &mut tonic::Streaming<CoordinatorMsg>) -> OutboundStart {
    recv_matching(stream, |p| match p {
        coordinator_msg::Payload::OutboundStart(s) => Some(s),
        _ => None,
    })
    .await
}

async fn recv_end(stream: &mut tonic::Streaming<CoordinatorMsg>) -> OutboundEnd {
    recv_matching(stream, |p| match p {
        coordinator_msg::Payload::OutboundEnd(e) => Some(e),
        _ => None,
    })
    .await
}

async fn inbound_seen_exists(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
    key: &str,
) -> bool {
    let dedupe_key = kubeclaw_coordinator::channel::scoped_dedupe_key(
        conversation_ref,
        None,
        "alice-native",
        key,
    );
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2",
    )
    .bind(instance)
    .bind(dedupe_key)
    .fetch_one(pool)
    .await
    .unwrap()
        > 0
}

fn reply(text: &str) -> Vec<StreamEvent> {
    vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

// ---------- inbound ----------

#[tokio::test]
async fn an_immediate_inbound_turn_leaves_an_ended_completed_row_with_no_payload_and_its_conversation(
) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-imm", "cred").await;
    let user = link_identity(&pool, "chan-imm", "alice-native").await;
    let (deps, _registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("hello")])),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-imm", "cred").await;

    send_in(&tx, inbound("conv", "k1")).await;
    let start = recv_start(&mut stream).await;
    let end = recv_end(&mut stream).await;
    assert!(end.error.is_none(), "{end:?}");

    let r = ended_with(&pool, &start.turn_id, EndReason::Completed).await;
    assert_eq!(
        r.id.to_string(),
        start.turn_id,
        "the row id is the minted turn id"
    );
    assert_eq!(
        (
            r.kind,
            r.channel_instance_id.as_str(),
            r.conversation_ref.as_str()
        ),
        (TurnKind::Inbound, "chan-imm", "conv")
    );
    assert_eq!(
        (r.principal_id, r.owner_instance),
        (user, deps.background.instance_id())
    );
    assert!(r.started_at.is_some() && r.ended_at.is_some());
    let conv: Uuid = sqlx::query_scalar("SELECT id FROM conversation WHERE channel_instance_id = 'chan-imm' AND conversation_ref = 'conv'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        r.conversation_id,
        Some(conv),
        "the turn row records its conversation"
    );
}

#[tokio::test]
async fn a_queued_inbound_turn_goes_queued_then_running_then_ended_and_its_payload_dies_with_the_user_row(
) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-q", "cred").await;
    link_identity(&pool, "chan-q", "alice-native").await;
    let (llm, mut started, release) = gated();
    let (_deps, _registry, addr) = spawn_server(pool.clone(), llm).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-q", "cred").await;

    send_in(&tx, inbound("conv", "k1")).await;
    let s1 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    // k1 holds the slot, is past its user message row, and its payload is gone (T12).
    let r1 = until_row(&pool, &s1.turn_id, |r| {
        r.state == TurnState::Running && r.payload.is_none()
    })
    .await;
    assert_eq!(r1.kind, TurnKind::Inbound);

    send_in(&tx, inbound("conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert!(s2.queued);
    let r2 = row_of(&pool, &s2.turn_id)
        .await
        .expect("a queued Start means the row is durable (#171)");
    assert_eq!(
        (r2.state, r2.started_at.is_none()),
        (TurnState::Queued, true)
    );
    let payload = r2.payload.expect("a queued row holds its message");
    assert_eq!(payload["text"], "hi there");
    assert!(payload["idem"].as_str().is_some());
    assert!(
        !payload["verified_hash"].as_str().unwrap().is_empty(),
        "the admitting credential is recorded"
    );
    assert_eq!(payload["native_identity"], "alice-native");

    release.add_permits(1); // k1 finishes; k2 gets its slot
    assert_eq!(started.recv().await, Some(2));
    let r2 = until_row(&pool, &s2.turn_id, |r| {
        r.state == TurnState::Running && r.payload.is_none()
    })
    .await;
    assert!(r2.started_at.is_some(), "mark_running sets started_at");
    release.add_permits(1);
    ended_with(&pool, &s1.turn_id, EndReason::Completed).await;
    ended_with(&pool, &s2.turn_id, EndReason::Completed).await;
}

#[tokio::test]
async fn a_duplicate_replay_writes_no_second_row() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-dup", "cred").await;
    link_identity(&pool, "chan-dup", "alice-native").await;
    let (_deps, _registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("one")])),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-dup", "cred").await;

    send_in(&tx, inbound("conv", "k1")).await;
    let start = recv_start(&mut stream).await;
    assert!(recv_end(&mut stream).await.error.is_none());
    ended_with(&pool, &start.turn_id, EndReason::Completed).await;
    assert_eq!(turn_row_count(&pool).await, 1);

    send_in(&tx, inbound("conv", "k1")).await;
    let dup_start = recv_start(&mut stream).await;
    let dup_end = recv_end(&mut stream).await;
    assert_eq!(
        dup_end.error.expect("coded").code,
        kubeclaw_coordinator::channel::DUPLICATE_DELIVERY_CODE
    );
    assert_eq!(turn_row_count(&pool).await, 1, "the replay wrote no row");
    assert!(row_of(&pool, &dup_start.turn_id).await.is_none());
}

#[tokio::test]
async fn an_inbound_without_a_key_still_gets_a_row_and_records_no_key() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-nokey", "cred").await;
    link_identity(&pool, "chan-nokey", "alice-native").await;
    let (_deps, _registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("a"), reply("b")])),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-nokey", "cred").await;
    for _ in 0..2 {
        send_in(&tx, inbound("conv", "")).await;
        let s = recv_start(&mut stream).await;
        assert!(recv_end(&mut stream).await.error.is_none());
        ended_with(&pool, &s.turn_id, EndReason::Completed).await;
    }
    assert_eq!(
        turn_row_count(&pool).await,
        2,
        "no key, no dedupe: two rows"
    );
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-nokey'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seen, 0);
}

/// A turn row insert that fails (here a CHECK that no `inbound` row satisfies) loses only the durable record: the turn still runs, with
/// or without a dedupe key, and the key (when sent) stays recorded in the same transaction.
#[tokio::test]
async fn a_failing_turn_row_insert_still_runs_the_turn_and_keeps_the_key() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-norow", "cred").await;
    link_identity(&pool, "chan-norow", "alice-native").await;
    sqlx::query(
        "ALTER TABLE turn ADD CONSTRAINT test_no_inbound CHECK (kind <> 'inbound') NOT VALID",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_deps, _registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("keyed"), reply("keyless")])),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-norow", "cred").await;
    for key in ["k-1", ""] {
        send_in(&tx, inbound("conv", key)).await;
        recv_start(&mut stream).await;
        let end = recv_end(&mut stream).await;
        assert!(end.error.is_none(), "the turn ran: {end:?}");
    }
    assert_eq!(turn_row_count(&pool).await, 0, "no row was written");
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-norow'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seen, 1, "the keyed message's dedupe key stands");
}

/// k1 runs, k2 queues behind it, then the credential is rotated and the session revoked: k2's dequeue gate ends it.
#[tokio::test]
async fn a_queued_message_whose_credential_was_revoked_ends_its_row_released_and_the_key_is_free() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-rv", "cred").await;
    link_identity(&pool, "chan-rv", "alice-native").await;
    let (llm, mut started, release) = gated();
    let (_deps, registry, addr) = spawn_server(pool.clone(), llm).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-rv", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let s1 = recv_start(&mut stream).await;
    send_in(&tx, inbound("conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    assert!(
        inbound_seen_exists(&pool, "chan-rv", "conv", "k2").await,
        "a queued key is recorded before its Start"
    );

    let new_hash = kubeclaw_store::registry::hash_credential("cred2");
    sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'chan-rv'")
        .bind(&new_hash)
        .execute(&pool)
        .await
        .unwrap();
    assert!(registry.revoke("chan-rv", Some(&new_hash), "test"));
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the first session ended")
    {}
    release.add_permits(2);

    ended_with(&pool, &s1.turn_id, EndReason::Completed).await;
    let r2 = ended_with(&pool, &s2.turn_id, EndReason::Released).await;
    assert!(r2.started_at.is_none(), "it never started");
    assert!(
        !inbound_seen_exists(&pool, "chan-rv", "conv", "k2").await,
        "the released key is free"
    );

    // The replay of k2 on the new credential is accepted again and runs.
    let (tx2, mut stream2) = connect_and_register(addr, "chan-rv", "cred2").await;
    send_in(&tx2, inbound("conv", "k2")).await;
    let mut starts = HashMap::new();
    let mut ends = Vec::new();
    while ends.len() < 3 {
        match stream2.message().await.unwrap().unwrap().payload {
            Some(coordinator_msg::Payload::OutboundStart(s)) => {
                starts.insert(s.turn_id.clone(), s);
            }
            Some(coordinator_msg::Payload::OutboundEnd(e)) => ends.push(e),
            _ => {}
        }
    }
    // (two of the three Ends are the buffered ones: k1's, and the session_revoked End of the first k2)
    let replay = ends
        .iter()
        .find(|e| e.error.is_none() && e.turn_id != s1.turn_id)
        .expect("the replay ran to a normal End");
    assert_ne!(replay.turn_id, s2.turn_id, "a fresh turn id");
    ended_with(&pool, &replay.turn_id, EndReason::Completed).await;
    drop(tx);
}

// ---------- queued inbound on SIGTERM (docs/specs/2026-12-02-v2-runtime-safety.md section 2) ----------

fn recovery_policy(recovery_max_age_secs: u64) -> RestartPolicy {
    RestartPolicy {
        recovery_max_age: Duration::from_secs(recovery_max_age_secs),
        max_resumes: 3,
        resume_max_age: Duration::from_secs(3600),
    }
}

/// k1 running (held at the model), k2 queued behind it and backdated `queued_age_secs`, the process then shut down.
struct Draining {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    stream: tonic::Streaming<CoordinatorMsg>,
    _tx: mpsc::Sender<ChannelMsg>,
    release: Arc<tokio::sync::Semaphore>,
    s1: OutboundStart,
    s2: OutboundStart,
}

async fn shutdown_with_a_queued_message(
    recovery_max_age_secs: u64,
    queued_age_secs: i64,
) -> Draining {
    let (pool, g) = test_pool().await;
    insert_channel(&pool, "chan-sd", "cred").await;
    link_identity(&pool, "chan-sd", "alice-native").await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server(pool.clone(), llm).await;
    deps.turn_control
        .set_restart_policy(recovery_policy(recovery_max_age_secs));
    let (tx, mut stream) = connect_and_register(addr, "chan-sd", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let s1 = recv_start(&mut stream).await;
    send_in(&tx, inbound("conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    sqlx::query(
        "UPDATE turn SET created_at = created_at - make_interval(secs => $2::float8) WHERE id = $1",
    )
    .bind(Uuid::parse_str(&s2.turn_id).unwrap())
    .bind(queued_age_secs as f64)
    .execute(&pool)
    .await
    .unwrap();
    deps.turn_control.shutdown();
    Draining {
        pool,
        _g: g,
        stream,
        _tx: tx,
        release,
        s1,
        s2,
    }
}

/// True when nothing arrives on the stream for a while (the shutdown sent no End).
async fn no_end_follows(stream: &mut tonic::Streaming<CoordinatorMsg>) -> bool {
    tokio::time::timeout(Duration::from_millis(500), stream.message())
        .await
        .is_err()
}

#[tokio::test]
async fn a_queued_message_ended_by_shutdown_stays_queued_with_its_key_and_no_end() {
    let mut d = shutdown_with_a_queued_message(900, 0).await;
    assert!(
        no_end_follows(&mut d.stream).await,
        "no End is sent for the queued message"
    );
    let r = row_of(&d.pool, &d.s2.turn_id).await.unwrap();
    assert_eq!(r.state, TurnState::Queued, "{r:?}");
    assert!(
        r.payload.is_some(),
        "the payload stays for the next process"
    );
    assert!(
        inbound_seen_exists(&d.pool, "chan-sd", "conv", "k2").await,
        "its dedupe key stays recorded"
    );
    // The running turn is untouched by the drain (T9): its row stays running until it ends by itself.
    assert_eq!(
        row_of(&d.pool, &d.s1.turn_id).await.unwrap().state,
        TurnState::Running
    );
    d.release.add_permits(1);
    ended_with(&d.pool, &d.s1.turn_id, EndReason::Completed).await;
    // Still queued afterwards: nothing ran it in this process.
    assert_eq!(
        row_of(&d.pool, &d.s2.turn_id).await.unwrap().state,
        TurnState::Queued
    );
}

/// The old path: the row ends `released`, its key is freed and the queued message gets a `turn_error` End.
async fn assert_old_shutdown_path(max_age_secs: u64, queued_age_secs: i64) {
    let mut d = shutdown_with_a_queued_message(max_age_secs, queued_age_secs).await;
    let end = recv_end(&mut d.stream).await;
    assert_eq!(end.turn_id, d.s2.turn_id);
    assert_eq!(
        end.error.expect("coded").code,
        kubeclaw_coordinator::turn::TURN_ERROR_CODE
    );
    ended_with(&d.pool, &d.s2.turn_id, EndReason::Released).await;
    assert!(!inbound_seen_exists(&d.pool, "chan-sd", "conv", "k2").await);
    assert_eq!(
        row_of(&d.pool, &d.s1.turn_id).await.unwrap().state,
        TurnState::Running
    );
    d.release.add_permits(1);
    ended_with(&d.pool, &d.s1.turn_id, EndReason::Completed).await;
}

#[tokio::test]
async fn a_max_age_of_zero_or_at_most_the_margin_keeps_the_released_end_path() {
    assert_old_shutdown_path(0, 0).await;
    assert_old_shutdown_path(120, 0).await;
}

#[tokio::test]
async fn a_queued_message_too_old_for_a_successor_keeps_the_released_end_path() {
    // max age 900: the margin leaves 780 s; a row 800 s old would be expired by a successor that starts after the margin.
    assert_old_shutdown_path(900, 800).await;
}

#[tokio::test]
async fn a_queued_message_just_inside_the_margin_is_left() {
    let mut d = shutdown_with_a_queued_message(900, 700).await;
    assert!(no_end_follows(&mut d.stream).await);
    assert_eq!(
        row_of(&d.pool, &d.s2.turn_id).await.unwrap().state,
        TurnState::Queued
    );
}

#[tokio::test]
async fn the_next_process_runs_a_queued_message_left_by_shutdown_under_its_original_turn_id_after_the_resumed_turn(
) {
    let mut d = shutdown_with_a_queued_message(900, 0).await;
    assert!(no_end_follows(&mut d.stream).await);

    // A second process on the same database (the first one's running turn is still held at its model: a dead owner).
    let registry2 = Arc::new(ConnectionRegistry::new());
    let sink2 = Arc::new(RegistryOutboundSink::new(registry2.clone()));
    sink2.set_pool(d.pool.clone());
    let deps2 = Arc::new(TurnDeps {
        outbound: sink2.clone(),
        llm: Arc::new(FakeLlm::scripted(vec![
            vec![
                StreamEvent::TextDelta("resumed A".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
            vec![
                StreamEvent::TextDelta("queued B".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into(),
                },
            ],
        ])),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        ..common::test_deps(d.pool.clone())
    });
    let (tx2, mut rx2) = mpsc::channel(64);
    registry2.attach("chan-sd".to_string(), Default::default(), tx2, "h".into());
    let recovery = Recovery::new(deps2.clone(), sink2.clone(), Duration::from_secs(900))
        .with_resume(3, Duration::from_secs(3600));
    recover_startup(&recovery, Phase1Gate::new().signal())
        .await
        .unwrap();

    let mut ends = Vec::new();
    while ends.len() < 2 {
        let m = tokio::time::timeout(Duration::from_secs(20), rx2.recv())
            .await
            .expect("an End arrives")
            .expect("open")
            .expect("no stream error");
        if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
            ends.push(e);
        }
    }
    assert_eq!(
        ends[0].turn_id, d.s1.turn_id,
        "the resumed running turn first"
    );
    assert_eq!(ends[0].text, "resumed A");
    assert_eq!(
        ends[1].turn_id, d.s2.turn_id,
        "the queued message under its ORIGINAL id"
    );
    assert_eq!(ends[1].text, "queued B");
    assert!(ends.iter().all(|e| e.error.is_none()), "{ends:?}");
    ended_with(&d.pool, &d.s2.turn_id, EndReason::Completed).await;
    assert!(
        inbound_seen_exists(&d.pool, "chan-sd", "conv", "k2").await,
        "a run message keeps its key"
    );
}

#[tokio::test]
async fn a_pre_turn_failure_ends_the_row_released_and_frees_the_key() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pre", "cred").await;
    link_identity(&pool, "chan-pre", "alice-native").await;
    sqlx::query(
        "ALTER TABLE conversation ADD CONSTRAINT test_poison CHECK (conversation_ref <> 'poison')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_deps, _registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("never")])),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-pre", "cred").await;

    send_in(&tx, inbound("poison", "k1")).await;
    let start = recv_start(&mut stream).await;
    let end = recv_end(&mut stream).await;
    assert!(end
        .error
        .expect("setup failure")
        .message
        .contains("loading conversation"));
    ended_with(&pool, &start.turn_id, EndReason::Released).await;
    assert!(!inbound_seen_exists(&pool, "chan-pre", "poison", "k1").await);
    // A keyless message that fails the same way ends `failed` (there is no key to release).
    send_in(&tx, inbound("poison", "")).await;
    let start = recv_start(&mut stream).await;
    recv_end(&mut stream).await;
    ended_with(&pool, &start.turn_id, EndReason::Failed).await;
}

#[tokio::test]
async fn an_erroring_turn_ends_its_row_failed_and_keeps_its_key() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-err", "cred").await;
    link_identity(&pool, "chan-err", "alice-native").await;
    let (_deps, _registry, addr) =
        spawn_server(pool.clone(), Arc::new(FakeLlm::scripted(vec![]))).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-err", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let start = recv_start(&mut stream).await;
    assert_eq!(
        recv_end(&mut stream)
            .await
            .error
            .expect("a turn error")
            .code,
        "turn_error"
    );
    ended_with(&pool, &start.turn_id, EndReason::Failed).await;
    assert!(
        inbound_seen_exists(&pool, "chan-err", "conv", "k1").await,
        "a started turn never releases its key"
    );
}

#[tokio::test]
async fn a_turn_stopped_at_the_round_trip_limit_ends_its_row_failed_and_keeps_its_key() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-lim", "cred").await;
    link_identity(&pool, "chan-lim", "alice-native").await;
    let script: Vec<_> = (0..MAX_TURN_ITERATIONS)
        .map(|i| {
            vec![
                StreamEvent::ToolCall {
                    id: format!("call-{i}"),
                    name: "echo__nothing".to_string(),
                    arguments: serde_json::json!({}),
                },
                StreamEvent::End {
                    stop_reason: "tool_use".to_string(),
                },
            ]
        })
        .collect();
    let (_deps, _registry, addr) =
        spawn_server(pool.clone(), Arc::new(FakeLlm::scripted(script))).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-lim", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let start = recv_start(&mut stream).await;
    assert_eq!(
        recv_end(&mut stream)
            .await
            .error
            .expect("a limit error")
            .code,
        TURN_ROUND_TRIP_LIMIT_CODE
    );
    ended_with(&pool, &start.turn_id, EndReason::Failed).await;
    assert!(
        inbound_seen_exists(&pool, "chan-lim", "conv", "k1").await,
        "a started turn never releases its key"
    );
}

#[tokio::test]
async fn a_cancelled_running_turn_and_a_cancelled_queued_turn_end_their_rows_cancelled() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-cx", "cred").await;
    let user = link_identity(&pool, "chan-cx", "alice-native").await;
    let (llm, mut started, _release) = gated();
    let (deps, _registry, addr) = spawn_server(pool.clone(), llm).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-cx", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let s1 = recv_start(&mut stream).await;
    send_in(&tx, inbound("conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    let admin = || Canceller::Admin(kubeclaw_store::PrincipalId(user));

    // The queued one first (the running one still holds the slot).
    assert_eq!(
        deps.turn_control.cancel_turn(&s2.turn_id, admin()),
        TurnCancel::Queued
    );
    let end = recv_end(&mut stream).await;
    assert_eq!(
        (end.turn_id.as_str(), end.error.unwrap().code.as_str()),
        (s2.turn_id.as_str(), TURN_CANCELLED_CODE)
    );
    let r2 = ended_with(&pool, &s2.turn_id, EndReason::Cancelled).await;
    assert!(r2.started_at.is_none());
    assert!(
        inbound_seen_exists(&pool, "chan-cx", "conv", "k2").await,
        "a cancelled key stays recorded (R5)"
    );

    assert_eq!(
        deps.turn_control.cancel_turn(&s1.turn_id, admin()),
        TurnCancel::Running
    );
    assert_eq!(
        recv_end(&mut stream).await.error.unwrap().code,
        TURN_CANCELLED_CODE
    );
    ended_with(&pool, &s1.turn_id, EndReason::Cancelled).await;
}

// ---------- scheduled (T10) ----------

#[tokio::test]
async fn a_scheduled_firing_inserts_its_running_row_with_the_advance_and_ends_it_completed() {
    use kubeclaw_coordinator::schedule::{fire_due_schedules_and_wait, FireOutcome};
    let (pool, _g) = test_pool().await;
    let (_principal, channel, schedule_id) = common::due_schedule_fixture(&pool).await;
    let deps = Arc::new(common::test_deps(pool.clone()));

    let results =
        fire_due_schedules_and_wait(&deps, chrono::Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
    assert_eq!(results, vec![(schedule_id, FireOutcome::Ran)]);

    let last_turn_id: Option<String> =
        sqlx::query_scalar("SELECT last_turn_id FROM schedule WHERE id = $1")
            .bind(schedule_id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    let last_turn_id = last_turn_id.expect("the firing recorded its turn id");
    let r = ended_with(&pool, &last_turn_id, EndReason::Completed).await;
    assert_eq!(r.id.to_string(), last_turn_id, "last_turn_id is the row id");
    assert_eq!(
        (r.kind, r.channel_instance_id.as_str()),
        (TurnKind::Scheduled, channel.as_str())
    );
    assert_eq!(r.source_ref, Some(schedule_id.0.to_string()));
    assert!(r.conversation_id.is_some() && r.started_at.is_some());
}

/// The advance, `last_turn_id`, `pending_delivery` and the row are ONE transaction: a row insert that fails leaves none of the others.
#[tokio::test]
async fn a_scheduled_firing_whose_row_cannot_be_inserted_changes_nothing_else() {
    use kubeclaw_coordinator::schedule::fire_due_schedules_and_wait;
    let (pool, _g) = test_pool().await;
    let (_principal, _channel, schedule_id) = common::due_schedule_fixture_with(
        &pool,
        kubeclaw_store::schedule::Trigger::Cron("* * * * * *".to_string()),
    )
    .await;
    sqlx::query("ALTER TABLE turn ADD CONSTRAINT test_no_scheduled CHECK (kind <> 'scheduled')")
        .execute(&pool)
        .await
        .unwrap();
    let before: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT next_fire_at FROM schedule WHERE id = $1")
            .bind(schedule_id.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    let deps = Arc::new(common::test_deps(pool.clone()));

    // The firing errors (logged by the tick); what matters is what it left behind.
    let _ =
        fire_due_schedules_and_wait(&deps, chrono::Utc::now() + chrono::Duration::seconds(5)).await;
    let (after, last, pending): (chrono::DateTime<chrono::Utc>, Option<String>, bool) =
        sqlx::query_as(
            "SELECT next_fire_at, last_turn_id, pending_delivery FROM schedule WHERE id = $1",
        )
        .bind(schedule_id.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (after, last, pending),
        (before, None, false),
        "nothing of the firing survived the failed insert"
    );
    assert_eq!(turn_row_count(&pool).await, 0);
}

// ---------- follow-up (T11) ----------

#[tokio::test]
async fn a_task_follow_up_inserts_a_running_row_and_ends_it_completed() {
    use kubeclaw_coordinator::task::task_tick_and_wait;
    let (pool, _g) = test_pool().await;
    let t = common::task_world(&pool, serde_json::json!({"tasks": true}), true).await;
    let row = common::completed_task(
        &pool,
        t.principal,
        "c1",
        "scan-1",
        serde_json::json!([{"type": "text", "text": "done"}]),
        false,
    )
    .await;
    let sink = Arc::new(common::RecordingSink::default());
    let deps = Arc::new(common::rich_deps(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![reply("noted")])),
        Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        sink.clone(),
    ));

    task_tick_and_wait(&deps).await;
    let turn_id = sink.last_end().turn_id;
    let r = ended_with(&pool, &turn_id, EndReason::Completed).await;
    assert_eq!(
        (r.kind, r.source_ref),
        (TurnKind::TaskResult, Some(row.id.0.to_string()))
    );
    assert_eq!(r.conversation_id, Some(t.conv.0));
    assert_eq!(r.owner_instance, deps.background.instance_id());
}

// ---------- lease loop (T5) and retention (T12) ----------

#[tokio::test]
async fn the_turn_lease_loop_renews_this_owners_unfinished_rows_and_stops_on_shutdown() {
    let (pool, _g) = test_pool().await;
    insert_channel_row_prereqs(&pool).await;
    let (owner, other) = (Uuid::new_v4(), Uuid::new_v4());
    let mine = insert_running(&pool, owner).await;
    let theirs = insert_running(&pool, other).await;
    sqlx::query("UPDATE turn SET lease_until = now() - interval '1 minute'")
        .execute(&pool)
        .await
        .unwrap();

    // The leases are set from the database clock, so they are compared against it, not the test host's.
    let db_now = || async {
        sqlx::query_scalar::<_, chrono::DateTime<chrono::Utc>>("SELECT now()")
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    let before = db_now().await;
    let (trigger, shutdown) = kubeclaw_broker::shutdown::Shutdown::channel();
    let handle = kubeclaw_coordinator::turn::durable::spawn_lease_loop(
        pool.clone(),
        owner,
        shutdown,
        std::sync::Arc::new(kubeclaw_coordinator::turn::live::LiveTurns::default()),
    );
    let renewed = until_row(&pool, &mine.to_string(), |r| {
        r.lease_until > before + chrono::Duration::seconds(30)
    })
    .await;
    assert_eq!(renewed.owner_instance, owner);
    assert!(
        turn_store::get(&pool, theirs)
            .await
            .unwrap()
            .unwrap()
            .lease_until
            < db_now().await,
        "another owner's lease is left to lapse"
    );
    trigger.fire();
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("the loop stops on the shutdown signal")
        .unwrap();
}

async fn insert_channel_row_prereqs(pool: &PgPool) {
    insert_channel(pool, "chan-lease", "cred").await;
}

async fn insert_running(pool: &PgPool, owner: Uuid) -> Uuid {
    let principal = common::insert_user(pool, &format!("u-{}", Uuid::new_v4())).await;
    let id = Uuid::new_v4();
    let mut conn = pool.acquire().await.unwrap();
    turn_store::insert_running(
        &mut conn,
        &turn_store::NewTurn {
            id,
            kind: TurnKind::TaskResult,
            channel_instance_id: "chan-lease".into(),
            // One running row per conversation key (migration 0114).
            conversation_ref: format!("c-{id}"),
            principal_id: principal.0,
            conversation_id: None,
            source_ref: Some("t".into()),
            payload: None,
            owner,
            lease: Duration::from_secs(60),
            resume: None,
            admitted_by: None,
            owner_subject: None,
        },
    )
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn the_turn_retention_class_deletes_old_ended_rows_only() {
    use kubeclaw_coordinator::retention::{run_pass_with, RetentionSettings};
    let (pool, _g) = test_pool().await;
    insert_channel_row_prereqs(&pool).await;
    let owner = Uuid::new_v4();
    let (old_ended, new_ended, old_running) = (
        insert_running(&pool, owner).await,
        insert_running(&pool, owner).await,
        insert_running(&pool, owner).await,
    );
    turn_store::end(
        &pool,
        &kubeclaw_store::fence::Fence::fresh(old_ended, owner),
        EndReason::Completed,
    )
    .await
    .unwrap();
    turn_store::end(
        &pool,
        &kubeclaw_store::fence::Fence::fresh(new_ended, owner),
        EndReason::Completed,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE turn SET ended_at = now() - interval '10 days' WHERE id = $1")
        .bind(old_ended)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE turn SET created_at = now() - interval '10 days' WHERE id = $1")
        .bind(old_running)
        .execute(&pool)
        .await
        .unwrap();

    let none = RetentionSettings {
        audit_days: 0,
        outbox_days: 0,
        task_result_days: 0,
        agent_run_days: 0,
        turn_days: 0,
        usage_days: 0,
        usage_daily_days: 0,
        conversation_days: 0,
        egress_event_days: 0,
    };
    let r = run_pass_with(&pool, &none, 100, 5).await;
    assert_eq!(r.deleted("turn"), 0, "0 keeps");
    let r = run_pass_with(
        &pool,
        &RetentionSettings {
            turn_days: 7,
            ..none
        },
        100,
        5,
    )
    .await;
    assert_eq!(r.deleted("turn"), 1);
    let left: Vec<Uuid> = sqlx::query_scalar("SELECT id FROM turn ORDER BY id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert!(left.contains(&new_ended) && left.contains(&old_running) && !left.contains(&old_ended));
}

struct PanicLlm;

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for PanicLlm {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        panic!("synthetic llm panic");
    }
}

/// No reason is recorded on a panic, so the drop guard of `run_turn_inner` spawns the `failed` write.
#[tokio::test]
async fn a_panicking_turn_ends_its_row_failed_through_the_drop_guard() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pan", "cred").await;
    link_identity(&pool, "chan-pan", "alice-native").await;
    let (_deps, _registry, addr) = spawn_server(pool.clone(), Arc::new(PanicLlm)).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-pan", "cred").await;
    send_in(&tx, inbound("conv", "k1")).await;
    let start = recv_start(&mut stream).await;
    assert!(recv_end(&mut stream).await.error.is_some());
    ended_with(&pool, &start.turn_id, EndReason::Failed).await;
}
