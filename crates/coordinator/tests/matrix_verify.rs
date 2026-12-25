//! Coordinator-side Matrix sender verification (M2d Task 4, spec §4/M5/M6/
//! M14): for a `matrix_event` channel, the coordinator fetches the claimed
//! event from the homeserver ITSELF, through the broker, with its own
//! minted token -- never trusting what the adapter claims on the wire
//! directly. This file wires a real `TurnDeps` (real Postgres via
//! `kubeclaw-test-support`, a scripted `FakeLlm`) against a real `ChannelServiceImpl`
//! the same way `tests/channel_service.rs` does, but with a real
//! `MatrixVerifier` pointed at a wiremock server standing in for "broker ->
//! homeserver".
//!
//! Several helpers below are deliberately duplicated from
//! `tests/channel_service.rs` rather than shared -- this crate's
//! `tests/*.rs` files are each their own binary with no shared `tests/
//! common` module today (see that file's own OIDC-helpers comment for the
//! same call).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeCapability, FakeJobRunner, FakeLlm, MatrixVerifier,
    RegistryOutboundSink,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    Register,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------- fixture constants: what the adapter claims on the wire ----------

const ROOM_ID: &str = "!room:example.org";
const SENDER: &str = "@alice:example.org";
const BODY: &str = "hi there";

// ---------- shared setup, duplicated from tests/channel_service.rs ----------

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Inserts a `channel_instance` whose manifest declares `matrix_event`
/// verification.
async fn insert_channel_requiring_matrix_event(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'matrix_event', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential(credential))
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// Provisions a channel-level `llm_turn` quota bucket -- needed for any test
/// that drives a real turn for the ANONYMOUS principal (`quota.rs`'s
/// documented fail-closed default for the shared anonymous identity).
async fn insert_channel_llm_turn_bucket(pool: &PgPool, channel_instance_id: &str) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())",
    )
    .bind(channel_instance_id)
    .execute(pool)
    .await
    .expect("insert channel llm_turn quota_bucket");
}

/// Links `mxid` to a fresh principal on `channel_instance_id` -- the brief's
/// "insert an identity row directly" option, via a real `user` row so the
/// identity insert's `user_id` foreign key is satisfied.
async fn link_matrix_identity(pool: &PgPool, channel_instance_id: &str, mxid: &str) -> uuid::Uuid {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .expect("insert user");
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{channel_instance_id}"))
        .bind(mxid)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert identity");
    user_id
}

/// Starts a real coordinator gRPC server, wired with a real `TurnDeps`
/// (real Postgres, a scripted `FakeLlm`) and the given `matrix` verifier --
/// mirrors `tests/channel_service.rs::spawn_server`, minus the OIDC/canned-
/// jobs parameters this file's tests never need.
async fn spawn_server(
    pool: PgPool,
    llm: impl kubeclaw_coordinator::LlmProvider + 'static,
    matrix: Option<Arc<MatrixVerifier>>,
) -> (Arc<ConnectionRegistry>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: std::sync::Arc::new(
            kubeclaw_coordinator::task::background::BackgroundJobs::new(
                kubeclaw_coordinator::config::BackgroundConfig::default(),
            ),
        ),
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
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
        matrix,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry.clone(), deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (registry, addr)
}

fn register_msg(instance_id: &str) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance_id.to_string(),
            channel_type: format!("{instance_id}-type"),
            version: "0.0.0".to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                threads: false,
                reactions: false,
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
    let stream = client.session(req).await.unwrap().into_inner();
    (tx, stream)
}

async fn send_inbound_and_await_end(
    tx: &mpsc::Sender<ChannelMsg>,
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    inbound: Inbound,
) -> OutboundEnd {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(inbound)),
    })
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("must receive a terminal message instead of hanging")
}

// ---------- Matrix-specific fixtures ----------

/// An `Inbound` matching a genuine Matrix delivery: `conversation_ref`/
/// `native_identity`/`text` are what the adapter claims (`ROOM_ID`/`SENDER`/
/// `BODY`), `signed_payload` is the claimed event_id.
fn matrix_inbound(event_id: &str, idempotency_key: &str) -> Inbound {
    Inbound {
        conversation_ref: ROOM_ID.to_string(),
        native_identity: SENDER.to_string(),
        text: BODY.to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: idempotency_key.to_string(),
        ts: 0,
        signed_payload: event_id.as_bytes().to_vec(),
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// The homeserver's own copy of a Matrix event, in the shape `check_event`
/// reads (`auth::matrix::check_event`'s doc comment).
fn matrix_event_json(
    sender: &str,
    room_id: &str,
    body: &str,
    origin_server_ts: i64,
) -> serde_json::Value {
    serde_json::json!({
        "sender": sender,
        "room_id": room_id,
        "type": "m.room.message",
        "content": { "msgtype": "m.text", "body": body },
        "origin_server_ts": origin_server_ts,
    })
}

/// The homeserver's copy of the event that genuinely matches what the
/// adapter claims (`ROOM_ID`/`SENDER`/`BODY`), fresh as of now.
fn genuine_event() -> serde_json::Value {
    matrix_event_json(SENDER, ROOM_ID, BODY, now_ms())
}

/// Mounts a wiremock stub answering every `GET` (the coordinator's own
/// event fetch) with `event`, unconditionally -- a fresh `MockServer` per
/// test only ever stands in for one homeserver round trip's worth of
/// interest, so no path/query matching is needed on top of `method("GET")`.
async fn mount_matrix_event(server: &MockServer, event: serde_json::Value) {
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(event))
        .mount(server)
        .await;
}

async fn dedupe_row_count(pool: &PgPool, channel_instance_id: &str, dedupe_key: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .fetch_one(pool)
    .await
    .expect("querying inbound_seen")
}

async fn message_count(pool: &PgPool, channel_instance_id: &str, conversation_ref: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM message m \
         JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2",
    )
    .bind(channel_instance_id)
    .bind(conversation_ref)
    .fetch_one(pool)
    .await
    .expect("querying message count")
}

fn scripted_reply(text: &str) -> FakeLlm {
    FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]])
}

// ---------- tests ----------

/// A valid event, for an mxid nobody has linked: the turn runs for the
/// built-in anonymous principal (M14) -- never provisioned, never refused.
#[tokio::test]
async fn a_valid_event_for_an_unlinked_mxid_runs_the_turn_as_anonymous() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-anon";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_matrix_event(&server, genuine_event()).await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("hello anonymous"),
        Some(matrix),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let end =
        send_inbound_and_await_end(&tx, &mut stream, matrix_inbound("$event-anon", "k1")).await;

    assert!(
        end.error.is_none(),
        "a genuine event for an unlinked mxid must not be refused: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello anonymous",
        "the control must show the turn actually ran to completion"
    );

    // Setup sanity: confirm nobody really is linked, so "ran as anonymous"
    // isn't vacuously true because the mxid happened to resolve anyway.
    let linked = kubeclaw_store::resolve_principal(&pool, &format!("channel:{chan}"), SENDER)
        .await
        .expect("resolve_principal query");
    assert_eq!(linked, None, "setup sanity: this mxid must not be linked");

    let _ = registry;
    drop(tx);
}

/// Positive control for the anonymous case above: the SAME kind of genuine
/// event, but with the mxid linked to a real principal beforehand, runs the
/// turn as that user (a distinct scripted reply, and no channel-level quota
/// bucket provisioned -- a named principal is unrestricted by default, so
/// this test would fail on quota alone if it had silently fallen back to
/// anonymous instead).
#[tokio::test]
async fn a_valid_event_for_a_linked_mxid_runs_the_turn_as_that_user() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-linked";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;
    link_matrix_identity(&pool, chan, SENDER).await;

    let server = MockServer::start().await;
    mount_matrix_event(&server, genuine_event()).await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("hello linked user"),
        Some(matrix),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let end =
        send_inbound_and_await_end(&tx, &mut stream, matrix_inbound("$event-linked", "k1")).await;

    assert!(
        end.error.is_none(),
        "a genuine event for a linked mxid must not be refused: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello linked user",
        "control: the turn must have actually run to completion for the linked user"
    );

    let _ = registry;
    drop(tx);
}

/// A homeserver event that mismatches the adapter's claim on any one of
/// sender/room/body, or is too old, must be rejected outright -- with no
/// turn (`end.text` empty) and, critically, no `inbound_seen` row burned
/// for the event_id, so a later genuine delivery of the same event isn't
/// blocked by the forged one (see `forged_then_genuine...` below for that
/// exact scenario). The positive control is the two tests above: the same
/// mechanism, with a matching event, succeeds.
#[tokio::test]
async fn a_mismatching_homeserver_event_is_rejected_with_no_turn_and_no_dedupe_row() {
    let cases: Vec<(&str, serde_json::Value)> = vec![
        (
            "wrong_sender",
            matrix_event_json("@mallory:example.org", ROOM_ID, BODY, now_ms()),
        ),
        (
            "wrong_room",
            matrix_event_json(SENDER, "!other-room:example.org", BODY, now_ms()),
        ),
        (
            "wrong_body",
            matrix_event_json(SENDER, ROOM_ID, "this is not what alice sent", now_ms()),
        ),
        (
            "stale",
            matrix_event_json(SENDER, ROOM_ID, BODY, now_ms() - 3_600_001),
        ),
    ];

    for (label, mismatched_event) in cases {
        let (pool, _container) = test_pool().await;
        let chan = format!("chan-matrix-{label}");
        insert_channel_requiring_matrix_event(&pool, &chan, "cred").await;

        let server = MockServer::start().await;
        mount_matrix_event(&server, mismatched_event).await;
        let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

        let (registry, addr) = spawn_server(
            pool.clone(),
            scripted_reply("should never run"),
            Some(matrix),
        )
        .await;
        let (tx, mut stream) = connect_and_register(addr, &chan, "cred").await;

        let event_id = format!("$event-{label}");
        let end =
            send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(&event_id, "k1")).await;

        let err = end
            .error
            .unwrap_or_else(|| panic!("{label}: a mismatching event must be refused"));
        assert_eq!(
            err.message, "identity could not be verified",
            "{label}: the refusal should name a verification failure"
        );
        assert!(
            end.text.is_empty(),
            "{label}: the turn must never have run: {:?}",
            end.text
        );

        let seen = dedupe_row_count(&pool, &chan, &event_id).await;
        assert_eq!(
            seen, 0,
            "{label}: a rejected delivery must never burn a dedupe key"
        );

        let _ = registry;
        drop(tx);
    }
}

/// The homeserver fetch itself failing (404 -- the claimed event doesn't
/// exist) must reject exactly like a mismatching event does, never treated
/// as "nothing to check, let it through".
#[tokio::test]
async fn a_404_event_fetch_is_rejected() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-404";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("should never run"),
        Some(matrix),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let event_id = "$event-404";
    let end = send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(event_id, "k1")).await;

    let err = end
        .error
        .expect("a 404 event fetch must be refused, not silently pass");
    assert_eq!(err.message, "identity could not be verified");
    assert!(end.text.is_empty(), "the turn must never have run");

    let seen = dedupe_row_count(&pool, chan, event_id).await;
    assert_eq!(seen, 0, "a rejected delivery must never burn a dedupe key");

    let _ = registry;
    drop(tx);
}

/// A homeserver 5xx is the operator side failing: `identity_unavailable`, not `identity_invalid`.
#[tokio::test]
async fn a_5xx_event_fetch_is_unavailable_not_invalid() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-500";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("should never run"),
        Some(matrix),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let event_id = "$event-500";
    let end = send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(event_id, "k1")).await;

    let err = end.error.expect("a 5xx event fetch must be refused");
    assert_eq!(
        err.code, "identity_unavailable",
        "an operator-side homeserver failure is not the user's fault"
    );
    assert!(end.text.is_empty(), "the turn must never have run");

    let seen = dedupe_row_count(&pool, chan, event_id).await;
    assert_eq!(seen, 0, "a rejected delivery must never burn a dedupe key");

    let _ = registry;
    drop(tx);
}

/// Fix round 1 (quality review, Important #1): a channel-level regression
/// test for the dot-segment issue `MatrixVerifier::verify` itself already
/// rejects (`auth::matrix::verify_path_safety_tests`) -- `conversation_ref`
/// is entirely adapter-controlled and becomes `claim.room_id`, so an
/// adapter (forged or buggy) that sends `".."` must be refused with no turn,
/// the same as any other verification failure, never treated specially.
/// Nothing needs to reach the wiremock server at all for this to be
/// provably rejected -- no mock is even mounted, so if the coordinator
/// somehow tried to make the request, `verify` would fail on the response
/// side too, but this test's real assertion is `end.error`/`end.text`,
/// exercised through the full channel path Task 4 added.
#[tokio::test]
async fn an_inbound_with_a_dot_dot_conversation_ref_is_rejected_with_no_turn() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-dotdot";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;

    let server = MockServer::start().await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("should never run"),
        Some(matrix),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let mut inbound = matrix_inbound("$event-dotdot", "k1");
    inbound.conversation_ref = "..".to_string();
    let end = send_inbound_and_await_end(&tx, &mut stream, inbound).await;

    let err = end
        .error
        .expect("a dot-segment conversation_ref must be refused");
    assert_eq!(err.message, "identity could not be verified");
    assert!(end.text.is_empty(), "the turn must never have run");

    assert_eq!(
        server.received_requests().await.unwrap().len(),
        0,
        "no request should ever reach the homeserver for an unsafe conversation_ref"
    );

    let _ = registry;
    drop(tx);
}

/// Forged-then-genuine: a first delivery claiming event E, but with a
/// homeserver copy that doesn't match, is rejected -- and crucially does
/// NOT burn E's dedupe key, so the real, later delivery of the same event
/// still runs a turn. The control is the genuine delivery alone
/// (`a_valid_event_for_an_unlinked_mxid_runs_the_turn_as_anonymous` above).
#[tokio::test]
async fn forged_then_genuine_delivery_of_the_same_event_still_runs_the_genuine_turn() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-forged-then-genuine";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    // First: the homeserver's real copy of E does not match what this
    // (forged) delivery claims -- exhausts after one request, so the
    // second (genuine) fetch below falls through to the mock mounted
    // after it.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(matrix_event_json(
            SENDER,
            ROOM_ID,
            "forged body, not what alice actually sent",
            now_ms(),
        )))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        scripted_reply("hello anonymous"),
        Some(matrix),
    )
    .await;

    let event_id = "$event-forged-then-genuine";

    // The forged attempt.
    {
        let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(event_id, "k-forged"))
                .await;
        let err = end.error.expect("the forged delivery must be refused");
        assert_eq!(err.message, "identity could not be verified");
        assert!(end.text.is_empty());
        drop(tx);
    }

    // Now the homeserver's real copy of E, matching the claim.
    mount_matrix_event(&server, genuine_event()).await;

    // The genuine delivery of the SAME event_id.
    {
        let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(event_id, "k-genuine"))
                .await;
        assert!(
            end.error.is_none(),
            "the genuine delivery of the same event must not be blocked by the earlier forged one: {:?}",
            end.error
        );
        assert_eq!(
            end.text, "hello anonymous",
            "the genuine delivery must actually run a turn"
        );
        drop(tx);
    }

    let _ = registry;
}

/// Replay: the genuine event E delivered twice with DIFFERENT
/// idempotency_keys is one turn -- the matrix dedupe key is the verified
/// event_id, not the adapter-supplied idempotency_key (T3). The control is
/// a genuine, DIFFERENT event F, which runs its own second turn -- proving
/// the single-turn result above is really about deduplication on E, not
/// merely "this channel only ever runs one turn".
#[tokio::test]
async fn replaying_the_same_verified_event_with_different_idempotency_keys_runs_one_turn() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-replay";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_matrix_event(&server, genuine_event()).await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![
            vec![
                StreamEvent::TextDelta("first turn".to_string()),
                StreamEvent::End {
                    stop_reason: "end_turn".to_string(),
                },
            ],
            vec![
                StreamEvent::TextDelta("second turn".to_string()),
                StreamEvent::End {
                    stop_reason: "end_turn".to_string(),
                },
            ],
        ]),
        Some(matrix),
    )
    .await;

    let event_id = "$event-replay-e";

    // First delivery of E: runs a turn.
    {
        let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, matrix_inbound(event_id, "k-first")).await;
        assert!(
            end.error.is_none(),
            "the first delivery must succeed: {:?}",
            end.error
        );
        assert_eq!(end.text, "first turn");
        drop(tx);
    }

    // Same event_id, different idempotency_key: deduplicated. A correctly
    // deduped delivery is an *ack by doing nothing* (`channel/mod.rs`'s own
    // comment on this) -- no OutboundEnd, no OutboundStart, nothing at all
    // is ever sent for it, so there is no event to wait on: an event-driven
    // assertion is not possible here, only a timing-based one. Fix round 1
    // (quality review, minor #4): a single blind sleep-then-check can pass
    // vacuously on a slow host that simply hasn't gotten around to running
    // the (erroneous, if the dedupe regressed) second turn yet by the time
    // one fixed sleep elapses. Polling repeatedly over the same ~2s budget
    // and asserting the count STAYS put on every sample makes a slow-but-
    // eventually-wrong second turn fail this test too, not just a fast one.
    {
        let (tx, stream) = connect_and_register(addr, chan, "cred").await;
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(matrix_inbound(
                event_id,
                "k-second-different",
            ))),
        })
        .await
        .unwrap();

        let expected = message_count(&pool, chan, ROOM_ID).await;
        assert_eq!(
            expected, 2,
            "sanity: exactly one turn's worth of messages (1 user + 1 assistant) \
             must already exist from the first delivery before polling"
        );
        for _ in 0..8 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let count = message_count(&pool, chan, ROOM_ID).await;
            assert_eq!(
                count, expected,
                "a replayed delivery of the same verified event must not run a second turn"
            );
        }
        drop(tx);
        drop(stream);
    }

    // Control: a genuine, DIFFERENT event F still runs its own second turn --
    // proving dedup is keyed on the event, not "this channel is now closed
    // to further turns".
    {
        let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, matrix_inbound("$event-replay-f", "k-f"))
                .await;
        assert!(
            end.error.is_none(),
            "control: event F must run: {:?}",
            end.error
        );
        assert_eq!(
            end.text, "second turn",
            "control: a genuinely different event must run its own turn"
        );
        drop(tx);
    }

    let _ = registry;
}

/// A `matrix_event` channel with `deps.matrix: None` (no `MatrixVerifier`
/// configured for this coordinator at all) must fail closed -- the same
/// rule `tests/channel_service.rs`'s equivalent test exercises against its
/// own harness; repeated here against THIS file's own `spawn_server` (whose
/// `matrix` parameter this whole file otherwise always supplies) as a
/// sanity check that passing `None` through it really does disable
/// verification rather than silently reusing a previous test's verifier.
#[tokio::test]
async fn a_matrix_event_channel_with_no_verifier_configured_is_rejected() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-unconfigured";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;

    let (registry, addr) =
        spawn_server(pool.clone(), scripted_reply("should never run"), None).await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;

    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        matrix_inbound("$event-unconfigured", "k1"),
    )
    .await;

    let err = end
        .error
        .expect("a matrix_event channel with no verifier configured must be refused");
    assert_eq!(err.code, "identity_unavailable", "{err:?}");
    assert!(
        err.message.contains("temporarily unavailable"),
        "the refusal should name the reason: {err:?}"
    );
    assert!(end.text.is_empty(), "the turn must never have run");

    let _ = registry;
    drop(tx);
}

/// S1.0: a disabled linked mxid is refused and the model never runs. Control: the same genuine event ran while active.
#[tokio::test]
async fn a_disabled_linked_mxid_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "chan-matrix-disabled";
    insert_channel_requiring_matrix_event(&pool, chan, "cred").await;
    let user = link_matrix_identity(&pool, chan, SENDER).await;
    let server = MockServer::start().await;
    mount_matrix_event(&server, genuine_event()).await;
    let matrix = Arc::new(MatrixVerifier::new(server.uri(), None));
    let llm = Arc::new(two_replies("MODEL REPLY"));
    let (_registry, addr) = spawn_server(pool.clone(), SharedLlm(llm.clone()), Some(matrix)).await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
    let first =
        send_inbound_and_await_end(&tx, &mut stream, matrix_inbound("$event-disabled", "k1")).await;
    assert_eq!(
        first.text, "MODEL REPLY",
        "control: active linked mxid runs: {:?}",
        first.error
    );
    let after_control = llm.requests().len();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let end =
        send_inbound_and_await_end(&tx, &mut stream, matrix_inbound("$event-disabled-2", "k2"))
            .await;
    let refusal = end.error.as_ref().expect("a disabled principal must be refused");
    assert_eq!(refusal.code, "turn_error", "run_turn_body's PrincipalDisabled refusal code");
    assert_eq!(refusal.message, kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE);
    assert!(end.text.is_empty(), "the model must not have run");
    assert_eq!(llm.requests().len(), after_control, "the model saw nothing beyond the control turn");
}

/// Lets a test keep a handle on the `FakeLlm` it hands to `spawn_server`, to inspect the requests it received.
struct SharedLlm(Arc<FakeLlm>);

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for SharedLlm {
    fn supports_images(&self) -> bool {
        self.0.supports_images()
    }
    fn supports_document(&self, mime: &str) -> bool {
        self.0.supports_document(mime)
    }
    async fn complete(
        &self,
        req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        self.0.complete(req).await
    }
}

/// Two identical scripted replies: the control turn consumes one, so a turn wrongly admitted after the disable would
/// still get a reply (and fail the empty-text assertion) rather than erroring on an exhausted script.
fn two_replies(text: &str) -> FakeLlm {
    let turn = vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ];
    FakeLlm::scripted(vec![turn.clone(), turn])
}
