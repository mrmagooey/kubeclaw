//! Issue #68 (inbound text / conversation_ref limits, the 1 MiB frame ceiling) and issue #58
//! (`OutboundEnd.conversation_ref`). Real Postgres, in-process gRPC like `channel_dedupe.rs`.
//! The helpers are duplicated from that file on purpose: every `tests/*.rs` is its own binary.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{
    channel_server, ChannelServiceImpl, DUPLICATE_DELIVERY_CODE, INVALID_CONVERSATION_REF_CODE,
    INVALID_NATIVE_IDENTITY_CODE, MAX_CONVERSATION_REF_BYTES, MAX_INBOUND_FRAME_BYTES,
    MAX_INBOUND_TEXT_BYTES, MESSAGE_TOO_LARGE_CODE, NOTHING_TO_CANCEL_CODE,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, OidcVerifier, RegistryOutboundSink,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    OutboundOrigin, OutboundStart, Register, Registered,
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OIDC_ISSUER: &str = "https://idp.example.com";
const OIDC_AUDIENCE: &str = "kubeclaw-web";
const OIDC_JWKS_PATH: &str = "/oidc-jwks/jwks.json";

// ---------- OIDC helpers ----------

#[derive(Serialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    exp: i64,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn claims(sub: &str, exp: i64) -> Claims {
    Claims {
        iss: OIDC_ISSUER.to_string(),
        sub: sub.to_string(),
        aud: OIDC_AUDIENCE.to_string(),
        exp,
    }
}

fn sign(private: &RsaPrivateKey, c: &Claims) -> Vec<u8> {
    let pem = private.to_pkcs1_pem(LineEnding::LF).unwrap();
    let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("kid-a".to_string());
    jsonwebtoken::encode(&header, c, &key).unwrap().into_bytes()
}

async fn oidc_fixture() -> (RsaPrivateKey, MockServer, Arc<OidcVerifier>) {
    let private = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let public: RsaPublicKey = private.to_public_key();
    let jwk = serde_json::json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "kid-a",
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    });
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(OIDC_JWKS_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "keys": [jwk] })),
        )
        .mount(&server)
        .await;
    let verifier = Arc::new(OidcVerifier::new(
        OIDC_ISSUER.to_string(),
        OIDC_AUDIENCE.to_string(),
        format!("{}{}", server.uri(), OIDC_JWKS_PATH),
    ));
    (private, server, verifier)
}

// ---------- fixtures ----------

async fn insert_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential("cred"))
    .execute(pool)
    .await
    .unwrap();
}

async fn link_identity(pool: &PgPool, instance: &str, native: &str) -> uuid::Uuid {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{instance}"))
        .bind(native)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    user_id
}

fn scripted(replies: usize) -> FakeLlm {
    FakeLlm::scripted(
        (0..replies)
            .map(|i| {
                vec![
                    kubeclaw_coordinator::llm::StreamEvent::TextDelta(format!("reply-{i}")),
                    kubeclaw_coordinator::llm::StreamEvent::End {
                        stop_reason: "end_turn".to_string(),
                    },
                ]
            })
            .collect(),
    )
}

async fn spawn(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    oidc: Option<Arc<OidcVerifier>>,
) -> SocketAddr {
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
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm,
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
        oidc,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry, deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(channel_server(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

type Tx = mpsc::Sender<ChannelMsg>;
type Rx = tonic::Streaming<CoordinatorMsg>;

async fn connect_with_registered(addr: SocketAddr, instance: &str) -> (Tx, Rx, Registered) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".to_string(),
            features: Some(Features {
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Some(coordinator_msg::Payload::Registered(registered)) = first.payload else {
        panic!("the first frame must be Registered");
    };
    (tx, stream, registered)
}

async fn connect(addr: SocketAddr, instance: &str) -> (Tx, Rx) {
    let (tx, s, _) = connect_with_registered(addr, instance).await;
    (tx, s)
}

fn inbound(native: &str, conv: &str, key: &str, signed_payload: Vec<u8>) -> Inbound {
    Inbound {
        conversation_ref: conv.to_string(),
        native_identity: native.to_string(),
        text: "hi there".to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: key.to_string(),
        ts: 0,
        signed_payload,
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

async fn send(tx: &Tx, i: Inbound) {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(i)),
    })
    .await
    .unwrap();
}

async fn recv<T>(stream: &mut Rx, pick: impl Fn(coordinator_msg::Payload) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = stream.message().await.unwrap().expect("stream ended");
            if let Some(f) = m.payload.and_then(&pick) {
                return f;
            }
        }
    })
    .await
    .expect("expected message never arrived")
}

async fn recv_start(s: &mut Rx) -> OutboundStart {
    recv(s, |p| match p {
        coordinator_msg::Payload::OutboundStart(x) => Some(x),
        _ => None,
    })
    .await
}

async fn recv_end(s: &mut Rx) -> OutboundEnd {
    recv(s, |p| match p {
        coordinator_msg::Payload::OutboundEnd(x) => Some(x),
        _ => None,
    })
    .await
}

/// Sends `i` and returns its terminal End.
async fn run(tx: &Tx, s: &mut Rx, i: Inbound) -> OutboundEnd {
    send(tx, i).await;
    recv_end(s).await
}

/// Sends a replay and asserts the explicit duplicate answer, with the RAW key echoed in the Start.
#[allow(dead_code)]
async fn expect_duplicate(tx: &Tx, s: &mut Rx, i: Inbound) {
    let raw = i.idempotency_key.clone();
    send(tx, i).await;
    let start = recv_start(s).await;
    assert_eq!(start.idempotency_key, raw, "the Start echoes the RAW key");
    assert_eq!(start.origin, OutboundOrigin::OriginReply as i32);
    let end = recv_end(s).await;
    assert_eq!(end.turn_id, start.turn_id);
    assert_eq!(end.error.expect("coded").code, DUPLICATE_DELIVERY_CODE);
}

fn ran(end: &OutboundEnd) -> bool {
    end.error.is_none() && end.text.starts_with("reply-")
}

async fn user_messages(pool: &PgPool, instance: &str, conv: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = 'user'",
    )
    .bind(instance)
    .bind(conv)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn seen_keys(pool: &PgPool, instance: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT dedupe_key FROM inbound_seen WHERE channel_instance_id = $1")
        .bind(instance)
        .fetch_all(pool)
        .await
        .unwrap()
}

fn with_text(mut i: Inbound, text: String) -> Inbound {
    i.text = text;
    i
}

async fn conversation_rows(pool: &PgPool, instance: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM conversation WHERE channel_instance_id = $1")
        .bind(instance)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Sends `i` and returns its (Start, End) pair.
async fn run_pair(tx: &Tx, s: &mut Rx, i: Inbound) -> (OutboundStart, OutboundEnd) {
    send(tx, i).await;
    let start = recv_start(s).await;
    let end = recv_end(s).await;
    assert_eq!(start.turn_id, end.turn_id);
    (start, end)
}

fn code(end: &OutboundEnd) -> &str {
    end.error.as_ref().map(|e| e.code.as_str()).unwrap_or("")
}

// ---------- #68 ----------

#[tokio::test]
async fn registered_limits_carry_the_text_and_conversation_ref_limits() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-lim", "none").await;
    let addr = spawn(pool, Arc::new(scripted(0)), None).await;
    let (_tx, _s, registered) = connect_with_registered(addr, "chan-lim").await;
    let limits = registered.limits.expect("limits");
    assert_eq!(limits.max_inbound_text_bytes, 262_144);
    assert_eq!(limits.max_conversation_ref_bytes, 512);
    assert_eq!(
        limits.max_inbound_text_bytes as usize,
        MAX_INBOUND_TEXT_BYTES
    );
    assert_eq!(
        limits.max_conversation_ref_bytes as usize,
        MAX_CONVERSATION_REF_BYTES
    );
}

#[tokio::test]
async fn text_at_the_limit_runs_and_one_byte_over_is_refused_without_a_conversation_row() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-text", "none").await;
    link_identity(&pool, "chan-text", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(2)), None).await;
    let (tx, mut s) = connect(addr, "chan-text").await;

    let at_limit = with_text(
        inbound("alice", "room-ok", "1", vec![]),
        "a".repeat(MAX_INBOUND_TEXT_BYTES),
    );
    assert!(
        ran(&run(&tx, &mut s, at_limit).await),
        "exactly 262144 bytes is accepted"
    );
    let rows = conversation_rows(&pool, "chan-text").await;
    assert_eq!(rows, 1);

    let over = with_text(
        inbound("alice", "room-big", "2", vec![]),
        "a".repeat(MAX_INBOUND_TEXT_BYTES + 1),
    );
    let (start, end) = run_pair(&tx, &mut s, over).await;
    assert_eq!(start.idempotency_key, "2");
    assert_eq!(code(&end), MESSAGE_TOO_LARGE_CODE);
    assert!(
        end.error.unwrap().message.contains("262144"),
        "the limit is named"
    );
    assert_eq!(
        conversation_rows(&pool, "chan-text").await,
        rows,
        "a refused frame creates no conversation row"
    );
    assert_eq!(user_messages(&pool, "chan-text", "room-big").await, 0);
    assert!(
        seen_keys(&pool, "chan-text").await.len() == 1,
        "the refused key is not recorded: only the accepted message's key is"
    );

    // The size is in BYTES: 131073 two-byte characters is 262146 bytes though far fewer than 262144 characters.
    let multibyte = with_text(
        inbound("alice", "room-mb", "3", vec![]),
        "\u{e9}".repeat(MAX_INBOUND_TEXT_BYTES / 2 + 1),
    );
    let (_, end) = run_pair(&tx, &mut s, multibyte).await;
    assert_eq!(code(&end), MESSAGE_TOO_LARGE_CODE);

    // The next normal message on the same stream still works.
    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("alice", "room-ok", "4", vec![])
    )
    .await));
}

#[tokio::test]
async fn a_bad_conversation_ref_is_refused_with_its_own_code_and_a_good_boundary_ref_runs() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-ref", "none").await;
    link_identity(&pool, "chan-ref", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-ref").await;

    for (n, bad) in [
        "".to_string(),
        "x".repeat(MAX_CONVERSATION_REF_BYTES + 1),
        "ro\0om".to_string(),
    ]
    .into_iter()
    .enumerate()
    {
        let (_, end) = run_pair(
            &tx,
            &mut s,
            inbound("alice", &bad, &format!("b{n}"), vec![]),
        )
        .await;
        assert_eq!(code(&end), INVALID_CONVERSATION_REF_CODE, "ref #{n}");
    }
    assert_eq!(conversation_rows(&pool, "chan-ref").await, 0);

    let boundary = "x".repeat(MAX_CONVERSATION_REF_BYTES);
    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("alice", &boundary, "ok", vec![])
    )
    .await));
    assert_eq!(conversation_rows(&pool, "chan-ref").await, 1);
}

#[tokio::test]
async fn a_cancel_with_oversized_text_is_not_refused_for_size() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-cancel", "none").await;
    link_identity(&pool, "chan-cancel", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(0)), None).await;
    let (tx, mut s) = connect(addr, "chan-cancel").await;

    let mut c = with_text(
        inbound("alice", "room", "c1", vec![]),
        "a".repeat(MAX_INBOUND_TEXT_BYTES + 1000),
    );
    c.control = 1;
    let (start, end) = run_pair(&tx, &mut s, c).await;
    assert_eq!(
        code(&end),
        NOTHING_TO_CANCEL_CODE,
        "text is ignored on a CANCEL, so not limited"
    );
    assert_eq!(end.conversation_ref, "room");
    assert_eq!(start.conversation_ref, "room");
}

#[tokio::test]
async fn the_refusal_is_identical_for_a_valid_and_an_invalid_token_and_spends_no_jwks_work() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-oracle", "oidc_jwt").await;
    let (private, jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-oracle").await;

    let valid = sign(&private, &claims("alice-sub", now() + 3600));
    let garbage = b"not.a.token".to_vec();
    let mut seen = Vec::new();
    for (n, token) in [valid.clone(), garbage.clone(), vec![]]
        .into_iter()
        .enumerate()
    {
        let big = with_text(
            inbound("n", "room", &format!("big{n}"), token.clone()),
            "a".repeat(MAX_INBOUND_TEXT_BYTES + 1),
        );
        let (_, end) = run_pair(&tx, &mut s, big).await;
        seen.push((code(&end).to_string(), end.error.unwrap().message));
        let bad_ref = inbound(
            "n",
            &"x".repeat(MAX_CONVERSATION_REF_BYTES + 1),
            &format!("r{n}"),
            token,
        );
        let (_, end) = run_pair(&tx, &mut s, bad_ref).await;
        seen.push((code(&end).to_string(), end.error.unwrap().message));
    }
    assert_eq!(seen[0], seen[2]);
    assert_eq!(
        seen[0], seen[4],
        "valid / garbage / absent token: same refusal"
    );
    assert_eq!(seen[1], seen[3]);
    assert_eq!(seen[1], seen[5]);
    assert_eq!(seen[0].0, MESSAGE_TOO_LARGE_CODE);
    assert_eq!(seen[1].0, INVALID_CONVERSATION_REF_CODE);
    assert_eq!(
        jwks.received_requests().await.unwrap().len(),
        0,
        "no JWKS fetch was spent on a refused frame"
    );
    assert_eq!(conversation_rows(&pool, "chan-oracle").await, 0);

    // Control: a normal message with the valid token does reach verification (the JWKS mock is hit).
    assert!(ran(
        &run(&tx, &mut s, inbound("n", "room", "good", valid)).await
    ));
    assert!(!jwks.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_frame_above_the_ceiling_ends_the_stream_with_out_of_range() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-frame", "none").await;
    link_identity(&pool, "chan-frame", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-frame").await;

    let huge = with_text(
        inbound("alice", "room", "huge", vec![]),
        "a".repeat(MAX_INBOUND_FRAME_BYTES + 1),
    );
    send(&tx, huge).await;
    let next = tokio::time::timeout(Duration::from_secs(10), s.message())
        .await
        .expect("the stream must end, not hang");
    // OBSERVED behaviour (recorded for the adapter guide): tonic rejects the oversized message while decoding and
    // ends the whole session stream, delivering the status to the adapter, with `OutOfRange`; no OutboundStart/End is sent for it.
    let status = next.expect_err("an oversized frame ends the stream with a gRPC error");
    assert_eq!(status.code(), tonic::Code::OutOfRange, "{status:?}");
    assert_eq!(
        status.message(),
        "inbound frame is over the 1048576 byte (1 MiB) limit",
        "a fixed message, never tonic's own text"
    );
    assert_eq!(conversation_rows(&pool, "chan-frame").await, 0);
}

// ---------- #58 ----------

/// Walks the protobuf wire format and returns (field number, payload) for each top-level field, the way a decoder
/// generated from the schema BEFORE field 6 existed would: fields it does not know are skipped by wire type.
fn wire_fields(mut b: &[u8]) -> Vec<(u32, Vec<u8>)> {
    fn varint(b: &mut &[u8]) -> u64 {
        let (mut v, mut shift) = (0u64, 0);
        loop {
            let byte = b[0];
            *b = &b[1..];
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return v;
            }
            shift += 7;
        }
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let tag = varint(&mut b);
        let (field, wire) = ((tag >> 3) as u32, tag & 7);
        match wire {
            0 => out.push((field, varint(&mut b).to_le_bytes().to_vec())),
            2 => {
                let len = varint(&mut b) as usize;
                out.push((field, b[..len].to_vec()));
                b = &b[len..];
            }
            other => panic!("unexpected wire type {other}"),
        }
    }
    out
}

#[tokio::test]
async fn every_end_carries_the_conversation_ref_and_an_old_decoder_still_reads_it() {
    use kubeclaw_proto::prost::Message;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-endref", "none").await;
    link_identity(&pool, "chan-endref", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-endref").await;

    // Normal turn.
    let (start, end) = run_pair(&tx, &mut s, inbound("alice", "room-1", "k1", vec![])).await;
    assert!(ran(&end));
    assert_eq!(end.conversation_ref, "room-1");
    assert_eq!(start.conversation_ref, "room-1");

    // The old decoder: fields 1-5 are present and intact, field 6 is just another unknown field to skip.
    let fields = wire_fields(&end.encode_to_vec());
    let get = |n: u32| fields.iter().find(|(f, _)| *f == n).map(|(_, v)| v.clone());
    assert_eq!(get(1).unwrap(), end.turn_id.as_bytes());
    assert_eq!(get(2).unwrap(), end.text.as_bytes());
    assert_eq!(get(6).unwrap(), b"room-1");

    // Refused turn (size).
    let big = with_text(
        inbound("alice", "room-2", "k2", vec![]),
        "a".repeat(MAX_INBOUND_TEXT_BYTES + 1),
    );
    let (_, end) = run_pair(&tx, &mut s, big).await;
    assert_eq!(end.conversation_ref, "room-2");

    // Duplicate.
    send(&tx, inbound("alice", "room-1", "k1", vec![])).await;
    let _ = recv_start(&mut s).await;
    let end = recv_end(&mut s).await;
    assert_eq!(code(&end), DUPLICATE_DELIVERY_CODE);
    assert_eq!(end.conversation_ref, "room-1");

    // Cancel.
    let mut c = inbound("alice", "room-3", "k3", vec![]);
    c.control = 1;
    let (_, end) = run_pair(&tx, &mut s, c).await;
    assert_eq!(code(&end), NOTHING_TO_CANCEL_CODE);
    assert_eq!(end.conversation_ref, "room-3");
}

#[tokio::test]
async fn an_oversize_or_control_char_native_identity_is_refused_on_weak_schemes_only() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    for (id, scheme) in [
        ("chan-nid-none", "none"),
        ("chan-nid-att", "adapter_attested"),
    ] {
        insert_channel(&pool, id, scheme).await;
        link_identity(&pool, id, &"n".repeat(256)).await;
        let addr = spawn(pool.clone(), Arc::new(scripted(3)), None).await;
        let (tx, mut s) = connect(addr, id).await;
        // 256 characters is accepted (positive control): never this refusal (and on `none` it runs).
        let end = run(&tx, &mut s, inbound(&"n".repeat(256), "room", "ok", vec![])).await;
        assert_ne!(
            code(&end),
            INVALID_NATIVE_IDENTITY_CODE,
            "{scheme}: 256 chars"
        );
        if scheme == "none" {
            assert!(ran(&end), "none: 256 chars runs");
        }
        for (n, bad) in [
            "n".repeat(257),
            "al\nice".to_string(),
            "al\0ice".to_string(),
        ]
        .into_iter()
        .enumerate()
        {
            let (_, end) = run_pair(
                &tx,
                &mut s,
                inbound(&bad, "room", &format!("bad{n}"), vec![]),
            )
            .await;
            assert_eq!(code(&end), INVALID_NATIVE_IDENTITY_CODE, "{scheme} #{n}");
        }
        // EMPTY is not this check's business: it is whatever it was before (never this refusal).
        let (_, end) = run_pair(&tx, &mut s, inbound("", "room", "empty", vec![])).await;
        assert_ne!(
            end.error.as_ref().map(|e| e.code.as_str()),
            Some(INVALID_NATIVE_IDENTITY_CODE),
            "{scheme}: empty keeps today's behaviour"
        );
    }

    // oidc_jwt never reads native_identity for identity: an over-long one is unaffected.
    insert_channel(&pool, "chan-nid-oidc", "oidc_jwt").await;
    let (private, _jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-nid-oidc").await;
    let token = sign(&private, &claims("alice-sub", now() + 3600));
    assert!(ran(&run(
        &tx,
        &mut s,
        inbound(&"n".repeat(1000), "room", "k", token)
    )
    .await));
}
