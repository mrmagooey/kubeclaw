//! Issue #66 (the idempotency key is scoped by conversation, principal and, on the weak schemes,
//! native identity; the adapter's RAW key is still what is echoed) and issue #63 (dedupe is
//! consulted only AFTER verification). Real Postgres, in-process gRPC like `channel_service.rs`.
//! The helpers are duplicated from that file on purpose: every `tests/*.rs` is its own binary.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

mod common;
use common::gated;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{
    scoped_dedupe_key, ChannelServiceImpl, DUPLICATE_DELIVERY_CODE,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, OidcVerifier, RegistryOutboundSink,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, DeleteConversationRequest, Features,
    Inbound, OutboundEnd, OutboundOrigin, OutboundStart, Register,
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
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

type Tx = mpsc::Sender<ChannelMsg>;
type Rx = tonic::Streaming<CoordinatorMsg>;

async fn connect(addr: SocketAddr, instance: &str) -> (Tx, Rx) {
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
    assert!(matches!(
        first.payload,
        Some(coordinator_msg::Payload::Registered(_))
    ));
    (tx, stream)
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

// ---------- #66 ----------

#[tokio::test]
async fn the_same_key_in_two_conversations_runs_both_turns() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-xconv", "none").await;
    link_identity(&pool, "chan-xconv", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(2)), None).await;
    let (tx, mut s) = connect(addr, "chan-xconv").await;

    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("alice", "room-a", "1", vec![])
    )
    .await));
    assert!(
        ran(&run(&tx, &mut s, inbound("alice", "room-b", "1", vec![])).await),
        "key `1` in another conversation must not be suppressed"
    );
    assert_eq!(user_messages(&pool, "chan-xconv", "room-a").await, 1);
    assert_eq!(user_messages(&pool, "chan-xconv", "room-b").await, 1);
    // Control: the same conversation IS deduplicated.
    expect_duplicate(&tx, &mut s, inbound("alice", "room-a", "1", vec![])).await;
}

#[tokio::test]
async fn two_oidc_principals_in_one_conversation_with_the_same_key_both_run() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-xprin", "oidc_jwt").await;
    let (private, _jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(2)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-xprin").await;

    // S1: a non-group oidc conversation belongs to its first user, so the shared conversation is a GROUP room (shared, D7).
    let group = |mut i: Inbound| {
        i.conversation_kind = kubeclaw_proto::channel::ConversationKind::Group as i32;
        i
    };
    let alice = sign(&private, &claims("alice-sub", now() + 3600));
    let bob = sign(&private, &claims("bob-sub", now() + 3600));
    assert!(ran(&run(
        &tx,
        &mut s,
        group(inbound("n", "shared", "1", alice.clone()))
    )
    .await));
    assert!(
        ran(&run(&tx, &mut s, group(inbound("n", "shared", "1", bob))).await),
        "one user's key must not suppress another user's message"
    );
    assert_eq!(user_messages(&pool, "chan-xprin", "shared").await, 2);
    // Control: the same principal resending the same key is a duplicate (raw key echoed).
    expect_duplicate(&tx, &mut s, group(inbound("n", "shared", "1", alice))).await;
}

#[tokio::test]
async fn two_native_identities_on_a_none_channel_with_the_same_key_both_run() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-xnative", "none").await;
    link_identity(&pool, "chan-xnative", "alice").await;
    link_identity(&pool, "chan-xnative", "bob").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(2)), None).await;
    let (tx, mut s) = connect(addr, "chan-xnative").await;
    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("alice", "room", "1", vec![])
    )
    .await));
    assert!(ran(
        &run(&tx, &mut s, inbound("bob", "room", "1", vec![])).await
    ));
}

#[tokio::test]
async fn a_resend_gets_duplicate_delivery_with_the_raw_key_and_the_row_is_stored_scoped() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-raw", "none").await;
    link_identity(&pool, "chan-raw", "alice").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-raw").await;

    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("alice", "room", "raw-key", vec![])
    )
    .await));
    expect_duplicate(&tx, &mut s, inbound("alice", "room", "raw-key", vec![])).await;

    let want = scoped_dedupe_key("room", None, "alice", "raw-key");
    assert_eq!(want.len(), 64);
    assert_eq!(seen_keys(&pool, "chan-raw").await, vec![want]);
    assert_eq!(user_messages(&pool, "chan-raw", "room").await, 1);
}

#[tokio::test]
async fn a_delete_cancelled_queued_messages_key_is_recorded_under_the_scoped_key() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-del", "none").await;
    link_identity(&pool, "chan-del", "alice").await;
    let (llm, mut started, _release) = gated();
    let addr = spawn(pool.clone(), llm, None).await;
    let (tx, mut s) = connect(addr, "chan-del").await;

    send(&tx, inbound("alice", "room", "m1", vec![])).await;
    recv_start(&mut s).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), started.recv()).await,
        Ok(Some(1))
    );
    send(&tx, inbound("alice", "room", "m2", vec![])).await; // queued behind m1
    recv_start(&mut s).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let mut req = Request::new(DeleteConversationRequest {
        conversation_ref: "room".to_string(),
    });
    req.metadata_mut().insert(
        kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
        MetadataValue::try_from("chan-del").unwrap(),
    );
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    client.delete_conversation(req).await.unwrap();

    let want = scoped_dedupe_key("room", None, "alice", "m2");
    let mut recorded = false;
    for _ in 0..50 {
        if seen_keys(&pool, "chan-del").await.contains(&want) {
            recorded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(recorded, "the cancelled message's SCOPED key is recorded");
    assert!(
        !seen_keys(&pool, "chan-del")
            .await
            .contains(&"m2".to_string()),
        "never the raw key"
    );
    // A replay in that conversation is dropped as a duplicate ...
    expect_duplicate(&tx, &mut s, inbound("alice", "room", "m2", vec![])).await;
}

#[tokio::test]
async fn a_cancelled_messages_key_does_not_suppress_the_same_key_in_another_conversation() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-del2", "none").await;
    link_identity(&pool, "chan-del2", "alice").await;
    let (llm, mut started, release) = gated();
    let addr = spawn(pool.clone(), llm, None).await;
    let (tx, mut s) = connect(addr, "chan-del2").await;

    send(&tx, inbound("alice", "room", "m1", vec![])).await;
    recv_start(&mut s).await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), started.recv()).await,
        Ok(Some(1))
    );
    send(&tx, inbound("alice", "room", "m2", vec![])).await;
    recv_start(&mut s).await;
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let mut req = Request::new(DeleteConversationRequest {
        conversation_ref: "room".to_string(),
    });
    req.metadata_mut().insert(
        kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
        MetadataValue::try_from("chan-del2").unwrap(),
    );
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    client.delete_conversation(req).await.unwrap();
    let want = scoped_dedupe_key("room", None, "alice", "m2");
    for _ in 0..50 {
        if seen_keys(&pool, "chan-del2").await.contains(&want) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // The same raw key in ANOTHER conversation is not dropped: it starts a turn.
    release.add_permits(10);
    send(&tx, inbound("alice", "other-room", "m2", vec![])).await;
    let start = recv_start(&mut s).await;
    let reached = tokio::time::timeout(Duration::from_secs(10), started.recv()).await;
    assert_eq!(reached, Ok(Some(2)), "the turn reached the model");
    let end = loop {
        let e = recv_end(&mut s).await; // earlier Ends are the cancelled turns'
        if e.turn_id == start.turn_id {
            break e;
        }
    };
    assert_ne!(
        end.error.map(|e| e.code),
        Some(DUPLICATE_DELIVERY_CODE.to_string()),
        "not answered as a duplicate"
    );
}

#[tokio::test]
async fn a_pre_turn_failure_releases_the_scoped_row_so_the_retry_runs() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-rel", "none").await;
    link_identity(&pool, "chan-rel", "alice").await;
    sqlx::query(
        "ALTER TABLE conversation ADD CONSTRAINT test_poison \
         CHECK (conversation_ref <> 'poison-ref')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-rel").await;

    let failed = run(&tx, &mut s, inbound("alice", "poison-ref", "k", vec![])).await;
    assert!(
        failed.error.is_some(),
        "the poisoned conversation fails pre-turn"
    );
    assert!(
        seen_keys(&pool, "chan-rel").await.is_empty(),
        "the scoped row was released, not left burned"
    );

    sqlx::query("ALTER TABLE conversation DROP CONSTRAINT test_poison")
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        ran(&run(&tx, &mut s, inbound("alice", "poison-ref", "k", vec![])).await),
        "the byte-identical retry runs"
    );
}

// ---------- #63: dedupe is consulted only after verification ----------

#[tokio::test]
async fn dedupe_is_checked_after_verification_an_expired_retry_is_refused_not_deduplicated() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-order", "oidc_jwt").await;
    let (private, _jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-order").await;

    let fresh = sign(&private, &claims("alice-sub", now() + 3600));
    let expired = sign(&private, &claims("alice-sub", now() - 3600));

    // The first attempt runs and records the key.
    assert!(ran(&run(
        &tx,
        &mut s,
        inbound("n", "room", "k", fresh.clone())
    )
    .await));

    // The retry with an expired token is refused by verification, NOT answered as a duplicate.
    let refused = run(&tx, &mut s, inbound("n", "room", "k", expired)).await;
    assert_eq!(refused.error.expect("coded").code, "identity_expired");

    // The same key with a fresh token is then recognised as a duplicate (raw key echoed).
    expect_duplicate(&tx, &mut s, inbound("n", "room", "k", fresh)).await;
    assert_eq!(user_messages(&pool, "chan-order", "room").await, 1);
}

#[tokio::test]
async fn dedupe_is_checked_after_verification_a_refused_attempt_never_burns_the_key() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-burn", "oidc_jwt").await;
    let (private, _jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-burn").await;

    let expired = sign(&private, &claims("alice-sub", now() - 3600));
    let refused = run(&tx, &mut s, inbound("n", "room", "k", expired)).await;
    assert_eq!(refused.error.expect("coded").code, "identity_expired");
    assert!(seen_keys(&pool, "chan-burn").await.is_empty());

    let fresh = sign(&private, &claims("alice-sub", now() + 3600));
    assert!(
        ran(&run(&tx, &mut s, inbound("n", "room", "k", fresh)).await),
        "the key was not burned by the refused attempt"
    );
}
