//! S4.2 (#59): the typing indicator around a running turn. Helpers are copied from `oidc_cancel.rs` / `channel_service.rs`
//! (each test file is its own crate).
#![allow(dead_code)]
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

mod common;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, Register,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;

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

/// Links `native_identity` on the channel to a fresh active user (no grants: these turns call no tools).
async fn link_identity_with_grants(
    pool: &PgPool,
    channel_instance_id: &str,
    native_identity: &str,
    _tools: &[&str],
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
    user_id
}

/// Starts a real coordinator gRPC server on an ephemeral port, wired with a real `TurnDeps`.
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

fn register_with_presence(instance: &str, presence: bool) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.into(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".into(),
            features: Some(Features {
                streaming: true,
                max_message_bytes: 65_536,
                presence,
                ..Default::default()
            }),
        })),
    }
}

async fn connect_with(
    addr: SocketAddr,
    register: ChannelMsg,
    cred: &str,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = stream.message().await.unwrap().expect("Registered");
    assert!(matches!(
        first.payload,
        Some(coordinator_msg::Payload::Registered(_))
    ));
    (tx, stream)
}

fn inbound_msg(i: Inbound) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(i)),
    }
}

fn scripted_llm(text: &str) -> Arc<dyn kubeclaw_coordinator::LlmProvider> {
    Arc::new(FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta(text.to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]))
}

fn msg(user: &str, conv: &str, key: &str, text: &str) -> Inbound {
    let mut i = test_inbound(user, Vec::new());
    i.conversation_ref = conv.into();
    i.idempotency_key = key.into();
    i.text = text.into();
    i
}

/// Frames as short tags in arrival order: "start:<key>:<turn>:<queued>", "presence:<turn>:true|false", "end:<turn>".
/// Reads until `ends` OutboundEnds have arrived.
async fn tags_until_ends(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    ends: usize,
) -> Vec<String> {
    tags_until_ends_from(stream, Vec::new(), ends).await
}

/// Reads (bounded) until the first `Presence(true)` frame has arrived: the turn is then provably running.
async fn tags_until_presence_true(stream: &mut tonic::Streaming<CoordinatorMsg>) -> Vec<String> {
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(25), async {
        while !out
            .iter()
            .any(|t: &String| t.ends_with(":true") && t.starts_with("presence:"))
        {
            let m = stream.message().await.unwrap().expect("open");
            match m.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => out.push(format!(
                    "start:{}:{}:{}",
                    s.idempotency_key, s.turn_id, s.queued
                )),
                Some(coordinator_msg::Payload::Presence(p)) => {
                    out.push(format!("presence:{}:{}", p.turn_id, p.typing))
                }
                _ => {}
            }
        }
    })
    .await
    .expect("no Presence(true) arrived");
    out
}

/// `tags_until_ends`, continuing a prefix already read.
async fn tags_until_ends_from(
    stream: &mut tonic::Streaming<CoordinatorMsg>,
    mut out: Vec<String>,
    ends: usize,
) -> Vec<String> {
    let mut seen = out.iter().filter(|t| t.starts_with("end:")).count();
    tokio::time::timeout(Duration::from_secs(25), async {
        while seen < ends {
            let m = stream.message().await.unwrap().expect("open");
            match m.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => out.push(format!(
                    "start:{}:{}:{}",
                    s.idempotency_key, s.turn_id, s.queued
                )),
                Some(coordinator_msg::Payload::Presence(p)) => {
                    out.push(format!("presence:{}:{}", p.turn_id, p.typing))
                }
                Some(coordinator_msg::Payload::OutboundEnd(e)) => {
                    out.push(format!("end:{}", e.turn_id));
                    seen += 1;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the expected Ends did not arrive");
    out
}

/// The turn id of the Start whose idempotency key is `key`.
fn turn_of(tags: &[String], key: &str) -> String {
    tags.iter()
        .find_map(|t| {
            t.strip_prefix(&format!("start:{key}:"))
                .map(|r| r.split(':').next().unwrap().to_string())
        })
        .unwrap_or_else(|| panic!("no Start for {key} in {tags:?}"))
}

fn pos(tags: &[String], tag: &str) -> usize {
    tags.iter()
        .position(|t| t == tag)
        .unwrap_or_else(|| panic!("{tag} not in {tags:?}"))
}

#[tokio::test]
async fn a_declaring_adapter_sees_true_then_false_then_end_for_a_completed_turn() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-p", "cred").await;
    link_identity_with_grants(&pool, "chan-p", "u1", &[]).await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), scripted_llm("pong"), HashMap::new(), None).await;
    let (tx, mut stream) = connect_with(addr, register_with_presence("chan-p", true), "cred").await;
    tx.send(inbound_msg(msg("u1", "conv", "k1", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut stream, 1).await;
    let t = turn_of(&tags, "k1");
    let (s, on, off, e) = (
        pos(&tags, &format!("start:k1:{t}:false")),
        pos(&tags, &format!("presence:{t}:true")),
        pos(&tags, &format!("presence:{t}:false")),
        pos(&tags, &format!("end:{t}")),
    );
    assert!(
        s < on && on < off && off < e,
        "start, true, false, end in order: {tags:?}"
    );
}

#[tokio::test]
async fn an_adapter_that_did_not_declare_presence_receives_none() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-np", "cred").await;
    link_identity_with_grants(&pool, "chan-np", "u1", &[]).await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), scripted_llm("pong"), HashMap::new(), None).await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-np", false), "cred").await;
    tx.send(inbound_msg(msg("u1", "conv", "k1", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut stream, 1).await;
    assert!(tags.iter().all(|t| !t.starts_with("presence:")), "{tags:?}");
}

#[tokio::test]
async fn a_failed_turn_clears_the_indicator_before_its_end() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pe", "cred").await;
    link_identity_with_grants(&pool, "chan-pe", "u1", &[]).await;
    // an empty script makes the LLM call fail inside the started turn
    let (_d, _r, addr) = spawn_server_with(
        pool.clone(),
        Arc::new(FakeLlm::scripted(vec![])),
        HashMap::new(),
        None,
    )
    .await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-pe", true), "cred").await;
    tx.send(inbound_msg(msg("u1", "conv", "k1", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut stream, 1).await;
    let t = turn_of(&tags, "k1");
    assert!(pos(&tags, &format!("presence:{t}:true")) < pos(&tags, &format!("presence:{t}:false")));
    assert!(
        pos(&tags, &format!("presence:{t}:false")) < pos(&tags, &format!("end:{t}")),
        "false precedes the error End: {tags:?}"
    );
}

#[tokio::test]
async fn a_cancelled_turn_clears_the_indicator_and_the_cancel_itself_emits_no_presence() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pc", "cred").await;
    link_identity_with_grants(&pool, "chan-pc", "u1", &[]).await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), slow_llm().await, HashMap::new(), None).await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-pc", true), "cred").await;
    tx.send(inbound_msg(msg(
        "u1",
        "conv",
        "slow",
        "DELAY_MS:600000 hold",
    )))
    .await
    .unwrap();
    let head = tags_until_presence_true(&mut stream).await;
    let mut cancel = msg("u1", "conv", "cancel-1", "");
    cancel.control = kubeclaw_proto::channel::Control::Cancel as i32;
    tx.send(inbound_msg(cancel)).await.unwrap();
    let tags = tags_until_ends_from(&mut stream, head, 2).await;
    let (slow_turn, cancel_turn) = (turn_of(&tags, "slow"), turn_of(&tags, "cancel-1"));
    assert!(
        pos(&tags, &format!("presence:{slow_turn}:true"))
            < pos(&tags, &format!("presence:{slow_turn}:false"))
    );
    assert!(
        pos(&tags, &format!("presence:{slow_turn}:false"))
            < pos(&tags, &format!("end:{slow_turn}"))
    );
    assert!(
        tags.iter()
            .all(|t| !t.starts_with(&format!("presence:{cancel_turn}:"))),
        "a CANCEL never runs a turn: {tags:?}"
    );
}

#[tokio::test]
async fn a_queued_turn_emits_no_presence_until_it_runs() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pq", "cred").await;
    link_identity_with_grants(&pool, "chan-pq", "u1", &[]).await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), slow_llm().await, HashMap::new(), None).await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-pq", true), "cred").await;
    tx.send(inbound_msg(msg("u1", "conv", "m1", "DELAY_MS:1500 hold")))
        .await
        .unwrap();
    let head = tags_until_presence_true(&mut stream).await;
    tx.send(inbound_msg(msg("u1", "conv", "m2", "hello")))
        .await
        .unwrap();
    let tags = tags_until_ends_from(&mut stream, head, 2).await;
    let (t1, t2) = (turn_of(&tags, "m1"), turn_of(&tags, "m2"));
    assert!(
        tags.iter().any(|t| t == &format!("start:m2:{t2}:true")),
        "m2 was accepted queued: {tags:?}"
    );
    let first_p2 = tags
        .iter()
        .position(|t| t.starts_with(&format!("presence:{t2}:")))
        .expect("m2 runs eventually");
    assert!(
        pos(&tags, &format!("end:{t1}")) < first_p2,
        "no presence for m2 before m1's end: {tags:?}"
    );
}

async fn assert_refused_without_presence(
    pool: PgPool,
    chan: &str,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    who: &str,
) {
    let (_d, _r, addr) = spawn_server_with(pool, llm, HashMap::new(), None).await;
    let (tx, mut stream) = connect_with(addr, register_with_presence(chan, true), "cred").await;
    tx.send(inbound_msg(msg(who, "conv", "k1", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut stream, 1).await;
    assert!(
        tags.iter().any(|t| t.starts_with("end:")),
        "the refusal is still delivered: {tags:?}"
    );
    assert!(
        tags.iter().all(|t| !t.starts_with("presence:")),
        "a refused turn emits no Presence: {tags:?}"
    );
}

#[tokio::test]
async fn a_quota_refused_turn_emits_no_presence() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pr1", "cred").await;
    let user = link_identity_with_grants(&pool, "chan-pr1", "u1", &[]).await;
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES ($1, NULL, 'llm_turn', 0, 1, 0.0, now())")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    assert_refused_without_presence(pool, "chan-pr1", scripted_llm("pong"), "u1").await;
}

#[tokio::test]
async fn an_anonymous_denied_turn_emits_no_presence() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pr2", "cred").await;
    // "stranger" is linked to no user: anonymous, with no bucket provisioned -> denied (fail closed)
    assert_refused_without_presence(pool, "chan-pr2", scripted_llm("pong"), "stranger").await;
}

#[tokio::test]
async fn a_disabled_principal_turn_emits_no_presence() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-pr3", "cred").await;
    let user = link_identity_with_grants(&pool, "chan-pr3", "u1", &[]).await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    assert_refused_without_presence(pool, "chan-pr3", scripted_llm("pong"), "u1").await;
}

/// Wraps the real sink; `send_presence(false)` is slow, and every false / terminal message is logged in the order it
/// COMPLETES/starts, so "false before End" is pinned deterministically rather than raced.
struct OrderSink {
    inner: Arc<dyn kubeclaw_coordinator::turn::OutboundSink>,
    log: Arc<std::sync::Mutex<Vec<(String, &'static str)>>>,
}

#[async_trait::async_trait]
impl kubeclaw_coordinator::turn::OutboundSink for OrderSink {
    fn bind_turn(&self, t: &str, i: &str) {
        self.inner.bind_turn(t, i)
    }
    fn has_session(&self, i: &str) -> bool {
        self.inner.has_session(i)
    }
    async fn send_start(&self, t: &str, c: &str) -> anyhow::Result<()> {
        self.inner.send_start(t, c).await
    }
    async fn send_chunk(&self, t: &str, d: &str) -> anyhow::Result<()> {
        self.inner.send_chunk(t, d).await
    }
    fn presence_enabled(&self, t: &str) -> bool {
        self.inner.presence_enabled(t)
    }
    async fn send_presence(&self, t: &str, typing: bool) -> anyhow::Result<()> {
        if !typing {
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let r = self.inner.send_presence(t, typing).await;
        if !typing {
            self.log.lock().unwrap().push((t.to_string(), "false"));
        }
        r
    }
    async fn send_end(
        &self,
        t: &str,
        text: &str,
        error: Option<String>,
        rich: kubeclaw_coordinator::turn::OutboundRich,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.log.lock().unwrap().push((t.to_string(), "end"));
        self.inner.send_end(t, text, error, rich).await
    }
    async fn send_end_coded(
        &self,
        t: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.log.lock().unwrap().push((t.to_string(), "end"));
        self.inner.send_end_coded(t, code, message).await
    }
    async fn send_end_coded_with_failures(
        &self,
        t: &str,
        code: &str,
        message: &str,
        tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
    ) -> anyhow::Result<kubeclaw_coordinator::RouteOutcome> {
        self.log.lock().unwrap().push((t.to_string(), "end"));
        self.inner.send_end_coded_with_failures(t, code, message, tool_failures).await
    }
}

#[tokio::test]
async fn on_cancel_the_false_is_observed_before_the_terminal_message_even_when_it_is_slow() {
    let (pool, _g) = test_pool().await;
    insert_channel(&pool, "chan-po", "cred").await;
    link_identity_with_grants(&pool, "chan-po", "u1", &[]).await;
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let l2 = log.clone();
    let (_d, _r, addr) = spawn_server_configured(
        pool.clone(),
        slow_llm().await,
        HashMap::new(),
        None,
        move |d| {
            d.outbound = Arc::new(OrderSink {
                inner: d.outbound.clone(),
                log: l2,
            });
        },
    )
    .await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-po", true), "cred").await;
    tx.send(inbound_msg(msg(
        "u1",
        "conv",
        "slow",
        "DELAY_MS:600000 hold",
    )))
    .await
    .unwrap();
    let head = tags_until_presence_true(&mut stream).await;
    let mut cancel = msg("u1", "conv", "cancel-1", "");
    cancel.control = kubeclaw_proto::channel::Control::Cancel as i32;
    tx.send(inbound_msg(cancel)).await.unwrap();
    let tags = tags_until_ends_from(&mut stream, head, 2).await;
    let slow_turn = turn_of(&tags, "slow");
    let seen: Vec<&str> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(t, _)| *t == slow_turn)
        .map(|(_, k)| *k)
        .collect();
    assert_eq!(
        seen,
        vec!["false", "end"],
        "false completes before the End starts"
    );
}
