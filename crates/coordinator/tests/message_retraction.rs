#![allow(dead_code)] // the harness below is shared by the tests Tasks 12 and 14 append
//! Conversation context, coordinator half (docs/specs/2026-10-30-v2-conversation-context.md): the native message id and the kind on
//! the real session path, a pending retraction consumed by a real turn, the `MessageRetracted` frame (Task 12), the sweep purge
//! (Task 12) and the interactions with compaction, attachments and hooks (Task 14). Real Postgres, `FakeLlm`, the real
//! in-process `ChannelServiceImpl`.
mod common;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::ids::TurnId;
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, StreamEvent};
use kubeclaw_coordinator::task::sweep::{sweep, SweepReport};
use kubeclaw_coordinator::turn::{run_turn, OutboundRich, OutboundSink, TurnContext, TurnDeps, TurnKind};
use kubeclaw_coordinator::{ConnectionRegistry, FakeCapability, FakeJobRunner, LlmProvider, RegistryOutboundSink, RouteOutcome};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, IdentityEvent, Inbound, MessageRetracted, OutboundEnd,
    Register,
};
use kubeclaw_store::attachment::insert_blob;
use kubeclaw_store::attachment_handle;
use kubeclaw_store::conversation::{
    append_user_row, insert_summary_if_newer, load_or_create_conversation, retract_message, ConversationId, NewUserRow, RetractOutcome,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;

// ---------- harness ----------

pub const CRED: &str = "cred";

#[derive(Default)]
pub struct RecordingSink {
    pub ended: Mutex<Option<(String, Option<String>)>>,
}
#[async_trait::async_trait]
impl OutboundSink for RecordingSink {
    fn bind_turn(&self, _t: &str, _i: &str) {}
    async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, _t: &str, text: &str, error: Option<String>, _rich: OutboundRich) -> anyhow::Result<RouteOutcome> {
        *self.ended.lock().unwrap() = Some((text.to_string(), error));
        Ok(RouteOutcome::Delivered)
    }
}

pub fn turn_deps(pool: &PgPool, llm: Arc<dyn LlmProvider>, outbound: Arc<dyn OutboundSink>) -> TurnDeps {
    TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound,
        builtins: vec![],
        capabilities: Arc::new(FakeCapability::new(vec![], HashMap::new())),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes: kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 64_000,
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
    }
}

pub fn replies(n: usize) -> Vec<Vec<StreamEvent>> {
    (0..n)
        .map(|i| vec![StreamEvent::TextDelta(format!("reply {i}")), StreamEvent::End { stop_reason: "end_turn".into() }])
        .collect()
}

/// A world for direct `run_turn` calls: channel `chan` (verification `none`), user alice, conversation `ref-1`.
pub struct World {
    pub pool: PgPool,
    pub conv: ConversationId,
    pub alice: PrincipalId,
    pub _g: kubeclaw_test_support::Guard,
}
pub async fn world() -> World {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "chan", "none").await;
    let alice = PrincipalId(insert_user(&pool, "alice", None, "active").await);
    let conv = load_or_create_conversation(&pool, "chan", "ref-1").await.unwrap();
    World { pool, conv, alice, _g: g }
}

pub fn turn_ctx(w: &World, turn: &str, native_message_id: Option<&str>) -> TurnContext {
    TurnContext {
        started_via: None,
        kind: TurnKind::Inbound,
        native_identity: Some("U1".into()),
        native_message_id: native_message_id.map(str::to_string),
        origin: Default::default(),
        conversation: w.conv,
        principal: w.alice,
        channel_instance: "chan".into(),
        conversation_ref: "ref-1".into(),
        turn_id: TurnId(turn.into()),
    }
}

pub async fn run(deps: &TurnDeps, ctx: TurnContext, text: &str) {
    tokio::time::timeout(Duration::from_secs(20), run_turn(deps, ctx, Some(text.to_string()), Vec::new()))
        .await
        .expect("run_turn must not hang")
        .expect("run_turn's own delivery must not fail");
}

// ---------- session harness (copied from channel_service.rs: this repo's per-file test convention) ----------

pub async fn insert_session_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
        .bind(id)
        .bind(&ty)
        .bind(kubeclaw_store::registry::hash_credential(CRED))
        .execute(pool)
        .await
        .unwrap();
}

/// A fresh active user linked to `native` on `chan` (no grants: these tests call no tool).
pub async fn link_identity(pool: &PgPool, chan: &str, native: &str) -> uuid::Uuid {
    let user = insert_user(pool, &format!("u-{native}"), None, "active").await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{chan}"))
        .bind(native)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    user
}

pub async fn spawn_server(
    pool: PgPool,
    llm: Arc<dyn LlmProvider>,
    configure: impl FnOnce(&mut TurnDeps),
) -> (Arc<TurnDeps>, Arc<ConnectionRegistry>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let mut deps = turn_deps(&pool, llm, sink.clone());
    configure(&mut deps);
    let deps = Arc::new(deps);
    let service = ChannelServiceImpl::new(registry.clone(), deps.clone(), sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (deps, registry, addr)
}

pub struct Session {
    pub tx: mpsc::Sender<ChannelMsg>,
    pub stream: tonic::Streaming<CoordinatorMsg>,
}

/// A session that declares `Features.retractions` (the normal adapter).
pub async fn connect(addr: SocketAddr, instance: &str) -> Session {
    connect_with(addr, instance, true).await
}

/// `retractions` is the declared flag; the coordinator must process a `MessageRetracted` either way (D6).
pub async fn connect_with(addr: SocketAddr, instance: &str, retractions: bool) -> Session {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}")).await.unwrap();
    let (tx, rx) = mpsc::channel(32);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".into(),
            features: Some(Features { max_message_bytes: 65_536, retractions, ..Default::default() }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(CRED_HEADER, MetadataValue::try_from(CRED).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message()).await.expect("Registered promptly").unwrap().unwrap();
    assert!(matches!(first.payload, Some(coordinator_msg::Payload::Registered(_))), "Registered comes first");
    Session { tx, stream }
}

pub fn inbound(conv_ref: &str, key: &str, native_message_id: &str, kind: i32, text: &str) -> Inbound {
    Inbound {
        conversation_ref: conv_ref.into(),
        native_identity: "alice-native".into(),
        text: text.into(),
        idempotency_key: key.into(),
        conversation_kind: kind,
        native_message_id: native_message_id.into(),
        ..Default::default()
    }
}

impl Session {
    pub async fn send_inbound(&self, i: Inbound) {
        self.tx.send(ChannelMsg { payload: Some(channel_msg::Payload::Inbound(i)) }).await.unwrap();
    }
    /// The next terminal `OutboundEnd`, within a 10 s hang guard.
    pub async fn end(&mut self) -> OutboundEnd {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let msg = self.stream.message().await.expect("stream must not error").expect("stream must not end");
                if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                    return e;
                }
            }
        })
        .await
        .expect("the OutboundEnd never arrived")
    }
}

async fn user_native_id(pool: &PgPool, conv_ref: &str) -> Vec<Option<String>> {
    sqlx::query_scalar(
        "SELECT m.native_message_id FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = $1 AND m.role = 'user' ORDER BY m.id",
    )
    .bind(conv_ref)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn kind_of(pool: &PgPool, conv_ref: &str) -> Option<Option<i16>> {
    sqlx::query_scalar("SELECT kind FROM conversation WHERE conversation_ref = $1").bind(conv_ref).fetch_optional(pool).await.unwrap()
}

// ---------- tests ----------

#[tokio::test]
async fn a_turn_with_a_native_id_stores_it_on_the_user_row_and_one_without_stores_null() {
    let w = world().await;
    let sink = Arc::new(RecordingSink::default());
    let deps = turn_deps(&w.pool, Arc::new(FakeLlm::scripted(replies(2))), sink.clone());
    run(&deps, turn_ctx(&w, "t-1", Some("m-1")), "with id").await;
    run(&deps, turn_ctx(&w, "t-2", None), "without id").await;
    assert_eq!(user_native_id(&w.pool, "ref-1").await, vec![Some("m-1".to_string()), None]);
    assert!(sink.ended.lock().unwrap().as_ref().unwrap().1.is_none());
}

/// The retraction arrived first (pending). The turn persists its message already tombstoned and continues: no error, a reply, and
/// the prompt it builds from the stored row carries the placeholder, never the text.
#[tokio::test]
async fn a_pending_retraction_is_consumed_when_the_turn_persists_its_message() {
    let w = world().await;
    assert_eq!(retract_message(&w.pool, "chan", "ref-1", "m-1").await.unwrap(), RetractOutcome::Pending);
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(replies(1)));
    let deps = turn_deps(&w.pool, llm.clone(), sink.clone());
    run(&deps, turn_ctx(&w, "t-1", Some("m-1")), "SECRET-TEXT-9d1c").await;
    let (text, error) = sink.ended.lock().unwrap().clone().expect("the turn ended");
    assert_eq!((text.as_str(), error), ("reply 0", None), "the in-flight turn continues normally");
    let (content, retracted): (serde_json::Value, bool) =
        sqlx::query_as("SELECT content, retracted_at IS NOT NULL FROM message WHERE conversation_id = $1 AND role = 'user'")
            .bind(w.conv.0)
            .fetch_one(&w.pool)
            .await
            .unwrap();
    assert_eq!((content, retracted), (serde_json::json!(""), true), "stored already tombstoned");
    let prompt = serde_json::to_string(&llm.requests()[0].messages).unwrap();
    assert!(
        prompt.contains("[message retracted by the sender]") && !prompt.contains("SECRET-TEXT-9d1c"),
        "the model sees the placeholder (run_turn_body loads the context after persisting). If the text appears, some path \
         re-injects `user_message`: report it, do not weaken this assertion: {prompt}"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_retraction").fetch_one(&w.pool).await.unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn an_oversize_native_message_id_inbound_is_stored_null_and_the_turn_runs() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-s", "none").await;
    link_identity(&pool, "chan-s", "alice-native").await;
    let (_deps, _reg, addr) = spawn_server(pool.clone(), Arc::new(FakeLlm::scripted(replies(3))), |_| {}).await;
    let mut s = connect(addr, "chan-s").await;
    s.send_inbound(inbound("conv-o", "k1", &"n".repeat(300), 1, "hello")).await;
    let end = s.end().await;
    assert!(end.error.is_none(), "an over-long adapter id must not fail the turn: {end:?}");
    s.send_inbound(inbound("conv-o", "k2", "ok-id", 1, "again")).await;
    assert!(s.end().await.error.is_none());
    s.send_inbound(inbound("conv-o", "k3", "a\0b", 1, "nul")).await;
    assert!(s.end().await.error.is_none(), "a NUL in the id must not fail the INSERT either");
    assert_eq!(
        user_native_id(&pool, "conv-o").await,
        vec![None, Some("ok-id".to_string()), None],
        "the oversize and the NUL id are stored NULL, the valid one verbatim; every message was stored"
    );
}

#[tokio::test]
async fn a_group_inbound_after_a_direct_one_flips_the_stored_kind_to_group_for_good() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-s", "none").await;
    link_identity(&pool, "chan-s", "alice-native").await;
    let (_deps, _reg, addr) = spawn_server(pool.clone(), Arc::new(FakeLlm::scripted(replies(6))), |_| {}).await;
    let mut s = connect(addr, "chan-s").await;
    for (key, kind, want) in [("k1", 1, Some(1i16)), ("k2", 1, Some(1)), ("k3", 2, Some(2)), ("k4", 1, Some(2))] {
        s.send_inbound(inbound("conv-k", key, "", kind, "hi")).await;
        s.end().await;
        assert_eq!(kind_of(&pool, "conv-k").await, Some(want), "after {key} (kind {kind})");
    }
    // UNSPECIFIED is group
    s.send_inbound(inbound("conv-u", "k5", "", 0, "hi")).await;
    s.end().await;
    assert_eq!(kind_of(&pool, "conv-u").await, Some(Some(2)));
}

/// `dm_only` refuses a non-DIRECT message BEFORE `run_accepted`: no conversation row, so no kind is written. Control: a DIRECT
/// message on the same instance creates the conversation and records kind 1.
#[tokio::test]
async fn a_message_refused_by_dm_only_never_writes_the_kind() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-a", "adapter_attested").await;
    link_identity(&pool, "chan-a", "alice-native").await;
    let (_deps, _reg, addr) = spawn_server(pool.clone(), Arc::new(FakeLlm::scripted(replies(2))), |_| {}).await;
    let mut s = connect(addr, "chan-a").await;
    s.send_inbound(inbound("conv-g", "k1", "", 2, "hi group")).await;
    let end = s.end().await;
    assert!(end.error.is_some(), "a GROUP message on an adapter_attested instance is refused: {end:?}");
    assert_eq!(kind_of(&pool, "conv-g").await, None, "refused before run_accepted: no conversation row at all");
    s.send_inbound(inbound("conv-d", "k2", "", 1, "hi direct")).await;
    assert!(s.end().await.error.is_none());
    assert_eq!(kind_of(&pool, "conv-d").await, Some(Some(1)));
}

// ---------- the MessageRetracted frame on the real session (Task 12) ----------

impl Session {
    pub async fn send_retraction(&self, conv_ref: &str, native_message_id: &str) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
                    conversation_ref: conv_ref.into(),
                    native_message_id: native_message_id.into(),
                })),
            })
            .await
            .unwrap();
    }
}

async fn session_world(llm_replies: usize, verification: &str) -> (PgPool, kubeclaw_test_support::Guard, Arc<TurnDeps>, Session, Arc<FakeLlm>) {
    session_world_with(llm_replies, verification, true).await
}

/// `declare_retractions` is the `Features.retractions` flag the adapter registers with.
async fn session_world_with(
    llm_replies: usize,
    verification: &str,
    declare_retractions: bool,
) -> (PgPool, kubeclaw_test_support::Guard, Arc<TurnDeps>, Session, Arc<FakeLlm>) {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-s", verification).await;
    link_identity(&pool, "chan-s", "alice-native").await;
    let llm = Arc::new(FakeLlm::scripted(replies(llm_replies)));
    let (deps, _reg, addr) = spawn_server(pool.clone(), llm.clone(), |_| {}).await;
    let s = connect_with(addr, "chan-s", declare_retractions).await;
    (pool, g, deps, s, llm)
}

async fn row(pool: &PgPool, conv_ref: &str, nid: &str) -> Option<(serde_json::Value, bool)> {
    sqlx::query_as(
        "SELECT m.content, m.retracted_at IS NOT NULL FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE c.conversation_ref = $1 AND m.native_message_id = $2",
    )
    .bind(conv_ref)
    .bind(nid)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn eventually<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !f().await {
        assert!(std::time::Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn audit_reasons(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT reason FROM authz_audit WHERE reason IN ('message_retracted','retraction_pending','retraction_ignored') ORDER BY id")
        .fetch_all(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_retraction_tombstones_the_stored_message_and_creates_no_turn_no_dedupe_row_and_no_outbound() {
    let (pool, _g, _deps, mut s, llm) = session_world(2, "none").await;
    s.send_inbound(inbound("conv-r", "k1", "m-1", 1, "SECRET-1")).await;
    assert!(s.end().await.error.is_none());
    let (dedupe_before, turns_before): (i64, usize) =
        (sqlx::query_scalar("SELECT count(*) FROM inbound_seen").fetch_one(&pool).await.unwrap(), llm.requests().len());
    s.send_retraction("conv-r", "m-1").await;
    eventually("the row is tombstoned", || async { row(&pool, "conv-r", "m-1").await == Some((serde_json::json!(""), true)) }).await;
    assert_eq!(audit_reasons(&pool).await, vec!["message_retracted"]);
    // nothing else happened: no dedupe row, no LLM call, no frame to the adapter (the next frame on the stream is the NEXT turn's)
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM inbound_seen").fetch_one(&pool).await.unwrap(), dedupe_before);
    assert_eq!(llm.requests().len(), turns_before);
    // positive control: the session is alive and the next message is a normal turn whose prompt holds the placeholder
    s.send_inbound(inbound("conv-r", "k2", "m-2", 1, "next")).await;
    let end = s.end().await;
    assert_eq!(end.error, None);
    let prompt = serde_json::to_string(&llm.requests().last().unwrap().messages).unwrap();
    assert!(prompt.contains("[message retracted by the sender]") && !prompt.contains("SECRET-1"), "{prompt}");
    let (rows, _) = kubeclaw_store::conversation::history_page(&pool, "chan-s", "conv-r", None, 50, kubeclaw_store::ReplyLevel::Narrated).await.unwrap().unwrap();
    assert!(rows.iter().all(|r| !r.content.to_string().contains("SECRET-1")) && rows.iter().all(|r| r.content != serde_json::json!("")), "History omits the retracted row");
}

/// The frame precedes the message it retracts (no row yet): pending, then consumed by the Inbound that follows. The turn runs.
#[tokio::test]
async fn a_retraction_frame_for_a_message_not_yet_stored_is_consumed_by_the_inbound_that_follows() {
    let (pool, _g, _deps, mut s, llm) = session_world(1, "none").await;
    s.send_retraction("conv-p", "m-1").await;
    eventually("pending recorded", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap() == 1
    })
    .await;
    s.send_inbound(inbound("conv-p", "k1", "m-1", 1, "SECRET-P")).await;
    assert!(s.end().await.error.is_none(), "the in-flight turn is not failed");
    assert_eq!(row(&pool, "conv-p", "m-1").await, Some((serde_json::json!(""), true)));
    assert!(!serde_json::to_string(&llm.requests()[0].messages).unwrap().contains("SECRET-P"));
    assert_eq!(audit_reasons(&pool).await, vec!["retraction_pending", "message_retracted"]);
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap(), 0);
}

/// An Inbound and its retraction sent back to back, many times: whichever of the two reaches the store first, the content is gone
/// and nothing is left pending. The retraction never errors the session.
#[tokio::test]
async fn a_retraction_sent_right_after_its_inbound_always_ends_tombstoned() {
    let (pool, _g, _deps, mut s, _llm) = session_world(20, "none").await;
    for i in 0..20 {
        let (conv, nid) = (format!("conv-{i}"), format!("m-{i}"));
        s.send_inbound(inbound(&conv, &format!("k{i}"), &nid, 1, &format!("SECRET-{i}"))).await;
        s.send_retraction(&conv, &nid).await;
        assert!(s.end().await.error.is_none());
        eventually("tombstoned", || async { row(&pool, &conv, &nid).await == Some((serde_json::json!(""), true)) }).await;
    }
    eventually("no pending row survives", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap() == 0
    })
    .await;
}

/// D6: the frame is processed whether or not the adapter declared `Features.retractions` (the flag is advisory and only the
/// conformance advisory reads it). RED if the coordinator ever gates processing on the flag.
#[tokio::test]
async fn a_retraction_is_processed_although_the_adapter_did_not_declare_retractions() {
    let (pool, _g, _deps, mut s, _llm) = session_world_with(1, "none", false).await;
    s.send_inbound(inbound("conv-u", "k1", "m-1", 1, "SECRET-U")).await;
    assert!(s.end().await.error.is_none());
    s.send_retraction("conv-u", "m-1").await;
    eventually("tombstoned by an undeclared session", || async { row(&pool, "conv-u", "m-1").await == Some((serde_json::json!(""), true)) }).await;
    assert_eq!(audit_reasons(&pool).await, vec!["message_retracted"]);
}

/// The gate orders ALL frame kinds with one sequence: a retraction waits for every earlier frame's slot. Earlier frame = a retraction
/// stalled on its advisory key (slot 0); then an Inbound (slot 1) and the retraction that names it (slot 2). While slot 0 is stalled
/// NOTHING of frames 1 and 2 may have happened: no stored row, no pending row, no audit. RED (a pending row for conv-b appears while the
/// key is still held) if `handle_retraction` does not wait for its turn.
#[tokio::test]
async fn a_retraction_never_overtakes_the_inbound_it_retracts() {
    let (pool, _g, _deps, mut s, _llm) = session_world(1, "none").await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(kubeclaw_store::conversation::conversation_messages_lock_key("chan-s", "conv-a"))
        .execute(&mut *holder)
        .await
        .unwrap();
    s.send_retraction("conv-a", "m-0").await; // slot 0: blocks on the held key
    s.send_inbound(inbound("conv-b", "k1", "m-1", 1, "SECRET-ORDER")).await; // slot 1
    s.send_retraction("conv-b", "m-1").await; // slot 2: must not run before slot 1's admission
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(row(&pool, "conv-b", "m-1").await.is_none(), "the Inbound has not been admitted, so nothing is stored");
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction WHERE conversation_ref = 'conv-b'").fetch_one(&pool).await.unwrap(),
        0,
        "the retraction of conv-b must still be waiting for its turn (no pending row)"
    );
    assert!(audit_reasons(&pool).await.is_empty(), "no frame has completed while slot 0 is stalled");
    holder.commit().await.unwrap();
    assert!(s.end().await.error.is_none());
    eventually("tombstoned", || async { row(&pool, "conv-b", "m-1").await == Some((serde_json::json!(""), true)) }).await;
    assert_eq!(audit_reasons(&pool).await[0], "retraction_pending", "frame 0 completed first (conv-a has no such message)");
}

/// The race the advisory key exists for, on the real path: hold the key; the Inbound reaches its persist (blocks), the retraction
/// frame is admitted behind it (its slot is free: the Inbound dropped its slot at admission) and blocks on the same key; release.
#[tokio::test]
async fn a_retraction_racing_the_persist_of_its_message_ends_tombstoned_either_way() {
    for round in 0..6 {
        let (pool, _g, _deps, mut s, _llm) = session_world(1, "none").await;
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(kubeclaw_store::conversation::conversation_messages_lock_key("chan-s", "conv-x"))
            .execute(&mut *holder)
            .await
            .unwrap();
        s.send_inbound(inbound("conv-x", "k1", "m-1", 1, "SECRET-X")).await;
        s.send_retraction("conv-x", "m-1").await;
        tokio::time::sleep(Duration::from_millis(400 + round * 30)).await; // vary the arrival order at the lock
        holder.commit().await.unwrap();
        assert!(s.end().await.error.is_none());
        eventually("tombstoned", || async { row(&pool, "conv-x", "m-1").await == Some((serde_json::json!(""), true)) }).await;
        assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap(), 0, "round {round}");
    }
}

/// Spec 11 / Ruling 9: the read loop never blocks on a retraction, a stalled retraction delays the admission of LATER Inbounds
/// (they hold later slots) but never loses them.
#[tokio::test]
async fn a_stalled_retraction_delays_a_later_inbound_but_never_loses_it_and_the_read_loop_keeps_reading() {
    let (pool, _g, _deps, mut s, _llm) = session_world(1, "none").await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(kubeclaw_store::conversation::conversation_messages_lock_key("chan-s", "conv-s"))
        .execute(&mut *holder)
        .await
        .unwrap();
    s.send_retraction("conv-s", "m-1").await;
    s.send_inbound(inbound("conv-other", "k1", "", 1, "later")).await;
    // The read loop is alive: an IdentityEvent behind both frames is applied inline, at once (audit row for the key change).
    s.tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::IdentityEvent(IdentityEvent {
            native_identity: "someone-else".into(), // not linked: audited as linked=0, alice is not flagged for re-link
            kind: 1,
            fingerprint: "new".into(),
        })),
    })
    .await
    .unwrap();
    eventually("the identity event was applied while the retraction is stalled", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = 'identity:key' AND reason LIKE 'key_changed;instance=chan-s%'")
            .fetch_one(&pool)
            .await
            .unwrap()
            > 0
    })
    .await;
    // The later Inbound is still queued behind the retraction's slot: no reply yet
    assert!(
        tokio::time::timeout(Duration::from_millis(700), s.stream.message()).await.is_err(),
        "the later Inbound must wait for the stalled retraction's slot"
    );
    holder.commit().await.unwrap();
    // ... and is served after release, as a normal turn
    assert!(s.end().await.error.is_none());
}

#[tokio::test]
async fn a_malformed_retraction_is_ignored_audited_and_does_not_end_the_session() {
    let (pool, _g, _deps, mut s, _llm) = session_world(1, "none").await;
    s.send_retraction("conv-m", "").await;
    s.send_retraction("conv-m", &"n".repeat(257)).await;
    s.send_retraction("", "m-1").await;
    s.send_retraction("conv-m", "a\0b").await;
    s.send_retraction(&"r".repeat(513), "m-1").await; // oversize ref: ignored, never an INSERT error in the pending primary key
    eventually("five ignored retractions audited", || async { audit_reasons(&pool).await.len() == 5 }).await;
    assert!(audit_reasons(&pool).await.iter().all(|r| r == "retraction_ignored"));
    // RED if audit_retraction ever embedded the ref or the id in resource, reason or via
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as("SELECT resource, reason, via FROM authz_audit").fetch_all(&pool).await.unwrap();
    let joined = format!("{rows:?}");
    for needle in ["conv-m".to_string(), "n".repeat(257), "r".repeat(513)] {
        assert!(!joined.contains(&needle), "{} leaked into the audit", &needle[..needle.len().min(12)]);
    }
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap(), 0);
    // positive control: the session still works
    s.send_inbound(inbound("conv-m", "k1", "m-ok", 1, "hello")).await;
    assert!(s.end().await.error.is_none());
}

/// Scoped to (instance, ref, id): the same ref and id on ANOTHER instance's conversation is untouched.
#[tokio::test]
async fn a_retraction_for_another_instances_conversation_changes_nothing() {
    let (pool, _g, _deps, s, _llm) = session_world(1, "none").await;
    insert_session_channel(&pool, "chan-t", "none").await;
    let other = load_or_create_conversation(&pool, "chan-t", "conv-z").await.unwrap();
    sqlx::query("INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'user', '\"keep me\"'::jsonb, 'm-1')")
        .bind(other.0)
        .execute(&pool)
        .await
        .unwrap();
    s.send_retraction("conv-z", "m-1").await; // from chan-s: there is no conv-z under chan-s
    eventually("recorded as pending for chan-s only", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction WHERE channel_instance_id = 'chan-s'").fetch_one(&pool).await.unwrap() == 1
    })
    .await;
    let kept: (serde_json::Value, bool) =
        sqlx::query_as("SELECT content, retracted_at IS NOT NULL FROM message WHERE conversation_id = $1").bind(other.0).fetch_one(&pool).await.unwrap();
    assert_eq!(kept, (serde_json::json!("keep me"), false));
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction WHERE channel_instance_id = 'chan-t'").fetch_one(&pool).await.unwrap(), 0);
}

/// Dropping the stream with a retraction queued behind a stalled lock must neither panic nor leak the gate slot of later frames.
#[tokio::test]
async fn the_session_ends_cleanly_with_a_retraction_in_flight() {
    let (pool, _g, _deps, s, _llm) = session_world(1, "none").await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(kubeclaw_store::conversation::conversation_messages_lock_key("chan-s", "conv-d"))
        .execute(&mut *holder)
        .await
        .unwrap();
    s.send_retraction("conv-d", "m-1").await;
    let Session { tx, mut stream } = s;
    drop(tx); // half-close: the coordinator's drain must not wait for the (unregistered) retraction task
    let ended = tokio::time::timeout(Duration::from_secs(10), async { while let Ok(Some(_)) = stream.message().await {} }).await;
    assert!(ended.is_ok(), "a half-closed session ends although a retraction is blocked: it is not registered with `inflight`");
    holder.commit().await.unwrap();
    eventually("the detached retraction still finishes", || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap() == 1
    })
    .await;
}

// ---------- the sweep ----------

#[tokio::test]
async fn the_sweep_purges_expired_pending_rows_and_reports_them() {
    let w = world().await;
    let deps = turn_deps(&w.pool, Arc::new(FakeLlm::scripted(vec![])), Arc::new(RecordingSink::default()));
    retract_message(&w.pool, "chan", "ref-1", "old").await.unwrap();
    retract_message(&w.pool, "chan", "ref-1", "fresh").await.unwrap();
    sqlx::query("UPDATE pending_retraction SET created_at = now() - interval '25 hours' WHERE native_message_id = 'old'")
        .execute(&w.pool)
        .await
        .unwrap();
    let report = sweep(&deps).await.unwrap();
    assert_eq!(report.pending_retractions_purged, 1);
    let left: Vec<String> = sqlx::query_scalar("SELECT native_message_id FROM pending_retraction").fetch_all(&w.pool).await.unwrap();
    assert_eq!(left, vec!["fresh"]);
    assert_eq!(sweep(&deps).await.unwrap(), SweepReport::default(), "idempotent: the next tick reports nothing");
}

// ---------- interactions (Task 14) ----------

/// A retraction takes the message's attachment handle with it: the `read_attachment` / `list_attachments` lookups
/// (`attachment_handle::resolve` / `list`, their only store access) stop finding it, the blob bytes are deleted, and a blob the
/// conversation ALSO attached to another message keeps resolving.
#[tokio::test]
async fn a_retracted_attachment_message_loses_its_blob_and_its_handle() {
    let w = world().await;
    let (only, shared) = ("a".repeat(64), "b".repeat(64));
    for s in [&only, &shared] {
        insert_blob(&w.pool, "chan", s, "image/png", 3, b"abc").await.unwrap();
    }
    let content = |shas: &[&String]| {
        serde_json::json!(shas.iter().map(|s| serde_json::json!({"type": "kubeclaw_attachment", "sha256": s, "mime": "image/png", "size": 3})).collect::<Vec<_>>())
    };
    let persist = |c: serde_json::Value, shas: Vec<String>, nid: &'static str| {
        let (pool, conv) = (w.pool.clone(), w.conv);
        async move {
            append_user_row(
                &pool,
                NewUserRow {
                    conversation: conv,
                    instance: "chan",
                    conversation_ref: "ref-1",
                    content: &c,
                    attachment_shas: &shas,
                    native_identity: None,
                    anonymous_inbound: false,
                    sender_principal: None,
                    native_message_id: Some(nid),
                    retained: &[],
                },
            )
            .await
            .unwrap()
        }
    };
    persist(content(&[&only, &shared]), vec![only.clone(), shared.clone()], "m-1").await;
    persist(content(&[&shared]), vec![shared.clone()], "m-2").await;
    let (h_only, h_shared) = (attachment_handle::handle_for(&only), attachment_handle::handle_for(&shared));
    assert!(attachment_handle::resolve(&w.pool, w.conv, &h_only).await.is_ok(), "control: resolves before the retraction");
    assert_eq!(attachment_handle::list(&w.pool, w.conv, 50).await.unwrap().len(), 2);

    let out = retract_message(&w.pool, "chan", "ref-1", "m-1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 1, .. }), "only the unshared blob is deleted: {out:?}");
    assert!(matches!(attachment_handle::resolve(&w.pool, w.conv, &h_only).await, Err(attachment_handle::ResolveError::NotFound)));
    let left = attachment_handle::list(&w.pool, w.conv, 50).await.unwrap();
    assert_eq!(left.iter().map(|s| s.handle.clone()).collect::<Vec<_>>(), vec![h_shared.clone()]);
    assert!(attachment_handle::resolve(&w.pool, w.conv, &h_shared).await.is_ok(), "m-2 still carries the shared blob");
    let bytes = kubeclaw_store::attachment::fetch_blob_bytes(&w.pool, "chan", &only).await.unwrap();
    assert!(bytes.is_none(), "the bytes are gone, not just unreachable");
}

/// A summary covering the retracted message is deleted, and the next turn's prompt neither contains the summary nor the text.
#[tokio::test]
async fn a_retraction_deletes_the_summary_that_covered_the_message_and_the_next_turn_runs_without_it() {
    let w = world().await;
    let sink = Arc::new(RecordingSink::default());
    let llm = Arc::new(FakeLlm::scripted(replies(2)));
    let deps = turn_deps(&w.pool, llm.clone(), sink.clone());
    run(&deps, turn_ctx(&w, "t-1", Some("m-1")), "SECRET-SUM-77").await;
    let last: i64 = sqlx::query_scalar("SELECT max(id) FROM message WHERE conversation_id = $1").bind(w.conv.0).fetch_one(&w.pool).await.unwrap();
    assert!(insert_summary_if_newer(&w.pool, w.conv, "SUMMARY mentions SECRET-SUM-77", last, 1, &[], 0, None).await.unwrap());
    let out = retract_message(&w.pool, "chan", "ref-1", "m-1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { summaries_deleted: 1, .. }), "{out:?}");
    run(&deps, turn_ctx(&w, "t-2", Some("m-2")), "next").await;
    let prompt = serde_json::to_string(&llm.requests().last().unwrap().messages).unwrap();
    assert!(!prompt.contains("SECRET-SUM-77") && !prompt.contains("SUMMARY"), "neither the text nor the summary that quoted it: {prompt}");
    assert!(prompt.contains("[message retracted by the sender]"));
}

/// Holds the FIRST model call open so a retraction can land while the turn is running.
struct GateFirstCall {
    inner: FakeLlm,
    entered: mpsc::UnboundedSender<()>,
    release: Arc<tokio::sync::Semaphore>,
    first: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl LlmProvider for GateFirstCall {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            let _ = self.entered.send(());
            self.release.acquire().await.unwrap().forget();
        }
        self.inner.complete(req).await
    }
}

/// Spec 17 (accepted limit), pinned so a change is deliberate: a retraction landing while the turn that read the message is
/// running does not change THAT turn (it already holds the text) and does not fail it; the next turn sees the placeholder.
#[tokio::test]
async fn a_retraction_during_a_running_turn_leaves_that_turn_alone_and_hides_the_message_from_the_next() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-s", "none").await;
    link_identity(&pool, "chan-s", "alice-native").await;
    let (entered_tx, mut entered) = mpsc::unbounded_channel();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let llm = Arc::new(GateFirstCall {
        inner: FakeLlm::scripted(replies(2)),
        entered: entered_tx,
        release: release.clone(),
        first: std::sync::atomic::AtomicBool::new(true),
    });
    let (_deps, _reg, addr) = spawn_server(pool.clone(), llm.clone(), |_| {}).await;
    let mut s = connect(addr, "chan-s").await;
    s.send_inbound(inbound("conv-f", "k1", "m-1", 1, "SECRET-FLIGHT")).await;
    tokio::time::timeout(Duration::from_secs(10), entered.recv()).await.expect("the model call started").unwrap();
    s.send_retraction("conv-f", "m-1").await;
    eventually("tombstoned while the turn runs", || async { row(&pool, "conv-f", "m-1").await == Some((serde_json::json!(""), true)) }).await;
    release.add_permits(1);
    let end = s.end().await;
    assert!(end.error.is_none(), "the in-flight turn is not failed by a retraction: {end:?}");
    let first_prompt = serde_json::to_string(&llm.inner.requests()[0].messages).unwrap();
    assert!(first_prompt.contains("SECRET-FLIGHT"), "the running turn already read the text (accepted limit, spec 17)");
    // the assistant reply row was stored normally
    let roles: Vec<String> = sqlx::query_scalar("SELECT m.role FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.conversation_ref = 'conv-f' ORDER BY m.id")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(roles, vec!["user", "assistant"]);
    s.send_inbound(inbound("conv-f", "k2", "m-2", 1, "again")).await;
    assert!(s.end().await.error.is_none());
    let second = serde_json::to_string(&llm.inner.requests()[1].messages).unwrap();
    assert!(second.contains("[message retracted by the sender]") && !second.contains("SECRET-FLIGHT"), "{second}");
}

/// Replaying the same retraction is harmless: the second finds only a retracted row and is `Ignored` (A27), recording no pending
/// row, so it cannot tombstone a LATER message that reuses the same id.
#[tokio::test]
async fn a_replayed_retraction_changes_nothing_further() {
    let (pool, _g, _deps, mut s, _llm) = session_world(1, "none").await;
    s.send_inbound(inbound("conv-rp", "k1", "m-1", 1, "SECRET-RP")).await;
    assert!(s.end().await.error.is_none());
    s.send_retraction("conv-rp", "m-1").await;
    eventually("first retraction applied", || async { row(&pool, "conv-rp", "m-1").await == Some((serde_json::json!(""), true)) }).await;
    let epoch_after_first: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE conversation_ref = 'conv-rp'").fetch_one(&pool).await.unwrap();
    s.send_retraction("conv-rp", "m-1").await;
    eventually("second retraction ignored", || async { audit_reasons(&pool).await == vec!["message_retracted", "retraction_ignored"] }).await;
    let epoch_after_second: i32 = sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE conversation_ref = 'conv-rp'").fetch_one(&pool).await.unwrap();
    assert_eq!(epoch_after_second, epoch_after_first, "an ignored replay does not bump the epoch");
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap();
    assert_eq!(pending, 0, "a replay leaves no pending row");
    assert_eq!(row(&pool, "conv-rp", "m-1").await, Some((serde_json::json!(""), true)));
}

/// Spec A26 (the channel is `adapter_attested`: an unverified channel's ceiling would stop the guard from being called at all): the conversation kind is recorded at `run_accepted`, BEFORE the guards run. A FIRST message that an `on_turn_pre`
/// guard denies therefore still leaves `conversation.kind` set (the claim for the conversation is not lost to a veto), while no
/// message row is persisted and the model never runs.
#[tokio::test]
async fn a_first_message_denied_by_an_on_turn_pre_guard_still_records_the_conversation_kind() {
    let (pool, _g) = kubeclaw_test_support::fresh_db_with(sqlx::postgres::PgPoolOptions::new().max_connections(8)).await;
    insert_session_channel(&pool, "chan-s", "adapter_attested").await;
    let user = link_identity(&pool, "chan-s", "alice-native").await;
    common::seed_capability(&pool, "ga", "http://ga.test/mcp", &["kubeclaw.on_turn_pre"]).await;
    common::grant_both(&pool, &PrincipalId(user), "chan-s", "capability:ga").await;
    // the channel is not strongly verified, so its ceiling role must also reach the guard
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', 'capability:ga' FROM role WHERE name = 'attested-ceiling'")
        .execute(&pool)
        .await
        .unwrap();
    let guard = FakeCapability::new(vec![], HashMap::new()).with_endpoint_answer(
        "http://ga.test/mcp",
        "kubeclaw.on_turn_pre",
        kubeclaw_coordinator::CallResult { content: serde_json::json!([]), is_error: false, structured_content: None },
        Some(serde_json::json!({"kubeclaw/verdict": "deny", "kubeclaw/user_message": "no"})),
    );
    let llm = Arc::new(FakeLlm::scripted(replies(1)));
    let guard = Arc::new(guard);
    let (_deps, _reg, addr) = spawn_server(pool.clone(), llm.clone(), |d| {
        d.capabilities = guard;
        d.keyring = Some(KeyRing::generate("rich")); // the guard call mints an identity token
    })
    .await;
    let mut s = connect(addr, "chan-s").await;
    s.send_inbound(inbound("conv-deny", "k1", "m-1", 1, "VETO-ME")).await;
    let end = s.end().await;
    assert_eq!(end.error.as_ref().map(|e| e.message.as_str()), Some("ga: no"), "control: the guard really denied the turn: {end:?}");
    assert!(llm.requests().is_empty(), "the model never ran");
    assert_eq!(user_native_id(&pool, "conv-deny").await, Vec::<Option<String>>::new(), "nothing persisted for the vetoed message");
    assert_eq!(kind_of(&pool, "conv-deny").await, Some(Some(1)), "kind recorded at run_accepted, before the guard");
}
