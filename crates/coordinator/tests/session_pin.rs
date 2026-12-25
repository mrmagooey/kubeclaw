//! S6.2 (#54): a turn is answered on the session its Inbound arrived on. Helpers copied from presence.rs (each test file is its own crate).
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

async fn nothing_within(stream: &mut tonic::Streaming<CoordinatorMsg>, d: Duration) -> bool {
    tokio::time::timeout(d, stream.message()).await.is_err()
}

type Conn = (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>);

/// Two live sessions on one instance and credential; `b` attached last, so it is the "current" session under the old rule.
async fn two_sessions(
    chan: &str,
    presence: bool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
) -> (
    PgPool,
    Arc<ConnectionRegistry>,
    Conn,
    Conn,
    kubeclaw_test_support::Guard,
) {
    let (pool, g) = test_pool().await;
    insert_channel(&pool, chan, "cred").await;
    link_identity_with_grants(&pool, chan, "u1", &[]).await;
    let (_d, registry, addr) = spawn_server_with(pool.clone(), llm, HashMap::new(), None).await;
    let a = connect_with(addr, register_with_presence(chan, presence), "cred").await;
    wait_for_sessions(&registry, chan, 1).await;
    let b = connect_with(addr, register_with_presence(chan, presence), "cred").await;
    wait_for_sessions(&registry, chan, 2).await;
    (pool, registry, a, b, g)
}

async fn wait_for_sessions(registry: &Arc<ConnectionRegistry>, chan: &str, n: usize) {
    for _ in 0..100 {
        if registry.live_session_count(chan) == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never reached {n} sessions on {chan}");
}

fn text_script(t: &str) -> Vec<kubeclaw_coordinator::llm::StreamEvent> {
    vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta(t.into()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ]
}

#[tokio::test]
async fn an_inbound_on_the_older_session_is_answered_on_that_session() {
    let (_pool, _r, (tx_a, mut sa), (tx_b, mut sb), _g) = two_sessions(
        "chan-pin1",
        false,
        Arc::new(FakeLlm::scripted(vec![
            text_script("for a"),
            text_script("for b"),
        ])),
    )
    .await;
    tx_a.send(inbound_msg(msg("u1", "conv-a", "k-a", "hello from a")))
        .await
        .unwrap();
    let on_a = tags_until_ends(&mut sa, 1).await;
    assert!(
        on_a.iter().any(|t| t.starts_with("start:k-a:"))
            && on_a.last().unwrap().starts_with("end:"),
        "{on_a:?}"
    );
    assert!(
        nothing_within(&mut sb, Duration::from_millis(800)).await, // absence window
        "the newest session received nothing for A's turn"
    );
    tx_b.send(inbound_msg(msg("u1", "conv-b", "k-b", "hello from b")))
        .await
        .unwrap();
    let on_b = tags_until_ends(&mut sb, 1).await;
    assert!(on_b.iter().any(|t| t.starts_with("start:k-b:")), "{on_b:?}");
    assert!(
        nothing_within(&mut sa, Duration::from_millis(800)).await, // absence window
        "A received nothing for B's turn"
    );
}

#[tokio::test]
async fn presence_follows_the_originating_session_not_the_newest() {
    let (_pool, _r, (tx_a, mut sa), (_tx_b, mut sb), _g) =
        two_sessions("chan-pin2", true, scripted_llm("pong")).await;
    tx_a.send(inbound_msg(msg("u1", "conv-a", "k-a", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut sa, 1).await;
    let t = turn_of(&tags, "k-a");
    assert!(pos(&tags, &format!("presence:{t}:true")) < pos(&tags, &format!("presence:{t}:false")));
    assert!(
        nothing_within(&mut sb, Duration::from_millis(800)).await, // absence window
        "no typing frame on the other replica"
    );
}

#[tokio::test]
async fn the_pinned_session_closes_mid_turn_and_the_end_arrives_on_the_survivor() {
    let (_pool, registry, (tx_a, sa), (_tx_b, mut sb), _g) =
        two_sessions("chan-pin3", true, slow_llm().await).await;
    tx_a.send(inbound_msg(msg(
        "u1",
        "conv-a",
        "k-slow",
        "DELAY_MS:1500 hold",
    )))
    .await
    .unwrap();
    // wait until the turn is provably running on A's pin (its Presence(true) arrived)
    let mut sa = sa;
    tags_until_presence_true(&mut sa).await;
    drop(tx_a);
    drop(sa); // A's session ends mid-turn
    wait_for_sessions(&registry, "chan-pin3", 1).await;
    let tags = tags_until_ends(&mut sb, 1).await;
    let end = tags
        .iter()
        .find(|t| t.starts_with("end:"))
        .expect("the End fell back to the survivor");
    assert!(end.len() > "end:".len());
    assert!(
        tags.iter().all(|t| !t.starts_with("presence:")),
        "live-only presence for the rest of that turn was dropped, not redirected: {tags:?}"
    );
}

#[tokio::test]
async fn a_duplicate_delivery_is_answered_on_the_session_the_duplicate_arrived_on() {
    let (_pool, _r, (tx_a, mut sa), (tx_b, mut sb), _g) =
        two_sessions("chan-pin4", false, scripted_llm("once")).await;
    tx_a.send(inbound_msg(msg("u1", "conv-a", "dup", "hello")))
        .await
        .unwrap();
    let first = tags_until_ends(&mut sa, 1).await;
    assert!(first.iter().any(|t| t.starts_with("start:dup:")));
    tx_b.send(inbound_msg(msg("u1", "conv-a", "dup", "hello")))
        .await
        .unwrap();
    let dup = tags_until_ends(&mut sb, 1).await;
    assert!(
        dup.iter().any(|t| t.starts_with("start:dup:")),
        "the duplicate's Start+End come back on B: {dup:?}"
    );
    assert!(
        nothing_within(&mut sa, Duration::from_millis(800)).await, // absence window
        "A is not told about B's duplicate"
    );
}

#[tokio::test]
async fn a_single_session_adapter_sees_no_change() {
    let (pool, g) = test_pool().await;
    insert_channel(&pool, "chan-pin5", "cred").await;
    link_identity_with_grants(&pool, "chan-pin5", "u1", &[]).await;
    let (_d, _r, addr) =
        spawn_server_with(pool.clone(), scripted_llm("pong"), HashMap::new(), None).await;
    let (tx, mut stream) =
        connect_with(addr, register_with_presence("chan-pin5", false), "cred").await;
    tx.send(inbound_msg(msg("u1", "conv", "k1", "ping")))
        .await
        .unwrap();
    let tags = tags_until_ends(&mut stream, 1).await;
    assert!(
        tags.first().unwrap().starts_with("start:k1:") && tags.last().unwrap().starts_with("end:"),
        "{tags:?}"
    );
    drop(g);
}

/// Scheme `none` (CANCEL is honoured and owner-scoped by the linked principal), not `oidc_jwt`: the harness here has no OIDC
/// verifier, and the routing under test does not depend on the scheme.
#[tokio::test]
async fn a_cancel_on_another_session_ends_the_turn_on_the_pin_and_is_acked_on_its_own_session() {
    let (_pool, _r, (tx_a, mut sa), (tx_b, mut sb), _g) =
        two_sessions("chan-pin6", false, slow_llm().await).await;
    tx_a.send(inbound_msg(msg(
        "u1",
        "conv-a",
        "k-slow",
        "DELAY_MS:600000 hold",
    )))
    .await
    .unwrap();
    // the turn has started on A (its Start arrived) before the CANCEL is sent on B
    let mut head = Vec::new();
    tokio::time::timeout(Duration::from_secs(25), async {
        while !head.iter().any(|t: &String| t.starts_with("start:k-slow:")) {
            if let Some(coordinator_msg::Payload::OutboundStart(s)) =
                sa.message().await.unwrap().expect("open").payload
            {
                head.push(format!(
                    "start:{}:{}:{}",
                    s.idempotency_key, s.turn_id, s.queued
                ));
            }
        }
    })
    .await
    .expect("the turn's Start reached A");
    let mut cancel = msg("u1", "conv-a", "cancel-1", "");
    cancel.control = kubeclaw_proto::channel::Control::Cancel as i32;
    tx_b.send(inbound_msg(cancel)).await.unwrap();

    let on_a = tags_until_ends_from(&mut sa, head, 1).await;
    let slow_turn = turn_of(&on_a, "k-slow");
    assert!(
        on_a.iter().any(|t| t == &format!("end:{slow_turn}")),
        "the cancelled turn's End arrived on the pin A: {on_a:?}"
    );
    let on_b = tags_until_ends(&mut sb, 1).await;
    let cancel_turn = turn_of(&on_b, "cancel-1");
    assert!(
        on_b.iter().any(|t| t == &format!("end:{cancel_turn}")),
        "the CANCEL's own reply arrived on B: {on_b:?}"
    );
    assert!(
        on_b.iter().all(|t| t != &format!("end:{slow_turn}")),
        "the cancelled turn's End did not reach B: {on_b:?}"
    );
}
