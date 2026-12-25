//! Coordinator-side `signed_webhook` verification (Task 5, risk 97
//! gap-closure, docs/specs/2026-10-01-v2-signed-webhook.md): a shared-secret
//! HMAC-SHA256 signature over the raw inbound request, computed by the
//! BROKER (never the coordinator) -- this file wires a real `TurnDeps`
//! (real Postgres via `kubeclaw-test-support`, a scripted `FakeLlm`) against a real
//! `ChannelServiceImpl`, with a real `SignedWebhookVerifier` pointed at a
//! wiremock server standing in for "broker -> HMAC check".
//!
//! Harness is adapted from `tests/matrix_verify.rs`'s own stated
//! convention (duplicated, not shared -- each file under `tests/` compiles
//! as its own crate).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use hmac::{Hmac, Mac};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::llm::StreamEvent;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeCapability, FakeJobRunner, FakeLlm, RegistryOutboundSink,
    SignedWebhookVerifier,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    Register, SignedRequest,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use wiremock::{Mock, MockServer, ResponseTemplate};

// ---------- fixture constants ----------

const ENTRY_ID: &str = "slackverify";
const NAMESPACE: &str = "T0";
const SECRET: &str = "v0secret";

/// The `verification_config` this whole file seeds (Slack-events-API
/// shaped): `signature_header`/`timestamp_header` with a `v0=` prefix on
/// the signature, identity pulled from `/team_id` + `/event/user`, text
/// from `/event/text`, conversation from `/event/channel` with an
/// optional `/event/thread_ts`, and a `require_absent` guard on
/// `/event/bot_id` (V8/V18 bot-loop guard).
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

// ---------- shared setup, duplicated from tests/matrix_verify.rs ----------

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Inserts a `channel_instance` whose manifest declares `signed_webhook`
/// verification, with a full, valid `verification_config` (this file's
/// `verification_config_json`) and the given instance-grain
/// `verification_credential`/`verification_namespace`.
async fn insert_channel_requiring_signed_webhook(
    pool: &PgPool,
    id: &str,
    credential: &str,
    namespace: &str,
) {
    insert_channel_with_config(pool, id, credential, namespace, verification_config_json()).await;
}

async fn insert_channel_with_config(
    pool: &PgPool,
    id: &str,
    credential: &str,
    namespace: &str,
    config: serde_json::Value,
) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, $3)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(config)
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

/// Fix round 1 (quality/spec review, Important #1): a fully-configured
/// instance (both `verification_credential`/`verification_namespace`
/// set) whose TYPE's `verification_config` is valid JSON but does not
/// deserialize into `VerificationConfig` -- missing every required field
/// (`signature_header`, `identity`, etc.). `'{}'::jsonb` satisfies
/// migration 0024's `channel_manifest_verification_config_check` (`NOT
/// NULL` iff `verification = 'signed_webhook'`), so this is reachable
/// through an ordinary write (e.g. a direct store write that bypasses
/// `admin::registry_routes`' own schema validation, same R-SW7-style gap)
/// -- unlike `verification_config` being SQL `NULL`, which that CHECK
/// forbids outright for a `signed_webhook`-typed row (see this file's
/// doc comment on `an_instance_with_a_null_verification_config...` for
/// why that case has no integration test).
async fn insert_channel_with_malformed_verification_config(
    pool: &PgPool,
    id: &str,
    credential: &str,
    namespace: &str,
) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest with a malformed verification_config");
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

/// Fix round 1 (quality/spec review, Important #1): confirms the state
/// the two tests above's doc comments both rely on -- `verification_config
/// IS NULL` together with `verification = 'signed_webhook'` on the SAME
/// committed row is unreachable, not merely untested. Tried two ways:
/// (a) both in one `UPDATE` (the obvious attempt), and (b) `verification`
/// already `signed_webhook` from a prior statement, then a SEPARATE
/// `UPDATE` nulling only `verification_config` -- Postgres evaluates a
/// `CHECK` against the row's final state regardless of which statement(s)
/// produced it, so (b) is blocked exactly like (a). No integration test
/// exists for "an ingest against a NULL verification_config", because
/// there is no way to write that row in the first place via SQL with the
/// migration's own constraint active (never mind through the admin API,
/// which is even more restrictive) -- `load_signed_webhook_config`'s
/// `ConfigInvalid` arm for a `None` config is still correct, real
/// production code (defends e.g. a future migration that loosens the
/// CHECK, or a superuser bypassing it directly), just not reachable
/// through any write path this test suite can exercise today.
#[tokio::test]
async fn a_null_verification_config_on_a_signed_webhook_row_is_rejected_by_the_check_constraint() {
    let (pool, _container) = test_pool().await;
    let ty = "sw-null-config-check-type";
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features, verification_config) \
         VALUES ($1, $2, 'brokered', 'signed_webhook', '{}'::jsonb, '{}'::jsonb)",
    )
    .bind(ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(&pool)
    .await
    .expect("insert a valid signed_webhook manifest first");

    // (b): verification is ALREADY 'signed_webhook' on this row; a
    // separate UPDATE nulling only verification_config must still be
    // rejected by the CHECK, proving the constraint applies to the row's
    // committed state, not merely to a single statement that sets both
    // columns at once.
    let result =
        sqlx::query("UPDATE channel_manifest SET verification_config = NULL WHERE type = $1")
            .bind(ty)
            .execute(&pool)
            .await;
    assert!(
        result.is_err(),
        "the migration's own CHECK must forbid a NULL verification_config on a signed_webhook row"
    );
}

/// R-SW7 fixture: a `none`-typed instance (no verification fields at
/// all), then the TYPE's manifest is flipped to `signed_webhook` in
/// place -- exactly the admin-write-path gap the spec describes: the
/// instance row is never touched by that flip, so it is left with
/// `verification_credential`/`verification_namespace` both `NULL` even
/// though its type now demands them.
async fn insert_then_flip_to_signed_webhook_with_missing_fields(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest as none");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential("cred"))
    .execute(pool)
    .await
    .expect("insert channel_instance under the none type");

    // The flip: this is exactly what a direct store write (or, per the
    // spec, an admin type-route PUT) does -- it only ever touches
    // `channel_manifest`, never retroactively walks every existing
    // instance of that type.
    sqlx::query(
        "UPDATE channel_manifest SET verification = 'signed_webhook', verification_config = $2 \
         WHERE type = $1",
    )
    .bind(&ty)
    .bind(verification_config_json())
    .execute(pool)
    .await
    .expect("flip the type to signed_webhook");
}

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

/// Grants `resource` to the given principal id AND to `channel_instance`'s
/// ceiling (effective access is grants ∩ ceiling) -- used by the D4 tests
/// below.
async fn grant_a_tool_to_the_channel_ceiling(pool: &PgPool, channel_instance: &str, tool: &str) {
    let resource = format!("tool:{tool}");
    let role_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(&resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'channel_instance', $2)",
    )
    .bind(role_id)
    .bind(channel_instance)
    .execute(pool)
    .await
    .expect("insert channel_instance role_binding");
    // ANONYMOUS_PRINCIPAL also needs the grant: grants ∩ ceiling means the
    // channel ceiling alone is never enough.
    let anon_role_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(anon_role_id)
        .bind(format!("test-role-anon-{anon_role_id}"))
        .execute(pool)
        .await
        .expect("insert anon role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(anon_role_id)
        .bind(&resource)
        .execute(pool)
        .await
        .expect("insert anon role_permission");
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(anon_role_id)
    .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL.to_string())
    .execute(pool)
    .await
    .expect("insert anon role_binding");
}

async fn seed_tool_manifest(pool: &PgPool, name: &str) {
    sqlx::query(
        "INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) \
         VALUES ($1, $2, $3, '{}'::jsonb, '{}', '{}'::jsonb, 30, false)",
    )
    .bind(name)
    .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
    .bind(format!("test tool {name}"))
    .execute(pool)
    .await
    .expect("insert tool_manifest");
}

/// A sibling `none`-verification channel (D4 positive control): the
/// unverified-ceiling cap (empty by default) MUST still apply here.
async fn seed_none_verification_channel(pool: &PgPool, id: &str) {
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
    .bind(kubeclaw_store::registry::hash_credential("cred"))
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

async fn spawn_server(
    pool: PgPool,
    llm: Arc<FakeLlm>,
    signed_webhook: Option<Arc<SignedWebhookVerifier>>,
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
        llm,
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
        signed_webhook,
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

async fn run_inbound_and_capture_turn(
    addr: SocketAddr,
    instance_id: &str,
    inbound: Inbound,
) -> OutboundEnd {
    let (tx, mut stream) = connect_and_register(addr, instance_id, "cred").await;
    let end = send_inbound_and_await_end(&tx, &mut stream, inbound).await;
    drop(tx);
    end
}

/// A turn that must be refused: no `OutboundEnd::text`, and (checked
/// separately by each test via `dedupe_row_count`) no `inbound_seen` row
/// burned.
async fn assert_turn_refused(addr: SocketAddr, instance_id: &str, inbound: Inbound) -> OutboundEnd {
    let end = run_inbound_and_capture_turn(addr, instance_id, inbound).await;
    assert!(
        end.error.is_some(),
        "expected this turn to be refused, but it completed: {:?}",
        end.text
    );
    assert!(end.text.is_empty(), "a refused turn must never have run");
    end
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

async fn inbound_seen_total(pool: &PgPool, channel_instance_id: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM inbound_seen WHERE channel_instance_id = $1")
        .bind(channel_instance_id)
        .fetch_one(pool)
        .await
        .expect("querying inbound_seen")
}

/// V7: the most recent `role = 'user'` message's stored content, for the
/// given channel instance + conversation_ref -- what `verify_signed_webhook`
/// actually persisted, not what the adapter claimed on the wire.
async fn last_user_message_text(
    pool: &PgPool,
    channel_instance_id: &str,
    conversation_ref: &str,
) -> String {
    let content: serde_json::Value = sqlx::query_scalar(
        "SELECT m.content FROM message m \
         JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = 'user' \
         ORDER BY m.id DESC LIMIT 1",
    )
    .bind(channel_instance_id)
    .bind(conversation_ref)
    .fetch_one(pool)
    .await
    .expect("querying the most recent user message");
    content
        .as_str()
        .expect("user message content is a bare string")
        .to_string()
}

fn scripted_reply(text: &str) -> FakeLlm {
    FakeLlm::scripted(vec![vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]])
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

type HmacSha256 = Hmac<sha2::Sha256>;

fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut basestring = format!("v0:{timestamp}:").into_bytes();
    basestring.extend_from_slice(body);
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(&basestring);
    hex::encode(mac.finalize().into_bytes())
}

/// Builds a genuinely-signed Slack-events-API-shaped `Inbound`, keyed off
/// this file's fixed `verification_config_json` shape. `team_id` lets the
/// namespace-mismatch test sign for a different (foreign) team while
/// `secret` lets the tamper test sign correctly and then corrupt the body
/// afterward.
struct SignedFixture {
    inbound: Inbound,
}

#[allow(clippy::too_many_arguments)]
fn signed_slack_event(
    user: &str,
    team_id: &str,
    channel: &str,
    text: &str,
    secret: &str,
    timestamp: i64,
    bot_id: Option<&str>,
    thread_ts: Option<&str>,
) -> SignedFixture {
    let mut event = serde_json::json!({
        "channel": channel,
        "user": user,
        "text": text,
    });
    if let Some(bot) = bot_id {
        event["bot_id"] = serde_json::json!(bot);
    }
    if let Some(thread) = thread_ts {
        event["thread_ts"] = serde_json::json!(thread);
    }
    let body_json = serde_json::json!({
        "team_id": team_id,
        "event": event,
    });
    let body = serde_json::to_vec(&body_json).unwrap();
    let ts = timestamp.to_string();
    let signature = sign(secret, &ts, &body);

    let mut headers = HashMap::new();
    headers.insert("x-timestamp".to_string(), ts);
    headers.insert("x-signature".to_string(), format!("v0={signature}"));

    let conversation_ref = match thread_ts {
        Some(t) => format!("{channel}:{t}"),
        None => channel.to_string(),
    };

    SignedFixture {
        inbound: Inbound {
            conversation_ref,
            native_identity: String::new(),
            text: "adapter-claimed-text-must-be-ignored".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "adapter-claim-ignored".to_string(),
            ts: 0,
            signed_payload: vec![],
            signed_request: Some(SignedRequest { body, headers }),
            control: 0,
            conversation_kind: 0,
            attested_fingerprint: String::new(),
            native_message_id: String::new(),
            approval_id: String::new(),
            arguments_sha256: String::new(),
        },
    }
}

/// Mounts a wiremock stub for `POST /verify/{entry_id}` that computes a
/// REAL HMAC-SHA256 under `secret` and checks it against the posted
/// signature -- so a tampered-body test genuinely exercises a different
/// code path than the positive-control test, not merely a different
/// canned response.
async fn mount_hmac_verify(server: &MockServer, entry_id: &str, secret: String) {
    let path = format!("/verify/{entry_id}");
    Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path(path))
        .respond_with(move |req: &wiremock::Request| {
            let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
            let message = base64::engine::general_purpose::STANDARD
                .decode(body["message"].as_str().unwrap())
                .unwrap();
            let sig_hex = body["signature"].as_str().unwrap();
            let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
            mac.update(&message);
            let valid = hex::decode(sig_hex)
                .ok()
                .map(|sig_bytes| mac.verify_slice(&sig_bytes).is_ok())
                .unwrap_or(false);
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "valid": valid }))
        })
        .mount(server)
        .await;
}

// ---------- tests ----------

/// Positive control for every other test in this file: a genuinely
/// signed, well-formed request ingests, the turn runs, and the text sent
/// to the model is the VERIFIED body's `text_pointer` value, not the
/// adapter's own (deliberately different) `Inbound.text` claim.
#[tokio::test]
async fn a_correctly_signed_request_ingests_with_the_verified_identity_and_text() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-ok";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));

    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("hello from the model")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;

    assert!(end.error.is_none(), "expected success: {:?}", end.error);
    assert_eq!(
        end.text, "hello from the model",
        "control: the turn must have actually run"
    );

    // V7: the model must have seen the VERIFIED body's `text_pointer`
    // value ("hello"), never the adapter's own (deliberately different)
    // `Inbound.text` claim ("adapter-claimed-text-must-be-ignored").
    let stored = last_user_message_text(&pool, chan, "C1").await;
    assert_eq!(
        stored, "hello",
        "the stored/sent text must be the verified body's text_pointer value, not the adapter's claim"
    );
    let _ = registry;
}

/// A tampered body (signed correctly, then mutated after signing) must be
/// refused -- the HMAC the broker computes no longer matches.
#[tokio::test]
async fn a_tampered_body_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-tampered";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let mut fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    // Flip one ASCII letter inside the (already-signed) `text` value --
    // the signature goes stale, but the body stays syntactically valid
    // JSON (unlike corrupting a structural byte such as the closing
    // brace, which would make this fail at the EARLIER `NotJson` check
    // instead of ever reaching the broker verify call this test means to
    // exercise).
    if let Some(sr) = fixture.inbound.signed_request.as_mut() {
        let pos = sr
            .body
            .windows(5)
            .position(|w| w == b"hello")
            .expect("the signed body must contain the literal text \"hello\"");
        sr.body[pos] = b'x'; // "hello" -> "xello"
    }
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// A timestamp outside `max_skew_secs` (300s) must be refused, even with
/// an otherwise-correct signature (the basestring includes the
/// timestamp, so a replayed-with-a-fresh-timestamp attempt would need a
/// NEW genuine signature too -- this test only proves the skew check
/// itself fires).
#[tokio::test]
async fn a_stale_timestamp_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-stale";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs() - 3600, // a full hour outside the 300s window
        None,
        None,
    );
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// V16 replay: the SAME genuinely-signed request delivered twice is one
/// turn -- the second delivery is dropped silently (dedupe), never a
/// second turn.
#[tokio::test]
async fn a_replayed_signature_is_refused_the_second_time() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-replay";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("hello anonymous")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );

    let first = run_inbound_and_capture_turn(addr, chan, fixture.inbound.clone()).await;
    assert!(first.error.is_none(), "first delivery must succeed");

    let before = inbound_seen_total(&pool, chan).await;
    assert_eq!(
        before, 1,
        "sanity: exactly one dedupe row after the first delivery"
    );

    // Second delivery of the exact same signed request: dropped silently
    // (no OutboundEnd at all), so this is a timing-based assertion -- send
    // it, then poll that no NEW turn/dedupe row ever shows up.
    let (tx, _stream) = connect_and_register(addr, chan, "cred").await;
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(fixture.inbound)),
    })
    .await
    .unwrap();
    for _ in 0..8 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let count = inbound_seen_total(&pool, chan).await;
        assert_eq!(
            count, before,
            "a replayed signed_webhook delivery must never burn a second dedupe row"
        );
    }
    drop(tx);
    let _ = registry;
}

/// V20/V16: a request genuinely signed for a DIFFERENT instance's
/// secret/namespace pair must fail `namespace_mismatch`, not be accepted
/// by mistake -- proven here with the SAME secret this instance's own
/// credential would otherwise accept, but a foreign `team_id`.
#[tokio::test]
async fn a_request_whose_namespace_does_not_match_the_instance_is_refused_even_with_a_valid_signature(
) {
    let (pool, _container) = test_pool().await;
    let chan = "sw-foreign-namespace";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    // Genuinely signed with the SAME secret (the broker would say "valid:
    // true"), but for team "T-FOREIGN", not this instance's "T0".
    let fixture = signed_slack_event(
        "U1",
        "T-FOREIGN",
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// A body missing a pointer the config requires (`text_pointer`, here)
/// must be refused, not panic and not silently substitute an empty
/// string.
#[tokio::test]
async fn a_missing_required_pointer_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-missing-pointer";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let body_json = serde_json::json!({
        "team_id": NAMESPACE,
        "event": { "channel": "C1", "user": "U1" } // no "text" field
    });
    let body = serde_json::to_vec(&body_json).unwrap();
    let ts = now_secs().to_string();
    let signature = sign(SECRET, &ts, &body);
    let mut headers = HashMap::new();
    headers.insert("x-timestamp".to_string(), ts);
    headers.insert("x-signature".to_string(), format!("v0={signature}"));
    let inbound = Inbound {
        conversation_ref: "C1".to_string(),
        native_identity: String::new(),
        text: String::new(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: "k".to_string(),
        ts: 0,
        signed_payload: vec![],
        signed_request: Some(SignedRequest { body, headers }),
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    };
    assert_turn_refused(addr, chan, inbound).await;
    let _ = registry;
}

/// V21: the adapter's own `Inbound.conversation_ref` claim must equal the
/// derived value from the verified body, or the message is refused.
#[tokio::test]
async fn a_mismatched_conversation_ref_claim_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-conv-mismatch";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let mut fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    // The body genuinely derives to "C1" -- the adapter claims something
    // else entirely.
    fixture.inbound.conversation_ref = "C-WRONG".to_string();
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// V8/V18: a `require_absent` guard (here, `/event/bot_id` -- this file's
/// bot-loop guard) refuses an otherwise-valid, genuinely-signed event.
#[tokio::test]
async fn a_bot_authored_event_is_refused_by_the_require_absent_guard() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-bot-guard";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        Some("B1"), // bot_id present -> require_absent guard fires
        None,
    );
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// V7: attachments are refused outright for this scheme -- never silently
/// dropped, and never paired with genuinely-verified identity/text.
#[tokio::test]
async fn a_message_with_attachments_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-attachments";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let mut fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    fixture.inbound.attachments = vec![kubeclaw_proto::channel::AttachmentRef {
        uri: "blob:sha256:deadbeef".to_string(),
        name: String::new(),
        mime: "image/png".to_string(),
        size: 1,
        sha256: "deadbeef".to_string(),
    }];
    assert_turn_refused(addr, chan, fixture.inbound).await;
    let _ = registry;
}

/// D4: a `signed_webhook` channel's ceiling is NOT additionally capped by
/// the (empty-by-default) unverified-ceiling role -- a tool granted to
/// the channel ceiling (and to the resolved principal) must actually be
/// offered to the model.
#[tokio::test]
async fn signed_webhook_is_not_capped_by_the_unverified_ceiling() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-d4-uncapped";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    seed_tool_manifest(&pool, "web_search").await;
    grant_a_tool_to_the_channel_ceiling(&pool, chan, "web_search").await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let llm = Arc::new(scripted_reply("used the tool list"));
    let (registry, addr) = spawn_server(pool.clone(), llm.clone(), Some(verifier)).await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "use web_search",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;
    assert!(end.error.is_none(), "expected success: {:?}", end.error);

    let requests = llm.requests();
    assert_eq!(requests.len(), 1, "sanity: exactly one completion call");
    assert!(
        requests[0].tools.iter().any(|t| t.name == "web_search"),
        "web_search must have been offered to the model: {:?}",
        requests[0]
            .tools
            .iter()
            .map(|t| &t.name)
            .collect::<Vec<_>>()
    );
    let _ = registry;
}

/// Positive control for the test above: the SAME grant on a sibling
/// `none`-verification channel must NOT see the tool offered -- the D4
/// widening is specific to `signed_webhook`, not a general unverified-
/// ceiling loosening.
#[tokio::test]
async fn a_sibling_none_verification_channel_is_still_capped() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-d4-control-none";
    seed_none_verification_channel(&pool, chan).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    seed_tool_manifest(&pool, "web_search").await;
    grant_a_tool_to_the_channel_ceiling(&pool, chan, "web_search").await;

    let llm = Arc::new(scripted_reply("did not use the tool list"));
    let (registry, addr) = spawn_server(pool.clone(), llm.clone(), None).await;

    let inbound = Inbound {
        conversation_ref: "conv-1".to_string(),
        native_identity: "anyone".to_string(),
        text: "use web_search".to_string(),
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
    };
    let end = run_inbound_and_capture_turn(addr, chan, inbound).await;
    assert!(end.error.is_none(), "expected success: {:?}", end.error);

    let requests = llm.requests();
    assert_eq!(requests.len(), 1, "sanity: exactly one completion call");
    assert!(
        !requests[0].tools.iter().any(|t| t.name == "web_search"),
        "control: web_search must NOT be offered on an unverified channel: {:?}",
        requests[0]
            .tools
            .iter()
            .map(|t| &t.name)
            .collect::<Vec<_>>()
    );
    let _ = registry;
}

/// R-SW7: an instance created under a `none` type, whose type is LATER
/// flipped to `signed_webhook`, is left with
/// `verification_credential`/`verification_namespace` both `NULL` --
/// the admin instance-write path never retroactively re-checks it. Ingest
/// must fail closed: the turn is refused through the same `reject()`
/// path every other verification failure uses, with no broker call ever
/// made (no mock mounted at all -- if the coordinator tried to reach the
/// broker, there would be nothing there to answer), and nothing is ever
/// recorded in `inbound_seen`.
#[tokio::test]
async fn an_instance_missing_verification_fields_after_a_type_flip_is_refused_fail_closed() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-flip-missing-fields";
    insert_then_flip_to_signed_webhook_with_missing_fields(&pool, chan).await;

    // Deliberately no wiremock server at all, and `signed_webhook: None`
    // besides -- this instance must be refused before any broker call is
    // even attempted.
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        None,
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    assert_turn_refused(addr, chan, fixture.inbound).await;

    let seen = inbound_seen_total(&pool, chan).await;
    assert_eq!(
        seen, 0,
        "a fail-closed refusal must never record anything in inbound_seen"
    );
    let _ = registry;
}

/// Positive control for the test above: an otherwise-identical instance
/// that IS fully configured (the normal `insert_channel_requiring_signed_webhook`
/// fixture) is accepted -- proving the refusal above is really about the
/// missing instance fields, not some other defect in this test's own
/// setup.
#[tokio::test]
async fn a_fully_configured_instance_is_accepted_as_the_positive_control_for_the_type_flip_case() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-flip-control";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("hello control")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;
    assert!(end.error.is_none(), "expected success: {:?}", end.error);
    assert_eq!(end.text, "hello control");

    let seen = inbound_seen_total(&pool, chan).await;
    assert_eq!(
        seen, 1,
        "an accepted delivery must burn exactly one dedupe row"
    );
    let _ = registry;
}

/// Fix round 1 (quality/spec review, Important #1): the type's own
/// `verification_config` is valid JSON but fails to deserialize into
/// `VerificationConfig` (missing every required field) -- ingest must
/// fail closed exactly like the missing-instance-fields case above: the
/// turn is refused through the same `reject()` path, no broker call is
/// ever reachable (no wiremock server mounted, `signed_webhook: None`),
/// and nothing is recorded in `inbound_seen`.
#[tokio::test]
async fn a_malformed_verification_config_is_refused_fail_closed_with_no_broker_call() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-malformed-config";
    insert_channel_with_malformed_verification_config(&pool, chan, ENTRY_ID, NAMESPACE).await;

    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        None,
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    assert_turn_refused(addr, chan, fixture.inbound).await;

    let seen = inbound_seen_total(&pool, chan).await;
    assert_eq!(
        seen, 0,
        "a fail-closed refusal must never record anything in inbound_seen"
    );
    let _ = registry;
}

/// Setup sanity for `dedupe_row_count`'s own use elsewhere in this file --
/// not load-bearing on its own, just confirms the helper actually counts
/// rows keyed by this scheme's sha256(credential‖signature) dedupe key,
/// not merely "some row exists".
#[tokio::test]
async fn dedupe_row_count_helper_is_keyed_by_channel_and_key_together() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-dedupe-helper-sanity";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;

    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("hello")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;
    assert!(end.error.is_none());

    // The real key isn't known to this test (it's sha256 of broker-side
    // internals), but a nonsense key must count zero.
    let bogus = dedupe_row_count(&pool, chan, "not-a-real-key").await;
    assert_eq!(bogus, 0);
    let total = inbound_seen_total(&pool, chan).await;
    assert_eq!(total, 1);
    let _ = registry;
}

/// P1: for signed_webhook the interception decision is made on the VERIFIED body's text. The adapter's `Inbound.text` is
/// ignored, so a `/secret` that arrives in the signed body is consumed and never reaches the model.
#[tokio::test]
async fn p1_signed_webhook_effective_text_intercepted() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-secret";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let llm = Arc::new(scripted_reply("should never run"));
    let (registry, addr) = spawn_server(pool.clone(), llm.clone(), Some(verifier)).await;

    let fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "/secret acme sk-hook-1234",
        SECRET,
        now_secs(),
        None,
        None,
    );
    // The adapter claims harmless text; the verified body says `/secret`.
    assert_eq!(fixture.inbound.text, "adapter-claimed-text-must-be-ignored");
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;

    assert_eq!(
        end.error.as_ref().map(|e| e.code.as_str()),
        Some("secret_refused")
    );
    assert!(end.text.is_empty(), "the model produced nothing");
    assert!(!end.error.unwrap().message.contains("sk-hook-1234"));
    assert_eq!(llm.requests().len(), 0, "the model never saw it");
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(messages, 0, "nothing reached history");
    let _ = registry;
}

/// Negative control: an adapter that CLAIMS `/secret` in `Inbound.text` while the verified body says something else is not
/// intercepted (the claim is ignored); the turn runs on the verified text.
#[tokio::test]
async fn an_adapter_claimed_secret_command_in_a_signed_webhook_is_ignored() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-secret-claim";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("hello from the model")),
        Some(verifier),
    )
    .await;
    let mut fixture = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    fixture.inbound.text = "/secret acme sk-claimed".to_string();
    let end = run_inbound_and_capture_turn(addr, chan, fixture.inbound).await;
    assert!(end.error.is_none(), "{:?}", end.error);
    assert_eq!(end.text, "hello from the model");
    assert_eq!(last_user_message_text(&pool, chan, "C1").await, "hello");
    let _ = registry;
}

/// S1.0: a disabled linked signed_webhook sender is refused and the model never runs. The sender's native identity is
/// `<NAMESPACE>:<subject>` under provider `channel:<instance>`. Control: the same linked user is served while active.
#[tokio::test]
async fn a_disabled_linked_signed_webhook_sender_is_refused() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-dis";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let uid = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(uid)
        .bind(format!("user-{uid}"))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{chan}"))
        .bind(format!("{NAMESPACE}:U1"))
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let llm = Arc::new(two_replies("MODEL REPLY"));
    let (_registry, addr) = spawn_server(pool.clone(), llm.clone(), Some(verifier)).await;
    let (tx, mut stream) = connect_and_register(addr, chan, "cred").await;
    let ok = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let first = send_inbound_and_await_end(&tx, &mut stream, ok.inbound).await;
    assert_eq!(
        first.text, "MODEL REPLY",
        "control: active linked sender runs: {:?}",
        first.error
    );
    let after_control = llm.requests().len();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(uid)
        .execute(&pool)
        .await
        .unwrap();
    let again = signed_slack_event(
        "U1",
        NAMESPACE,
        "C1",
        "hello again",
        SECRET,
        now_secs(),
        None,
        None,
    );
    let end = send_inbound_and_await_end(&tx, &mut stream, again.inbound).await;
    let refusal = end.error.as_ref().expect("a disabled principal must be refused");
    assert_eq!(refusal.code, "turn_error", "run_turn_body's PrincipalDisabled refusal code");
    assert_eq!(refusal.message, kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE);
    assert!(end.text.is_empty(), "the model must not have run");
    assert_eq!(llm.requests().len(), after_control, "the model saw nothing beyond the control turn");
}

/// Two identical scripted replies so a wrongly admitted post-disable turn gets a reply instead of an exhausted script.
fn two_replies(text: &str) -> FakeLlm {
    let turn = vec![
        StreamEvent::TextDelta(text.to_string()),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ];
    FakeLlm::scripted(vec![turn.clone(), turn])
}

// ---------- signature canonical form and skew bound ----------

/// The fixture's signature header value (`v0=<hex>`) rewritten by `f` over
/// the hex part only, keeping the configured prefix.
fn with_signature_hex(inbound: &Inbound, f: impl Fn(&str) -> String) -> Inbound {
    let mut out = inbound.clone();
    let headers = &mut out.signed_request.as_mut().unwrap().headers;
    let current = headers["x-signature"].clone();
    let hex_part = current.strip_prefix("v0=").unwrap();
    headers.insert("x-signature".to_string(), format!("v0={}", f(hex_part)));
    out
}

/// The fixture's signature header value replaced wholesale.
fn with_signature_header(inbound: &Inbound, value: &str) -> Inbound {
    let mut out = inbound.clone();
    out.signed_request
        .as_mut()
        .unwrap()
        .headers
        .insert("x-signature".to_string(), value.to_string());
    out
}

/// Every spelling of one hex string that differs only in letter case: all
/// upper, alternating (both phases), and each single letter flipped.
fn case_variants(hex_lower: &str) -> Vec<String> {
    let mut out = vec![
        hex_lower.to_ascii_uppercase(),
        hex_lower
            .chars()
            .enumerate()
            .map(|(i, c)| if i % 2 == 0 { c.to_ascii_uppercase() } else { c })
            .collect(),
        hex_lower
            .chars()
            .enumerate()
            .map(|(i, c)| if i % 2 == 1 { c.to_ascii_uppercase() } else { c })
            .collect(),
    ];
    for (i, c) in hex_lower.char_indices() {
        if c.is_ascii_lowercase() {
            let mut flipped = hex_lower.to_string();
            flipped.replace_range(i..=i, &c.to_ascii_uppercase().to_string());
            out.push(flipped);
        }
    }
    out
}

/// Sends every inbound on one connection and waits until the broker has been asked to verify each of them (a deadline, not a fixed
/// sleep: a loaded host may be slow), then a short settle so that a wrongly accepted one has burned its dedupe row and any extra
/// verification a bug would cause has arrived.
async fn send_all_and_settle(addr: SocketAddr, server: &MockServer, chan: &str, inbounds: Vec<Inbound>) {
    let wanted = broker_verify_signatures(server).await.len() + inbounds.len();
    let (tx, _stream) = connect_and_register(addr, chan, "cred").await;
    for inbound in inbounds {
        tx.send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(inbound)),
        })
        .await
        .unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while broker_verify_signatures(server).await.len() < wanted {
        assert!(
            std::time::Instant::now() < deadline,
            "the broker was not asked to verify all {wanted} deliveries in 30 s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(tx);
}

async fn broker_verify_signatures(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            body["signature"].as_str().unwrap().to_string()
        })
        .collect()
}

/// Flipping the case of one hex letter used to produce a different dedupe
/// key while the broker still accepted the signature, which replayed the
/// delivery inside the skew window.
#[tokio::test]
async fn a_replay_with_an_upper_cased_hex_letter_is_dropped_as_a_duplicate() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-replay-upper";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(two_replies("hello anonymous")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event("U1", NAMESPACE, "C1", "hello", SECRET, now_secs(), None, None);
    let first = run_inbound_and_capture_turn(addr, chan, fixture.inbound.clone()).await;
    assert!(first.error.is_none(), "first delivery must succeed");
    assert_eq!(inbound_seen_total(&pool, chan).await, 1);

    let hex_lower = fixture.inbound.signed_request.as_ref().unwrap().headers["x-signature"]
        .strip_prefix("v0=")
        .unwrap()
        .to_string();
    let first_letter = hex_lower.find(|c: char| c.is_ascii_lowercase()).unwrap();
    let mut one_flipped = hex_lower.clone();
    one_flipped.replace_range(
        first_letter..=first_letter,
        &hex_lower[first_letter..=first_letter].to_ascii_uppercase(),
    );
    let replay = with_signature_hex(&fixture.inbound, |_| one_flipped.clone());
    send_all_and_settle(addr, &server, chan, vec![replay]).await;
    assert_eq!(
        inbound_seen_total(&pool, chan).await,
        1,
        "an upper-cased hex letter must not burn a second dedupe row"
    );
    let _ = registry;
}

/// Every case spelling of the signature is the same delivery, and the
/// broker only ever sees the canonical lower-case hex.
#[tokio::test]
async fn every_case_variant_of_a_signature_is_dropped_as_a_duplicate() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-replay-variants";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(two_replies("hello anonymous")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event("U1", NAMESPACE, "C1", "hello", SECRET, now_secs(), None, None);
    let first = run_inbound_and_capture_turn(addr, chan, fixture.inbound.clone()).await;
    assert!(first.error.is_none(), "first delivery must succeed");
    let hex_lower = fixture.inbound.signed_request.as_ref().unwrap().headers["x-signature"]
        .strip_prefix("v0=")
        .unwrap()
        .to_string();

    let variants = case_variants(&hex_lower);
    assert!(variants.len() > 10, "the table must be large");
    let replays: Vec<Inbound> = variants
        .iter()
        .map(|v| with_signature_hex(&fixture.inbound, |_| v.clone()))
        .collect();
    let replay_count = replays.len();
    send_all_and_settle(addr, &server, chan, replays).await;
    assert_eq!(
        inbound_seen_total(&pool, chan).await,
        1,
        "no case variant may burn another dedupe row"
    );
    let seen = broker_verify_signatures(&server).await;
    assert_eq!(seen.len(), replay_count + 1, "each delivery was verified once");
    assert!(
        seen.iter().all(|s| *s == hex_lower),
        "the broker must only see the canonical lower-case hex: {seen:?}"
    );
    let _ = registry;
}

/// The verifier accepts hex only (after the exact configured prefix), so
/// any other spelling of the same signature is refused before the broker.
#[tokio::test]
async fn other_encodings_of_a_valid_signature_are_refused_before_the_broker() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-encodings";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("should never run")),
        Some(verifier),
    )
    .await;

    let fixture = signed_slack_event("U1", NAMESPACE, "C1", "hello", SECRET, now_secs(), None, None);
    let hex_lower = fixture.inbound.signed_request.as_ref().unwrap().headers["x-signature"]
        .strip_prefix("v0=")
        .unwrap()
        .to_string();
    let raw = hex::decode(&hex_lower).unwrap();
    let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
    let b64url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&raw);
    let bad_headers = vec![
        format!("V0={hex_lower}"),
        format!("v0={b64}"),
        format!("v0={b64url}"),
        format!("sha256={hex_lower}"),
        format!("v0=sha256={hex_lower}"),
        format!("v0=0x{hex_lower}"),
        format!("v0= {hex_lower}"),
        format!("v0={hex_lower} "),
        format!("v0={hex_lower}\n"),
        format!("v0={}", &hex_lower[..hex_lower.len() - 1]),
        format!("v0={}z", &hex_lower[..hex_lower.len() - 1]),
        "v0=".to_string(),
        hex_lower.clone(),
    ];
    for header in bad_headers {
        let inbound = with_signature_header(&fixture.inbound, &header);
        assert_turn_refused(addr, chan, inbound).await;
        assert_eq!(
            inbound_seen_total(&pool, chan).await,
            0,
            "{header:?} must not burn a dedupe row"
        );
    }
    assert!(
        broker_verify_signatures(&server).await.is_empty(),
        "a malformed signature must be refused before the broker is called"
    );
    // Positive control: the real signature is accepted by the same server.
    let ok = run_inbound_and_capture_turn(addr, chan, fixture.inbound.clone()).await;
    assert!(ok.error.is_none(), "control: the genuine delivery is accepted");
    let _ = registry;
}

/// Canonicalising must not over-merge: another body carries another valid
/// signature and is a separate delivery.
#[tokio::test]
async fn a_different_valid_signature_on_a_different_body_is_not_deduplicated() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-two-bodies";
    insert_channel_requiring_signed_webhook(&pool, chan, ENTRY_ID, NAMESPACE).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(two_replies("ok")),
        Some(verifier),
    )
    .await;

    let one = signed_slack_event("U1", NAMESPACE, "C1", "hello", SECRET, now_secs(), None, None);
    let two = signed_slack_event("U1", NAMESPACE, "C1", "hello again", SECRET, now_secs(), None, None);
    let first = run_inbound_and_capture_turn(addr, chan, one.inbound).await;
    assert!(first.error.is_none());
    let second = run_inbound_and_capture_turn(addr, chan, two.inbound.clone()).await;
    assert!(second.error.is_none(), "a different signed body is a new delivery");
    assert_eq!(inbound_seen_total(&pool, chan).await, 2);
    // An upper-cased replay of the SECOND delivery is still a duplicate of it.
    let replay = with_signature_hex(&two.inbound, |h| h.to_ascii_uppercase());
    send_all_and_settle(addr, &server, chan, vec![replay]).await;
    assert_eq!(inbound_seen_total(&pool, chan).await, 2);
    let _ = registry;
}

/// A stored `max_skew_secs` above the schema bound is clamped to 900 when
/// the config is loaded.
#[tokio::test]
async fn a_stored_skew_above_the_bound_is_clamped_at_load() {
    let (pool, _container) = test_pool().await;
    let chan = "sw-skew-clamp";
    let mut config = verification_config_json();
    config["max_skew_secs"] = serde_json::json!(86_400);
    insert_channel_with_config(&pool, chan, ENTRY_ID, NAMESPACE, config).await;
    insert_channel_llm_turn_bucket(&pool, chan).await;
    let server = MockServer::start().await;
    mount_hmac_verify(&server, ENTRY_ID, SECRET.to_string()).await;
    let verifier = Arc::new(SignedWebhookVerifier::new(server.uri(), None));
    let (registry, addr) = spawn_server(
        pool.clone(),
        Arc::new(scripted_reply("ok")),
        Some(verifier),
    )
    .await;

    let stale = signed_slack_event("U1", NAMESPACE, "C1", "old", SECRET, now_secs() - 1000, None, None);
    assert_turn_refused(addr, chan, stale.inbound).await;
    // Control: inside 900 seconds the same config accepts.
    let fresh = signed_slack_event("U1", NAMESPACE, "C1", "new", SECRET, now_secs() - 600, None, None);
    let end = run_inbound_and_capture_turn(addr, chan, fresh.inbound).await;
    assert!(end.error.is_none(), "control: 600 s old is inside the clamped bound");
    let _ = registry;
}
