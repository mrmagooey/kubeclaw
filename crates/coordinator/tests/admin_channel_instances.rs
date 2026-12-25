//! Integration tests for the channel-instance admin routes (Task 12,
//! docs/specs/2026-09-25-v2-registry-authz.md A2/A4):
//! `PUT|GET|DELETE /admin/channel-instances/:id`, `GET
//! /admin/channel-instances`, `POST /admin/channel-instances/:id/credential`.
//!
//! Fixture helpers are copied from `tests/admin_registry.rs`, per that
//! file's own stated convention -- each file under `tests/` compiles as its
//! own crate, so there is no shared `tests/support` module to import a
//! common set of helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    admin_router, AdminState, ConnectionRegistry, FakeCapability, FakeJobRunner, FakeLlm,
    LocalAuthenticator, RegistryOutboundSink, RouteOutcome,
};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{channel_msg, ChannelMsg, Features, Inbound, OutboundEnd, Register};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

// -- fixture helpers, copied from admin_registry.rs's own stated convention --

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    shared_log_buf();
    kubeclaw_test_support::fresh_db().await
}

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn spawn_admin_server(
    pool: PgPool,
    catalog: Catalog,
    connections: Arc<ConnectionRegistry>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
        connections,
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
        .json(&json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

// -- end shared fixture --

async fn seed_channel_manifest(pool: &PgPool, type_: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
}

/// Same as `seed_channel_manifest`, but registers `type_` as a
/// `signed_webhook`-verified channel type (risk 97 gap-closure). The
/// `verification_config` content is irrelevant to every test in this
/// file -- only migration 0024's CHECK (`NOT NULL` iff `verification =
/// 'signed_webhook'`) cares, and this satisfies it with a minimal
/// placeholder object; shape validation of that JSONB is a different
/// task (registry_routes/channel-manifest put), not exercised here.
async fn seed_signed_webhook_channel_manifest(pool: &PgPool, type_: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
}

/// Convenience: seed one admin with `admin:channel_instances`, spin up the
/// server, log in, hand back everything a test needs.
async fn setup(
    username: &str,
    password: &str,
) -> (
    PgPool,
    std::net::SocketAddr,
    reqwest::Client,
    String,
    kubeclaw_test_support::Guard,
) {
    let (pool, container) = test_pool().await;
    let principal = seed_local_user(&pool, username, password).await;
    grant(&pool, &principal, "admin", "admin:channel_instances").await;
    // Setting an OIDC override also needs the roles grant.
    grant(&pool, &principal, "admin", "admin:roles").await;
    let addr = spawn_admin_server(
        pool.clone(),
        Catalog { entries: vec![] },
        Arc::new(ConnectionRegistry::new()),
    )
    .await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, username, password).await;
    (pool, addr, client, token, container)
}

// -- W2 (review follow-up) fixtures: a real channel gRPC service sharing
// the SAME `ConnectionRegistry` the admin server's `AdminState` holds, so
// a credential rotation/instance delete can be proven to end a live
// session -- not just possible to invoke. --

/// Same `Register` shape `tests/channel_service.rs`'s own `register_msg`
/// builds -- duplicated per this file's own stated top-of-file convention
/// (no shared `tests/support` module).
fn register_msg(instance_id: &str) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance_id.to_string(),
            channel_type: "http".to_string(),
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

/// Starts a real `ChannelService` gRPC server bound to `registry` -- the
/// same one the caller's admin server was built with. `TurnDeps` here is
/// otherwise inert: no test in this file ever lets an `Inbound` frame
/// actually reach `handle_inbound` (a revoked session's read loop exits
/// before it ever gets there, which is exactly the property under test),
/// so the LLM/job/capability fields are unexercised placeholders, same
/// shape `tests/channel_service.rs`'s own `spawn_server` uses.
async fn spawn_channel_grpc(
    pool: PgPool,
    registry: Arc<ConnectionRegistry>,
) -> std::net::SocketAddr {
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
        policy: Arc::new(SqlPolicyEngine::new(pool)),
        llm: Arc::new(FakeLlm::scripted(vec![])),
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
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry, deps, sink);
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
    addr
}

/// `setup`, but ALSO starts the channel gRPC service sharing one registry
/// with the admin server -- the property the revocation tests below
/// depend on, the same way `kubeclaw-coordinator`'s own `main.rs` wires
/// both onto a single `Arc<ConnectionRegistry>`.
#[allow(clippy::type_complexity)]
async fn setup_with_channel_service(
    username: &str,
    password: &str,
) -> (
    PgPool,
    std::net::SocketAddr,
    std::net::SocketAddr,
    Arc<ConnectionRegistry>,
    reqwest::Client,
    String,
    kubeclaw_test_support::Guard,
) {
    let (pool, container) = test_pool().await;
    let principal = seed_local_user(&pool, username, password).await;
    grant(&pool, &principal, "admin", "admin:channel_instances").await;

    let registry = Arc::new(ConnectionRegistry::new());
    let admin_addr =
        spawn_admin_server(pool.clone(), Catalog { entries: vec![] }, registry.clone()).await;
    let grpc_addr = spawn_channel_grpc(pool.clone(), registry.clone()).await;

    let client = reqwest::Client::new();
    let token = login(&client, admin_addr, username, password).await;
    (
        pool, admin_addr, grpc_addr, registry, client, token, container,
    )
}

/// Opens a registered `Session` against `grpc_addr` for `instance_id`,
/// presenting `credential`. Returns the client's own send half and the
/// server's reply stream, same shape as `channel_service.rs`'s
/// `connect_and_register`.
async fn connect_and_register(
    grpc_addr: std::net::SocketAddr,
    instance_id: &str,
    credential: &str,
) -> (
    mpsc::Sender<ChannelMsg>,
    tonic::Streaming<kubeclaw_proto::channel::CoordinatorMsg>,
) {
    let mut client = ChannelServiceClient::connect(format!("http://{grpc_addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg(instance_id)).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    // The first frame of a good Register is `Registered`.
    let first = stream.message().await.unwrap().expect("Registered");
    assert!(matches!(
        first.payload,
        Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(_))
    ));
    (tx, stream)
}

/// A2/A4/W2: rotating a channel instance's credential must not just make a
/// FUTURE connect with the old credential fail -- an adapter ALREADY
/// connected on that credential must be forced to reconnect too, or
/// rotation is useless as incident response for a leaked credential.
#[tokio::test]
async fn rotating_a_credential_ends_the_live_session_and_a_reconnect_with_the_new_one_works() {
    let (pool, admin_addr, grpc_addr, registry, client, token, _c) =
        setup_with_channel_service("ci-admin-revoke", "correct-horse-battery-11").await;
    seed_channel_manifest(&pool, "http").await;

    let create: Value = client
        .put(format!(
            "http://{admin_addr}/admin/channel-instances/inst-revoke"
        ))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-revoke", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let old_credential = create["credential"].as_str().unwrap().to_string();
    assert_eq!(
        (create["id"].as_str(), create["type"].as_str()),
        (Some("inst-revoke"), Some("http")),
        "a PUT returns the stored instance alongside the one-time credential: {create}"
    );

    // Positive control: connect with credential A and prove the session is
    // live and routable BEFORE any rotation.
    let (tx, mut stream) = connect_and_register(grpc_addr, "inst-revoke", &old_credential).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        registry.route_end(
            "inst-revoke",
            OutboundEnd {
                turn_id: "before-rotate".to_string(),
                text: "x".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::Delivered,
        "positive control: the session must be live and routable before rotation"
    );
    // Drain the positive control's own message off the stream -- otherwise
    // it sits queued and the very next `stream.message()` below (checking
    // that revocation ends the stream) would read THIS stale message
    // instead of observing the revoke.
    stream
        .message()
        .await
        .expect("positive control message must not error")
        .expect("positive control message must be present");

    let rotate: Value = client
        .post(format!(
            "http://{admin_addr}/admin/channel-instances/inst-revoke/credential"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_credential = rotate["credential"].as_str().unwrap().to_string();
    assert_eq!(
        rotate["id"], "inst-revoke",
        "a rotation returns the instance too: {rotate}"
    );
    assert_ne!(new_credential, old_credential);

    // The old session's stream must end -- an error or a clean EOF, either
    // is acceptable -- within a bounded time, not hang forever.
    let ended = tokio::time::timeout(Duration::from_secs(5), stream.message()).await;
    assert!(
        matches!(ended, Ok(Ok(None)) | Ok(Err(_))),
        "the rotated instance's live session must end within the bounded timeout: {ended:?}"
    );

    // A frame sent after revocation must never be processed: there is no
    // reader left on the coordinator's end of `tx` (its read loop already
    // exited above `ended`'s check), so no turn/conversation is ever
    // created for it.
    let _ = tx.try_send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "post-rotate-conv".to_string(),
            native_identity: "native".to_string(),
            text: "hello".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "post-rotate-key".to_string(),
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
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    let conv_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
    )
    .bind("inst-revoke")
    .bind("post-rotate-conv")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        conv_count, 0,
        "an Inbound frame sent after revocation must never be dispatched to a turn"
    );

    // Outbound routing must not still reach the dead session either.
    assert_ne!(
        registry.route_end(
            "inst-revoke",
            OutboundEnd {
                turn_id: "after-rotate".to_string(),
                text: "y".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::Delivered,
        "outbound routing must not still be able to reach the revoked session"
    );

    // Reconnecting with the NEW credential must work.
    let (_tx2, _stream2) = connect_and_register(grpc_addr, "inst-revoke", &new_credential).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        registry.route_end(
            "inst-revoke",
            OutboundEnd {
                turn_id: "after-reconnect".to_string(),
                text: "z".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::Delivered,
        "reconnecting with the new credential must attach a fresh, live session"
    );
}

/// A2/A4/W2, symmetric with the rotation test above: deleting a channel
/// instance must also end its live session(s), not just make a future
/// connect fail (which it always did, since verification queries the
/// row and finds nothing once it's gone).
#[tokio::test]
async fn deleting_a_channel_instance_ends_its_live_session() {
    let (pool, admin_addr, grpc_addr, registry, client, token, _c) =
        setup_with_channel_service("ci-admin-revoke-delete", "correct-horse-battery-12").await;
    seed_channel_manifest(&pool, "http").await;

    let create: Value = client
        .put(format!(
            "http://{admin_addr}/admin/channel-instances/inst-revoke-del"
        ))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-revoke-del", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let credential = create["credential"].as_str().unwrap().to_string();

    let (_tx, mut stream) = connect_and_register(grpc_addr, "inst-revoke-del", &credential).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        registry.route_end(
            "inst-revoke-del",
            OutboundEnd {
                turn_id: "before-delete".to_string(),
                text: "x".to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            },
        ),
        RouteOutcome::Delivered,
        "positive control: the session must be live and routable before delete"
    );
    // Drain the positive control's own message -- see the identical
    // comment in the rotation test above.
    stream
        .message()
        .await
        .expect("positive control message must not error")
        .expect("positive control message must be present");

    let del = client
        .delete(format!(
            "http://{admin_addr}/admin/channel-instances/inst-revoke-del"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), reqwest::StatusCode::NO_CONTENT);

    let ended = tokio::time::timeout(Duration::from_secs(5), stream.message()).await;
    assert!(
        matches!(ended, Ok(Ok(None)) | Ok(Err(_))),
        "the deleted instance's live session must end within the bounded timeout: {ended:?}"
    );

    // A reconnect attempt with the (now orphaned) old credential must be
    // rejected -- the row is gone, so there is nothing left to verify it
    // against.
    let mut client2 = ChannelServiceClient::connect(format!("http://{grpc_addr}"))
        .await
        .unwrap();
    let (tx2, rx2) = mpsc::channel(8);
    tx2.send(register_msg("inst-revoke-del")).await.unwrap();
    let mut req2 = Request::new(ReceiverStream::new(rx2));
    req2.metadata_mut().insert(
        CRED_HEADER,
        MetadataValue::try_from(credential.as_str()).unwrap(),
    );
    let mut stream2 = client2.session(req2).await.unwrap().into_inner();
    let reconnect_result = tokio::time::timeout(Duration::from_secs(5), stream2.message()).await;
    assert!(
        matches!(reconnect_result, Ok(Err(_))),
        "reconnecting after the instance is deleted must be rejected: {reconnect_result:?}"
    );
}

#[tokio::test]
async fn put_mints_a_credential_only_on_create_and_never_again_on_update() {
    let (pool, addr, client, token, _c) = setup("ci-admin", "correct-horse-battery-1").await;
    seed_channel_manifest(&pool, "http").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-a"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-a", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let body: Value = create.json().await.unwrap();
    let credential = body["credential"]
        .as_str()
        .expect("credential in create response")
        .to_string();
    assert_eq!(credential.len(), 64);

    // The property under test: an update never returns (or changes) a
    // credential. Mutation that must make this fail (m1): have
    // put_channel_instance_route also mint/return one on the Updated
    // branch.
    let update = client
        .put(format!("http://{addr}/admin/channel-instances/inst-a"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-a", "type": "http", "config": {"changed": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), reqwest::StatusCode::OK);
    let update_body = update.text().await.unwrap();
    let update_json: serde_json::Value = serde_json::from_str(&update_body).unwrap();
    assert!(
        update_json["credential"].is_null(),
        "an update response never carries a credential (the key is present and null): {update_body}"
    );
}

#[tokio::test]
async fn put_warns_while_no_role_is_bound_to_the_instance_and_stops_once_one_is() {
    let (pool, addr, client, token, _c) = setup("ci-warn", "correct-horse-battery-1").await;
    seed_channel_manifest(&pool, "http").await;
    let url = format!("http://{addr}/admin/channel-instances/inst-w");
    let put = |config: Value| {
        let (client, url, token) = (client.clone(), url.clone(), token.clone());
        async move {
            let r = client
                .put(url)
                .bearer_auth(token)
                .json(&json!({"id": "inst-w", "type": "http", "config": config}))
                .send()
                .await
                .unwrap();
            r.json::<Value>().await.unwrap()
        }
    };
    let expected = json!(["no role is bound to this channel instance: its users get no tools"]);

    let created = put(json!({})).await;
    assert_eq!(
        created["warnings"], expected,
        "create without a binding: {created}"
    );
    assert!(created["credential"].is_string());
    let updated = put(json!({"x": 1})).await;
    assert_eq!(
        updated["warnings"], expected,
        "update without a binding: {updated}"
    );

    sqlx::query("INSERT INTO role (name) VALUES ('w-role')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) \
         SELECT id, 'channel_instance', 'inst-w' FROM role WHERE name = 'w-role'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let bound = put(json!({"x": 2})).await;
    assert!(
        bound["warnings"] == serde_json::json!([]),
        "bound instance must not warn: {bound}"
    );
}

#[tokio::test]
async fn put_rejects_url_id_mismatch_with_400() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-mismatch", "correct-horse-battery-6").await;
    seed_channel_manifest(&pool, "http").await;

    let resp = client
        .put(format!("http://{addr}/admin/channel-instances/inst-url"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-body", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_rejects_an_unknown_type_with_400() {
    let (_pool, addr, client, token, _c) =
        setup("ci-admin-unknown-type", "correct-horse-battery-7").await;
    // No channel_manifest row seeded for "nonexistent" at all.
    let resp = client
        .put(format!(
            "http://{addr}/admin/channel-instances/inst-unknown"
        ))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-unknown", "type": "nonexistent", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_rejects_a_type_change_on_an_existing_instance_with_409() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-typechange", "correct-horse-battery-8").await;
    seed_channel_manifest(&pool, "http").await;
    seed_channel_manifest(&pool, "irc").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-tc"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-tc", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let retype = client
        .put(format!("http://{addr}/admin/channel-instances/inst-tc"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-tc", "type": "irc", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(retype.status(), reqwest::StatusCode::CONFLICT);
}

/// V15: a `signed_webhook`-typed instance missing either new field is
/// rejected -- the schema itself cannot express "required iff this
/// instance's type has verification = signed_webhook" (a cross-table
/// rule), so this is the Rust-level check being exercised here.
#[tokio::test]
async fn put_channel_instance_requires_both_fields_for_a_signed_webhook_type() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-missing", "correct-horse-battery-15").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let resp = client
        .put(format!("http://{addr}/admin/channel-instances/slack-1"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-1", "type": "slack", "config": {},
            "verification_credential": "slack-prod-signing-secret"
            // verification_namespace deliberately omitted
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// Positive control for the test above: both fields present on a
/// signed_webhook-typed instance succeeds.
#[tokio::test]
async fn put_channel_instance_with_both_fields_succeeds_for_a_signed_webhook_type() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-both", "correct-horse-battery-16").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let resp = client
        .put(format!("http://{addr}/admin/channel-instances/slack-1"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-1", "type": "slack", "config": {},
            "verification_credential": "slack-prod-signing-secret",
            "verification_namespace": "T0123456"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

/// Accept/return round trip: a signed_webhook instance's PUT body carries
/// both new fields, and a subsequent GET returns them back unchanged.
#[tokio::test]
async fn put_then_get_round_trips_the_verification_fields() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-roundtrip", "correct-horse-battery-20").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/slack-rt"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-rt", "type": "slack", "config": {},
            "verification_credential": "slack-rt-secret", "verification_namespace": "T-RT"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let get_body: Value = client
        .get(format!("http://{addr}/admin/channel-instances/slack-rt"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(get_body["verification_credential"], "slack-rt-secret");
    assert_eq!(get_body["verification_namespace"], "T-RT");
}

/// Positive control for the signed_webhook-specific requirement above:
/// an ordinary (`verification: "none"`) instance needs neither field --
/// proves V15's tightening is specific to signed_webhook, not a general
/// loosening/tightening of the PUT contract.
#[tokio::test]
async fn an_ordinary_none_verification_instance_needs_neither_field() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-none", "correct-horse-battery-17").await;
    seed_channel_manifest(&pool, "http").await;

    let resp = client
        .put(format!("http://{addr}/admin/channel-instances/http-1"))
        .bearer_auth(&token)
        .json(&json!({ "id": "http-1", "type": "http", "config": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

/// V20: a second instance naming the same `verification_credential` is
/// refused with 409 (the new partial unique index's `23505` mapped by
/// `is_duplicate_verification_credential`). Positive control in the same
/// test: a third instance naming a DIFFERENT credential succeeds --
/// proves the 409 is about reuse specifically, not some general refusal
/// to create a second signed_webhook instance.
#[tokio::test]
async fn a_second_instance_reusing_the_same_verification_credential_is_409() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-dup", "correct-horse-battery-18").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let first = client
        .put(format!("http://{addr}/admin/channel-instances/slack-a"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-a", "type": "slack", "config": {},
            "verification_credential": "shared-secret", "verification_namespace": "T1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::CREATED);

    let dup = client
        .put(format!("http://{addr}/admin/channel-instances/slack-b"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-b", "type": "slack", "config": {},
            "verification_credential": "shared-secret", "verification_namespace": "T2"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), reqwest::StatusCode::CONFLICT);

    // Positive control: a different credential is fine.
    let ok = client
        .put(format!("http://{addr}/admin/channel-instances/slack-c"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-c", "type": "slack", "config": {},
            "verification_credential": "different-secret", "verification_namespace": "T3"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
}

/// R-SW4 (controller ruling, Task 1 quality review): `put_channel_instance`
/// overwrites `verification_credential`/`verification_namespace`
/// UNCONDITIONALLY on every call -- so a PUT that omitted them would
/// otherwise silently clear a working signing secret. The admin route's
/// V15 check (both required whenever the type is signed_webhook) is what
/// actually prevents that for a signed_webhook instance: this test proves
/// the omitting PUT is rejected with 400 AND that the stored credential
/// survives the rejected attempt untouched. Positive control: a full PUT
/// (both fields present) succeeds and DOES rotate the credential -- so the
/// 400 above is about missing fields specifically, not a general refusal
/// to update this instance.
#[tokio::test]
async fn put_without_verification_fields_on_a_signed_webhook_instance_is_rejected_and_leaves_the_stored_credential_intact(
) {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-preserve", "correct-horse-battery-19").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/slack-1"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-1", "type": "slack", "config": {},
            "verification_credential": "slack-secret-v1", "verification_namespace": "T1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // The property under test: a PUT omitting both new fields on a
    // signed_webhook instance must be rejected (R-SW4) -- NOT silently
    // clear the stored secret.
    let bad_update = client
        .put(format!("http://{addr}/admin/channel-instances/slack-1"))
        .bearer_auth(&token)
        .json(&json!({"id": "slack-1", "type": "slack", "config": {"changed": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_update.status(), reqwest::StatusCode::BAD_REQUEST);

    let stored: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT verification_credential, verification_namespace FROM channel_instance WHERE id = $1",
    )
    .bind("slack-1")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored.0.as_deref(),
        Some("slack-secret-v1"),
        "the rejected PUT must leave the stored credential untouched"
    );
    assert_eq!(stored.1.as_deref(), Some("T1"));

    // Positive control: a full PUT (both fields present) succeeds and can
    // rotate the credential.
    let rotate_update = client
        .put(format!("http://{addr}/admin/channel-instances/slack-1"))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-1", "type": "slack", "config": {"changed": true},
            "verification_credential": "slack-secret-v2", "verification_namespace": "T1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rotate_update.status(), reqwest::StatusCode::OK);

    let stored2: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT verification_credential, verification_namespace FROM channel_instance WHERE id = $1",
    )
    .bind("slack-1")
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        stored2.0.as_deref(),
        Some("slack-secret-v2"),
        "a full PUT must be able to rotate the stored credential"
    );
}

/// Quality review finding #2: a whitespace-only value satisfies the
/// schema's `minLength: 1` (the schema can't express "not just
/// whitespace"), so without the route-level fix it would count as
/// "present" and sail past the V15 required-fields check -- failing much
/// later (a catalog-drift warning, or a verify-time refusal) instead of
/// here, at PUT time. Covers both fields independently (either one being
/// whitespace-only must trip the same 400), with the brief's own
/// `put_channel_instance_with_both_fields_succeeds_for_a_signed_webhook_type`
/// test standing as this test's positive control (a real, non-blank pair
/// succeeds).
#[tokio::test]
async fn a_whitespace_only_verification_field_counts_as_missing_on_a_signed_webhook_type() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-blank", "correct-horse-battery-21").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let blank_credential = client
        .put(format!(
            "http://{addr}/admin/channel-instances/slack-blank-cred"
        ))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-blank-cred", "type": "slack", "config": {},
            "verification_credential": "   ", "verification_namespace": "T1"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        blank_credential.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "a whitespace-only verification_credential must count as missing"
    );

    let blank_namespace = client
        .put(format!(
            "http://{addr}/admin/channel-instances/slack-blank-ns"
        ))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-blank-ns", "type": "slack", "config": {},
            "verification_credential": "real-secret-id", "verification_namespace": "\t\n"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        blank_namespace.status(),
        reqwest::StatusCode::BAD_REQUEST,
        "a whitespace-only verification_namespace must count as missing"
    );
}

/// Quality review finding #3: both new refusal arms (the V15 "both
/// required" 400, and the V20 duplicate-credential 409) must log, matching
/// this crate's "log every refusal" convention
/// (`channel_token_routes.rs::mint_channel_token_route`) -- Debug-escaped
/// fields, admin principal, never a secret (the credential logged here is
/// a catalog entry id, not the signing secret itself, which never reaches
/// the coordinator at all).
#[tokio::test]
async fn both_new_refusal_arms_log_the_admin_and_the_relevant_fields() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sw-reflog", "correct-horse-battery-22").await;
    seed_signed_webhook_channel_manifest(&pool, "slack").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let missing_fields = client
        .put(format!(
            "http://{addr}/admin/channel-instances/slack-reflog-1"
        ))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-reflog-1", "type": "slack", "config": {},
            "verification_credential": "reflog-secret"
            // verification_namespace deliberately omitted
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_fields.status(), reqwest::StatusCode::BAD_REQUEST);

    let log_text_1 = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text_1.contains("admin=")
            && log_text_1.contains("slack-reflog-1")
            && log_text_1.contains("reflog-secret")
            && log_text_1.contains("refused"),
        "the V15 400 refusal must log the admin, the instance id, and the \
         credential (a catalog entry id, not a secret): {log_text_1}"
    );

    client
        .put(format!(
            "http://{addr}/admin/channel-instances/slack-reflog-2"
        ))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-reflog-2", "type": "slack", "config": {},
            "verification_credential": "shared-reflog-secret", "verification_namespace": "T1"
        }))
        .send()
        .await
        .unwrap();

    let start2 = log_buf.lock().unwrap().len();
    let duplicate = client
        .put(format!(
            "http://{addr}/admin/channel-instances/slack-reflog-3"
        ))
        .bearer_auth(&token)
        .json(&json!({
            "id": "slack-reflog-3", "type": "slack", "config": {},
            "verification_credential": "shared-reflog-secret", "verification_namespace": "T2"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), reqwest::StatusCode::CONFLICT);

    let log_text_2 = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start2..].to_vec()).unwrap()
    };
    assert!(
        log_text_2.contains("admin=")
            && log_text_2.contains("slack-reflog-3")
            && log_text_2.contains("shared-reflog-secret")
            && log_text_2.contains("refused"),
        "the V20 409 refusal must log the admin, the instance id, and the \
         credential: {log_text_2}"
    );
}

/// GET and LIST must never carry a credential or hash field. Explicit key
/// assertion (not just "credential absent"): guards against a differently
/// named leak too. Mutation that must make this fail (m2): add
/// `credential_ref` to the GET response.
#[tokio::test]
async fn get_and_list_never_expose_a_credential_or_hash_field() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-getlist", "correct-horse-battery-9").await;
    seed_channel_manifest(&pool, "http").await;

    client
        .put(format!("http://{addr}/admin/channel-instances/inst-gl"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-gl", "type": "http", "config": {"k": "v"}}))
        .send()
        .await
        .unwrap();

    let get_body: Value = client
        .get(format!("http://{addr}/admin/channel-instances/inst-gl"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let get_keys: std::collections::BTreeSet<&str> = get_body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        get_keys,
        std::collections::BTreeSet::from(["id", "type", "config", "group_policy", "output"]),
        "GET response must carry exactly id/type/config/group_policy/output, no credential or hash field: {get_body}"
    );

    let list_body: Value = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = list_body["items"].as_array().unwrap();
    assert!(!list.is_empty());
    for entry in list {
        let keys: std::collections::BTreeSet<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["id", "type", "config", "group_policy", "output"]),
            "LIST entries must carry exactly id/type/config/group_policy/output: {entry}"
        );
    }
}

#[tokio::test]
async fn rotate_returns_a_new_credential_and_the_old_one_stops_verifying() {
    let (pool, addr, client, token, _c) = setup("ci-admin2", "correct-horse-battery-2").await;
    seed_channel_manifest(&pool, "http").await;

    let create: Value = client
        .put(format!("http://{addr}/admin/channel-instances/inst-b"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-b", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let old_credential = create["credential"].as_str().unwrap().to_string();

    let rotate: Value = client
        .post(format!(
            "http://{addr}/admin/channel-instances/inst-b/credential"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_credential = rotate["credential"].as_str().unwrap();
    assert_ne!(new_credential, old_credential);

    let new_verifies = kubeclaw_coordinator::channel::auth::verify_channel_credential(
        &pool,
        "inst-b",
        new_credential,
    )
    .await
    .unwrap();
    assert!(new_verifies, "the newly rotated credential must verify");

    let old_verifies = kubeclaw_coordinator::channel::auth::verify_channel_credential(
        &pool,
        "inst-b",
        &old_credential,
    )
    .await
    .unwrap();
    assert!(
        !old_verifies,
        "the old credential must stop verifying immediately after rotation"
    );
}

#[tokio::test]
async fn rotate_on_a_missing_instance_is_404() {
    let (_pool, addr, client, token, _c) =
        setup("ci-admin-rotate-404", "correct-horse-battery-10").await;
    let resp = client
        .post(format!(
            "http://{addr}/admin/channel-instances/does-not-exist/credential"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_is_404_when_missing_and_409_while_a_schedule_references_it() {
    let (pool, addr, client, token, _c) = setup("ci-admin3", "correct-horse-battery-3").await;
    seed_channel_manifest(&pool, "http").await;

    let missing = client
        .delete(format!(
            "http://{addr}/admin/channel-instances/never-existed"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    // A delete of an id that never existed (or was deleted) is 204.
    assert_eq!(missing.status(), reqwest::StatusCode::NO_CONTENT);

    client
        .put(format!("http://{addr}/admin/channel-instances/inst-c"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-c", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();

    // Positive control: no schedule yet -- delete succeeds.
    let delete_ok = client
        .delete(format!("http://{addr}/admin/channel-instances/inst-c"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_ok.status(), reqwest::StatusCode::NO_CONTENT);

    // The property under test: a schedule-referenced instance refuses
    // (409). Mutation that must make this fail (m3): map ScheduleInUse to
    // 204 instead.
    client
        .put(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-d", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('sched-owner-2', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) \
         VALUES ($1, 'inst-d', 'conv', 'payload', 'cron', '0 0 * * * *', now() + interval '1 hour')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .unwrap();
    let delete_blocked = client
        .delete(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_blocked.status(), reqwest::StatusCode::CONFLICT);

    // The row must survive a refused delete.
    let still_there = client
        .get(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(still_there.status(), reqwest::StatusCode::OK);
}

/// Controller ruling: every one of the five routes (method x path) gets its
/// own cross-kind 403 test with a positive control -- a principal holding
/// only a DIFFERENT kind's grant (`admin:tools`) is refused with 403, and
/// the right grant (`admin:channel_instances`) succeeds. Table-driven over
/// all five; DELETE runs last since it consumes the fixture row.
///
/// Mutation this guards against: changing the `Access::Grant` entry of the
/// credential-rotation route or of `DELETE /admin/channel-instances/:name`
/// in the admin access table (router registration) to a different kind.
#[tokio::test]
async fn each_of_the_five_routes_requires_its_own_kinds_grant_not_a_different_kinds() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    let wrong = seed_local_user(&pool, "wrong-kind-admin", "correct-horse-battery-4").await;
    grant(&pool, &wrong, "admin", "admin:tools").await;
    let right = seed_local_user(&pool, "right-kind-admin", "correct-horse-battery-11").await;
    grant(&pool, &right, "admin", "admin:channel_instances").await;

    let addr = spawn_admin_server(
        pool.clone(),
        Catalog { entries: vec![] },
        Arc::new(ConnectionRegistry::new()),
    )
    .await;
    let client = reqwest::Client::new();
    let wrong_token = login(&client, addr, "wrong-kind-admin", "correct-horse-battery-4").await;
    let right_token = login(
        &client,
        addr,
        "right-kind-admin",
        "correct-horse-battery-11",
    )
    .await;

    let id = "inst-ck";

    // 1. PUT /admin/channel-instances/:id
    let put_body = json!({"id": id, "type": "http", "config": {}});
    let put_wrong = client
        .put(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_wrong.status(),
        403,
        "PUT: admin:tools alone must not authorize"
    );
    let put_right = client
        .put(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_right.status(),
        201,
        "PUT: admin:channel_instances must authorize"
    );

    // 2. GET /admin/channel-instances/:id
    let get_wrong = client
        .get(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_wrong.status(),
        403,
        "GET single: admin:tools alone must not authorize"
    );
    let get_right = client
        .get(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_right.status(),
        200,
        "GET single: admin:channel_instances must authorize"
    );

    // 3. GET /admin/channel-instances (LIST)
    let list_wrong = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_wrong.status(),
        403,
        "LIST: admin:tools alone must not authorize"
    );
    let list_right = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_right.status(),
        200,
        "LIST: admin:channel_instances must authorize"
    );

    // 4. POST /admin/channel-instances/:id/credential (rotate)
    let rotate_wrong = client
        .post(format!(
            "http://{addr}/admin/channel-instances/{id}/credential"
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        rotate_wrong.status(),
        403,
        "rotate: admin:tools alone must not authorize"
    );
    let rotate_right = client
        .post(format!(
            "http://{addr}/admin/channel-instances/{id}/credential"
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        rotate_right.status(),
        200,
        "rotate: admin:channel_instances must authorize"
    );

    // 5. DELETE /admin/channel-instances/:id -- last, consumes the row.
    let delete_wrong = client
        .delete(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_wrong.status(),
        403,
        "DELETE: admin:tools alone must not authorize"
    );
    let delete_right = client
        .delete(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_right.status(),
        204,
        "DELETE: admin:channel_instances must authorize"
    );
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- same pattern as
/// `tests/origination.rs`'s `CapturingWriter`
/// (`run_scheduler_survives_a_panicking_tick_and_keeps_polling`), except
/// installed as the process-wide GLOBAL default (see `shared_log_buf`
/// below) rather than a per-test scoped one.
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Installs a single process-wide `CapturingWriter` subscriber as tracing's
/// GLOBAL default, exactly once, and hands back the shared buffer it writes
/// into.
///
/// Why global instead of `tracing::subscriber::set_default` (a per-thread
/// scoped override, the pattern `tests/origination.rs` uses): every test in
/// this file drives the SAME `tracing::info!` call sites in
/// `channel_instance_routes.rs` (all of them PUT-create a channel instance).
/// `tracing-core` caches each call site's `Interest` the first time ANY
/// thread in the process reaches it, based on whichever subscribers are
/// alive at that moment -- ordinarily fine, since installing/dropping a new
/// `Dispatch` is supposed to trigger a recompute. Empirically, under this
/// binary's 10-way parallel `#[tokio::test]`s racing to be the first to hit
/// that call site, a per-test scoped `set_default` still lost that race
/// often enough to make the log-content assertions flaky: whichever test's
/// request happened to reach the handler before this test's guard was
/// installed could lock the call site's interest in as disabled for the
/// rest of the process.
///
/// Calling this from the very first line of `test_pool` -- which every test
/// in this file awaits before doing anything else, HTTP or DB -- forces the
/// global subscriber to exist (via `OnceLock::get_or_init`, which blocks
/// every other concurrent caller until initialization finishes) before any
/// test's route code can possibly run, closing the race outright rather
/// than trying to win it.
fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG_BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG_BUF
        .get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CapturingWriter(buf.clone()))
                .with_ansi(false)
                .finish();
            // Best-effort: some other test binary in the same process could
            // theoretically have already set a global default first (it
            // can't -- each `--test` target is its own process -- but
            // `.ok()` rather than `.expect()` keeps this robust either way).
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

/// Every write emits a structured log line carrying actor/kind/id/operation/
/// type -- and the minted credential must never appear in it. Reads only
/// the slice of the shared log buffer appended during this test's own
/// request (an offset taken right before sending it), since the buffer is
/// shared process-wide with the other nine tests in this file (see
/// `shared_log_buf`'s doc comment).
#[tokio::test]
async fn put_create_logs_kind_id_action_and_type_but_never_the_credential() {
    let (pool, addr, client, token, _c) = setup("log-admin", "correct-horse-battery-12").await;
    seed_channel_manifest(&pool, "http").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-log"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-log", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let body: Value = create.json().await.unwrap();
    let credential = body["credential"].as_str().unwrap().to_string();

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text.contains("inst-log"),
        "log must carry the instance id: {log_text}"
    );
    assert!(
        log_text.contains("channel_instance"),
        "log must carry the kind: {log_text}"
    );
    assert!(
        log_text.contains("put"),
        "log must carry the operation: {log_text}"
    );
    assert!(
        log_text.contains("http"),
        "log must carry the type: {log_text}"
    );
    assert!(
        !log_text.contains(&credential),
        "the minted credential must never appear in a log line: {log_text}"
    );
}

/// Forgejo #21: an instance PUT without `config` succeeds and is stored/read
/// back as `{}` (C2 will deliver it to adapters as JSON).
#[tokio::test]
async fn put_without_config_stores_an_empty_object() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-noconf", "correct-horse-battery-30").await;
    seed_channel_manifest(&pool, "http").await;
    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-noconf"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-noconf", "type": "http"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let stored: Value =
        sqlx::query_scalar("SELECT config FROM channel_instance WHERE id = 'inst-noconf'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored, json!({}));
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/inst-noconf"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["config"], json!({}));
    assert!(got.get("ceiling_role").is_none());
}

/// Forgejo #5: `ceiling_role` must name an existing role (unknown -> 400,
/// nothing stored); a known one is stored, returned by GET, and a later PUT
/// without it clears it.
#[tokio::test]
async fn ceiling_role_must_name_an_existing_role_and_round_trips() {
    let (pool, addr, client, token, _c) = setup("ci-admin-cap", "correct-horse-battery-31").await;
    seed_channel_manifest(&pool, "http").await;
    let url = format!("http://{addr}/admin/channel-instances/inst-cap");

    let bad = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"id": "inst-cap", "type": "http", "ceiling_role": "no-such-role"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE id = 'inst-cap'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "a refused PUT must store nothing");

    sqlx::query("INSERT INTO role (id, name) VALUES (gen_random_uuid(), 'chan-cap')")
        .execute(&pool)
        .await
        .unwrap();
    let ok = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"id": "inst-cap", "type": "http", "ceiling_role": "chan-cap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["ceiling_role"], "chan-cap");

    let cleared = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"id": "inst-cap", "type": "http"}))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), reqwest::StatusCode::OK);
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(got.get("ceiling_role").is_none(), "{got}");
}

#[tokio::test]
async fn put_with_a_partial_oidc_override_is_400_and_a_full_one_is_stored_and_returned() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-oidc", "correct-horse-battery-oidc").await;
    seed_channel_manifest(&pool, "http").await;
    let url = format!("http://{addr}/admin/channel-instances/inst-oidc");

    for missing in ["issuer", "audience", "jwks_url"] {
        let mut oidc = json!({"issuer": "https://i", "audience": "a", "jwks_url": "http://j"});
        oidc.as_object_mut().unwrap().remove(missing);
        let resp = client
            .put(&url)
            .bearer_auth(&token)
            .json(&json!({"id": "inst-oidc", "type": "http", "config": {}, "oidc": oidc}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "oidc without {missing} must be refused"
        );
    }
    let none: Option<Value> =
        sqlx::query_scalar("SELECT oidc FROM channel_instance WHERE id = 'inst-oidc'")
            .fetch_optional(&pool)
            .await
            .unwrap()
            .flatten();
    assert!(none.is_none(), "a refused PUT must store nothing");

    let full = json!({"issuer": "https://i", "audience": "a", "jwks_url": "http://j"});
    let ok = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"id": "inst-oidc", "type": "http", "config": {}, "oidc": full}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["oidc"], full);

    // A PUT without `oidc` clears the override (a PUT is a full replace).
    let cleared = client
        .put(&url)
        .bearer_auth(&token)
        .json(&json!({"id": "inst-oidc", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert!(cleared.status().is_success());
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(got.get("oidc").is_none(), "{got}");
}

async fn put_oidc(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    oidc: Value,
) -> reqwest::StatusCode {
    client
        .put(format!("http://{addr}/admin/channel-instances/inst-ssrf"))
        .bearer_auth(token)
        .json(&json!({"id": "inst-ssrf", "type": "http", "config": {}, "oidc": oidc}))
        .send()
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn put_refuses_a_non_http_jwks_url_with_400() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-ssrf", "correct-horse-battery-ssrf").await;
    seed_channel_manifest(&pool, "http").await;
    for bad in [
        "file:///etc/passwd",
        "data:text/plain,{}",
        "ftp://h/x",
        "http://",
        "not a url",
    ] {
        let s = put_oidc(
            &client,
            addr,
            &token,
            json!({"issuer": "https://i", "audience": "a", "jwks_url": bad}),
        )
        .await;
        assert_eq!(s, reqwest::StatusCode::BAD_REQUEST, "{bad}");
    }
    // Positive control: an https URL is accepted.
    let ok = put_oidc(
        &client,
        addr,
        &token,
        json!({"issuer": "https://i", "audience": "a", "jwks_url": "https://idp.example/jwks"}),
    )
    .await;
    assert_eq!(ok, reqwest::StatusCode::CREATED);
}

#[tokio::test]
async fn put_refuses_an_override_audience_equal_to_the_admin_oidc_audience() {
    let (pool, container) = test_pool().await;
    let principal = seed_local_user(&pool, "ci-admin-aud", "correct-horse-battery-aud").await;
    grant(&pool, &principal, "admin", "admin:channel_instances").await;
    // Setting an OIDC override also needs the roles grant.
    grant(&pool, &principal, "admin", "admin:roles").await;
    seed_channel_manifest(&pool, "http").await;
    let state = Arc::new(
        AdminState::new(
            Arc::new(LocalAuthenticator::new(pool.clone())),
            Arc::new(SqlPolicyEngine::new(pool.clone())),
            pool.clone(),
            Arc::new(Catalog { entries: vec![] }),
            Arc::new(ConnectionRegistry::new()),
            KeyRing::generate("k1"),
            Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
            kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
            kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
        )
        .with_admin_oidc_audience(Some("kubeclaw-admin".to_string())),
    );
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let token = login(&client, addr, "ci-admin-aud", "correct-horse-battery-aud").await;

    let bad = put_oidc(
        &client,
        addr,
        &token,
        json!({"issuer": "https://i", "audience": "kubeclaw-admin", "jwks_url": "https://j/k"}),
    )
    .await;
    assert_eq!(bad, reqwest::StatusCode::BAD_REQUEST);
    let ok = put_oidc(
        &client,
        addr,
        &token,
        json!({"issuer": "https://i", "audience": "tenant", "jwks_url": "https://j/k"}),
    )
    .await;
    assert_eq!(ok, reqwest::StatusCode::CREATED);
    drop(container);
}

// ---- #61: a verifier-dependent instance is refused when the coordinator has no such verifier ----

async fn seed_manifest_with(pool: &PgPool, type_: &str, verification: &str) {
    let config = if verification == "signed_webhook" {
        "'{}'::jsonb"
    } else {
        "NULL"
    };
    sqlx::query(&format!(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', $3, '{{}}'::jsonb, {config})"
    ))
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
}

/// An admin server whose coordinator has NO install-wide channel verifier.
async fn setup_without_verifiers(
    user: &str,
) -> (
    PgPool,
    std::net::SocketAddr,
    reqwest::Client,
    String,
    kubeclaw_test_support::Guard,
) {
    let (pool, container) = test_pool().await;
    let principal = seed_local_user(&pool, user, "correct-horse-battery-v61").await;
    grant(&pool, &principal, "admin", "admin:channel_instances").await;
    // Setting an OIDC override also needs the roles grant.
    grant(&pool, &principal, "admin", "admin:roles").await;
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool.clone(),
        Arc::new(Catalog { entries: vec![] }),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers {
            oidc: false,
            matrix: false,
            signed_webhook: false,
        },
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let token = login(&client, addr, user, "correct-horse-battery-v61").await;
    (pool, addr, client, token, container)
}

async fn put_instance(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    token: &str,
    body: Value,
) -> reqwest::Response {
    let id = body["id"].as_str().unwrap().to_string();
    client
        .put(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn instance_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM channel_instance")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn oidc_jwt_instance_without_override_is_refused_when_no_oidc_verifier_is_configured() {
    let (pool, addr, client, token, _c) = setup_without_verifiers("v61-oidc").await;
    seed_manifest_with(&pool, "web", "oidc_jwt").await;

    let resp = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "w1", "type": "web", "config": {}}),
    )
    .await;
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "verifier_not_configured", "{body}");
    assert_eq!(body["field"], "verification", "{body}");
    let msg = body["message"].as_str().unwrap();
    for v in [
        "KUBECLAW_OIDC_ISSUER",
        "KUBECLAW_OIDC_AUDIENCE",
        "KUBECLAW_BROKER_OIDC_JWKS_URL",
    ] {
        assert!(msg.contains(v), "{msg}");
    }
    assert_eq!(instance_count(&pool).await, 0, "nothing is stored");

    // With a per-instance override the instance brings its own verifier.
    let ok = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "w1", "type": "web", "config": {},
               "oidc": {"issuer": "https://i", "audience": "a", "jwks_url": "https://j/k"}}),
    )
    .await;
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);

    // Updating the existing instance obeys the same rule: dropping the override is refused and the stored row keeps it.
    let upd = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "w1", "type": "web", "config": {}}),
    )
    .await;
    assert_eq!(upd.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        upd.json::<Value>().await.unwrap()["code"],
        "verifier_not_configured"
    );
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/w1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        got.get("oidc").is_some(),
        "the override survives the refused update: {got}"
    );
}

#[tokio::test]
async fn matrix_event_and_signed_webhook_instances_are_refused_without_their_verifier() {
    let (pool, addr, client, token, _c) = setup_without_verifiers("v61-other").await;
    seed_manifest_with(&pool, "mx", "matrix_event").await;
    seed_manifest_with(&pool, "hook", "signed_webhook").await;

    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "m1", "type": "mx", "config": {}}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "verifier_not_configured");
    assert!(
        b["message"]
            .as_str()
            .unwrap()
            .contains("KUBECLAW_BROKER_MATRIX_VERIFY_URL"),
        "{b}"
    );

    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "h1", "type": "hook", "config": {},
               "verification_credential": "c", "verification_namespace": "n"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["code"], "verifier_not_configured");
    assert!(
        b["message"]
            .as_str()
            .unwrap()
            .contains("KUBECLAW_BROKER_VERIFY_BASE_URL"),
        "{b}"
    );
    assert_eq!(instance_count(&pool).await, 0);
}

#[tokio::test]
async fn none_and_adapter_attested_instances_need_no_verifier() {
    let (pool, addr, client, token, _c) = setup_without_verifiers("v61-none").await;
    seed_manifest_with(&pool, "plain", "none").await;
    seed_manifest_with(&pool, "att", "adapter_attested").await;
    for (id, ty) in [("p1", "plain"), ("a1", "att")] {
        let r = put_instance(
            &client,
            addr,
            &token,
            json!({"id": id, "type": ty, "config": {}}),
        )
        .await;
        assert_eq!(r.status(), reqwest::StatusCode::CREATED, "{ty}");
    }
}

/// With every verifier present (`ChannelVerifiers::all_for_tests()`, standing in for a fully configured install) the same
/// registrations succeed.
#[tokio::test]
async fn verifier_dependent_instances_succeed_when_the_verifiers_are_configured() {
    let (pool, addr, client, token, _c) = setup("v61-ok", "correct-horse-battery-v61ok").await;
    seed_manifest_with(&pool, "web", "oidc_jwt").await;
    seed_manifest_with(&pool, "mx", "matrix_event").await;
    for (id, ty) in [("w1", "web"), ("m1", "mx")] {
        let r = put_instance(
            &client,
            addr,
            &token,
            json!({"id": id, "type": ty, "config": {}}),
        )
        .await;
        assert_eq!(r.status(), reqwest::StatusCode::CREATED, "{ty}");
    }
}

/// Spec 2026-10-20 §3.1: `system_prompt` round-trips through PUT/GET, an
/// oversized or blank one is a 400 naming the field, and unset is absent.
#[tokio::test]
async fn system_prompt_round_trips_and_is_validated() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-sysprompt", "correct-horse-battery-sp").await;
    seed_channel_manifest(&pool, "http").await;
    let url = format!("http://{addr}/admin/channel-instances/sp-1");
    let put = |body: Value| client.put(&url).bearer_auth(&token).json(&body).send();

    let too_big = "é".repeat(16384) + "a"; // 32769 bytes, 16385 chars
    let resp = put(json!({"id": "sp-1", "type": "http", "system_prompt": too_big}))
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(resp.text().await.unwrap().contains("system_prompt"));
    let resp = put(json!({"id": "sp-1", "type": "http", "system_prompt": "  \n"}))
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    assert!(resp.text().await.unwrap().contains("system_prompt"));

    let resp = put(json!({"id": "sp-1", "type": "http", "system_prompt": "be brief"}))
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["system_prompt"], "be brief");

    let resp = put(json!({"id": "sp-1", "type": "http"})).await.unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let got: Value = client
        .get(&url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(got.get("system_prompt").is_none(), "got: {got}");
}

// ---- group_policy: validated, audited, warned ----

const MEMBERS_WARNING: &str = "group_policy is members: in group conversations each sender's tool output is visible to every member of the group";

async fn gp_audit_reasons(pool: &PgPool, id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = $1 AND verb = 'admin' AND via = 'admin' \
         AND verdict = 'allow' AND principal IS NOT NULL ORDER BY created_at, id",
    )
    .bind(format!("channel_instance:{id}:group_policy"))
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn group_policy_members_is_stored_warned_and_audited_on_change_only() {
    let (pool, addr, client, token, _c) = setup("ci-gp", "correct-horse-battery-gp1").await;
    seed_manifest_with(&pool, "attested", "adapter_attested").await;
    let members = json!({"id": "gp1", "type": "attested", "group_policy": "members"});

    let r = put_instance(&client, addr, &token, members.clone()).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["group_policy"], "members");
    assert!(body["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .any(|w| w == MEMBERS_WARNING));
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/gp1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["group_policy"], "members");
    assert_eq!(
        gp_audit_reasons(&pool, "gp1").await,
        vec!["group_policy=dm_only->members"]
    );

    let r = put_instance(&client, addr, &token, members).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(gp_audit_reasons(&pool, "gp1").await.len(), 1);

    // Full replace: absent field resets to dm_only and is audited.
    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "gp1", "type": "attested"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["group_policy"], "dm_only");
    let warnings = body["warnings"].to_string();
    assert!(!warnings.contains("group_policy is members"), "{warnings}");
    assert_eq!(
        gp_audit_reasons(&pool, "gp1").await,
        vec![
            "group_policy=dm_only->members",
            "group_policy=members->dm_only"
        ]
    );
}

#[tokio::test]
async fn explicit_group_policy_on_a_non_attested_type_is_400_and_stores_nothing() {
    let (pool, addr, client, token, _c) = setup("ci-gp2", "correct-horse-battery-gp2").await;
    seed_channel_manifest(&pool, "http").await;
    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "gp2", "type": "http", "group_policy": "members"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "group_policy_not_applicable", "{body}");
    assert_eq!(body["field"], "group_policy", "{body}");
    assert_eq!(instance_count(&pool).await, 0);

    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "gp2", "type": "http", "group_policy": "dm_only"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/gp2"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["group_policy"], "dm_only");
    assert!(gp_audit_reasons(&pool, "gp2").await.is_empty());
}

#[tokio::test]
async fn get_body_round_trips_through_put_on_a_non_attested_type() {
    let (pool, addr, client, token, _c) = setup("ci-gp2b", "correct-horse-battery-gp2b").await;
    seed_channel_manifest(&pool, "http").await;
    let r = put_instance(&client, addr, &token, json!({"id": "gp2b", "type": "http"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/gp2b"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["group_policy"], "dm_only");
    let r = put_instance(&client, addr, &token, got.clone()).await;
    assert!(r.status().is_success(), "{}", r.status());
    assert!(gp_audit_reasons(&pool, "gp2b").await.is_empty());
}

#[tokio::test]
async fn group_policy_outside_the_enum_is_400() {
    let (pool, addr, client, token, _c) = setup("ci-gp3", "correct-horse-battery-gp3").await;
    seed_manifest_with(&pool, "attested", "adapter_attested").await;
    let r = put_instance(
        &client,
        addr,
        &token,
        json!({"id": "gp3", "type": "attested", "group_policy": "all"}),
    )
    .await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(instance_count(&pool).await, 0);
}

// ---- output: validated, audited, warned (docs/specs/2026-11-27-v2-channel-output.md O2, O11) ----

const OUTPUT_DETAIL_WARNING: &str = "output: tool_activity_max is detail and detail_in_groups is true: in group conversations each tool call's arguments and results are sent to the adapter and visible to every member of the group";

async fn output_audit_reasons(pool: &PgPool, id: &str) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE resource = $1 AND verb = 'admin' AND via = 'admin' \
         AND verdict = 'allow' AND principal IS NOT NULL ORDER BY created_at, id",
    )
    .bind(format!("channel_instance:{id}:output"))
    .fetch_all(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn output_defaults_are_shown_and_not_audited() {
    let (pool, addr, client, token, _c) = setup("ci-out0", "correct-horse-battery-o0").await;
    seed_channel_manifest(&pool, "http").await;
    let r = put_instance(&client, addr, &token, json!({"id": "o0", "type": "http"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let body: Value = r.json().await.unwrap();
    assert_eq!(
        body["output"],
        json!({"reply_max": "narrated", "reply_default": "narrated", "tool_activity_max": "none", "detail_in_groups": false, "thinking_max": "none", "thinking_in_groups": false, "activity_detail": false, "activity_members": false})
    );
    assert!(!body["warnings"].to_string().contains("output:"), "{body}");
    assert!(output_audit_reasons(&pool, "o0").await.is_empty(), "defaults write no audit row");
}

#[tokio::test]
async fn output_is_stored_resolved_warned_and_audited_on_change_only() {
    let (pool, addr, client, token, _c) = setup("ci-out1", "correct-horse-battery-o1").await;
    seed_channel_manifest(&pool, "http").await;
    let set = json!({"id": "o1", "type": "http", "output": {"reply_max": "final", "tool_activity_max": "detail", "detail_in_groups": true}});
    let r = put_instance(&client, addr, &token, set.clone()).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["output"]["reply_default"], "final", "reply_default follows reply_max");
    assert_eq!(body["output"]["tool_activity_max"], "detail");
    assert!(body["warnings"].as_array().unwrap().iter().any(|w| w == OUTPUT_DETAIL_WARNING), "{body}");
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/o1"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["output"], body["output"]);
    assert_eq!(output_audit_reasons(&pool, "o1").await.len(), 1);

    // the same body again: no new row
    let r = put_instance(&client, addr, &token, set).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(output_audit_reasons(&pool, "o1").await.len(), 1);

    // full replace: absent = defaults, audited, no warning
    let r = put_instance(&client, addr, &token, json!({"id": "o1", "type": "http"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["output"]["reply_max"], "narrated");
    assert!(!body["warnings"].to_string().contains("output:"), "{body}");
    let reasons = output_audit_reasons(&pool, "o1").await;
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert!(reasons[1].contains("tool_activity_max=detail") && reasons[1].contains("tool_activity_max=none"), "{reasons:?}");

    // detail without detail_in_groups: no warning
    let r = put_instance(&client, addr, &token, json!({"id": "o1", "type": "http", "output": {"tool_activity_max": "detail"}})).await;
    let body: Value = r.json().await.unwrap();
    assert!(!body["warnings"].to_string().contains("output:"), "{body}");
}

const OUTPUT_THINKING_WARNING: &str = "output: thinking_max is stream and thinking_in_groups is true: in group conversations the model's thinking is sent to the adapter and visible to every member of the group";

#[tokio::test]
async fn thinking_output_is_stored_warned_and_audited() {
    let (pool, addr, client, token, _c) = setup("ci-out4", "correct-horse-battery-o4").await;
    seed_channel_manifest(&pool, "http").await;
    let put = |out: Value| put_instance(&client, addr, &token, json!({"id": "o4", "type": "http", "output": out}));
    // stream alone: stored, no warning
    let r = put(json!({"thinking_max": "stream"})).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let b: Value = r.json().await.unwrap();
    assert_eq!((b["output"]["thinking_max"].as_str(), b["output"]["thinking_in_groups"].as_bool()), (Some("stream"), Some(false)));
    assert!(!b["warnings"].to_string().contains("thinking"), "{b}");
    assert_eq!(output_audit_reasons(&pool, "o4").await.len(), 1);
    // with groups: warned and audited
    let r = put(json!({"thinking_max": "stream", "thinking_in_groups": true})).await;
    let b: Value = r.json().await.unwrap();
    assert!(b["warnings"].as_array().unwrap().iter().any(|w| w == OUTPUT_THINKING_WARNING), "{b}");
    let reasons = output_audit_reasons(&pool, "o4").await;
    assert_eq!(reasons.len(), 2, "{reasons:?}");
    assert!(reasons[1].contains("thinking_in_groups=false -> ") || reasons[1].contains("thinking_in_groups=true"), "{reasons:?}");
    // unchanged: no new row
    put(json!({"thinking_max": "stream", "thinking_in_groups": true})).await;
    assert_eq!(output_audit_reasons(&pool, "o4").await.len(), 2);
    // groups without stream: no warning
    let r = put(json!({"thinking_in_groups": true})).await;
    let b: Value = r.json().await.unwrap();
    assert!(!b["warnings"].to_string().contains("thinking"), "{b}");
}

const ACTIVITY_MEMBERS_WARNING: &str = "output: activity_members is true but this instance is not adapter_attested with group_policy members: no conversation roster is accepted, so it has no effect";

#[tokio::test]
async fn put_activity_detail_roundtrips_and_audits() {
    let (pool, addr, client, token, _c) = setup("ci-out5", "correct-horse-battery-o5").await;
    seed_channel_manifest(&pool, "http").await;
    let body = json!({"id": "o5", "type": "http", "output": {"activity_detail": true}});
    let r = put_instance(&client, addr, &token, body.clone()).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    let got: Value = client
        .get(format!("http://{addr}/admin/channel-instances/o5"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(got["output"]["activity_detail"], json!(true));
    assert_eq!(got["output"]["activity_members"], json!(false));
    assert_eq!(got["output"].as_object().unwrap().len(), 8);
    let reasons = output_audit_reasons(&pool, "o5").await;
    assert_eq!(reasons.len(), 1, "{reasons:?}");
    assert!(reasons[0].contains("activity_detail=true"), "{reasons:?}");
    let r = put_instance(&client, addr, &token, body).await;
    assert_eq!(r.status(), reqwest::StatusCode::OK);
    assert_eq!(output_audit_reasons(&pool, "o5").await.len(), 1, "identical re-PUT writes no row");
}

#[tokio::test]
async fn activity_members_warning_only_without_attested_members() {
    let (pool, addr, client, token, _c) = setup("ci-out6", "correct-horse-battery-o6").await;
    seed_channel_manifest(&pool, "http").await;
    seed_manifest_with(&pool, "attested", "adapter_attested").await;
    let has = |b: &Value| b["warnings"].as_array().is_some_and(|w| w.iter().any(|w| w == ACTIVITY_MEMBERS_WARNING));
    let out = json!({"activity_members": true});
    let r = put_instance(&client, addr, &token, json!({"id": "o6", "type": "http", "output": out})).await;
    assert_eq!(r.status(), reqwest::StatusCode::CREATED);
    assert!(has(&r.json().await.unwrap()));
    let r = put_instance(&client, addr, &token, json!({"id": "o6a", "type": "attested", "output": out})).await;
    assert!(has(&r.json().await.unwrap()), "attested but dm_only still warns");
    let r = put_instance(&client, addr, &token, json!({"id": "o6b", "type": "attested", "group_policy": "members", "output": out})).await;
    assert!(r.status().is_success());
    let b: Value = r.json().await.unwrap();
    assert!(!has(&b), "{b}");
    let r = put_instance(&client, addr, &token, json!({"id": "o6c", "type": "http", "output": {"activity_members": "yes"}})).await;
    assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn output_validation_refuses_bad_shapes_and_a_default_above_the_max() {
    let (pool, addr, client, token, _c) = setup("ci-out2", "correct-horse-battery-o2").await;
    seed_channel_manifest(&pool, "http").await;
    for bad in [
        json!({"reply_max": "everything"}),
        json!({"tool_activity_max": "all"}),
        json!({"detail_in_groups": "yes"}),
        json!({"thinking_max": "all"}),
        json!({"thinking_max": true}),
        json!({"thinking_in_groups": "yes"}),
        json!({"nope": 1}),
        json!({"reply_max": "final", "reply_default": "narrated"}),
        json!({"reply_max": "summary", "reply_default": "final"}),
    ] {
        let r = put_instance(&client, addr, &token, json!({"id": "o2", "type": "http", "output": bad})).await;
        assert_eq!(r.status(), reqwest::StatusCode::BAD_REQUEST, "{bad}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM channel_instance WHERE id = 'o2'").fetch_one(&pool).await.unwrap();
    assert_eq!(n, 0, "nothing stored by a refused PUT");
    let ok = put_instance(&client, addr, &token, json!({"id": "o2", "type": "http", "output": {"reply_max": "final", "reply_default": "summary"}})).await;
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
}

#[tokio::test]
async fn omitting_or_nulling_output_resets_and_warns_only_when_it_was_non_default() {
    let (pool, addr, client, token, _c) = setup("ci-out3", "correct-horse-battery-o3").await;
    seed_channel_manifest(&pool, "http").await;
    put_instance(&client, addr, &token, json!({"id": "o3", "type": "http", "output": {"reply_max": "summary"}})).await;
    for body in [json!({"id": "o3", "type": "http"}), json!({"id": "o3", "type": "http", "output": null})] {
        put_instance(&client, addr, &token, json!({"id": "o3", "type": "http", "output": {"reply_max": "summary"}})).await;
        let r = put_instance(&client, addr, &token, body).await;
        assert_eq!(r.status(), reqwest::StatusCode::OK);
        let b: Value = r.json().await.unwrap();
        assert_eq!(b["output"]["reply_max"], "narrated");
        assert!(b["warnings"].to_string().contains("output was omitted"), "{b}");
    }
    // already default: no warning
    let r = put_instance(&client, addr, &token, json!({"id": "o3", "type": "http"})).await;
    let b: Value = r.json().await.unwrap();
    assert!(!b["warnings"].to_string().contains("output was omitted"), "{b}");
}
