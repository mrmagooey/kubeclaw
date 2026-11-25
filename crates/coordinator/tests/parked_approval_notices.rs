//! Parked approval notices and channel decisions (docs/specs/2026-11-25-v2-parked-approval-notices.md A1-A7, A12): a background run parks on a
//! gated call, the notice worker posts ONE `kubeclaw:` notice to the run's conversation over a real `ChannelServiceImpl` session, and the owner
//! answers `/deny CODE` (and, when the notice showed the full arguments, `/approve CODE`) in that conversation.
//!
//! The parking harness is cycle 7's (`agent_run_resume_approval.rs`: a model `Router`, `agent_pass`, a gated capability tool) with a real
//! registry sink instead of a recording one. The notice worker is driven by hand (`run_parked_notice_pass`), never by its timer.

mod common;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use common::approvals_world::{seed_password, PASSWORD};
use common::{grant_both, insert_tool, insert_user};
use kubeclaw_coordinator::capability::CallResult;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::config::BackgroundConfig;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::{CompletionRequest, CompletionStream, FakeLlm, LlmProvider, StreamEvent};
use kubeclaw_coordinator::parked_notice::{run_parked_notice_pass, SEND_BOUND};
use kubeclaw_coordinator::task::agent_pass;
use kubeclaw_coordinator::task::background::BackgroundJobs;
use kubeclaw_coordinator::turn::agent::SYSTEM_PREFIX;
use kubeclaw_coordinator::turn::approval::{ParkedNoticeInput, ParkedNoticeSettings};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::{run_turn, OutboundRich, OutboundSink, TurnKind};
use kubeclaw_coordinator::{ConnectionRegistry, FakeCapability, McpTool, RegistryOutboundSink, RouteOutcome, TurnDeps};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{channel_msg, coordinator_msg, ChannelMsg, ConversationKind, Features, Inbound, OutboundEnd, Register};
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

const START: &str = "kubeclaw/start_agent";
const WAIT: Duration = Duration::from_secs(30);
const INSTANCE: &str = "chan-1";
const CONV: &str = "thread-1";
const ALICE: &str = "alice-native";
const BOB: &str = "bob-native";
const NO_MATCH: &str = "No pending approval matches that code.";
const IN_UI: &str = "Approve this request in the approval UI.";
const DECLINED: &str = "The user declined this tool call.";
const NOTICE_HEAD: &str = "kubeclaw: A background task";
const RESOLVED_HEAD: &str = "kubeclaw: The request to call";

// ------------------------------------------------------------------------------------------------ the model

struct Router {
    parent: FakeLlm,
    runs: Mutex<VecDeque<Vec<StreamEvent>>>,
    reqs: Mutex<Vec<CompletionRequest>>,
}

#[async_trait]
impl LlmProvider for Router {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if !req.system.as_deref().is_some_and(|s| s.starts_with(SYSTEM_PREFIX)) {
            return self.parent.complete(req).await;
        }
        let next = self.runs.lock().unwrap().pop_front();
        self.reqs.lock().unwrap().push(req);
        let events = next.ok_or_else(|| anyhow::anyhow!("Router: no scripted run turn"))?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok).collect::<Vec<_>>())))
    }
    fn supports_images(&self) -> bool {
        true
    }
}

fn text(t: &str) -> Vec<StreamEvent> {
    vec![StreamEvent::TextDelta(t.to_string()), StreamEvent::End { stop_reason: "end_turn".into() }]
}

/// The batch every test parks: `plain`, then the gated `mail__send`, then `plain`.
fn park_batch(to: &str) -> Vec<StreamEvent> {
    let mut ev: Vec<StreamEvent> = [("a", "plain", json!({})), ("g", "mail__send", json!({"to": to})), ("b", "plain", json!({}))]
        .into_iter()
        .map(|(id, name, args)| StreamEvent::ToolCall { id: id.to_string(), name: name.to_string(), arguments: args })
        .collect();
    ev.push(StreamEvent::End { stop_reason: "tool_use".into() });
    ev
}

fn parent_script(profile: &str, starts: usize) -> Vec<Vec<StreamEvent>> {
    let mut calls: Vec<StreamEvent> = (1..=starts)
        .map(|i| StreamEvent::ToolCall { id: format!("c{i}"), name: START.into(), arguments: json!({"profile": profile, "task": format!("go {i}")}) })
        .collect();
    calls.push(StreamEvent::End { stop_reason: "tool_use".into() });
    vec![calls, text("started")]
}

// ------------------------------------------------------------------------------------------------ logs

#[derive(Clone)]
struct Cap(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Cap {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Cap {
    type Writer = Cap;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn log_buf() -> Arc<Mutex<Vec<u8>>> {
    static BUF: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt().with_writer(Cap(buf.clone())).with_ansi(false).with_max_level(tracing::Level::DEBUG).finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buf
    })
    .clone()
}

fn all_log() -> String {
    String::from_utf8_lossy(&log_buf().lock().unwrap()).into_owned()
}

// ------------------------------------------------------------------------------------------------ the world

/// What the adapter session received: every End with the conversation of its Start.
type Ends = Arc<Mutex<Vec<(String, OutboundEnd)>>>;

struct H {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    deps: Arc<TurnDeps>,
    router: Arc<Router>,
    cap: Arc<FakeCapability>,
    tx: mpsc::Sender<ChannelMsg>,
    ends: Ends,
    admin: SocketAddr,
    alice_token: String,
    http: reqwest::Client,
    next_key: std::sync::atomic::AtomicU32,
}

async fn link_user(pool: &PgPool, name: &str, native: &str) -> PrincipalId {
    let id = insert_user(pool, name).await;
    seed_password(pool, id).await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{INSTANCE}"))
        .bind(native)
        .bind(id.0)
        .execute(pool)
        .await
        .unwrap();
    id
}

/// alice and bob on `chan-1` (a `none` channel); alice holds `kubeclaw/start_agent`, the profile, the registry tool `plain` and the capability
/// `mail` whose `send` is approval-gated. The parent turn started a background run on the conversation `thread-1`, and one agent pass parked it.
async fn world(profile: &str, runs: Vec<Vec<StreamEvent>>, settings: ParkedNoticeSettings, ttl: Duration) -> H {
    let h = world_unparked(profile, runs, settings, ttl).await;
    pass(&h).await;
    wait_status(&h.pool, "waiting").await;
    h
}

async fn world_unparked(profile: &str, runs: Vec<Vec<StreamEvent>>, settings: ParkedNoticeSettings, ttl: Duration) -> H {
    world_gen(profile, runs, settings, ttl, kubeclaw_coordinator::turn::approval::generate_code, 1).await
}

/// `world_unparked` with the channel-code generator replaced (the test seam of `TurnControl::with_code_generator`), and the parent turn
/// starting `starts` background runs.
async fn world_gen(profile: &str, runs: Vec<Vec<StreamEvent>>, settings: ParkedNoticeSettings, ttl: Duration, generator: fn() -> String, starts: usize) -> H {
    let _ = log_buf();
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let cred = format!("cred-{}", Uuid::new_v4().simple());
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ('pn-type', $1, 'brokered', 'none', '{}'::jsonb)")
        .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, 'pn-type', '{}'::jsonb, $2)")
        .bind(INSTANCE)
        .bind(kubeclaw_store::registry::hash_credential(&cred))
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())")
        .bind(INSTANCE)
        .execute(&pool)
        .await
        .unwrap();
    let alice = link_user(&pool, "alice", ALICE).await;
    link_user(&pool, "bob", BOB).await;
    insert_tool(&pool, "plain").await;
    common::seed_capability(&pool, "mail", "http://mail.test/mcp", &[]).await;
    sqlx::query("UPDATE capability_manifest SET approval_tools = '[\"send\"]'::jsonb WHERE name = 'mail'").execute(&pool).await.unwrap();
    agent_profile::put(
        &pool,
        &AgentProfile {
            name: profile.to_string(),
            description: format!("the {profile} profile"),
            system_prompt: "Be brief.".to_string(),
            model: None,
            tools: vec!["*".to_string()],
            max_iterations: 10,
            max_output_tokens: None,
            timeout_seconds: 300,
            default_deadline_seconds: 3600,
            modes: AgentMode::Both,
            updated_at: chrono::Utc::now(),
        },
    )
    .await
    .unwrap();
    for resource in ["tool:plain", "capability:mail", &format!("tool:{START}"), &format!("agent:{profile}")] {
        grant_both(&pool, &alice, INSTANCE, resource).await;
        // A `none` channel is capped by the unverified-ceiling role (empty by default).
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', $1 FROM role WHERE name = 'unverified-ceiling'").bind(resource).execute(&pool).await.unwrap();
    }

    let router = Arc::new(Router { parent: FakeLlm::scripted(parent_script(profile, starts)), runs: Mutex::new(runs.into()), reqs: Mutex::default() });
    let out = |n: &str| JobResult::Ok(json!({"content": [{"type": "text", "text": format!("{n}-out")}], "isError": false}));
    let jobs = Arc::new(FakeJobRunner::new(HashMap::from([("plain".to_string(), out("plain"))])));
    let send = McpTool { name: "send".into(), description: "d".into(), input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}) };
    let results = HashMap::from([("send".to_string(), CallResult { content: json!([{"type": "text", "text": "mail-sent"}]), is_error: false })]);
    let cap = Arc::new(FakeCapability::new(vec![send], results));
    let turns = Arc::new(TurnControl::default().with_agent_run_approval(ttl).with_parked_notices(settings).with_code_generator(generator));
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let mut d = common::rich_deps(pool.clone(), router.clone(), cap.clone(), sink.clone());
    d.jobs = jobs;
    d.turn_control = turns.clone();
    d.background = Arc::new(BackgroundJobs::new(BackgroundConfig {
        poll_interval: Duration::from_millis(25),
        agent_run_lease: Duration::from_secs(60),
        agent_run_max_resumes: 0,
        ..Default::default()
    }));
    let deps = Arc::new(d);
    let grpc = serve(ChannelServiceImpl::new(registry, deps.clone(), sink)).await;
    let (tx, ends) = connect(grpc, &cred).await;
    let admin = common::spawn_admin_server_tuned(pool.clone(), turns, |s| s).await;
    let alice_token = common::http_login(admin, "alice", PASSWORD).await;
    let h = H { pool, _g: g, deps, router, cap, tx, ends, admin, alice_token, http: reqwest::Client::new(), next_key: 0.into() };
    let mut ctx = common::turn_ctx(&h.pool, alice, INSTANCE, CONV).await;
    ctx.kind = TurnKind::Inbound;
    tokio::time::timeout(WAIT, run_turn(&h.deps, ctx, Some("hi".to_string()), Vec::new())).await.expect("the parent turn").expect("the parent turn");
    h
}

/// A bare pending parked request of `principal` in the world's conversation, holding `code` (no run: only lookups and collisions see it).
async fn insert_decoy(pool: &PgPool, principal: Uuid, code: &str) {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, expires_at, parked, channel_code_hash) \
         VALUES ($1, $2, 't', $3, $4, 'mail__send', '{}'::jsonb, '[]'::jsonb, 'abc', now() + interval '1 hour', true, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(principal)
    .bind(INSTANCE)
    .bind(CONV)
    .bind(kubeclaw_coordinator::turn::approval::code_hash(code))
    .execute(pool)
    .await
    .unwrap();
}

async fn serve(service: ChannelServiceImpl) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder().add_service(ChannelServiceServer::new(service)).serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)).await.unwrap();
    });
    addr
}

/// Registers the adapter session and collects everything it receives.
async fn connect(addr: SocketAddr, cred: &str) -> (mpsc::Sender<ChannelMsg>, Ends) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}")).await.unwrap();
    let (tx, rx) = mpsc::channel(32);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: INSTANCE.into(),
            channel_type: "pn-type".into(),
            version: "0.0.0".into(),
            features: Some(Features { max_message_bytes: 65_536, ..Default::default() }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut().insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    match stream.message().await.unwrap().unwrap().payload {
        Some(coordinator_msg::Payload::Registered(_)) => {}
        other => panic!("the first frame must be Registered, got {other:?}"),
    }
    let ends: Ends = Arc::default();
    let seen = ends.clone();
    tokio::spawn(async move {
        let mut starts: HashMap<String, String> = HashMap::new();
        while let Ok(Some(m)) = stream.message().await {
            match m.payload {
                Some(coordinator_msg::Payload::OutboundStart(s)) => {
                    starts.insert(s.turn_id.clone(), s.conversation_ref.clone());
                }
                Some(coordinator_msg::Payload::OutboundEnd(e)) => {
                    let conv = starts.get(&e.turn_id).cloned().unwrap_or_default();
                    seen.lock().unwrap().push((conv, e));
                }
                _ => {}
            }
        }
    });
    (tx, ends)
}

// ------------------------------------------------------------------------------------------------ driving

async fn pass(h: &H) {
    tokio::time::timeout(WAIT, agent_pass(&h.deps)).await.expect("the agent pass must not hang");
}

async fn idle(h: &H) {
    tokio::time::timeout(WAIT, h.deps.background.wait_agents_idle()).await.expect("the background runs drain");
}

async fn resume(h: &H) {
    pass(h).await;
    idle(h).await;
}

async fn wait_status(pool: &PgPool, status: &str) {
    tokio::time::timeout(WAIT, async {
        while run_status(pool).await != status {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the run never became {status}"));
}

async fn run_status(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT status FROM agent_run").fetch_one(pool).await.unwrap()
}

/// `(id, state, resolution, digest)` of the one approval request.
async fn the_request(pool: &PgPool) -> (Uuid, String, Option<String>, String) {
    let r: Vec<(Uuid, String, Option<String>, String)> = sqlx::query_as("SELECT id, state, resolution, arguments_sha256 FROM approval_request").fetch_all(pool).await.unwrap();
    assert_eq!(r.len(), 1, "{r:?}");
    r.into_iter().next().unwrap()
}

async fn notice_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM approval_notice").fetch_one(pool).await.unwrap()
}

/// One notice pass over the real session; returns how many were sent.
async fn deliver(h: &H) -> usize {
    let sent = tokio::time::timeout(WAIT, run_parked_notice_pass(&h.pool, h.deps.outbound.as_ref(), Some(h.deps.turn_control.approvals()))).await.expect("the pass must not hang").expect("the pass");
    // The adapter session reads on its own task: give what was sent time to arrive before the callers count it.
    tokio::time::sleep(Duration::from_millis(300)).await;
    sent
}

/// The notices (`kubeclaw: A background task ...`) the adapter received, with their conversation.
fn notices(h: &H) -> Vec<(String, String)> {
    h.ends.lock().unwrap().iter().filter(|(_, e)| e.text.starts_with(NOTICE_HEAD)).map(|(c, e)| (c.clone(), e.text.clone())).collect()
}

fn resolved_notices(h: &H) -> Vec<String> {
    h.ends.lock().unwrap().iter().filter(|(_, e)| e.text.starts_with(RESOLVED_HEAD)).map(|(_, e)| e.text.clone()).collect()
}

/// The code inside a notice (`/deny CODE`).
fn code_of(notice: &str) -> String {
    let at = notice.find("/deny ").expect("a deny instruction") + "/deny ".len();
    notice[at..at + 6].to_string()
}

/// Parks, delivers and returns the single notice text and its code.
async fn announced(h: &H) -> (String, String) {
    assert_eq!(deliver(h).await, 1, "one notice is sent");
    let n = notices(h);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].0, CONV, "the notice goes to the run's own conversation");
    let code = code_of(&n[0].1);
    (n[0].1.clone(), code)
}

/// A reply of the coordinator to a command: Approved./Denied./the UI hint, or an error End (`code: message`).
fn is_reply(e: &OutboundEnd) -> bool {
    e.error.is_some() && e.text.is_empty() || e.text == "Approved." || e.text == "Denied." || e.text == IN_UI
}

fn render(e: &OutboundEnd) -> String {
    match &e.error {
        Some(x) => format!("{}: {}", x.code, x.message),
        None => e.text.clone(),
    }
}

/// Sends `text` as `native` in `conv` and returns the coordinator's reply to it.
async fn say(h: &H, native: &str, conv: &str, text: &str) -> String {
    let before = h.ends.lock().unwrap().iter().filter(|(c, e)| c == conv && is_reply(e)).count();
    let key = h.next_key.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    h.tx
        .send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(Inbound {
                conversation_ref: conv.into(),
                native_identity: native.into(),
                text: text.into(),
                idempotency_key: format!("k-{key}"),
                conversation_kind: ConversationKind::Direct as i32,
                ..Default::default()
            })),
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            {
                let ends = h.ends.lock().unwrap();
                let replies: Vec<&OutboundEnd> = ends.iter().filter(|(c, e)| c == conv && is_reply(e)).map(|(_, e)| e).collect();
                if replies.len() > before {
                    return render(replies[before]);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no reply to {text:?}"))
}

/// The one failure reply of every command that matches nothing.
fn failure() -> String {
    format!("no_pending_approval: {NO_MATCH}")
}

async fn api(h: &H, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let url = format!("http://{}{path}", h.admin);
    let req = if method == "GET" { h.http.get(url) } else { h.http.post(url) }.bearer_auth(&h.alice_token);
    let req = match body {
        Some(b) => req.json(&b),
        None => req,
    };
    let r = req.send().await.unwrap();
    (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
}

async fn api_decide(h: &H, id: Uuid, decision: &str, sha: &str) -> (u16, Value) {
    api(h, "POST", &format!("/v1/approvals/{id}/decision"), Some(json!({"decision": decision, "arguments_sha256": sha}))).await
}

fn sends(h: &H) -> Vec<Value> {
    h.cap.arguments().into_iter().filter(|(e, _)| e == "http://mail.test/mcp").map(|(_, a)| a).collect()
}

/// The text of the `tool_result` answering `id` in the run's last model request.
fn last_result(h: &H, id: &str) -> Vec<String> {
    let reqs = h.router.reqs.lock().unwrap();
    reqs.last()
        .expect("a run request")
        .messages
        .iter()
        .flat_map(|m| m.content.as_array().cloned().unwrap_or_default())
        .filter(|b| b["type"] == "tool_result" && b["tool_use_id"] == id)
        .map(|b| b["content"].as_str().unwrap_or_default().to_string())
        .collect()
}

fn args_mode() -> ParkedNoticeSettings {
    ParkedNoticeSettings { enabled: true, arguments: true, ui_url: Some("https://ui.example.com/kca".into()) }
}

fn default_mode() -> ParkedNoticeSettings {
    ParkedNoticeSettings { enabled: true, arguments: false, ui_url: Some("https://ui.example.com/kca".into()) }
}

fn run_ok(extra: Vec<Vec<StreamEvent>>) -> Vec<Vec<StreamEvent>> {
    let mut v = vec![park_batch("x@y")];
    v.extend(extra);
    v
}

const HOUR: Duration = Duration::from_secs(3600);

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_park_posts_exactly_one_notice_with_the_fingerprint_and_no_arguments() {
    let h = world("pn_default", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, sha) = the_request(&h.pool).await;
    let (n, code) = announced(&h).await;
    assert!(n.starts_with("kubeclaw: A background task (profile `pn_default`) is waiting for your approval to call `mail__send` "), "{n}");
    assert!(n.contains(&format!("(arguments fingerprint `{}`)", &sha[..12])), "{n}");
    assert!(n.contains(&format!("approval UI: https://ui.example.com/kca#approval={id}")), "{n}");
    assert!(n.contains(&format!("To refuse it here, reply: /deny {code}. Expires at ")) && n.ends_with(" UTC."), "{n}");
    assert!(!n.contains("x@y") && !n.contains("/approve") && !n.contains('{'), "no arguments, no approve: {n}");
    // At-least-once, but only one while it is delivered: a second pass has nothing to send.
    assert_eq!(deliver(&h).await, 0);
    assert_eq!(notices(&h).len(), 1);
    let announced: bool = sqlx::query_scalar("SELECT announced_at IS NOT NULL FROM approval_request").fetch_one(&h.pool).await.unwrap();
    assert!(announced);
    assert_eq!(notice_rows(&h.pool).await, 0, "the delivered notice is gone (the code is not kept)");
    let (code_status, one) = api(&h, "GET", &format!("/v1/approvals/{id}"), None).await;
    assert_eq!((code_status, one["announced"].clone()), (200, json!(true)), "{one}");
}

#[tokio::test]
async fn arguments_mode_adds_the_arguments_and_approve() {
    let h = world("pn_args", run_ok(vec![text("REPORT")]), args_mode(), HOUR).await;
    let (n, code) = announced(&h).await;
    assert!(n.contains("with these arguments:\n{\"to\":\"x@y\"}\n"), "{n}");
    assert!(n.contains(&format!("To allow it, reply: /approve {code}. To refuse it, reply: /deny {code}. Expires at ")), "{n}");
    let approve: bool = sqlx::query_scalar("SELECT channel_approve FROM approval_request").fetch_one(&h.pool).await.unwrap();
    assert!(approve);
}

#[test]
fn oversized_arguments_fall_back_to_the_deny_only_text() {
    let settings = args_mode();
    let big = format!("{{\"to\":\"{}\"}}", "x".repeat(4000));
    let input = |args: &str, max| ParkedNoticeInput {
        approval_id: Uuid::nil(),
        tool: "mail__send",
        profile: "p",
        canonical_args: Box::leak(args.to_string().into_boxed_str()),
        arguments_sha256: "0123456789abcdef0123",
        code: "AB2CD3",
        expires_at: chrono::DateTime::parse_from_rfc3339("2026-11-25T13:45:00Z").unwrap().into(),
        max_args_bytes: max,
    };
    let (t, approve) = kubeclaw_coordinator::turn::approval::render_parked_notice(&settings, &input(&big, 4000));
    assert!(!approve && !t.contains("/approve") && !t.contains("xxxx") && t.contains("/deny AB2CD3"), "{t}");
    assert_eq!(
        t,
        "kubeclaw: A background task (profile `p`) is waiting for your approval to call `mail__send` (arguments fingerprint `0123456789ab`). \
         Review and approve it in the approval UI: https://ui.example.com/kca#approval=00000000-0000-0000-0000-000000000000. \
         To refuse it here, reply: /deny AB2CD3. Expires at 2026-11-25 13:45 UTC."
    );
    let (t, approve) = kubeclaw_coordinator::turn::approval::render_parked_notice(&settings, &input("{\"a\":1}", 4000));
    assert!(approve && t.contains("{\"a\":1}") && t.contains("/approve AB2CD3"), "{t}");
    // Exactly at the ceiling still fits; one over does not.
    assert!(kubeclaw_coordinator::turn::approval::render_parked_notice(&settings, &input(&big, big.len())).1);
    assert!(!kubeclaw_coordinator::turn::approval::render_parked_notice(&settings, &input(&big, big.len() - 1)).1);
    // No link configured: no link, and the default wording is the specified one.
    let none = ParkedNoticeSettings { enabled: true, arguments: false, ui_url: None };
    let (t, _) = kubeclaw_coordinator::turn::approval::render_parked_notice(&none, &input("{}", 4000));
    assert!(t.contains("Review and approve it in the approval UI. To refuse it here"), "{t}");
}

#[tokio::test]
async fn deny_by_the_owner_denies_the_request_and_sends_no_resolved_notice() {
    let h = world("pn_deny", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, _) = the_request(&h.pool).await;
    let (_, code) = announced(&h).await;
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {}", code.to_lowercase())).await, "Denied.", "the code is case-insensitive like the main prompt's");
    let (_, state, resolution, _) = the_request(&h.pool).await;
    assert_eq!((state.as_str(), resolution.as_deref()), ("denied", Some("channel")));
    let audit: Vec<(String, Option<String>)> = sqlx::query_as("SELECT reason, via FROM authz_audit WHERE resource LIKE 'approval:%'").fetch_all(&h.pool).await.unwrap();
    assert_eq!(audit, vec![("denied".to_string(), Some(format!("channel:{INSTANCE}")))]);
    assert_eq!(deliver(&h).await, 0, "the decider got a reply: no follow-up");
    assert!(resolved_notices(&h).is_empty());
    assert_eq!(notice_rows(&h.pool).await, 0);
    // The code is spent.
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {code}")).await, failure());
    // The run resumes with the refusal and finishes.
    resume(&h).await;
    assert_eq!(run_status(&h.pool).await, "completed");
    assert_eq!(last_result(&h, "g"), vec![DECLINED.to_string()]);
    assert!(sends(&h).is_empty());
    assert!(resolved_notices(&h).is_empty());
    let _ = id;
}

#[tokio::test]
async fn approve_in_the_default_mode_points_to_the_ui_and_moves_nothing() {
    let h = world("pn_noapprove", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, IN_UI);
    let (_, state, _, _) = the_request(&h.pool).await;
    assert_eq!(state, "pending");
    assert_eq!(run_status(&h.pool).await, "waiting");
    // The code still works for /deny afterwards.
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {code}")).await, "Denied.");
}

#[tokio::test]
async fn approve_in_the_arguments_mode_approves_and_the_run_completes() {
    let h = world("pn_approve", run_ok(vec![text("REPORT")]), args_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, "Approved.");
    let (_, state, resolution, _) = the_request(&h.pool).await;
    assert_eq!((state.as_str(), resolution.as_deref()), ("approved", Some("channel")));
    resume(&h).await;
    assert_eq!(run_status(&h.pool).await, "completed");
    assert_eq!(sends(&h), vec![json!({"to": "x@y"})], "the approved call ran exactly once with the shown arguments");
    assert!(resolved_notices(&h).is_empty(), "no follow-up after a channel decision");
}

#[tokio::test]
async fn a_wrong_code_another_conversation_another_principal_or_an_expired_request_get_the_failure_text() {
    let h = world("pn_scope", run_ok(vec![text("REPORT")]), args_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    let wrong = if code.starts_with('A') { "BBBBBB" } else { "AAAAAA" };
    let fail = failure();
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {wrong}")).await, fail, "a wrong code");
    assert_eq!(say(&h, ALICE, CONV, "/deny nope").await, fail, "a malformed code");
    assert_eq!(say(&h, ALICE, "thread-2", &format!("/approve {code}")).await, fail, "another conversation");
    assert_eq!(say(&h, ALICE, "thread-2", &format!("/deny {code}")).await, fail, "another conversation");
    assert_eq!(say(&h, BOB, CONV, &format!("/approve {code}")).await, fail, "another principal in the same conversation");
    assert_eq!(say(&h, BOB, CONV, &format!("/deny {code}")).await, fail, "another principal in the same conversation");
    let (id, state, _, _) = the_request(&h.pool).await;
    assert_eq!(state, "pending", "nothing moved");
    assert_eq!(run_status(&h.pool).await, "waiting");
    // Expired (not yet swept): the request is no longer decidable.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 minute' WHERE id = $1").bind(id).execute(&h.pool).await.unwrap();
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, fail, "an expired request");
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {code}")).await, fail, "an expired request");
    assert!(sends(&h).is_empty());
}

/// The lookup's own principal filter (not only the decision's owner check): in the default mode a stranger who found the code must get the
/// failure text, never the "approve in the UI" hint, which would confirm that the code exists.
#[tokio::test]
async fn another_principal_learns_nothing_about_a_code_not_even_the_ui_hint() {
    let h = world("pn_oracle", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    assert_eq!(say(&h, BOB, CONV, &format!("/approve {code}")).await, failure(), "no oracle for another principal");
    assert_eq!(say(&h, BOB, CONV, &format!("/deny {code}")).await, failure());
    assert_eq!(the_request(&h.pool).await.1, "pending");
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, IN_UI, "the owner still gets the hint");
}

/// The principal id of a linked native identity.
async fn principal_of(pool: &PgPool, native: &str) -> Uuid {
    sqlx::query_scalar("SELECT user_id FROM identity WHERE subject = $1").bind(native).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn ten_failed_codes_lock_the_key_out_for_that_principal_only() {
    let h = world("pn_limit", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    let fail = failure();
    let wrong = if code.starts_with('A') { "BBBBBB" } else { "AAAAAA" };
    // Bob owns a pending parked request of his own in the same conversation (a bare row: only the lookup is exercised, the default mode
    // answers `/approve` with the UI hint).
    let bob_code = if code == "BCD234" { "BCD235" } else { "BCD234" };
    insert_decoy(&h.pool, principal_of(&h.pool, BOB).await, bob_code).await;
    for i in 0..10 {
        assert_eq!(say(&h, ALICE, CONV, &format!("/deny {wrong}")).await, fail, "failure {i}");
    }
    // The right code is now answered with the failure text, without a lookup, and nothing moves.
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {code}")).await, fail, "blocked");
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, fail, "blocked, also for /approve");
    let state: String = sqlx::query_scalar("SELECT state FROM approval_request WHERE agent_run_id IS NOT NULL").fetch_one(&h.pool).await.unwrap();
    assert_eq!(state, "pending");
    // Alice's block is not bob's: bob's wrong codes fail normally and his own CORRECT code is still looked up and found.
    assert_eq!(say(&h, BOB, CONV, &format!("/deny {wrong}")).await, fail);
    assert_eq!(say(&h, BOB, CONV, &format!("/approve {bob_code}")).await, IN_UI, "bob is not blocked");
}

/// Only failed PARKED lookups count. Nine of them, then a registry match of a live main-turn approval of the same conversation, a parked
/// hit answered with the UI hint and another registry match: none of these count, so the tenth parked lookup (the right code) still decides.
/// (Counting registry matches or UI hints would make the tenth call the tenth recorded failure and block it.)
#[tokio::test]
async fn registry_matches_and_ui_hints_are_not_counted_by_the_limiter() {
    use kubeclaw_coordinator::turn::approval::{ApprovalState, ApprovalView};
    use kubeclaw_coordinator::turn::control::{Owner, SlotKey};
    let h = world("pn_limit9", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (_, code) = announced(&h).await;
    let wrong = if code.starts_with('A') { "BBBBBB" } else { "AAAAAA" };
    let alice = kubeclaw_store::PrincipalId(principal_of(&h.pool, ALICE).await);
    let key = SlotKey::new(INSTANCE, CONV);
    let register = |n: u128| {
        let view = ApprovalView {
            id: Uuid::from_u128(n),
            principal: alice,
            state: ApprovalState::Pending,
            resolution: None,
            tool: "mail__send".into(),
            source: json!({}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            turn_id: "main-turn".into(),
            channel_instance: INSTANCE.into(),
            conversation_ref: CONV.into(),
            created_at: chrono::Utc::now(),
            expires_at: chrono::Utc::now(),
            decided_at: None,
            rationale: None,
            agent_run: None,
            parked: false,
            announced: false,
        };
        h.deps.turn_control.approvals().register(&key, Owner::new(alice, ALICE), view, "{}".into(), HOUR).expect("the slot is free")
    };
    let live = register(1);
    for i in 0..9 {
        assert_eq!(say(&h, ALICE, CONV, &format!("/deny {wrong}")).await, failure(), "parked miss {i}");
    }
    // A registry match (the live main-turn code wins and never reaches the parked path).
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {}", live.code)).await, "Approved.");
    // A parked hit answered with the UI hint (default mode): a found code is not a failure.
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, IN_UI);
    let again = register(2);
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {}", again.code)).await, "Denied.");
    assert_eq!(say(&h, ALICE, CONV, &format!("/approve {code}")).await, IN_UI);
    // Nine recorded failures: the tenth lookup is not blocked and decides.
    assert_eq!(say(&h, ALICE, CONV, &format!("/deny {code}")).await, "Denied.", "nine failures do not lock");
    drop((live, again));
}

#[tokio::test]
async fn deciding_through_the_api_after_the_notice_sends_exactly_one_resolved_notice() {
    let h = world("pn_api", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, sha) = the_request(&h.pool).await;
    let _ = announced(&h).await;
    let (status, v) = api_decide(&h, id, "deny", &sha).await;
    assert_eq!((status, v["resolution"].as_str()), (200, Some("api")), "{v}");
    assert_eq!(deliver(&h).await, 1);
    assert_eq!(resolved_notices(&h), vec!["kubeclaw: The request to call `mail__send` was denied (in the approval UI).".to_string()]);
    assert_eq!(deliver(&h).await, 0, "exactly one");
    assert_eq!(resolved_notices(&h).len(), 1);
}

#[tokio::test]
async fn a_decision_before_the_notice_was_delivered_sends_nothing_at_all() {
    let h = world("pn_early", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, sha) = the_request(&h.pool).await;
    assert_eq!(notice_rows(&h.pool).await, 1);
    let (status, _) = api_decide(&h, id, "deny", &sha).await;
    assert_eq!(status, 200);
    assert_eq!(notice_rows(&h.pool).await, 0, "nobody saw the prompt: neither it nor a follow-up is queued");
    assert_eq!(deliver(&h).await, 0);
    assert!(notices(&h).is_empty() && resolved_notices(&h).is_empty());
}

#[tokio::test]
async fn a_ui_versus_channel_race_has_exactly_one_winner() {
    let h = world("pn_race", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, sha) = the_request(&h.pool).await;
    let (_, code) = announced(&h).await;
    let cmd = format!("/deny {code}");
    let (chan, ui) = tokio::join!(say(&h, ALICE, CONV, &cmd), api_decide(&h, id, "deny", &sha));
    let chan_won = chan == "Denied.";
    let ui_won = ui.0 == 200;
    assert!(chan_won ^ ui_won, "exactly one wins: channel {chan:?}, ui {ui:?}");
    if chan_won {
        assert_eq!(ui.0, 409, "the loser is told it is no longer pending: {ui:?}");
    } else {
        assert_eq!(chan, failure());
    }
    let audits: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'approval:%'").fetch_one(&h.pool).await.unwrap();
    assert_eq!(audits, 1, "one decision, one audit row");
    // The follow-up exists only when the UI won.
    deliver(&h).await;
    assert_eq!(resolved_notices(&h).len(), usize::from(ui_won));
}

#[tokio::test]
async fn with_notices_disabled_there_is_no_notice_and_no_code() {
    let off = ParkedNoticeSettings { enabled: false, arguments: true, ui_url: None };
    let h = world("pn_off", run_ok(vec![text("REPORT")]), off, HOUR).await;
    assert_eq!(notice_rows(&h.pool).await, 0);
    let (hash, approve): (Option<String>, bool) = sqlx::query_as("SELECT channel_code_hash, channel_approve FROM approval_request").fetch_one(&h.pool).await.unwrap();
    assert_eq!((hash, approve), (None, false));
    assert_eq!(deliver(&h).await, 0);
    assert!(notices(&h).is_empty());
    assert_eq!(say(&h, ALICE, CONV, "/deny AAAAAA").await, failure());
}

#[tokio::test]
async fn an_offline_instance_keeps_the_notice_queued_until_the_request_expires() {
    struct Offline;
    #[async_trait]
    impl OutboundSink for Offline {
        fn bind_turn(&self, _: &str, _: &str) {}
        fn has_session(&self, _: &str) -> bool {
            false
        }
        async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
            panic!("an offline instance is never sent to")
        }
        async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(&self, _: &str, _: &str, _: Option<String>, _: OutboundRich) -> anyhow::Result<RouteOutcome> {
            panic!("an offline instance is never sent to")
        }
    }
    let h = world("pn_offline", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    assert_eq!(run_parked_notice_pass(&h.pool, &Offline, None).await.unwrap(), 0);
    assert_eq!(notice_rows(&h.pool).await, 1, "queued");
    // Expiry: the sweep resolves the request and drops the undelivered prompt; no follow-up for a prompt nobody saw.
    sqlx::query("UPDATE approval_request SET expires_at = now() - interval '1 minute'").execute(&h.pool).await.unwrap();
    pass(&h).await;
    assert_eq!(the_request(&h.pool).await.1, "expired");
    assert_eq!(notice_rows(&h.pool).await, 0);
    assert_eq!(deliver(&h).await, 0);
    assert!(notices(&h).is_empty());
}

/// A sink whose `send_end` never returns. `entered` is notified once `send_end` is running, i.e. while the worker holds the request lock;
/// `bound` and `released` record the turn ids that were bound and released.
struct Hang {
    entered: Arc<tokio::sync::Notify>,
    bound: Mutex<Vec<String>>,
    released: Mutex<Vec<String>>,
}

impl Hang {
    fn new() -> Arc<Hang> {
        Arc::new(Hang { entered: Arc::default(), bound: Mutex::default(), released: Mutex::default() })
    }
}

#[async_trait]
impl OutboundSink for Hang {
    fn bind_turn(&self, turn_id: &str, _: &str) {
        self.bound.lock().unwrap().push(turn_id.to_string());
    }
    fn release_turn(&self, turn_id: &str) {
        self.released.lock().unwrap().push(turn_id.to_string());
    }
    async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send_end(&self, _: &str, _: &str, _: Option<String>, _: OutboundRich) -> anyhow::Result<RouteOutcome> {
        self.entered.notify_one();
        futures::future::pending().await
    }
}

async fn announced_at(pool: &PgPool) -> bool {
    sqlx::query_scalar("SELECT announced_at IS NOT NULL FROM approval_request").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_send_end_timeout_leaves_the_row_queued_and_blocks_a_resolver_no_longer_than_the_bound() {
    let h = world("pn_hang", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let (id, _, _, sha) = the_request(&h.pool).await;
    let hang = Hang::new();
    let (pool, sink) = (h.pool.clone(), hang.clone());
    let worker = tokio::spawn(async move { run_parked_notice_pass(&pool, sink.as_ref(), None).await });
    // The worker is inside `send_end`: it holds the request lock until the bound fires.
    tokio::time::timeout(WAIT, hang.entered.notified()).await.expect("the worker reached send_end");
    let started = std::time::Instant::now();
    let (status, v) = api_decide(&h, id, "deny", &sha).await;
    let waited = started.elapsed();
    assert_eq!(status, 200, "{v}");
    assert!(waited >= SEND_BOUND - Duration::from_secs(1), "the resolver did not contend with the held lock: it waited only {waited:?}");
    assert!(waited < SEND_BOUND + Duration::from_secs(2), "the resolver waited {waited:?}, more than the bound {SEND_BOUND:?} plus slack");
    assert_eq!(worker.await.unwrap().unwrap(), 0, "nothing was sent");
    assert_eq!(the_request(&h.pool).await.1, "denied");
    assert!(!announced_at(&h.pool).await);
    assert_eq!(notice_rows(&h.pool).await, 0, "the undelivered prompt went with the resolution; no follow-up");
    assert_eq!(*hang.bound.lock().unwrap(), *hang.released.lock().unwrap(), "the timed-out turn binding was released");
    assert_eq!(hang.bound.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_send_end_timeout_leaves_a_pending_request_queued() {
    let h = world("pn_hang2", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let hang = Hang::new();
    let started = std::time::Instant::now();
    assert_eq!(run_parked_notice_pass(&h.pool, hang.as_ref(), None).await.unwrap(), 0);
    assert!(started.elapsed() < SEND_BOUND + Duration::from_secs(2), "the pass is bounded");
    assert_eq!(notice_rows(&h.pool).await, 1, "the row stays queued");
    assert!(!announced_at(&h.pool).await);
    assert_eq!(*hang.bound.lock().unwrap(), *hang.released.lock().unwrap(), "the timed-out turn binding was released");
    // It is delivered by the next healthy pass.
    assert_eq!(deliver(&h).await, 1);
}

#[tokio::test]
async fn a_notice_whose_conversation_is_gone_is_deleted_and_nothing_is_sent() {
    let h = world("pn_gone", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    assert_eq!(notice_rows(&h.pool).await, 1);
    let deleted = sqlx::query("DELETE FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2").bind(INSTANCE).bind(CONV).execute(&h.pool).await.unwrap().rows_affected();
    assert_eq!(deleted, 1, "the conversation existed");
    assert_eq!(deliver(&h).await, 0);
    assert_eq!(notice_rows(&h.pool).await, 0, "the dropped notice is deleted");
    assert!(notices(&h).is_empty() && h.ends.lock().unwrap().iter().all(|(_, e)| !e.text.starts_with("kubeclaw:")), "the channel learns nothing");
    assert!(!announced_at(&h.pool).await);
}

static COLLISIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn colliding_code() -> String {
    COLLISIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    "AB2CD3".to_string()
}

/// A12: two runs of one conversation park under a generator that always returns the same code. The first parks with its notice; the
/// second collides with it on its first attempt and on all three regenerations (four generator calls), and parks anyway: pending, no code
/// hash, no notice (it is decided in the approval UI).
#[tokio::test]
async fn a_code_that_collides_on_every_attempt_parks_the_run_without_a_notice() {
    let h = world_gen("pn_collide", vec![park_batch("x@y"), park_batch("x@y"), text("A"), text("B")], default_mode(), HOUR, colliding_code, 2).await;
    tokio::time::timeout(WAIT, async {
        loop {
            pass(&h).await;
            let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_run WHERE status = 'waiting'").fetch_one(&h.pool).await.unwrap();
            if waiting == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both runs park");
    assert_eq!(COLLISIONS.load(std::sync::atomic::Ordering::SeqCst), 1 + 4, "one park took the first code; the other tried it four times");
    let rows: Vec<(String, Option<String>, bool)> = sqlx::query_as("SELECT state, channel_code_hash, channel_approve FROM approval_request ORDER BY channel_code_hash NULLS LAST").fetch_all(&h.pool).await.unwrap();
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r.0 == "pending"), "{rows:?}");
    assert!(rows[0].1.is_some() && rows[1] == ("pending".to_string(), None, false), "one with the code hash, one parked without: {rows:?}");
    assert_eq!(notice_rows(&h.pool).await, 1, "only the first park has a notice");
    assert_eq!(deliver(&h).await, 1);
    assert_eq!(notices(&h).len(), 1);
}

#[tokio::test]
async fn the_code_never_appears_in_the_api_the_events_the_audit_the_rows_or_the_logs() {
    let h = world("pn_leak", run_ok(vec![text("REPORT")]), args_mode(), HOUR).await;
    let events = h.deps.turn_control.approvals().subscribe();
    let (id, _, _, sha) = the_request(&h.pool).await;
    let (_, code) = announced(&h).await;
    let hash: Option<String> = sqlx::query_scalar("SELECT channel_code_hash FROM approval_request").fetch_one(&h.pool).await.unwrap();
    assert_eq!(hash.as_deref(), Some(kubeclaw_coordinator::turn::approval::code_hash(&code).as_str()), "only the hash is at rest");
    // A wrong attempt and a decision, so every path logs what it logs.
    let wrong = if code.starts_with('A') { "BBBBBB" } else { "AAAAAA" };
    say(&h, ALICE, CONV, &format!("/approve {wrong}")).await;
    let (_, list) = api(&h, "GET", "/v1/approvals?state=pending", None).await;
    let (_, one) = api(&h, "GET", &format!("/v1/approvals/{id}"), None).await;
    say(&h, ALICE, CONV, &format!("/approve {code}")).await;
    let (_, after) = api(&h, "GET", &format!("/v1/approvals/{id}"), None).await;
    let _ = sha;
    let mut sse = String::new();
    let mut events = events;
    while let Ok(ev) = events.try_recv() {
        sse.push_str(&format!("{ev:?}"));
        let (kubeclaw_coordinator::turn::approval::ApprovalEvent::Created(v) | kubeclaw_coordinator::turn::approval::ApprovalEvent::Resolved(v)) = &ev;
        sse.push_str(&serde_json::to_string(v).unwrap());
    }
    assert!(sse.contains("announced"), "the views were serialized: {sse}");
    resume(&h).await;
    let rows: String = sqlx::query_scalar(
        "SELECT coalesce(string_agg(t, ' '), '') FROM (SELECT row_to_json(a)::text t FROM approval_request a UNION ALL SELECT row_to_json(n)::text FROM approval_notice n \
         UNION ALL SELECT row_to_json(u)::text FROM authz_audit u UNION ALL SELECT row_to_json(r)::text FROM agent_run r UNION ALL SELECT row_to_json(m)::text FROM agent_run_message m) x",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    // The captured log is not empty (a canary proves the capture works, so the assertion below cannot pass vacuously).
    tracing::warn!("parked-notice-log-canary");
    let logs = all_log();
    assert!(logs.contains("parked-notice-log-canary"), "the log capture is live");
    let mut seen = vec![("list", list.to_string()), ("one", one.to_string()), ("after", after.to_string()), ("sse", sse), ("rows", rows), ("logs", logs)];
    for (what, hay) in seen.drain(..) {
        assert!(!hay.contains(&code), "the code appears in {what}");
    }
}

#[tokio::test]
async fn delivery_re_sends_the_view_with_announced_true_on_the_approval_stream() {
    let h = world("pn_sse", run_ok(vec![text("REPORT")]), default_mode(), HOUR).await;
    let mut events = h.deps.turn_control.approvals().subscribe();
    assert_eq!(deliver(&h).await, 1);
    let mut saw = false;
    while let Ok(ev) = events.try_recv() {
        if let kubeclaw_coordinator::turn::approval::ApprovalEvent::Created(v) = ev {
            saw |= v.announced;
        }
    }
    assert!(saw, "a subscriber must see a Created event with announced: true after delivery");
}
