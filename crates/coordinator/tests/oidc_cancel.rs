//! S3.3 (#60): CANCEL on an `oidc_jwt` channel runs the full verifier and is owner-scoped. Helpers are copied from
//! `conversation_ownership.rs`, `matrix_verify.rs` and `signed_webhook.rs` (each test file is its own crate).
#![allow(dead_code)]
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
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, OidcVerifier, RegistryOutboundSink};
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

fn verification_config_json() -> serde_json::Value {
    serde_json::json!({
        "signature_header": "x-signature",
        "signature_prefix": "v0=",
        "timestamp_header": "x-timestamp",
        "basestring_template": "v0:{timestamp}:{body}",
        "max_skew_secs": 300,
        "identity": {
            "subject_pointer": "/event/user",
            "namespace_pointer": "/team_id"
        },
        "text_pointer": "/event/text",
        "conversation_pointer": "/event/channel",
        "thread_pointer": "/event/thread_ts",
        "guards": {
            "require_absent": ["/event/bot_id"]
        }
    })
}
async fn insert_channel_requiring_signed_webhook(
    pool: &PgPool,
    id: &str,
    credential: &str,
    namespace: &str,
) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, $3)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification_config_json())
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref, verification_credential, verification_namespace) \
         VALUES ($1, $2, '{}'::jsonb, $3, $4, $5)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential("cred"))
    .bind(credential)
    .bind(namespace)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// A real AnthropicProvider against the in-process fake LLM, whose `DELAY_MS:<n>` prefix holds a reply open (see
/// `turn_control.rs::cancelling_a_turn_held_open_by_fake_llm_delay_ms_ends_it`).
async fn slow_llm() -> Arc<dyn kubeclaw_coordinator::LlmProvider> {
    slow_llm_at().await.0
}

/// `slow_llm`, also returning the fake's base URL (for `/debug/calls`).
async fn slow_llm_at() -> (Arc<dyn kubeclaw_coordinator::LlmProvider>, String) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, fake_llm::app()).await.unwrap() });
    let provider = Arc::new(
        kubeclaw_coordinator::llm::AnthropicProvider::new(url.clone())
            .with_keyring(kubeclaw_broker::KeyRing::generate("k1")),
    );
    (provider, url)
}

fn msg(token: String, conv: &str, key: &str, text: &str) -> Inbound {
    let mut i = test_inbound("ignored", token.into_bytes());
    i.conversation_ref = conv.into();
    i.idempotency_key = key.into();
    i.text = text.into();
    i
}

fn cancel_from(token: String, conv: &str, key: &str) -> Inbound {
    let mut i = msg(token, conv, key, "");
    i.control = kubeclaw_proto::channel::Control::Cancel as i32;
    i
}

async fn send(tx: &mpsc::Sender<ChannelMsg>, i: Inbound) {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(i)),
    })
    .await
    .unwrap();
}

/// Reads frames until `n` OutboundEnds arrived; returns them keyed by the idempotency key of their Start (a CANCEL's End is
/// on its own turn id, correlated by the key its Start echoes).
async fn recv_ends(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    n: usize,
) -> HashMap<String, OutboundEnd> {
    recv_ends_with(stream, &mut HashMap::new(), n).await
}

/// `recv_ends`, with the turn-id -> key map kept across calls (a Start may arrive in an earlier call than its End).
async fn recv_ends_with(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    key_of: &mut HashMap<String, String>,
    n: usize,
) -> HashMap<String, OutboundEnd> {
    let mut ends: HashMap<String, OutboundEnd> = HashMap::new();
    tokio::time::timeout(Duration::from_secs(20), async {
        while ends.len() < n {
            let m = stream.message().await.unwrap().expect("stream open");
            match m.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => {
                    key_of.insert(s.turn_id, s.idempotency_key);
                }
                Some(coordinator_msg::Payload::OutboundEnd(e)) => {
                    let k = key_of
                        .get(&e.turn_id)
                        .cloned()
                        .unwrap_or_else(|| e.turn_id.clone());
                    ends.insert(k, e);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("expected Ends did not arrive");
    ends
}

struct World {
    llm_url: String,
    pool: PgPool,
    private: RsaPrivateKey,
    deps: Arc<TurnDeps>,
    tx: mpsc::Sender<ChannelMsg>,
    stream: tonic::Streaming<CoordinatorMsg>,
    key_of: HashMap<String, String>,
    _guard: kubeclaw_test_support::Guard,
}

async fn oidc_world(chan: &str) -> World {
    let (pool, guard) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, chan, "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    std::mem::forget(jwks); // keep the JWKS mock alive for the test's lifetime
    let (llm, llm_url) = slow_llm_at().await;
    let (deps, _r, addr) =
        spawn_server_with(pool.clone(), llm, HashMap::new(), Some(verifier)).await;
    let (tx, stream) = connect_and_register(addr, chan, "cred").await;
    World {
        llm_url,
        pool,
        private,
        deps,
        tx,
        stream,
        key_of: HashMap::new(),
        _guard: guard,
    }
}

impl World {
    async fn ends(&mut self, n: usize) -> HashMap<String, OutboundEnd> {
        recv_ends_with(&mut self.stream, &mut self.key_of, n).await
    }
}

fn tok(private: &RsaPrivateKey, sub: &str) -> String {
    oidc_sign(private, "kid-a", &oidc_good_claims(sub))
}

/// Polls the turn registry (no fixed sleeps) until a turn is Running; returns its id.
async fn wait_running(deps: &TurnDeps) -> String {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Some(t) = deps.turn_control.snapshot().into_iter().find(|t| {
                matches!(
                    t.state,
                    kubeclaw_coordinator::turn::control::TurnState::Running
                )
            }) {
                return t.turn_id;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no turn became Running")
}

/// The single running turn is still live and has not been told to cancel.
fn assert_still_running(deps: &TurnDeps, turn_id: &str) {
    let t = deps
        .turn_control
        .snapshot()
        .into_iter()
        .find(|t| t.turn_id == turn_id)
        .expect("the turn is gone");
    assert!(!t.cancelling, "the turn was cancelled");
}

fn code(e: &OutboundEnd) -> Option<&str> {
    e.error.as_ref().map(|e| e.code.as_str())
}

/// Cancels the running turn with alice's valid token and checks it ends `turn_cancelled` (proof it was alive).
async fn finish_by_owner_cancel(w: &mut World, held_key: &str, key: &str) {
    send(&w.tx, cancel_from(tok(&w.private, "alice"), "dm", key)).await;
    let ends = w.ends(2).await;
    assert_eq!(ends[key].text, "cancelled");
    assert_eq!(code(&ends[held_key]), Some("turn_cancelled"));
}

#[tokio::test]
async fn the_owner_of_a_running_turn_cancels_it_with_a_verified_token() {
    let mut w = oidc_world("chan-oc1").await;
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    let turn = wait_running(&w.deps).await;
    finish_by_owner_cancel(&mut w, "slow-1", "c1").await;
    tokio::time::timeout(
        Duration::from_secs(20),
        w.deps
            .turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-oc1", "dm",
            )),
    )
    .await
    .expect("the cancelled turn never left the registry");
    assert!(
        w.deps
            .turn_control
            .snapshot()
            .iter()
            .all(|t| t.turn_id != turn),
        "the cancelled turn is gone from the registry"
    );
}

#[tokio::test]
async fn another_principal_gets_nothing_to_cancel_and_the_turn_is_unaffected() {
    let mut w = oidc_world("chan-oc2").await;
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    let turn = wait_running(&w.deps).await;
    send(&w.tx, cancel_from(tok(&w.private, "bob"), "dm", "c-bob")).await;
    let first = w.ends(1).await;
    assert_eq!(
        code(&first["c-bob"]),
        Some("nothing_to_cancel"),
        "never conversation_not_owned: that would be an oracle"
    );
    assert_still_running(&w.deps, &turn);
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation WHERE owner_principal IS NOT NULL")
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!(n, 1, "bob's cancel created nothing");
    finish_by_owner_cancel(&mut w, "slow-1", "c-alice").await;
}

#[tokio::test]
async fn a_replayed_cancel_key_is_nothing_to_cancel_and_spares_the_next_turn() {
    let mut w = oidc_world("chan-oc3").await;
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    wait_running(&w.deps).await;
    finish_by_owner_cancel(&mut w, "slow-1", "same-key").await;
    // the cancelled turn must have left the registry, or wait_running below could return it instead of slow-2
    tokio::time::timeout(
        Duration::from_secs(20),
        w.deps
            .turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-oc3", "dm",
            )),
    )
    .await
    .expect("the cancelled turn never left the registry");
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-2",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    let turn = wait_running(&w.deps).await;
    send(
        &w.tx,
        cancel_from(tok(&w.private, "alice"), "dm", "same-key"),
    )
    .await; // the SAME key, replayed
    let replay = w.ends(1).await;
    let end = replay.values().next().unwrap();
    assert_eq!(code(end), Some("nothing_to_cancel"));
    assert_still_running(&w.deps, &turn);
    finish_by_owner_cancel(&mut w, "slow-2", "fresh-key").await;
}

#[tokio::test]
async fn an_oidc_cancel_with_a_bad_token_is_refused_and_the_turn_keeps_running() {
    let mut w = oidc_world("chan-oc4").await;
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    let turn = wait_running(&w.deps).await;
    let mut expired = oidc_good_claims("alice");
    expired.exp = oidc_now() - 3600;
    // tampered: one character flipped in the middle of the real signature segment (fails signature verification)
    let good = tok(&w.private, "alice");
    let (body, sig) = good.rsplit_once('.').unwrap();
    let mid = sig.len() / 2;
    let flipped = if sig.as_bytes()[mid] == b'A' {
        "B"
    } else {
        "A"
    };
    let tampered = format!("{body}.{}{}{}", &sig[..mid], flipped, &sig[mid + 1..]);
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            oidc_sign(&w.private, "kid-a", &expired).into_bytes(),
            "identity_expired",
        ),
        (tampered.into_bytes(), "identity_invalid"),
        (b"not-a-jwt".to_vec(), "identity_invalid"),
        (Vec::new(), "identity_invalid"),
    ];
    for (i, (payload, want)) in cases.into_iter().enumerate() {
        let key = format!("bad-{i}");
        let mut c = cancel_from(String::new(), "dm", &key);
        c.signed_payload = payload;
        send(&w.tx, c).await;
        let ends = w.ends(1).await;
        assert_eq!(code(&ends[&key]), Some(want), "case {i}");
        assert_still_running(&w.deps, &turn);
    }
    finish_by_owner_cancel(&mut w, "slow-1", "c-ok").await;
}

#[tokio::test]
async fn a_cancel_from_a_never_seen_subject_provisions_the_zero_grant_user_and_is_nothing_to_cancel(
) {
    let mut w = oidc_world("chan-oc6").await;
    send(&w.tx, cancel_from(tok(&w.private, "newcomer"), "dm", "c1")).await;
    let ends = w.ends(1).await;
    assert_eq!(code(&ends["c1"]), Some("nothing_to_cancel"));
    let n: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM "user" u JOIN identity i ON i.user_id = u.id WHERE i.subject = 'newcomer' AND u.status = 'active'"#,
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 1, "the same user a message would provision");
    let grants: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM role_binding rb JOIN identity i ON rb.subject_kind = 'user' AND rb.subject_id = i.user_id::text WHERE i.subject = 'newcomer'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(grants, 0, "zero grants");
}

#[tokio::test]
async fn a_cancel_from_a_disabled_account_is_refused_and_the_turn_keeps_running() {
    let mut w = oidc_world("chan-oc4b").await;
    send(
        &w.tx,
        msg(
            tok(&w.private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    let turn = wait_running(&w.deps).await;
    wait_model_call(&w.llm_url).await; // the turn is past its own permission check
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = (SELECT user_id FROM identity WHERE subject = 'alice')"#)
        .execute(&w.pool)
        .await
        .unwrap();
    send(
        &w.tx,
        cancel_from(tok(&w.private, "alice"), "dm", "c-disabled"),
    )
    .await;
    let ends = w.ends(1).await;
    assert_eq!(
        code(
            &ends
                .get("c-disabled")
                .unwrap_or_else(|| panic!("ends: {ends:?}"))
        ),
        Some("identity_invalid")
    );
    assert_still_running(&w.deps, &turn);
}

#[tokio::test]
async fn a_cancel_on_an_unknown_ref_creates_no_conversation() {
    let mut w = oidc_world("chan-oc5").await;
    send(
        &w.tx,
        cancel_from(tok(&w.private, "alice"), "never-existed", "c1"),
    )
    .await;
    let ends = w.ends(1).await;
    assert_eq!(code(&ends["c1"]), Some("nothing_to_cancel"));
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM conversation WHERE conversation_ref = 'never-existed'",
    )
    .fetch_one(&w.pool)
    .await
    .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn matrix_event_and_signed_webhook_cancel_are_refused_before_any_verifier_call() {
    // No verifier is configured on either server, so a verifier call would surface as identity_unavailable;
    // cancel_not_supported proves the refusal precedes it.
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_matrix_event(&pool, "chan-mx", "cred").await;
    insert_channel_requiring_signed_webhook(&pool, "chan-sw", "entry", "ns").await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), slow_llm().await, HashMap::new(), None).await;
    for chan in ["chan-mx", "chan-sw"] {
        let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
        let mut c = test_inbound("x", Vec::new());
        c.control = kubeclaw_proto::channel::Control::Cancel as i32;
        c.idempotency_key = format!("c-{chan}");
        send(&tx, c).await;
        let ends = recv_ends(&mut stream, 1).await;
        assert_eq!(
            code(&ends[&format!("c-{chan}")]),
            Some("cancel_not_supported"),
            "{chan}"
        );
    }
}

#[tokio::test]
async fn an_owner_cancel_removes_a_queued_message_which_never_reaches_the_model() {
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-oc7", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    std::mem::forget(jwks);
    let (llm, llm_url) = slow_llm_at().await;
    let (deps, _r, addr) =
        spawn_server_with(pool.clone(), llm, HashMap::new(), Some(verifier)).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-oc7", "cred").await;
    let mut key_of = HashMap::new();

    send(
        &tx,
        msg(
            tok(&private, "alice"),
            "dm",
            "slow-1",
            "DELAY_MS:600000 hold",
        ),
    )
    .await;
    wait_running(&deps).await;
    // the running turn's request must have reached the fake (and be sitting in its delay) before anything else happens
    tokio::time::timeout(Duration::from_secs(20), async {
        while llm_calls(&llm_url).await < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the running turn never reached the model");
    send(
        &tx,
        msg(
            tok(&private, "alice"),
            "dm",
            "queued-1",
            "DELAY_MS:600000 never sent",
        ),
    )
    .await;
    // bounded wait until the second message is Queued behind the running one
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let queued = deps
                .turn_control
                .snapshot()
                .into_iter()
                .filter(|t| {
                    matches!(
                        t.state,
                        kubeclaw_coordinator::turn::control::TurnState::Queued
                    )
                })
                .count();
            if queued == 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the second message never queued");

    send(&tx, cancel_from(tok(&private, "alice"), "dm", "c1")).await;
    let ends = recv_ends_with(&mut stream, &mut key_of, 3).await;
    assert_eq!(ends["c1"].text, "cancelled");
    assert_eq!(code(&ends["slow-1"]), Some("turn_cancelled"));
    assert!(
        ends["queued-1"].error.is_some(),
        "the queued message ended with a refusal: {:?}",
        ends["queued-1"]
    );

    tokio::time::timeout(
        Duration::from_secs(20),
        deps.turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-oc7", "dm",
            )),
    )
    .await
    .expect("the slot never went idle");
    assert!(
        deps.turn_control.snapshot().is_empty(),
        "nothing queued or running remains"
    );

    assert_eq!(
        llm_calls(&llm_url).await,
        1,
        "only the running turn reached the model; the queued one never did"
    );
}

async fn llm_calls(url: &str) -> u64 {
    let v: serde_json::Value = reqwest::get(format!("{url}/debug/calls"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["count"].as_u64().unwrap()
}

/// Bounded wait until the fake LLM has received a request.
async fn wait_model_call(url: &str) {
    tokio::time::timeout(Duration::from_secs(20), async {
        while llm_calls(url).await < 1 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the running turn never reached the model");
}
