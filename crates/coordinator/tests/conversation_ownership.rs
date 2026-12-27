//! S1.4 (#51): conversation ownership at admission and in `run_accepted`. Helpers are copied from `channel_service.rs`
//! (each test file is its own crate).
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

mod common;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, OidcVerifier, RegistryOutboundSink,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    Register,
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

fn oidc_rsa_keypair() -> (RsaPrivateKey, RsaPublicKey) {
    let mut rng = rand::thread_rng();
    let private = RsaPrivateKey::new(&mut rng, 2048).expect("generate a test RSA key");
    let public = private.to_public_key();
    (private, public)
}

fn oidc_jwk_json(kid: &str, public: &RsaPublicKey) -> serde_json::Value {
    serde_json::json!({
        "kty": "RSA",
        "use": "sig",
        "alg": "RS256",
        "kid": kid,
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    })
}

#[derive(Serialize)]
struct OidcTestClaims {
    iss: String,
    sub: String,
    aud: String,
    exp: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    groups: Vec<String>,
}

fn oidc_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

/// A token that verifies cleanly against `OIDC_ISSUER`/`OIDC_AUDIENCE`,
/// unless overridden by the caller.
fn oidc_good_claims(subject: &str) -> OidcTestClaims {
    OidcTestClaims {
        iss: OIDC_ISSUER.to_string(),
        sub: subject.to_string(),
        aud: OIDC_AUDIENCE.to_string(),
        exp: oidc_now() + 3600,
        email: Some(format!("{subject}@example.com")),
        groups: vec!["engineering".to_string()],
    }
}

fn oidc_sign(private: &RsaPrivateKey, kid: &str, claims: &OidcTestClaims) -> String {
    let pem = private
        .to_pkcs1_pem(LineEnding::LF)
        .expect("encode test RSA private key as PKCS1 PEM");
    let encoding_key =
        EncodingKey::from_rsa_pem(pem.as_bytes()).expect("build an RS256 encoding key");
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(kid.to_string());
    jsonwebtoken::encode(&header, claims, &encoding_key).expect("sign test token")
}

/// Starts a wiremock server serving `keys` as a JWKS, and returns an
/// `OidcVerifier` wired to fetch from it -- standing in for the broker's
/// passthrough route, the same way `tests/oidc.rs`'s own
/// `verifier_with_jwks` does.
async fn oidc_verifier_with_jwks(keys: Vec<serde_json::Value>) -> (MockServer, Arc<OidcVerifier>) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(OIDC_JWKS_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "keys": keys })))
        .mount(&server)
        .await;
    let verifier = Arc::new(OidcVerifier::new(
        OIDC_ISSUER.to_string(),
        OIDC_AUDIENCE.to_string(),
        format!("{}{}", server.uri(), OIDC_JWKS_PATH),
    ));
    (server, verifier)
}

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Inserts a `channel_instance` with the given credential, so `Register`
/// under that instance id succeeds `auth::verify_channel_credential`.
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

/// `insert_channel`, but with the manifest's `verification` set to
/// `oidc_jwt` -- a channel that demands its end-user identity claims be
/// cryptographically verified against an OIDC token.
async fn insert_channel_requiring_oidc_jwt(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'oidc_jwt', '{}'::jsonb)",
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

/// `insert_channel`, but with the manifest's `verification` set to
/// `matrix_event` -- M2d's Matrix scheme (`auth::matrix::MatrixVerifier`,
/// Task 4). This file's `spawn_server` never wires a `MatrixVerifier` in, so
/// every test against a channel created by this helper exercises the
/// coordinator's fail-closed path for "no verifier configured", not the
async fn link_identity_with_grants(
    pool: &PgPool,
    channel_instance_id: &str,
    native_identity: &str,
    tool_names: &[&str],
) -> uuid::Uuid {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .expect("insert user");
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{channel_instance_id}"))
        .bind(native_identity)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert identity");
    for tool_name in tool_names {
        let role_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
            .bind(role_id)
            .bind(format!("test-role-{role_id}"))
            .execute(pool)
            .await
            .expect("insert role");
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role_id)
        .bind(format!("tool:{tool_name}"))
        .execute(pool)
        .await
        .expect("insert role_permission");
        for (subject_kind, subject_id) in [
            ("user", user_id.to_string()),
            ("channel_instance", channel_instance_id.to_string()),
        ] {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(role_id)
            .bind(subject_kind)
            .bind(subject_id)
            .execute(pool)
            .await
            .expect("insert role_binding");
        }
    }
    user_id
}

/// Starts a real coordinator gRPC server on an ephemeral port it binds
/// itself, wired with a real `TurnDeps` (real Postgres, a scripted
/// `FakeLlm`, a canned `FakeJobRunner`) so `Inbound` frames drive a real
/// `run_turn`, not just registration/routing. Returns the
/// `ConnectionRegistry` for white-box assertions and the bound
/// `SocketAddr` for the caller to dial.
///
/// The listener is bound here, once, on `127.0.0.1:0` and served directly
/// via `serve_with_incoming` -- it is never closed and re-bound by a
/// discovered port number, so two suites started at the same instant can
/// never race each other for the same port the way hardcoded literals
/// (or a bind-then-close-then-rebind `free_port()` helper) would. The
/// listener is already accepting connections before this function
/// returns, so callers need no separate "wait for the port" step.
///
/// Takes a boxed LLM and hands back the `TurnDeps` (so a test can read `turn_control`).
async fn spawn_server_with(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    canned_jobs: HashMap<String, kubeclaw_coordinator::JobResult>,
    oidc: Option<Arc<kubeclaw_coordinator::OidcVerifier>>,
) -> (Arc<TurnDeps>, Arc<ConnectionRegistry>, SocketAddr) {
    spawn_server_configured(pool, llm, canned_jobs, oidc, |_| {}).await
}

/// `spawn_server_with`, letting the test adjust the `TurnDeps` before they are shared.
async fn spawn_server_configured(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    canned_jobs: HashMap<String, kubeclaw_coordinator::JobResult>,
    oidc: Option<Arc<kubeclaw_coordinator::OidcVerifier>>,
    configure: impl FnOnce(&mut TurnDeps),
) -> (Arc<TurnDeps>, Arc<ConnectionRegistry>, SocketAddr) {
    spawn_server_service_configured(pool, llm, canned_jobs, oidc, configure, |s| s).await
}

/// `spawn_server_configured`, also letting the test adjust the `ChannelServiceImpl` (e.g. the delete busy-wait).
async fn spawn_server_service_configured(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    canned_jobs: HashMap<String, kubeclaw_coordinator::JobResult>,
    oidc: Option<Arc<kubeclaw_coordinator::OidcVerifier>>,
    configure: impl FnOnce(&mut TurnDeps),
    configure_service: impl FnOnce(ChannelServiceImpl) -> ChannelServiceImpl,
) -> (Arc<TurnDeps>, Arc<ConnectionRegistry>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let mut deps = TurnDeps {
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
        llm,
        jobs: Arc::new(FakeJobRunner::new(canned_jobs)),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: std::time::Duration::from_secs(60),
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
    };
    configure(&mut deps);
    let deps = Arc::new(deps);
    let service = configure_service(ChannelServiceImpl::new(
        registry.clone(),
        deps.clone(),
        sink,
    ));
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
    (deps, registry, addr)
}

/// Generic over `LlmProvider`, not hardcoded to `FakeLlm`: every existing
/// call site passes a `FakeLlm` and keeps compiling unchanged, but Task
/// 10's panic-recovery test below needs a provider that panics instead of
/// answering, which `FakeLlm` cannot do.
async fn spawn_server<L: kubeclaw_coordinator::LlmProvider + 'static>(
    pool: PgPool,
    llm: L,
    canned_jobs: HashMap<String, kubeclaw_coordinator::JobResult>,
    oidc: Option<Arc<kubeclaw_coordinator::OidcVerifier>>,
) -> (Arc<ConnectionRegistry>, SocketAddr) {
    let (_deps, registry, addr) = spawn_server_with(pool, Arc::new(llm), canned_jobs, oidc).await;
    (registry, addr)
}

fn register_msg(instance_id: &str) -> ChannelMsg {
    register_msg_with_streaming(instance_id, false)
}

/// `register_msg` with the negotiated `streaming` flag chosen by the caller.
///
/// Worth knowing when reading these tests: `register_msg` declares
/// `streaming: false`, and has since M1 — so every test here registers a
/// NON-streaming channel. Until the sink learned to honour that
/// (`RegistryOutboundSink::send_chunk`), chunks were routed to all of them
/// regardless, which is exactly the defect architecture §6.1 describes.
fn register_msg_with_streaming(instance_id: &str, streaming: bool) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance_id.to_string(),
            channel_type: format!("{instance_id}-type"),
            version: "0.0.0".to_string(),
            features: Some(Features {
                streaming,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    }
}

fn test_inbound(native_identity: &str, signed_payload: Vec<u8>) -> Inbound {
    Inbound {
        conversation_ref: "conv-1".to_string(),
        native_identity: native_identity.to_string(),
        text: "hi there".to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: "k1".to_string(),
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

/// Sends `inbound` on `tx`, then drains `stream` until the terminal
/// `OutboundEnd` -- the send-then-drain shape every test in this file
/// repeats, shared here because the four tests below repeat it several
/// times each (rejection case plus positive control).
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

/// Opens a fresh registered session on `instance_id` against `addr`, ready
/// to send `Inbound` frames -- factored out because several tests below
/// open more than one session against the same server (fresh connection per
/// sub-case, matching this file's existing style, e.g.
/// `a_credential_that_does_not_match_the_instance_is_rejected_but_the_right_one_is_not`).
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
    expect_registered(&mut stream, instance_id).await;
    (tx, stream)
}

/// Consumes (and checks) the `Registered` frame every good Register is answered with first.
async fn expect_registered(stream: &mut tonic::Streaming<CoordinatorMsg>, instance_id: &str) {
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("Registered must arrive promptly")
        .expect("stream must not error")
        .expect("stream must not end before Registered");
    match first.payload {
        Some(coordinator_msg::Payload::Registered(r)) => assert_eq!(r.instance_id, instance_id),
        other => panic!("expected Registered first, got {other:?}"),
    }
}

/// Row 1: `verification = oidc_jwt`, a valid OIDC token presented. The
/// verified subject is resolved to a principal (provisioned fresh, since
/// nothing has ever linked it) and its `groups` claim is reconciled -- and
/// crucially, `native_identity` on the wire is never consulted: identity

fn scripted(texts: &[&str]) -> FakeLlm {
    FakeLlm::scripted(
        texts
            .iter()
            .map(|t| {
                vec![
                    kubeclaw_coordinator::llm::StreamEvent::TextDelta(t.to_string()),
                    kubeclaw_coordinator::llm::StreamEvent::End {
                        stop_reason: "end_turn".to_string(),
                    },
                ]
            })
            .collect(),
    )
}

fn from_user(token: String, conv: &str, key: &str, text: &str) -> Inbound {
    let mut i = test_inbound("ignored", token.into_bytes());
    i.conversation_ref = conv.into();
    i.idempotency_key = key.into();
    i.text = text.into();
    i
}

async fn message_count(pool: &PgPool, conv: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.conversation_ref = $1")
        .bind(conv).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn second_oidc_principal_is_refused_and_stores_nothing() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-own", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["owner reply", "never"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-own", "cred").await;
    let tok = |sub: &str| oidc_sign(&private, "kid-a", &oidc_good_claims(sub));

    let first = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("alice"), "shared-name", "k1", "mine"),
    )
    .await;
    assert!(
        first.error.is_none(),
        "control: the first user owns the ref and is served"
    );
    let before = message_count(&pool, "shared-name").await;

    let refused = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("bob"), "shared-name", "k2", "let me in"),
    )
    .await;
    let e = refused.error.expect("refused");
    assert_eq!(e.code, "conversation_not_owned");
    assert_eq!(e.message, "this conversation belongs to another user");
    assert!(refused.text.is_empty());
    assert_eq!(
        message_count(&pool, "shared-name").await,
        before,
        "none of the loser's messages are stored"
    );
    // the refusal does not burn the key: no inbound_seen row for k2
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-own'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seen, 1, "only alice's k1 was recorded");
}

#[tokio::test]
async fn a_group_inbound_on_an_owned_ref_is_refused_and_a_group_create_stays_shared() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-grp", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["a", "b", "c"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-grp", "cred").await;
    let tok = |sub: &str| oidc_sign(&private, "kid-a", &oidc_good_claims(sub));
    let group = kubeclaw_proto::channel::ConversationKind::Group as i32;

    let mut room = from_user(tok("alice"), "room", "g1", "hi room");
    room.conversation_kind = group;
    assert!(send_inbound_and_await_end(&tx, &mut stream, room)
        .await
        .error
        .is_none());
    let owner: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT owner_principal FROM conversation WHERE conversation_ref = 'room'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(owner.is_none(), "a GROUP create is shared");
    let mut bob = from_user(tok("bob"), "room", "g2", "me too");
    bob.conversation_kind = group;
    assert!(
        send_inbound_and_await_end(&tx, &mut stream, bob)
            .await
            .error
            .is_none(),
        "a second speaker in a shared room is fine"
    );

    // an owned 1:1 ref refuses a GROUP Inbound from another principal
    assert!(send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("alice"), "dm", "d1", "dm")
    )
    .await
    .error
    .is_none());
    let mut sneaky = from_user(tok("bob"), "dm", "d2", "as group");
    sneaky.conversation_kind = group;
    let e = send_inbound_and_await_end(&tx, &mut stream, sneaky)
        .await
        .error
        .expect("refused");
    assert_eq!(e.code, "conversation_not_owned");
}

#[tokio::test]
async fn non_owner_secret_is_refused_before_interception() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-sec", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["ok", "ok2"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-sec", "cred").await;
    let tok = |sub: &str| oidc_sign(&private, "kid-a", &oidc_good_claims(sub));
    assert!(send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("alice"), "dm", "a1", "hello")
    )
    .await
    .error
    .is_none());
    let mut sec = from_user(
        tok("bob"),
        "dm",
        "shared-key",
        "/secret set GITHUB_TOKEN=ghp_xxx",
    );
    sec.native_message_id = "native-1".into();
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(sec)),
    })
    .await
    .unwrap();
    let (mut start_flag, mut end) = (None, None);
    while end.is_none() {
        let m = tokio::time::timeout(Duration::from_secs(10), stream.message())
            .await
            .expect("no OutboundEnd within 10 s")
            .expect("stream error")
            .expect("stream ended");
        match m.payload {
            Some(coordinator_msg::Payload::OutboundStart(s)) => {
                start_flag = Some(s.inbound_consumed_secret)
            }
            Some(coordinator_msg::Payload::OutboundEnd(e)) => end = Some(e),
            _ => {}
        }
    }
    let end = end.unwrap();
    assert_eq!(start_flag, Some(false), "a refused-before-interception Start is not flagged");
    assert!(!end.inbound_consumed_secret, "nor is its End");
    let e = end.error.expect("refused");
    assert_eq!(e.code, "conversation_not_owned");
    let metas: i64 = sqlx::query_scalar("SELECT count(*) FROM secret_meta")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(metas, 0, "no secret was stored");
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id='chan-sec'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        seen, 1,
        "bob's refused message recorded nothing; only alice's a1 is seen"
    );
    // No Redact frame followed the refusal (the End was the last thing sent); and the owner's message with
    // a key the loser also used still proceeds.
    let ok = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("alice"), "dm", "shared-key", "again"),
    )
    .await;
    assert!(
        ok.error.is_none(),
        "the owner's message with the loser's key is not treated as a duplicate: {:?}",
        ok.error
    );
}

#[tokio::test]
async fn a_stranger_cancel_on_an_owned_ref_is_nothing_to_cancel_and_creates_nothing() {
    // oidc CANCEL is cancel_not_supported until S3, so the CANCEL path is exercised on a `none` channel: a CANCEL
    // never reaches claim_or_load, gets nothing_to_cancel, and creates no conversation row (D11).
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-c", "cred").await;
    let _alice = link_identity_with_grants(&pool, "chan-c", "alice-n", &[]).await;
    let (_r, addr) = spawn_server(pool.clone(), scripted(&["x"]), HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-c", "cred").await;
    let mut cancel = test_inbound("stranger", Vec::new());
    cancel.conversation_ref = "never-existed".into();
    cancel.control = kubeclaw_proto::channel::Control::Cancel as i32;
    cancel.idempotency_key = "c1".into();
    let end = send_inbound_and_await_end(&tx, &mut stream, cancel).await;
    assert_eq!(
        end.error.as_ref().map(|e| e.code.as_str()),
        Some("nothing_to_cancel")
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a CANCEL never creates a conversation (D11)");
}

// ---- originated turns (spec D44): never create a conversation ----

/// Gives the conversation an owner the way `claim_or_load` would have (the shared fixtures create NULL-owner rows).
async fn own(pool: &PgPool, conv: uuid::Uuid, principal: uuid::Uuid) {
    sqlx::query("UPDATE conversation SET owner_principal = $1 WHERE id = $2")
        .bind(principal)
        .bind(conv)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_schedule_firing_after_its_owned_conversation_was_erased_does_not_recreate_it() {
    use kubeclaw_coordinator::schedule::{fire_due_schedules_and_wait, FireOutcome};
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (principal, channel, _first) = common::due_schedule_fixture(&pool).await;
    let conv: uuid::Uuid = sqlx::query_scalar(
        "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(&channel)
    .bind(common::WATCH_CONV)
    .fetch_one(&pool)
    .await
    .unwrap();
    own(&pool, conv, principal.0).await;
    kubeclaw_store::conversation::erase_by_id(&pool, conv, principal)
        .await
        .unwrap()
        .expect("erased");
    // A due schedule that raced the erase (the erase cancelled the original; this one was created just after).
    let id = kubeclaw_store::schedule::create_schedule(
        &pool,
        principal,
        &channel,
        common::WATCH_CONV,
        "late fire",
        kubeclaw_store::schedule::Trigger::OneShot(chrono::Utc::now()),
    )
    .await
    .unwrap();
    let resource = common::schedule_resource(id);
    common::grant_role(&pool, "user", &principal.0.to_string(), "invoke", &resource).await;
    common::grant_role(&pool, "channel_instance", &channel, "invoke", &resource).await;

    let deps = Arc::new(common::test_deps(pool.clone()));
    let results =
        fire_due_schedules_and_wait(&deps, chrono::Utc::now() + chrono::Duration::seconds(1))
            .await
            .unwrap();
    let outcome = results
        .iter()
        .find(|(i, _)| *i == id)
        .map(|(_, o)| o.clone())
        .expect("the schedule was considered");
    assert_eq!(
        outcome,
        FireOutcome::Denied("conversation was deleted or garbage-collected".into())
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
        .bind(&channel).bind(common::WATCH_CONV).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0, "never a NULL-owner re-creation");
}

#[tokio::test]
async fn a_task_delivery_for_an_erased_conversation_creates_no_conversation() {
    use kubeclaw_coordinator::task::delivery::DeliveryOutcome;
    use kubeclaw_coordinator::task::task_tick_and_wait;
    use kubeclaw_store::task::DeliveryStatus;
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let t = common::task_world(&pool, serde_json::json!({"tasks": true}), true).await;
    own(&pool, t.conv.0, t.principal.0).await;
    let row = common::completed_task(
        &pool,
        t.principal,
        "c1",
        "late",
        serde_json::json!([{"type":"text","text":"r"}]),
        false,
    )
    .await;
    // erase cascades task.conversation_id to NULL (the scrub keeps the row, delivery still pending)
    kubeclaw_store::conversation::erase_by_id(&pool, t.conv.0, t.principal)
        .await
        .unwrap()
        .expect("erased");
    let llm = Arc::new(FakeLlm::scripted(vec![]));
    let sink = Arc::new(common::RecordingSink::default());
    let deps = Arc::new(common::rich_deps(
        pool.clone(),
        llm.clone(),
        Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        sink.clone(),
    ));
    let out = tokio::time::timeout(Duration::from_secs(30), task_tick_and_wait(&deps))
        .await
        .expect("no hang");
    assert_eq!(
        out,
        vec![(row.id, DeliveryOutcome::Undeliverable("conversation_gone"))]
    );
    let r = kubeclaw_store::task::get_task(&pool, row.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.delivery, DeliveryStatus::Undeliverable);
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'c1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 0, "the delivery did not produce a conversation");
    assert!(llm.requests().is_empty() && sink.starts().is_empty());
}

/// No-oracle rule (D11): the owner check is skipped for CANCEL. A different linked principal cancelling an OWNED
/// conversation with a turn running gets `nothing_to_cancel` (never `conversation_not_owned`), the owner's turn is
/// untouched, and a CANCEL on an unknown ref creates no conversation row.
#[tokio::test]
async fn a_non_owner_cancel_on_an_owned_ref_with_a_running_turn_is_nothing_to_cancel() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-nc", "cred").await;
    let alice = link_identity_with_grants(&pool, "chan-nc", "alice-n", &[]).await;
    let _bob = link_identity_with_grants(&pool, "chan-nc", "bob-n", &[]).await;
    match kubeclaw_store::conversation::claim_or_load(&pool, "chan-nc", "owned", alice, true)
        .await
        .unwrap()
    {
        kubeclaw_store::conversation::Claimed::Owned(_) => {}
        other => panic!("{other:?}"),
    }
    let (llm, mut started, _release) = common::gated();
    let (deps, _r, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-nc", "cred").await;

    let mut m1 = test_inbound("alice-n", Vec::new());
    m1.conversation_ref = "owned".into();
    m1.idempotency_key = "m1".into();
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(m1)),
    })
    .await
    .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(60), started.recv())
        .await
        .expect("alice's turn never started");
    assert_eq!(first, Some(1), "alice's turn is running");

    let cancel = |native: &str, conv: &str, key: &str| {
        let mut c = test_inbound(native, Vec::new());
        c.conversation_ref = conv.into();
        c.control = kubeclaw_proto::channel::Control::Cancel as i32;
        c.idempotency_key = key.into();
        c
    };
    let end = send_inbound_and_await_end(&tx, &mut stream, cancel("bob-n", "owned", "c1")).await;
    assert_eq!(
        end.error.as_ref().map(|e| e.code.as_str()),
        Some("nothing_to_cancel")
    );
    let snap = deps.turn_control.snapshot();
    assert!(
        snap.len() == 1 && snap.iter().all(|t| !t.cancelling),
        "alice's turn is untouched"
    );

    let end = send_inbound_and_await_end(&tx, &mut stream, cancel("bob-n", "unknown", "c2")).await;
    assert_eq!(
        end.error.as_ref().map(|e| e.code.as_str()),
        Some("nothing_to_cancel")
    );
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'unknown'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 0, "a CANCEL never creates a conversation");
}

#[tokio::test]
async fn non_oidc_principal_on_oidc_owned_ref_after_scheme_change_is_refused() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-sc", "cred").await;
    link_identity_with_grants(&pool, "chan-sc", "bob-n", &[]).await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["a", "never"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-sc", "cred").await;
    let tok = oidc_sign(&private, "kid-a", &oidc_good_claims("alice"));
    let first =
        send_inbound_and_await_end(&tx, &mut stream, from_user(tok, "dm", "k1", "mine")).await;
    assert!(
        first.error.is_none(),
        "control: alice's oidc turn owns the ref"
    );
    let before = message_count(&pool, "dm").await;

    // The operator changes the instance's scheme; bob now resolves through the non-oidc (none) path.
    sqlx::query("UPDATE channel_manifest SET verification = 'none' WHERE type = 'chan-sc-type'")
        .execute(&pool)
        .await
        .unwrap();
    let mut bob = test_inbound("bob-n", Vec::new());
    bob.conversation_ref = "dm".into();
    bob.idempotency_key = "k2".into();
    let e = send_inbound_and_await_end(&tx, &mut stream, bob)
        .await
        .error
        .expect("refused");
    assert_eq!(e.code, "conversation_not_owned");
    assert_eq!(
        message_count(&pool, "dm").await,
        before,
        "nothing of bob's is stored"
    );
}

#[tokio::test]
async fn concurrent_two_principals_one_new_ref_one_owner_loser_not_stored() {
    use kubeclaw_coordinator::turn::control::{Admission, Owner, SlotKey};
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-race", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (deps, _r, addr) = spawn_server_with(
        pool.clone(),
        Arc::new(scripted(&["never"])),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-race", "cred").await;
    let tok = |sub: &str| oidc_sign(&private, "kid-a", &oidc_good_claims(sub));

    // Hold the conversation's slot so bob's message passes the admission fast path (no owner yet) and queues.
    let held = deps
        .turn_control
        .try_start(
            SlotKey::new("chan-race", "new-ref"),
            Admission {
                turn_id: "held".into(),
                owner: Owner::new(kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()), ""),
                idempotency_key: None,
            },
        )
        .expect("the slot starts idle");
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(from_user(
            tok("bob"),
            "new-ref",
            "kb",
            "bob first",
        ))),
    })
    .await
    .unwrap();
    // bob's Start (queued) proves he was admitted.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = stream.message().await.unwrap().unwrap();
            if matches!(m.payload, Some(coordinator_msg::Payload::OutboundStart(_))) {
                break;
            }
        }
    })
    .await
    .expect("bob's queued Start");
    // alice wins the claim in the store before bob's run_accepted.
    let alice: uuid::Uuid = {
        // provision alice's principal the way an oidc turn would: a user row linked to her subject
        let id = uuid::Uuid::new_v4();
        sqlx::query(
            r#"INSERT INTO "user" (id, username, status) VALUES ($1, 'alice-r', 'active')"#,
        )
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
        id
    };
    match kubeclaw_store::conversation::claim_or_load(&pool, "chan-race", "new-ref", alice, true)
        .await
        .unwrap()
    {
        kubeclaw_store::conversation::Claimed::Owned(_) => {}
        other => panic!("{other:?}"),
    }
    drop(held);
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = stream.message().await.unwrap().unwrap();
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                return e;
            }
        }
    })
    .await
    .expect("bob's End");
    assert_eq!(end.error.expect("refused").code, "conversation_not_owned");
    assert_eq!(
        message_count(&pool, "new-ref").await,
        0,
        "the loser's message is not stored"
    );
    let seen: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM inbound_seen WHERE channel_instance_id = 'chan-race'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(seen, 0, "the loser's idempotency key was released");
    // A retry with the same key is refused afresh, not swallowed as a duplicate.
    let again = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("bob"), "new-ref", "kb", "bob again"),
    )
    .await;
    assert_eq!(again.error.expect("refused").code, "conversation_not_owned");
}

#[tokio::test]
async fn legacy_null_owner_conversation_not_claimed_by_oidc_turn() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-leg", "cred").await;
    sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref) VALUES ('chan-leg', 'old')")
        .execute(&pool)
        .await
        .unwrap();
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["a", "b"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-leg", "cred").await;
    let tok = |sub: &str| oidc_sign(&private, "kid-a", &oidc_good_claims(sub));
    assert!(send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok("alice"), "old", "k1", "hi")
    )
    .await
    .error
    .is_none());
    assert!(
        send_inbound_and_await_end(&tx, &mut stream, from_user(tok("bob"), "old", "k2", "hi"))
            .await
            .error
            .is_none()
    );
    let owner: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT owner_principal FROM conversation WHERE conversation_ref = 'old'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(owner.is_none(), "a legacy conversation stays shared");
}

/// Review I1: a turn that passed verify while the user was active but reaches `claim_or_load` after the
/// disable (the erase race) must not leave an owned row behind.
#[tokio::test]
async fn a_claim_after_the_owner_is_disabled_creates_no_conversation() {
    let (pool, _c) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-late", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let (_r, addr) = spawn_server(
        pool.clone(),
        scripted(&["first", "never"]),
        HashMap::new(),
        Some(verifier),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-late", "cred").await;
    let tok = oidc_sign(&private, "kid-a", &oidc_good_claims("alice"));
    let first = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok.clone(), "first-ref", "k1", "hi"),
    )
    .await;
    assert!(first.error.is_none());
    let alice: uuid::Uuid = sqlx::query_scalar(
        "SELECT owner_principal FROM conversation WHERE conversation_ref = 'first-ref'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice)
        .execute(&pool)
        .await
        .unwrap();
    // The late claim (what run_accepted does after the disable committed).
    let claimed = kubeclaw_store::conversation::claim_or_load(&pool, "chan-late", "late-ref", alice, true)
        .await
        .unwrap();
    assert_eq!(claimed, kubeclaw_store::conversation::Claimed::PrincipalInactive);
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'late-ref'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);
    // And through the channel: refused, nothing created.
    let refused = send_inbound_and_await_end(
        &tx,
        &mut stream,
        from_user(tok, "late-ref", "k2", "again"),
    )
    .await;
    assert!(refused.error.is_some());
    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE conversation_ref = 'late-ref'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(rows, 0);
}
