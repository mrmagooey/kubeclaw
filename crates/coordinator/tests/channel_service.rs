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
    ChannelServiceImpl, CANCEL_ACK_TEXT, CANCEL_NOT_SUPPORTED_CODE,
    CONVERSATION_BUSY_CODE, CONVERSATION_BUSY_MESSAGE, DUPLICATE_DELIVERY_CODE,
    IDENTITY_UNAVAILABLE_CODE, NOTHING_TO_CANCEL_CODE, NOTHING_TO_CANCEL_MESSAGE,
    UNSUPPORTED_CONTROL_CODE, UNSUPPORTED_CONTROL_MESSAGE,
};
use kubeclaw_coordinator::turn::control::{Canceller, TurnCancel, TurnState};
use kubeclaw_coordinator::turn::{TurnDeps, TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE};
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, OidcVerifier, RegistryOutboundSink, RouteOutcome,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, Control, CoordinatorMsg, Features, Inbound,
    OutboundEnd, OutboundOrigin, OutboundStart, Register, SignedRequest,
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

// ---------- OIDC test-token helpers (Task 6) ----------
//
// Deliberately duplicated from `tests/oidc.rs` rather than shared: this
// crate's `tests/*.rs` files are each their own binary with no shared
// `tests/common` module today, and the ~40 lines below are the whole
// surface these tests need from it.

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
/// real event check itself (see `tests/matrix_verify.rs` for that).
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

/// Links a channel-native identity to a fresh, fully-granted principal:
/// `resolve_principal` will find it, and every tool named in `tool_names`
/// is both granted to the user and ceilinged in by the channel instance
/// (mirroring `crates/store/src/lib.rs::resolve_principal`'s and
/// `kubeclaw-policy`'s `SqlPolicyEngine` grant/ceiling intersection).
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
    let service = configure_service(ChannelServiceImpl::new(registry.clone(), deps.clone(), sink));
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

/// Provisions a channel-level `llm_turn` quota bucket, generously funded,
/// for `channel_instance_id`. Needed for any test that drives a real turn
/// for the ANONYMOUS principal: `check_and_consume` (M2b Task 6) fails
/// closed for anonymous specifically when neither its own principal bucket
/// nor the channel's bucket exists, precisely because nothing provisions
/// one for the single shared identity representing every unauthenticated
/// stranger. A named, linked principal never needs this -- it stays
/// unrestricted with no bucket at all, per `quota.rs`'s documented default.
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

#[tokio::test]
async fn session_without_credential_metadata_is_rejected() {
    let (pool, _container) = test_pool().await;
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect to coordinator");
    let (_tx, rx) = mpsc::channel(1);
    // Deliberately no `x-kubeclaw-channel-credential` metadata on this
    // request. A real adapter always sets it (architecture spec
    // §6.1/§4.5); this models a connection that skipped it, by bug or by
    // an attacker probing the endpoint directly.
    let result = client.session(ReceiverStream::new(rx)).await;

    let status = result.expect_err("a Session call with no credential metadata must be rejected");
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
}

#[tokio::test]
async fn a_credential_that_does_not_match_the_instance_is_rejected_but_the_right_one_is_not() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-cred", "the-real-credential").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    // Negative: wrong credential for an instance that DOES exist.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-cred")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut().insert(
            CRED_HEADER,
            MetadataValue::try_from("wrong-credential").unwrap(),
        );
        // The RPC itself still returns Ok (the stream is opened before the
        // first frame is even read) -- rejection shows up as the
        // connection never being attached to the registry at all.
        let _resp = client.session(req).await.unwrap();
        drop(tx);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        registry.route_end(
            "chan-cred",
            OutboundEnd {
                turn_id: "t".to_string(),
                text: "x".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::UnknownInstance,
        "a wrong credential must never result in the instance being attached"
    );

    // Positive control: the SAME instance, presenting the credential it was
    // actually seeded with, does attach -- proving the negative result
    // above is really about credential mismatch, not e.g. registry.rs
    // rejecting "chan-cred" for some unrelated reason.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-cred")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut().insert(
            CRED_HEADER,
            MetadataValue::try_from("the-real-credential").unwrap(),
        );
        let _resp = client.session(req).await.unwrap();
        wait_for_sessions(&registry, "chan-cred", 1).await;
        assert_eq!(
            registry.route_end(
                "chan-cred",
                OutboundEnd {
                    turn_id: "t2".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                    ..Default::default()
                },
            ),
            RouteOutcome::Delivered,
            "the correct credential must attach the instance"
        );
        drop(tx);
    }
}

/// A rejected credential must close the stream with an `Err` status, not a
/// clean end. `handle_connection_body` used to just `return` on a mismatch,
/// which dropped `tx` and closed the response stream the same way a normal
/// disconnect does. Every reconnect loop in this codebase (channel-web,
/// channel-http) treats a clean close as "reconnect now", resetting its
/// backoff to its floor -- so a standing credential mismatch turned into a
/// permanent tight loop against the coordinator instead of the caller
/// backing off, and (M2c) meant a session rejected mid-rollout looked
/// indistinguishable, on the wire, from one that just hung up.
#[tokio::test]
async fn a_rejected_credential_closes_the_stream_with_an_error_not_a_clean_end() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-cred-err", "the-real-credential").await;
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(register_msg("chan-cred-err")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(
        CRED_HEADER,
        MetadataValue::try_from("wrong-credential").unwrap(),
    );
    let resp = client.session(req).await.unwrap();
    let mut inbound = resp.into_inner();

    let first = inbound.message().await;
    let err = match first {
        Ok(Some(_)) => panic!("a rejected credential must not deliver a CoordinatorMsg"),
        Ok(None) => panic!(
            "a rejected credential must not close the stream cleanly -- \
             every reconnect loop in this codebase reads that as \"disconnected, \
             retry immediately\" rather than \"rejected, back off\""
        ),
        Err(e) => e,
    };
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    drop(tx);
}

/// The other half of the same rule: a credential check that could not run
/// at all (database down) must also end in an `Err` status -- `Internal`,
/// not `Unauthenticated`, so an adapter does not mistake an outage for a
/// wrong credential.
#[tokio::test]
async fn a_failed_credential_lookup_closes_the_stream_with_internal_not_a_clean_end() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-cred-dberr", "the-real-credential").await;
    let (_registry, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![]),
        HashMap::new(),
        None,
    )
    .await;
    // Closing the shared pool makes `verify_channel_credential`'s query fail.
    pool.close().await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(register_msg("chan-cred-dberr")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(
        CRED_HEADER,
        MetadataValue::try_from("the-real-credential").unwrap(),
    );
    let resp = client.session(req).await.unwrap();
    let mut inbound = resp.into_inner();

    let err = match inbound.message().await {
        Ok(Some(_)) => panic!("a failed credential lookup must not deliver a CoordinatorMsg"),
        Ok(None) => panic!("a failed credential lookup must not close the stream cleanly"),
        Err(e) => e,
    };
    assert_eq!(err.code(), tonic::Code::Internal);
    drop(tx);
}

#[tokio::test]
async fn reconnect_redelivers_a_buffered_turn_end_exactly_once() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-1", "cred").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    // First connection registers "chan-1" then is dropped without the
    // coordinator ever managing to deliver a turn result.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-1")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
        let _resp = client.session(req).await.unwrap();
        // Dropping `tx` at the end of this scope closes the request stream,
        // which the server observes as the connection ending.
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // While "chan-1" has no live connection, something routes a turn result
    // to it -- e.g. a schedule firing (M2a §6.3) with nobody listening yet.
    let outcome = registry.route_end(
        "chan-1",
        OutboundEnd {
            turn_id: "turn-42".to_string(),
            text: "the fare dropped".to_string(),
            attachments: vec![],
            error: None,
            ..Default::default()
        },
    );
    assert_eq!(outcome, RouteOutcome::Buffered);

    // Reconnect under the same instance_id and confirm the buffered result
    // arrives, deduplicated by turn_id -- exactly the architecture spec
    // §7.2 contract this test is named for.
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(register_msg("chan-1")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound = client.session(req).await.unwrap().into_inner();
    expect_registered(&mut inbound, "chan-1").await;

    let delivered = tokio::time::timeout(Duration::from_secs(5), inbound.message())
        .await
        .expect("must not time out")
        .expect("stream must not error")
        .expect("the buffered turn result must be redelivered");
    match delivered.payload {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => assert_eq!(e.turn_id, "turn-42"),
        other => panic!("expected OutboundEnd, got {other:?}"),
    }
    drop(tx);
}

/// Polls (bounded) until the registry tracks `n` live sessions for `id`, so
/// tests don't depend on fixed sleeps for the server to process `Register`.
async fn wait_for_sessions(registry: &ConnectionRegistry, id: &str, n: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while registry.live_session_count(id) != n {
        assert!(
            std::time::Instant::now() < deadline,
            "registry never showed {n} live session(s) for {id}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Adapter rolling update: a second session for the same instance attaches
/// while the first is still open; when the first then ends, a reply routed
/// afterwards must still reach the second (the old session's end used to
/// clear the NEW session's sender, buffering every later reply forever).
#[tokio::test]
async fn an_older_sessions_end_does_not_detach_the_newer_session() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-1", "cred").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    let (tx_a, stream_a) = connect_and_register(addr, "chan-1", "cred").await;
    wait_for_sessions(&registry, "chan-1", 1).await;
    let (tx_b, mut stream_b) = connect_and_register(addr, "chan-1", "cred").await;
    wait_for_sessions(&registry, "chan-1", 2).await;

    // The old session ends AFTER the new one attached.
    drop(tx_a);
    drop(stream_a);
    wait_for_sessions(&registry, "chan-1", 1).await;

    let outcome = registry.route_end(
        "chan-1",
        OutboundEnd {
            turn_id: "turn-7".to_string(),
            text: "still reaches the new session".to_string(),
            attachments: vec![],
            error: None,
            ..Default::default()
        },
    );
    assert_eq!(outcome, RouteOutcome::Delivered);
    let got = tokio::time::timeout(Duration::from_secs(5), stream_b.message())
        .await
        .expect("must not time out")
        .expect("stream must not error")
        .expect("the reply must reach the second session");
    match got.payload {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => assert_eq!(e.turn_id, "turn-7"),
        other => panic!("expected OutboundEnd, got {other:?}"),
    }
    drop(tx_b);
}

/// A superseded session is still live (attach never cancels its
/// predecessor), so an instance delete must end BOTH streams -- the older
/// one included, not just the newest.
#[tokio::test]
async fn revoking_an_instance_ends_every_live_session_not_just_the_newest() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-1", "cred").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    let (_tx_a, mut stream_a) = connect_and_register(addr, "chan-1", "cred").await;
    wait_for_sessions(&registry, "chan-1", 1).await;
    let (_tx_b, mut stream_b) = connect_and_register(addr, "chan-1", "cred").await;
    wait_for_sessions(&registry, "chan-1", 2).await;

    assert!(registry.revoke("chan-1", None, "test"));

    for (name, stream) in [("older", &mut stream_a), ("newer", &mut stream_b)] {
        let Ok(ended) = tokio::time::timeout(Duration::from_secs(5), stream.message()).await else {
            panic!("the {name} session was not ended by the revoke");
        };
        match ended {
            Err(status) => assert_eq!(status.code(), tonic::Code::Unauthenticated),
            Ok(None) => {}
            Ok(Some(m)) => panic!("unexpected message on the {name} session: {m:?}"),
        }
    }
}

#[tokio::test]
async fn an_inbound_message_drives_a_real_turn_and_the_reply_is_delivered_back() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-turn", "cred").await;
    link_identity_with_grants(&pool, "chan-turn", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello ".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-turn")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    // Drain messages until OutboundEnd -- the coordinator may or may not
    // send OutboundStart/OutboundChunk first depending on timing, but the
    // terminal message is always OutboundEnd (architecture §7.2).
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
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
    .expect("must receive OutboundEnd within 10s");

    assert_eq!(end.text, "hello alice");
    assert!(end.error.is_none(), "a normal reply must carry no error");

    // Positive control: the turn really went through this connection's
    // registry (not some other, unrelated delivery path) -- a second
    // delivery of the identical turn_id is deduplicated, which is only
    // possible if the first one was actually recorded as delivered.
    assert_eq!(
        registry.route_end(
            "chan-turn",
            OutboundEnd {
                turn_id: end.turn_id.clone(),
                text: "replay".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::Deduped
    );
    drop(tx);
}

/// M2b Task 6 (architecture §4.2, §7 step 3) closes the gap this test used
/// to encode: an unlinked identity no longer gets refused, it falls back
/// to the built-in anonymous principal and the turn runs normally --
/// "a conversation and zero tools" (proven by `anonymous.rs`'s dedicated
/// tests), not silence and not a rejection either. Renamed and rewritten
/// from `an_inbound_message_from_an_unlinked_identity_is_denied_not_silently_dropped`,
/// which asserted the now-closed rejection.
#[tokio::test]
async fn an_inbound_message_from_an_unlinked_identity_falls_back_to_anonymous_not_silently_dropped()
{
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-noid", "cred").await;
    // Deliberately no identity linked for "ghost" on this channel instance.
    // Anonymous quota fails closed with no bucket (Task 6) -- provision the
    // channel's own bucket so this test proves the FALLBACK succeeds, not
    // that it trades one denial (unlinked identity) for another (quota).
    insert_channel_llm_turn_bucket(&pool, "chan-noid").await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello anonymous".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-noid")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "ghost".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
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
    .expect("an unlinked identity must still get a terminal reply, not silence");

    assert!(
        end.error.is_none(),
        "an unlinked identity must fall back to anonymous and complete the turn, not error: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello anonymous",
        "the control must show the turn actually ran to completion for the anonymous principal"
    );

    // This is not "every turn is silently accepted now": a channel
    // demanding verified identity is still refused outright, even for this
    // same kind of unlinked identity -- see
    // `a_channel_demanding_verified_identity_is_refused_because_verification_is_unimplemented`
    // below, which still passes unmodified. The `end.text` equality above
    // is this test's own positive control: it proves the turn actually ran
    // to completion for the anonymous principal, not merely that no error
    // was set.
    let _ = registry; // keep the registry alive for the duration of the test
    drop(tx);
}

/// Docs/specs/2026-12-02-v2-governance-docs-tests.md 1: an erased user's identity rows are KEPT (the tombstone needs them), so a later
/// message from the channel identity resolves to the disabled account. On a `none` channel no conversation claim is made, so the turn is
/// refused at admission with the anonymous text (`turn_error`, "not permitted: this identity has no access on this channel"): not the
/// anonymous principal's turn, not a provisioned user, and not `identity_invalid` (that is the `oidc_jwt` answer). Pins a NEW and an
/// EXISTING conversation.
#[tokio::test]
async fn an_erased_users_channel_identity_is_refused_not_anonymous_not_provisioned() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-erased", "cred").await;
    let user = link_identity_with_grants(&pool, "chan-erased", "gone-native", &[]).await;
    // Channel-level bucket: an anonymous fallback (the thing this test says does NOT happen) would otherwise fail on quota instead.
    insert_channel_llm_turn_bucket(&pool, "chan-erased").await;

    let llm = FakeLlm::scripted(vec![
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello before erase".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End { stop_reason: "end_turn".to_string() },
        ],
        // Would be consumed (and shown) if the erased identity ever reached the model.
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("MODEL REACHED".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End { stop_reason: "end_turn".to_string() },
        ],
    ]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let mut client = ChannelServiceClient::connect(format!("http://{addr}")).await.unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-erased")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    async fn send_and_end(
        tx: &mpsc::Sender<ChannelMsg>,
        stream: &mut tonic::Streaming<CoordinatorMsg>,
        conversation_ref: &str,
        key: &str,
    ) -> OutboundEnd {
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(Inbound {
                conversation_ref: conversation_ref.to_string(),
                native_identity: "gone-native".to_string(),
                text: "hi again".to_string(),
                attachments: vec![],
                reply_to: String::new(),
                idempotency_key: key.to_string(),
                ts: 0,
                signed_payload: vec![],
                signed_request: None,
                control: 0,
                conversation_kind: 0,
                attested_fingerprint: String::new(),
                native_message_id: String::new(),
                approval_id: String::new(),
                arguments_sha256: String::new(),
            })),
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let msg = stream.message().await.expect("stream must not error").expect("stream must not end before OutboundEnd");
                if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                    return e;
                }
            }
        })
        .await
        .expect("an erased identity must get a terminal refusal, not silence")
    }

    // An existing conversation, created while the user was active.
    let before = send_and_end(&tx, &mut inbound_stream, "conv-existing", "k0").await;
    assert!(before.error.is_none(), "the active user's turn runs: {:?}", before.error);
    assert_eq!(before.text, "hello before erase");

    // Disable and erase (the tombstone: row kept, identity rows kept).
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(user).execute(&pool).await.unwrap();
    kubeclaw_store::principal_erase::erase_principal_rows(&pool, user, kubeclaw_store::PrincipalId(user), "admin")
        .await
        .expect("erase the user");
    let users_before: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user""#).fetch_one(&pool).await.unwrap();

    for (conversation_ref, key) in [("conv-new", "k1"), ("conv-existing", "k2")] {
        let end = send_and_end(&tx, &mut inbound_stream, conversation_ref, key).await;
        let err = end.error.as_ref().unwrap_or_else(|| panic!("{conversation_ref}: an erased identity must be refused, got text {:?}", end.text));
        assert_eq!(err.code, "turn_error", "{conversation_ref}");
        assert_eq!(err.message, "not permitted: this identity has no access on this channel", "{conversation_ref}");
        assert!(!end.text.contains("MODEL REACHED"), "{conversation_ref}: the model must not run");
    }

    let identities: i64 = sqlx::query_scalar("SELECT count(*) FROM identity WHERE user_id = $1").bind(user).fetch_one(&pool).await.unwrap();
    assert_eq!(identities, 1, "the identity row is kept: it is what keeps the block");
    let users_after: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM "user""#).fetch_one(&pool).await.unwrap();
    assert_eq!(users_after, users_before, "no user row was provisioned for the erased identity");
    let _ = registry;
    drop(tx);
}

/// An `LlmProvider` that panics instead of answering -- the only way to
/// exercise Task 10's `handle_inbound` panic-recovery fix without an
/// actual bug in `run_turn`'s own call graph. `FakeLlm` (used by every
/// other test in this file) has no way to do this, which is why
/// `spawn_server` above was made generic rather than adding a panic mode
/// to `FakeLlm` itself -- this is test-only behavior with exactly one
/// caller.
struct PanickingLlm;

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for PanickingLlm {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        panic!("PanickingLlm: injected panic for Task 10's handle_inbound recovery test");
    }
}

/// Task 10 fix 2b (regression): before this fix, a panic inside
/// `handle_inbound` after `sink.bind_turn` -- here, triggered by the LLM
/// call `run_turn_body` makes mid-turn -- left the adapter with no
/// `OutboundEnd` at all: it would wait on `inbound_stream.message()`
/// forever, which is exactly the "silent drop" this codebase's design
/// forbids. `handle_inbound`'s `catch_unwind` plus its `bound` flag must
/// now release the adapter itself with a terminal error.
///
/// Without the fix, this test would hang until the `tokio::time::timeout`
/// below elapses and then fail with "must receive a terminal message
/// instead of hanging" -- a real failure, not a test that cannot fail.
#[tokio::test]
async fn a_panicking_turn_still_delivers_a_terminal_message_instead_of_hanging() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-panic", "cred").await;
    link_identity_with_grants(&pool, "chan-panic", "alice-native", &[]).await;

    let (registry, addr) = spawn_server(pool, PanickingLlm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-panic")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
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
    .expect("a panicking turn must receive a terminal message instead of hanging");

    assert!(
        end.error.is_some(),
        "a panic recovered mid-turn must surface as a turn error, not a normal reply"
    );
    let _ = registry; // keep the registry alive for the duration of the test
    drop(tx);
}

// ---------- verification x signed_payload: the five rows (Task 2, M2d) ----------
//
// M2a's fail-closed placeholder guard (the retired
// `a_channel_demanding_verified_identity_is_refused_because_verification_is_unimplemented`
// test that used to live here) refused every turn on a verified_identity=true
// channel outright, because no verification existed to check `signed_payload`
// against at all. M2c replaced that with real OIDC verification, dispatched
// on a `verified_identity` boolean. M2d (risk 13) replaces the boolean with
// an explicit `verification` scheme, and changes what a `none` channel does
// with a presented signed_payload: it no longer runs OIDC verification on
// spec, it rejects outright (never guess a scheme). The tests below cover
// every combination:
//
//   verification  | signed_payload | test
//   --------------|-----------------|-----------------------------------
//   oidc_jwt      | valid           | resolves_and_provisions below
//   oidc_jwt      | absent/invalid  | rejects_an_absent_or_invalid below
//   none          | absent          | pre-existing tests, unchanged
//                 |                 | (an_inbound_message_drives_a_real_turn...,
//                 |                 | an_inbound_message_from_an_unlinked_identity...,
//                 |                 | a_none_channel_with_empty_signed_payload_completes_a_turn)
//   none          | present         | a_none_channel_rejects_a_signed_payload below
//   matrix_event  | (any)           | a_matrix_event_channel_rejects_when_no_matrix_verifier_is_configured below

/// A default `Inbound` for these tests, with `native_identity` and
/// `signed_payload` overridable per call site -- every other field is
/// irrelevant to the verification path under test.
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
/// comes from the verified token alone.
#[tokio::test]
async fn a_channel_demanding_oidc_jwt_resolves_and_provisions_a_valid_principal() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-oidc-valid", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks_server, verifier) =
        oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello verified".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), Some(verifier)).await;

    let (tx, mut stream) = connect_and_register(addr, "chan-oidc-valid", "cred").await;

    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("oidc-subject-1"));
    // `native_identity` is deliberately a value nothing has ever linked --
    // if the coordinator resolved identity from it instead of the verified
    // token, this would fall back to anonymous, not the scripted reply.
    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        test_inbound("never-linked-native-identity", token.into_bytes()),
    )
    .await;

    assert!(
        end.error.is_none(),
        "a valid token on a channel demanding verified identity must not be refused: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello verified",
        "the control must show the turn actually ran to completion for the verified principal"
    );

    let issuer_provider = format!("oidc:{OIDC_ISSUER}");
    let user_id: uuid::Uuid =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE provider = $1 AND subject = $2")
            .bind(&issuer_provider)
            .bind("oidc-subject-1")
            .fetch_one(&pool)
            .await
            .expect("the verified subject must have been provisioned a principal");

    let group_source: String = sqlx::query_scalar(
        r#"SELECT gm.source FROM group_member gm
           JOIN "group" g ON g.id = gm.group_id
           WHERE gm.user_id = $1 AND g.name = 'engineering'"#,
    )
    .bind(user_id)
    .fetch_one(&pool)
    .await
    .expect("the groups claim must have been reconciled onto the provisioned principal");
    assert_eq!(
        group_source, issuer_provider,
        "the membership must be sourced from the verified issuer"
    );

    let _ = registry;
    drop(tx);
}

/// Row 2: `verification = oidc_jwt`, `signed_payload` absent or invalid.
/// Both must be refused -- **never** anonymous, which would make this
/// weaker than the placeholder guard it replaces. The positive control
/// (valid token, same channel) proves the mechanism actually accepts a
/// correct token rather than refusing unconditionally.
#[tokio::test]
async fn a_channel_demanding_oidc_jwt_rejects_an_absent_or_invalid_signed_payload() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-oidc-reject", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (other_private, _other_public) = oidc_rsa_keypair();
    let (_jwks_server, verifier) =
        oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello verified".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), Some(verifier)).await;

    // Sub-case A: no signed_payload at all.
    {
        let (tx, mut stream) = connect_and_register(addr, "chan-oidc-reject", "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, test_inbound("native", vec![])).await;
        let err = end.error.expect(
            "an absent signed_payload on a channel demanding oidc_jwt verification must be refused",
        );
        assert_eq!(err.code, "identity_invalid", "{err:?}");
        assert!(
            end.text.is_empty(),
            "the turn must never have run: {:?}",
            end.text
        );
        drop(tx);
    }

    // Sub-case B: a signed_payload that is present but fails verification --
    // signed by a key the JWKS never published. This is the case a
    // downgrade-to-anonymous bug would hide: a deliberately broken token
    // must reject, not silently succeed as anonymous.
    {
        let (tx, mut stream) = connect_and_register(addr, "chan-oidc-reject", "cred").await;
        let bad_token = oidc_sign(
            &other_private,
            "kid-never-published",
            &oidc_good_claims("x"),
        );
        let end = send_inbound_and_await_end(
            &tx,
            &mut stream,
            test_inbound("native", bad_token.into_bytes()),
        )
        .await;
        let err = end
            .error
            .expect("an invalid signed_payload on a channel demanding verified identity must be refused, never fall back to anonymous");
        assert_eq!(err.code, "identity_invalid", "{err:?}");
        assert!(
            end.text.is_empty(),
            "the turn must never have run: {:?}",
            end.text
        );
        drop(tx);
    }

    // Positive control: the same channel, a validly signed token, succeeds.
    // Without this, both rejections above would also pass if the guard
    // refused every turn unconditionally.
    {
        let (tx, mut stream) = connect_and_register(addr, "chan-oidc-reject", "cred").await;
        let good_token = oidc_sign(&private, "kid-a", &oidc_good_claims("oidc-subject-2"));
        let end = send_inbound_and_await_end(
            &tx,
            &mut stream,
            test_inbound("native", good_token.into_bytes()),
        )
        .await;
        assert!(
            end.error.is_none(),
            "control: a valid token must not be refused: {:?}",
            end.error
        );
        assert_eq!(
            end.text, "hello verified",
            "control: the turn must have actually run to completion"
        );
        drop(tx);
    }

    let _ = registry;
}

/// Row 4 (M2d spec §4): `verification = none`, `signed_payload` present.
/// Before M2d, a channel with no verification requirement still ran a
/// presented payload through OIDC verification "just in case" (spec §2's
/// old binding rule). M2d replaces that with "never guess a scheme": a
/// `none` channel has no verification scheme to check the payload against
/// at all, so any non-empty `signed_payload` is rejected outright, without
/// ever attempting OIDC verification -- there's deliberately no OIDC
/// verifier wired into this test's server, so a regression back to the old
/// behavior would fail with "no OIDC verifier is configured", not pass.
/// The positive control (empty signed_payload, same channel) is
/// `a_none_channel_with_empty_signed_payload_completes_a_turn` below.
#[tokio::test]
async fn a_none_channel_rejects_a_signed_payload() {
    let (pool, _container) = test_pool().await;
    // verification = 'none' on this channel's manifest.
    insert_channel(&pool, "chan-none-payload", "cred").await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    // No OIDC verifier configured: a `none` channel must never reach the
    // OIDC path at all, so this positively proves it didn't try.
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let (tx, mut stream) = connect_and_register(addr, "chan-none-payload", "cred").await;
    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        test_inbound("native", b"arbitrary-signed-payload-bytes".to_vec()),
    )
    .await;
    let err = end
        .error
        .expect("a signed_payload on a `none` channel must be refused, not guessed at");
    assert!(
        err.message.contains("signed payload"),
        "the refusal should name the reason: {err:?}"
    );
    assert!(
        end.text.is_empty(),
        "the turn must never have run: {:?}",
        end.text
    );
    drop(tx);
    let _ = registry;
}

/// Positive control for the test above, and the reason it cannot pass
/// vacuously: an otherwise-identical channel with `verification = none`
/// and an EMPTY signed_payload must still complete a turn normally.
/// Without this, the refusal test would also pass if the coordinator had
/// simply stopped processing every inbound message.
///
/// Renamed from `a_channel_not_demanding_verified_identity_still_completes_a_turn`
/// (fixture wording only; same coverage).
#[tokio::test]
async fn a_none_channel_with_empty_signed_payload_completes_a_turn() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-unverified", "cred").await;
    link_identity_with_grants(&pool, "chan-unverified", "alice-native", &[]).await;

    // A real scripted reply, so this control proves the turn RAN to
    // completion -- an empty script errors out, which would make the
    // control fail for a reason unrelated to the guard under test.
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-unverified")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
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
    .expect("an ordinary channel must complete its turn");

    assert!(
        end.error.is_none(),
        "a channel that does not demand verified identity must not be refused: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello alice",
        "the control must show the turn ran to completion, not merely that it wasn't refused"
    );
    let _ = registry;
    drop(tx);
}

/// Row 5 (M2d spec §4): `verification = matrix_event`. Task 4 implements the
/// real check (`auth::matrix::MatrixVerifier`, M5) -- but this file's
/// `spawn_server` never wires a `MatrixVerifier` in (it has no parameter
/// for one, and every `TurnDeps` literal here sets `matrix: None`), so this
/// test exercises the "no verifier configured" fail-closed path: exactly
/// like the M2a placeholder guard this whole dispatch replaced, a channel
/// demanding `matrix_event` verification must never fall back to `none` or
/// anonymous just because this particular coordinator has no Matrix
/// verifier configured. Covers both an absent and a present signed_payload,
/// since neither is ever inspected once `deps.matrix` is `None`. The path
/// where a `MatrixVerifier` IS configured (valid/forged/stale events, an
/// unlinked vs. linked mxid, replay) is `tests/matrix_verify.rs`'s job.
#[tokio::test]
async fn a_matrix_event_channel_rejects_when_no_matrix_verifier_is_configured() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_matrix_event(&pool, "chan-matrix", "cred").await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("should never run".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    for (signed_payload, code) in [
        (vec![], "identity_invalid"),
        (b"some-matrix-event-id".to_vec(), "identity_unavailable"),
    ] {
        let (tx, mut stream) = connect_and_register(addr, "chan-matrix", "cred").await;
        let end =
            send_inbound_and_await_end(&tx, &mut stream, test_inbound("native", signed_payload))
                .await;
        let err = end
            .error
            .expect("a matrix_event channel with no MatrixVerifier configured must be refused");
        assert_eq!(err.code, code, "{err:?}");
        assert!(
            end.text.is_empty(),
            "the turn must never have run: {:?}",
            end.text
        );
        drop(tx);
    }

    let _ = registry;
}

/// Architecture §6.1: a channel declaring `streaming: false` receives one
/// buffered `OutboundEnd`, not a stream of deltas each adapter has to
/// discard itself.
///
/// This was dead until M2b: `ConnectionRegistry` recorded what every
/// channel negotiated and `features()` had no production caller at all, so
/// the declaration was collected and ignored.
#[tokio::test]
async fn a_non_streaming_channel_receives_no_chunks_only_a_final_end() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-nostream", "cred").await;
    link_identity_with_grants(&pool, "chan-nostream", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hel".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("lo".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg_with_streaming("chan-nostream", false))
        .await
        .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    let (saw_chunk, end) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_chunk = false;
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            match msg.payload {
                Some(coordinator_msg::Payload::OutboundChunk(_)) => saw_chunk = true,
                Some(coordinator_msg::Payload::OutboundEnd(e)) => return (saw_chunk, e),
                _ => {}
            }
        }
    })
    .await
    .expect("a non-streaming channel must still receive its terminal message");

    assert!(
        !saw_chunk,
        "a channel that declared streaming:false must receive no OutboundChunk"
    );
    assert_eq!(
        end.text, "hello",
        "the full text must arrive in the OutboundEnd instead: {end:?}"
    );
    let _ = registry;
    drop(tx);
}

/// Positive control for the test above. Without it, that assertion would
/// also pass if chunks had stopped being sent to EVERY channel -- which is
/// the more likely way to break this, since the suppression lives in one
/// shared code path.
#[tokio::test]
async fn a_streaming_channel_still_receives_its_chunks() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-stream", "cred").await;
    link_identity_with_grants(&pool, "chan-stream", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hel".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("lo".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg_with_streaming("chan-stream", true))
        .await
        .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: None,
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        })),
    })
    .await
    .unwrap();

    let saw_chunk = tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_chunk = false;
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            match msg.payload {
                Some(coordinator_msg::Payload::OutboundChunk(_)) => saw_chunk = true,
                Some(coordinator_msg::Payload::OutboundEnd(_)) => return saw_chunk,
                _ => {}
            }
        }
    })
    .await
    .expect("turn must complete");

    assert!(
        saw_chunk,
        "a channel that declared streaming:true must still receive its chunks"
    );
    let _ = registry;
    drop(tx);
}

// ---------- Task 3: inbound dedupe (M2d spec §3-§4, M7) ----------

/// An `Inbound` with every dedupe-relevant field explicit, unlike
/// `test_inbound` above (whose `idempotency_key` is fixed to "k1").
fn dedupe_test_inbound(
    conversation_ref: &str,
    idempotency_key: &str,
    signed_payload: Vec<u8>,
) -> Inbound {
    Inbound {
        conversation_ref: conversation_ref.to_string(),
        native_identity: "alice-native".to_string(),
        text: "hi there".to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: idempotency_key.to_string(),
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

/// The number of user-role messages appended for this conversation -- one
/// per turn that actually ran (`run_turn_body`'s step 5 `append_message`,
/// `crates/coordinator/src/turn/mod.rs`). A duplicate delivery is acked by
/// doing nothing further (no wire traffic at all, per the brief), so this
/// DB-level count is what tells "truly deduplicated" apart from "just
/// hasn't replied yet" -- it does not depend on how long an absent reply
/// takes to *not* show up on the wire.
async fn user_message_count(
    pool: &PgPool,
    channel_instance_id: &str,
    conversation_ref: &str,
) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM message m \
         JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = 'user'",
    )
    .bind(channel_instance_id)
    .bind(conversation_ref)
    .fetch_one(pool)
    .await
    .expect("count user messages")
}

/// Waits up to `dur` for another message on `stream` and reports whether
/// one arrived -- the counterpart to `send_inbound_and_await_end` for the
/// cases in this section that must prove the *absence* of a reply (a
/// deduplicated delivery gets no `OutboundStart`/`OutboundChunk`/`OutboundEnd`
/// at all, ack by doing nothing further).
async fn no_further_message_arrives(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    dur: Duration,
) -> bool {
    tokio::time::timeout(dur, stream.message()).await.is_err()
}

/// The explicit answer to a dropped replay (#14): a Start echoing the replay's own key (origin REPLY, not
/// queued), then an End with `duplicate_delivery` on that Start's turn id.
async fn expect_duplicate_pair(stream: &mut tonic::Streaming<CoordinatorMsg>, key: &str) {
    let start = recv_start(stream).await;
    assert_eq!(
        start.idempotency_key, key,
        "the Start echoes the replay's key"
    );
    assert_eq!(start.origin, OutboundOrigin::OriginReply as i32);
    assert!(!start.queued);
    let end = recv_end(stream).await;
    assert_eq!(end.turn_id, start.turn_id, "the End is on the Start's turn");
    assert_eq!(end.error.expect("coded").code, DUPLICATE_DELIVERY_CODE);
}

/// Row: the same `idempotency_key` delivered twice on a `none` channel
/// starts exactly one turn -- the second delivery is acked by doing nothing
/// further (M7). Control: two distinct keys each start their own turn, so
/// the dedupe assertion above cannot pass merely because the coordinator
/// stopped answering inbound messages altogether.
#[tokio::test]
async fn the_same_idempotency_key_delivered_twice_starts_exactly_one_turn() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-dedupe", "cred").await;
    link_identity_with_grants(&pool, "chan-dedupe", "alice-native", &[]).await;

    // Only one scripted reply: if the duplicate incorrectly ran a second
    // turn, `FakeLlm` would find its script exhausted and error out, which
    // would surface as a second `OutboundEnd` (with an error) instead of
    // silence -- so this also guards against the dedupe gate silently
    // eating a real second turn's *attempt*, not just proving no reply
    // arrived.
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello once".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-dedupe", "cred").await;

    let first = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-dup", "same-key", vec![]),
    )
    .await;
    assert!(
        first.error.is_none(),
        "the first delivery must succeed: {:?}",
        first.error
    );
    assert_eq!(first.text, "hello once");

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(dedupe_test_inbound(
            "conv-dup",
            "same-key",
            vec![],
        ))),
    })
    .await
    .unwrap();
    expect_duplicate_pair(&mut stream, "same-key").await;
    assert!(
        no_further_message_arrives(&mut stream, Duration::from_secs(2)).await,
        "a duplicate delivery gets exactly Start + End `duplicate_delivery` -- no turn, nothing more"
    );
    assert_eq!(
        user_message_count(&pool, "chan-dedupe", "conv-dup").await,
        1,
        "exactly one turn must have run for this idempotency_key"
    );
    drop(tx);
    let _ = registry;

    // Control: a distinct idempotency_key on the same conversation is a
    // second, independent delivery and must start its own turn.
    let llm2 = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello again".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry2, addr2) = spawn_server(pool.clone(), llm2, HashMap::new(), None).await;
    let (tx2, mut stream2) = connect_and_register(addr2, "chan-dedupe", "cred").await;
    let second = send_inbound_and_await_end(
        &tx2,
        &mut stream2,
        dedupe_test_inbound("conv-dup", "different-key", vec![]),
    )
    .await;
    assert!(
        second.error.is_none(),
        "control: a distinct idempotency_key must not be deduplicated: {:?}",
        second.error
    );
    assert_eq!(second.text, "hello again");
    assert_eq!(
        user_message_count(&pool, "chan-dedupe", "conv-dup").await,
        2,
        "the control's turn must have run in addition to the first"
    );
    drop(tx2);
    let _ = registry2;
}

/// Row: an EMPTY `idempotency_key` never gates -- `dedupe_key` returns
/// `None` for it (spec silent on adapters that never send one), so two
/// deliveries that both carry an empty key each start their own turn. This
/// is the "preserve current behaviour" half of the brief: it proves an
/// empty string was never treated as a real, collidable key.
#[tokio::test]
async fn an_empty_idempotency_key_never_deduplicates() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-nodedupe", "cred").await;
    link_identity_with_grants(&pool, "chan-nodedupe", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("first".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("second".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ],
    ]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-nodedupe", "cred").await;

    let first = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-empty", "", vec![]),
    )
    .await;
    assert!(first.error.is_none());
    assert_eq!(first.text, "first");

    let second = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-empty", "", vec![]),
    )
    .await;
    assert!(
        second.error.is_none(),
        "a second empty-idempotency_key delivery must run its own turn, not be deduplicated: {:?}",
        second.error
    );
    assert_eq!(second.text, "second");
    assert_eq!(
        user_message_count(&pool, "chan-nodedupe", "conv-empty").await,
        2
    );
    drop(tx);
    let _ = registry;
}

/// Row: two concurrent deliveries of the identical `idempotency_key` --
/// sent back to back on the same session, so the coordinator's own
/// `tokio::spawn(handle_inbound(...))` per frame (`handle_connection_body`)
/// actually races the two, rather than this test racing itself across two
/// separate connections -- must still start exactly one turn.
#[tokio::test]
async fn two_concurrent_identical_deliveries_start_exactly_one_turn() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-race", "cred").await;
    link_identity_with_grants(&pool, "chan-race", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("won the race".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-race", "cred").await;

    for _ in 0..2 {
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(dedupe_test_inbound(
                "conv-race",
                "race-key",
                vec![],
            ))),
        })
        .await
        .unwrap();
    }

    // The loser is answered Start + End `duplicate_delivery`; the winner runs. Their Ends may arrive in either order.
    let (starts, ends) = collect(&mut stream, 2, 2).await;
    assert!(starts.iter().all(|s| s.idempotency_key == "race-key"));
    let (dup, won): (Vec<_>, Vec<_>) = ends.into_iter().partition(|e| {
        e.error
            .as_ref()
            .is_some_and(|x| x.code == DUPLICATE_DELIVERY_CODE)
    });
    assert_eq!((dup.len(), won.len()), (1, 1));
    assert!(
        won[0].error.is_none(),
        "the winner must succeed: {:?}",
        won[0].error
    );
    assert_eq!(won[0].text, "won the race");
    assert_ne!(dup[0].turn_id, won[0].turn_id);

    assert!(
        no_further_message_arrives(&mut stream, Duration::from_secs(2)).await,
        "the loser gets only Start + End `duplicate_delivery`, not a second reply"
    );
    assert_eq!(
        user_message_count(&pool, "chan-race", "conv-race").await,
        1,
        "exactly one of the two concurrent deliveries must have started a turn"
    );
    drop(tx);
    let _ = registry;
}

/// Row: a rejected delivery must never write to `inbound_seen` (spec §4
/// step 2's binding rule) -- proven the same way the spec frames it: a
/// `none` channel rejects a non-empty `signed_payload` (existing Task 2
/// behaviour), then the identical `idempotency_key` with an EMPTY payload
/// must still start a turn. If the rejection had burned the key, this
/// second delivery would be (wrongly) deduplicated and the control would
/// hang/never reply.
#[tokio::test]
async fn a_rejected_delivery_never_burns_its_idempotency_key() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-rejected-key", "cred").await;
    link_identity_with_grants(&pool, "chan-rejected-key", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("ran after all".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-rejected-key", "cred").await;

    let rejected = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-rk", "rk1", b"arbitrary-signed-payload-bytes".to_vec()),
    )
    .await;
    let err = rejected
        .error
        .expect("a signed_payload on a `none` channel must be refused");
    assert!(err.message.contains("signed payload"));

    let accepted = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-rk", "rk1", vec![]),
    )
    .await;
    assert!(
        accepted.error.is_none(),
        "the same idempotency_key must still be usable after a rejection: {:?}",
        accepted.error
    );
    assert_eq!(accepted.text, "ran after all");
    assert_eq!(
        user_message_count(&pool, "chan-rejected-key", "conv-rk").await,
        1
    );
    drop(tx);
    let _ = registry;
}

// ---------- Fix round 1: release a burned key only for a pre-turn failure ----------

/// Whether an `inbound_seen` row exists for this key -- a DB-level check of
/// exactly the state `mark_inbound_seen`/`release_inbound_seen` manage,
/// independent of anything observable on the wire.
/// The stored (scoped, issue #66) dedupe key for a message on a `none` channel (scope: conversation
/// and native identity; the principal is not part of the weak schemes' key).
async fn scoped_key(
    _pool: &PgPool,
    _channel_instance_id: &str,
    conversation_ref: &str,
    native_identity: &str,
    raw_key: &str,
) -> String {
    kubeclaw_coordinator::channel::scoped_dedupe_key(
        conversation_ref,
        None,
        native_identity,
        raw_key,
    )
}

async fn inbound_seen_row_exists(
    pool: &PgPool,
    channel_instance_id: &str,
    conversation_ref: &str,
    native_identity: &str,
    raw_key: &str,
) -> bool {
    let dedupe_key = scoped_key(
        pool,
        channel_instance_id,
        conversation_ref,
        native_identity,
        raw_key,
    )
    .await;
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .fetch_one(pool)
    .await
    .expect("count inbound_seen rows");
    count > 0
}

/// Row: a failure *between* the dedupe gate and the turn starting (here,
/// `load_or_create_conversation`) must release the key, so a legitimate
/// redelivery of the exact same message isn't dropped forever.
///
/// Trigger choice: a throwaway `CHECK` constraint on `conversation.
/// conversation_ref`, scoped to one sentinel value used only by this test.
/// This is deterministic (no race, no fault-injection library) and touches
/// nothing else in the request path -- `channel_verification` and identity
/// resolution only ever query `channel_instance`/`channel_manifest`/
/// `identity`, never `conversation`, so everything up to and including the
/// dedupe gate succeeds exactly as normal; only the `INSERT INTO
/// conversation` inside `load_or_create_conversation` fails. Dropping the
/// constraint before redelivering simulates the failure condition having
/// cleared (a transient DB issue, a bad migration rolled back, ...) --
/// the redelivery is byte-identical to the first attempt, which is what
/// makes this an honest "the exact same message succeeds on retry" proof
/// rather than a weaker "a different message with the same key succeeds"
/// one.
#[tokio::test]
async fn a_pre_turn_failure_releases_the_dedupe_key_so_redelivery_succeeds() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-release-conv", "cred").await;
    link_identity_with_grants(&pool, "chan-release-conv", "alice-native", &[]).await;

    sqlx::query(
        "ALTER TABLE conversation ADD CONSTRAINT test_poison_conv_ref \
         CHECK (conversation_ref <> 'poison-conv-ref')",
    )
    .execute(&pool)
    .await
    .expect("add the poison constraint");

    // Only one scripted reply: only the (eventual, successful) redelivery
    // ever reaches the LLM -- the first, poisoned attempt must fail before
    // `run_turn` starts at all.
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("recovered".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-release-conv", "cred").await;

    let poisoned = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("poison-conv-ref", "pre-turn-key", vec![]),
    )
    .await;
    let err = poisoned
        .error
        .expect("the poisoned conversation_ref must fail before the turn starts");
    assert!(
        err.message.contains("loading conversation"),
        "the refusal should name the reason: {err:?}"
    );
    assert!(poisoned.text.is_empty(), "the turn must never have run");

    assert!(
        !inbound_seen_row_exists(&pool, "chan-release-conv", "poison-conv-ref", "alice-native", "pre-turn-key").await,
        "a pre-turn failure must release its dedupe key, not leave it burned"
    );
    assert_eq!(
        user_message_count(&pool, "chan-release-conv", "poison-conv-ref").await,
        0,
        "no turn ran for the poisoned attempt"
    );

    sqlx::query("ALTER TABLE conversation DROP CONSTRAINT test_poison_conv_ref")
        .execute(&pool)
        .await
        .expect("drop the poison constraint");

    // The exact same message, redelivered: if the key had stayed burned,
    // this would be silently dropped (ack, no reply) and hang until
    // `send_inbound_and_await_end`'s 10s timeout.
    let recovered = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("poison-conv-ref", "pre-turn-key", vec![]),
    )
    .await;
    assert!(
        recovered.error.is_none(),
        "the redelivery must succeed once the released key is usable again: {:?}",
        recovered.error
    );
    assert_eq!(recovered.text, "recovered");
    assert_eq!(
        user_message_count(&pool, "chan-release-conv", "poison-conv-ref").await,
        1,
        "exactly one turn must have run, for the redelivery"
    );
    drop(tx);
    let _ = registry;
}

/// Positive control for the test above: once a turn has *started* (bound
/// to `sink`, `run_turn` called), its key is never released even if the
/// turn itself then errors -- `run_turn`'s own generic error reply is
/// still a reply, and by then tools may already have run. A redelivery of
/// the same key must still be dropped, exactly like the non-erroring case.
/// `FakeLlm::scripted(vec![])` (an empty script) makes the first
/// `complete()` call fail immediately, forcing `run_turn_body` into its
/// `Err` path without a live LLM.
#[tokio::test]
async fn a_turn_that_errors_never_releases_its_dedupe_key() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-turn-error-key", "cred").await;
    link_identity_with_grants(&pool, "chan-turn-error-key", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![]);
    let (registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-turn-error-key", "cred").await;

    let first = send_inbound_and_await_end(
        &tx,
        &mut stream,
        dedupe_test_inbound("conv-turn-err", "turn-err-key", vec![]),
    )
    .await;
    let err = first
        .error
        .expect("an LLM failure inside a started turn must still deliver a terminal error");
    assert_eq!(
        err.code, "turn_error",
        "a turn that started and then failed must use run_turn's own error code, \
         not a pre-turn rejection's"
    );
    assert_eq!(err.message, kubeclaw_coordinator::turn::TURN_ERROR_MESSAGE);

    assert!(
        inbound_seen_row_exists(&pool, "chan-turn-error-key", "conv-turn-err", "alice-native", "turn-err-key").await,
        "a turn that started must never have its dedupe key released, even though it errored"
    );

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(dedupe_test_inbound(
            "conv-turn-err",
            "turn-err-key",
            vec![],
        ))),
    })
    .await
    .unwrap();
    expect_duplicate_pair(&mut stream, "turn-err-key").await;
    assert!(
        no_further_message_arrives(&mut stream, Duration::from_secs(2)).await,
        "a redelivery of a key whose turn already started (and errored) must still be \
         deduplicated, not replayed"
    );
    assert_eq!(
        user_message_count(&pool, "chan-turn-error-key", "conv-turn-err").await,
        1,
        "the user message from the first, started turn must be the only one -- the \
         redelivery must not have run a second turn"
    );
    drop(tx);
    let _ = registry;
}

// ---------- G5a task 2: ordering, busy, dedup split (docs/specs/2026-10-05-v2-turn-control.md) ----------

fn inbound_from(native: &str, conversation_ref: &str, key: &str) -> Inbound {
    Inbound {
        native_identity: native.to_string(),
        ..dedupe_test_inbound(conversation_ref, key, vec![])
    }
}

async fn send_in(tx: &mpsc::Sender<ChannelMsg>, inbound: Inbound) {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(inbound)),
    })
    .await
    .unwrap();
}

/// The next message on `stream` that `pick` accepts, within a 10 s HANG GUARD.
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

/// Reads messages until `starts` Starts and `ends` Ends have arrived, IN ANY ORDER (a cancelled
/// queued turn's End can precede the cancel's own Start), within a 10 s hang guard. Chunks are
/// ignored.
async fn collect(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    starts: usize,
    ends: usize,
) -> (Vec<OutboundStart>, Vec<OutboundEnd>) {
    let mut got_starts = Vec::new();
    let mut got_ends = Vec::new();
    tokio::time::timeout(Duration::from_secs(10), async {
        while got_starts.len() < starts || got_ends.len() < ends {
            let msg = stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end");
            match msg.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => got_starts.push(s),
                Some(coordinator_msg::Payload::OutboundEnd(e)) => got_ends.push(e),
                _ => {}
            }
        }
    })
    .await
    .expect("the expected messages never arrived");
    (got_starts, got_ends)
}

async fn conv_roles(pool: &PgPool, channel: &str, conv: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT m.role FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 ORDER BY m.id",
    )
    .bind(channel)
    .bind(conv)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn messages_in_one_conversation_run_in_order_but_another_conversation_runs_concurrently() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-ord", "cred").await;
    link_identity_with_grants(&pool, "chan-ord", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-ord", "cred").await;

    send_in(&tx, dedupe_test_inbound("conv-a", "m1", vec![])).await;
    send_in(&tx, dedupe_test_inbound("conv-a", "m2", vec![])).await;
    // Both are ACCEPTED in arrival order (an OutboundStart each, spec R2).
    let s1 = recv_start(&mut stream).await;
    let s2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1), "m1's turn reached the LLM");
    let snap = deps.turn_control.snapshot();
    let state_of = |id: &str| snap.iter().find(|t| t.turn_id == id).map(|t| t.state);
    assert_eq!(state_of(&s1.turn_id), Some(TurnState::Running));
    assert_eq!(
        state_of(&s2.turn_id),
        Some(TurnState::Queued),
        "m2 waits behind m1"
    );
    assert!(
        started.try_recv().is_err(),
        "the queued message's LLM call has not begun"
    );

    // Positive control: a message in ANOTHER conversation runs while m1 is still blocked.
    send_in(&tx, dedupe_test_inbound("conv-b", "m3", vec![])).await;
    assert_eq!(
        started.recv().await,
        Some(2),
        "conv-b's turn started while conv-a's m1 is still blocked"
    );

    release.add_permits(3);
    let mut ends = Vec::new();
    for _ in 0..3 {
        ends.push(recv_end(&mut stream).await);
    }
    let pos = |id: &str| {
        ends.iter()
            .position(|e| e.turn_id == id)
            .expect("an End for the turn")
    };
    assert!(
        pos(&s1.turn_id) < pos(&s2.turn_id),
        "m1's reply precedes m2's"
    );
    assert!(ends.iter().all(|e| e.error.is_none()));
    assert_eq!(
        conv_roles(&pool, "chan-ord", "conv-a").await,
        ["user", "assistant", "user", "assistant"],
        "history is not interleaved"
    );
}

#[tokio::test]
async fn six_rapid_messages_in_one_conversation_end_in_send_order() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-six", "cred").await;
    link_identity_with_grants(&pool, "chan-six", "alice-native", &[]).await;
    // Two senders alternate: five queued messages from ONE owner would exceed the per-owner cap of 4.
    link_identity_with_grants(&pool, "chan-six", "bob-native", &[]).await;
    let script = |n: usize| {
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta(format!("r{n}")),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]
    };
    let llm = Arc::new(FakeLlm::scripted((1..=6).map(script).collect()));
    let (_deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-six", "cred").await;
    for n in 1..=6 {
        let who = if n % 2 == 1 {
            "alice-native"
        } else {
            "bob-native"
        };
        send_in(&tx, inbound_from(who, "conv", &format!("six-{n}"))).await;
    }
    let (starts, ends) = collect(&mut stream, 6, 6).await;
    let start_ids: Vec<&str> = starts.iter().map(|s| s.turn_id.as_str()).collect();
    let end_ids: Vec<&str> = ends.iter().map(|e| e.turn_id.as_str()).collect();
    assert_eq!(
        end_ids, start_ids,
        "replies end in the order the messages were accepted"
    );
    assert_eq!(
        ends.iter().map(|e| e.text.as_str()).collect::<Vec<_>>(),
        ["r1", "r2", "r3", "r4", "r5", "r6"],
        "and the turns ran in that order (the scripted replies are consumed in run order)"
    );
}

// A STORE-IDEMPOTENCY regression, not a race test: since the slot is acquired before the conversation
// is loaded (spec D2) two first messages of a brand-new conversation are serialised and can no longer
// race each other into two conversation rows. What this still pins is the end result of that burst
// (one `conversation` row, both turns run) and, through it, `load_or_create_conversation`'s contract.
#[tokio::test]
async fn a_burst_of_first_messages_leaves_one_conversation_row_and_both_run() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-first", "cred").await;
    link_identity_with_grants(&pool, "chan-first", "alice-native", &[]).await;
    let script = |t: &str| {
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta(t.to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]
    };
    let llm = Arc::new(FakeLlm::scripted(vec![script("r1"), script("r2")]));
    let (_deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-first", "cred").await;
    send_in(&tx, dedupe_test_inbound("brand-new", "f1", vec![])).await;
    send_in(&tx, dedupe_test_inbound("brand-new", "f2", vec![])).await;
    let e1 = recv_end(&mut stream).await;
    let e2 = recv_end(&mut stream).await;
    assert_eq!((e1.text.as_str(), e2.text.as_str()), ("r1", "r2"));
    let convs: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM conversation WHERE channel_instance_id = 'chan-first' \
         AND conversation_ref = 'brand-new'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(convs, 1);
    assert_eq!(
        user_message_count(&pool, "chan-first", "brand-new").await,
        2
    );
}

#[tokio::test]
async fn the_per_owner_cap_and_the_key_cap_refuse_with_conversation_busy_and_record_nothing() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-busy", "cred").await;
    for who in ["alice-native", "bob-native", "carol-native"] {
        link_identity_with_grants(&pool, "chan-busy", who, &[]).await;
    }
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-busy", "cred").await;

    // Alice: 1 running + 4 queued (her whole share of the queue).
    let mut starts = Vec::new();
    for i in 0..5 {
        send_in(
            &tx,
            inbound_from("alice-native", "conv", &format!("k-a{i}")),
        )
        .await;
        starts.push(recv_start(&mut stream).await);
    }
    assert_eq!(started.recv().await, Some(1));

    // (1) Alice's fifth QUEUED message exceeds her own cap of 4: refused, Start + End busy.
    send_in(&tx, inbound_from("alice-native", "conv", "k-a5")).await;
    let (s, e) = collect(&mut stream, 1, 1).await;
    assert_eq!(e[0].turn_id, s[0].turn_id);
    let err = e[0].error.clone().expect("a coded error");
    assert_eq!(
        (err.code.as_str(), err.message.as_str()),
        (CONVERSATION_BUSY_CODE, CONVERSATION_BUSY_MESSAGE)
    );
    // Positive control: Bob is NOT locked out; he queues four, filling the key's cap of 8.
    for i in 0..4 {
        send_in(&tx, inbound_from("bob-native", "conv", &format!("k-b{i}"))).await;
        starts.push(recv_start(&mut stream).await);
    }
    assert_eq!(
        deps.turn_control.snapshot().len(),
        9,
        "1 running + 8 queued"
    );

    // (2) The key's cap: Carol (within her own cap) is refused because 8 already wait.
    send_in(&tx, inbound_from("carol-native", "conv", "k-c0")).await;
    let (s, e) = collect(&mut stream, 1, 1).await;
    assert_eq!(e[0].turn_id, s[0].turn_id);
    assert_eq!(
        e[0].error.clone().expect("coded").code,
        CONVERSATION_BUSY_CODE
    );
    assert!(starts.iter().all(|x| x.turn_id != s[0].turn_id));
    assert_eq!(
        deps.turn_control.snapshot().len(),
        9,
        "refused messages stored nothing"
    );

    // A refused message's key is NOT recorded (the identical key may be resent); the running one is.
    assert!(inbound_seen_row_exists(&pool, "chan-busy", "conv", "alice-native", "k-a0").await);
    assert!(!inbound_seen_row_exists(&pool, "chan-busy", "conv", "alice-native", "k-a5").await);
    assert!(!inbound_seen_row_exists(&pool, "chan-busy", "conv", "carol-native", "k-c0").await);

    // Positive control: once the running turn ends there is room again, and Carol's resend queues.
    release.add_permits(1);
    let first_end = recv_end(&mut stream).await;
    assert_eq!(first_end.turn_id, starts[0].turn_id);
    send_in(&tx, inbound_from("carol-native", "conv", "k-c0")).await;
    let again = recv_start(&mut stream).await;
    assert!(deps
        .turn_control
        .snapshot()
        .iter()
        .any(|t| t.turn_id == again.turn_id && t.state == TurnState::Queued));
}

#[tokio::test]
async fn duplicates_get_start_and_duplicate_end_and_never_hold_a_slot() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-dup", "cred").await;
    link_identity_with_grants(&pool, "chan-dup", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-dup", "cred").await;

    // A key already recorded by an earlier delivery (as after a replay).
    let k_db = scoped_key(&pool, "chan-dup", "conv-1", "alice-native", "k-db").await;
    kubeclaw_store::inbound::mark_inbound_seen(&pool, "chan-dup", &k_db)
        .await
        .unwrap();

    // (1) An idle conversation + a recorded key: Start (the replay's key) + End `duplicate_delivery`;
    // the marker that follows is the first turn that starts.
    send_in(&tx, dedupe_test_inbound("conv-1", "k-db", vec![])).await;
    send_in(&tx, dedupe_test_inbound("conv-1", "marker", vec![])).await;
    expect_duplicate_pair(&mut stream, "k-db").await;
    let marker_start = recv_start(&mut stream).await;
    assert_eq!(marker_start.idempotency_key, "marker");
    let snap = deps.turn_control.snapshot();
    assert_eq!(snap.len(), 1, "the DB duplicate never held a slot");
    assert_eq!(snap[0].turn_id, marker_start.turn_id);
    assert_eq!(started.recv().await, Some(1));
    release.add_permits(1);
    assert!(recv_end(&mut stream).await.error.is_none());

    // (2) In-memory duplicate of a RUNNING and of a QUEUED key: each answered Start + End.
    send_in(&tx, dedupe_test_inbound("conv-2", "r1", vec![])).await;
    send_in(&tx, dedupe_test_inbound("conv-2", "q1", vec![])).await;
    send_in(&tx, dedupe_test_inbound("conv-2", "r1", vec![])).await; // dup of running
    send_in(&tx, dedupe_test_inbound("conv-2", "q1", vec![])).await; // dup of queued
    send_in(&tx, dedupe_test_inbound("conv-2", "q2", vec![])).await; // positive control
    let (starts, ends) = collect(&mut stream, 5, 2).await;
    let live: Vec<String> = deps
        .turn_control
        .snapshot()
        .into_iter()
        .map(|t| t.turn_id)
        .collect();
    assert_eq!(
        live.len(),
        3,
        "r1, q1, q2 only: the duplicates hold no slot"
    );
    for e in &ends {
        assert_eq!(
            e.error.as_ref().expect("coded").code,
            DUPLICATE_DELIVERY_CODE
        );
        assert!(!live.contains(&e.turn_id));
        let s = starts
            .iter()
            .find(|s| s.turn_id == e.turn_id)
            .expect("a Start per End");
        assert!(s.idempotency_key == "r1" || s.idempotency_key == "q1");
    }
    let queued: Vec<&str> = starts
        .iter()
        .filter(|s| s.queued)
        .map(|s| s.idempotency_key.as_str())
        .collect();
    assert_eq!(
        queued,
        vec!["q1", "q2"],
        "behind the running r1, q1 and q2 are queued; r1 is not"
    );
    started.recv().await; // r1 (call #2)

    // (3) A QUEUED message's key is recorded when it is queued (#171), BEFORE its Start, so a
    // recording made meanwhile by anything else is a no-op for it: q1 still runs at dequeue (it
    // used to end `duplicate_delivery` here) and q2 runs after it.
    let q1 = scoped_key(&pool, "chan-dup", "conv-2", "alice-native", "q1").await;
    assert!(
        !kubeclaw_store::inbound::mark_inbound_seen(&pool, "chan-dup", &q1)
            .await
            .unwrap(),
        "q1 was already recorded when its queued Start went out"
    );
    release.add_permits(1); // r1 finishes
    let r1_end = recv_end(&mut stream).await;
    assert!(r1_end.error.is_none());
    assert_eq!(started.recv().await, Some(3), "q1 ran at dequeue");
    release.add_permits(1);
    assert!(recv_end(&mut stream).await.error.is_none());
    assert_eq!(started.recv().await, Some(4), "q2 ran after q1");
    release.add_permits(1);
    assert!(recv_end(&mut stream).await.error.is_none());
}

#[tokio::test]
async fn a_queued_message_is_recorded_seen_before_its_start_so_a_replay_after_a_restart_is_a_duplicate(
) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-restart", "cred").await;
    link_identity_with_grants(&pool, "chan-restart", "alice-native", &[]).await;
    let (llm, mut started, _release) = gated();
    let (_deps1, _registry1, addr1) =
        spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx1, mut stream1) = connect_and_register(addr1, "chan-restart", "cred").await;
    send_in(&tx1, dedupe_test_inbound("conv", "k1", vec![])).await;
    send_in(&tx1, dedupe_test_inbound("conv", "k2", vec![])).await;
    recv_start(&mut stream1).await;
    recv_start(&mut stream1).await;
    assert_eq!(started.recv().await, Some(1));
    // k1's turn started: recorded. k2 is only queued, and its key was recorded BEFORE its queued Start (#171).
    assert!(inbound_seen_row_exists(&pool, "chan-restart", "conv", "alice-native", "k1").await);
    assert!(inbound_seen_row_exists(&pool, "chan-restart", "conv", "alice-native", "k2").await);

    // "Restart": a new server (empty TurnControl) on the same database; the adapter replays both
    // unacknowledged messages. Both keys are recorded, so both replays are answered as duplicates
    // (the accepted crash window of spec 7: a key recorded before the process died).
    let llm2 = Arc::new(FakeLlm::scripted(vec![]));
    let (_deps2, _registry2, addr2) =
        spawn_server_with(pool.clone(), llm2, HashMap::new(), None).await;
    let (tx2, mut stream2) = connect_and_register(addr2, "chan-restart", "cred").await;
    send_in(&tx2, dedupe_test_inbound("conv", "k1", vec![])).await;
    send_in(&tx2, dedupe_test_inbound("conv", "k2", vec![])).await;
    expect_duplicate_pair(&mut stream2, "k1").await;
    expect_duplicate_pair(&mut stream2, "k2").await;
    assert_eq!(
        user_message_count(&pool, "chan-restart", "conv").await,
        1,
        "only k1 (first server) ever ran; neither replay did"
    );
}

async fn llm_turn_tokens(pool: &PgPool, principal: uuid::Uuid) -> f64 {
    sqlx::query_scalar(
        "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_turn'",
    )
    .bind(principal)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_cancelled_queued_message_consumes_no_quota_and_its_key_is_recorded_seen() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-qc", "cred").await;
    let user = link_identity_with_grants(&pool, "chan-qc", "alice-native", &[]).await;
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, \
         refill_per_second, updated_at) VALUES ($1, NULL, 'llm_turn', 10.0, 10.0, 0.000001, now())",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-qc", "cred").await;

    for k in ["k1", "k2", "k3"] {
        send_in(&tx, dedupe_test_inbound("conv", k, vec![])).await;
    }
    let _s1 = recv_start(&mut stream).await;
    let s2 = recv_start(&mut stream).await;
    let _s3 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1)); // k1 passed its quota check
    let before = llm_turn_tokens(&pool, user).await;
    assert!(
        (9.0..9.01).contains(&before),
        "k1 consumed one token: {before}"
    );

    // Cancel the queued k2 through the admin path (same code path as the channel cancel).
    let admin = Canceller::Admin(kubeclaw_store::PrincipalId(user));
    assert_eq!(
        deps.turn_control.cancel_turn(&s2.turn_id, admin),
        TurnCancel::Queued
    );
    let end = recv_end(&mut stream).await;
    assert_eq!(end.turn_id, s2.turn_id);
    let err = end.error.expect("coded");
    assert_eq!(
        (err.code.as_str(), err.message.as_str()),
        (TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE)
    );
    let after = llm_turn_tokens(&pool, user).await;
    assert!(
        (after - before).abs() < 0.01,
        "a cancelled queued message consumes no quota: {before} -> {after}"
    );
    assert!(
        inbound_seen_row_exists(&pool, "chan-qc", "conv", "alice-native", "k2").await,
        "R5: the cancelled key is recorded"
    );
    assert!(
        inbound_seen_row_exists(&pool, "chan-qc", "conv", "alice-native", "k3").await,
        "k3 is only queued, and a queued message's key is recorded before its Start (#171)"
    );
    let audit: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM authz_audit WHERE resource = $1 AND verb = 'admin' \
         AND principal = $2 AND reason LIKE 'turn cancelled by admin %'",
    )
    .bind(format!("turn:{}", s2.turn_id))
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        audit, 1,
        "an ADMIN cancel of a QUEUED turn writes one audit row naming the admin"
    );

    // Positive control: the two messages that were not cancelled run and consume one token each.
    release.add_permits(2);
    assert!(recv_end(&mut stream).await.error.is_none());
    assert!(recv_end(&mut stream).await.error.is_none());
    let done = llm_turn_tokens(&pool, user).await;
    assert!(
        (8.0..8.01).contains(&done),
        "k1 and k3 consumed one token each (10 - 2): {done}"
    );
}

/// An LLM that panics on its first call and answers on the second.
struct PanicThenText(std::sync::atomic::AtomicUsize);

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for PanicThenText {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            panic!("synthetic llm panic");
        }
        let events = vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("second ran".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ];
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn a_panicking_turn_releases_the_slot_so_the_queued_message_runs() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pan", "cred").await;
    link_identity_with_grants(&pool, "chan-pan", "alice-native", &[]).await;
    let llm = Arc::new(PanicThenText(Default::default()));
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-pan", "cred").await;
    send_in(&tx, dedupe_test_inbound("conv", "p1", vec![])).await;
    send_in(&tx, dedupe_test_inbound("conv", "p2", vec![])).await;
    let first = recv_end(&mut stream).await;
    assert!(
        first.error.is_some(),
        "the panicking turn is released with an error"
    );
    let second = recv_end(&mut stream).await;
    assert_eq!(
        second.text, "second ran",
        "the queued message got the slot after the panic"
    );
    // The slot is released only after the turn's cleanup: wait for it, never assume it.
    tokio::time::timeout(
        Duration::from_secs(10),
        deps.turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-pan", "conv",
            )),
    )
    .await
    .expect("the conversation went idle");
    assert!(deps.turn_control.snapshot().is_empty());
}

// ---------- G5a task 5: channel cancel (docs/specs/2026-10-05-v2-turn-control.md §7, §12.2) ----------

/// A CANCEL from `native` in `conversation_ref`: `text`, attachments and key are empty, as the
/// adapter guide says.
fn cancel_inbound(conversation_ref: &str, native: &str, signed_payload: Vec<u8>) -> Inbound {
    Inbound {
        conversation_ref: conversation_ref.to_string(),
        native_identity: native.to_string(),
        text: String::new(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: String::new(),
        ts: 0,
        signed_payload,
        signed_request: None,
        control: Control::Cancel as i32,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

/// `(code, message)` of an End that must carry a coded error.
fn coded(end: &OutboundEnd) -> (String, String) {
    let e = end.error.clone().expect("a coded error");
    (e.code, e.message)
}

#[tokio::test]
async fn cancel_ends_only_the_owners_turns_a_stranger_gets_nothing_to_cancel_and_the_owner_is_acked(
) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-cx", "cred").await;
    link_identity_with_grants(&pool, "chan-cx", "alice-native", &[]).await;
    link_identity_with_grants(&pool, "chan-cx", "bob-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-cx", "cred").await;

    // Alice: m1 running, m2 and m3 queued.
    let mut starts = Vec::new();
    for k in ["m1", "m2", "m3"] {
        send_in(&tx, inbound_from("alice-native", "conv", k)).await;
        starts.push(recv_start(&mut stream).await);
    }
    assert_eq!(started.recv().await, Some(1));

    // (1) Bob (a different principal) has nothing in the conversation: NOTHING_TO_CANCEL,
    // byte-identical to a cancel in a conversation with nothing running at all.
    send_in(&tx, cancel_inbound("conv", "bob-native", vec![])).await;
    let stranger = collect(&mut stream, 1, 1).await.1.remove(0);
    send_in(&tx, cancel_inbound("conv-idle", "bob-native", vec![])).await;
    let idle = collect(&mut stream, 1, 1).await.1.remove(0);
    assert_eq!(
        coded(&stranger),
        (
            NOTHING_TO_CANCEL_CODE.to_string(),
            NOTHING_TO_CANCEL_MESSAGE.to_string()
        )
    );
    assert_eq!(
        coded(&stranger),
        coded(&idle),
        "no oracle: unknown and not-yours look identical"
    );
    let snap = deps.turn_control.snapshot();
    assert!(
        snap.iter().all(|t| !t.cancelling) && snap.len() == 3,
        "alice's turns are untouched by bob's cancel"
    );

    // (2) Bob queues one message and cancels: ONLY his queued message goes (turn_cancelled,
    // its own Start/End), plus the ack; alice's turns survive. Positive control for (1).
    send_in(&tx, inbound_from("bob-native", "conv", "b1")).await;
    let bob_start = recv_start(&mut stream).await;
    send_in(&tx, cancel_inbound("conv", "bob-native", vec![])).await;
    // The cancel's own Start + its ack End, and b1's turn_cancelled End: in any order.
    let (_, mut bob_ends) = collect(&mut stream, 1, 2).await;
    bob_ends.sort_by_key(|e| e.turn_id != bob_start.turn_id);
    assert_eq!(bob_ends[0].turn_id, bob_start.turn_id);
    assert_eq!(coded(&bob_ends[0]).0, TURN_CANCELLED_CODE);
    assert_eq!(bob_ends[1].text, CANCEL_ACK_TEXT);
    assert!(
        bob_ends[1].error.is_none(),
        "the success ack is not an error (R4)"
    );
    assert_eq!(
        deps.turn_control.snapshot().len(),
        3,
        "alice's m1, m2, m3 still stand"
    );

    // Bob queues a second message: the SURVIVOR of alice's cancel below.
    send_in(&tx, inbound_from("bob-native", "conv", "b2")).await;
    let b2_start = recv_start(&mut stream).await;

    // (3) Alice cancels: her running turn and BOTH queued messages end turn_cancelled, each on its
    // own id with no quota, and she gets the ack on its own id. Bob's b2 is not among them.
    send_in(&tx, cancel_inbound("conv", "alice-native", vec![])).await;
    let (ack_starts, ends) = collect(&mut stream, 1, 4).await;
    let ack_start = &ack_starts[0];
    let by_id = |id: &str| {
        ends.iter()
            .find(|e| e.turn_id == id)
            .expect("an End for the turn")
    };
    for s in &starts {
        assert_eq!(
            coded(by_id(&s.turn_id)).0,
            TURN_CANCELLED_CODE,
            "turn {}",
            s.turn_id
        );
    }
    assert_eq!(by_id(&ack_start.turn_id).text, CANCEL_ACK_TEXT);
    assert!(
        ends.iter().all(|e| e.turn_id != b2_start.turn_id),
        "bob's queued message is not cancelled by alice"
    );
    // Alice's keys are recorded (a replay is dropped). (b2's own key is deliberately not
    // asserted here: it is recorded the moment b2 is promoted, which races this line.)
    for k in ["m1", "m2", "m3"] {
        assert!(inbound_seen_row_exists(&pool, "chan-cx", "conv", "alice-native", k).await, "{k}");
    }

    // (4) The survivor RUNS (it is promoted when alice's running turn is cleaned up) and finishes.
    assert_eq!(started.recv().await, Some(2), "bob's b2 got the slot");
    release.add_permits(1);
    let b2_end = recv_end(&mut stream).await;
    assert_eq!(b2_end.turn_id, b2_start.turn_id);
    assert!(b2_end.error.is_none());
    assert!(
        inbound_seen_row_exists(&pool, "chan-cx", "conv", "bob-native", "b2").await,
        "b2 started, so it is recorded"
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        deps.turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-cx", "conv",
            )),
    )
    .await
    .expect("the conversation went idle");

    // (5) Positive control: alice's conversation works afterwards, and her replayed m2 is dropped.
    send_in(&tx, inbound_from("alice-native", "conv", "m2")).await; // a replay of a cancelled key
    send_in(&tx, inbound_from("alice-native", "conv", "after")).await;
    expect_duplicate_pair(&mut stream, "m2").await;
    let after_start = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(3));
    release.add_permits(1);
    let done = recv_end(&mut stream).await;
    assert_eq!(
        done.turn_id, after_start.turn_id,
        "the replayed m2 never produced a turn"
    );
    assert!(done.error.is_none());
}

#[tokio::test]
async fn two_unlinked_identities_cannot_cancel_each_other() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-anon", "cred").await;
    insert_channel_llm_turn_bucket(&pool, "chan-anon").await; // anonymous quota fails closed without one
    let (llm, mut started, _release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-anon", "cred").await;
    send_in(&tx, inbound_from("ghost-a", "conv", "a1")).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));

    // ghost-b resolves to the SAME anonymous principal but is not the owner.
    send_in(&tx, cancel_inbound("conv", "ghost-b", vec![])).await;
    let (_, ends) = collect(&mut stream, 1, 1).await;
    assert_eq!(coded(&ends[0]).0, NOTHING_TO_CANCEL_CODE);
    assert!(deps.turn_control.snapshot().iter().all(|t| !t.cancelling));

    // Positive control: ghost-a (the owner) cancels it.
    send_in(&tx, cancel_inbound("conv", "ghost-a", vec![])).await;
    let (_, ends) = collect(&mut stream, 1, 2).await;
    let mut codes = ends
        .into_iter()
        .map(|e| e.error.map(|x| x.code).unwrap_or_else(|| e.text))
        .collect::<Vec<_>>();
    codes.sort();
    assert_eq!(
        codes,
        [CANCEL_ACK_TEXT.to_string(), TURN_CANCELLED_CODE.to_string()]
    );
}

/// A `signed_webhook` channel instance WITH a credential (the shared fixture inserts the manifest
/// with its required `verification_config` but no credential, and a session needs one).
async fn insert_channel_requiring_signed_webhook(pool: &PgPool, id: &str, credential: &str) {
    kubeclaw_test_support::fixtures::insert_channel(pool, id, "signed_webhook").await;
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(id)
        .bind(kubeclaw_store::registry::hash_credential(credential))
        .execute(pool)
        .await
        .expect("set the channel credential");
}

#[tokio::test]
async fn cancel_is_refused_on_matrix_event_and_signed_webhook_before_any_verifier_call() {
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_matrix_event(&pool, "chan-mx-c", "cred").await;
    insert_channel_requiring_signed_webhook(&pool, "chan-sw-c", "cred").await;
    let (llm, _started, _release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;

    // (oidc_jwt honours CANCEL since S3: see the oidc CANCEL tests.)
    // matrix_event and signed_webhook: refused as well, decided from the scheme alone. For EACH,
    // the positive control is the same Inbound with `control = NONE`: it is not refused as a cancel,
    // it reaches verification and fails closed there (`identity_unavailable`: no matrix verifier is
    // configured; a signed_webhook delivery without a verifiable request is refused), which is what
    // proves the cancel refusal came from the scheme and not from a broken channel.
    //
    // The signed_webhook case is the spec's CAPTURED REPLAY: one `signed_request` (as captured from a
    // genuine delivery) is presented once as a message and once with `control` flipped.
    let captured = SignedRequest {
        body: br#"{"text":"hi","user":"u1","team":"t1","channel":"c1"}"#.to_vec(),
        headers: HashMap::from([
            ("x-signature".to_string(), "v0=deadbeef".to_string()),
            ("x-timestamp".to_string(), "1700000000".to_string()),
        ]),
    };
    for (instance, payload, signed_request, verify_code) in [
        (
            "chan-mx-c",
            b"$event".to_vec(),
            None,
            IDENTITY_UNAVAILABLE_CODE,
        ),
        (
            "chan-sw-c",
            vec![],
            Some(captured),
            IDENTITY_UNAVAILABLE_CODE,
        ),
    ] {
        let (tx2, mut stream2) = connect_and_register(addr, instance, "cred").await;
        let as_message = Inbound {
            signed_request: signed_request.clone(),
            ..dedupe_test_inbound("conv", "ctl-m", payload.clone())
        };
        send_in(&tx2, as_message).await;
        let control_none = collect(&mut stream2, 1, 1).await.1.remove(0);
        assert_eq!(
            coded(&control_none).0,
            verify_code,
            "{instance}: positive control, the message reaches verification"
        );
        let flipped = Inbound {
            signed_request,
            ..cancel_inbound("conv", "alice-native", payload)
        };
        send_in(&tx2, flipped).await;
        let end = collect(&mut stream2, 1, 1).await.1.remove(0);
        assert_eq!(coded(&end).0, CANCEL_NOT_SUPPORTED_CODE, "{instance}");
    }

    assert!(deps.turn_control.snapshot().is_empty(), "no turn was touched");
}

/// APPROVE and DENY are real controls: on an oidc_jwt channel they run the verifier like any Inbound, and with nothing pending they
/// get the same `no_pending_approval` reply as `/approve`; they never admit a turn.
#[tokio::test]
async fn approve_and_deny_controls_verify_then_answer_no_pending_approval() {
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-ctl", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("subject-1")).into_bytes();
    let (llm, _started, _release) = gated();
    let (deps, _registry, addr) =
        spawn_server_with(pool.clone(), llm, HashMap::new(), Some(verifier)).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-ctl", "cred").await;

    for (n, control) in [(2, Control::Approve), (3, Control::Deny)] {
        let inbound = Inbound {
            control: control as i32,
            approval_id: uuid::Uuid::new_v4().to_string(),
            arguments_sha256: "0".repeat(64),
            ..dedupe_test_inbound("conv", &format!("a{n}"), token.clone())
        };
        send_in(&tx, inbound).await;
        let reply = collect(&mut stream, 1, 1).await.1.remove(0);
        assert_eq!(
            coded(&reply),
            ("no_pending_approval".to_string(), "No pending approval matches that code.".to_string())
        );
    }
    assert!(deps.turn_control.snapshot().is_empty(), "no turn was admitted");
    assert_eq!(jwks.received_requests().await.unwrap_or_default().len(), 1, "the JWKS is fetched once, to verify, before the decision");
}

#[tokio::test]
async fn an_unknown_control_value_is_refused_before_any_verification_and_no_turn_starts() {
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-ctl", "cred").await;
    // The OIDC verifier fetches its JWKS from this mock server, so the server's received-request
    // count is a RECORDING VERIFIER: any verification attempt shows up as a JWKS fetch.
    let (private, public) = oidc_rsa_keypair();
    let (jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("subject-1")).into_bytes();
    let (llm, mut started, _release) = gated();
    let (deps, _registry, addr) =
        spawn_server_with(pool.clone(), llm, HashMap::new(), Some(verifier)).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-ctl", "cred").await;

    // A VALID token with an unknown control value: refused, and the verifier was never consulted.
    let weird = Inbound {
        control: 7,
        ..dedupe_test_inbound("conv", "w1", token.clone())
    };
    send_in(&tx, weird).await;
    let refused = collect(&mut stream, 1, 1).await.1.remove(0);
    assert_eq!(
        coded(&refused),
        (
            UNSUPPORTED_CONTROL_CODE.to_string(),
            UNSUPPORTED_CONTROL_MESSAGE.to_string()
        )
    );
    assert!(
        deps.turn_control.snapshot().is_empty(),
        "no turn was admitted"
    );
    assert_eq!(
        jwks.received_requests().await.unwrap_or_default().len(),
        0,
        "an unknown control value is refused BEFORE any verification (no JWKS fetch)"
    );

    // Positive control: the same token with control 0 DOES reach the verifier (a JWKS fetch) and runs.
    send_in(&tx, dedupe_test_inbound("conv", "w2", token)).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1), "the message ran");
    assert!(
        !jwks
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty(),
        "positive control: the normal message was verified"
    );
}

// ---------- G5a final fix A: queued messages vs a revoked credential ----------

/// Queues `k2` behind a running `k1` (gated LLM), ends the first session via `end_session`, then
/// releases the LLM and reconnects under `cred2` to collect both buffered Ends.
/// Returns `(k1 end, k2 end, k2 key recorded, user rows, extra LLM calls seen)`.
async fn queued_behind_running_then(
    revoke: bool,
) -> (OutboundEnd, OutboundEnd, bool, Vec<String>, bool) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-rv", "cred").await;
    link_identity_with_grants(&pool, "chan-rv", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (_deps, registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-rv", "cred").await;
    send_in(&tx, inbound_from("alice-native", "conv", "k1")).await;
    let s1 = recv_start(&mut stream).await;
    send_in(&tx, inbound_from("alice-native", "conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1), "k1 reached the LLM");

    let cred2 = if revoke {
        // Rotate exactly as the admin path does: commit the new hash, then revoke the sessions.
        let new_hash = kubeclaw_store::registry::hash_credential("cred2");
        sqlx::query("UPDATE channel_instance SET credential_ref = $1 WHERE id = 'chan-rv'")
            .bind(&new_hash)
            .execute(&pool)
            .await
            .unwrap();
        assert!(registry.revoke("chan-rv", Some(&new_hash), "test"));
        "cred2"
    } else {
        // A plain disconnect: the credential is untouched.
        drop(tx);
        "cred"
    };
    // The old session is over (deterministic: its stream errors or ends).
    while let Ok(Some(_)) = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the first session ended")
    {}
    release.add_permits(2);
    // Both turns end while no session is attached (or only after reconnect): their Ends buffer.
    let (_tx2, mut stream2) = connect_and_register(addr, "chan-rv", cred2).await;
    let mut ends = collect(&mut stream2, 0, 2).await.1;
    let take = |ends: &mut Vec<OutboundEnd>, id: &str| {
        let i = ends
            .iter()
            .position(|e| e.turn_id == id)
            .expect("an End per turn");
        ends.remove(i)
    };
    let e1 = take(&mut ends, &s1.turn_id);
    let e2 = take(&mut ends, &s2.turn_id);
    let extra_llm_call = started.try_recv().is_ok();
    let seen = inbound_seen_row_exists(&pool, "chan-rv", "conv", "alice-native", "k2").await;
    let roles = conv_roles(&pool, "chan-rv", "conv").await;
    (e1, e2, seen, roles, extra_llm_call)
}

#[tokio::test]
async fn a_queued_message_whose_credential_was_revoked_ends_session_revoked_and_never_runs() {
    let (e1, e2, seen, roles, extra_llm_call) = queued_behind_running_then(true).await;
    assert!(e1.error.is_none(), "the running turn finished normally");
    assert_eq!(
        coded(&e2),
        (
            "session_revoked".to_string(),
            "the channel credential that sent this message was revoked".to_string()
        )
    );
    assert!(!extra_llm_call, "the model never saw the revoked message");
    assert!(!seen, "its key is not recorded seen");
    assert_eq!(roles, vec!["user", "assistant"], "only k1 ran");
}

#[tokio::test]
async fn a_queued_message_still_runs_after_a_plain_disconnect() {
    let (e1, e2, seen, roles, extra_llm_call) = queued_behind_running_then(false).await;
    assert!(e1.error.is_none());
    assert!(
        e2.error.is_none(),
        "control: no revoke, the queued message ran: {e2:?}"
    );
    assert!(extra_llm_call, "the model saw the queued message");
    assert!(seen);
    assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);
}

// ---------- G5a final fix B: CANCEL deduplication by idempotency key ----------

fn cancel_with_key(conversation_ref: &str, native: &str, key: &str) -> Inbound {
    Inbound {
        idempotency_key: key.to_string(),
        ..cancel_inbound(conversation_ref, native, vec![])
    }
}

/// alice: m1 runs and is cancelled by `first_cancel`; m2 then runs; `second_cancel` is sent and its
/// reply returned together with m2's outcome after releasing the LLM (`None` = m2 was cancelled).
async fn cancel_twice(
    first_cancel: Inbound,
    second_cancel: Inbound,
) -> (OutboundEnd, Option<OutboundEnd>, bool) {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-cd", "cred").await;
    link_identity_with_grants(&pool, "chan-cd", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-cd", "cred").await;
    send_in(&tx, inbound_from("alice-native", "conv", "m1")).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    send_in(&tx, first_cancel).await;
    let (_, ends) = collect(&mut stream, 1, 2).await;
    assert!(
        ends.iter().any(|e| e.text == CANCEL_ACK_TEXT),
        "first cancel acked"
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        deps.turn_control
            .wait_idle(&kubeclaw_coordinator::turn::control::SlotKey::new(
                "chan-cd", "conv",
            )),
    )
    .await
    .expect("idle after the first cancel");

    send_in(&tx, inbound_from("alice-native", "conv", "m2")).await;
    let m2 = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(2));
    send_in(&tx, second_cancel).await;
    // Exactly one reply to the second cancel (a Start + an End on its own id); if it applied, m2's
    // own turn_cancelled End arrives too, in either order.
    let first = recv_end(&mut stream).await;
    release.add_permits(1); // harmless when m2 was cancelled; lets it finish when it was not
    let second = recv_end(&mut stream).await;
    let (reply, m2_end) = if first.turn_id == m2.turn_id {
        (second, Some(first))
    } else {
        (first, Some(second))
    };
    assert_eq!(m2_end.as_ref().unwrap().turn_id, m2.turn_id);
    let m2_end =
        m2_end.filter(|e| e.error.as_ref().map(|x| x.code.as_str()) != Some(TURN_CANCELLED_CODE));
    let c1_recorded = inbound_seen_row_exists(&pool, "chan-cd", "conv", "alice-native", "c1").await;
    (reply, m2_end, c1_recorded)
}

#[tokio::test]
async fn a_replayed_cancel_with_the_same_key_does_not_cancel_the_owners_next_turn() {
    let (reply, m2_end, recorded) = cancel_twice(
        cancel_with_key("conv", "alice-native", "c1"),
        cancel_with_key("conv", "alice-native", "c1"),
    )
    .await;
    assert_eq!(
        coded(&reply),
        (
            NOTHING_TO_CANCEL_CODE.to_string(),
            NOTHING_TO_CANCEL_MESSAGE.to_string()
        ),
        "the replay gets exactly one reply: nothing_to_cancel"
    );
    let m2_end = m2_end.expect("m2 was NOT cancelled by the replay");
    assert!(m2_end.error.is_none(), "m2 finished normally: {m2_end:?}");
    assert!(recorded, "the applied CANCEL's key is recorded seen");
}

#[tokio::test]
async fn a_cancel_with_an_empty_key_is_never_deduplicated() {
    let (reply, m2_end, _) = cancel_twice(
        cancel_inbound("conv", "alice-native", vec![]),
        cancel_inbound("conv", "alice-native", vec![]),
    )
    .await;
    assert_eq!(
        reply.text, CANCEL_ACK_TEXT,
        "the second empty-key cancel is applied: {reply:?}"
    );
    assert!(m2_end.is_none(), "m2 was cancelled by it");
}

// ---------- G5a final fix G: PREPARE is bounded ----------

#[tokio::test]
async fn a_hanging_verifier_is_cut_off_so_it_cannot_hold_the_session_gate_forever() {
    let (pool, _g) = test_pool().await;
    insert_channel_requiring_matrix_event(&pool, "chan-hang", "cred").await;
    // A "homeserver" that accepts the connection and never answers: the verify call hangs.
    let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_url = format!("http://{}", hang.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = hang.accept().await {
            held.push(sock); // never read, never reply, never close
        }
    });
    let (llm, _started, _release) = gated();
    let (_deps, _registry, addr) =
        spawn_server_configured(pool.clone(), llm, HashMap::new(), None, |d| {
            d.matrix = Some(Arc::new(kubeclaw_coordinator::MatrixVerifier::new(
                hang_url, None,
            )));
            d.turn_control = Arc::new(
                kubeclaw_coordinator::turn::control::TurnControl::default()
                    .with_prepare_timeout(Duration::from_millis(500)),
            );
        })
        .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-hang", "cred").await;

    // m1's verification hangs; m2 (no signed_payload) would be refused at once, but only after
    // m1 releases the session's ordering gate.
    send_in(&tx, test_inbound("native", b"$hanging-event".to_vec())).await;
    send_in(&tx, test_inbound("native", vec![])).await;
    let e1 = recv_end(&mut stream).await;
    assert_eq!(
        coded(&e1),
        (
            "turn_setup_failed".to_string(),
            "setting up this turn took too long".to_string()
        ),
        "the hung PREPARE ends as a setup failure with the fixed text"
    );
    let e2 = recv_end(&mut stream).await;
    assert_eq!(
        coded(&e2).0,
        // (the fixture's second message is a matrix message with an empty payload, which is refused as invalid; what matters is that it
        // got its own End at all)
        "identity_invalid",
        "the next message of the session was sequenced after the cut-off, not held forever"
    );
    assert_ne!(e1.turn_id, e2.turn_id);
}

// ---------- #171: queued key order; graceful stop waits for in-flight inbounds ----------

/// k1 running (held), k2 queued behind it with its key recorded; the process is shut down under `recovery_max_age_secs`.
async fn shutdown_with_queued_k2(
    recovery_max_age_secs: u64,
) -> (
    PgPool,
    kubeclaw_test_support::Guard,
    tonic::Streaming<CoordinatorMsg>,
    mpsc::Sender<ChannelMsg>,
    OutboundStart,
) {
    let (pool, g) = test_pool().await;
    insert_channel(&pool, "chan-qs", "cred").await;
    link_identity_with_grants(&pool, "chan-qs", "alice-native", &[]).await;
    let (llm, mut started, _release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    deps.turn_control
        .set_restart_policy(kubeclaw_coordinator::turn::control::RestartPolicy {
            recovery_max_age: Duration::from_secs(recovery_max_age_secs),
            max_resumes: 3,
            resume_max_age: Duration::from_secs(3600),
        });
    let (tx, mut stream) = connect_and_register(addr, "chan-qs", "cred").await;
    send_in(&tx, inbound_from("alice-native", "conv", "k1")).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    send_in(&tx, inbound_from("alice-native", "conv", "k2")).await;
    let s2 = recv_start(&mut stream).await;
    assert!(s2.queued);
    assert!(
        inbound_seen_row_exists(&pool, "chan-qs", "conv", "alice-native", "k2").await,
        "the key is recorded by the time the queued Start is out"
    );
    deps.turn_control.shutdown();
    (pool, g, stream, tx, s2)
}

#[tokio::test]
async fn a_queued_message_ended_by_shutdown_keeps_its_recorded_key_and_gets_no_end() {
    let (pool, _g, mut stream, _tx, s2) = shutdown_with_queued_k2(900).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(500), stream.message())
            .await
            .is_err(),
        "no End is sent for the left message"
    );
    assert!(
        inbound_seen_row_exists(&pool, "chan-qs", "conv", "alice-native", "k2").await,
        "the left message keeps its key, so a replay is deduped and the next process runs it"
    );
    let row = kubeclaw_store::turn::get(&pool, uuid::Uuid::parse_str(&s2.turn_id).unwrap())
        .await
        .unwrap()
        .expect("row");
    assert_eq!(row.state, kubeclaw_store::turn::TurnState::Queued, "{row:?}");
}

#[tokio::test]
async fn a_queued_message_ended_by_shutdown_with_recovery_off_releases_its_recorded_key() {
    let (pool, _g, mut stream, _tx, s2) = shutdown_with_queued_k2(0).await;
    let end = recv_end(&mut stream).await;
    assert_eq!(end.turn_id, s2.turn_id);
    assert_eq!(
        end.error.expect("coded").code,
        kubeclaw_coordinator::turn::TURN_ERROR_CODE
    );
    // The release runs before the End is sent.
    assert!(
        !inbound_seen_row_exists(&pool, "chan-qs", "conv", "alice-native", "k2").await,
        "a queued wait that ended without running released its key"
    );
}

#[tokio::test]
async fn a_queued_duplicate_gets_start_and_end_and_does_not_block_the_next_message() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-qd", "cred").await;
    link_identity_with_grants(&pool, "chan-qd", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-qd", "cred").await;
    send_in(&tx, inbound_from("alice-native", "conv", "k1")).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    let dup = scoped_key(&pool, "chan-qd", "conv", "alice-native", "dq").await;
    assert!(kubeclaw_store::inbound::mark_inbound_seen(&pool, "chan-qd", &dup)
        .await
        .unwrap());
    // Behind the running k1 this would queue; its key is already recorded.
    send_in(&tx, inbound_from("alice-native", "conv", "dq")).await;
    expect_duplicate_pair(&mut stream, "dq").await;
    send_in(&tx, inbound_from("alice-native", "conv", "k3")).await;
    let s3 = recv_start(&mut stream).await;
    assert!(s3.queued, "k3 queues normally behind k1");
    assert_eq!(
        deps.turn_control.snapshot().len(),
        2,
        "k1 running + k3 queued: the duplicate's waiter was removed"
    );
    release.add_permits(2);
    assert!(recv_end(&mut stream).await.error.is_none());
    assert!(recv_end(&mut stream).await.error.is_none());
    assert_eq!(started.recv().await, Some(2), "k3 ran");
}

#[tokio::test]
async fn a_queued_message_whose_key_cannot_be_recorded_is_refused_and_does_not_block_the_next() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-qf", "cred").await;
    link_identity_with_grants(&pool, "chan-qf", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-qf", "cred").await;
    send_in(&tx, inbound_from("alice-native", "conv", "k1")).await;
    recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1));
    // k1's key is recorded; from now on every insert into inbound_seen fails.
    sqlx::query(
        "CREATE FUNCTION fail_seen() RETURNS trigger LANGUAGE plpgsql AS \
         $$ BEGIN RAISE EXCEPTION 'injected'; END $$",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE TRIGGER fail_seen BEFORE INSERT ON inbound_seen \
         FOR EACH ROW EXECUTE FUNCTION fail_seen()",
    )
    .execute(&pool)
    .await
    .unwrap();
    send_in(&tx, inbound_from("alice-native", "conv", "k2")).await;
    let start = recv_start(&mut stream).await;
    let end = recv_end(&mut stream).await;
    assert_eq!(end.turn_id, start.turn_id);
    assert!(!start.queued);
    assert_eq!(coded(&end).0, IDENTITY_UNAVAILABLE_CODE);
    assert_eq!(
        deps.turn_control.snapshot().len(),
        1,
        "only k1: the refused message holds no queue entry"
    );
    sqlx::query("DROP TRIGGER fail_seen ON inbound_seen")
        .execute(&pool)
        .await
        .unwrap();
    send_in(&tx, inbound_from("alice-native", "conv", "k3")).await;
    assert!(recv_start(&mut stream).await.queued);
    release.add_permits(2);
    assert!(recv_end(&mut stream).await.error.is_none());
    assert!(recv_end(&mut stream).await.error.is_none());
}

/// A server whose first inbound hangs in PREPARE for `prepare` (a verifier that never answers), with the
/// session's graceful-stop wait set to `drain`.
async fn hanging_prepare_server(
    instance: &str,
    prepare: Duration,
    drain: Duration,
) -> (SocketAddr, PgPool, impl Drop) {
    let (pool, guard) = test_pool().await;
    insert_channel_requiring_matrix_event(&pool, instance, "cred").await;
    let hang = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hang_url = format!("http://{}", hang.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = hang.accept().await {
            held.push(sock);
        }
    });
    let (llm, _started, _release) = gated();
    let (_deps, _registry, addr) =
        spawn_server_configured(pool.clone(), llm, HashMap::new(), None, |d| {
            d.matrix = Some(Arc::new(kubeclaw_coordinator::MatrixVerifier::new(
                hang_url, None,
            )));
            d.turn_control = Arc::new(
                kubeclaw_coordinator::turn::control::TurnControl::default()
                    .with_prepare_timeout(prepare)
                    .with_inbound_drain_timeout(drain),
            );
        })
        .await;
    (addr, pool, guard)
}

#[tokio::test]
async fn a_half_closed_session_waits_for_an_in_flight_inbound_to_be_answered_on_the_open_stream() {
    let (addr, _pool, _g) = hanging_prepare_server(
        "chan-eof",
        Duration::from_millis(500),
        Duration::from_secs(10),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-eof", "cred").await;
    send_in(&tx, test_inbound("native", b"$hanging-event".to_vec())).await;
    drop(tx); // the adapter half-closes straight after its last frame
    let started = std::time::Instant::now();
    let start = recv_start(&mut stream).await;
    let end = recv_end(&mut stream).await;
    assert_eq!(end.turn_id, start.turn_id);
    assert_eq!(coded(&end).0, "turn_setup_failed");
    assert!(
        started.elapsed() >= Duration::from_millis(400),
        "the reply followed the PREPARE bound"
    );
    // And only then does the server close the stream.
    let closed = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("the stream closes after the reply");
    assert!(matches!(closed, Ok(None)), "clean close: {closed:?}");
}

#[tokio::test]
async fn a_half_closed_session_detaches_on_timeout_and_the_handler_carries_on() {
    let (addr, _pool, _g) = hanging_prepare_server(
        "chan-eof-t",
        Duration::from_millis(1500),
        Duration::from_millis(100),
    )
    .await;
    let (tx, mut stream) = connect_and_register(addr, "chan-eof-t", "cred").await;
    send_in(&tx, test_inbound("native", b"$hanging-event".to_vec())).await;
    drop(tx);
    let t0 = std::time::Instant::now();
    let closed = tokio::time::timeout(Duration::from_millis(1200), stream.message())
        .await
        .expect("the session detached after the drain timeout, before the handler answered");
    assert!(
        t0.elapsed() >= Duration::from_millis(80),
        "the session waited for the drain timeout before detaching: {:?}",
        t0.elapsed()
    );
    assert!(matches!(closed, Ok(None)), "clean close: {closed:?}");
    // The handler kept running: its Start and End buffer for the next session.
    let (_tx2, mut stream2) = connect_and_register(addr, "chan-eof-t", "cred").await;
    let (_starts, ends) = collect(&mut stream2, 1, 1).await;
    assert_eq!(coded(&ends[0]).0, "turn_setup_failed");
}

// ---------- Registered frame; first-frame and channel_type validation (#15, #16, #17, #21) ----------

/// Opens a session whose first frame is `first`, returning the stream (no Registered consumed).
async fn open_session_with(
    addr: SocketAddr,
    first: ChannelMsg,
    credential: &str,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(first).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential).unwrap());
    let stream = client.session(req).await.unwrap().into_inner();
    (tx, stream)
}

#[tokio::test]
async fn a_good_register_is_answered_first_with_registered_carrying_the_session_terms() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-reg", "cred").await;
    sqlx::query(
        "UPDATE channel_instance SET config = '{\"room\":\"ops\"}'::jsonb WHERE id = 'chan-reg'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;

    let (_tx, mut stream) = open_session_with(addr, register_msg("chan-reg"), "cred").await;
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("Registered must arrive promptly")
        .unwrap()
        .expect("a frame");
    let Some(coordinator_msg::Payload::Registered(r)) = first.payload else {
        panic!("the first frame must be Registered, got {first:?}");
    };
    assert_eq!(r.instance_id, "chan-reg");
    assert_eq!(r.verification, "none");
    let features = r.effective_features.expect("effective features");
    assert_eq!(features.max_message_bytes, 65_536);
    assert!(!features.streaming);
    let limits = r.limits.expect("limits");
    assert_eq!(limits.max_attachment_bytes, 5 * 1024 * 1024);
    assert_eq!(
        limits.max_pending_per_conversation,
        kubeclaw_coordinator::turn::control::MAX_QUEUED_PER_KEY as u32
    );
    assert_eq!(limits.outbound_buffer_frames, 256);
    assert_eq!(limits.max_inbound_text_bytes, 262_144);
    assert_eq!(limits.max_conversation_ref_bytes, 512);
    assert_eq!(r.server_version, env!("CARGO_PKG_VERSION"));
    let config: serde_json::Value = serde_json::from_str(&r.config_json).unwrap();
    assert_eq!(config, serde_json::json!({"room": "ops"}));
}

#[tokio::test]
async fn registered_advertises_the_large_ceiling_when_the_tier_is_on_and_5_mib_when_off() {
    for (ceiling, want) in [(8_388_608usize, 8_388_608u32), (5_242_880, 5_242_880)] {
        let (pool, _container) = test_pool().await;
        insert_channel(&pool, "chan-lim", "cred").await;
        let (_deps, _registry, addr) = spawn_server_configured(
            pool,
            Arc::new(FakeLlm::scripted(vec![])),
            HashMap::new(),
            None,
            move |d| d.large_attachment_max_bytes = ceiling,
        )
        .await;
        let (_tx, mut stream) = open_session_with(addr, register_msg("chan-lim"), "cred").await;
        let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
            .await
            .expect("Registered must arrive promptly")
            .unwrap()
            .expect("a frame");
        let Some(coordinator_msg::Payload::Registered(r)) = first.payload else {
            panic!("the first frame must be Registered, got {first:?}");
        };
        assert_eq!(r.limits.expect("limits").max_attachment_bytes, want, "ceiling {ceiling}");
    }
}

#[tokio::test]
async fn an_instance_with_no_config_is_registered_with_an_empty_object() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-noconf", "cred").await;
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let (_tx, mut stream) = open_session_with(addr, register_msg("chan-noconf"), "cred").await;
    let Some(coordinator_msg::Payload::Registered(r)) =
        stream.message().await.unwrap().unwrap().payload
    else {
        panic!("expected Registered");
    };
    assert_eq!(r.config_json, "{}");
}

#[tokio::test]
async fn a_non_register_first_frame_is_refused_invalid_argument_not_a_clean_close() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-first", "cred").await;
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let first = ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(test_inbound("n", Vec::new()))),
    };
    let (_tx, mut stream) = open_session_with(addr, first, "cred").await;
    let err = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .expect("must answer")
        .expect_err("a non-Register first frame must be an error status");
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    assert!(err.message().contains("first frame must be Register"));
}

#[tokio::test]
async fn a_wrong_channel_type_is_refused_failed_precondition_naming_both_types() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-type", "cred").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut msg = register_msg("chan-type");
    if let Some(channel_msg::Payload::Register(r)) = msg.payload.as_mut() {
        r.channel_type = "other".to_string();
    }
    let (_tx, mut stream) = open_session_with(addr, msg, "cred").await;
    let err = stream
        .message()
        .await
        .expect_err("a channel_type mismatch must be an error status");
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    assert!(err.message().contains("chan-type-type") && err.message().contains("other"));
    assert_eq!(
        registry.live_session_count("chan-type"),
        0,
        "a refused Register must not attach"
    );
}

/// Review Focus 3: a client written before `Registered` existed matches only the variants it knows
/// and ignores the rest; it must still complete a turn.
#[tokio::test]
async fn a_client_loop_ignoring_unknown_variants_still_completes_a_turn() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-old", "cred").await;
    link_identity_with_grants(&pool, "chan-old", "alice-native", &[]).await;
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("still works".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (_registry, addr) = spawn_server(pool, llm, HashMap::new(), None).await;
    let (tx, mut stream) = open_session_with(addr, register_msg("chan-old"), "cred").await;
    let end =
        send_inbound_and_await_end(&tx, &mut stream, test_inbound("alice-native", Vec::new()))
            .await;
    assert_eq!(end.text, "still works");
}

// ---------- OutboundStart correlation, dropped-replay End (#14, #29, #30, #44) ----------

fn one_reply(text: &str) -> FakeLlm {
    FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta(text.to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]])
}

#[tokio::test]
async fn a_replys_start_echoes_the_inbounds_key_and_native_id_with_origin_reply() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-corr", "cred").await;
    link_identity_with_grants(&pool, "chan-corr", "alice-native", &[]).await;
    let (_registry, addr) = spawn_server(pool, one_reply("hi"), HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-corr", "cred").await;

    let mut inbound = dedupe_test_inbound("conv-corr", "k-corr", vec![]);
    inbound.native_message_id = "$evt-1".to_string();
    send_in(&tx, inbound).await;
    let start = recv_start(&mut stream).await;
    assert_eq!(start.idempotency_key, "k-corr");
    assert_eq!(start.native_message_id, "$evt-1");
    assert_eq!(start.origin, OutboundOrigin::OriginReply as i32);
    assert!(
        !start.queued,
        "an idle conversation runs at once: not queued"
    );
    assert_eq!(start.conversation_ref, "conv-corr");
    let end = recv_end(&mut stream).await;
    assert_eq!(end.turn_id, start.turn_id);
    assert!(end.error.is_none());
}

#[tokio::test]
async fn a_refused_inbounds_start_still_carries_its_key_so_the_error_binds_to_it() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-refk", "cred").await;
    // No identity link needed: a signed payload on a `none` channel is refused.
    let (_registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-refk", "cred").await;
    send_in(
        &tx,
        dedupe_test_inbound("conv-refk", "k-refused", b"unexpected".to_vec()),
    )
    .await;
    let start = recv_start(&mut stream).await;
    assert_eq!(start.idempotency_key, "k-refused");
    assert_eq!(start.origin, OutboundOrigin::OriginReply as i32);
    assert!(recv_end(&mut stream).await.error.is_some());
}

#[tokio::test]
async fn a_message_waiting_behind_a_running_turn_gets_a_queued_start() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-q", "cred").await;
    link_identity_with_grants(&pool, "chan-q", "alice-native", &[]).await;
    let (llm, mut started, release) = gated();
    let (_deps, _registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-q", "cred").await;

    send_in(&tx, dedupe_test_inbound("conv-q", "q-first", vec![])).await;
    let first = recv_start(&mut stream).await;
    assert_eq!(started.recv().await, Some(1), "the first turn is running");
    send_in(&tx, dedupe_test_inbound("conv-q", "q-second", vec![])).await;
    let second = recv_start(&mut stream).await;

    assert_eq!(
        (first.idempotency_key.as_str(), first.queued),
        ("q-first", false)
    );
    assert_eq!(
        (second.idempotency_key.as_str(), second.queued),
        ("q-second", true)
    );
    assert_eq!(second.origin, OutboundOrigin::OriginReply as i32);
    release.add_permits(2);
    recv_end(&mut stream).await;
    recv_end(&mut stream).await;
}

/// A turn nobody sent an Inbound for (a scheduled or background follow-up) starts UNSOLICITED with an empty
/// key and native id, so an adapter never binds it to a waiting request.
#[tokio::test]
async fn an_unsolicited_start_has_origin_unsolicited_and_empty_correlation_fields() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-unsol", "cred").await;
    let (registry, addr) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let (_tx, mut stream) = connect_and_register(addr, "chan-unsol", "cred").await;

    let sink = kubeclaw_coordinator::channel::sink::RegistryOutboundSink::new(registry);
    use kubeclaw_coordinator::turn::OutboundSink;
    sink.bind_turn("turn-followup", "chan-unsol");
    sink.send_start("turn-followup", "conv-x").await.unwrap();

    let start = recv_start(&mut stream).await;
    assert_eq!(start.turn_id, "turn-followup");
    assert_eq!(start.origin, OutboundOrigin::OriginUnsolicited as i32);
    assert_eq!(start.idempotency_key, "");
    assert_eq!(start.native_message_id, "");
    assert!(!start.queued);
}

/// Review Focus 5: a replay arriving on a NEW session for a key the coordinator already completed gets the
/// Start + End `duplicate_delivery` pair (never silence), and the turn is not run again.
#[tokio::test]
async fn a_replay_on_a_new_session_of_a_completed_key_gets_the_pair_and_does_not_rerun() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-reconn", "cred").await;
    link_identity_with_grants(&pool, "chan-reconn", "alice-native", &[]).await;
    // One scripted reply: a re-run would exhaust the script and surface as an error End.
    let (_registry, addr) =
        spawn_server(pool.clone(), one_reply("once"), HashMap::new(), None).await;

    let (tx1, mut stream1) = connect_and_register(addr, "chan-reconn", "cred").await;
    send_in(&tx1, dedupe_test_inbound("conv-r", "k-reconn", vec![])).await;
    let s1 = recv_start(&mut stream1).await;
    let e1 = recv_end(&mut stream1).await;
    assert_eq!(
        (s1.idempotency_key.as_str(), e1.text.as_str()),
        ("k-reconn", "once")
    );
    drop(tx1);
    drop(stream1);

    let (tx2, mut stream2) = connect_and_register(addr, "chan-reconn", "cred").await;
    send_in(&tx2, dedupe_test_inbound("conv-r", "k-reconn", vec![])).await;
    expect_duplicate_pair(&mut stream2, "k-reconn").await;
    assert!(no_further_message_arrives(&mut stream2, Duration::from_secs(2)).await);
    assert_eq!(user_message_count(&pool, "chan-reconn", "conv-r").await, 1);
}

// ---------- Typed identity refusal codes (#25, Decision 18) ----------

/// Sends `token` on a fresh session of the oidc_jwt channel `chan` and returns the refusal code, asserting the turn never ran.
async fn oidc_refusal_code(addr: SocketAddr, chan: &str, token: Vec<u8>) -> (String, String) {
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
    let end = send_inbound_and_await_end(&tx, &mut stream, test_inbound("native", token)).await;
    assert!(
        end.text.is_empty(),
        "the turn must never have run: {:?}",
        end.text
    );
    let err = end.error.expect("the identity must be refused");
    (err.code, err.message)
}

#[tokio::test]
async fn identity_refusals_carry_the_expired_invalid_and_unavailable_codes() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-id-codes", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (other_private, _) = oidc_rsa_keypair();
    let (_jwks_server, verifier) =
        oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("ok".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (_registry, addr) = spawn_server(pool.clone(), llm, HashMap::new(), Some(verifier)).await;

    // Expired: validly signed, exp well past the 60 s leeway.
    let mut expired = oidc_good_claims("expired-subject");
    expired.exp = oidc_now() - 3600;
    let (code, message) = oidc_refusal_code(
        addr,
        "chan-id-codes",
        oidc_sign(&private, "kid-a", &expired).into_bytes(),
    )
    .await;
    assert_eq!(code, "identity_expired");
    assert!(!message.contains("expired-subject"), "{message}");

    // Invalid: signed by a key the JWKS does not hold, under the published kid.
    let (code, _) = oidc_refusal_code(
        addr,
        "chan-id-codes",
        oidc_sign(&other_private, "kid-a", &oidc_good_claims("forged")).into_bytes(),
    )
    .await;
    assert_eq!(code, "identity_invalid", "bad signature");

    // Invalid, not expired: an expired token signed with a forged key. The signature is checked before the claims, so an
    // attacker cannot use expiry to probe which tokens were once genuine.
    let mut forged_expired = oidc_good_claims("forged-expired");
    forged_expired.exp = oidc_now() - 3600;
    let (code, _) = oidc_refusal_code(
        addr,
        "chan-id-codes",
        oidc_sign(&other_private, "kid-a", &forged_expired).into_bytes(),
    )
    .await;
    assert_eq!(code, "identity_invalid", "expired + forged signature");

    // Invalid: wrong audience.
    let mut wrong_aud = oidc_good_claims("wrong-aud");
    wrong_aud.aud = "someone-else".to_string();
    let (code, _) = oidc_refusal_code(
        addr,
        "chan-id-codes",
        oidc_sign(&private, "kid-a", &wrong_aud).into_bytes(),
    )
    .await;
    assert_eq!(code, "identity_invalid", "wrong audience");

    // Disabled user: a valid token for an account an admin disabled is the same code as any other refused identity.
    let good = oidc_sign(&private, "kid-a", &oidc_good_claims("soon-disabled"));
    let (tx, mut stream) = connect_and_register(addr, "chan-id-codes", "cred").await;
    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        test_inbound("native", good.clone().into_bytes()),
    )
    .await;
    assert!(
        end.error.is_none(),
        "control: the active account is accepted: {:?}",
        end.error
    );
    drop(tx);
    sqlx::query(
        r#"UPDATE "user" SET status = 'disabled'
           WHERE id = (SELECT user_id FROM identity WHERE subject = 'soon-disabled')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let (code, message) = oidc_refusal_code(addr, "chan-id-codes", good.into_bytes()).await;
    assert_eq!(code, "identity_invalid", "disabled folds into invalid");
    assert!(
        !message.contains("disabled"),
        "status must not leak: {message}"
    );
}

#[tokio::test]
async fn identity_unavailable_when_no_verifier_is_configured_or_the_jwks_is_unreachable() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-id-unavail", "cred").await;
    let (private, _public) = oidc_rsa_keypair();
    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("subject")).into_bytes();

    // No OIDC verifier configured at all.
    let (_r, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![]),
        HashMap::new(),
        None,
    )
    .await;
    let (code, message) = oidc_refusal_code(addr, "chan-id-unavail", token.clone()).await;
    assert_eq!(code, "identity_unavailable", "no verifier");
    assert_eq!(
        message,
        "identity verification is temporarily unavailable; try again later"
    );

    // A verifier whose JWKS endpoint refuses connections.
    let dead = Arc::new(OidcVerifier::new(
        OIDC_ISSUER.to_string(),
        OIDC_AUDIENCE.to_string(),
        "http://127.0.0.1:1/jwks.json".to_string(),
    ));
    let (_r2, addr2) =
        spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), Some(dead)).await;
    let (code, _) = oidc_refusal_code(addr2, "chan-id-unavail", token).await;
    assert_eq!(code, "identity_unavailable", "JWKS unreachable");
}

// ---------- History rpc (issue #9) ----------

use kubeclaw_proto::channel::{HistoryRequest, HistoryResponse};

fn history_request(
    instance: Option<&str>,
    credential: Option<&str>,
    conversation: &str,
    before: &str,
    limit: u32,
) -> Request<HistoryRequest> {
    let mut req = Request::new(HistoryRequest {
        conversation_ref: conversation.to_string(),
        before: before.to_string(),
        limit,
    });
    if let Some(i) = instance {
        req.metadata_mut().insert(
            kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
            MetadataValue::try_from(i).unwrap(),
        );
    }
    if let Some(c) = credential {
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from(c).unwrap());
    }
    req
}

async fn history_client(addr: SocketAddr) -> ChannelServiceClient<tonic::transport::Channel> {
    ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
}

/// Seeds `n` alternating user/assistant rows (user text `u<i>`, assistant text `a<i>`) into `(instance, conv)`.
async fn seed_transcript(pool: &PgPool, instance: &str, conv: &str, n: usize) {
    use kubeclaw_store::conversation::{append_message, append_message_from};
    let id = kubeclaw_store::conversation::load_or_create_conversation(pool, instance, conv)
        .await
        .unwrap();
    for i in 0..n {
        append_message_from(
            pool,
            id,
            "user",
            &serde_json::json!(format!("u{i}")),
            None,
            Some("alice-native"),
        )
        .await
        .unwrap();
        append_message(
            pool,
            id,
            "assistant",
            &serde_json::json!([{"type": "text", "text": format!("a{i}")}]),
            None,
        )
        .await
        .unwrap();
    }
}

fn texts(r: &HistoryResponse) -> Vec<&str> {
    r.messages.iter().map(|m| m.text.as_str()).collect()
}

#[tokio::test]
async fn history_returns_the_transcript_oldest_first_and_pages_backwards() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-h", "cred-h").await;
    seed_transcript(&pool, "chan-h", "conv-h", 3).await; // u0 a0 u1 a1 u2 a2
    let (_r, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;

    let p1 = client
        .history(history_request(
            Some("chan-h"),
            Some("cred-h"),
            "conv-h",
            "",
            4,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        texts(&p1),
        ["u1", "a1", "u2", "a2"],
        "newest page, oldest first within it"
    );
    assert!(!p1.next_before.is_empty());
    assert_eq!(p1.messages[0].role, "user");
    assert_eq!(p1.messages[0].native_identity, "alice-native");
    assert_eq!(p1.messages[1].role, "assistant");
    assert_eq!(p1.messages[1].native_identity, "");
    assert!(p1.messages[0].ts > 1_600_000_000_000, "ts is Unix ms");

    let p2 = client
        .history(history_request(
            Some("chan-h"),
            Some("cred-h"),
            "conv-h",
            &p1.next_before,
            4,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(texts(&p2), ["u0", "a0"]);
    assert_eq!(p2.next_before, "", "no older messages remain");
}

#[tokio::test]
async fn history_excludes_tool_rows_and_tool_call_only_assistant_rows() {
    use kubeclaw_store::conversation::append_message;
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-x", "cred-x").await;
    let id = kubeclaw_store::conversation::load_or_create_conversation(&pool, "chan-x", "conv-x")
        .await
        .unwrap();
    append_message(&pool, id, "user", &serde_json::json!("question"), None)
        .await
        .unwrap();
    append_message(
        &pool,
        id,
        "assistant",
        &serde_json::json!([{"type": "tool_use", "id": "t1", "name": "n", "input": {}}]),
        None,
    )
    .await
    .unwrap();
    append_message(
        &pool,
        id,
        "tool",
        &serde_json::json!([{"type": "tool_result", "tool_use_id": "t1", "content": "SECRET-TOOL-OUTPUT"}]),
        None,
    )
    .await
    .unwrap();
    // A tool row whose content happens to be text must still never be returned: the exclusion is by role, not by shape.
    append_message(
        &pool,
        id,
        "tool",
        &serde_json::json!("SECRET-TOOL-TEXT"),
        None,
    )
    .await
    .unwrap();
    append_message(
        &pool,
        id,
        "assistant",
        &serde_json::json!([
            {"type": "text", "text": "answer"},
            {"type": "tool_use", "id": "t2", "name": "n", "input": {"k": "SECRET-ARGS"}}
        ]),
        None,
    )
    .await
    .unwrap();
    let (_r, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let r = history_client(addr)
        .await
        .history(history_request(
            Some("chan-x"),
            Some("cred-x"),
            "conv-x",
            "",
            0,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(texts(&r), ["question", "answer"]);
    assert!(!format!("{r:?}").contains("SECRET"));
}

#[tokio::test]
async fn history_of_another_instances_or_an_unknown_conversation_is_the_same_not_found() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-a", "cred-a").await;
    insert_channel(&pool, "chan-b", "cred-b").await;
    seed_transcript(&pool, "chan-b", "shared-ref", 1).await;
    let (_r, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    let cross = client
        .history(history_request(
            Some("chan-a"),
            Some("cred-a"),
            "shared-ref",
            "",
            0,
        ))
        .await
        .unwrap_err();
    let unknown = client
        .history(history_request(
            Some("chan-a"),
            Some("cred-a"),
            "nope",
            "",
            0,
        ))
        .await
        .unwrap_err();
    assert_eq!(cross.code(), tonic::Code::NotFound);
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    assert_eq!(cross.message(), unknown.message(), "no existence oracle");
    // Positive control: the owner can read it.
    let ok = client
        .history(history_request(
            Some("chan-b"),
            Some("cred-b"),
            "shared-ref",
            "",
            0,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(texts(&ok), ["u0", "a0"]);
}

#[tokio::test]
async fn history_requires_the_instance_and_a_matching_credential() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-a", "cred-a").await;
    insert_channel(&pool, "chan-b", "cred-b").await;
    seed_transcript(&pool, "chan-a", "c", 1).await;
    let (_r, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    for (label, req) in [
        (
            "wrong credential",
            history_request(Some("chan-a"), Some("nope"), "c", "", 0),
        ),
        // B's valid credential presented for A's instance.
        (
            "another instance's credential",
            history_request(Some("chan-a"), Some("cred-b"), "c", "", 0),
        ),
        (
            "no instance",
            history_request(None, Some("cred-a"), "c", "", 0),
        ),
        (
            "no credential",
            history_request(Some("chan-a"), None, "c", "", 0),
        ),
        (
            "unknown instance",
            history_request(Some("ghost"), Some("cred-a"), "c", "", 0),
        ),
    ] {
        let e = client.history(req).await.unwrap_err();
        assert_eq!(e.code(), tonic::Code::Unauthenticated, "{label}");
    }
}

#[tokio::test]
async fn history_limit_defaults_to_50_clamps_to_200_and_a_bad_cursor_is_invalid() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-l", "cred-l").await;
    seed_transcript(&pool, "chan-l", "c", 130).await; // 260 rows
    let (_r, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    let n = |limit| {
        let req = history_request(Some("chan-l"), Some("cred-l"), "c", "", limit);
        let mut c = client.clone();
        async move { c.history(req).await.unwrap().into_inner().messages.len() }
    };
    assert_eq!(n(0).await, 50);
    assert_eq!(n(7).await, 7);
    assert_eq!(n(200).await, 200);
    assert_eq!(n(100_000).await, 200, "clamped, not an error");
    let e = client
        .history(history_request(
            Some("chan-l"),
            Some("cred-l"),
            "c",
            "garbage",
            0,
        ))
        .await
        .unwrap_err();
    assert_eq!(e.code(), tonic::Code::InvalidArgument);
}

#[tokio::test]
async fn a_real_turn_is_readable_via_history_with_the_senders_native_identity() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-t", "cred-t").await;
    link_identity_with_grants(&pool, "chan-t", "alice-native", &[]).await;
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (_r, addr) = spawn_server(pool, llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-t", "cred-t").await;
    let end =
        send_inbound_and_await_end(&tx, &mut stream, test_inbound("alice-native", vec![])).await;
    assert_eq!(end.text, "hello alice");
    let r = history_client(addr)
        .await
        .history(history_request(
            Some("chan-t"),
            Some("cred-t"),
            "conv-1",
            "",
            0,
        ))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(texts(&r), ["hi there", "hello alice"]);
    assert_eq!(r.messages[0].native_identity, "alice-native");
    assert_eq!(r.messages[1].native_identity, "");
    drop(tx);
}

// ---------- DeleteConversation rpc (issue #50) ----------

use kubeclaw_coordinator::turn::control::{Admission, Denied, Entered, Owner, SlotKey};
use kubeclaw_proto::channel::DeleteConversationRequest;

fn delete_request(
    instance: Option<&str>,
    credential: Option<&str>,
    conversation: &str,
) -> Request<DeleteConversationRequest> {
    let mut req = Request::new(DeleteConversationRequest {
        conversation_ref: conversation.to_string(),
    });
    if let Some(i) = instance {
        req.metadata_mut().insert(
            kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
            MetadataValue::try_from(i).unwrap(),
        );
    }
    if let Some(c) = credential {
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from(c).unwrap());
    }
    req
}

fn slot_adm(id: &str) -> Admission {
    Admission {
        turn_id: id.to_string(),
        owner: Owner::new(
            kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL),
            "n",
        ),
        idempotency_key: None,
    }
}

async fn conversation_count(pool: &PgPool, instance: &str, conv: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind(instance)
    .bind(conv)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn delete_conversation_removes_the_transcript_and_a_second_call_is_not_found() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 2).await;
    let (_r, addr) = spawn_server(pool.clone(), FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap();
    assert_eq!(
        client
            .history(history_request(Some("chan-d"), Some("cred-d"), "room-1", "", 0))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    assert_eq!(
        client
            .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
            .await
            .unwrap_err()
            .code(),
        tonic::Code::NotFound
    );
    assert_eq!(conversation_count(&pool, "chan-d", "room-1").await, 0);
}

#[tokio::test]
async fn delete_conversation_requires_the_instance_and_a_matching_credential_and_a_ref() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 1).await;
    let (_r, addr) = spawn_server(pool.clone(), FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    for (i, c) in [
        (None, Some("cred-d")),
        (Some("chan-d"), None),
        (Some("chan-d"), Some("wrong")),
        (Some("nope"), Some("cred-d")),
    ] {
        let e = client
            .delete_conversation(delete_request(i, c, "room-1"))
            .await
            .unwrap_err();
        assert_eq!(e.code(), tonic::Code::Unauthenticated, "{i:?} {c:?}");
    }
    let e = client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), ""))
        .await
        .unwrap_err();
    assert_eq!(e.code(), tonic::Code::InvalidArgument);
    assert_eq!(
        conversation_count(&pool, "chan-d", "room-1").await,
        1,
        "nothing was erased by any refused call"
    );
}

#[tokio::test]
async fn deleting_another_instances_or_an_unknown_conversation_is_the_same_not_found_and_touches_nothing() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-a", "cred-a").await;
    insert_channel(&pool, "chan-b", "cred-b").await;
    seed_transcript(&pool, "chan-b", "shared-ref", 1).await;
    let (_r, addr) = spawn_server(pool.clone(), FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    let cross = client
        .delete_conversation(delete_request(Some("chan-a"), Some("cred-a"), "shared-ref"))
        .await
        .unwrap_err();
    let unknown = client
        .delete_conversation(delete_request(Some("chan-a"), Some("cred-a"), "nope"))
        .await
        .unwrap_err();
    assert_eq!(cross.code(), tonic::Code::NotFound);
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    assert_eq!(cross.message(), unknown.message(), "no existence oracle");
    assert_eq!(conversation_count(&pool, "chan-b", "shared-ref").await, 1);
    // Positive control: the owner can delete it.
    client
        .delete_conversation(delete_request(Some("chan-b"), Some("cred-b"), "shared-ref"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_running_turn_is_cancelled_and_the_delete_proceeds_once_it_releases_the_slot() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 1).await;
    let (deps, _r, addr) =
        spawn_server_with(pool.clone(), Arc::new(FakeLlm::scripted(vec![])), HashMap::new(), None).await;
    let key = SlotKey::new("chan-d", "room-1");
    let Entered::Running(guard) = deps.turn_control.enter(key, slot_adm("t-running")) else {
        panic!("idle key")
    };
    let token = deps.turn_control.running_token("t-running").unwrap();
    let observed = tokio::spawn(async move {
        token.cancelled().await; // run_turn's race observes the cancel ...
        tokio::time::sleep(Duration::from_millis(150)).await; // ... winds the turn down ...
        drop(guard); // ... and releases the slot
    });
    let mut client = history_client(addr).await;
    client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap();
    observed.await.unwrap();
    assert_eq!(conversation_count(&pool, "chan-d", "room-1").await, 0);
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM authz_audit WHERE reason LIKE 'conversation erased by channel instance chan-d:%'"
        )
        .fetch_one(&pool)
        .await
        .unwrap(),
        1
    );
}

#[tokio::test]
async fn a_queued_message_is_cancelled_and_does_not_recreate_the_conversation() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 1).await;
    let (deps, _r, addr) =
        spawn_server_with(pool.clone(), Arc::new(FakeLlm::scripted(vec![])), HashMap::new(), None).await;
    let key = SlotKey::new("chan-d", "room-1");
    let Entered::Running(guard) = deps.turn_control.enter(key.clone(), slot_adm("t-running")) else {
        panic!()
    };
    let token = deps.turn_control.running_token("t-running").unwrap();
    let Entered::Queued(waiter) = deps.turn_control.enter(key, slot_adm("t-queued")) else {
        panic!("busy key must queue")
    };
    tokio::spawn(async move {
        token.cancelled().await;
        drop(guard);
    });
    let mut client = history_client(addr).await;
    client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap();
    // The queued message was told it was cancelled; it never gets the slot, so it can never call
    // load_or_create_conversation.
    assert!(
        matches!(waiter.wait().await, Err(Denied::Cancelled(Canceller::Channel(i))) if i == "chan-d")
    );
    assert_eq!(
        conversation_count(&pool, "chan-d", "room-1").await,
        0,
        "no resurrection"
    );
}

#[tokio::test]
async fn a_slot_that_never_frees_aborts_the_delete_and_erases_nothing() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 1).await;
    let (deps, _r, addr) = spawn_server_service_configured(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        HashMap::new(),
        None,
        |_| {},
        |svc| svc.with_delete_busy_wait(Duration::from_millis(300)),
    )
    .await;
    let Entered::Running(_stuck) = deps
        .turn_control
        .enter(SlotKey::new("chan-d", "room-1"), slot_adm("t-stuck"))
    else {
        panic!()
    };
    let mut client = history_client(addr).await;
    let e = client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap_err();
    assert_eq!(e.code(), tonic::Code::Aborted);
    assert_eq!(e.message(), "conversation busy, retry");
    assert_eq!(conversation_count(&pool, "chan-d", "room-1").await, 1);
}

#[tokio::test]
async fn an_inbound_after_the_delete_creates_a_fresh_conversation_with_an_empty_history() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    seed_transcript(&pool, "chan-d", "room-1", 2).await;
    let old: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM conversation WHERE conversation_ref = 'room-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    let (_r, addr) = spawn_server(pool.clone(), FakeLlm::scripted(vec![]), HashMap::new(), None).await;
    let mut client = history_client(addr).await;
    client
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap();
    seed_transcript(&pool, "chan-d", "room-1", 1).await; // what the first inbound after the delete does: load_or_create + append
    let fresh: uuid::Uuid =
        sqlx::query_scalar("SELECT id FROM conversation WHERE conversation_ref = 'room-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_ne!(old, fresh);
    let h = client
        .history(history_request(Some("chan-d"), Some("cred-d"), "room-1", "", 0))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(
        texts(&h),
        ["u0", "a0"],
        "only the new exchange; nothing from before the delete"
    );
}

/// Real frames: a running turn and a queued one are both ended `turn_cancelled` by a delete, nothing recreates the
/// conversation, and each cancel is audited as a channel cancel (principal NULL, verb invoke, reason names the instance).
#[tokio::test]
async fn a_running_and_a_queued_inbound_frame_get_turn_cancelled_when_their_conversation_is_deleted() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-d", "cred-d").await;
    link_identity_with_grants(&pool, "chan-d", "alice-native", &[]).await;
    let (llm, mut started, _release) = gated();
    let (deps, _r, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-d", "cred-d").await;
    let mut turn_ids = Vec::new();
    for k in ["m1", "m2"] {
        send_in(&tx, inbound_from("alice-native", "room-1", k)).await;
        turn_ids.push(recv_start(&mut stream).await.turn_id);
        if k == "m1" {
            assert_eq!(started.recv().await, Some(1), "m1 is inside the LLM call");
        }
    }
    assert_eq!(deps.turn_control.snapshot().len(), 2, "m1 running, m2 queued");
    history_client(addr)
        .await
        .delete_conversation(delete_request(Some("chan-d"), Some("cred-d"), "room-1"))
        .await
        .unwrap();
    let (_, ends) = collect(&mut stream, 0, 2).await;
    for id in &turn_ids {
        let end = ends.iter().find(|e| &e.turn_id == id).expect("an End per turn");
        assert_eq!(coded(end).0, TURN_CANCELLED_CODE);
    }
    assert_eq!(conversation_count(&pool, "chan-d", "room-1").await, 0);
    for id in &turn_ids {
        let rows: Vec<(Option<uuid::Uuid>, String, String)> = sqlx::query_as(
            "SELECT principal, verb, reason FROM authz_audit WHERE turn_id = $1 AND reason LIKE 'turn cancelled%'",
        )
        .bind(id)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(rows.len(), 1, "one cancel audit row for {id}");
        assert_eq!(rows[0].0, None, "a channel cancel has no principal");
        assert_eq!(rows[0].1, "invoke");
        assert_eq!(
            rows[0].2,
            "turn cancelled by channel chan-d (conversation deleted)"
        );
    }
    drop(tx);
}

// ---------- #4: per-channel-instance OIDC override ----------

const OVERRIDE_AUDIENCE: &str = "tenant-b-client";

async fn set_instance_oidc(pool: &PgPool, id: &str, jwks_url: &str) {
    sqlx::query("UPDATE channel_instance SET oidc = $2 WHERE id = $1")
        .bind(id)
        .bind(serde_json::json!({
            "issuer": OIDC_ISSUER,
            "audience": OVERRIDE_AUDIENCE,
            "jwks_url": jwks_url,
        }))
        .execute(pool)
        .await
        .expect("set oidc override");
}

/// An instance with an `oidc` override verifies tokens against ITS audience
/// and refuses an install-wide-audience token; an instance without one still
/// uses the install-wide verifier (and refuses the override audience).
#[tokio::test]
async fn an_instance_oidc_override_replaces_the_install_wide_verifier_for_that_instance_only() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-override", "cred").await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-default", "cred2").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks_server, install_wide) =
        oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    set_instance_oidc(
        &pool,
        "chan-override",
        &format!("{}{}", jwks_server.uri(), OIDC_JWKS_PATH),
    )
    .await;

    let (_registry, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![
            vec![
                kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello verified".to_string()),
                kubeclaw_coordinator::llm::StreamEvent::End {
                    stop_reason: "end_turn".to_string(),
                },
            ],
            vec![
                kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello verified".to_string()),
                kubeclaw_coordinator::llm::StreamEvent::End {
                    stop_reason: "end_turn".to_string(),
                },
            ],
        ]),
        HashMap::new(),
        Some(install_wide),
    )
    .await;

    let install_token = oidc_sign(&private, "kid-a", &oidc_good_claims("sub-install"));
    let mut override_claims = oidc_good_claims("sub-override");
    override_claims.aud = OVERRIDE_AUDIENCE.to_string();
    let override_token = oidc_sign(&private, "kid-a", &override_claims);

    // Override instance: its own audience works (positive control) ...
    let (tx, mut stream) = connect_and_register(addr, "chan-override", "cred").await;
    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        test_inbound("n", override_token.clone().into_bytes()),
    )
    .await;
    assert!(
        end.error.is_none(),
        "override token on override instance: {:?}",
        end.error
    );
    // ... the install-wide audience is refused.
    let end = send_inbound_and_await_end(
        &tx,
        &mut stream,
        test_inbound("n", install_token.clone().into_bytes()),
    )
    .await;
    assert!(
        end.error.is_some(),
        "an install-wide-audience token must be refused on an instance with its own oidc override"
    );

    // Instance without an override: install-wide works, override audience refused.
    let (tx2, mut stream2) = connect_and_register(addr, "chan-default", "cred2").await;
    let end = send_inbound_and_await_end(
        &tx2,
        &mut stream2,
        test_inbound("n", install_token.into_bytes()),
    )
    .await;
    assert!(
        end.error.is_none(),
        "install-wide token, no override: {:?}",
        end.error
    );
    let end = send_inbound_and_await_end(
        &tx2,
        &mut stream2,
        test_inbound("n", override_token.into_bytes()),
    )
    .await;
    assert!(
        end.error.is_some(),
        "the override audience must not be accepted by an instance without that override"
    );
}

/// A stored override that is malformed (bypassing the PUT schema) fails closed
/// at turn time: it must NOT fall back to the install-wide verifier, even
/// though that verifier would accept the token.
#[tokio::test]
async fn a_malformed_stored_oidc_override_fails_closed_and_does_not_fall_back() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-bad-override", "cred").await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-ok", "cred2").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, install_wide) =
        oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    sqlx::query(
        "UPDATE channel_instance SET oidc = '{\"issuer\":\"https://x\"}'::jsonb WHERE id = 'chan-bad-override'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let ok_script = || {
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("hi".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]
    };
    let (_r, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![ok_script(), ok_script()]),
        HashMap::new(),
        Some(install_wide),
    )
    .await;
    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("sub-bad"));

    // Positive control: the same token on an instance without an override works.
    let (tx2, mut s2) = connect_and_register(addr, "chan-ok", "cred2").await;
    let end =
        send_inbound_and_await_end(&tx2, &mut s2, test_inbound("n", token.clone().into_bytes()))
            .await;
    assert!(end.error.is_none(), "{:?}", end.error);

    let (tx, mut s) = connect_and_register(addr, "chan-bad-override", "cred").await;
    let end = send_inbound_and_await_end(&tx, &mut s, test_inbound("n", token.into_bytes())).await;
    assert!(
        end.error.is_some(),
        "a malformed override must refuse the turn"
    );
    assert_eq!(
        end.error.unwrap().code,
        "identity_unavailable",
        "a malformed stored override is an operator-side fault"
    );
}

/// A stored per-instance override whose audience equals the admin OIDC audience (e.g. written before the admin
/// audience was configured) must fail closed -- `identity_unavailable` -- rather than verify a token that would
/// also be a valid admin login. Positive control: the same override works when the admin audience differs.
#[tokio::test]
async fn an_override_with_the_admin_audience_fails_closed() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-adm-aud", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks_server, _v) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let real = format!("{}{}", jwks_server.uri(), OIDC_JWKS_PATH);
    sqlx::query("UPDATE channel_instance SET oidc = $2 WHERE id = $1")
        .bind("chan-adm-aud")
        .bind(serde_json::json!({"issuer": OIDC_ISSUER, "audience": "tenant-admin-aud", "jwks_url": real}))
        .execute(&pool)
        .await
        .unwrap();
    let script = || {
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("hi".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]
    };
    let mut claims = oidc_good_claims("sub-adm-aud");
    claims.aud = "tenant-admin-aud".to_string();
    let token = oidc_sign(&private, "kid-a", &claims);

    // Positive control: the admin audience is something else, so the override verifies.
    let (_deps, _r, addr) = spawn_server_configured(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![script()])),
        HashMap::new(),
        None,
        |d| d.admin_oidc_audience = Some("some-other-admin-aud".to_string()),
    )
    .await;
    let (tx, mut s) = connect_and_register(addr, "chan-adm-aud", "cred").await;
    let end =
        send_inbound_and_await_end(&tx, &mut s, test_inbound("n", token.clone().into_bytes()))
            .await;
    assert!(end.error.is_none(), "control must verify: {:?}", end.error);

    // The admin audience equals the override's: refused, never verified.
    let (_deps, _r, addr) = spawn_server_configured(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![script()])),
        HashMap::new(),
        None,
        |d| d.admin_oidc_audience = Some("tenant-admin-aud".to_string()),
    )
    .await;
    let (tx, mut s) = connect_and_register(addr, "chan-adm-aud", "cred").await;
    let end = send_inbound_and_await_end(&tx, &mut s, test_inbound("n", token.into_bytes())).await;
    assert_eq!(
        end.error.expect("must refuse").code,
        "identity_unavailable",
        "an override carrying the admin audience is an operator-side fault"
    );
}

/// A per-instance override's JWKS endpoint that answers 302 is NOT followed: the
/// turn fails closed even though the redirect target serves a valid JWKS.
/// (Positive control: the same JWKS served directly verifies.)
#[tokio::test]
async fn an_instance_override_jwks_redirect_is_not_followed() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-redir", "cred").await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-direct", "cred2").await;
    let (private, public) = oidc_rsa_keypair();
    let (jwks_server, _v) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let real = format!("{}{}", jwks_server.uri(), OIDC_JWKS_PATH);
    let redirector = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/redir.json"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", real.as_str()))
        .mount(&redirector)
        .await;
    // A unique audience keeps this test's cached verifiers distinct from other tests': the
    // process-wide cache is keyed by (issuer, audience, jwks_url) and mock ports get reused.
    // Two instances may not share an override issuer, so only one of them carries an override at a time.
    let set_override = |id: &'static str, url: String| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE channel_instance SET oidc = $2 WHERE id = $1")
                .bind(id)
                .bind(serde_json::json!({"issuer": OIDC_ISSUER, "audience": "tenant-redir", "jwks_url": url}))
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    set_override("chan-direct", real.clone()).await;
    let script = || {
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("hi".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ]
    };
    let (_r, addr) = spawn_server(
        pool.clone(),
        FakeLlm::scripted(vec![script(), script()]),
        HashMap::new(),
        None,
    )
    .await;
    let mut claims = oidc_good_claims("sub-redir");
    claims.aud = "tenant-redir".to_string();
    let token = oidc_sign(&private, "kid-a", &claims);

    let (tx2, mut s2) = connect_and_register(addr, "chan-direct", "cred2").await;
    let end =
        send_inbound_and_await_end(&tx2, &mut s2, test_inbound("n", token.clone().into_bytes()))
            .await;
    assert!(
        end.error.is_none(),
        "direct JWKS must verify: {:?}",
        end.error
    );

    sqlx::query("UPDATE channel_instance SET oidc = NULL WHERE id = 'chan-direct'")
        .execute(&pool)
        .await
        .unwrap();
    set_override("chan-redir", format!("{}/redir.json", redirector.uri())).await;
    let (tx, mut s) = connect_and_register(addr, "chan-redir", "cred").await;
    let end = send_inbound_and_await_end(&tx, &mut s, test_inbound("n", token.into_bytes())).await;
    assert!(
        end.error.is_some(),
        "a redirected JWKS must not be followed"
    );
    assert_eq!(
        end.error.unwrap().code,
        "identity_unavailable",
        "a refused redirect is a JWKS fetch failure, not the token's fault"
    );
}

async fn disable(pool: &PgPool, user: uuid::Uuid) {
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(pool)
        .await
        .expect("disable user");
}

/// S1.0: a disabled linked principal is refused on a `none` channel, and the model is never called. A control turn
/// first proves the same linked identity runs while active.
#[tokio::test]
async fn a_disabled_linked_principal_is_refused_on_a_none_channel() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-dis-none", "cred").await;
    let user = link_identity_with_grants(&pool, "chan-dis-none", "u-dis", &[]).await;
    let llm = FakeLlm::scripted(vec![
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("MODEL REPLY".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ];
        2
    ]);
    let llm = Arc::new(llm);
    let (_deps, _registry, addr) =
        spawn_server_with(pool.clone(), llm.clone(), HashMap::new(), None).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-dis-none", "cred").await;
    let first = send_inbound_and_await_end(&tx, &mut stream, test_inbound("u-dis", Vec::new())).await;
    assert!(first.error.is_none(), "control: an active linked principal runs: {:?}", first.error);
    assert_eq!(first.text, "MODEL REPLY");
    let after_control = llm.requests().len();
    disable(&pool, user).await;
    let mut again = test_inbound("u-dis", Vec::new());
    again.idempotency_key = "k2".into();
    let end = send_inbound_and_await_end(&tx, &mut stream, again).await;
    let refusal = end.error.as_ref().expect("a disabled principal must be refused");
    assert_eq!(refusal.code, "turn_error", "run_turn_body's PrincipalDisabled refusal code");
    assert_eq!(refusal.message, kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE);
    assert!(end.text.is_empty(), "the model must not have run");
    assert_eq!(llm.requests().len(), after_control, "the model saw nothing beyond the control turn");
}

/// S1.0: a disabled `oidc_jwt` principal is refused with `identity_invalid` (channel/mod.rs "resolved principal is disabled").
/// It is refused twice over: channel/mod.rs's early `identity_invalid` check (the code asserted here) fires first, and
/// turn/mod.rs `run_turn_body`'s status check (`PrincipalDisabled`) would refuse it again if the first were bypassed.
#[tokio::test]
async fn a_disabled_oidc_principal_is_refused_with_identity_invalid() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_oidc_jwt(&pool, "chan-dis-oidc", "cred").await;
    let (private, public) = oidc_rsa_keypair();
    let (_jwks, verifier) = oidc_verifier_with_jwks(vec![oidc_jwk_json("kid-a", &public)]).await;
    let llm = FakeLlm::scripted(vec![
        vec![
            kubeclaw_coordinator::llm::StreamEvent::TextDelta("MODEL REPLY".to_string()),
            kubeclaw_coordinator::llm::StreamEvent::End {
                stop_reason: "end_turn".to_string(),
            },
        ];
        2
    ]);
    let llm = Arc::new(llm);
    let (_deps, _registry, addr) =
        spawn_server_with(pool.clone(), llm.clone(), HashMap::new(), Some(verifier)).await;
    let (tx, mut stream) = connect_and_register(addr, "chan-dis-oidc", "cred").await;
    let token = oidc_sign(&private, "kid-a", &oidc_good_claims("dis-sub"));
    let first = send_inbound_and_await_end(&tx, &mut stream, test_inbound("x", token.into_bytes())).await;
    assert!(first.error.is_none(), "control: first turn runs: {:?}", first.error);
    let uid: uuid::Uuid = sqlx::query_scalar("SELECT user_id FROM identity WHERE subject = 'dis-sub'")
        .fetch_one(&pool)
        .await
        .unwrap();
    let after_control = llm.requests().len();
    disable(&pool, uid).await;
    let mut again = test_inbound("x", oidc_sign(&private, "kid-a", &oidc_good_claims("dis-sub")).into_bytes());
    again.idempotency_key = "k2".into();
    let end = send_inbound_and_await_end(&tx, &mut stream, again).await;
    assert_eq!(end.error.as_ref().map(|e| e.code.as_str()), Some("identity_invalid"));
    assert!(end.text.is_empty());
    assert_eq!(llm.requests().len(), after_control, "the model saw nothing beyond the control turn");
}
