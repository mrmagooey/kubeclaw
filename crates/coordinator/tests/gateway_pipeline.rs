//! Integration tests for the workload gateway pipeline (spec §4.7), real
//! Postgres, the real policy engine and a wiremock stand-in for the broker.
mod common;

use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::capability::{CallResult, CapabilityClient, McpTool};
use kubeclaw_coordinator::gateway::{
    router, ChatConfig, EmbeddingsConfig, GatewayConfig, GatewayState,
};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_policy::SqlPolicyEngine;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

const MODEL: &str = "test-model";
const EMB_MODEL: &str = "test-embed";
const EMB_RESPONSE: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.5,0.25],"index":0}],"model":"test-embed","usage":{"prompt_tokens":5,"total_tokens":5}}"#;

fn emb_cfg() -> EmbeddingsConfig {
    EmbeddingsConfig {
        upstream: "embeddings".into(),
        path: "/v1/embeddings".into(),
        models: vec![EMB_MODEL.into()],
        max_response_bytes: 8 * 1024 * 1024,
    }
}
fn cfg_emb() -> GatewayConfig {
    GatewayConfig {
        embeddings: Some(emb_cfg()),
        ..cfg()
    }
}
fn emb_body() -> Value {
    json!({"model": EMB_MODEL, "input": ["alpha", "beta"]})
}

const CHAT_MODEL: &str = "test-chat";
const CHAT_SECRET: &str = "hello-secret-prompt";
const CHAT_RESPONSE: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":0,"model":"test-chat","choices":[{"index":0,"message":{"role":"assistant","content":"hi there"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3,"total_tokens":10}}"#;
/// OpenAI SSE framing: content chunks with `usage: null`, a keep-alive comment, the empty-`choices`
/// usage chunk, then the `[DONE]` sentinel.
const CHAT_SSE: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}],\"usage\":null}\n\n\
: keep-alive\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"b\"},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\n\
data: [DONE]\n\n";
/// The same stream when the caller did not ask for usage: no usage chunk at all.
const CHAT_SSE_NO_USAGE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n\
data: [DONE]\n\n";

fn chat_cfg() -> ChatConfig {
    ChatConfig {
        upstream: "chat".into(),
        path: "/v1/chat/completions".into(),
        models: vec![CHAT_MODEL.into()],
        max_response_bytes: 8 * 1024 * 1024,
    }
}
fn cfg_chat() -> GatewayConfig {
    GatewayConfig {
        chat: Some(chat_cfg()),
        ..cfg()
    }
}
/// Every operation configured (the cross-operation tests).
fn cfg_all() -> GatewayConfig {
    GatewayConfig {
        embeddings: Some(emb_cfg()),
        chat: Some(chat_cfg()),
        ..cfg()
    }
}
fn chat_body() -> Value {
    json!({"model": CHAT_MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": CHAT_SECRET}]})
}

/// A streamed chat body whose caller asks for the usage chunk, so the gateway relays the upstream stream byte for byte
/// (a caller that does not ask has the usage-only chunk stripped: `usage_budgets.rs`).
fn chat_stream_asking_usage() -> Value {
    let mut b = chat_body();
    b["stream"] = json!(true);
    b["stream_options"] = json!({"include_usage": true});
    b
}

/// Captures every tracing event of this test binary (global subscriber,
/// installed once) so refusals' log lines can be asserted on.
static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());

#[derive(Clone, Copy)]
struct LogWriter;
impl std::io::Write for LogWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        LOGS.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogWriter;
    fn make_writer(&'a self) -> LogWriter {
        LogWriter
    }
}
fn install_log_capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let sub = tracing_subscriber::fmt()
            .with_writer(LogWriter)
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish();
        let _ = tracing::subscriber::set_global_default(sub);
    });
}
/// Occurrences of `needle` in the capture so far. Tests assert a DELTA around
/// their own request so another test's output can never satisfy them.
fn log_count(needle: &str) -> usize {
    captured_logs().matches(needle).count()
}
fn captured_logs() -> String {
    String::from_utf8_lossy(&LOGS.lock().unwrap()).to_string()
}

struct Gw {
    /// The agent launcher the gateway holds a `Weak` of (G6); kept alive for the test.
    _agents: Arc<kubeclaw_coordinator::turn::agent::launcher::TurnAgentLauncher>,
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    live: Arc<LiveTurns>,
    upstream: MockServer,
    /// The gateway's tool output rules (empty until a test installs rows).
    rules: Arc<kubeclaw_coordinator::output_rules::OutputRules>,
    _c: kubeclaw_test_support::Guard,
    /// Held for the whole test: the log capture is process-global and several
    /// tests assert exact deltas of warn lines that other gateway tests emit.
    _log: tokio::sync::OwnedMutexGuard<()>,
}

static LOG_LOCK: std::sync::LazyLock<Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(())));

fn cfg() -> GatewayConfig {
    GatewayConfig {
        run_scope: Default::default(),
        max_pre_auth: kubeclaw_coordinator::gateway::permits::DEFAULT_MAX_PRE_AUTH,
        pools: kubeclaw_coordinator::gateway::permits::PoolConfig::default(),
        messages_server_tools: vec![],
        max_service_calls_per_minute: 3000,
        allowed_models: vec![MODEL.into()],
        max_tokens_cap: 100,
        max_nested_calls_per_turn: 32,
        max_nested_calls_per_task: 256,
        max_depth: 3,
        identity_token_max_bytes: 4096,
        embeddings: None,
        chat: None,
    }
}

async fn start(config: GatewayConfig, max_in_flight: Option<usize>) -> Gw {
    start_with(config, max_in_flight, None).await
}

async fn start_with(
    config: GatewayConfig,
    max_in_flight: Option<usize>,
    body_timeout: Option<Duration>,
) -> Gw {
    start_full(config, max_in_flight, body_timeout, None).await
}

/// `upstream_url` overrides the broker base URL (the wiremock server stays
/// available in `Gw.upstream` regardless).
async fn start_full(
    config: GatewayConfig,
    max_in_flight: Option<usize>,
    body_timeout: Option<Duration>,
    upstream_url: Option<String>,
) -> Gw {
    start_full_poll(config, max_in_flight, body_timeout, upstream_url, None).await
}

/// `start_full` with the task-liveness poll interval overridden (production 5 s).
async fn start_full_poll(
    config: GatewayConfig,
    max_in_flight: Option<usize>,
    body_timeout: Option<Duration>,
    upstream_url: Option<String>,
    task_poll: Option<Duration>,
) -> Gw {
    start_gw(config, max_in_flight, body_timeout, upstream_url, task_poll, None).await
}

/// A gateway whose `/v1/messages` upstream is `route` (the `anthropic` provider's entry and path).
async fn start_routed(config: GatewayConfig, route: kubeclaw_coordinator::llm::upstream::UpstreamRoute) -> Gw {
    start_gw(config, None, None, None, None, Some(route)).await
}

async fn start_gw(
    config: GatewayConfig,
    max_in_flight: Option<usize>,
    body_timeout: Option<Duration>,
    upstream_url: Option<String>,
    task_poll: Option<Duration>,
    messages_route: Option<kubeclaw_coordinator::llm::upstream::UpstreamRoute>,
) -> Gw {
    install_log_capture();
    let upstream = MockServer::start().await;
    // Default LOWER-priority 200 (wiremock tries lower numbers first, default 5),
    // so per-test mocks win.
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#,
            "application/json",
        ))
        .with_priority(10)
        .mount(&upstream)
        .await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/embeddings/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(EMB_RESPONSE, "application/json"))
        .with_priority(10)
        .mount(&upstream)
        .await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_RESPONSE, "application/json"))
        .with_priority(10)
        .mount(&upstream)
        .await;
    let broker_url = upstream_url.unwrap_or_else(|| upstream.uri());
    let (pool, c) = test_pool().await;
    // After the (slow, parallelisable) database clone: serialise the gateway traffic.
    let log_guard = LOG_LOCK.clone().lock_owned().await;
    let ring = KeyRing::generate("k1");
    let live = Arc::new(LiveTurns::default());
    let mut state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        config,
        &broker_url,
    )
    .expect("gateway state");
    if let Some(n) = max_in_flight {
        state = state.with_max_pre_auth(n).with_pools(kubeclaw_coordinator::gateway::permits::PoolConfig::uniform(n));
    }
    if let Some(d) = body_timeout {
        state = state.with_body_read_timeout(d);
    }
    if let Some(d) = task_poll {
        state = state.with_task_poll_interval(d);
    }
    if let Some(r) = messages_route {
        state = state.with_messages_route(r);
    }
    let agents = common::wire_launcher(
        &state,
        kubeclaw_coordinator::turn::TurnDeps { live_turns: live.clone(), ..common::test_deps(pool.clone()) },
    );
    let rules = kubeclaw_coordinator::output_rules::OutputRules::empty();
    state.set_output_rules(rules.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        _agents: agents,
        addr,
        pool,
        ring,
        live,
        upstream,
        rules,
        _c: c,
        _log: log_guard,
    }
}

async fn insert_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ($1, $2) RETURNING id"#)
        .bind(name)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn grant(pool: &PgPool, subject_kind: &str, subject_id: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("r-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)")
        .bind(role_id)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(subject_kind)
        .bind(subject_id)
        .execute(pool)
        .await
        .unwrap();
}

/// A channel instance whose manifest has the given verification
/// ('oidc_jwt' = verified, 'none' = unverified, capped by `unverified-ceiling`).
async fn insert_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)")
        .bind(&ty).bind(format!("registry.example/c@sha256:{}", "0".repeat(64))).bind(verification).execute(pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id).bind(&ty).execute(pool).await.unwrap();
}

async fn insert_tool(pool: &PgPool, name: &str, uses: Value) {
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace, uses) VALUES ($1, $2, 'd', '{}'::jsonb, '{}', '{}'::jsonb, 30, false, $3)")
        .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(&uses).execute(pool).await.unwrap();
}

async fn insert_capability(pool: &PgPool, name: &str, uses: Value) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
        .bind(name).bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64))).bind(format!("http://{name}:8080/mcp")).bind(&uses).execute(pool).await.unwrap();
}

fn turn_claims(sub: Uuid, via: &str, turn: &str, channel: &str) -> DelegationClaims {
    DelegationClaims { tree: None, cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.into(),
        mode: DelegationMode::Turn,
        turn_id: Some(turn.into()),
        channel_instance: Some(channel.into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}
fn service_claims(sub: Uuid, via: &str, epoch: i32) -> DelegationClaims {
    DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.into(),
        mode: DelegationMode::Service,
        turn_id: None,
        channel_instance: None,
        conversation_ref: None,
        depth: 1,
        epoch: Some(epoch),
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}
fn mint_with_ring(ring: &KeyRing, c: &DelegationClaims) -> String {
    ring.mint_delegation(c, Duration::from_secs(120)).unwrap()
}
/// Mints `c`; a turn-mode delegation of a turn that is live NOW is bound to a real call opened on it (held for the rest of the
/// test, as a call that never returns), as the coordinator's own mint sites do. A turn that is not live keeps a stand-in id.
fn mint(gw: &Gw, c: &DelegationClaims) -> String {
    let mut c = c.clone();
    if c.mode == DelegationMode::Turn {
        if let Some(call) = c.turn_id.as_deref().and_then(|t| gw.live.open_call(t)) {
            c.cid = Some(call.cid().to_string());
            std::mem::forget(call);
        }
    }
    mint_with_ring(&gw.ring, &c)
}

fn body() -> Value {
    json!({"model": MODEL, "max_tokens": 10, "messages": []})
}

async fn post_to(
    gw: &Gw,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value, reqwest::header::HeaderMap) {
    let mut req = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .json(body);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let v = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, v, headers)
}
async fn post(
    gw: &Gw,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value, reqwest::header::HeaderMap) {
    post_to(gw, "/v1/messages", headers, body).await
}
async fn post_emb(
    gw: &Gw,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value, reqwest::header::HeaderMap) {
    post_to(gw, "/v1/embeddings", headers, body).await
}
async fn post_tok(gw: &Gw, token: &str, body: &Value) -> (u16, Value) {
    let (s, v, _) = post(gw, &[("x-api-key", token)], body).await;
    (s, v)
}
async fn post_emb_tok(gw: &Gw, token: &str, body: &Value) -> (u16, Value) {
    let (s, v, _) = post_emb(gw, &[("x-api-key", token)], body).await;
    (s, v)
}

/// What differs between the OpenAI-shaped operations under test. The shared `assert_*` helpers
/// below take one, so the embeddings tests and the chat tests run IDENTICAL assertions.
struct OpenAiOp {
    name: &'static str,
    path: &'static str,
    upstream_path: &'static str,
    resource: &'static str,
    uses_key: &'static str,
    log_target: &'static str,
    cfg: fn() -> GatewayConfig,
    cfg_cap: fn(usize) -> GatewayConfig,
    body: fn() -> Value,
}
const EMB_OP: OpenAiOp = OpenAiOp {
    name: "embeddings",
    path: "/v1/embeddings",
    upstream_path: "/embeddings/v1/embeddings",
    resource: "llm:embeddings",
    uses_key: "embeddings",
    log_target: "gateway.embeddings",
    cfg: cfg_emb,
    cfg_cap: |n| GatewayConfig {
        embeddings: Some(EmbeddingsConfig {
            max_response_bytes: n,
            ..emb_cfg()
        }),
        ..cfg()
    },
    body: emb_body,
};
const CHAT_OP: OpenAiOp = OpenAiOp {
    name: "chat",
    path: "/v1/chat/completions",
    upstream_path: "/chat/v1/chat/completions",
    resource: "llm:chat",
    uses_key: "chat",
    log_target: "gateway.chat",
    cfg: cfg_chat,
    cfg_cap: |n| GatewayConfig {
        chat: Some(ChatConfig {
            max_response_bytes: n,
            ..chat_cfg()
        }),
        ..cfg()
    },
    body: chat_body,
};

fn uses_of(key: &str) -> Value {
    let mut m = serde_json::Map::new();
    m.insert(key.to_string(), Value::Bool(true));
    Value::Object(m)
}
/// A service principal `svc:rag` declaring only `op`, granted only `op`'s resource.
async fn op_world(gw: &Gw, op: &OpenAiOp) -> (Uuid, String) {
    rag_with(gw, uses_of(op.uses_key), &[op.resource]).await
}
async fn post_op(
    gw: &Gw,
    op: &OpenAiOp,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value, reqwest::header::HeaderMap) {
    post_to(gw, op.path, headers, body).await
}
async fn post_op_tok(gw: &Gw, op: &OpenAiOp, token: &str) -> (u16, Value) {
    let (s, v, _) = post_op(gw, op, &[("x-api-key", token)], &(op.body)()).await;
    (s, v)
}
fn code_of(v: &Value) -> String {
    v["error"]["code"].as_str().unwrap_or("").to_string()
}
fn msg(v: &Value) -> String {
    v["error"]["message"].as_str().unwrap_or("").to_string()
}
/// Sends raw HTTP/1.1 text (optionally followed by a chunked body of `chunked_len`
/// bytes in one chunk) and returns whatever the server answered. Write errors
/// are ignored: the server may answer and close before reading everything.
async fn raw_http(addr: std::net::SocketAddr, head: &str, chunked_len: Option<usize>) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut sock = tokio::net::TcpStream::connect(addr).await.unwrap();
    let _ = sock.write_all(head.as_bytes()).await;
    if let Some(n) = chunked_len {
        let _ = sock.write_all(format!("{n:x}\r\n").as_bytes()).await;
        let _ = sock.write_all(&vec![b'x'; n]).await;
        let _ = sock.write_all(b"\r\n0\r\n\r\n").await;
    }
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), sock.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).to_string()
}

/// 200 is the "passed every check" status.
const PASSED: u16 = 200;

/// Shared by the `/v1/messages` and `/v1/embeddings` pre-auth tests: the JSON object inside a
/// raw HTTP response (works for chunked framing too).
fn json_in(raw: &str) -> Value {
    serde_json::from_str(&raw[raw.find('{').expect("a JSON body")..=raw.rfind('}').unwrap()])
        .unwrap()
}

/// Declares an over-cap Content-Length on `path` (no body byte is ever sent, no token) and
/// returns the raw response, asserted to be a 413.
async fn declared_over_cap_413(gw: &Gw, path: &str) -> String {
    let raw = raw_http(
        gw.addr,
        &format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            kubeclaw_coordinator::gateway::BODY_CAP_BYTES + 1
        ),
        None,
    )
    .await;
    assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    raw
}

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

/// Spec §8.1: intersection matrix (declared ∈ {yes,no}) × (authorize ∈ {allow,deny}) × (mode ∈ {turn,service}).
/// Only declared+allowed passes. Declared is checked BEFORE authorize, so no/no is `not_declared`.
/// Mutations 5 (skip declared) and 6 (skip authorize) must each make this fail.
#[tokio::test]
async fn intersection_matrix_only_declared_and_allowed_passes() {
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    for mode in ["turn", "service"] {
        for declared in [true, false] {
            for allowed in [true, false] {
                let tag = format!("{mode}_{declared}_{allowed}");
                let cap = format!("cap_{tag}");
                let user = if mode == "service" {
                    insert_user(&gw.pool, &format!("svc:u_{tag}"), "service").await
                } else {
                    insert_user(&gw.pool, &format!("u-{tag}"), "human").await
                };
                insert_capability(&gw.pool, &cap, json!({"llm": declared})).await;
                if allowed {
                    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
                    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await;
                }
                let via = format!("capability:{cap}");
                let token = if mode == "turn" {
                    let turn = format!("t-{tag}");
                    std::mem::forget(gw.live.register(&turn, kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap()); // live for the whole test
                    mint(&gw, &turn_claims(user, &via, &turn, "chan"))
                } else {
                    mint(&gw, &service_claims(user, &via, 0))
                };
                let (status, v) = post_tok(&gw, &token, &body()).await;
                let expected = match (declared, allowed) {
                    (true, true) => PASSED,
                    (false, _) => 403,
                    (true, false) => 403,
                };
                assert_eq!(status, expected, "{tag}: {v}");
                if expected == 403 {
                    let want = if declared {
                        "not_permitted"
                    } else {
                        "not_declared"
                    };
                    assert!(msg(&v).starts_with(want), "{tag}: {v}");
                }
            }
        }
    }
}
/// Mutation 7 (ignore `channel` in authorize) must make this fail.
#[tokio::test]
async fn channel_ceiling_is_honoured_in_turn_mode() {
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await; // user holds it; ceiling does NOT
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_permitted"));
    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await; // positive control
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
}

/// REVIEW FOCUS 1: a `verification: none` channel is capped by the empty
/// `unverified-ceiling` role, so nested LLM is denied even for a user holding
/// it, with an audit row naming the unverified cap and `via`; widening the
/// role (the operator's documented fix) makes the same token pass.
#[tokio::test]
async fn unverified_channel_denies_nested_llm_until_the_ceiling_is_widened() {
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan-u", "none").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    grant(&gw.pool, "channel_instance", "chan-u", "llm:messages").await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw,
        &turn_claims(user, "capability:rag", "t1", "chan-u"),
    );
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403, "{v}");
    let (reason, via): (String, Option<String>) = sqlx::query_as(
        "SELECT reason, via FROM authz_audit WHERE principal = $1 AND resource = 'llm:messages' AND verdict = 'deny' ORDER BY id DESC LIMIT 1")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert!(
        reason.contains("unverified"),
        "the operator must be able to see WHY: {reason}"
    );
    assert_eq!(via.as_deref(), Some("capability:rag"));
    // The documented fix: widen the global `unverified-ceiling` role.
    let role: Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'unverified-ceiling'")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'llm:messages')").bind(role).execute(&gw.pool).await.unwrap();
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        PASSED,
        "positive control: widened ceiling lets the same token through"
    );
}

/// Mutation 8 (skip the depth check) must make this fail.
#[tokio::test]
async fn depth_boundary_max_ok_plus_one_refused_and_audited() {
    let gw = start(cfg(), None).await; // max_depth = 3
    let user = insert_user(&gw.pool, "svc:u", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    for (depth, expected) in [(3u8, PASSED), (4u8, 403u16)] {
        let mut c = service_claims(user, "capability:rag", 0);
        c.depth = depth;
        let (s, v) = post_tok(&gw, &mint(&gw, &c), &body()).await;
        assert_eq!(s, expected, "depth {depth}: {v}");
        if depth == 4 {
            assert!(msg(&v).starts_with("depth_exceeded"));
        }
    }
    // D9: a second refusal on the same key is still a 403 and writes no second row.
    let mut c = service_claims(user, "capability:rag", 0);
    c.depth = 4;
    assert_eq!(post_tok(&gw, &mint(&gw, &c), &body()).await.0, 403);
    let refusals: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND reason LIKE 'depth_exceeded%' AND via = 'capability:rag'")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        refusals, 1,
        "a step 4-6 refusal after a verified sub writes a deny row"
    );
}

/// Mutation 9 (skip the budget increment) must make this fail.
#[tokio::test]
async fn turn_budget_boundary_nth_ok_then_429() {
    let mut c = cfg();
    c.max_nested_calls_per_turn = 3;
    let gw = start(c, None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    for n in 1..=3 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "call {n}");
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("nested_budget_exceeded"));
    // another turn has its own budget (positive control)
    let _g2 = gw.live.register("t2", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok2 = mint(&gw, &turn_claims(user, "capability:rag", "t2", "chan"));
    assert_eq!(post_tok(&gw, &tok2, &body()).await.0, PASSED);
}

/// REVIEW FOCUS 2: a parallel batch never overshoots the budget.
#[tokio::test]
async fn concurrent_calls_never_overshoot_the_turn_budget() {
    let mut c = cfg();
    c.max_nested_calls_per_turn = 5;
    let gw = start(c, None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    let addr = gw.addr;
    let handles: Vec<_> = (0..16)
        .map(|_| {
            let tok = tok.clone();
            tokio::spawn(async move {
                reqwest::Client::new()
                    .post(format!("http://{addr}/v1/messages"))
                    .header("x-api-key", tok)
                    .json(&body())
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            })
        })
        .collect();
    let mut passed = 0;
    let mut limited = 0;
    for h in handles {
        match h.await.unwrap() {
            200 => passed += 1,
            429 => limited += 1,
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!((passed, limited), (5, 11));
}

/// REVIEW FOCUS 4 + mutation 3 (skip the live-turn check): a turn token dies with
/// its turn even before `exp`; a service token ignores the live set entirely.
#[tokio::test]
async fn service_tokens_ignore_the_live_turn_set_turn_tokens_do_not() {
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let human = insert_user(&gw.pool, "h", "human").await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    for u in [human, svc] {
        grant(&gw.pool, "user", &u.to_string(), "llm:messages").await;
    }
    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await;
    let turn_tok = mint(&gw,
        &turn_claims(human, "capability:rag", "t1", "chan"),
    );
    let svc_tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    // never registered -> turn_ended (the "coordinator restarted" case)
    let (s, v) = post_tok(&gw, &turn_tok, &body()).await;
    assert_eq!(s, 401, "{v}");
    assert!(msg(&v).starts_with("turn_ended"));
    // F1: the step-5 refusal ITSELF is audited (only step 5 writes this row; step 8's
    // NotLive -> turn_ended is a race fallback that is not audited).
    let denies: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'turn_ended%' AND via = 'capability:rag'")
        .bind(human).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denies, 1, "step 5 wrote a deny row naming via");
    // live -> passes (positive control; the token is minted once the turn is live, so it carries a real call)
    let guard = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let turn_tok = mint(&gw, &turn_claims(human, "capability:rag", "t1", "chan"));
    assert_eq!(post_tok(&gw, &turn_tok, &body()).await.0, PASSED);
    // ended again within `exp` -> refused (replay)
    drop(guard);
    assert_eq!(post_tok(&gw, &turn_tok, &body()).await.0, 401);
    // the service token never needed the live set
    assert_eq!(post_tok(&gw, &svc_tok, &body()).await.0, PASSED);
}

/// Mutation 4 (skip the epoch comparison) must make this fail.
#[tokio::test]
async fn service_epoch_equal_ok_older_refused_and_rotation_revokes_immediately() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    let tok0 = mint(&gw, &service_claims(svc, "capability:rag", 0));
    assert_eq!(
        post_tok(&gw, &tok0, &body()).await.0,
        PASSED,
        "epoch == current"
    );
    sqlx::query(r#"UPDATE "user" SET token_epoch = 1 WHERE id = $1"#)
        .bind(svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = post_tok(&gw, &tok0, &body()).await;
    assert_eq!(s, 401, "{v}");
    assert!(msg(&v).starts_with("token_revoked"));
    assert_eq!(
        post_tok(
            &gw,
            &mint(&gw, &service_claims(svc, "capability:rag", 1)),
            &body()
        )
        .await
        .0,
        PASSED,
        "new epoch accepted"
    );
}

#[tokio::test]
async fn disabled_service_principal_and_wrong_kind_are_refused() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    let human = insert_user(&gw.pool, "h", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    for u in [svc, human] {
        grant(&gw.pool, "user", &u.to_string(), "llm:messages").await;
    }
    let svc_tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = post_tok(&gw, &svc_tok, &body()).await;
    assert_eq!(s, 403);
    assert!(msg(&v).starts_with("principal_disabled"));
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post_tok(&gw, &svc_tok, &body()).await.0,
        PASSED,
        "re-enabled -> passes (flips on the next request)"
    );
    // service-mode token whose sub is a HUMAN row -> wrong kind
    let (s, v) = post_tok(
        &gw,
        &mint(&gw, &service_claims(human, "capability:rag", 0)),
        &body(),
    )
    .await;
    assert_eq!(s, 403);
    assert!(msg(&v).starts_with("wrong_kind"));
}

/// REVIEW FOCUS 5: `via` is kind-prefixed; a same-named tool never borrows a capability's `uses`.
#[tokio::test]
async fn via_kind_prefix_selects_the_right_manifest_table() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:twin", "service").await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    insert_tool(&gw.pool, "twin", json!({"llm": false})).await;
    insert_capability(&gw.pool, "twin", json!({"llm": true})).await;
    let tool_tok = mint(&gw, &service_claims(svc, "tool:twin", 0));
    let cap_tok = mint(&gw, &service_claims(svc, "capability:twin", 0));
    let (s, v) = post_tok(&gw, &tool_tok, &body()).await;
    assert_eq!(s, 403);
    assert!(
        msg(&v).starts_with("not_declared"),
        "the TOOL twin declares nothing"
    );
    assert_eq!(
        post_tok(&gw, &cap_tok, &body()).await.0,
        PASSED,
        "the CAPABILITY twin declares llm"
    );
    // and the reverse
    sqlx::query(
        "UPDATE tool_manifest SET uses = '{\"llm\":true,\"capabilities\":[]}' WHERE name = 'twin'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    sqlx::query("UPDATE capability_manifest SET uses = '{\"llm\":false,\"capabilities\":[]}' WHERE name = 'twin'").execute(&gw.pool).await.unwrap();
    assert_eq!(post_tok(&gw, &tool_tok, &body()).await.0, PASSED);
    assert_eq!(post_tok(&gw, &cap_tok, &body()).await.0, 403);
    // unknown `via` manifests / malformed `via`
    for via in ["tool:ghost", "capability:ghost", "nonsense", "robot:twin"] {
        let (s, v) = post_tok(&gw, &mint(&gw, &service_claims(svc, via, 0)), &body()).await;
        assert_eq!(s, 403, "{via}");
        assert!(msg(&v).starts_with("via_unknown"), "{via}: {v}");
    }
}

/// D8: the manifest is re-read LIVE on every request -- removing `uses.llm`
/// refuses the very next call with the SAME token.
#[tokio::test]
async fn live_manifest_reread_a_removed_declaration_refuses_the_same_token() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    sqlx::query("UPDATE capability_manifest SET uses = '{\"llm\":false,\"capabilities\":[]}' WHERE name = 'rag'").execute(&gw.pool).await.unwrap();
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 403);
}

/// Mutation 10 (skip `llm_call` consumption) must make this fail; the
/// channel bucket is exhausted independently; a quota refusal is NOT audited.
#[tokio::test]
async fn llm_call_bucket_n_allowed_then_429_and_channel_bucket_is_independent() {
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    insert_channel(&gw.pool, "chan2", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    for ch in ["chan", "chan2"] {
        grant(&gw.pool, "channel_instance", ch, "llm:messages").await;
    }
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'llm_call', 2, 2, 0)").bind(user).execute(&gw.pool).await.unwrap();
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    let audit_before: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1")
            .bind(user)
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    let (s, v, h) = post(&gw, &[("x-api-key", &tok)], &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("quota_exceeded"));
    assert!(
        h.get("retry-after").is_some(),
        "quota refusals carry retry-after"
    );
    // Quota refusals are not audited (authorize() ran for this request, so exactly +1 allow row, no deny row).
    let denies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(user)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(denies, 0);
    let audit_after: i64 =
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1")
            .bind(user)
            .fetch_one(&gw.pool)
            .await
            .unwrap();
    assert_eq!(audit_after, audit_before + 1);
    let gwr = &gw;
    assert_channel_bucket_is_independent(&gw, "llm_call", "llm:messages", |t: String| async move {
        post_tok(gwr, &t, &body()).await.0
    })
    .await;
}

#[tokio::test]
async fn credential_headers_conflict_equal_and_absent() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    let t = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let mut other = service_claims(svc, "capability:rag", 0);
    other.depth = 2; // a second, equally valid token whose bytes certainly differ
    let t2 = mint(&gw, &other);
    assert_eq!(post(&gw, &[("x-api-key", &t)], &body()).await.0, PASSED);
    assert_eq!(
        post(&gw, &[("x-kubeclaw-delegation", &t)], &body()).await.0,
        PASSED
    );
    assert_eq!(
        post(
            &gw,
            &[("x-api-key", &t), ("x-kubeclaw-delegation", &t)],
            &body()
        )
        .await
        .0,
        PASSED,
        "equal is accepted"
    );
    let (s, v, _) = post(
        &gw,
        &[("x-api-key", &t), ("x-kubeclaw-delegation", &t2)],
        &body(),
    )
    .await;
    assert_eq!(s, 400, "{v}");
    assert!(msg(&v).starts_with("conflicting_credentials"));
    let (s, v, _) = post(&gw, &[("x-api-key", "garbage")], &body()).await;
    assert_eq!(s, 401, "{v}");
    assert_eq!(post(&gw, &[], &body()).await.0, 401);
}

/// §4.7 step 3a runs BEFORE any DB work: an invalid body with a token whose
/// `via` has no manifest is 400, not 403 `via_unknown` (positive control: the
/// valid body then reaches step 6).
#[tokio::test]
async fn request_validation_runs_before_the_database_steps_and_has_exact_boundaries() {
    let gw = start(cfg(), None).await; // allowed_models=[MODEL], max_tokens_cap=100
    let svc = insert_user(&gw.pool, "svc:ghost", "service").await;
    let tok = mint(&gw, &service_claims(svc, "capability:ghost", 0));
    let (s, v) = post_tok(
        &gw,
        &tok,
        &json!({"model": "evil", "max_tokens": 10, "messages": []}),
    )
    .await;
    assert_eq!(s, 400);
    assert!(msg(&v).starts_with("model_not_allowed"), "{v}");
    assert_eq!(
        post_tok(
            &gw,
            &tok,
            &json!({"model": MODEL, "max_tokens": 101, "messages": []})
        )
        .await
        .0,
        400,
        "cap+1"
    );
    assert_eq!(
        post_tok(&gw, &tok, &json!({"model": MODEL, "messages": []}))
            .await
            .0,
        400,
        "max_tokens absent"
    );
    assert_eq!(
        post_tok(&gw, &tok, &json!({"model": MODEL, "max_tokens": 10}))
            .await
            .0,
        400,
        "messages absent"
    );
    assert_eq!(
        post_tok(&gw, &tok, &json!([1, 2])).await.0,
        400,
        "non-object"
    );
    let raw = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(raw.status().as_u16(), 400);
    // positive control: a valid body gets past 3a and fails only at step 6 (`via_unknown`)
    let (s, v) = post_tok(
        &gw,
        &tok,
        &json!({"model": MODEL, "max_tokens": 100, "messages": []}),
    )
    .await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("via_unknown"));
}

/// §4.7 step 1 runs before authentication; routing and error shapes.
#[tokio::test]
async fn body_cap_and_routes_are_pre_auth_and_errors_are_anthropic_shaped() {
    let gw = start(cfg(), None).await;
    let client = reqwest::Client::new();
    let url = format!("http://{}/v1/messages", gw.addr);
    // over the cap with NO token -> 413 (not 401): the cap precedes auth.
    // Deterministic: the over-cap Content-Length is declared in the headers
    // and no body byte is ever sent.
    let too_large_logged = log_count("request_too_large");
    let raw = declared_over_cap_413(&gw, "/v1/messages").await;
    assert!(raw.contains("request_too_large"), "{raw}");
    assert_eq!(
        log_count("request_too_large"),
        too_large_logged + 1,
        "step-1 refusal must warn! exactly once for this request (spec 4.11)"
    );
    // A chunked body with no Content-Length that overruns the cap is also 413.
    let raw = raw_http(
        gw.addr,
        "POST /v1/messages HTTP/1.1\r\nhost: x\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n",
        Some(kubeclaw_coordinator::gateway::BODY_CAP_BYTES + 1),
    )
    .await;
    assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    let body413 = json_in(&raw);
    assert_eq!(
        (body413["type"].as_str(), body413["error"]["type"].as_str()),
        (Some("error"), Some("request_too_large"))
    );
    // exactly at the cap with no token -> reaches auth -> 401 (positive control)
    let at_cap = vec![b'x'; kubeclaw_coordinator::gateway::BODY_CAP_BYTES];
    assert_eq!(
        client
            .post(&url)
            .body(at_cap)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );
    // routing
    assert_eq!(
        client
            .get(format!("http://{}/healthz", gw.addr))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let nf = client
        .post(format!("http://{}/nope", gw.addr))
        .send()
        .await
        .unwrap();
    assert_eq!(nf.status().as_u16(), 404);
    assert_eq!(
        nf.json::<Value>().await.unwrap()["error"]["type"],
        "not_found_error"
    );
    let mna = client.get(&url).send().await.unwrap();
    assert_eq!(mna.status().as_u16(), 405);
    assert_eq!(
        mna.json::<Value>().await.unwrap()["error"]["type"],
        "not_found_error"
    );
    assert_eq!(
        client
            .post(format!("http://{}/mcp", gw.addr))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401,
        "/mcp now routes: no token -> 401"
    );
    // fixed messages: a 403 never echoes the principal id
    let user = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": false})).await;
    let tok = mint(&gw, &service_claims(user, "capability:rag", 0));
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403);
    assert!(
        !v.to_string().contains(&user.to_string()),
        "no claim values in error messages: {v}"
    );
}

/// Spec 4.11/F16: refusals before a verified sub emit a `warn!` with the reason
/// and NO token material or claim values. Positive control: the same capture
/// does contain the warn event's own (non-secret) text.
#[tokio::test]
async fn pre_auth_refusals_warn_without_token_material_or_claim_values() {
    let gw = start(cfg(), None).await;
    let user = insert_user(&gw.pool, "svc:rag", "service").await;
    // A well-formed token signed by a DIFFERENT ring (same kid): fails verification.
    let foreign = KeyRing::generate("k1");
    let forged = mint_with_ring(&foreign, &service_claims(user, "capability:rag", 0));
    let (bad_before, none_before) = (
        log_count("gateway refused a delegation token"),
        log_count("no_token"),
    );
    let (s, _) = post_tok(&gw, &forged, &body()).await;
    assert_eq!(s, 401);
    let (s, _) = post_tok(&gw, "SECRETGARBAGE123", &body()).await;
    assert_eq!(s, 401);
    let (s, _, _) = post(&gw, &[], &body()).await;
    assert_eq!(s, 401);
    let logs = captured_logs();
    assert_eq!(
        log_count("gateway refused a delegation token"),
        bad_before + 2,
        "positive control: this test's two bad tokens each logged the warn"
    );
    assert_eq!(
        log_count("no_token"),
        none_before + 1,
        "the no-token refusal carries its reason"
    );
    assert!(
        !logs.contains("SECRETGARBAGE123"),
        "no token material in logs"
    );
    assert!(!logs.contains(&forged), "no token material in logs");
    assert!(!logs.contains(&user.to_string()), "no claim values in logs");
}

/// §4.7 step 1: the global concurrency cap is a 429 BEFORE authentication.
#[tokio::test]
async fn the_concurrency_cap_is_a_pre_auth_429_and_frees_when_the_request_ends() {
    let gw = start(cfg(), Some(1)).await;
    let url = format!("http://{}/v1/messages", gw.addr);
    // Occupy the single permit with a request whose body never completes.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    let slow = tokio::spawn({
        let url = url.clone();
        async move {
            reqwest::Client::new()
                .post(url)
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await
        }
    });
    tx.send(Ok(bytes::Bytes::from_static(b"{"))).await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let cap_logged = log_count("concurrency_cap");
    let (s, v, _) = post(&gw, &[], &body()).await; // no token: the cap must answer before auth would
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("concurrency_cap"));
    assert_eq!(
        log_count("concurrency_cap"),
        cap_logged + 1,
        "step-1 refusal must warn! exactly once for this request (spec 4.11)"
    );
    drop(tx); // finish the slow request's body -> permit released
    let _ = slow.await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        post(&gw, &[], &body()).await.0,
        401,
        "positive control: permit freed, request reaches auth"
    );
}

#[tokio::test]
async fn the_gateway_refuses_to_start_without_a_keyring_or_a_broker_url() {
    let pool = PgPool::connect_lazy("postgres://x@127.0.0.1:1/x").unwrap();
    let policy: Arc<dyn kubeclaw_policy::PolicyEngine + Send + Sync> =
        Arc::new(SqlPolicyEngine::new(pool.clone()));
    let ring = KeyRing::generate("k1");
    let mk = |ring: Option<KeyRing>, url: &str| {
        GatewayState::try_new(
            pool.clone(),
            policy.clone(),
            ring,
            Arc::new(LiveTurns::default()),
            cfg(),
            url,
        )
    };
    assert!(mk(None, "http://b").is_err(), "no KeyRing");
    assert!(mk(Some(ring.clone()), "").is_err(), "no broker base URL");
    assert!(mk(Some(ring), "http://b").is_ok(), "positive control");
}

/// Carried from Task 5(a): if the refusal audit write itself fails the request
/// still fails closed (non-2xx), as a 500 `api_error`. Positive control: with the
/// audit table intact the same request is an ordinary audited 403.
#[tokio::test]
async fn a_failing_refusal_audit_write_still_fails_closed_with_500() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    let control = insert_user(&gw.pool, "svc:control", "service").await;
    grant(&gw.pool, "user", &control.to_string(), "llm:messages").await;
    let mut deep = service_claims(control, "capability:rag", 0);
    deep.depth = 4; // > max_depth 3: a step-4 refusal, which writes via write_gateway_refusal
    let (s, v) = post_tok(&gw, &mint(&gw, &deep), &body()).await;
    assert_eq!(
        (s, msg(&v).starts_with("depth_exceeded")),
        (403, true),
        "positive control: {v}"
    );
    // D9: the refusal under test is the first on its own key (another principal), so it is not suppressed.
    let mut deep = service_claims(svc, "capability:rag", 0);
    deep.depth = 4;
    let tok = mint(&gw, &deep);
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_gone")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    sqlx::query("ALTER TABLE authz_audit_gone RENAME TO authz_audit")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(s, 500, "{v}");
    assert_eq!(v["error"]["type"], "api_error");
    // And a request that WOULD pass every check also fails closed when authorize()'s audit cannot be written.
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_gone")
        .execute(&gw.pool)
        .await
        .unwrap();
    let ok_tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let (s, v) = post_tok(&gw, &ok_tok, &body()).await;
    sqlx::query("ALTER TABLE authz_audit_gone RENAME TO authz_audit")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        s, 500,
        "authorize failure is fail-closed, never a pass: {v}"
    );
    assert_eq!(
        post_tok(&gw, &ok_tok, &body()).await.0,
        PASSED,
        "positive control: restored table passes"
    );
}

/// Carried from Task 5(b): the `via` on the audit row is the verified token's,
/// never anything the request supplies (headers or body).
#[tokio::test]
async fn audit_via_comes_only_from_the_verified_token_never_request_input() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": false})).await;
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let evil = json!({"model": MODEL, "max_tokens": 10, "messages": [], "via": "capability:evil"});
    let (s, v, _) = post(
        &gw,
        &[
            ("x-api-key", &tok),
            ("x-kubeclaw-via", "capability:evil"),
            ("via", "capability:evil"),
        ],
        &evil,
    )
    .await;
    assert_eq!(s, 403, "{v}");
    // Same for the authorize() path: grant llm so it is declared, deny at authorize (no grant).
    sqlx::query("UPDATE capability_manifest SET uses = '{\"llm\":true,\"capabilities\":[]}' WHERE name = 'rag'").execute(&gw.pool).await.unwrap();
    let (s, _, _) = post(
        &gw,
        &[("x-api-key", &tok), ("x-kubeclaw-via", "capability:evil")],
        &evil,
    )
    .await;
    assert_eq!(s, 403);
    let vias: Vec<Option<String>> =
        sqlx::query_scalar("SELECT via FROM authz_audit WHERE principal = $1 ORDER BY id")
            .bind(svc)
            .fetch_all(&gw.pool)
            .await
            .unwrap();
    assert_eq!(
        vias.len(),
        2,
        "one deny row per refusal (positive control that rows exist)"
    );
    assert!(
        vias.iter().all(|v| v.as_deref() == Some("capability:rag")),
        "{vias:?}"
    );
}

/// Slowloris guard: the pre-auth permit is held across the body read, so a client
/// that sends headers and a partial body then stalls gets 408 after the body
/// deadline and its permit is released. Mutation: no timeout -> this fails.
#[tokio::test]
async fn a_stalled_body_gets_408_and_releases_its_permit() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = start_with(cfg(), Some(1), Some(Duration::from_millis(800))).await;
    let mut sock = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    sock.write_all(b"POST /v1/messages HTTP/1.1\r\nhost: x\r\ncontent-length: 100\r\n\r\n{\"mo")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    // While the stalled request holds the only permit, others are refused (positive control
    // that the permit really is pinned).
    assert_eq!(post(&gw, &[], &body()).await.0, 429);
    let timed_out = log_count("request_timeout");
    let mut out = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        let mut buf = [0u8; 4096];
        loop {
            let n = sock.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&out).contains("request_timeout") {
                break;
            }
        }
    })
    .await;
    let raw = String::from_utf8_lossy(&out).to_string();
    assert!(
        read.is_ok(),
        "the server must answer the stalled client: {raw}"
    );
    assert!(raw.starts_with("HTTP/1.1 408"), "{raw}");
    assert!(raw.contains("\"type\":\"request_timeout\""), "{raw}");
    assert_eq!(log_count("request_timeout"), timed_out + 1, "warn! emitted");
    // The permit is free again: the next request gets past step 1 (and fails at auth).
    assert_eq!(post(&gw, &[], &body()).await.0, 401);
}

// ---------------------------------------------------------------------------
// Task 10: POST /v1/messages forwarding
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for CapturingWriter {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> CapturingWriter {
        self.clone()
    }
}

fn capture() -> (
    Arc<std::sync::Mutex<Vec<u8>>>,
    tracing::subscriber::DefaultGuard,
) {
    let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sub = tracing_subscriber::fmt()
        .with_writer(CapturingWriter(buf.clone()))
        .with_ansi(false)
        .finish();
    (buf, tracing::subscriber::set_default(sub))
}
fn captured(buf: &Arc<std::sync::Mutex<Vec<u8>>>) -> String {
    String::from_utf8(buf.lock().unwrap().clone()).unwrap()
}

async fn rag_with_llm(gw: &Gw) -> (Uuid, String) {
    rag_with(gw, json!({"llm": true}), &["llm:messages"]).await
}

/// A service principal `svc:rag` whose capability `rag` declares `uses`, granted `resources`
/// (service mode: no channel ceiling). GENERALISES the existing `rag_with_llm` (which stays as a
/// one-line wrapper so its callers are untouched):
/// `rag_with_llm(gw) = rag_with(gw, json!({"llm": true}), &["llm:messages"])`.
async fn rag_with(gw: &Gw, uses: Value, resources: &[&str]) -> (Uuid, String) {
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", uses).await;
    for res in resources {
        grant(&gw.pool, "user", &svc.to_string(), res).await;
    }
    (
        svc,
        mint(gw, &service_claims(svc, "capability:rag", 0)),
    )
}

/// Turn mode: channel `chan` (`verification`), human `u`, capability `rag` with `uses`, the
/// given resources granted to BOTH the user and the channel, a live turn `t1` kept alive
/// for the whole test. Returns the user and its turn token.
async fn turn_world(
    gw: &Gw,
    verification: &str,
    uses: Value,
    resources: &[&str],
) -> (Uuid, String) {
    insert_channel(&gw.pool, "chan", verification).await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", uses).await;
    for res in resources {
        grant(&gw.pool, "user", &user.to_string(), res).await;
        grant(&gw.pool, "channel_instance", "chan", res).await;
    }
    std::mem::forget(gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap()); // live for the whole test
    (
        user,
        mint(gw, &turn_claims(user, "capability:rag", "t1", "chan")),
    )
}

/// Spec §4.8 + header hygiene (mutation 11: forward the caller's `x-api-key`
/// upstream). The body is forwarded BYTE-FOR-BYTE, the upstream response is
/// returned unchanged, and the upstream sees the COORDINATOR's broker token and
/// none of the caller's headers.
#[tokio::test]
async fn happy_path_is_byte_identical_and_the_upstream_sees_only_the_coordinators_token() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let upstream_body = "{ \"id\":\"msg_9\",  \"type\":\"message\",\n \"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input_tokens\":7,\"output_tokens\":3} }";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(upstream_body, "application/json"))
        .mount(&gw.upstream)
        .await;
    let raw_req = "{\"model\":\"test-model\",   \"max_tokens\": 10,\"messages\":[{\"role\":\"user\",\"content\":\"x\"}],\"system\":\"s\",\"tools\":[{\"name\":\"t\"}],\"metadata\":{\"u\":1}}";
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .header("x-kubeclaw-delegation", &tok)
        .header("anthropic-beta", "tools-2024-04-04")
        .header("x-custom-leak", "secret-ish")
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(raw_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.text().await.unwrap(),
        upstream_body,
        "response must be returned unchanged"
    );

    let reqs = gw.upstream.received_requests().await.unwrap();
    let up = reqs
        .iter()
        .find(|r| r.url.path() == "/anthropic/v1/messages" && r.body == raw_req.as_bytes())
        .expect("the upstream received the caller's body byte-for-byte");
    // positive control: the headers the gateway DOES set are present
    let broker_tok = up
        .headers
        .get(kubeclaw_proto::TOKEN_HEADER)
        .expect("coordinator token header")
        .to_str()
        .unwrap();
    let claims = gw.ring.verify(broker_tok).expect("a real broker token");
    assert_eq!(
        (claims.workload.as_str(), claims.creds),
        ("coordinator", vec!["anthropic".to_string()])
    );
    for forbidden in [
        "x-api-key",
        "x-kubeclaw-delegation",
        "anthropic-beta",
        "authorization",
        "x-custom-leak",
    ] {
        assert!(
            up.headers.get(forbidden).is_none(),
            "{forbidden} must not be forwarded"
        );
    }
    for (name, value) in up.headers.iter() {
        assert!(
            !value.to_str().unwrap_or("").contains(&tok),
            "header {name} leaks the delegation token"
        );
    }
    assert_eq!(
        up.headers.get("anthropic-version").unwrap(),
        "2023-06-01",
        "the caller's version is used"
    );
}

#[tokio::test]
async fn anthropic_version_defaults_when_the_caller_sends_none() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 200);
    let reqs = gw.upstream.received_requests().await.unwrap();
    assert_eq!(
        reqs.last()
            .unwrap()
            .headers
            .get("anthropic-version")
            .unwrap(),
        "2023-06-01"
    );
}

/// Upstream non-2xx (incl. 429/529 and `retry-after`) passes through status, body and
/// `retry-after` UNCHANGED, and the gateway never retries.
#[tokio::test]
async fn upstream_non_2xx_passes_through_unchanged_and_is_never_retried() {
    for (code, retry) in [(429u16, Some("17")), (529, Some("3")), (400, None)] {
        let gw = start(cfg(), None).await;
        let (_svc, tok) = rag_with_llm(&gw).await;
        let mut t = ResponseTemplate::new(code).set_body_raw(
            "{\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"UPSTREAM-VERBATIM\"}}",
            "application/json",
        );
        if let Some(r) = retry {
            t = t.insert_header("retry-after", r);
        }
        Mock::given(matchers::method("POST"))
            .respond_with(t)
            .mount(&gw.upstream)
            .await;
        let (s, v, h) = post(&gw, &[("x-api-key", &tok)], &body()).await;
        assert_eq!(s, code);
        assert_eq!(
            v["error"]["message"], "UPSTREAM-VERBATIM",
            "body is the upstream's, not the gateway's"
        );
        assert_eq!(
            h.get("retry-after")
                .map(|v| v.to_str().unwrap().to_string()),
            retry.map(str::to_string)
        );
        assert_eq!(
            gw.upstream.received_requests().await.unwrap().len(),
            1,
            "no gateway retry"
        );
    }
}

#[tokio::test]
async fn sse_passes_through_in_order_with_its_content_type() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
               event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
               event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"b\"}}\n\n\
               event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
               event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Mock::given(matchers::method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&gw.upstream)
        .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    assert_eq!(
        resp.text().await.unwrap(),
        sse,
        "events arrive complete and in order"
    );
}

fn prefixed_route() -> kubeclaw_coordinator::llm::upstream::UpstreamRoute {
    kubeclaw_coordinator::llm::routing_config::LlmRouting::parse(
        Some(std::ffi::OsStr::new("anthropic=anthropic:compat:/anthropic/v1/messages")),
        None,
    )
    .unwrap()
    .gateway_messages_route()
}

#[tokio::test]
async fn messages_follow_the_anthropic_provider_path_buffered() {
    let gw = start_routed(cfg(), prefixed_route()).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let upstream_body = "{ \"id\":\"msg_9\",  \"type\":\"message\",\n \"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input_tokens\":7,\"output_tokens\":3} }";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/compat/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(upstream_body, "application/json"))
        .mount(&gw.upstream)
        .await;
    let raw_req = "{\"model\":\"test-model\",   \"max_tokens\": 10,\"messages\":[{\"role\":\"user\",\"content\":\"x\"}]}";
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .header("content-type", "application/json")
        .body(raw_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), upstream_body);
    let reqs = gw.upstream.received_requests().await.unwrap();
    let posted: Vec<_> = reqs.iter().filter(|r| r.url.path().ends_with("/v1/messages")).collect();
    assert_eq!(posted.len(), 1, "exactly one messages call: {posted:?}");
    assert_eq!(posted[0].url.path(), "/compat/anthropic/v1/messages");
    assert_eq!(posted[0].body, raw_req.as_bytes());
    let tok_hdr = posted[0].headers.get(kubeclaw_proto::TOKEN_HEADER).unwrap().to_str().unwrap();
    assert_eq!(gw.ring.verify(tok_hdr).unwrap().creds, vec!["compat".to_string()]);
    assert!(reqs.iter().all(|r| r.url.path() != "/anthropic/v1/messages"));
}

#[tokio::test]
async fn messages_follow_the_anthropic_provider_path_streamed() {
    let gw = start_routed(cfg(), prefixed_route()).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n\
               event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
               event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n\
               event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/compat/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
        .mount(&gw.upstream)
        .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp.headers().get("content-type").unwrap().to_str().unwrap().starts_with("text/event-stream"));
    assert_eq!(resp.text().await.unwrap(), sse);
    let reqs = gw.upstream.received_requests().await.unwrap();
    let posted: Vec<_> = reqs.iter().filter(|r| r.url.path().ends_with("/v1/messages")).collect();
    assert_eq!(posted.len(), 1, "exactly one messages call: {posted:?}");
    assert_eq!(posted[0].url.path(), "/compat/anthropic/v1/messages");
}

#[tokio::test]
async fn a_non_streaming_response_over_8_mib_is_a_502_and_exactly_8_mib_is_fine() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let at = vec![b'x'; 8 * 1024 * 1024];
    Mock::given(matchers::method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(at, "application/json"))
        .up_to_n_times(1)
        .mount(&gw.upstream)
        .await;
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        200,
        "positive control: exactly at the cap"
    );
    let over = vec![b'x'; 8 * 1024 * 1024 + 1];
    Mock::given(matchers::method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(over, "application/json"))
        .mount(&gw.upstream)
        .await;
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 502, "{v}");
    assert_eq!(v["error"]["type"], "api_error");
}

#[tokio::test]
async fn an_unreachable_broker_is_a_502_in_the_error_shape() {
    let gw = start_full(cfg(), None, None, Some("http://127.0.0.1:1".into())).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 502);
    assert_eq!(v["error"]["type"], "api_error");
    assert!(
        gw.upstream.received_requests().await.unwrap().is_empty(),
        "positive control: the wiremock was never dialled"
    );
}

/// §4.11: one `gateway.llm` info line per completed request with sub/via/mode/
/// model/status and usage; absent usage is OMITTED, never `0`.
#[tokio::test(flavor = "current_thread")]
async fn the_completion_log_line_has_usage_when_present_and_omits_it_when_absent() {
    let (buf, _guard) = capture();
    let gw = start(cfg(), None).await;
    let (svc, tok) = rag_with_llm(&gw).await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 200); // default mock: input 7, output 3
    let log = captured(&buf);
    let line = log
        .lines()
        .find(|l| l.contains("gateway.llm"))
        .expect("a gateway.llm line");
    for want in [
        format!("sub={svc}"),
        "via=capability:rag".into(),
        "mode=service".into(),
        format!("model={MODEL}"),
        "status=200".into(),
        "input_tokens=7".into(),
        "output_tokens=3".into(),
    ] {
        assert!(line.contains(&want), "missing {want}: {line}");
    }
    assert!(
        !line.contains("x-api-key") && !line.contains(&tok),
        "no token material in the log"
    );
    // absent usage -> fields omitted, never 0
    Mock::given(matchers::method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"type\":\"message\"}", "application/json"),
        )
        .mount(&gw.upstream)
        .await;
    buf.lock().unwrap().clear();
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 200);
    let line2 = captured(&buf)
        .lines()
        .find(|l| l.contains("gateway.llm"))
        .expect("line")
        .to_string();
    assert!(
        !line2.contains("input_tokens") && !line2.contains("output_tokens"),
        "absent usage must be omitted: {line2}"
    );
}

/// A10: the upstream's `request-id` response header reaches the caller (so a
/// support ticket can quote it) and the completion log line; absent -> omitted.
#[tokio::test(flavor = "current_thread")]
async fn the_upstream_request_id_is_passed_through_and_logged_and_omitted_when_absent() {
    let (buf, _guard) = capture();
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    // Positive control first: the default mock sends no request-id.
    let (s, _, headers) = post(&gw, &[("x-api-key", &tok)], &body()).await;
    assert_eq!(s, 200);
    assert!(
        headers.get("request-id").is_none(),
        "absent upstream -> absent"
    );
    let line = captured(&buf)
        .lines()
        .find(|l| l.contains("gateway.llm"))
        .expect("a gateway.llm line")
        .to_string();
    assert!(!line.contains("request_id"), "omitted when absent: {line}");

    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_011CAbc")
                .set_body_raw(
                    r#"{"type":"message","usage":{"input_tokens":1,"output_tokens":1}}"#,
                    "application/json",
                ),
        )
        .with_priority(1)
        .mount(&gw.upstream)
        .await;
    buf.lock().unwrap().clear();
    let (s, _, headers) = post(&gw, &[("x-api-key", &tok)], &body()).await;
    assert_eq!(s, 200);
    assert_eq!(headers.get("request-id").unwrap(), "req_011CAbc");
    let line = captured(&buf)
        .lines()
        .find(|l| l.contains("gateway.llm"))
        .expect("a gateway.llm line")
        .to_string();
    assert!(line.contains("request_id=req_011CAbc"), "{line}");
}

/// REVIEW FOCUS 3: dropping a streaming response mid-flight releases the
/// concurrency permit, drops the upstream body, and STILL logs -- with the
/// usage seen so far (input present, output omitted, never 0).
#[tokio::test(flavor = "current_thread")]
async fn dropping_a_streaming_response_releases_the_permit_and_still_logs() {
    assert_dropping_a_stream_releases_the_permit_and_still_logs(StreamDropCase {
        cfg: cfg(),
        upstream_path: "/anthropic/v1/messages",
        req_path: "/v1/messages",
        uses: json!({"llm": true}),
        resource: "llm:messages",
        valid_body: body(),
        stream_body: json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}),
        refused_body: json!({"model": "evil", "max_tokens": 1, "messages": []}),
        first_event: "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":7}}}\n\n",
        first_marker: "message_start",
        log_target: "gateway.llm",
        present: &["input_tokens=7"],
        absent: &["output_tokens"],
    })
    .await;
}

/// Parser differential: a repeated top-level key could pass the allow-list/cap
/// here (last wins) while the upstream honours the first. Refused with 400.
/// Mutation: bypass the duplicate check.
#[tokio::test]
async fn duplicate_top_level_keys_are_refused_and_never_reach_the_upstream() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let send = |raw: &'static str| {
        let (gw, tok) = (&gw, &tok);
        async move { post_raw(gw, "/v1/messages", tok, raw).await.0 }
    };
    let dup_model = r#"{"model":"expensive","max_tokens":1,"messages":[],"model":"test-model"}"#;
    let dup_max = r#"{"model":"test-model","max_tokens":999999,"messages":[],"max_tokens":1}"#;
    assert_eq!(send(dup_model).await, 400);
    assert_eq!(send(dup_max).await, 400);
    assert!(
        gw.upstream.received_requests().await.unwrap().is_empty(),
        "refused before any upstream call"
    );
    // positive control: single keys pass and reach the upstream exactly once
    let single = r#"{"model":"test-model","max_tokens":1,"messages":[]}"#;
    assert_eq!(send(single).await, 200);
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 1);
}

/// D8: provider server tools, typed tools and `mcp_servers` are refused on `/v1/messages` with a
/// specific 400 `invalid_request_error`, and the upstream sees nothing. Mutation: drop the
/// `check_tools` call from `validate`.
#[tokio::test]
async fn messages_server_tools_and_mcp_servers_are_refused_and_never_reach_the_upstream() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let head = r#"{"model":"test-model","max_tokens":1,"messages":[]"#;
    let cases: Vec<(String, &str)> = vec![
        (format!(r#"{head},"tools":[{{"type":"web_search_20250305","name":"web_search"}}]}}"#), "not allowed"),
        (format!(r#"{head},"tools":[{{"type":"bash_20250124","name":"bash"}}]}}"#), "not allowed"),
        (format!(r#"{head},"tools":[{{"name":"t"}},{{"type":"computer_20250124"}}]}}"#), "not allowed"),
        (format!(r#"{head},"tools":[{{"type":"custom","type":"web_search_20250305"}}]}}"#), "duplicate keys in a tools entry"),
        (format!(r#"{head},"tools":[{{"TYPE":"web_search_20250305"}}]}}"#), "exactly `type`"),
        (format!(r#"{head},"tools":[{{"type":5}}]}}"#), "non-empty string"),
        (format!(r#"{head},"tools":{{}}}}"#), "array of objects"),
        (format!(r#"{head},"TOOLS":[]}}"#), "exactly `tools`"),
        (format!(r#"{head},"MCP_SERVERS":[]}}"#), "mcp_servers"),
        (format!(r#"{head},"mcp_servers":[{{"type":"url","url":"https://x","name":"x"}}]}}"#), "mcp_servers"),
    ];
    for (raw, needle) in &cases {
        let (st, v) = post_raw(&gw, "/v1/messages", &tok, raw).await;
        assert_eq!((st, v["error"]["type"].as_str()), (400, Some("invalid_request_error")), "{raw}: {v}");
        assert!(msg(&v).contains(needle), "{raw}: {v}");
    }
    assert!(
        gw.upstream.received_requests().await.unwrap().is_empty(),
        "refused before any upstream call"
    );
    // positive controls: a user-defined tool and `custom` pass
    let ok = format!(r#"{head},"tools":[{{"name":"t"}},{{"type":"custom","name":"c"}}]}}"#);
    assert_eq!(post_raw(&gw, "/v1/messages", &tok, &ok).await.0, 200);
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 1);
}

/// D8: an operator-allowed prefix lets the typed tool through, and the body goes out byte for byte
/// (odd spacing and key order kept). The prefix is case-sensitive and `mcp_servers` stays refused.
#[tokio::test]
async fn an_allow_listed_tool_type_prefix_passes_byte_identical() {
    let gw = start(
        GatewayConfig {
            messages_server_tools: vec!["web_search_".into()],
            ..cfg()
        },
        None,
    )
    .await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&gw.upstream)
        .await;
    let raw = "{ \"tools\" : [ {\"max_uses\":2,   \"name\":\"web_search\",\"type\":\"web_search_20250305\"} ],\"model\":\"test-model\",\"max_tokens\":1,\"messages\":[] }";
    assert_eq!(post_raw(&gw, "/v1/messages", &tok, raw).await.0, 200);
    let reqs = gw.upstream.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body, raw.as_bytes(), "never rewritten");
    for refused in [
        r#"{"model":"test-model","max_tokens":1,"messages":[],"tools":[{"type":"WEB_SEARCH_20250305"}]}"#,
        r#"{"model":"test-model","max_tokens":1,"messages":[],"tools":[{"type":"bash_20250124"}]}"#,
        r#"{"model":"test-model","max_tokens":1,"messages":[],"mcp_servers":[]}"#,
    ] {
        assert_eq!(post_raw(&gw, "/v1/messages", &tok, refused).await.0, 400, "{refused}");
    }
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 1, "refusals never forwarded");
}

/// D8 on chat: only `function` tools (and operator-allowed prefixes) pass, every refusal is a
/// 400 `invalid_request_error`, and the upstream sees nothing. Mutation: drop `check_tool_policy`
/// from the chat `validate`.
#[tokio::test]
async fn chat_non_function_tools_and_web_search_options_are_refused_and_never_reach_the_upstream() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let head = r#"{"model":"test-chat","max_tokens":10,"messages":[{}]"#;
    let cases: Vec<(String, &str)> = vec![
        (format!(r#"{head},"tools":[{{"type":"web_search_preview"}}]}}"#), "not allowed"),
        (format!(r#"{head},"tools":[{{"type":"function"}},{{"type":"mcp"}}]}}"#), "not allowed"),
        (format!(r#"{head},"tools":[{{"function":{{"name":"f"}}}}]}}"#), "non-empty string"),
        (format!(r#"{head},"tools":[{{"type":"function","type":"mcp"}}]}}"#), "duplicate keys in a tools entry"),
        (format!(r#"{head},"tools":[{{"TYPE":"function"}}]}}"#), "exactly `type`"),
        (format!(r#"{head},"tools":"x"}}"#), "array of objects"),
        (format!(r#"{head},"Tools":[]}}"#), "exactly `tools`"),
        (format!(r#"{head},"web_search_options":{{}}}}"#), "web_search_options"),
        (format!(r#"{head},"WEB_SEARCH_OPTIONS":{{}}}}"#), "web_search_options"),
    ];
    for (raw, needle) in &cases {
        let (st, v) = post_raw(&gw, "/v1/chat/completions", &tok, raw).await;
        assert_eq!((st, v["error"]["type"].as_str()), (400, Some("invalid_request_error")), "{raw}: {v}");
        assert!(msg(&v).contains(needle), "{raw}: {v}");
    }
    assert_eq!(upstream_count(&gw).await, 0, "refused before any upstream call");
    // positive control: function tools pass and go out byte for byte
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&gw.upstream)
        .await;
    let ok = "{\"model\":\"test-chat\",\"max_tokens\":10,\"messages\":[{}],\"tools\":[ {\"type\":\"function\",\"function\":{\"name\":\"f\"}} ]}";
    assert_eq!(post_raw(&gw, "/v1/chat/completions", &tok, ok).await.0, 200);
    let reqs = gw.upstream.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body, ok.as_bytes());
}

/// D8 on chat: the same knob allows a prefix (and `web_search` allows `web_search_options`); the
/// body is forwarded byte for byte.
#[tokio::test]
async fn chat_allow_listed_prefixes_pass_byte_identical() {
    let gw = start(
        GatewayConfig {
            messages_server_tools: vec!["mcp".into(), "web_search".into()],
            ..cfg_chat()
        },
        None,
    )
    .await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&gw.upstream)
        .await;
    let raw = "{ \"web_search_options\" : {\"x\":1},\"model\":\"test-chat\",\"max_tokens\":10,\"messages\":[{}],\"tools\":[{\"type\":\"mcp\"},{\"type\":\"function\"}] }";
    assert_eq!(post_raw(&gw, "/v1/chat/completions", &tok, raw).await.0, 200);
    let reqs = gw.upstream.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].body, raw.as_bytes(), "never rewritten");
    let bad = "{\"model\":\"test-chat\",\"max_tokens\":10,\"messages\":[{}],\"tools\":[{\"type\":\"MCP\"}]}";
    assert_eq!(post_raw(&gw, "/v1/chat/completions", &tok, bad).await.0, 400);
    assert_eq!(upstream_count(&gw).await, 1);
}

/// D8 on chat, `web_search` allow-listed: a `web_search_options` key placed BEFORE another violation
/// never masks it (key order must not matter). Mutation: let `WebSearchOptions` occupy the slot.
#[tokio::test]
async fn chat_web_search_options_first_never_masks_a_later_violation() {
    let gw = start(
        GatewayConfig {
            messages_server_tools: vec!["web_search".into(), "mcp".into()],
            ..cfg_chat()
        },
        None,
    )
    .await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let head = r#"{"web_search_options":{},"model":"test-chat","max_tokens":10,"messages":[{}]"#;
    for tail in [
        r#","TOOLS":[{"type":"bash_20250124"}]}"#,
        r#","tools":[{"type":"mcp","type":"function"}]}"#,
        r#","tools":[{"type":"bash_20250124"}]}"#,
    ] {
        let raw = format!("{head}{tail}");
        assert_eq!(post_raw(&gw, "/v1/chat/completions", &tok, &raw).await.0, 400, "{raw}");
    }
    assert_eq!(upstream_count(&gw).await, 0, "the upstream never sees a refused request");
}

/// An upstream 3xx is returned as-is and never followed.
#[tokio::test]
async fn an_upstream_redirect_is_returned_unchanged_and_not_followed() {
    let gw = start(cfg(), None).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let target = MockServer::start().await;
    Mock::given(matchers::any())
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&target)
        .await;
    Mock::given(matchers::method("POST"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/elsewhere", target.uri())),
        )
        .mount(&gw.upstream)
        .await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let r = client
        .post(format!("http://{}/v1/messages", gw.addr))
        .header("x-api-key", &tok)
        .json(&body())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 307, "returned as-is");
    assert!(
        target.received_requests().await.unwrap().is_empty(),
        "the redirect target must never be hit"
    );
}

// ---------------------------------------------------------------------------
// POST /mcp (spec §4.9, §13 C11)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct Call {
    endpoint: String,
    identity: String,
    tool: String,
    args: Value,
    delegation: Option<String>,
    call_ctx: kubeclaw_coordinator::CallContext,
}

#[derive(Default)]
struct Recorder {
    tools: std::collections::HashMap<String, Vec<McpTool>>,
    calls: std::sync::Mutex<Vec<Call>>,
    fail_calls: bool,
    /// A callee that never answers (list and call).
    hang: bool,
    /// Delay of every list_tools answer.
    list_delay: Duration,
    /// The listings in flight now, and the most that ever ran at once.
    list_active: std::sync::atomic::AtomicUsize,
    list_max_active: std::sync::atomic::AtomicUsize,
    /// (endpoint, identity token) of every list_tools call.
    list_identities: std::sync::Mutex<Vec<(String, String)>>,
    /// Every endpoint without its own `tools` entry lists `GENERIC_TOOLS` (a call's tool is resolved against the listing, N1 step 9).
    generic: bool,
    /// A callee whose `tools/call` never answers; `dropped` flips when its future is dropped (the call was cancelled).
    block_calls: bool,
    /// Set when a blocked call's future is dropped (it was cancelled); never set by a call that returns.
    dropped: Arc<std::sync::atomic::AtomicBool>,
    /// Delay of every `tools/call` answer.
    call_delay: Duration,
    /// The result every `tools/call` answers with (default: one text block "called").
    call_result: Option<CallResult>,
    /// The client's default request timeout (`default_call_timeout`); `None` keeps the trait's 120 s.
    default_timeout: Option<Duration>,
}
/// Sets the flag when dropped: the fake's view of a cancelled `call_tool` future.
struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}
/// The raw tool names the generic listing offers: every tool name the tests that do not care about the listing call.
const GENERIC_TOOLS: &[&str] = &["x", "a", "b", "c", "go", "do", "lookup", "embed", "ping", "chat", "send", "list"];
impl Recorder {
    /// A recorder whose every unregistered endpoint lists `GENERIC_TOOLS`, for tests about something other than the listing.
    fn generic() -> Self {
        Recorder { generic: true, ..Recorder::default() }
    }
    fn blocking() -> Self {
        Recorder { generic: true, block_calls: true, ..Recorder::default() }
    }
    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.into(),
            description: format!("{name} tool"),
            input_schema: json!({"type": "object"}), title: None, output_schema: None, annotations: None,
        }
    }
    fn with_tools(mut self, endpoint: &str, tools: &[&str]) -> Self {
        self.tools.insert(
            endpoint.into(),
            tools.iter().map(|t| Self::tool(t)).collect(),
        );
        self
    }
    /// Lists exactly `tools` (with their own schemas) for `endpoint`.
    fn with_listed(mut self, endpoint: &str, tools: Vec<McpTool>) -> Self {
        self.tools.insert(endpoint.into(), tools);
        self
    }
    fn answering(mut self, result: CallResult) -> Self {
        self.call_result = Some(result);
        self
    }
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}
#[async_trait::async_trait]
impl CapabilityClient for Recorder {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.list_identities
            .lock()
            .unwrap()
            .push((endpoint.into(), token.into()));
        if self.hang {
            std::future::pending::<()>().await;
        }
        let now = self.list_active.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        self.list_max_active.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
        tokio::time::sleep(self.list_delay).await;
        self.list_active.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        match self.tools.get(endpoint) {
            Some(tools) => Ok(tools.clone()),
            None if self.generic => Ok(GENERIC_TOOLS.iter().map(|t| Self::tool(t)).collect()),
            None => Err(anyhow::anyhow!("unreachable")),
        }
    }
    fn default_call_timeout(&self) -> Duration {
        self.default_timeout.unwrap_or(kubeclaw_coordinator::capability::CAPABILITY_CALL_TIMEOUT)
    }
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        args: Value,
        delegation: Option<&str>,
        call: &kubeclaw_coordinator::CallContext,
    ) -> anyhow::Result<CallResult> {
        if self.hang {
            std::future::pending::<()>().await;
        }
        self.calls.lock().unwrap().push(Call {
            endpoint: endpoint.into(),
            identity: token.into(),
            tool: tool.into(),
            args,
            delegation: delegation.map(str::to_string),
            call_ctx: call.clone(),
        });
        if self.block_calls {
            let _flag = DropFlag(self.dropped.clone());
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(self.call_delay).await;
        if self.fail_calls {
            anyhow::bail!("boom: internal detail")
        }
        Ok(self.call_result.clone().unwrap_or(CallResult {
            content: json!([{"type": "text", "text": "called"}]),
            is_error: false, structured_content: None,
        }))
    }
}

fn ep(name: &str) -> String {
    format!("http://{name}:8080/mcp")
}

/// Like `start`, with a `Recorder` as the capability client (holds `LOG_LOCK` via `Gw`).
async fn start_mcp(config: GatewayConfig, rec: Recorder) -> (Gw, Arc<Recorder>) {
    start_mcp_with(config, rec, None, None).await
}

async fn start_mcp_with(
    config: GatewayConfig,
    rec: Recorder,
    deadline: Option<Duration>,
    max_in_flight: Option<usize>,
) -> (Gw, Arc<Recorder>) {
    start_mcp_health(config, rec, deadline, max_in_flight, None).await
}

async fn start_mcp_health(
    config: GatewayConfig,
    rec: Recorder,
    deadline: Option<Duration>,
    max_in_flight: Option<usize>,
    health: Option<kubeclaw_coordinator::capability::health::CapabilityHealth>,
) -> (Gw, Arc<Recorder>) {
    start_mcp_full(config, rec, deadline, max_in_flight, health, None, None).await
}

/// A recorder gateway whose task-liveness poll runs every `poll` (production 5 s).
async fn start_mcp_poll(rec: Recorder, poll: Duration) -> (Gw, Arc<Recorder>) {
    start_mcp_full(cfg(), rec, None, None, None, Some(poll), None).await
}

async fn start_mcp_full(
    config: GatewayConfig,
    rec: Recorder,
    deadline: Option<Duration>,
    max_in_flight: Option<usize>,
    health: Option<kubeclaw_coordinator::capability::health::CapabilityHealth>,
    task_poll: Option<Duration>,
    scan_budget: Option<Duration>,
) -> (Gw, Arc<Recorder>) {
    let opts = McpOpts { deadline, max_in_flight, health, task_poll, scan_budget, clock_allowed: None, tool_max: None };
    start_mcp_clock(config, rec, opts).await
}

/// The knobs of `start_mcp_clock`.
struct McpOpts {
    deadline: Option<Duration>,
    max_in_flight: Option<usize>,
    health: Option<kubeclaw_coordinator::capability::health::CapabilityHealth>,
    task_poll: Option<Duration>,
    scan_budget: Option<Duration>,
    /// The live-turn lease clock's allowed time (default 40 s).
    clock_allowed: Option<Duration>,
    /// The operator ceiling on a tool's declared timeout (default 120 s).
    tool_max: Option<Duration>,
}

/// `start_mcp_full` with the live-turn lease clock's allowed time overridable.
async fn start_mcp_clock(config: GatewayConfig, rec: Recorder, opts: McpOpts) -> (Gw, Arc<Recorder>) {
    let McpOpts { deadline, max_in_flight, health, task_poll, scan_budget, clock_allowed, tool_max } = opts;
    let rec = Arc::new(rec);
    install_log_capture();
    // The mock is also the broker URL (was an unreachable 127.0.0.1:1) so a gateway LLM call works in the /mcp fixture; tests that
    // want an unreachable upstream use `start_full`.
    let upstream = MockServer::start().await;
    let (pool, c) = test_pool().await;
    let log_guard = LOG_LOCK.clone().lock_owned().await;
    let ring = KeyRing::generate("k1");
    let live = Arc::new(match clock_allowed {
        Some(d) => LiveTurns::with_lease_clock(Arc::new(kubeclaw_coordinator::turn::lease::LeaseClock::new(d))),
        None => LiveTurns::default(),
    });
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        config,
        &upstream.uri(),
    )
    .unwrap()
    .with_capabilities(rec.clone());
    let state = match deadline {
        Some(d) => state.with_mcp_deadline(d),
        None => state,
    };
    let state = match tool_max {
        Some(d) => state.with_capability_tool_timeout_max(d),
        None => state,
    };
    let state = match max_in_flight {
        Some(n) => state.with_max_pre_auth(n).with_pools(kubeclaw_coordinator::gateway::permits::PoolConfig::uniform(n)),
        None => state,
    };
    let state = match task_poll {
        Some(d) => state.with_task_poll_interval(d),
        None => state,
    };
    let state = match health {
        Some(h) => state.with_health(h),
        None => state,
    };
    let agents = common::wire_launcher(
        &state,
        kubeclaw_coordinator::turn::TurnDeps { live_turns: live.clone(), ..common::test_deps(pool.clone()) },
    );
    let rules = match scan_budget {
        Some(b) => kubeclaw_coordinator::output_rules::OutputRules::with_budget(b),
        None => kubeclaw_coordinator::output_rules::OutputRules::empty(),
    };
    state.set_output_rules(rules.clone());
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let app = router(Arc::new(state));
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (
        Gw {
            _agents: agents,
            addr,
            pool,
            ring,
            live,
            upstream,
            rules,
            _c: c,
            _log: log_guard,
        },
        rec,
    )
}

async fn rpc(gw: &Gw, token: &str, method: &str, params: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
        .send()
        .await
        .unwrap();
    let s = resp.status().as_u16();
    (s, resp.json::<Value>().await.unwrap_or(Value::Null))
}
async fn call(gw: &Gw, token: &str, name: &str) -> (u16, Value) {
    rpc(
        gw,
        token,
        "tools/call",
        json!({"name": name, "arguments": {"q": 1}}),
    )
    .await
}

/// A service principal `svc:summarise` whose capability declares `uses.capabilities`, with
/// `capability:<Y>` granted for each `granted` Y and the capabilities `registered` present.
async fn mcp_world(
    gw: &Gw,
    uses: &[&str],
    registered: &[(&str, Value)],
    granted: &[&str],
) -> (Uuid, String) {
    let svc = insert_user(&gw.pool, "svc:summarise", "service").await;
    insert_capability(
        &gw.pool,
        "summarise",
        json!({"llm": false, "capabilities": uses}),
    )
    .await;
    for (name, y_uses) in registered {
        insert_capability(&gw.pool, name, y_uses.clone()).await;
    }
    for y in granted {
        grant(
            &gw.pool,
            "user",
            &svc.to_string(),
            &format!("capability:{y}"),
        )
        .await;
    }
    (
        svc,
        mint(gw, &service_claims(svc, "capability:summarise", 0)),
    )
}

async fn audit_count(
    pool: &PgPool,
    principal: Uuid,
    resource: &str,
    verdict: &str,
    via: &str,
) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource = $2 AND verdict = $3 AND via = $4")
        .bind(principal).bind(resource).bind(verdict).bind(via).fetch_one(pool).await.unwrap()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
fn exp_of(token: &str) -> i64 {
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    let payload = URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    serde_json::from_slice::<Value>(&payload).unwrap()["exp"]
        .as_i64()
        .unwrap()
}

/// §4.9: stateless protocol methods; auth is the same as everywhere else.
#[tokio::test]
async fn initialize_ping_notifications_and_the_method_matrix() {
    let (gw, _rec) = start_mcp(cfg(), Recorder::default()).await;
    let (_svc, tok) = mcp_world(&gw, &[], &[], &[]).await;
    let (s, v) = rpc(
        &gw,
        &tok,
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}}),
    )
    .await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"]["protocolVersion"], "2025-03-26",
        "a supported client version is echoed"
    );
    assert_eq!(v["result"]["serverInfo"]["name"], "kubeclaw-gateway");
    assert_eq!(v["result"]["capabilities"], json!({"tools": {}}));
    assert_eq!(v["id"], 7);
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", &tok)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .send()
        .await
        .unwrap();
    assert!(
        resp.headers().get("mcp-session-id").is_none(),
        "no session ids are issued"
    );
    let (_, v) = rpc(
        &gw,
        &tok,
        "initialize",
        json!({"protocolVersion": "1999-01-01"}),
    )
    .await;
    assert_eq!(
        v["result"]["protocolVersion"], "2025-06-18",
        "unsupported -> the coordinator's own version"
    );
    assert_eq!(
        rpc(&gw, &tok, "ping", json!({})).await.1["result"],
        json!({})
    );
    let n = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-api-key", &tok)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(n.status().as_u16(), 202);
    assert!(n.text().await.unwrap().is_empty());
    assert_eq!(
        rpc(&gw, &tok, "nope/method", json!({})).await.1["error"]["code"],
        -32601
    );
    assert_eq!(
        reqwest::Client::new()
            .get(format!("http://{}/mcp", gw.addr))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        405
    );
    assert_eq!(
        rpc(&gw, "garbage", "ping", json!({})).await.0,
        401,
        "no valid token -> no ping"
    );
    let bad = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-api-key", &tok)
        .body("[1]")
        .send()
        .await
        .unwrap();
    assert_eq!(
        bad.status().as_u16(),
        400,
        "JSON-RPC batches are not supported"
    );
    // steps 1-5 apply to the target-less methods too: a revoked service token gets no ping
    sqlx::query(r#"UPDATE "user" SET token_epoch = 1 WHERE username = 'svc:summarise'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        rpc(&gw, &tok, "ping", json!({})).await.0,
        401,
        "revoked epoch -> no ping"
    );
}

/// F11/§4.7 step 6: an unregistered `via` is refused through `refuse()` and AUDITED.
#[tokio::test]
async fn an_unregistered_via_on_mcp_is_refused_and_audited() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let svc = insert_user(&gw.pool, "svc:ghostly", "service").await;
    let tok = mint(&gw, &service_claims(svc, "capability:ghostly", 0));
    for (m, params) in [
        ("tools/list", json!({})),
        ("tools/call", json!({"name": "echo__x"})),
    ] {
        let (s, v) = rpc(&gw, &tok, m, params).await;
        assert_eq!(s, 403, "{m}: {v}");
        assert!(msg(&v).starts_with("via_unknown"), "{m}: {v}");
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'via_unknown%' AND via = 'capability:ghostly'")
        .bind(svc).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        n, 2,
        "both refusals wrote a deny row carrying the verified via"
    );
    assert_eq!(rec.calls().len(), 0);
    // positive control: once registered, the same token is served
    insert_capability(&gw.pool, "ghostly", json!({})).await;
    assert_eq!(rpc(&gw, &tok, "tools/list", json!({})).await.0, 200);
}

/// #94: the gateway applies the same admission rule as the turn loop: an invalid qualified name is hidden, a valid
/// sibling stays, and a within-capability duplicate keeps the first instead of colliding with itself.
#[tokio::test]
async fn tools_list_hides_invalid_names_and_dedupes_within_a_capability() {
    let rec = Recorder::default().with_tools(&ep("echo"), &["ok", "bad.name", "dup", "dup"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let mut names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(names, vec!["echo__dup", "echo__ok"]);
}

/// §4.9 tools/list: only the intersection, `<Y>__<tool>` names, no hooks, collisions omitted,
/// one audited decision per Y, unreachable Y skipped (fail open on enumeration).
/// Mutation 16 (list `kubeclaw/` hooks) must make this fail.
#[tokio::test]
async fn tools_list_shows_only_the_intersection_and_never_hooks() {
    let rec = Recorder::default()
        .with_tools(
            &ep("echo"),
            &[
                "echo",
                "kubeclaw/on_turn_pre",
                "kubeclaw.on_turn_pre",
                "kubeclaw.x",
            ],
        )
        .with_tools(&ep("denied"), &["secret"])
        .with_tools(&ep("a"), &["b__c"])
        .with_tools(&ep("a__b"), &["c"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (svc, tok) = mcp_world(
        &gw,
        &["echo", "ghost", "denied", "a", "a__b", "down"],
        &[
            ("echo", json!({})),
            ("denied", json!({})),
            ("a", json!({})),
            ("a__b", json!({})),
            ("down", json!({})),
        ],
        &["echo", "a", "a__b", "down"],
    )
    .await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<&str> = v["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["echo__echo"],
        "only echo's ordinary tool: hook hidden, denied/ghost/down skipped, colliding pair omitted"
    );
    let t = &v["result"]["tools"][0];
    assert_eq!(t["description"], "echo tool");
    assert_eq!(t["inputSchema"], json!({"type": "object"}));
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:denied",
            "deny",
            "capability:summarise"
        )
        .await,
        1
    );
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:echo",
            "allow",
            "capability:summarise"
        )
        .await,
        1
    );
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:ghost",
            "deny",
            "capability:summarise"
        )
        .await,
        0,
        "an unregistered Y is skipped before any decision"
    );
}

#[tokio::test]
async fn tools_list_applies_the_capability_tool_policy_like_the_turn_does() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list", "wipe"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["mail"], &[("mail", json!({}))], &["mail"]).await;
    let names = |v: &Value| -> Vec<String> {
        let mut n: Vec<String> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_string()).collect();
        n.sort();
        n
    };
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!((s, names(&v)), (200, vec!["mail__list".to_string(), "mail__send".to_string(), "mail__wipe".to_string()]), "control: no policy");
    let pin_wipe = kubeclaw_coordinator::capability::tool_policy::tool_digest(&Recorder::tool("wipe"));
    let policy = json!({
        "allow": ["send", "list", "wipe"],
        "pins": {"send": "0".repeat(64), "wipe": pin_wipe},
        "descriptions": {"list": "Operator list text."}
    });
    sqlx::query("UPDATE capability_manifest SET tools = $1 WHERE name = 'mail'").bind(policy).execute(&gw.pool).await.unwrap();
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!((s, names(&v)), (200, vec!["mail__list".to_string(), "mail__wipe".to_string()]), "send fails its pin: {v}");
    let list = v["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "mail__list").unwrap();
    assert_eq!(list["description"], "Operator list text.");
    sqlx::query("UPDATE capability_manifest SET tools = '{\"allow\": []}'::jsonb WHERE name = 'mail'").execute(&gw.pool).await.unwrap();
    let (_, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert!(names(&v).is_empty(), "allow: [] lists nothing: {v}");
}

/// A tool that lists `title`, `outputSchema` and `annotations` (the structured-result fixture).
fn structured_tool() -> McpTool {
    McpTool {
        title: Some("Echo".into()),
        output_schema: Some(json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]})),
        annotations: Some(json!({"readOnlyHint": true, "x-vendor": {"k": 1}})),
        ..Recorder::tool("echo")
    }
}

fn structured_result(structured: Value) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": "ok"}]), is_error: false, structured_content: Some(structured) }
}

/// C5-3: `tools/list` carries the callee's `title`, `outputSchema` and `annotations` verbatim, and only when it listed them.
#[tokio::test]
async fn tools_list_forwards_title_output_schema_and_annotations() {
    let rec = Recorder::default().with_listed(&ep("echo"), vec![structured_tool(), Recorder::tool("plain")]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let tools = v["result"]["tools"].as_array().unwrap();
    let find = |n: &str| tools.iter().find(|t| t["name"] == n).unwrap_or_else(|| panic!("{n}: {v}"));
    let echo = find("echo__echo");
    let want = structured_tool();
    assert_eq!(echo["title"], "Echo");
    assert_eq!(echo["outputSchema"], want.output_schema.unwrap());
    assert_eq!(echo["annotations"], want.annotations.unwrap());
    let plain = find("echo__plain").as_object().unwrap();
    for key in ["title", "outputSchema", "annotations"] {
        assert!(!plain.contains_key(key), "{key} is absent when the callee listed none: {plain:?}");
    }
}

/// C5-3: a valid `structuredContent` reaches the caller as `structuredContent`, next to the callee's own content.
#[tokio::test]
async fn tools_call_forwards_valid_structured_content() {
    let rec = Recorder::default()
        .with_listed(&ep("echo"), vec![structured_tool()])
        .answering(structured_result(json!({"n": 3})));
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (s, v) = call(&gw, &tok, "echo__echo").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert_eq!(v["result"]["structuredContent"], json!({"n": 3}));
    assert_eq!(v["result"]["content"], json!([{"type": "text", "text": "ok"}]), "the callee's content is returned unchanged, not re-rendered");
}

/// C5-2/C5-3: an invalid `structuredContent` is the fixed isError with no `structuredContent`, and it is a callee error for the metric.
#[tokio::test]
async fn tools_call_replaces_invalid_structured_content_with_the_fixed_error() {
    let rec = Recorder::default()
        .with_listed(&ep("zstruct"), vec![structured_tool()])
        .answering(structured_result(json!({"n": "secret-not-an-integer"})));
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["zstruct"], &[("zstruct", json!({}))], &["zstruct"]).await;
    let series = |o: &str| format!(r#"kubeclaw_gateway_tool_calls_total{{capability="zstruct",outcome="{o}"}}"#);
    let (ok0, ce0) = (metric_value(&series("ok")), metric_value(&series("callee_error")));
    let (s, v) = call(&gw, &tok, "zstruct__echo").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"],
        json!({"content": [{"type": "text", "text": "tool returned structured content that does not match its output schema"}], "isError": true}),
        "the fixed text only, no structuredContent and none of the callee's values"
    );
    assert_eq!((metric_value(&series("ok")) - ok0, metric_value(&series("callee_error")) - ce0), (0.0, 1.0), "a callee error, not ok");
}

/// A callee whose `inputSchema` is a `$ref` cycle: the call goes through unvalidated, the counter moves once per call and the
/// warning is logged once for the capability, tool and schema.
#[tokio::test]
async fn a_cyclic_input_schema_lets_a_gateway_call_through_unvalidated_and_warns_once() {
    let cycle = json!({"$defs": {"a": {"$ref": "#/$defs/a"}}, "$ref": "#/$defs/a"});
    let tool = McpTool { input_schema: cycle, ..Recorder::tool("echo") };
    let rec = Recorder::default().with_listed(&ep("zcycle"), vec![tool]).answering(CallResult {
        content: json!([{"type": "text", "text": "ran"}]),
        is_error: false,
        structured_content: None,
    });
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["zcycle"], &[("zcycle", json!({}))], &["zcycle"]).await;
    let series = r#"kubeclaw_capability_schema_unvalidated_total{kind="input",reason="recursive_ref"}"#;
    let before = metric_value(series);
    for _ in 0..2 {
        let (s, v) = call(&gw, &tok, "zcycle__echo").await;
        assert_eq!((s, &v["result"]["isError"]), (200, &json!(false)), "{v}");
        assert_eq!(v["result"]["content"][0]["text"], "ran");
    }
    drop(rec);
    assert_eq!(metric_value(series) - before, 2.0, "counted for each call");
    assert_eq!(kubeclaw_coordinator::schema_guard::warnings_logged("zcycle"), 1, "one warning for two calls");
}

/// C5 policy: no `outputSchema` listed means the callee's `structuredContent` is forwarded verbatim.
#[tokio::test]
async fn tools_call_forwards_structured_content_when_no_output_schema_is_listed() {
    let rec = Recorder::default()
        .with_listed(&ep("echo"), vec![Recorder::tool("echo")])
        .answering(structured_result(json!({"anything": [1, "x"]})));
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (_, v) = call(&gw, &tok, "echo__echo").await;
    assert_eq!(v["result"]["structuredContent"], json!({"anything": [1, "x"]}), "{v}");
}

/// C5 policy: an `isError` result is never validated and keeps its `structuredContent`.
#[tokio::test]
async fn tools_call_forwards_structured_content_on_an_is_error_result() {
    let mut r = structured_result(json!({"n": "not-an-integer"}));
    r.is_error = true;
    let rec = Recorder::default().with_listed(&ep("echo"), vec![structured_tool()]).answering(r);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (_, v) = call(&gw, &tok, "echo__echo").await;
    assert_eq!((&v["result"]["isError"], &v["result"]["structuredContent"]), (&json!(true), &json!({"n": "not-an-integer"})), "{v}");
}

/// Two calls served from one cached listing (one compiled validator) both pass.
#[tokio::test]
async fn two_sequential_valid_structured_calls_on_one_cached_listing_both_pass() {
    let rec = Recorder::default()
        .with_listed(&ep("echo"), vec![structured_tool()])
        .answering(structured_result(json!({"n": 1})));
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    for _ in 0..2 {
        let (_, v) = call(&gw, &tok, "echo__echo").await;
        assert_eq!((&v["result"]["isError"], &v["result"]["structuredContent"]), (&json!(false), &json!({"n": 1})), "{v}");
    }
    assert_eq!(rec.list_identities.lock().unwrap().len(), 1, "one listing served both calls");
}

/// §4.9 tools/call: a FRESH identity token (sub = the charged principal; empty context strings
/// in service mode), and a child delegation at depth+1 only when the callee's live `uses` is
/// non-empty. F2/§13 C11: the child's exp is EXACTLY the parent's.
#[tokio::test]
async fn tools_call_forwards_a_fresh_identity_and_a_child_delegation_only_when_the_callee_uses_something(
) {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(
        &gw,
        &["echo", "rag"],
        &[("echo", json!({})), ("rag", json!({"llm": true}))],
        &["echo", "rag"],
    )
    .await;
    let (s, v) = call(&gw, &tok, "echo__ping").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false);
    assert_eq!(
        v["result"]["content"][0]["text"], "called",
        "the callee's CallToolResult is returned unchanged"
    );
    let c = rec.calls().pop().unwrap();
    assert_eq!(
        (c.endpoint.as_str(), c.tool.as_str(), c.args.clone()),
        (ep("echo").as_str(), "ping", json!({"q": 1}))
    );
    assert_eq!(
        c.delegation, None,
        "echo declares nothing -> no child delegation"
    );
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "echo")
        .expect("a fresh identity token for aud=echo");
    assert_eq!(
        ident.principal,
        svc.to_string(),
        "sub is the CHARGED principal"
    );
    assert_eq!(
        (
            ident.channel_instance.as_str(),
            ident.conversation_ref.as_str()
        ),
        ("", ""),
        "service mode: empty context strings"
    );

    let (s, _) = call(&gw, &tok, "rag__embed").await;
    assert_eq!(s, 200);
    let c = rec.calls().pop().unwrap();
    assert_eq!(c.tool, "embed");
    let child = gw
        .ring
        .verify_delegation(
            c.delegation
                .as_deref()
                .expect("rag uses llm -> child delegation"),
        )
        .unwrap();
    assert_eq!(
        (child.via.as_str(), child.depth, child.mode),
        (
            "capability:rag",
            2,
            kubeclaw_broker::DelegationMode::Service
        )
    );
    assert_eq!((child.sub, child.epoch), (svc.to_string(), Some(0)));
    assert_eq!(
        exp_of(c.delegation.as_deref().unwrap()),
        exp_of(&tok),
        "child exp == parent exp exactly (spec §13 C11)"
    );
    // the child outlives neither the parent nor, here, anything shorter than it
    assert!(
        exp_of(&tok) > now_secs() + 60,
        "the parent in this test is long-lived, so no 35 s cap applies"
    );
}

/// Turn mode carries the pinned context through to the callee and the child delegation.
#[tokio::test]
async fn in_turn_mode_the_callee_gets_the_turn_context_and_the_child_keeps_the_turn_id() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": ["rag"]})).await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:rag").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:rag").await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw,
        &turn_claims(user, "capability:summarise", "t1", "chan"),
    );
    assert_eq!(call(&gw, &tok, "rag__x").await.0, 200);
    let c = rec.calls().pop().unwrap();
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "rag")
        .unwrap();
    assert_eq!(
        (
            ident.principal,
            ident.channel_instance,
            ident.conversation_ref
        ),
        (user.to_string(), "chan".to_string(), "conv".to_string())
    );
    let child = gw
        .ring
        .verify_delegation(c.delegation.as_deref().unwrap())
        .unwrap();
    assert_eq!(
        (
            child.sub.as_str(),
            child.turn_id.as_deref(),
            child.channel_instance.as_deref(),
            child.conversation_ref.as_deref(),
            child.depth
        ),
        (
            user.to_string().as_str(),
            Some("t1"),
            Some("chan"),
            Some("conv"),
            2
        )
    );
}

/// A nested call forwards the delegation's turn id as `kubeclaw/turn_id`, never the caller's own `_meta`.
#[tokio::test]
async fn a_nested_call_carries_the_delegations_turn_id_only() {
    use kubeclaw_coordinator::CallContext;
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": ["rag"]})).await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:rag").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:rag").await;
    let _g = gw.live.register("turn-77", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw,
        &turn_claims(user, "capability:summarise", "turn-77", "chan"),
    );
    assert_eq!(call(&gw, &tok, "rag__x").await.0, 200);
    // A caller-supplied `_meta` (spoofed ids and unrelated keys) is not forwarded.
    let (st, _) = rpc(
        &gw,
        &tok,
        "tools/call",
        json!({"name": "rag__x", "arguments": {"q": 1},
               "_meta": {"kubeclaw/turn_id": "spoofed", "kubeclaw/tool_use_id": "x", "other": 1}}),
    )
    .await;
    assert_eq!(st, 200);
    let calls = rec.calls();
    assert_eq!(calls.len(), 2);
    for c in calls {
        assert_eq!(
            c.call_ctx,
            CallContext {
                call_timeout: Some(Duration::from_secs(120)),
                turn_id: Some("turn-77".into()),
                tool_use_id: None,
                max_response_bytes: None,
                agent_run_id: None,
                user_services: Default::default(),
                ..Default::default()
            }
        );
    }
}

#[tokio::test]
async fn a_nested_mcp_call_carries_no_tasks_key() {
    // A nested call to a capability that declares `uses.tasks` carries no `kubeclaw/tasks_allowed`, whatever the caller's `_meta` says.
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": ["rag"]})).await;
    insert_capability(&gw.pool, "rag", json!({"llm": true, "tasks": true})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:rag").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:rag").await;
    let _g = gw.live.register("turn-78", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:summarise", "turn-78", "chan"));
    let (st, _) = rpc(&gw, &tok, "tools/call", json!({"name": "rag__x", "arguments": {"q": 1}, "_meta": {"kubeclaw/tasks_allowed": true}})).await;
    assert_eq!(st, 200);
    let calls = rec.calls();
    assert!(!calls.is_empty());
    for c in calls {
        assert_eq!(c.call_ctx.tasks_allowed, None);
    }
}

/// A service-mode delegation has no turn id, so the call context is empty -- even with a spoofed `_meta`.
#[tokio::test]
async fn a_nested_call_without_a_turn_id_carries_the_default_context() {
    use kubeclaw_coordinator::CallContext;
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (_svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
    let (st, _) = rpc(
        &gw,
        &tok,
        "tools/call",
        json!({"name": "rag__x", "arguments": {"q": 1},
               "_meta": {"kubeclaw/turn_id": "spoofed"}}),
    )
    .await;
    assert_eq!(st, 200);
    let calls = rec.calls();
    assert_eq!(calls.len(), 1, "the call must reach the callee");
    assert_eq!(calls[0].call_ctx, CallContext { call_timeout: Some(Duration::from_secs(120)), ..CallContext::default() });
}

/// §4.9 depth: a depth-3 token calling tools/call is refused BEFORE the callee is dialled.
/// Mutation 8 (skip the depth check) must make this fail.
#[tokio::test]
async fn the_depth_chain_is_refused_before_the_callee_is_dialled() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, _tok) = mcp_world(&gw, &["echo"], &[("echo", json!({"llm": true}))], &["echo"]).await;
    for depth in [1u8, 2u8] {
        let mut c = service_claims(svc, "capability:summarise", 0);
        c.depth = depth;
        let (s, v) = call(&gw, &mint(&gw, &c), "echo__x").await;
        assert_eq!(s, 200, "depth {depth}: {v}");
        let child = gw
            .ring
            .verify_delegation(rec.calls().last().unwrap().delegation.as_deref().unwrap())
            .unwrap();
        assert_eq!(child.depth, depth + 1);
    }
    let dialled = rec.calls().len();
    let mut c = service_claims(svc, "capability:summarise", 0);
    c.depth = 3;
    let (s, v) = call(&gw, &mint(&gw, &c), "echo__x").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("depth_exceeded"));
    assert_eq!(rec.calls().len(), dialled, "the callee must NOT be dialled");
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "mcp:tools/call",
            "deny",
            "capability:summarise"
        )
        .await,
        1,
        "the depth refusal is audited"
    );
    // tools/list at depth 3 is fine (it mints no child): only tools/call needs depth < max
    assert_eq!(
        rpc(&gw, &mint(&gw, &c), "tools/list", json!({}))
            .await
            .0,
        200
    );
}

/// Hooks are never callable through /mcp; an unresolvable name is a 400.
#[tokio::test]
async fn hook_names_and_unknown_tools_are_refused_and_the_callee_is_never_dialled() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (s, v) = call(&gw, &tok, "echo__kubeclaw/on_turn_pre").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("hook_not_callable"));
    let (s, v) = call(&gw, &tok, "kubeclaw/on_turn_pre").await;
    assert_eq!(s, 400, "{v}");
    // The dotted alias and any other `kubeclaw.`-prefixed name are fenced the same way (#130).
    for dotted in [
        "echo__kubeclaw.on_turn_pre",
        "echo__kubeclaw.on_attachment",
        "echo__kubeclaw.not_a_hook",
    ] {
        let (s, v) = call(&gw, &tok, dotted).await;
        assert_eq!(s, 403, "{dotted}: {v}");
        assert!(msg(&v).starts_with("hook_not_callable"), "{dotted}: {v}");
    }
    let (s, _) = call(&gw, &tok, "nobody__x").await;
    assert_eq!(s, 400);
    assert_eq!(rec.calls().len(), 0, "no refusal dialled the callee");
    assert_eq!(
        call(&gw, &tok, "echo__ping").await.0,
        200,
        "positive control"
    );
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:echo",
            "deny",
            "capability:summarise"
        )
        .await,
        1,
        "D9: the four hook refusals share one key (capability:echo), so one row"
    );
}

fn msg_code(v: &Value) -> String {
    msg(v).split(':').next().unwrap_or("").to_string()
}

async fn set_approval_tools(pool: &PgPool, cap: &str, items: Value) {
    sqlx::query("UPDATE capability_manifest SET approval_tools = $2 WHERE name = $1")
        .bind(cap)
        .bind(&items)
        .execute(pool)
        .await
        .unwrap();
}

async fn approval_rows(pool: &PgPool, principal: Uuid) -> Vec<(String, String, String, String, Option<String>, String)> {
    sqlx::query_as("SELECT resource, verb, verdict, reason, turn_id, via FROM authz_audit WHERE principal = $1 AND resource LIKE 'approval:%'")
        .bind(principal)
        .fetch_all(pool)
        .await
        .unwrap()
}

/// Spec 4.7: a tool its capability gates behind /approve is refused to a workload (nobody to ask), fail closed,
/// before quota, minting or a dial; one audit row names the tool.
#[tokio::test]
async fn an_approval_gated_tool_is_refused_audited_and_never_dialled() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": ["mail"]})).await;
    insert_capability(&gw.pool, "mail", json!({})).await;
    set_approval_tools(&gw.pool, "mail", json!(["send"])).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:mail").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:mail").await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 5, 5, 0)").bind(user).execute(&gw.pool).await.unwrap();
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:summarise", "t1", "chan"));
    let tokens = || async {
        sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'")
            .bind(user)
            .fetch_one(&gw.pool)
            .await
            .unwrap()
    };
    let before = tokens().await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(msg_code(&v), "approval_required");
    assert_eq!(msg(&v), "approval_required: this tool requires user approval and cannot be called by a workload");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    // N1 step 10: the static gate (step 12) is checked after the charge, so the refused call has spent its quota unit.
    assert!(tokens().await < before, "the quota unit was spent");
    assert_eq!(
        approval_rows(&gw.pool, user).await,
        vec![(
            "approval:mail__send".to_string(),
            "invoke".to_string(),
            "deny".to_string(),
            "workload_call".to_string(),
            Some("t1".to_string()),
            "capability:summarise".to_string()
        )]
    );
    // An ungated tool of the same capability is called normally and charged.
    let after_refusal = tokens().await;
    assert_eq!(call(&gw, &tok, "mail__list").await.0, 200);
    assert_eq!(rec.calls().len(), 1);
    assert!(tokens().await < after_refusal);
    // The gated tool stays listed.
    let (_, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"mail__send") && names.contains(&"mail__list"), "{names:?}");
}

/// A declared caller the policy denies gets the ordinary `not_permitted`, never the approval refusal or its audit row.
#[tokio::test]
async fn a_policy_denied_caller_of_a_gated_tool_gets_not_permitted_not_approval() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let (svc, tok) = mcp_world(&gw, &["mail"], &[("mail", json!({}))], &[]).await; // declared, NOT granted
    set_approval_tools(&gw.pool, "mail", json!(["send"])).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "not_permitted"), "{v}");
    assert!(approval_rows(&gw.pool, svc).await.is_empty());
    assert_eq!(rec.calls().len(), 0);
    assert!(rec.list_identities.lock().unwrap().is_empty(), "a refusal in the check phase lists nothing (N1 step 9 comes later)");
}

/// `"*"` gates every tool, but the hook check still precedes it; a service caller (no turn id) audits `turn_id` `service:<capability>` (C8).
#[tokio::test]
async fn star_gates_every_tool_and_hooks_still_report_hook_not_callable() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(&gw, &["mail"], &[("mail", json!({}))], &["mail"]).await;
    set_approval_tools(&gw.pool, "mail", json!(["*"])).await;
    for t in ["mail__send", "mail__list"] {
        let (s, v) = call(&gw, &tok, t).await;
        assert_eq!((s, msg_code(&v).as_str()), (403, "approval_required"), "{t}: {v}");
    }
    let (s, v) = call(&gw, &tok, "mail__kubeclaw/on_turn_pre").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "hook_not_callable"), "{v}");
    assert_eq!(rec.calls().len(), 0);
    let rows = approval_rows(&gw.pool, svc).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(rows.iter().all(|r| r.4.as_deref() == Some("service:summarise") && r.5 == "capability:summarise" && r.3 == "workload_call"));
    // D15: a gateway call has no model, so NO audit row of the call (authorization or approval) carries a rationale.
    let with_rationale: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE rationale IS NOT NULL")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(with_rationale, 0);
}

/// The refusal never depends on the approval audit write: a trigger rejects exactly that row (the policy's own allow
/// row still lands), and the response is still the approval refusal with nothing dialled.
#[tokio::test]
async fn an_approval_audit_insert_failure_still_refuses() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(&gw, &["mail"], &[("mail", json!({}))], &["mail"]).await;
    set_approval_tools(&gw.pool, "mail", json!(["send"])).await;
    sqlx::query("CREATE FUNCTION no_wc() RETURNS trigger AS $$ BEGIN IF NEW.reason = 'workload_call' THEN RAISE EXCEPTION 'no'; END IF; RETURN NEW; END $$ LANGUAGE plpgsql").execute(&gw.pool).await.unwrap();
    sqlx::query("CREATE TRIGGER no_wc BEFORE INSERT ON authz_audit FOR EACH ROW EXECUTE FUNCTION no_wc()").execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "approval_required"), "{v}");
    assert_eq!(rec.calls().len(), 0);
    assert!(approval_rows(&gw.pool, svc).await.is_empty(), "the insert really failed");
}

/// An `approval_tools` item naming no listed tool is a WARN on the gateway listing, once per listing.
#[tokio::test]
async fn tools_list_warns_once_about_an_unmatched_approval_item() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["mail"], &[("mail", json!({}))], &["mail"]).await;
    set_approval_tools(&gw.pool, "mail", json!(["send", "*", "ghost"])).await;
    let needle = "approval_tools item matches no tool in this listing";
    let before = log_count(needle);
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(log_count(needle), before + 1);
    assert!(captured_logs().contains("ghost"));
}

/// N1 step 9: a call's arguments are checked against the schema the callee LISTS (the same check the turn loop applies to the model's
/// arguments), after one listing that later calls reuse; a violation is an audited `isError` result and never reaches the callee.
#[tokio::test]
async fn tools_call_validates_arguments_against_the_listed_schema_after_one_cached_listing() {
    let mut rec = Recorder::default();
    rec.tools.insert(
        ep("echo"),
        vec![McpTool {
            name: "ping".into(),
            description: "d".into(),
            input_schema: json!({"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}), title: None, output_schema: None, annotations: None,
        }],
    );
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    // `call` sends {"q": 1}, which violates the listed schema.
    let (s, v) = call(&gw, &tok, "echo__ping").await;
    assert_eq!(s, 200, "{v}");
    assert!(is_error_text(&v).is_some_and(|t| t.starts_with("arguments for tool echo__ping do not match")), "{v}");
    assert_eq!(rec.calls().len(), 0, "the callee never received the call");
    let (s, v) = call_with(&gw, &tok, "echo__ping", json!({"q": "ok"})).await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(rec.calls().len(), 1, "the valid call reached the callee");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 1, "one listing served both calls");
}

/// The intersection holds per call too: the USER must be allowed `capability:Y`; a missing Y row is `target_unknown`.
#[tokio::test]
async fn tools_call_applies_the_intersection_and_a_deleted_target_is_target_unknown() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let (_svc, tok) = mcp_world(
        &gw,
        &["echo", "denied"],
        &[("echo", json!({})), ("denied", json!({}))],
        &["echo"],
    )
    .await;
    let (s, v) = call(&gw, &tok, "denied__x").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_permitted"));
    assert_eq!(rec.calls().len(), 0);
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'echo'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("target_unknown"));
    insert_capability(&gw.pool, "echo", json!({})).await;
    assert_eq!(
        call(&gw, &tok, "echo__x").await.0,
        200,
        "positive control: re-registered -> works"
    );
}

/// `tool_invocation` is charged against `sub`; the per-turn budget is SHARED between LLM and /mcp calls.
/// Mutations 9 (skip the budget increment) and 10 (skip consumption) must make this fail.
#[tokio::test]
async fn mcp_charges_tool_invocation_against_sub_and_shares_the_turn_budget_with_llm_calls() {
    let mut c = cfg();
    c.max_nested_calls_per_turn = 3;
    let (gw, _rec) = start_mcp(c, Recorder::generic()).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(
        &gw.pool,
        "summarise",
        json!({"llm": true, "capabilities": ["echo"]}),
    )
    .await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    for r in ["capability:echo", "llm:messages"] {
        grant(&gw.pool, "user", &user.to_string(), r).await;
        grant(&gw.pool, "channel_instance", "chan", r).await;
    }
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw,
        &turn_claims(user, "capability:summarise", "t1", "chan"),
    );
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 200); // budget 1
    let (llm_status, _) = post_tok(
        &gw,
        &tok,
        &json!({"model": MODEL, "max_tokens": 5, "messages": []}),
    )
    .await; // budget 2 (LLM)
    assert_ne!(
        llm_status, 429,
        "the LLM call passes the shared budget (it then fails at the unreachable upstream, 502)"
    );
    assert_eq!(call(&gw, &tok, "echo__b").await.0, 200); // budget 3
    let (s, v) = call(&gw, &tok, "echo__c").await; // budget 4 -> over
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("nested_budget_exceeded"));
    let svc = insert_user(&gw.pool, "svc:summarise", "service").await;
    grant(&gw.pool, "user", &svc.to_string(), "capability:echo").await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 1, 1, 0)").bind(svc).execute(&gw.pool).await.unwrap();
    let stok = mint(&gw, &service_claims(svc, "capability:summarise", 0));
    assert_eq!(call(&gw, &stok, "echo__a").await.0, 200);
    let (s, v) = call(&gw, &stok, "echo__a").await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("quota_exceeded"));
}

/// G2: the gateway `/mcp` route authorizes `capability:<callee>` at capability level; a per-tool grant does not open it.
#[tokio::test]
async fn a_per_tool_principal_cannot_reach_the_capability_through_the_gateway_mcp() {
    let (gw, _rec) = start_mcp(cfg(), Recorder::default()).await;
    let (svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &[]).await;
    grant(&gw.pool, "user", &svc.to_string(), "capability:echo/a").await;
    let (s, v) = call(&gw, &tok, "echo__a").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_permitted"), "{v}");
    // Positive control: the capability-level grant opens it.
    grant(&gw.pool, "user", &svc.to_string(), "capability:echo").await;
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 200);
}

/// A transport failure to the callee is an `isError` result with a FIXED message (no internal detail); a dead turn is 401.
#[tokio::test]
async fn a_callee_transport_error_is_a_fixed_iserror_and_a_dead_turn_is_401() {
    let (gw, _rec) = start_mcp(
        cfg(),
        Recorder {
            fail_calls: true,
            ..Default::default()
        },
    )
    .await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], true);
    assert!(
        !v.to_string().contains("boom"),
        "no internal detail may leak: {v}"
    );
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    let dead = mint(&gw,
        &turn_claims(user, "capability:summarise", "gone", "chan"),
    );
    let (s, v) = call(&gw, &dead, "echo__x").await;
    assert_eq!(s, 401, "{v}");
    assert!(msg(&v).starts_with("turn_ended"));
}

async fn raw_rpc(gw: &Gw, token: &str, body: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let s = resp.status().as_u16();
    (s, resp.json::<Value>().await.unwrap_or(Value::Null))
}

/// Hardening 1: a repeated key in the request object or in `params` is a 400 (parser differential).
#[tokio::test]
async fn mcp_refuses_duplicate_keys_in_the_request_and_in_params() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (_svc, tok) = mcp_world(
        &gw,
        &["echo", "other"],
        &[("echo", json!({})), ("other", json!({}))],
        &["echo"],
    )
    .await;
    let dup_params = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"other__x"},"params":{"name":"echo__x"}}"#;
    let dup_name = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"other__x","name":"echo__x"}}"#;
    let dup_method = r#"{"jsonrpc":"2.0","id":1,"method":"ping","method":"tools/call","params":{"name":"echo__x"}}"#;
    for (label, body) in [
        ("params", dup_params),
        ("params.name", dup_name),
        ("method", dup_method),
    ] {
        let (s, v) = raw_rpc(&gw, &tok, body).await;
        assert_eq!(s, 400, "{label}: {v}");
        assert!(msg(&v).starts_with("invalid_request_error"), "{label}: {v}");
    }
    assert_eq!(
        rec.calls().len(),
        0,
        "no duplicate-key request dialled a callee"
    );
    let ok = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo__x","arguments":{"k":1}}}"#;
    assert_eq!(
        raw_rpc(&gw, &tok, ok).await.0,
        200,
        "positive control: the single-key form passes"
    );
    assert_eq!(rec.calls().len(), 1);
}

/// Hardening 2: a name matching more than one declared `<Y>__` prefix is refused.
#[tokio::test]
async fn an_ambiguous_tool_name_is_refused_and_unambiguous_names_still_work() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (_svc, tok) = mcp_world(
        &gw,
        &["a", "a__b"],
        &[("a", json!({})), ("a__b", json!({}))],
        &["a", "a__b"],
    )
    .await;
    let (s, v) = call(&gw, &tok, "a__b__c").await;
    assert_eq!(s, 400, "{v}");
    assert!(msg(&v).contains("ambiguous tool name"), "{v}");
    assert_eq!(rec.calls().len(), 0);
    let (s, _) = call(&gw, &tok, "a__x").await;
    assert_eq!(s, 200);
    assert_eq!(
        (
            rec.calls()[0].endpoint.as_str(),
            rec.calls()[0].tool.as_str()
        ),
        (ep("a").as_str(), "x")
    );
    // `a__b` as a whole name is the tool `b` of `a` (the only prefix match)
    let (s, _) = call(&gw, &tok, "a__b").await;
    assert_eq!(s, 200);
    assert_eq!(
        (
            rec.calls()[1].endpoint.as_str(),
            rec.calls()[1].tool.as_str()
        ),
        (ep("a").as_str(), "b")
    );
}

/// Hardening 3: a REGISTERED but undeclared target is an audited 403 not_declared; an unregistered one stays 400.
/// Mutation: returning the bare 400 for the undeclared branch must fail this.
#[tokio::test]
async fn a_registered_but_undeclared_target_is_not_declared_and_audited_while_unknown_stays_400() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let (svc, tok) = mcp_world(
        &gw,
        &["echo"],
        &[
            ("echo", json!({})),
            ("secret", json!({})),
            ("sec__ret", json!({})),
        ],
        &["echo", "secret", "sec__ret"],
    )
    .await;
    let (s, v) = call(&gw, &tok, "secret__x").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_declared"), "{v}");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "not_declared lists nothing");
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:secret",
            "deny",
            "capability:summarise"
        )
        .await,
        1
    );
    // a capability name containing the separator is found too
    let (s, v) = call(&gw, &tok, "sec__ret__x").await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(
        audit_count(
            &gw.pool,
            svc,
            "capability:sec__ret",
            "deny",
            "capability:summarise"
        )
        .await,
        1
    );
    // D9: a repeat of the same refusal is suppressed (still 403), the other resource above kept its own row.
    let (s, v) = call(&gw, &tok, "secret__y").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_declared"), "{v}");
    assert_eq!(
        audit_count(&gw.pool, svc, "capability:secret", "deny", "capability:summarise").await,
        1,
        "the repeat on the same key writes no second row"
    );
    let (s, _) = call(&gw, &tok, "nobody__x").await;
    assert_eq!(s, 400, "unregistered prefix stays a plain 400");
    let denies: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND resource LIKE 'capability:nobody%'").bind(svc).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(
        denies, 0,
        "nothing is audited against a name that is no capability"
    );
    assert_eq!(rec.calls().len(), 0, "no refusal dialled a callee");
    assert_eq!(
        call(&gw, &tok, "echo__x").await.0,
        200,
        "positive control: declared -> 200"
    );
}

/// Hardening 4: a callee that never answers ends in a 504 at the overall deadline and frees the permit.
#[tokio::test]
async fn a_hung_callee_ends_in_504_at_the_deadline_and_releases_the_permit() {
    let (gw, _rec) = start_mcp_with(
        cfg(),
        Recorder {
            hang: true,
            ..Default::default()
        },
        Some(Duration::from_millis(800)),
        Some(1),
    )
    .await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let timeout_series = r#"kubeclaw_gateway_tool_calls_total{capability="echo",outcome="gateway_timeout"}"#;
    let t0 = metric_value(timeout_series);
    for method_call in [true, false] {
        let started = std::time::Instant::now();
        // Bounded here so a missing server-side deadline FAILS instead of hanging the test.
        let (s, v) = tokio::time::timeout(Duration::from_secs(8), async {
            if method_call {
                call(&gw, &tok, "echo__x").await
            } else {
                rpc(&gw, &tok, "tools/list", json!({})).await
            }
        })
        .await
        .expect("the gateway must answer at its own deadline");
        assert_eq!(s, 504, "{v}");
        assert!(msg(&v).starts_with("gateway_timeout"), "{v}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }
    assert_eq!(metric_value(timeout_series) - t0, 1.0, "the deadline exit of the tools/call is counted as gateway_timeout");
    // with max_in_flight = 1 a leaked permit would make this a 429 concurrency_cap
    assert_eq!(
        rpc(&gw, &tok, "ping", json!({})).await.0,
        200,
        "the permit was released"
    );
}

// ---- C4: the permit pools -------------------------------------------------------------------------------------------------------------

/// `cfg()` with the pre-auth pool and the route pools set by `f`.
fn pools_cfg(pre_auth: usize, f: impl FnOnce(&mut kubeclaw_coordinator::gateway::permits::PoolConfig)) -> GatewayConfig {
    let mut pools = kubeclaw_coordinator::gateway::permits::PoolConfig::default();
    f(&mut pools);
    GatewayConfig { max_pre_auth: pre_auth, pools, ..cfg() }
}

fn limits(total: usize, per_caller: usize) -> kubeclaw_coordinator::gateway::permits::PoolLimits {
    kubeclaw_coordinator::gateway::permits::PoolLimits { total, per_caller }
}

/// The gauge is process-global; these tests read it exactly because every `Gw` holds `LOG_LOCK` for the whole test, which serialises
/// all gateway tests of this binary.
fn in_flight(pool: &str) -> f64 {
    metric_value(&format!("kubeclaw_gateway_in_flight{{pool=\"{pool}\"}}"))
}

/// Waits until the gauge of `pool` reads `n` (the server has taken, or given back, its permit).
async fn wait_in_flight(pool: &str, n: f64) {
    for _ in 0..500 {
        if in_flight(pool) == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("in_flight{{pool={pool}}} is {} and never reached {n}", in_flight(pool));
}

async fn rpc_at(addr: std::net::SocketAddr, token: &str, method: &str) -> (u16, Value) {
    let params = if method == "tools/call" { json!({"name": "echo__x", "arguments": {"q": 1}}) } else { json!({}) };
    let resp = reqwest::Client::new()
        .post(format!("http://{addr}/mcp"))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}))
        .send()
        .await
        .unwrap();
    (resp.status().as_u16(), resp.json::<Value>().await.unwrap_or(Value::Null))
}

/// A `tools/call` that the blocking recorder never answers: it holds its permits until the returned task is aborted.
fn hold_call(addr: std::net::SocketAddr, token: String) -> tokio::task::JoinHandle<(u16, Value)> {
    tokio::spawn(async move { rpc_at(addr, &token, "tools/call").await })
}

/// A second service capability `name` that may call `echo`, with its depth-`depth` token.
async fn extra_caller(gw: &Gw, name: &str, depth: u8) -> String {
    let svc = insert_user(&gw.pool, &format!("svc:{name}"), "service").await;
    insert_capability(&gw.pool, name, json!({"llm": true, "capabilities": ["echo"]})).await;
    grant(&gw.pool, "user", &svc.to_string(), "capability:echo").await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    let mut c = service_claims(svc, &format!("capability:{name}"), 0);
    c.depth = depth;
    mint(gw, &c)
}

/// The depth-2 token of `summarise` (the world's own caller, one hop deeper).
fn deeper(gw: &Gw, svc: Uuid) -> String {
    let mut c = service_claims(svc, "capability:summarise", 0);
    c.depth = 2;
    mint(gw, &c)
}

async fn abort_and_wait(held: tokio::task::JoinHandle<(u16, Value)>, pool: &str) {
    held.abort();
    let _ = held.await;
    wait_in_flight(pool, 0.0).await;
}

/// C4-1: a nested hop (delegation depth 2 or more) draws on its own pool, so a full entry pool cannot starve it.
#[tokio::test]
async fn nested_hop_admitted_when_the_entry_pool_is_full() {
    let (gw, rec) = start_mcp(pools_cfg(64, |p| (p.mcp, p.mcp_nested) = (limits(1, 1), limits(1, 1))), Recorder::blocking()).await;
    let (svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let other = extra_caller(&gw, "other", 1).await;
    let held = hold_call(gw.addr, tok.clone());
    until_dialled(&rec, 1).await;
    assert_eq!(in_flight("mcp"), 1.0);
    let (s, v) = rpc_at(gw.addr, &other, "ping").await;
    assert_eq!((s, msg(&v).starts_with("concurrency_cap")), (429, true), "the entry pool is full: {v}");
    let (s, v) = rpc_at(gw.addr, &deeper(&gw, svc), "ping").await;
    assert_eq!(s, 200, "the nested hop is admitted from mcp_nested: {v}");
    // ... and the nested pool is full once ITS permit is taken, as any pool.
    let nested = hold_call(gw.addr, deeper(&gw, svc));
    until_dialled(&rec, 2).await;
    wait_in_flight("mcp_nested", 1.0).await;
    let (s, _) = rpc_at(gw.addr, &deeper(&gw, svc), "ping").await;
    assert_eq!(s, 429, "the nested pool is its own pool of 1");
    abort_and_wait(nested, "mcp_nested").await;
    abort_and_wait(held, "mcp").await;
}

/// C4-2: one `via` fills only its own share of the LLM pool; another `via` is still admitted.
#[tokio::test]
async fn one_via_cannot_take_the_whole_llm_pool() {
    let gw = start(pools_cfg(64, |p| p.llm = limits(4, 1)), None).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(r#"{"id":"m","type":"message","usage":{"input_tokens":1,"output_tokens":1}}"#, "application/json")
                .set_delay(Duration::from_millis(1500)),
        )
        .mount(&gw.upstream)
        .await;
    let (_svc, a) = rag_with_llm(&gw).await;
    let b = extra_caller(&gw, "other", 1).await;
    let send = |addr: std::net::SocketAddr, tok: String| async move {
        let r = reqwest::Client::new()
            .post(format!("http://{addr}/v1/messages"))
            .header("x-kubeclaw-delegation", &tok)
            .json(&json!({"model": MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]}))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json::<Value>().await.unwrap_or(Value::Null))
    };
    let first = tokio::spawn(send(gw.addr, a.clone()));
    wait_in_flight("llm", 1.0).await;
    let (s, v) = send(gw.addr, a).await;
    assert_eq!((s, msg(&v).starts_with("concurrency_cap")), (429, true), "the same via is at its share of 1: {v}");
    let (s, v) = send(gw.addr, b).await;
    assert_eq!(s, 200, "another via is admitted with the pool at 1 of 4: {v}");
    assert_eq!(first.await.unwrap().0, 200);
    wait_in_flight("llm", 0.0).await;
}

/// C4-1: the pre-auth permit is released once the route permit is taken. With ONE pre-auth permit, a call held at its callee does not
/// block the next request's body read and authentication.
#[tokio::test]
async fn pre_auth_permit_is_released_after_authentication() {
    let (gw, rec) = start_mcp(pools_cfg(1, |_| ()), Recorder::blocking()).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let held = hold_call(gw.addr, tok.clone());
    until_dialled(&rec, 1).await;
    assert_eq!((in_flight("pre_auth"), in_flight("mcp")), (0.0, 1.0), "the held call holds its route pool, not a pre-auth slot");
    let (s, v) = rpc_at(gw.addr, &tok, "ping").await;
    assert_eq!(s, 200, "a second request authenticates with the pre-auth pool of 1: {v}");
    abort_and_wait(held, "mcp").await;
}

/// C4-1: a refusal at the route pool (or the per-caller cap) after the pre-auth permit was taken leaks neither.
#[tokio::test]
async fn refusal_at_the_route_pool_leaks_nothing() {
    let (gw, rec) = start_mcp(pools_cfg(2, |p| p.mcp = limits(4, 1)), Recorder::blocking()).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let held = hold_call(gw.addr, tok.clone());
    until_dialled(&rec, 1).await;
    // More refusals than pre-auth permits: a leaked pre-auth permit would turn the later ones into the pool's own 429 for another via.
    for i in 0..5 {
        let (s, v) = rpc_at(gw.addr, &tok, "ping").await;
        assert_eq!((s, msg(&v).starts_with("concurrency_cap")), (429, true), "refusal {i}: {v}");
    }
    assert_eq!((in_flight("pre_auth"), in_flight("mcp")), (0.0, 1.0), "nothing leaked: only the held call is in flight");
    let other = extra_caller(&gw, "other", 1).await;
    for _ in 0..3 {
        assert_eq!(rpc_at(gw.addr, &other, "ping").await.0, 200, "the pool's slots are all still free for another via");
    }
    abort_and_wait(held, "mcp").await;
    assert_eq!(in_flight("pre_auth"), 0.0);
}

/// C4-1: the gauge reports each pool, and the C2 pool `all` is gone.
#[tokio::test]
async fn in_flight_gauge_reports_each_pool() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/anthropic/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(r#"{"type":"message"}"#, "application/json").set_delay(Duration::from_secs(30)))
        .mount(&gw.upstream)
        .await;
    let (svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let llm_tok = extra_caller(&gw, "other", 1).await;
    let addr = gw.addr;
    let mcp = hold_call(addr, tok.clone());
    let nested = hold_call(addr, deeper(&gw, svc));
    until_dialled(&rec, 2).await;
    let llm = tokio::spawn(async move {
        reqwest::Client::new()
            .post(format!("http://{addr}/v1/messages"))
            .header("x-kubeclaw-delegation", &llm_tok)
            .json(&json!({"model": MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]}))
            .send()
            .await
    });
    // `other`: a task route holds its route permit while it reads a body that never arrives; `pre_auth`: a body read before any token.
    let stall = |path: &'static str, token: Option<String>| {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
        let task = tokio::spawn(async move {
            let mut r = reqwest::Client::new().post(format!("http://{addr}{path}"));
            if let Some(t) = token {
                r = r.header("x-kubeclaw-delegation", t);
            }
            r.body(reqwest::Body::wrap_stream(tokio_stream::wrappers::ReceiverStream::new(rx))).send().await
        });
        (tx, task)
    };
    let (other_tx, other) = stall("/v1/tasks/some-task/progress", Some(tok.clone()));
    other_tx.send(Ok(bytes::Bytes::from_static(b"{"))).await.unwrap();
    let (pre_tx, pre) = stall("/mcp", None);
    pre_tx.send(Ok(bytes::Bytes::from_static(b"{"))).await.unwrap();
    for (pool, n) in [("pre_auth", 1.0), ("llm", 1.0), ("mcp", 1.0), ("mcp_nested", 1.0), ("other", 1.0)] {
        wait_in_flight(pool, n).await;
    }
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(!text.contains("pool=\"all\""), "the C2 pool `all` is retired");
    for h in [mcp, nested] {
        h.abort();
    }
    llm.abort();
    other.abort();
    pre.abort();
    for pool in ["pre_auth", "llm", "mcp", "mcp_nested", "other"] {
        wait_in_flight(pool, 0.0).await;
    }
}

/// Hardening 4b: tools/list dials the callees concurrently.
#[tokio::test]
async fn tools_list_dials_callees_concurrently() {
    let rec = Recorder {
        list_delay: Duration::from_millis(1200),
        ..Default::default()
    }
    .with_tools(&ep("c1"), &["t"])
    .with_tools(&ep("c2"), &["t"])
    .with_tools(&ep("c3"), &["t"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(
        &gw,
        &["c1", "c2", "c3"],
        &[("c1", json!({})), ("c2", json!({})), ("c3", json!({}))],
        &["c1", "c2", "c3"],
    )
    .await;
    let started = std::time::Instant::now();
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    let took = started.elapsed();
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 3);
    assert!(
        took >= Duration::from_millis(1200),
        "control: the delay is real ({took:?})"
    );
    assert!(
        took < Duration::from_millis(3000),
        "sequential dialling would take >= 3.6 s ({took:?})"
    );
}

/// Hardening 5: an internal failure of a per-capability decision is logged at error! and the capability skipped.
#[tokio::test]
async fn tools_list_logs_an_internal_decision_failure_and_still_skips_fail_closed() {
    let rec = Recorder::default().with_tools(&ep("echo"), &["echo"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    let needle = "the decision failed internally";
    let before = log_count(needle);
    let (_, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(
        v["result"]["tools"].as_array().unwrap().len(),
        1,
        "control: healthy -> listed"
    );
    assert_eq!(
        log_count(needle),
        before,
        "control: no internal failure, no log"
    );
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_gone")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"]["tools"].as_array().unwrap().len(),
        0,
        "fail closed: skipped"
    );
    assert_eq!(
        log_count(needle),
        before + 1,
        "the internal failure is logged once"
    );
}

/// Validly signed tokens of OTHER types (broker, identity, tunnel) are not delegation tokens:
/// `invalid_token` on both gateway routes, nothing reached. Positive control: a delegation token passes.
/// Mutation: `authenticate` falling back to `KeyRing::verify` must make the broker case fail.
fn foreign_tokens(ring: &KeyRing) -> Vec<(&'static str, String)> {
    let ttl = Duration::from_secs(120);
    vec![
        (
            "broker",
            ring.mint("capability:summarise", "p", &[], ttl, &kubeclaw_broker::ScopeClaim::Unscoped).unwrap(),
        ),
        (
            "identity",
            ring.mint_identity("p", "", "", "summarise", ttl).unwrap(),
        ),
        (
            "tunnel",
            ring.mint_tunnel("capability:summarise", "p", &[], ttl)
                .unwrap(),
        ),
    ]
}

#[tokio::test]
async fn non_delegation_tokens_are_invalid_token_on_v1_messages() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:summarise", "service").await;
    insert_capability(&gw.pool, "summarise", json!({"llm": true})).await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    for (kind, tok) in foreign_tokens(&gw.ring) {
        let (s, v) = post_tok(&gw, &tok, &body()).await;
        assert_eq!(s, 401, "{kind}: {v}");
        assert!(msg(&v).starts_with("invalid_token"), "{kind}: {v}");
    }
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        0,
        "the upstream was never reached"
    );
    let ok = mint(&gw, &service_claims(svc, "capability:summarise", 0));
    assert_eq!(
        post_tok(&gw, &ok, &body()).await.0,
        PASSED,
        "positive control: a delegation token passes"
    );
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn non_delegation_tokens_are_invalid_token_on_mcp() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (_svc, ok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    for (kind, tok) in foreign_tokens(&gw.ring) {
        let (s, v) = call(&gw, &tok, "echo__x").await;
        assert_eq!(s, 401, "{kind}: {v}");
        assert!(msg(&v).starts_with("invalid_token"), "{kind}: {v}");
        let r = reqwest::Client::new()
            .post(format!("http://{}/mcp", gw.addr))
            .header("x-api-key", &tok)
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 401, "{kind} via x-api-key");
    }
    assert_eq!(rec.calls().len(), 0, "the callee was never reached");
    assert_eq!(
        call(&gw, &ok, "echo__x").await.0,
        200,
        "positive control: a delegation token passes"
    );
    assert_eq!(rec.calls().len(), 1);
}

// ---------------------------------------------------------------------------
// Follow-up wave A: A3, A5, A11
// ---------------------------------------------------------------------------

/// A3: `/mcp` refuses a declared over-cap Content-Length (413) before reading a
/// byte, exactly like `/v1/messages`: the request carries no body at all, so
/// without the early refusal the server would wait for the body-read deadline.
#[tokio::test]
async fn mcp_refuses_an_over_cap_declared_content_length_before_reading_the_body() {
    let (gw, _rec) = start_mcp(cfg(), Recorder::default()).await;
    let too_large_logged = log_count("request_too_large");
    let raw = raw_http(
        gw.addr,
        &format!(
            "POST /mcp HTTP/1.1\r\nhost: x\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            kubeclaw_coordinator::gateway::BODY_CAP_BYTES + 1
        ),
        None,
    )
    .await;
    assert!(raw.starts_with("HTTP/1.1 413"), "{raw}");
    assert!(raw.contains("request_too_large"), "{raw}");
    assert_eq!(
        log_count("request_too_large"),
        too_large_logged + 1,
        "the refusal warns exactly once"
    );
    // Positive control: a body exactly at the cap is read and reaches auth (401).
    let at_cap = vec![b'x'; kubeclaw_coordinator::gateway::BODY_CAP_BYTES];
    assert_eq!(
        reqwest::Client::new()
            .post(format!("http://{}/mcp", gw.addr))
            .body(at_cap)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        401
    );
}

/// A5: a signed service token whose `sub` has no `"user"` row is a clean audited
/// 403 `wrong_kind`, never a 500. `authz_audit.principal` is deliberately not
/// foreign-keyed (migration 0004), so the refusal row is written for the vanished
/// principal; this pins that behaviour.
#[tokio::test]
async fn a_token_whose_sub_no_longer_exists_is_an_audited_403_not_a_500() {
    let gw = start(cfg(), None).await;
    let (svc, good) = rag_with_llm(&gw).await;
    assert_eq!(post_tok(&gw, &good, &body()).await.0, PASSED, "control");
    let ghost = Uuid::new_v4();
    let tok = mint(&gw, &service_claims(ghost, "capability:rag", 0));
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("wrong_kind"), "{v}");
    assert_eq!(
        audit_count(&gw.pool, ghost, "llm:messages", "deny", "capability:rag").await,
        1,
        "the refusal is audited against the vanished principal"
    );
    // The real scenario: a once-valid principal deleted after its token was minted.
    sqlx::query(r#"DELETE FROM "user" WHERE id = $1"#)
        .bind(svc)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = post_tok(&gw, &good, &body()).await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("wrong_kind"), "{v}");
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:messages", "deny", "capability:rag").await,
        1
    );
}

/// A11: an A -> B -> C /mcp chain. A's call to B yields B's child delegation; B's
/// own call to C (made with that delegation) is judged against the SAME charged
/// principal and B's declared `uses`. A refusal there never dials C.
#[tokio::test]
async fn a_middle_hop_call_is_refused_without_dialling_the_leaf() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok_a) = mcp_world(
        &gw,
        &["mid"],
        &[
            ("mid", json!({"capabilities": ["leaf"]})),
            ("leaf", json!({})),
        ],
        &["mid"],
    )
    .await;
    // A -> B: fine; B declares `uses`, so a child delegation (via capability:mid) goes along.
    assert_eq!(call(&gw, &tok_a, "mid__go").await.0, 200);
    assert_eq!(rec.calls().len(), 1);
    let child = rec.calls()[0]
        .delegation
        .clone()
        .expect("mid declares uses -> a child delegation");

    // B -> C: the charged principal lacks capability:leaf.
    let (s, v) = call(&gw, &child, "leaf__do").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_permitted"), "{v}");
    assert_eq!(rec.calls().len(), 1, "leaf was never dialled");
    assert_eq!(
        audit_count(&gw.pool, svc, "capability:leaf", "deny", "capability:mid").await,
        1,
        "the denial names the middle hop as via"
    );

    // Positive control: the same chain with the grant succeeds and dials the leaf.
    grant(&gw.pool, "user", &svc.to_string(), "capability:leaf").await;
    let (s, v) = call(&gw, &child, "leaf__do").await;
    assert_eq!(s, 200, "{v}");
    let calls = rec.calls();
    assert_eq!(calls.len(), 2, "now leaf is dialled");
    assert_eq!(
        (calls[1].endpoint.as_str(), calls[1].tool.as_str()),
        (ep("leaf").as_str(), "do")
    );
    assert_eq!(
        audit_count(&gw.pool, svc, "capability:leaf", "allow", "capability:mid").await,
        1
    );

    // B not declaring C is refused too (before authorize), still without a dial.
    sqlx::query("UPDATE capability_manifest SET uses = '{}'::jsonb WHERE name = 'mid'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = call(&gw, &child, "leaf__do").await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_declared"), "{v}");
    assert_eq!(rec.calls().len(), 2, "no further dial");
}

// ---- Task 5: callee claims (principal claims G1, spec D8, §4.3, §4.4) ----

use kubeclaw_test_support::fixtures::{add_member, widen_unverified_ceiling};

/// Sets a manifest's `identity_claims` directly (the admin route is covered in admin_registry.rs).
async fn declare(pool: &PgPool, kind: &str, name: &str, claims: Value) {
    let table = match kind {
        "capability" => "capability_manifest",
        "tool" => "tool_manifest",
        other => panic!("unknown manifest kind {other}"),
    };
    sqlx::query(&format!(
        "UPDATE {table} SET identity_claims = $1 WHERE name = $2"
    ))
    .bind(&claims)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
}

/// A human with an email and groups, calling `rag` via `summarise` in turn `t1` on `chan`
/// (`verification` of that channel is a parameter). `summarise` (the CALLER) declares email and
/// every group; `rag` (the CALLEE) declares username and the `team-` groups only.
async fn turn_callee_world(gw: &Gw, verification: &str) -> (Uuid, String) {
    insert_channel(&gw.pool, "chan", verification).await;
    let user = insert_user(&gw.pool, "ursula", "human").await;
    sqlx::query(r#"UPDATE "user" SET email = 'ursula@example.com' WHERE id = $1"#)
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    add_member(&gw.pool, user, "team-a", "local").await;
    add_member(&gw.pool, user, "team-b", "oidc:https://idp.example:8443").await;
    add_member(&gw.pool, user, "secret-club", "local").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": ["rag"]})).await;
    insert_capability(&gw.pool, "rag", json!({})).await;
    declare(
        &gw.pool,
        "capability",
        "summarise",
        json!({"email": true, "groups": true}),
    )
    .await;
    declare(
        &gw.pool,
        "capability",
        "rag",
        json!({"username": true, "groups": {"prefixes": ["team-"]}}),
    )
    .await;
    grant(&gw.pool, "user", &user.to_string(), "capability:rag").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:rag").await;
    let tok = mint(gw,
        &turn_claims(user, "capability:summarise", "t1", "chan"),
    );
    (user, tok)
}

fn g(name: &str, source: &str) -> kubeclaw_broker::GroupClaim {
    kubeclaw_broker::GroupClaim::new(name, source)
}

/// Mutation 5 (use the caller's declaration for the callee) must make this fail.
#[tokio::test]
async fn a_callee_gets_claims_per_its_own_declaration_for_the_original_principal() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let (s, body) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(s, 200, "{body}");
    let c = rec.calls().pop().expect("the callee was dialled");
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "rag")
        .unwrap();
    assert_eq!(
        ident.principal,
        user.to_string(),
        "the ORIGINAL charged principal"
    );
    assert_eq!(
        ident.channel_verified,
        Some(true),
        "from the original conversation's channel"
    );
    assert_eq!(
        ident.username.as_deref(),
        Some("ursula"),
        "the callee declared username"
    );
    assert_eq!(
        ident.email, None,
        "the CALLER declared email; the callee did not, so it never appears"
    );
    assert_eq!(
        ident.groups,
        Some(vec![
            g("team-a", "local"),
            g("team-b", "oidc:https://idp.example:8443")
        ]),
        "the callee's prefix filter applies; `secret-club` is dropped, the caller's all-groups declaration is irrelevant"
    );
    assert!(
        !body.to_string().contains(&c.identity),
        "the caller never receives the callee's token"
    );
}

/// D4 + D8: an unverified ORIGINAL channel suppresses everything but the flag, even for a callee.
#[tokio::test]
async fn an_unverified_original_channel_suppresses_the_callee_claims() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "none").await;
    widen_unverified_ceiling(&gw.pool, "capability:rag").await;
    assert_eq!(call(&gw, &tok, "rag__lookup").await.0, 200);
    let c = rec.calls().pop().expect("the callee was dialled");
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "rag")
        .unwrap();
    assert_eq!(
        (
            ident.channel_verified,
            ident.username,
            ident.email,
            ident.groups
        ),
        (Some(false), None, None, None)
    );
    // positive control: the SAME user, token and callee once the channel is verified discloses the declaration
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'chan-type'")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(call(&gw, &tok, "rag__lookup").await.0, 200);
    let c = rec.calls().pop().unwrap();
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "rag")
        .unwrap();
    assert_eq!(ident.channel_verified, Some(true));
    assert_eq!(ident.username.as_deref(), Some("ursula"));
}

#[tokio::test]
async fn a_service_mode_callee_is_not_suppressed_and_carries_no_channel_verified() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (_svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
    declare(
        &gw.pool,
        "capability",
        "rag",
        json!({"username": true, "email": true, "groups": true}),
    )
    .await;
    assert_eq!(call(&gw, &tok, "rag__lookup").await.0, 200);
    let c = rec.calls().pop().unwrap();
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&c.identity, "rag")
        .unwrap();
    assert_eq!(ident.channel_verified, None);
    assert_eq!(ident.username.as_deref(), Some("svc:summarise"));
    assert_eq!(ident.email, Some(None));
    assert_eq!(ident.groups, Some(vec![]));
}

/// Mutation 2 (fall back to `channel_verified: true` on a lookup failure) must make this fail.
#[tokio::test]
async fn a_channel_lookup_failure_fails_the_callee_mint_closed() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    // Authorization must still pass once the channel row is gone (a missing channel reads as
    // unverified), so the ONLY thing standing between the callee and a disclosure is the mint.
    widen_unverified_ceiling(&gw.pool, "capability:rag").await;
    assert_eq!(
        call(&gw, &tok, "rag__lookup").await.0,
        200,
        "positive control: the channel exists"
    );
    let dialled = rec.calls().len();
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan'")
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(
        s, 500,
        "fail closed with an internal error, never a verified token: {v}"
    );
    assert_eq!(
        rec.calls().len(),
        dialled,
        "the callee must not be dialled when the lookup fails"
    );
}

#[tokio::test]
async fn a_disabled_original_principal_gets_no_callee_token() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    assert_eq!(
        call(&gw, &tok, "rag__lookup").await.0,
        200,
        "positive control"
    );
    let dialled = rec.calls().len();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    // C9-2: admission refuses a disabled user on the very next request, before `authorize()` and any mint (it was the audited
    // `not_permitted` of `authorize()`, S3-T4; the observable is now the audited 403 `principal_disabled`), and no dial.
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("principal_disabled"), "{v}");
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND resource = 'mcp:tools/call' AND verdict = 'deny' ORDER BY id DESC LIMIT 1")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(reason, "principal_disabled", "the admission refusal row (not authorize()'s)");
    assert_eq!(rec.calls().len(), dialled, "the callee must not be dialled");
}

/// R11: the pending twin of the disabled-principal refusal. A `pending` original principal is denied by `authorize()`
/// (positive `status = 'active'`), audited, and the callee is never dialled.
#[tokio::test]
async fn a_pending_original_principal_gets_no_callee_token() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    assert_eq!(
        call(&gw, &tok, "rag__lookup").await.0,
        200,
        "positive control"
    );
    let dialled = rec.calls().len();
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    // C9-2: refused by admission (`principal_disabled`) before `authorize()` is reached.
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("principal_disabled"), "{v}");
    let reason: String = sqlx::query_scalar(
        "SELECT reason FROM authz_audit WHERE principal = $1 AND resource = 'mcp:tools/call' AND verdict = 'deny' ORDER BY id DESC LIMIT 1")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(reason, "principal_disabled", "the admission refusal row (not authorize()'s)");
    assert_eq!(rec.calls().len(), dialled, "the callee must not be dialled");
}

#[tokio::test]
async fn tools_list_tokens_stay_claim_free_even_for_a_declaring_callee() {
    let (gw, rec) = start_mcp(
        cfg(),
        Recorder::default().with_tools(&ep("rag"), &["lookup"]),
    )
    .await;
    let (_svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
    declare(
        &gw.pool,
        "capability",
        "rag",
        json!({"username": true, "groups": true}),
    )
    .await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let listed = rec.list_identities.lock().unwrap().clone();
    assert_eq!(listed.len(), 1, "the callee was listed once: {listed:?}");
    let ident = gw
        .ring
        .verifying_only()
        .verify_identity(&listed[0].1, "rag")
        .unwrap();
    assert_eq!(
        (
            ident.channel_verified,
            ident.username,
            ident.email,
            ident.groups
        ),
        (None, None, None, None)
    );
    // positive control: a tools/call to the same callee DOES carry the claims
    assert_eq!(call(&gw, &tok, "rag__lookup").await.0, 200);
    let called = rec.calls().pop().unwrap();
    let c = gw
        .ring
        .verifying_only()
        .verify_identity(&called.identity, "rag")
        .unwrap();
    assert_eq!(c.username.as_deref(), Some("svc:summarise"));
}

/// Spec §3.4: over budget fails THIS call with the code; the callee is never dialled. Self-measuring:
/// the budget is EXACTLY the length of the claim-free callee token, so claims alone cause the overflow.
#[tokio::test]
async fn an_over_budget_callee_token_fails_the_call_with_the_code() {
    // Phase 1: the claim-free (undeclared) service-mode callee token under the default budget.
    let claim_free_len = {
        let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
        let (_svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
        assert_eq!(call(&gw, &tok, "rag__lookup").await.0, 200);
        rec.calls().pop().unwrap().identity.len()
    }; // the first gateway (and its log lock) is dropped before phase 2 starts
       // Phase 2: a gateway whose budget is exactly that length.
    let tight = GatewayConfig {
        identity_token_max_bytes: claim_free_len,
        ..cfg()
    };
    let (gw, rec) = start_mcp(tight, Recorder::generic()).await;
    let (_svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
    // control: the claim-free call fits the budget exactly and is dialled
    let (_, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(
        v["result"]["isError"], false,
        "claim-free control at the boundary: {v}"
    );
    assert_eq!(rec.calls().len(), 1);
    // the same call WITH claims overflows: this one call fails with the code, nothing is dialled
    declare(
        &gw.pool,
        "capability",
        "rag",
        json!({"username": true, "groups": true}),
    )
    .await;
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(s, 200, "a JSON-RPC result, not an HTTP failure: {v}");
    assert_eq!(v["result"]["isError"], true, "{v}");
    assert_eq!(
        v["result"]["content"][0]["text"], "identity_claims_too_large",
        "{v}"
    );
    assert_eq!(
        rec.calls().len(),
        1,
        "never dialled for the over-budget call"
    );
}

/// G4: a callee that declares ONLY `uses.embeddings` is still a delegation-bearing callee
/// (`Uses::is_empty()` is false), so `/mcp tools/call` mints it a child delegation.
#[tokio::test]
async fn a_callee_declaring_only_embeddings_gets_a_child_delegation_through_mcp() {
    assert_a_callee_declaring_only_gets_a_child_delegation("embeddings", "emb", "embed").await;
}

#[tokio::test]
async fn embeddings_happy_path_is_byte_identical_and_the_upstream_sees_only_the_coordinators_token()
{
    let gw = start(cfg_emb(), None).await;
    let (_svc, tok) = rag_with(&gw, json!({"embeddings": true}), &["llm:embeddings"]).await;
    let upstream_body = "{ \"object\":\"list\",  \"data\":[{\"object\":\"embedding\",\"embedding\":[0.5,0.25],\"index\":0}],\n \"model\":\"test-embed\",\"usage\":{\"prompt_tokens\":2,\"total_tokens\":2} }";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/embeddings/v1/embeddings"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(upstream_body, "application/json"))
        .mount(&gw.upstream)
        .await;
    let raw_req = "{\"model\":\"test-embed\",   \"input\": [\"a\",\"b\"],\"encoding_format\":\"float\",\"x_unknown\":{\"k\":1}}";
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/embeddings", gw.addr))
        .header("x-api-key", &tok)
        .header("x-kubeclaw-delegation", &tok)
        .header("openai-organization", "org-secret")
        .header("x-custom-leak", "secret-ish")
        .header("content-type", "application/json")
        .body(raw_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(
        resp.text().await.unwrap(),
        upstream_body,
        "response returned unchanged"
    );
    let reqs = gw.upstream.received_requests().await.unwrap();
    let up = reqs
        .iter()
        .find(|r| r.url.path() == "/embeddings/v1/embeddings" && r.body == raw_req.as_bytes())
        .expect("the upstream received the caller's body byte-for-byte");
    let broker_tok = up
        .headers
        .get(kubeclaw_proto::TOKEN_HEADER)
        .expect("coordinator token header")
        .to_str()
        .unwrap();
    let claims = gw.ring.verify(broker_tok).expect("a real broker token");
    assert_eq!(
        (claims.workload.as_str(), claims.creds),
        ("coordinator", vec!["embeddings".to_string()]),
        "the token names the configured upstream entry"
    );
    assert_eq!(up.headers.get("content-type").unwrap(), "application/json");
    for forbidden in [
        "x-api-key",
        "x-kubeclaw-delegation",
        "authorization",
        "openai-organization",
        "x-custom-leak",
    ] {
        assert!(
            up.headers.get(forbidden).is_none(),
            "{forbidden} must not be forwarded"
        );
    }
    for (name, value) in up.headers.iter() {
        assert!(
            !value.to_str().unwrap_or("").contains(&tok),
            "header {name} leaks the delegation token"
        );
    }
}

/// D6 (unchanged): `Authorization` is never a credential on ANY gateway route and is never
/// forwarded. Alone it is `no_token`; beside a real credential it is neither a conflict nor
/// forwarded. Traced to the wire: the upstream's received requests are inspected.
#[tokio::test(flavor = "current_thread")]
async fn authorization_is_ignored_on_every_gateway_route_and_never_forwarded() {
    let (buf, _guard) = capture();
    let gw = start(cfg_all(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(
        &gw.pool,
        "rag",
        json!({"llm": true, "embeddings": true, "chat": true}),
    )
    .await;
    for res in ["llm:messages", "llm:embeddings", "llm:chat"] {
        grant(&gw.pool, "user", &svc.to_string(), res).await;
    }
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let bearer = format!("Bearer {tok}");
    for (path, b) in [
        ("/v1/messages", body()),
        ("/v1/embeddings", emb_body()),
        ("/v1/chat/completions", chat_body()),
    ] {
        let (s, v, _) = post_to(&gw, path, &[("authorization", &bearer)], &b).await;
        assert_eq!(s, 401, "{path}: {v}");
        assert!(msg(&v).starts_with("no_token"), "{path}: {v}");
        // beside a real credential it is ignored: no conflict, and never forwarded
        let (s, v, _) = post_to(
            &gw,
            path,
            &[("authorization", "Bearer garbage"), ("x-api-key", &tok)],
            &b,
        )
        .await;
        assert_eq!(s, PASSED, "positive control {path}: {v}");
    }
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("authorization", &bearer)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status().as_u16(),
        401,
        "/mcp ignores Authorization too"
    );
    let reqs = gw.upstream.received_requests().await.unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "positive control: exactly the three accepted calls reached the upstream"
    );
    for r in &reqs {
        assert!(
            r.headers.get("authorization").is_none(),
            "Authorization must never be forwarded"
        );
        assert!(r.headers.get(kubeclaw_proto::TOKEN_HEADER).is_some());
    }
    let logs = captured(&buf);
    assert!(
        logs.contains("gateway.embeddings")
            && logs.contains("gateway.llm")
            && logs.contains("gateway.chat"),
        "capture is live"
    );
    assert!(!logs.contains(&tok), "no token value in the logs");
}

/// §3.3 over HTTP, row by row: the existing two-header rule, now also on the embeddings route.
#[tokio::test]
async fn embeddings_credential_headers_follow_the_two_header_rule() {
    assert_two_header_rule(&EMB_OP).await;
}

/// Mutation 3 (skip the declared check) must make this fail.
#[tokio::test]
async fn embeddings_undeclared_is_not_declared_and_audited() {
    let gw = start(cfg_emb(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await; // declares llm ONLY
    grant(&gw.pool, "user", &svc.to_string(), "llm:embeddings").await; // granted but not declared
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(code_of(&v), "not_declared");
    assert_eq!(v["error"]["type"], "permission_error");
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:embeddings", "deny", "capability:rag").await,
        1
    );
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 0);
    // positive control: declaring it lets the SAME token through (the manifest is re-read live)
    sqlx::query("UPDATE capability_manifest SET uses = '{\"llm\":true,\"embeddings\":true}' WHERE name = 'rag'")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(post_emb_tok(&gw, &tok, &emb_body()).await.0, PASSED);
}

/// Mutation 5 (skip authorize) must make this fail.
#[tokio::test]
async fn embeddings_without_the_grant_is_not_permitted_and_the_grants_are_independent() {
    let gw = start(cfg_emb(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true, "embeddings": true})).await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await; // NOT llm:embeddings
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        PASSED,
        "control: messages is granted"
    );
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(code_of(&v), "not_permitted");
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:embeddings", "deny", "capability:rag").await,
        1
    );
    grant(&gw.pool, "user", &svc.to_string(), "llm:embeddings").await;
    assert_eq!(
        post_emb_tok(&gw, &tok, &emb_body()).await.0,
        PASSED,
        "positive control"
    );
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:embeddings", "allow", "capability:rag").await,
        1
    );
    // the reverse: llm:embeddings alone does not open /v1/messages
    let svc2 = insert_user(&gw.pool, "svc:rag2", "service").await;
    insert_capability(&gw.pool, "rag2", json!({"llm": true, "embeddings": true})).await;
    grant(&gw.pool, "user", &svc2.to_string(), "llm:embeddings").await;
    let tok2 = mint(&gw, &service_claims(svc2, "capability:rag2", 0));
    assert_eq!(post_emb_tok(&gw, &tok2, &emb_body()).await.0, PASSED);
    let (s, v) = post_tok(&gw, &tok2, &body()).await;
    assert_eq!(
        (s, msg(&v).starts_with("not_permitted")),
        (403, true),
        "{v}"
    );
}

/// The channel ceiling for the new resource: an unverified channel gets no embeddings until
/// the operator widens `unverified-ceiling` (spec D5).
#[tokio::test]
async fn embeddings_unverified_channel_is_denied_until_the_ceiling_is_widened() {
    let gw = start(cfg_emb(), None).await;
    let (user, tok) = turn_world(
        &gw,
        "none",
        json!({"embeddings": true}),
        &["llm:embeddings"],
    )
    .await;
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!(s, 403, "{v}");
    let (reason, via): (String, Option<String>) = sqlx::query_as(
        "SELECT reason, via FROM authz_audit WHERE principal = $1 AND resource = 'llm:embeddings' AND verdict = 'deny' ORDER BY id DESC LIMIT 1")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert!(
        reason.contains("unverified"),
        "the operator must see WHY: {reason}"
    );
    assert_eq!(via.as_deref(), Some("capability:rag"));
    let role: Uuid = sqlx::query_scalar("SELECT id FROM role WHERE name = 'unverified-ceiling'")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'llm:embeddings')")
        .bind(role)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post_emb_tok(&gw, &tok, &emb_body()).await.0,
        PASSED,
        "positive control"
    );
}

/// Mutation 1 (allow-list bypass) must make this fail. Traced through the listener: the
/// upstream must receive NOTHING for a near-miss model.
#[tokio::test]
async fn embeddings_model_must_match_exactly() {
    let gw = start(cfg_emb(), None).await;
    let (_svc, tok) = rag_with(&gw, json!({"embeddings": true}), &["llm:embeddings"]).await;
    for bad in [
        "Test-Embed",
        " test-embed",
        "test-embed ",
        "test-embed\n",
        "TEST-EMBED",
        "",
        "test-embed2",
    ] {
        let (s, v) = post_emb_tok(&gw, &tok, &json!({"model": bad, "input": "x"})).await;
        assert_eq!(s, 400, "{bad:?}: {v}");
        assert_eq!(code_of(&v), "model_not_allowed", "{bad:?}");
    }
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        0,
        "nothing reached the upstream"
    );
    assert_eq!(
        post_emb_tok(&gw, &tok, &json!({"model": EMB_MODEL, "input": "x"}))
            .await
            .0,
        PASSED
    );
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        1,
        "positive control"
    );
}

/// Mutation 6 (drop the duplicate-key guard) must make this fail: the FIRST `model` is the
/// allow-listed one, the LAST (what `Value` keeps) is not; the bytes go upstream verbatim.
#[tokio::test]
async fn embeddings_duplicate_keys_never_reach_the_upstream() {
    let gw = start(cfg_emb(), None).await;
    let (_svc, tok) = rag_with(&gw, json!({"embeddings": true}), &["llm:embeddings"]).await;
    for raw in [
        r#"{"model":"test-embed","input":"x","model":"evil"}"#,
        r#"{"model":"evil","input":"x","model":"test-embed"}"#,
        r#"{"model":"test-embed","input":"a","input":"b"}"#,
    ] {
        let (s, v) = post_raw(&gw, "/v1/embeddings", &tok, raw).await;
        assert_eq!(s, 400, "{raw}");
        assert_eq!(code_of(&v), "invalid_request_error");
    }
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 0);
    assert_eq!(
        post_emb_tok(&gw, &tok, &emb_body()).await.0,
        PASSED,
        "positive control"
    );
}

/// Step 3a runs BEFORE any DB work: a bad body with a token whose `via` has no manifest is
/// 400, not 403 `via_unknown` (positive control: a valid body reaches step 6).
#[tokio::test]
async fn embeddings_input_validation_runs_before_the_database_steps() {
    let gw = start(cfg_emb(), None).await;
    let svc = insert_user(&gw.pool, "svc:ghost", "service").await;
    let tok = mint(&gw, &service_claims(svc, "capability:ghost", 0));
    for bad in [
        json!({"model": EMB_MODEL}),
        json!({"model": EMB_MODEL, "input": ""}),
        json!({"model": EMB_MODEL, "input": vec!["x"; 257]}),
        json!({"model": EMB_MODEL, "input": [1, 2, 3]}),
    ] {
        let (s, v) = post_emb_tok(&gw, &tok, &bad).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "invalid_request_error"),
            "{bad}: {v}"
        );
    }
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!((s, code_of(&v).as_str()), (403, "via_unknown"), "{v}");
}

/// Shared by the `llm_call` and `embedding_call` tests: a channel-keyed bucket of `kind`
/// (here on `chan2`, 1 token) exhausts independently of any principal bucket. Extracted from the
/// inline tail of `llm_call_bucket_n_allowed_then_429_and_channel_bucket_is_independent`, which
/// now calls it with `("llm_call", "llm:messages", |t| post_tok(..))` -- same assertions.
async fn assert_channel_bucket_is_independent<F, Fut>(gw: &Gw, kind: &str, resource: &str, call: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = u16>,
{
    let user2 = insert_user(&gw.pool, &format!("u2-{kind}"), "human").await;
    grant(&gw.pool, "user", &user2.to_string(), resource).await;
    sqlx::query("INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second) VALUES ('chan2', $1, 1, 1, 0)")
        .bind(kind)
        .execute(&gw.pool)
        .await
        .unwrap();
    let turn = format!("t2-{kind}");
    let _g = gw.live.register(&turn, kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(gw,
        &turn_claims(user2, "capability:rag", &turn, "chan2"),
    );
    assert_eq!(call(tok.clone()).await, PASSED);
    assert_eq!(call(tok).await, 429, "chan2's own bucket ran dry");
}

/// Mutation 2 (charge `llm_call` instead) must make this fail.
#[tokio::test]
async fn embedding_call_is_charged_not_llm_call_and_the_channel_bucket_is_independent() {
    let gw = start(cfg_emb(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    insert_channel(&gw.pool, "chan2", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true, "embeddings": true})).await;
    for res in ["llm:messages", "llm:embeddings"] {
        grant(&gw.pool, "user", &user.to_string(), res).await;
        for ch in ["chan", "chan2"] {
            grant(&gw.pool, "channel_instance", ch, res).await;
        }
    }
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'embedding_call', 2, 2, 0), ($1, 'llm_call', 5, 5, 0)")
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    let llm_tokens = || async {
        sqlx::query_scalar::<_, f64>(
            "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'llm_call'",
        )
        .bind(user)
        .fetch_one(&gw.pool)
        .await
        .unwrap()
    };
    assert_eq!(post_emb_tok(&gw, &tok, &emb_body()).await.0, PASSED);
    assert_eq!(post_emb_tok(&gw, &tok, &emb_body()).await.0, PASSED);
    let (s, v, h) = post_emb(&gw, &[("x-api-key", &tok)], &emb_body()).await;
    assert_eq!(s, 429, "{v}");
    assert_eq!(code_of(&v), "quota_exceeded");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert!(
        h.get("retry-after").is_some(),
        "quota refusals carry retry-after"
    );
    assert_eq!(
        llm_tokens().await,
        5.0,
        "embedding calls never touch the llm_call bucket"
    );
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        PASSED,
        "an exhausted embedding bucket does not block messages"
    );
    assert_eq!(
        llm_tokens().await,
        4.0,
        "positive control: llm_call is live and charged by messages"
    );
    let denies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(user)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(denies, 0, "a quota refusal is not audited");
    // channel bucket: shared with the llm_call test (see the helper below)
    let gwr = &gw;
    assert_channel_bucket_is_independent(
        &gw,
        "embedding_call",
        "llm:embeddings",
        |t: String| async move { post_emb_tok(gwr, &t, &emb_body()).await.0 },
    )
    .await;
}

#[tokio::test]
async fn embeddings_share_the_per_turn_nested_budget_with_llm_calls() {
    let gw = start(
        GatewayConfig {
            max_nested_calls_per_turn: 2,
            max_nested_calls_per_task: 256,
            ..cfg_emb()
        },
        None,
    )
    .await;
    let (_user, tok) = turn_world(
        &gw,
        "oidc_jwt",
        json!({"llm": true, "embeddings": true}),
        &["llm:messages", "llm:embeddings"],
    )
    .await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(post_emb_tok(&gw, &tok, &emb_body()).await.0, PASSED);
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!(
        (s, code_of(&v).as_str()),
        (429, "nested_budget_exceeded"),
        "{v}"
    );
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(
        (s, msg(&v).starts_with("nested_budget_exceeded")),
        (429, true),
        "{v}"
    );
}

#[tokio::test]
async fn embeddings_in_service_mode_are_charged_to_the_service_principal() {
    let gw = start(cfg_emb(), None).await;
    let (svc, tok) = rag_with(&gw, json!({"embeddings": true}), &["llm:embeddings"]).await;
    kubeclaw_coordinator::quota::ensure_principal_bucket(
        &gw.pool,
        svc,
        kubeclaw_coordinator::quota::QuotaKind::EmbeddingCall,
        3.0,
        0.0,
    )
    .await
    .unwrap();
    for _ in 0..3 {
        assert_eq!(post_emb_tok(&gw, &tok, &emb_body()).await.0, PASSED);
    }
    let (s, v, h) = post_emb(&gw, &[("x-api-key", &tok)], &emb_body()).await;
    assert_eq!((s, code_of(&v).as_str()), (429, "quota_exceeded"), "{v}");
    assert!(h.get("retry-after").is_some());
}

/// Mutation 4 (cap disabled) must make this fail; the permit is released after the 502.
#[tokio::test]
async fn embeddings_response_over_the_cap_is_a_502_upstream_response_too_large() {
    assert_response_over_cap_is_502(&EMB_OP).await;
}

/// The buffered cap stops READING at the cap: the upstream announces a huge body, sends
/// cap+1 bytes and then stalls with the socket open. A gateway that read to the end would hang
/// until its 300 s client timeout; the 502 must arrive at once. The refusal also writes the
/// completion line (status 502, the upstream's request id, no usage).
#[tokio::test(flavor = "current_thread")]
async fn embeddings_oversize_response_stops_reading_at_the_cap_and_logs_completion() {
    assert_oversize_response_stops_reading_at_the_cap(&EMB_OP).await;
}

/// Mutation 8 (answer after authentication) must make this fail.
#[tokio::test]
async fn embeddings_unconfigured_is_a_404_operation_not_configured_before_authentication() {
    assert_unconfigured_is_404(&EMB_OP).await;
}

/// Mutation 9 (swap the Messages shape) must make this and the existing Anthropic-shape test fail.
#[tokio::test]
async fn embeddings_errors_are_openai_shaped_and_messages_errors_stay_anthropic_shaped() {
    let gw = start(cfg_emb(), None).await;
    let (_svc, tok) = rag_with(&gw, json!({"embeddings": true}), &["llm:embeddings"]).await;
    let cases = vec![
        ("/v1/embeddings", vec![], emb_body(), "no_token"),
        (
            "/v1/embeddings",
            vec![("x-api-key", "garbage")],
            emb_body(),
            "invalid_token",
        ),
        (
            "/v1/embeddings",
            vec![("x-api-key", tok.as_str())],
            json!({"model": EMB_MODEL}),
            "invalid_request_error",
        ),
        (
            "/v1/embeddings",
            vec![("x-api-key", tok.as_str())],
            json!({"model": "nope", "input": "x"}),
            "model_not_allowed",
        ),
    ];
    for (path, headers, b, code) in &cases {
        let (_, v, _) = post_to(&gw, path, headers, b).await;
        assert!(
            v.get("type").is_none(),
            "{code}: no Anthropic envelope: {v}"
        );
        assert_eq!(code_of(&v), *code, "{v}");
        assert!(v["error"]["type"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{code}: ")));
    }
    for (headers, b, prefix) in [
        (vec![], body(), "no_token"),
        (vec![("x-api-key", "garbage")], body(), "invalid_token"),
        (
            vec![("x-api-key", tok.as_str())],
            json!({"model": MODEL}),
            "invalid_request_error",
        ),
    ] {
        let (_, v, _) = post(&gw, &headers, &b).await;
        assert_eq!(v["type"], "error", "{prefix}: {v}");
        assert!(
            v["error"].get("code").is_none(),
            "{prefix}: Anthropic errors carry no code member: {v}"
        );
        assert!(msg(&v).starts_with(prefix), "{v}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn embeddings_completion_log_has_usage_when_present_and_omits_it_when_absent() {
    assert_completion_log_usage(
        &EMB_OP,
        "alpha",
        &["prompt_tokens=5", "total_tokens=5"],
        &["prompt_tokens", "total_tokens"],
    )
    .await;
}

#[tokio::test]
async fn embeddings_upstream_non_2xx_passes_through_unchanged_and_is_never_retried() {
    assert_non_2xx_passes_through(&EMB_OP).await;
}

/// The pre-auth refusals (429 concurrency cap, 408 body timeout, 413 body cap) on the
/// embeddings route render in the OpenAI shape; unknown routes and wrong methods stay
/// Anthropic-shaped (the router fallbacks are not operation-specific).
#[tokio::test]
async fn embeddings_pre_auth_refusals_are_openai_shaped_and_unknown_routes_stay_anthropic() {
    assert_pre_auth_refusals_are_openai_shaped(&EMB_OP).await;
}

// Shared assertion helpers (embeddings and chat run IDENTICAL assertions)

/// `x-api-key` / `x-kubeclaw-delegation` / `Authorization`: the existing two-header rule on `op`'s route.
async fn assert_two_header_rule(op: &OpenAiOp) {
    let gw = start((op.cfg)(), None).await;
    let (svc, a) = op_world(&gw, op).await;
    let mut other = service_claims(svc, "capability:rag", 0);
    other.depth = 2;
    let d = mint(&gw, &other); // valid, different bytes
    let (a, d) = (a.as_str(), d.as_str());
    let cases = vec![
        (vec![], 401, "no_token"),
        (vec![("x-api-key", a)], 200, ""),
        (vec![("x-kubeclaw-delegation", a)], 200, ""),
        (
            vec![("x-api-key", a), ("x-kubeclaw-delegation", a)],
            200,
            "",
        ),
        (
            vec![("x-api-key", a), ("x-kubeclaw-delegation", d)],
            400,
            "conflicting_credentials",
        ),
        (vec![("authorization", "Bearer x")], 401, "no_token"),
        (
            vec![("x-api-key", a), ("authorization", "Bearer other")],
            200,
            "",
        ),
        (
            vec![
                ("x-kubeclaw-delegation", a),
                ("authorization", "Bearer other"),
            ],
            200,
            "",
        ),
    ];
    let mut accepted = 0;
    for (headers, want, code) in &cases {
        let (s, v, _) = post_op(&gw, op, headers, &(op.body)()).await;
        assert_eq!(s, *want, "{headers:?}: {v}");
        if *want == 200 {
            accepted += 1;
        } else {
            assert_eq!(code_of(&v), *code, "{headers:?}: {v}");
        }
    }
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        accepted,
        "exactly the accepted rows reached the upstream"
    );
    let (s, v, _) = post_op(&gw, op, &[("x-api-key", "garbage")], &(op.body)()).await;
    assert_eq!((s, code_of(&v).as_str()), (401, "invalid_token"));
}

async fn assert_non_2xx_passes_through(op: &OpenAiOp) {
    let gw = start((op.cfg)(), None).await;
    let (_svc, tok) = op_world(&gw, op).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path(op.upstream_path))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .insert_header("x-request-id", "req-abc")
                .insert_header("set-cookie", "leak=1")
                .set_body_raw(
                    "{\"error\":{\"message\":\"slow down\"}}",
                    "application/json",
                ),
        )
        .mount(&gw.upstream)
        .await;
    let (s, v, h) = post_op(&gw, op, &[("x-api-key", &tok)], &(op.body)()).await;
    assert_eq!(s, 429);
    assert_eq!(
        v["error"]["message"], "slow down",
        "the upstream body is returned as-is"
    );
    assert_eq!(h.get("retry-after").unwrap(), "7");
    assert_eq!(h.get("x-request-id").unwrap(), "req-abc");
    assert!(
        h.get("set-cookie").is_none(),
        "only content-type, retry-after, x-request-id pass"
    );
    assert_eq!(
        gw.upstream.received_requests().await.unwrap().len(),
        1,
        "exactly one attempt"
    );
}

/// Mutation 8 of G4 (answer after authentication) must make this fail.
async fn assert_unconfigured_is_404(op: &OpenAiOp) {
    let gw = start(cfg(), None).await; // nothing configured
    let audits_before: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    let (s, v, _) = post_op(&gw, op, &[], &(op.body)()).await; // no credentials at all
    assert_eq!(s, 404, "{v}");
    assert_eq!(code_of(&v), "operation_not_configured");
    assert_eq!(v["error"]["type"], "not_found_error");
    assert!(
        v.get("type").is_none(),
        "OpenAI shape, not the Anthropic envelope"
    );
    // also with a (valid) token: still 404, nothing audited, upstream untouched
    let (_svc, tok) = op_world(&gw, op).await;
    assert_eq!(post_op_tok(&gw, op, &tok).await.0, 404);
    let audits_after: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        audits_after, audits_before,
        "an unconfigured operation audits nothing"
    );
    assert_eq!(gw.upstream.received_requests().await.unwrap().len(), 0);
    // positive control: the same credential-less request on a configured route is a 401, so the
    // 404 above is the unconfigured-operation answer, not a generic one
    assert_eq!(post(&gw, &[], &body()).await.0, 401);
}

/// The cap is `4096` bytes; the permit is released after the 502 (`Some(1)` permit).
async fn assert_response_over_cap_is_502(op: &OpenAiOp) {
    let gw = start((op.cfg_cap)(4096), Some(1)).await;
    let (_svc, tok) = op_world(&gw, op).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path(op.upstream_path))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![b'x'; 4096], "application/json"))
        .up_to_n_times(1)
        .mount(&gw.upstream)
        .await;
    assert_eq!(
        post_op_tok(&gw, op, &tok).await.0,
        200,
        "positive control: exactly at the cap"
    );
    Mock::given(matchers::method("POST"))
        .and(matchers::path(op.upstream_path))
        .respond_with(ResponseTemplate::new(200).set_body_raw(vec![b'x'; 4097], "application/json"))
        .up_to_n_times(1)
        .mount(&gw.upstream)
        .await;
    let (s, v) = post_op_tok(&gw, op, &tok).await;
    assert_eq!(s, 502, "{v}");
    assert_eq!(code_of(&v), "upstream_response_too_large");
    assert_eq!(v["error"]["type"], "server_error");
    // the single in-flight permit was released: the next request is served (default mock)
    assert_eq!(post_op_tok(&gw, op, &tok).await.0, 200);
}

/// The buffered cap stops READING at the cap: the upstream announces a huge body, sends cap+1 bytes and
/// then stalls with the socket open. The 502 must arrive at once and write the completion line.
async fn assert_oversize_response_stops_reading_at_the_cap(op: &OpenAiOp) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (buf, _guard) = capture();
    let stalled = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", stalled.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (mut c, _) = stalled.accept().await.unwrap();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut b = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = c.read(&mut b).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    head.extend_from_slice(&b[..n]);
                }
                let _ = c
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\nx-request-id: req-oversize\r\ncontent-length: 100000000\r\n\r\n")
                    .await;
                let _ = c.write_all(&[b'x'; 4097]).await;
                tokio::time::sleep(Duration::from_secs(120)).await; // never sends the rest
            });
        }
    });
    let gw = start_full((op.cfg_cap)(4096), None, None, Some(url)).await;
    let (_svc, tok) = op_world(&gw, op).await;
    let (s, v) = tokio::time::timeout(Duration::from_secs(10), post_op_tok(&gw, op, &tok))
        .await
        .expect("the 502 must not wait for the rest of the upstream body");
    assert_eq!(s, 502, "{v}");
    assert_eq!(code_of(&v), "upstream_response_too_large");
    let log = captured(&buf);
    let line = log
        .lines()
        .find(|l| l.contains(op.log_target))
        .unwrap_or_else(|| panic!("the oversize refusal must write a completion line: {log}"));
    assert!(
        line.contains("status=502") && line.contains("request_id=req-oversize"),
        "{line}"
    );
    assert!(
        !line.contains("prompt_tokens")
            && !line.contains("total_tokens")
            && !line.contains("completion_tokens"),
        "no usage: {line}"
    );
}

/// The pre-auth refusals (429 concurrency cap, 408 body timeout, 413 body cap) render in the OpenAI
/// shape on `op`'s route; unknown routes and wrong methods stay Anthropic-shaped.
async fn assert_pre_auth_refusals_are_openai_shaped(op: &OpenAiOp) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let gw = start_with((op.cfg)(), Some(1), Some(Duration::from_millis(800))).await;
    let openai = |v: &Value, ty: &str, code: &str| {
        assert!(
            v.get("type").is_none(),
            "{code}: no Anthropic envelope: {v}"
        );
        assert_eq!(
            (v["error"]["type"].as_str(), v["error"]["code"].as_str()),
            (Some(ty), Some(code)),
            "{v}"
        );
    };
    // 408 + 429: a stalled body pins the only permit.
    let mut sock = tokio::net::TcpStream::connect(gw.addr).await.unwrap();
    sock.write_all(
        format!(
            "POST {} HTTP/1.1\r\nhost: x\r\ncontent-length: 100\r\n\r\n{{\"mo",
            op.path
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(250)).await;
    let (s, v, _) = post_op(&gw, op, &[], &(op.body)()).await;
    assert_eq!(s, 429, "{v}");
    openai(&v, "rate_limit_error", "concurrency_cap");
    let mut out = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        let mut buf = [0u8; 4096];
        loop {
            let n = sock.read(&mut buf).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if String::from_utf8_lossy(&out).contains("request_timeout") {
                break;
            }
        }
    })
    .await;
    let raw = String::from_utf8_lossy(&out).to_string();
    assert!(read.is_ok() && raw.starts_with("HTTP/1.1 408"), "{raw}");
    openai(&json_in(&raw), "invalid_request_error", "request_timeout");
    // 413: over-cap Content-Length declared, no body sent, no token.
    let raw = declared_over_cap_413(&gw, op.path).await;
    openai(&json_in(&raw), "invalid_request_error", "request_too_large");
    // Unknown routes and wrong methods stay Anthropic-shaped, even next to the new route.
    let client = reqwest::Client::new();
    for resp in [
        client
            .post(format!("http://{}{}z", gw.addr, op.path))
            .send()
            .await
            .unwrap(),
        client
            .get(format!("http://{}{}", gw.addr, op.path))
            .send()
            .await
            .unwrap(),
    ] {
        let status = resp.status().as_u16();
        let v: Value = resp.json().await.unwrap();
        assert!(matches!(status, 404 | 405), "{status}");
        assert_eq!(
            (v["type"].as_str(), v["error"]["type"].as_str()),
            (Some("error"), Some("not_found_error")),
            "{v}"
        );
        assert!(v["error"].get("code").is_none(), "{v}");
    }
}

/// `present`: the `field=value` strings the FIRST (default-mock) request's line must carry;
/// `absent_when_empty`: the field NAMES that must be missing after an upstream answering `{"object":"list"}`;
/// `secret`: request text that must never reach the log.
async fn assert_completion_log_usage(
    op: &OpenAiOp,
    secret: &str,
    present: &[&str],
    absent_when_empty: &[&str],
) {
    let (buf, _guard) = capture();
    let gw = start((op.cfg)(), None).await;
    let (svc, tok) = op_world(&gw, op).await;
    assert_eq!(post_op_tok(&gw, op, &tok).await.0, 200); // the default mock carries usage
    let log = captured(&buf);
    let line = log
        .lines()
        .find(|l| l.contains(op.log_target))
        .unwrap_or_else(|| panic!("a {} line", op.log_target));
    let model = (op.body)()["model"].as_str().unwrap().to_string();
    for want in [
        format!("sub={svc}"),
        "via=capability:rag".into(),
        "mode=service".into(),
        format!("model={model}"),
        "status=200".into(),
    ]
    .into_iter()
    .chain(present.iter().map(|p| p.to_string()))
    {
        assert!(line.contains(&want), "missing {want}: {line}");
    }
    assert!(
        !line.contains(&tok) && !line.contains(secret) && !line.contains('['),
        "no token, input text or vector (a vector would carry '[') in the log: {line}"
    );
    Mock::given(matchers::method("POST"))
        .and(matchers::path(op.upstream_path))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("{\"object\":\"list\"}", "application/json"),
        )
        .mount(&gw.upstream)
        .await;
    buf.lock().unwrap().clear();
    assert_eq!(post_op_tok(&gw, op, &tok).await.0, 200);
    let line2 = captured(&buf)
        .lines()
        .find(|l| l.contains(op.log_target))
        .expect("line")
        .to_string();
    for name in absent_when_empty {
        assert!(
            !line2.contains(name),
            "absent usage must be omitted, never 0: {line2}"
        );
    }
}

/// A callee that declares ONLY `uses.<key>` is still a delegation-bearing callee (`Uses::is_empty()` is
/// false), so `/mcp tools/call` mints it a child delegation; control: an empty-`uses` callee gets none.
async fn assert_a_callee_declaring_only_gets_a_child_delegation(
    key: &str,
    callee: &str,
    tool: &str,
) {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(
        &gw,
        &[callee, "plain"],
        &[(callee, uses_of(key)), ("plain", json!({}))],
        &[callee, "plain"],
    )
    .await;
    let (s, v) = call(&gw, &tok, "plain__ping").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        rec.calls().pop().unwrap().delegation,
        None,
        "control: empty uses -> none"
    );
    let (s, v) = call(&gw, &tok, &format!("{callee}__{tool}")).await;
    assert_eq!(s, 200, "{v}");
    let c = rec.calls().pop().unwrap();
    let child = gw
        .ring
        .verify_delegation(
            c.delegation
                .as_deref()
                .expect("operation-only uses -> child delegation"),
        )
        .unwrap();
    assert_eq!(
        (child.via.as_str(), child.depth),
        (format!("capability:{callee}").as_str(), 2)
    );
    assert_eq!(child.sub, svc.to_string());
}

/// One raw-body POST with `x-api-key`, shared by every duplicate-key test (messages, embeddings, chat).
async fn post_raw(gw: &Gw, path: &str, tok: &str, raw: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .header("x-api-key", tok)
        .header("content-type", "application/json")
        .body(raw.to_string())
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json::<Value>().await.unwrap_or(Value::Null),
    )
}

struct StreamDropCase {
    cfg: GatewayConfig,
    upstream_path: &'static str,
    req_path: &'static str,
    uses: Value,
    resource: &'static str,
    /// A valid NON-streaming body: the probe that must see 429 while the single permit is held.
    valid_body: Value,
    stream_body: Value,
    /// Refused AFTER the permit (400 model_not_allowed): proves the permit came back.
    refused_body: Value,
    first_event: &'static str,
    /// Text the first chunk the client reads must contain.
    first_marker: &'static str,
    log_target: &'static str,
    present: &'static [&'static str],
    absent: &'static [&'static str],
}

async fn assert_dropping_a_stream_releases_the_permit_and_still_logs(c: StreamDropCase) {
    use axum::{body::Body, routing::post as axum_post, Router};
    let (buf, _guard) = capture();
    // A slow upstream: one event, then silence.
    let first = c.first_event;
    let slow = Router::new().route(
        c.upstream_path,
        axum_post(move || async move {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(first.as_bytes()));
                tokio::time::sleep(Duration::from_secs(3600)).await;
            };
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(s))
                .unwrap()
        }),
    );
    let ul = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uaddr = ul.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(ul, slow).await.unwrap() });

    let gw = start_full(
        c.cfg.clone(),
        Some(1),
        None,
        Some(format!("http://{uaddr}")),
    )
    .await;
    let addr = gw.addr;
    let (_svc, tok) = rag_with(&gw, c.uses.clone(), &[c.resource]).await;
    let url = format!("http://{addr}{}", c.req_path);
    let client = reqwest::Client::new();
    // Bounded waits: a gateway that BUFFERS the endless stream (mutation 8) must fail this test in
    // seconds, never wait for the 300 s upstream timeout (a killed mutation run would leave the mutant in the tree).
    let mut resp = tokio::time::timeout(
        Duration::from_secs(10),
        client.post(&url).header("x-api-key", &tok).json(&c.stream_body).send(),
    )
    .await
    .expect("response headers must arrive while the upstream stream is still open: the gateway must stream, not buffer")
    .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let got = tokio::time::timeout(Duration::from_secs(10), resp.chunk())
        .await
        .expect("the first event must arrive promptly")
        .unwrap()
        .expect("the first event arrives");
    assert!(
        String::from_utf8_lossy(&got).contains(c.first_marker),
        "{got:?}"
    );
    // While the stream is open the single permit is HELD (positive control).
    let during = client
        .post(&url)
        .header("x-api-key", &tok)
        .json(&c.valid_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        during.status().as_u16(),
        429,
        "permit held for the life of the stream"
    );
    assert!(
        !captured(&buf).contains(c.log_target),
        "positive control: nothing logged while the stream is open"
    );
    // Disconnect.
    drop(resp);
    let mut released = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let r = client
            .post(&url)
            .header("x-api-key", &tok)
            .json(&c.refused_body)
            .send()
            .await
            .unwrap();
        if r.status().as_u16() != 429 {
            released = true; // 400 model_not_allowed = it got past the permit
            break;
        }
    }
    assert!(
        released,
        "the permit must be freed after the client disconnects"
    );
    let log = captured(&buf);
    let line = log
        .lines()
        .find(|l| l.contains(c.log_target))
        .expect("the dropped stream still logs");
    for want in c.present {
        assert!(line.contains(want), "missing {want}: {line}");
    }
    for no in c.absent {
        assert!(
            !line.contains(no),
            "{no} never arrived -> omitted, not 0: {line}"
        );
    }
}

// ---------------------------------------------------------------------------
// G4b: POST /v1/chat/completions
// ---------------------------------------------------------------------------

async fn upstream_count(gw: &Gw) -> usize {
    gw.upstream.received_requests().await.unwrap().len()
}
#[tokio::test]
async fn chat_happy_path_is_byte_identical_and_the_upstream_sees_only_the_coordinators_token() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let upstream_body = "{ \"id\":\"chatcmpl-9\",  \"object\":\"chat.completion\",\n \"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"yo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3} }";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(upstream_body, "application/json")
                .insert_header("x-request-id", "req-chat-1"),
        )
        .mount(&gw.upstream)
        .await;
    let raw_req = "{\"model\":\"test-chat\",   \"max_completion_tokens\": 10,\"messages\":[{\"role\":\"user\",\"content\":\"x\"}],\"tools\":[{\"type\":\"function\"}],\"x_unknown\":{\"k\":1}}";
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .header("x-kubeclaw-delegation", &tok)
        .header("authorization", "Bearer sk-leak")
        .header("openai-organization", "org-secret")
        .header("anthropic-version", "2023-06-01")
        .header("x-custom-leak", "secret-ish")
        .header("content-type", "application/json")
        .body(raw_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers().get("x-request-id").unwrap(), "req-chat-1");
    assert_eq!(
        resp.text().await.unwrap(),
        upstream_body,
        "response returned unchanged"
    );
    let reqs = gw.upstream.received_requests().await.unwrap();
    let up = reqs
        .iter()
        .find(|r| r.url.path() == "/chat/v1/chat/completions" && r.body == raw_req.as_bytes())
        .expect("the upstream received the caller's body byte-for-byte");
    let claims = gw
        .ring
        .verify(
            up.headers
                .get(kubeclaw_proto::TOKEN_HEADER)
                .expect("coordinator token header")
                .to_str()
                .unwrap(),
        )
        .expect("a real broker token");
    assert_eq!(
        (claims.workload.as_str(), claims.creds),
        ("coordinator", vec!["chat".to_string()]),
        "the token names the configured upstream entry"
    );
    assert_eq!(up.headers.get("content-type").unwrap(), "application/json");
    for forbidden in [
        "x-api-key",
        "x-kubeclaw-delegation",
        "authorization",
        "openai-organization",
        "anthropic-version",
        "x-custom-leak",
    ] {
        assert!(
            up.headers.get(forbidden).is_none(),
            "{forbidden} must not be forwarded"
        );
    }
    for (name, value) in up.headers.iter() {
        let v = value.to_str().unwrap_or("");
        assert!(
            !v.contains(&tok) && !v.contains("sk-leak"),
            "header {name} leaks a caller credential"
        );
    }
}

#[tokio::test]
async fn chat_credential_headers_follow_the_two_header_rule() {
    assert_two_header_rule(&CHAT_OP).await;
}

#[tokio::test]
async fn chat_undeclared_is_not_declared_and_audited() {
    let gw = start(cfg_chat(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true, "embeddings": true})).await; // no chat
    for r in ["llm:chat", "llm:messages", "llm:embeddings"] {
        grant(&gw.pool, "user", &svc.to_string(), r).await; // granted but not declared
    }
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_eq!((s, code_of(&v).as_str()), (403, "not_declared"), "{v}");
    assert_eq!(v["error"]["type"], "permission_error");
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:chat", "deny", "capability:rag").await,
        1
    );
    assert_eq!(upstream_count(&gw).await, 0);
    // positive control: declaring it lets the SAME token through (the manifest is re-read live)
    sqlx::query(
        "UPDATE capability_manifest SET uses = '{\"llm\":true,\"chat\":true}' WHERE name = 'rag'",
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
}

/// Mutation 2 (`llm:messages` admits chat) must make this fail.
#[tokio::test]
async fn chat_without_the_grant_is_not_permitted_and_the_three_grants_are_independent() {
    let gw = start(cfg_all(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(
        &gw.pool,
        "rag",
        json!({"llm": true, "embeddings": true, "chat": true}),
    )
    .await;
    for r in ["llm:messages", "llm:embeddings"] {
        grant(&gw.pool, "user", &svc.to_string(), r).await; // NOT llm:chat
    }
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        PASSED,
        "control: messages is granted"
    );
    assert_eq!(
        post_op_tok(&gw, &EMB_OP, &tok).await.0,
        PASSED,
        "control: embeddings is granted"
    );
    let before = upstream_count(&gw).await;
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_eq!((s, code_of(&v).as_str()), (403, "not_permitted"), "{v}");
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:chat", "deny", "capability:rag").await,
        1
    );
    assert_eq!(
        upstream_count(&gw).await,
        before,
        "a refused chat call never reaches the upstream"
    );
    grant(&gw.pool, "user", &svc.to_string(), "llm:chat").await;
    assert_eq!(
        post_op_tok(&gw, &CHAT_OP, &tok).await.0,
        PASSED,
        "positive control"
    );
    assert_eq!(
        audit_count(&gw.pool, svc, "llm:chat", "allow", "capability:rag").await,
        1
    );
    // the reverse: llm:chat alone opens neither messages nor embeddings
    let svc2 = insert_user(&gw.pool, "svc:rag2", "service").await;
    insert_capability(
        &gw.pool,
        "rag2",
        json!({"llm": true, "embeddings": true, "chat": true}),
    )
    .await;
    grant(&gw.pool, "user", &svc2.to_string(), "llm:chat").await;
    let tok2 = mint(&gw, &service_claims(svc2, "capability:rag2", 0));
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok2).await.0, PASSED);
    let (s, v) = post_tok(&gw, &tok2, &body()).await;
    assert_eq!(
        (s, msg(&v).starts_with("not_permitted")),
        (403, true),
        "{v}"
    );
    let (s, v) = post_op_tok(&gw, &EMB_OP, &tok2).await;
    assert_eq!((s, code_of(&v).as_str()), (403, "not_permitted"), "{v}");
}

#[tokio::test]
async fn chat_unverified_channel_is_denied_until_the_ceiling_is_widened() {
    let gw = start(cfg_chat(), None).await;
    let (user, tok) = turn_world(&gw, "none", json!({"chat": true}), &["llm:chat"]).await;
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_eq!(s, 403, "{v}");
    let (reason, via): (String, Option<String>) = sqlx::query_as(
        "SELECT reason, via FROM authz_audit WHERE principal = $1 AND resource = 'llm:chat' AND verdict = 'deny' ORDER BY id DESC LIMIT 1")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert!(
        reason.contains("unverified"),
        "the operator must see WHY: {reason}"
    );
    assert_eq!(via.as_deref(), Some("capability:rag"));
    assert_eq!(upstream_count(&gw).await, 0);
    kubeclaw_test_support::fixtures::widen_unverified_ceiling(&gw.pool, "llm:chat").await;
    assert_eq!(
        post_op_tok(&gw, &CHAT_OP, &tok).await.0,
        PASSED,
        "positive control"
    );
}

/// Mutation 9 (allow-list bypass) must make this fail. The upstream must receive NOTHING for a
/// near-miss model.
#[tokio::test]
async fn chat_model_must_match_exactly() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    for bad in [
        "Test-Chat",
        " test-chat",
        "test-chat ",
        "test-chat\n",
        "TEST-CHAT",
        "",
        "test-chat2",
        "test-embed",
    ] {
        let mut b = chat_body();
        b["model"] = json!(bad);
        let (s, v, _) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &b).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "model_not_allowed"),
            "{bad:?}: {v}"
        );
    }
    assert_eq!(upstream_count(&gw).await, 0, "nothing reached the upstream");
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
    assert_eq!(upstream_count(&gw).await, 1, "positive control");
}

/// R2. Mutation 3 (only `max_tokens` capped) must make this fail. Through the listener: the
/// upstream receives nothing for any refusal.
#[tokio::test]
async fn chat_token_bound_is_required_and_capped_on_both_fields() {
    let gw = start(cfg_chat(), None).await; // cap = 100
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let with = |fields: Value| {
        let mut b = json!({"model": CHAT_MODEL, "messages": [{"role": "user", "content": "x"}]});
        for (k, v) in fields.as_object().unwrap() {
            b[k] = v.clone();
        }
        b
    };
    let refused = [
        with(json!({})),
        with(json!({"max_tokens": 101})),
        with(json!({"max_completion_tokens": 101})),
        with(json!({"max_tokens": 1, "max_completion_tokens": 1_000_000})),
        with(json!({"max_tokens": 1_000_000, "max_completion_tokens": 1})),
        with(json!({"max_tokens": null})),
        with(json!({"max_completion_tokens": "50"})),
        with(json!({"max_tokens": -1})),
    ];
    for b in &refused {
        let (s, v, _) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], b).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "invalid_request_error"),
            "{b}: {v}"
        );
        assert_eq!(v["error"]["type"], "invalid_request_error");
    }
    assert_eq!(upstream_count(&gw).await, 0, "nothing reached the upstream");
    let (_, v, _) = post_op(
        &gw,
        &CHAT_OP,
        &[("x-api-key", &tok)],
        &with(json!({"max_completion_tokens": 101})),
    )
    .await;
    assert!(
        msg(&v).contains("max_tokens")
            && msg(&v).contains("max_completion_tokens")
            && msg(&v).contains("gateway cap"),
        "{v}"
    );
    for ok in [
        with(json!({"max_tokens": 100})),
        with(json!({"max_completion_tokens": 100})),
        with(json!({"max_tokens": 100, "max_completion_tokens": 100})),
        with(json!({"max_completion_tokens": 0})),
    ] {
        assert_eq!(
            post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &ok).await.0,
            PASSED,
            "{ok}"
        );
    }
    assert_eq!(
        upstream_count(&gw).await,
        4,
        "positive controls: exactly the four accepted bodies arrived"
    );
}

/// Mutation 4 (`n > 1` admitted) must make this fail. `stream` and `stream_options` types too:
/// a `"true"` string would let the gateway buffer what the upstream streams.
#[tokio::test]
async fn chat_n_above_one_and_non_boolean_stream_never_reach_the_upstream() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    for (k, bad) in [
        ("n", json!(2)),
        ("n", json!(0)),
        ("n", json!("1")),
        ("n", json!(null)),
        ("stream", json!("true")),
        ("stream", json!(1)),
        ("stream", json!(null)),
        ("stream_options", json!([])),
        ("stream_options", json!("x")),
    ] {
        let mut b = chat_body();
        b[k] = bad.clone();
        let (s, v, _) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &b).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "invalid_request_error"),
            "{k}={bad}: {v}"
        );
    }
    assert_eq!(upstream_count(&gw).await, 0);
    let mut ok = chat_body();
    ok["n"] = json!(1);
    ok["stream"] = json!(false);
    ok["stream_options"] = json!({"include_usage": true});
    assert_eq!(
        post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &ok).await.0,
        PASSED,
        "positive control"
    );
    assert_eq!(upstream_count(&gw).await, 1);
}

/// Mutation 12 (drop the duplicate-key guard) must make this fail: the FIRST value is the
/// accepted one, the LAST (what a `Value` parse keeps) is not; the bytes would go upstream verbatim.
#[tokio::test]
async fn chat_duplicate_keys_never_reach_the_upstream() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    for raw in [
        r#"{"model":"test-chat","max_tokens":1,"messages":[{}],"model":"evil"}"#,
        r#"{"model":"evil","max_tokens":1,"messages":[{}],"model":"test-chat"}"#,
        r#"{"model":"test-chat","max_tokens":1,"max_tokens":99999,"messages":[{}]}"#,
        r#"{"model":"test-chat","max_completion_tokens":1,"max_completion_tokens":99999,"messages":[{}]}"#,
        r#"{"model":"test-chat","max_tokens":1,"messages":[{}],"n":1,"n":8}"#,
    ] {
        let (s, v) = post_raw(&gw, "/v1/chat/completions", &tok, raw).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "invalid_request_error"),
            "{raw}: {v}"
        );
    }
    assert_eq!(upstream_count(&gw).await, 0);
    assert_eq!(
        post_op_tok(&gw, &CHAT_OP, &tok).await.0,
        PASSED,
        "positive control"
    );
}

/// Step 3a runs BEFORE any DB work: a bad body with a token whose `via` has no manifest is 400,
/// not 403 `via_unknown` (positive control: a valid body reaches step 6).
#[tokio::test]
async fn chat_validation_runs_before_the_database_steps() {
    let gw = start(cfg_chat(), None).await;
    let svc = insert_user(&gw.pool, "svc:ghost", "service").await;
    let tok = mint(&gw, &service_claims(svc, "capability:ghost", 0));
    for bad in [
        json!({"model": CHAT_MODEL}),
        json!({"model": CHAT_MODEL, "messages": [], "max_tokens": 1}),
        json!({"model": CHAT_MODEL, "messages": [{}]}),
        json!({"model": CHAT_MODEL, "messages": [{}], "max_tokens": 1, "n": 3}),
    ] {
        let (s, v, _) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &bad).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (400, "invalid_request_error"),
            "{bad}: {v}"
        );
    }
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_eq!((s, code_of(&v).as_str()), (403, "via_unknown"), "{v}");
}

/// Mutation 1 (charge `embedding_call`) must make this fail. The quota is SHARED with messages:
/// chat and messages drain one principal bucket; `embedding_call` is untouched.
#[tokio::test]
async fn chat_is_charged_llm_call_not_embedding_call_and_shares_the_bucket_with_messages() {
    let gw = start(cfg_all(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    insert_channel(&gw.pool, "chan2", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(
        &gw.pool,
        "rag",
        json!({"llm": true, "embeddings": true, "chat": true}),
    )
    .await;
    for res in ["llm:messages", "llm:embeddings", "llm:chat"] {
        grant(&gw.pool, "user", &user.to_string(), res).await;
        for ch in ["chan", "chan2"] {
            grant(&gw.pool, "channel_instance", ch, res).await;
        }
    }
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'llm_call', 3, 3, 0), ($1, 'embedding_call', 5, 5, 0)")
        .bind(user)
        .execute(&gw.pool)
        .await
        .unwrap();
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let tok = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    let bucket = |kind: &'static str| {
        let (pool, user) = (gw.pool.clone(), user);
        async move {
            sqlx::query_scalar::<_, f64>(
                "SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = $2",
            )
            .bind(user)
            .bind(kind)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
    assert_eq!(bucket("llm_call").await, 2.0, "chat is charged llm_call");
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(
        bucket("llm_call").await,
        1.0,
        "messages drains the SAME bucket"
    );
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
    let (s, v, h) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &chat_body()).await;
    assert_eq!((s, code_of(&v).as_str()), (429, "quota_exceeded"), "{v}");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert!(
        h.get("retry-after").is_some(),
        "quota refusals carry retry-after"
    );
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        429,
        "the exhausted bucket refuses messages too"
    );
    assert_eq!(
        bucket("embedding_call").await,
        5.0,
        "chat never touches embedding_call"
    );
    assert_eq!(
        post_op_tok(&gw, &EMB_OP, &tok).await.0,
        PASSED,
        "positive control: embedding_call is live"
    );
    assert_eq!(bucket("embedding_call").await, 4.0);
    let denies: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny'",
    )
    .bind(user)
    .fetch_one(&gw.pool)
    .await
    .unwrap();
    assert_eq!(denies, 0, "a quota refusal is not audited");
    let gwr = &gw;
    assert_channel_bucket_is_independent(&gw, "llm_call", "llm:chat", |t: String| async move {
        post_op_tok(gwr, &CHAT_OP, &t).await.0
    })
    .await;
}

#[tokio::test]
async fn chat_in_service_mode_is_charged_to_the_service_principal() {
    let gw = start(cfg_chat(), None).await;
    let (svc, tok) = op_world(&gw, &CHAT_OP).await;
    kubeclaw_coordinator::quota::ensure_principal_bucket(
        &gw.pool,
        svc,
        kubeclaw_coordinator::quota::QuotaKind::LlmCall,
        3.0,
        0.0,
    )
    .await
    .unwrap();
    for _ in 0..3 {
        assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
    }
    let (s, v, h) = post_op(&gw, &CHAT_OP, &[("x-api-key", &tok)], &chat_body()).await;
    assert_eq!((s, code_of(&v).as_str()), (429, "quota_exceeded"), "{v}");
    assert!(h.get("retry-after").is_some());
}

#[tokio::test]
async fn chat_shares_the_per_turn_nested_budget_with_llm_and_embeddings() {
    let gw = start(
        GatewayConfig {
            max_nested_calls_per_turn: 2,
            max_nested_calls_per_task: 256,
            ..cfg_all()
        },
        None,
    )
    .await;
    let (_user, tok) = turn_world(
        &gw,
        "oidc_jwt",
        json!({"llm": true, "embeddings": true, "chat": true}),
        &["llm:messages", "llm:embeddings", "llm:chat"],
    )
    .await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED);
    for op in [&CHAT_OP, &EMB_OP] {
        let (s, v) = post_op_tok(&gw, op, &tok).await;
        assert_eq!(
            (s, code_of(&v).as_str()),
            (429, "nested_budget_exceeded"),
            "{}: {v}",
            op.name
        );
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(
        (s, msg(&v).starts_with("nested_budget_exceeded")),
        (429, true),
        "{v}"
    );
}

/// Wait (bounded) for a log line of `target` to appear in the thread-local capture: the stream's
/// completion line is written when its guard drops, which can trail the client's last byte.
async fn wait_for_line(buf: &Arc<std::sync::Mutex<Vec<u8>>>, target: &str) -> String {
    for _ in 0..100 {
        if let Some(l) = captured(buf).lines().find(|l| l.contains(target)) {
            return l.to_string();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no {target} line was logged: {}", captured(buf));
}

#[tokio::test(flavor = "current_thread")]
async fn chat_streaming_passes_through_in_order_with_its_content_type_and_logs_usage_from_the_usage_chunk(
) {
    let (buf, _guard) = capture();
    let gw = start(cfg_chat(), None).await;
    let (svc, tok) = op_world(&gw, &CHAT_OP).await;
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_SSE, "text/event-stream"))
        .mount(&gw.upstream)
        .await;
    let raw_req = r#"{"model":"test-chat","max_completion_tokens":10,"messages":[{"role":"user","content":"x"}],"stream":true,"stream_options":{"include_usage":true}}"#;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .header("content-type", "application/json")
        .body(raw_req)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    assert_eq!(
        resp.text().await.unwrap(),
        CHAT_SSE,
        "events arrive complete and in order, [DONE] last"
    );
    let up = gw.upstream.received_requests().await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&up.last().unwrap().body).unwrap(),
        serde_json::from_str::<serde_json::Value>(raw_req).unwrap(),
        "the caller asked for usage: the body is unchanged in content"
    );
    let line = wait_for_line(&buf, "gateway.chat").await;
    for want in [
        format!("sub={svc}"),
        "via=capability:rag".into(),
        "mode=service".into(),
        format!("model={CHAT_MODEL}"),
        "status=200".into(),
        "prompt_tokens=7".into(),
        "completion_tokens=3".into(),
        "total_tokens=10".into(),
    ] {
        assert!(line.contains(&want), "missing {want}: {line}");
    }
    assert!(
        !line.contains(&tok) && !line.contains("\"a\""),
        "no token or completion text: {line}"
    );
}

/// Mutation 5 (`[DONE]` invents zero usage) must make this fail; the control proves the capture
/// and the scanner are live (the same stream WITH a usage chunk logs it).
#[tokio::test(flavor = "current_thread")]
async fn chat_stream_without_a_usage_chunk_logs_no_usage_and_done_never_invents_any() {
    let (buf, _guard) = capture();
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let b = chat_stream_asking_usage();
    for (sse, expect_usage) in [(CHAT_SSE_NO_USAGE, false), (CHAT_SSE, true)] {
        buf.lock().unwrap().clear();
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream"))
            .up_to_n_times(1)
            .mount(&gw.upstream)
            .await;
        let resp = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", gw.addr))
            .header("x-api-key", &tok)
            .json(&b)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.text().await.unwrap(), sse);
        let line = wait_for_line(&buf, "gateway.chat").await;
        assert_eq!(line.contains("total_tokens"), expect_usage, "{line}");
        if !expect_usage {
            assert!(
                !line.contains("prompt_tokens") && !line.contains("completion_tokens"),
                "absent usage is omitted, never 0: {line}"
            );
        }
    }
}

/// Mutation 8 (`wants_stream` false) must make this fail: the gateway would buffer an endless stream.
#[tokio::test]
async fn dropping_a_streaming_chat_response_releases_the_permit_and_still_logs() {
    assert_dropping_a_stream_releases_the_permit_and_still_logs(StreamDropCase {
        cfg: cfg_chat(),
        upstream_path: "/chat/v1/chat/completions",
        req_path: "/v1/chat/completions",
        uses: json!({"chat": true}),
        resource: "llm:chat",
        valid_body: chat_body(),
        stream_body: chat_stream_asking_usage(),
        refused_body: json!({"model": "evil", "max_tokens": 1, "messages": [{}]}),
        first_event: "data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3,\"total_tokens\":10}}\n\n",
        first_marker: "prompt_tokens",
        log_target: "gateway.chat",
        present: &["prompt_tokens=7", "completion_tokens=3", "total_tokens=10"],
        absent: &[],
    })
    .await;
}

/// Mutation 11 (cap disabled) must make this fail (it also fails the embeddings equivalent).
#[tokio::test]
async fn chat_response_over_the_cap_is_a_502_upstream_response_too_large() {
    assert_response_over_cap_is_502(&CHAT_OP).await;
}

/// The buffered cap stops READING at the cap for a non-streamed chat response, and logs the completion.
#[tokio::test(flavor = "current_thread")]
async fn chat_oversize_response_stops_reading_at_the_cap_and_logs_completion() {
    assert_oversize_response_stops_reading_at_the_cap(&CHAT_OP).await;
}

#[tokio::test]
async fn chat_unconfigured_is_a_404_operation_not_configured_before_authentication() {
    assert_unconfigured_is_404(&CHAT_OP).await;
}

/// Chat errors are OpenAI-shaped; a refused chat call with `Authorization` alone is `no_token`.
#[tokio::test]
async fn chat_errors_are_openai_shaped() {
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let bad_n = {
        let mut b = chat_body();
        b["n"] = json!(2);
        b
    };
    type Case<'a> = (Vec<(&'a str, &'a str)>, Value, &'a str);
    let cases: Vec<Case> = vec![
        (vec![], chat_body(), "no_token"),
        (vec![("authorization", "Bearer x")], chat_body(), "no_token"),
        (vec![("x-api-key", "garbage")], chat_body(), "invalid_token"),
        (
            vec![("x-api-key", tok.as_str())],
            json!({"model": CHAT_MODEL}),
            "invalid_request_error",
        ),
        (
            vec![("x-api-key", tok.as_str())],
            bad_n,
            "invalid_request_error",
        ),
        (
            vec![("x-api-key", tok.as_str())],
            json!({"model": "nope", "messages": [{}], "max_tokens": 1}),
            "model_not_allowed",
        ),
    ];
    for (headers, b, code) in &cases {
        let (_, v, _) = post_op(&gw, &CHAT_OP, headers, b).await;
        assert!(
            v.get("type").is_none(),
            "{code}: no Anthropic envelope: {v}"
        );
        assert_eq!(code_of(&v), *code, "{v}");
        assert!(v["error"]["type"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(msg(&v).starts_with(&format!("{code}: ")), "{v}");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn chat_completion_log_has_usage_when_present_and_omits_it_when_absent() {
    assert_completion_log_usage(
        &CHAT_OP,
        CHAT_SECRET,
        &["prompt_tokens=7", "completion_tokens=3", "total_tokens=10"],
        &["prompt_tokens", "completion_tokens", "total_tokens"],
    )
    .await;
}

#[tokio::test]
async fn chat_upstream_non_2xx_passes_through_unchanged_and_is_never_retried() {
    assert_non_2xx_passes_through(&CHAT_OP).await;
}

#[tokio::test]
async fn chat_pre_auth_refusals_are_openai_shaped() {
    assert_pre_auth_refusals_are_openai_shaped(&CHAT_OP).await;
}

#[tokio::test]
async fn a_callee_declaring_only_chat_gets_a_child_delegation_through_mcp() {
    assert_a_callee_declaring_only_gets_a_child_delegation("chat", "chatc", "chat").await;
}

/// The UPSTREAM's bytes are untrusted too: junk, non-JSON, non-object (an array, even of objects) and
/// ill-typed events still stream to the caller unchanged, and NO usage is logged for them. Positive
/// control: the same junk followed by a real usage chunk logs it (so the scanner and capture are live).
#[tokio::test(flavor = "current_thread")]
async fn chat_junk_upstream_events_still_stream_to_the_client_and_log_no_usage() {
    const JUNK: &str = "data: not json at all\n\n\
: ping\n\n\
data: [1,2,3]\n\n\
data: [{\"total_tokens\":4}]\n\n\
data: {\"usage\":{\"prompt_tokens\":\"x\",\"completion_tokens\":-1,\"total_tokens\":1.5}}\n\n\
data: \"usage\"\n\n\
data: {\"usage\":\n\n\
data: [DONE]\n\n";
    let with_usage = format!(
        "{}data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":2,\"completion_tokens\":1,\"total_tokens\":3}}}}\n\n",
        JUNK.trim_end_matches("data: [DONE]\n\n")
    );
    let (buf, _guard) = capture();
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let b = chat_stream_asking_usage();
    for (sse, expect_usage) in [(JUNK.to_string(), false), (with_usage, true)] {
        buf.lock().unwrap().clear();
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/chat/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(sse.clone(), "text/event-stream"))
            .up_to_n_times(1)
            .mount(&gw.upstream)
            .await;
        let resp = reqwest::Client::new()
            .post(format!("http://{}/v1/chat/completions", gw.addr))
            .header("x-api-key", &tok)
            .json(&b)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.text().await.unwrap(),
            sse,
            "the caller gets every byte, junk included"
        );
        let line = wait_for_line(&buf, "gateway.chat").await;
        assert_eq!(line.contains("total_tokens"), expect_usage, "{line}");
        if !expect_usage {
            assert!(
                !line.contains("prompt_tokens") && !line.contains("completion_tokens"),
                "junk yields no usage, never a partial or zero one: {line}"
            );
        } else {
            assert!(
                line.contains("prompt_tokens=2")
                    && line.contains("completion_tokens=1")
                    && line.contains("total_tokens=3"),
                "{line}"
            );
        }
    }
}

/// `stream: true` with a NON-2xx upstream is a buffered, verbatim pass-through (status, body, retry-after,
/// request id), never scanned or reshaped, never retried; positive control: the same request streams on a 200.
#[tokio::test(flavor = "current_thread")]
async fn chat_stream_true_with_a_non_2xx_upstream_passes_the_error_through_buffered() {
    let (buf, _guard) = capture();
    let gw = start(cfg_chat(), None).await;
    let (_svc, tok) = op_world(&gw, &CHAT_OP).await;
    let b = chat_stream_asking_usage();
    let err = "{\"error\":{\"message\":\"model overloaded\",\"type\":\"server_error\"},\"usage\":{\"total_tokens\":99}}";
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("retry-after", "3")
                .insert_header("x-request-id", "req-503")
                .set_body_raw(err, "application/json"),
        )
        .up_to_n_times(1)
        .mount(&gw.upstream)
        .await;
    let resp = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .json(&b)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 503);
    assert_eq!(resp.headers().get("retry-after").unwrap(), "3");
    assert_eq!(resp.headers().get("x-request-id").unwrap(), "req-503");
    assert!(resp
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    assert_eq!(
        resp.text().await.unwrap(),
        err,
        "the upstream error is returned verbatim"
    );
    assert_eq!(upstream_count(&gw).await, 1, "never retried");
    let line = wait_for_line(&buf, "gateway.chat").await;
    assert!(
        line.contains("status=503") && line.contains("request_id=req-503"),
        "{line}"
    );
    assert!(
        !line.contains("total_tokens"),
        "an error body's usage is never read: {line}"
    );
    // positive control: with a 200 the same request body streams (SSE content type)
    Mock::given(matchers::method("POST"))
        .and(matchers::path("/chat/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CHAT_SSE, "text/event-stream"))
        .mount(&gw.upstream)
        .await;
    let ok = reqwest::Client::new()
        .post(format!("http://{}/v1/chat/completions", gw.addr))
        .header("x-api-key", &tok)
        .json(&b)
        .send()
        .await
        .unwrap();
    assert!(ok
        .headers()
        .get("content-type")
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("text/event-stream"));
    assert_eq!(ok.text().await.unwrap(), CHAT_SSE);
}

/// Case-fold parser differential (G4b final review): a Go-style upstream matches keys
/// case-insensitively with last-wins, so `MODEL` / `MAX_TOKENS` beside the checked key would
/// bypass the allow-list and cap. Refused with the duplicate-key 400 on all three routes and
/// the upstream sees NOTHING. Mutation: make `fold_key` the identity.
#[tokio::test]
async fn case_folded_duplicate_keys_are_refused_on_every_route_and_never_reach_the_upstream() {
    let gw = start(cfg_all(), None).await;
    let (_svc, tok) = rag_with(
        &gw,
        json!({"llm": true, "embeddings": true, "chat": true}),
        &["llm:messages", "llm:embeddings", "llm:chat"],
    )
    .await;
    let kelvin = "\u{212A}";
    let long_s = "\u{17F}";
    let cases: Vec<(&str, String)> = vec![
        (
            "/v1/messages",
            r#"{"model":"test-model","MODEL":"expensive","max_tokens":1,"messages":[]}"#.into(),
        ),
        (
            "/v1/messages",
            r#"{"model":"test-model","max_tokens":1,"MAX_TOKENS":999999,"messages":[]}"#.into(),
        ),
        (
            "/v1/embeddings",
            r#"{"model":"test-embed","MODEL":"evil","input":"x"}"#.into(),
        ),
        (
            "/v1/embeddings",
            format!(r#"{{"model":"test-embed","input":"a","{}":"b"}}"#, "INPUT"),
        ),
        (
            "/v1/chat/completions",
            r#"{"model":"test-chat","MODEL":"evil","max_tokens":1,"messages":[{}]}"#.into(),
        ),
        (
            "/v1/chat/completions",
            format!(
                r#"{{"model":"test-chat","max_tokens":1,"MAX_TOKEN{long_s}":99999,"messages":[{{}}]}}"#
            ),
        ),
        (
            "/v1/chat/completions",
            format!(
                r#"{{"model":"test-chat","max_tokens":1,"messages":[{{}}],"{long_s}tream":true,"stream":false}}"#
            ),
        ),
        (
            "/v1/chat/completions",
            format!(
                r#"{{"model":"test-chat","max_tokens":1,"messages":[{{}}],"n":1,"N":8,"mo{kelvin}":1,"mok":2}}"#
            ),
        ),
    ];
    for (path, raw) in &cases {
        let (s, v) = post_raw(&gw, path, &tok, raw).await;
        assert_eq!(
            (s, msg(&v).as_str()),
            (
                400,
                "invalid_request_error: duplicate keys in the request body"
            ),
            "{path} {raw}: {v}"
        );
    }
    assert_eq!(
        upstream_count(&gw).await,
        0,
        "refused before any upstream call"
    );
    // positive control: a mixed-case key with no folded twin is accepted and forwarded
    let (s, _) = post_raw(
        &gw,
        "/v1/chat/completions",
        &tok,
        r#"{"model":"test-chat","max_tokens":1,"messages":[{}],"Temperature":0}"#,
    )
    .await;
    assert_eq!(s, PASSED);
    assert_eq!(upstream_count(&gw).await, 1);
}
// ---------- G5b task 3: delegation mode `task` (docs/specs/2026-10-06-v2-background-tasks.md §8) ----------

fn task_claims(sub: Uuid, via: &str, task_id: &str, channel: &str) -> DelegationClaims {
    DelegationClaims { tree: None, cid: None,
        agent_run: None,
        guard_hops: None,
        sub: sub.to_string(),
        via: via.into(),
        mode: DelegationMode::Task,
        turn_id: None,
        channel_instance: Some(channel.into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: Some(0),
        task_id: Some(task_id.into()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

/// Channel `chan`, human `u`, capability `rag` declaring `uses`, `resources` granted to the user AND the
/// channel ceiling; returns the user.
async fn task_user(gw: &Gw, uses: Value, resources: &[&str]) -> Uuid {
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", uses).await;
    // Task admission also needs the capability's service principal to be active.
    insert_user(&gw.pool, "svc:rag", "service").await;
    for res in resources {
        grant(&gw.pool, "user", &user.to_string(), res).await;
        grant(&gw.pool, "channel_instance", "chan", res).await;
    }
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    user
}

/// A running task of `rag` for `user` in (chan, conv); returns its id.
async fn new_task(gw: &Gw, user: Uuid, ext: &str) -> kubeclaw_store::task::TaskId {
    use kubeclaw_store::task::{create_task, CreateOutcome, NewTask};
    let conv = kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    match create_task(
        &gw.pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "capability",
            id: None,
            global_cap: None,
            capability: "rag",
            external_id: ext,
            principal: kubeclaw_store::PrincipalId(user),
            channel_instance: "chan",
            conversation_ref: "conv",
            conversation_id: conv.0,
            origin_turn_id: "turn-0",
            description: "d",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id,
        other => panic!("{other:?}"),
    }
}

fn task_token(gw: &Gw, user: Uuid, id: kubeclaw_store::task::TaskId) -> String {
    mint(gw,
        &task_claims(user, "capability:rag", &id.0.to_string(), "chan"),
    )
}

async fn bucket(pool: &PgPool, principal: Uuid, kind: &str) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = $2")
        .bind(principal)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_task_token_is_admitted_while_the_task_runs_and_charges_the_original_principal() {
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    // (`task_user` already created the service principal `svc:rag`.)
    let svc: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'svc:rag'"#)
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    let id = new_task(&gw, user, "t-1").await;
    for (p, kind) in [(user, "llm_call"), (svc, "llm_call")] {
        sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 5, 5, 0)")
            .bind(p).bind(kind).execute(&gw.pool).await.unwrap();
    }
    sqlx::query("INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second) VALUES ('chan', 'llm_call', 5, 5, 0)")
        .execute(&gw.pool).await.unwrap();
    let tok = task_token(&gw, user, id);
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    // The ORIGINAL principal and the channel paid (mutation 8); the service principal was never charged.
    assert!((bucket(&gw.pool, user, "llm_call").await - 4.0).abs() < 1e-9);
    assert!(
        (bucket(&gw.pool, svc, "llm_call").await - 5.0).abs() < 1e-9,
        "svc bucket untouched"
    );
    let chan: f64 = sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE channel_instance_id = 'chan' AND kind = 'llm_call'")
        .fetch_one(&gw.pool).await.unwrap();
    assert!((chan - 4.0).abs() < 1e-9, "the channel instance paid too");
    // R9: the admitted call is audited under the task resource, via the capability.
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource = $1 AND via = 'capability:rag' AND verdict = 'allow' AND reason LIKE 'task-mode call to llm:messages%'")
        .bind(format!("task:{}", id.0)).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(rows, 1);
}

/// Mutation 3: the live row is the authority. The token's own `exp` is still in the FUTURE in every case.
#[tokio::test]
async fn a_task_token_is_task_ended_the_moment_the_task_ends_whatever_its_exp() {
    use kubeclaw_store::task;
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    for what in [
        "cancel",
        "complete",
        "deadline passed",
        "timed out by the sweeper",
    ] {
        let ext = format!("t-{}", what.replace(' ', "-"));
        let id = new_task(&gw, user, &ext).await;
        let tok = task_token(&gw, user, id);
        assert_eq!(
            post_tok(&gw, &tok, &body()).await.0,
            PASSED,
            "{what}: admitted while running (positive control)"
        );
        match what {
            "cancel" => {
                task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user))
                    .await
                    .unwrap();
            }
            "complete" => {
                task::complete_task(&gw.pool, "capability", "rag", &ext, &json!([]), false, task::ResultFiltered::None)
                    .await
                    .unwrap();
            }
            "deadline passed" => {
                sqlx::query(
                    "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1",
                )
                .bind(id.0)
                .execute(&gw.pool)
                .await
                .unwrap();
            }
            _ => {
                sqlx::query(
                    "UPDATE task SET deadline_at = now() - interval '1 second' WHERE id = $1",
                )
                .bind(id.0)
                .execute(&gw.pool)
                .await
                .unwrap();
                task::timeout_overdue(&gw.pool, 10).await.unwrap();
            }
        }
        let (s, v) = post_tok(&gw, &tok, &body()).await;
        assert_eq!(s, 401, "{what}: {v}");
        assert!(msg(&v).starts_with("task_ended"), "{what}: {v}");
    }
    // The refusals are audited as deny rows carrying the capability.
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason = 'task_ended' AND via = 'capability:rag'")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denied, 1, "D9: the four refusals share one key (code, via, principal, resource), so one row");
}

/// Spec §14.2: the task token is admitted to EVERY gateway operation while the task runs and refused after.
#[tokio::test]
async fn a_task_token_is_admitted_to_embeddings_and_chat_and_dies_with_the_task() {
    let gw = start(cfg_all(), None).await;
    let user = task_user(
        &gw,
        json!({"embeddings": true, "chat": true}),
        &["llm:embeddings", "llm:chat"],
    )
    .await;
    let id = new_task(&gw, user, "t-ops").await;
    let tok = task_token(&gw, user, id);
    assert_eq!(
        post_emb_tok(&gw, &tok, &emb_body()).await.0,
        PASSED,
        "embeddings"
    );
    assert_eq!(post_op_tok(&gw, &CHAT_OP, &tok).await.0, PASSED, "chat");
    kubeclaw_store::task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user))
        .await
        .unwrap();
    for (what, (s, v)) in [
        ("embeddings", post_emb_tok(&gw, &tok, &emb_body()).await),
        ("chat", post_op_tok(&gw, &CHAT_OP, &tok).await),
    ] {
        assert_eq!(
            (s, code_of(&v).as_str()),
            (401, "task_ended"),
            "{what}: {v}"
        );
    }
}

#[tokio::test]
async fn the_channel_ceiling_applies_to_a_task_token() {
    // A resource granted to the user but NOT to the channel instance: refused (ceiling), like a turn.
    let gw = start(cfg(), None).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    insert_user(&gw.pool, "svc:rag", "service").await;
    grant(&gw.pool, "user", &user.to_string(), "llm:messages").await;
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    let id = new_task(&gw, user, "t-1").await;
    let tok = task_token(&gw, user, id);
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_permitted"));
    grant(&gw.pool, "channel_instance", "chan", "llm:messages").await;
    assert_eq!(
        post_tok(&gw, &tok, &body()).await.0,
        PASSED,
        "positive control: with the ceiling grant it passes"
    );
}

#[tokio::test]
async fn the_declared_uses_of_the_capability_apply_to_a_task_token() {
    // The capability's manifest lacks `llm`: not_declared (the live manifest, as for every mode).
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"chat": true}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "t-2").await;
    let (s, v) = post_tok(&gw, &task_token(&gw, user, id), &body()).await;
    assert_eq!(s, 403, "{v}");
    assert!(msg(&v).starts_with("not_declared"));
    sqlx::query(r#"UPDATE capability_manifest SET uses = '{"llm": true}' WHERE name = 'rag'"#)
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post_tok(&gw, &task_token(&gw, user, id), &body()).await.0,
        PASSED,
        "positive control: declared"
    );
}

/// Mutation 22: the per-task budget is consumed. Another task has its own.
#[tokio::test]
async fn the_per_task_budget_boundary_and_concurrent_calls_never_overshoot() {
    let mut c = cfg();
    c.max_nested_calls_per_task = 3;
    let gw = start(c, None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let a = new_task(&gw, user, "a").await;
    let tok = task_token(&gw, user, a);
    for n in 1..=3 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "call {n}");
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
    let b = new_task(&gw, user, "b").await;
    assert_eq!(
        post_tok(&gw, &task_token(&gw, user, b), &body()).await.0,
        PASSED,
        "another task has its own budget"
    );
    // Concurrency: 12 parallel calls against a budget of 3 admit exactly 3.
    let c3 = new_task(&gw, user, "c").await;
    let tok = task_token(&gw, user, c3);
    let addr = gw.addr;
    let handles: Vec<_> = (0..12)
        .map(|_| {
            let tok = tok.clone();
            tokio::spawn(async move {
                reqwest::Client::new()
                    .post(format!("http://{addr}/v1/messages"))
                    .header("x-api-key", tok)
                    .json(&body())
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            })
        })
        .collect();
    let mut passed = 0;
    for h in handles {
        if h.await.unwrap() == PASSED {
            passed += 1;
        }
    }
    assert_eq!(
        passed, 3,
        "the atomic UPDATE never overshoots the per-task budget"
    );
}

#[tokio::test]
async fn a_task_token_is_cross_checked_against_the_row() {
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let other = insert_user(&gw.pool, "other", "human").await;
    grant(&gw.pool, "user", &other.to_string(), "llm:messages").await;
    let id = new_task(&gw, user, "t-1").await;
    let sid = id.0.to_string();
    assert_eq!(
        post_tok(&gw, &task_token(&gw, user, id), &body()).await.0,
        PASSED,
        "positive control"
    );
    for (what, claims) in [
        (
            "a different principal",
            task_claims(other, "capability:rag", &sid, "chan"),
        ),
        (
            "a different channel",
            task_claims(user, "capability:rag", &sid, "elsewhere"),
        ),
        (
            "another capability at depth 1",
            task_claims(user, "capability:other", &sid, "chan"),
        ),
        (
            "a task id that is not a uuid",
            task_claims(user, "capability:rag", "not-a-uuid", "chan"),
        ),
    ] {
        let (s, v) = post_tok(&gw, &mint(&gw, &claims), &body()).await;
        assert_eq!(s, 401, "{what}: {v}");
        assert!(msg(&v).starts_with("invalid_token"), "{what}: {v}");
    }
    // An unknown (well-formed) task id is simply task_ended.
    let (s, v) = post_tok(
        &gw,
        &mint(&gw,
            &task_claims(
                user,
                "capability:rag",
                &uuid::Uuid::new_v4().to_string(),
                "chan",
            ),
        ),
        &body(),
    )
    .await;
    assert_eq!((s, msg(&v).starts_with("task_ended")), (401, true), "{v}");
}

#[tokio::test]
async fn a_nested_mcp_call_under_a_task_delegation_carries_the_task_id_and_ends_with_the_task() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"capabilities": ["echo"]})).await;
    insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "echo", json!({"llm": true})).await; // non-empty uses: gets a child delegation
    for r in ["capability:echo"] {
        grant(&gw.pool, "user", &user.to_string(), r).await;
        grant(&gw.pool, "channel_instance", "chan", r).await;
    }
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv")
        .await
        .unwrap();
    let id = new_task(&gw, user, "t-1").await;
    let tok = task_token(&gw, user, id);
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    let child = rec.calls()[0]
        .delegation
        .clone()
        .expect("echo declares uses, so it gets a child delegation");
    let claims = gw.ring.verify_delegation(&child).unwrap();
    assert_eq!(
        (
            claims.mode,
            claims.task_id.as_deref(),
            claims.depth,
            claims.via.as_str()
        ),
        (
            DelegationMode::Task,
            Some(id.0.to_string().as_str()),
            2,
            "capability:echo"
        )
    );
    assert_eq!(claims.sub, user.to_string());
    // The callee's identity token names the ORIGINAL principal and the task's channel (not a service context).
    let identity = gw
        .ring
        .verifying_only()
        .verify_identity(&rec.calls()[0].identity, "echo")
        .unwrap();
    assert_eq!(
        (
            identity.principal.as_str(),
            identity.channel_instance.as_str()
        ),
        (user.to_string().as_str(), "chan")
    );
    // tools/list under a task token is admitted too (and lists the declared, authorized capability).
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    // When the task ends, the child dies too (the same row is the authority at depth 2).
    kubeclaw_store::task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user))
        .await
        .unwrap();
    let (s, v) = call(&gw, &child, "echo__x").await;
    assert_eq!(s, 401, "{v}");
    assert!(msg(&v).starts_with("task_ended"));
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 401, "tools/list is refused after the task ended: {v}");
    assert!(msg(&v).starts_with("task_ended"));
}

/// Capability `upstream` through `/mcp` (docs/specs/2026-11-09-v2-capability-upstream.md section 5): the callee is listed and called by
/// its broker target with no identity token, no delegation and an empty call context, even though its `uses` would make a Direct
/// callee receive a child delegation.
async fn make_upstream(pool: &PgPool, name: &str) {
    sqlx::query("UPDATE capability_manifest SET endpoint = 'https://mcp.example.com/v1/mcp', upstream = '{\"credential\": \"mcp-static\"}'::jsonb WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn an_upstream_callee_is_listed_and_called_by_its_broker_target_with_nothing_kubeclaw_minted() {
    let broker_url = format!("{}/mcp-static/v1/mcp", kubeclaw_coordinator::capability::DEFAULT_TARGET_BROKER_BASE);
    let rec = Recorder::default().with_tools(&broker_url, &["search"]).with_tools(&ep("direct"), &["search"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(
        &gw,
        &["up", "direct"],
        &[("up", json!({"llm": true})), ("direct", json!({"llm": true}))],
        &["up", "direct"],
    )
    .await;
    make_upstream(&gw.pool, "up").await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["direct__search", "up__search"], "{v}");
    let listed = rec.list_identities.lock().unwrap().clone();
    assert!(listed.contains(&(broker_url.clone(), String::new())), "the upstream callee is listed by its broker URL with no identity: {listed:?}");
    assert!(listed.iter().any(|(e, t)| e == &ep("direct") && !t.is_empty()), "positive control: the Direct callee still gets an identity token");
    let (s, v) = call(&gw, &tok, "up__search").await;
    assert_eq!((s, v["result"]["content"][0]["text"].as_str()), (200, Some("called")), "{v}");
    let (s, v) = call(&gw, &tok, "direct__search").await;
    assert_eq!(s, 200, "{v}");
    let calls = rec.calls();
    let up = calls.iter().find(|c| c.endpoint == broker_url).expect("the upstream call");
    assert_eq!((up.identity.as_str(), up.delegation.as_deref(), &up.call_ctx), ("", None, &kubeclaw_coordinator::CallContext { call_timeout: Some(Duration::from_secs(120)), ..Default::default() }));
    let direct = calls.iter().find(|c| c.endpoint == ep("direct")).expect("the direct call");
    assert!(!direct.identity.is_empty() && direct.delegation.is_some(), "positive control: a Direct callee with uses gets identity and a child delegation");
}

#[tokio::test]
async fn a_disabled_principal_cannot_call_an_upstream_callee_through_the_gateway() {
    let broker_url = format!("{}/mcp-static/v1/mcp", kubeclaw_coordinator::capability::DEFAULT_TARGET_BROKER_BASE);
    let (gw, rec) = start_mcp(cfg(), Recorder::default().with_tools(&broker_url, &["search"])).await;
    let (svc, tok) = mcp_world(&gw, &["up"], &[("up", json!({}))], &["up"]).await;
    make_upstream(&gw.pool, "up").await;
    let (s, v) = call(&gw, &tok, "up__search").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.calls().len(), 1, "positive control: the active principal's call reached the callee");
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(svc).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "up__search").await;
    assert!(s != 200 || v.get("error").is_some() || v["result"]["isError"] == true, "refused: {s} {v}");
    assert_eq!(rec.calls().len(), 1, "no further call reached the callee: {:?}", rec.calls());
}

// ---------- capability tools policy on tools/call (docs/specs/2026-11-09-v2-capability-tools.md section 7) ----------

async fn tool_world(gw: &Gw) -> (Uuid, String) {
    tool_world_named(gw, "mail").await
}

/// `tool_world` with the callee named `cap` (a name unique to one test keeps its metric series its own).
async fn tool_world_named(gw: &Gw, cap: &str) -> (Uuid, String) {
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "summarise", json!({"capabilities": [cap]})).await;
    insert_capability(&gw.pool, cap, json!({})).await;
    grant(&gw.pool, "user", &user.to_string(), &format!("capability:{cap}")).await;
    grant(&gw.pool, "channel_instance", "chan", &format!("capability:{cap}")).await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 5, 5, 0)")
        .bind(user).execute(&gw.pool).await.unwrap();
    (user, mint(gw, &turn_claims(user, "capability:summarise", "t1", "chan")))
}

async fn set_tools(pool: &PgPool, tools: Value) {
    sqlx::query("UPDATE capability_manifest SET tools = $1 WHERE name = 'mail'").bind(tools).execute(pool).await.unwrap();
}

async fn quota_tokens(pool: &PgPool, user: Uuid) -> f64 {
    sqlx::query_scalar("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'").bind(user).fetch_one(pool).await.unwrap()
}

async fn deny_rows(pool: &PgPool, user: Uuid, code: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verb = 'invoke' AND verdict = 'deny' AND resource = 'capability:mail' AND reason = $2 AND via = 'capability:summarise'")
        .bind(user).bind(code).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn a_tool_outside_allow_is_refused_before_quota_and_dial_with_one_deny_row_and_case_matters() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"allow": ["list"]})).await;
    let before = quota_tokens(&gw.pool, user).await;
    for refused in ["mail__send", "mail__List"] {
        let (s, v) = call(&gw, &tok, refused).await;
        assert_eq!(s, 403, "{refused}: {v}");
        assert_eq!(msg(&v), "tool_not_allowed: the capability does not expose this tool");
        assert_eq!(v["error"]["type"], "permission_error");
    }
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "nothing listed either");
    assert_eq!(quota_tokens(&gw.pool, user).await, before, "no quota consumed");
    assert_eq!(deny_rows(&gw.pool, user, "tool_not_allowed").await, 1, "D9: both refusals share one key (same code, via, principal, resource), so one row");
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!(s, 200, "positive control: the allowed tool is called: {v}");
    assert!(quota_tokens(&gw.pool, user).await < before);
}

#[tokio::test]
async fn an_empty_allow_refuses_every_tool() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"allow": []})).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "tool_not_allowed"), "{v}");
    assert_eq!(rec.calls().len(), 0);
}

#[tokio::test]
async fn a_pinned_tool_lists_fresh_every_call_and_an_unpinned_tool_reads_the_cached_listing() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    let pin = kubeclaw_coordinator::capability::tool_policy::tool_digest(&Recorder::tool("send"));
    set_tools(&gw.pool, json!({"pins": {"send": pin}})).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(rec.list_identities.lock().unwrap().len(), 1, "exactly one call-time listing for the pinned tool");
    // N1 step 9: an unpinned tool is resolved against a listing too, taken once and then served from the 10 s cache.
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.calls().len(), 2);
    assert_eq!(rec.list_identities.lock().unwrap().len(), 2, "the unpinned tool's first call lists once");
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 2, "the second call is a cache hit");
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 3, "the pinned tool bypasses the cache");
}

/// C10 D4: a pinned tool re-lists on every call, so a caller whose charge would be refused must not reach the listing dial.
fn pin_of(tool: &str) -> String {
    kubeclaw_coordinator::capability::tool_policy::tool_digest(&Recorder::tool(tool))
}

#[tokio::test]
async fn a_spent_turn_budget_with_a_pinned_tool_is_budget_exceeded_with_no_listing_dial() {
    let mut c = cfg();
    c.max_nested_calls_per_turn = 1;
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(c, rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"pins": {"send": pin_of("send")}})).await;
    // positive control: the one unit is spent by an unpinned call (listed once, from the cache afterwards)
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!(s, 200, "{v}");
    let (listed, dialled) = (rec.list_identities.lock().unwrap().len(), rec.calls().len());
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("nested_budget_exceeded"), "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), listed, "the pinned tool was not re-listed");
    assert_eq!(rec.calls().len(), dialled, "and not dialled");
}

async fn set_nested_member(gw: &Gw, member: Option<i64>) {
    let q = match member {
        Some(_) => "UPDATE capability_manifest SET uses = uses || jsonb_build_object('nested_calls_per_task', $1::int) WHERE name = 'rag'",
        None => "UPDATE capability_manifest SET uses = uses - 'nested_calls_per_task' WHERE name = 'rag'",
    };
    let mut query = sqlx::query(q);
    if let Some(m) = member {
        query = query.bind(m as i32);
    }
    query.execute(&gw.pool).await.unwrap();
}

#[tokio::test]
async fn a_manifest_member_lowers_the_task_cap() {
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"llm": true, "nested_calls_per_task": 2}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "m-1").await;
    let tok = task_token(&gw, user, id);
    for n in 1..=2 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "call {n}");
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
}

#[tokio::test]
async fn a_member_above_the_deployment_value_is_ignored() {
    let mut c = cfg();
    c.max_nested_calls_per_task = 3;
    let gw = start(c, None).await;
    let user = task_user(&gw, json!({"llm": true, "nested_calls_per_task": 1000}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "m-2").await;
    let tok = task_token(&gw, user, id);
    for n in 1..=3 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "call {n}");
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
}

#[tokio::test]
async fn a_missing_manifest_falls_back_to_the_deployment_value() {
    // A manifest without the member (the default) keeps the deployment value; so does a task whose manifest row is gone.
    let mut c = cfg();
    c.max_nested_calls_per_task = 2;
    let gw = start(c, None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "m-3").await;
    let tok = task_token(&gw, user, id);
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 429, "the deployment value of 2 applies");
    // A live task whose capability manifest row is gone reads as no member.
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'rag'").execute(&gw.pool).await.unwrap();
    assert_eq!(kubeclaw_store::task::nested_cap_member(&gw.pool, id).await.unwrap(), None, "manifest gone");
    assert_eq!(
        kubeclaw_store::task::nested_cap_member(&gw.pool, kubeclaw_store::task::TaskId(Uuid::new_v4())).await.unwrap(),
        None,
        "no task row at all"
    );
}

#[tokio::test]
async fn lowering_the_member_refuses_a_running_task_at_once_and_raising_it_frees_it() {
    let gw = start(cfg(), None).await;
    let user = task_user(&gw, json!({"llm": true, "nested_calls_per_task": 5}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "m-4").await;
    let tok = task_token(&gw, user, id);
    for n in 1..=2 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "call {n}");
    }
    set_nested_member(&gw, Some(2)).await;
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
    set_nested_member(&gw, Some(4)).await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "raising frees the task");
    set_nested_member(&gw, None).await;
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "removing the member restores the deployment value");
}

#[tokio::test]
async fn the_precheck_uses_the_same_cap() {
    let (gw, rec) = start_mcp(cfg(), Recorder::default().with_tools(&ep("echo"), &["send"])).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"capabilities": ["echo"], "nested_calls_per_task": 1})).await;
    insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:echo").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:echo").await;
    sqlx::query("UPDATE capability_manifest SET tools = $1 WHERE name = 'echo'")
        .bind(json!({"pins": {"send": pin_of("send")}}))
        .execute(&gw.pool)
        .await
        .unwrap();
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    let spent = new_task(&gw, user, "m-5").await;
    kubeclaw_store::task::consume_task_budget(&gw.pool, spent, 1).await.unwrap();
    let (s, v) = call(&gw, &task_token(&gw, user, spent), "echo__send").await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "no listing dial");
    assert!(rec.calls().is_empty(), "no dial");
}

#[tokio::test]
async fn a_spent_task_budget_with_a_pinned_tool_is_task_budget_exceeded_with_no_listing_dial() {
    let mut c = cfg();
    c.max_nested_calls_per_task = 1;
    let (gw, rec) = start_mcp(c, Recorder::default().with_tools(&ep("echo"), &["send"])).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"capabilities": ["echo"]})).await;
    insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:echo").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:echo").await;
    sqlx::query("UPDATE capability_manifest SET tools = $1 WHERE name = 'echo'")
        .bind(json!({"pins": {"send": pin_of("send")}}))
        .execute(&gw.pool)
        .await
        .unwrap();
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    let spent = new_task(&gw, user, "t-spent").await;
    kubeclaw_store::task::consume_task_budget(&gw.pool, spent, 1).await.unwrap();
    let (s, v) = call(&gw, &task_token(&gw, user, spent), "echo__send").await;
    assert_eq!(s, 429, "{v}");
    assert!(msg(&v).starts_with("task_budget_exceeded"), "{v}");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "no listing dial");
    assert!(rec.calls().is_empty(), "no dial");
    // positive control: a fresh task passes the pre-check and lists
    let fresh = new_task(&gw, user, "t-fresh").await;
    let (s, v) = call(&gw, &task_token(&gw, user, fresh), "echo__send").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_quota_at_its_limit_with_a_pinned_tool_is_quota_exceeded_with_no_listing_dial() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"pins": {"send": pin_of("send")}})).await;
    sqlx::query("UPDATE quota_bucket SET tokens = 0 WHERE principal = $1").bind(user).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 429, "{v}");
    assert_eq!(msg_code(&v), "quota_exceeded", "{v}");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "no listing dial");
    assert!(rec.calls().is_empty(), "no dial");
    assert_eq!(quota_tokens(&gw.pool, user).await, 0.0, "the pre-check consumed nothing");
    // positive control: with a token left the same call lists and dials
    sqlx::query("UPDATE quota_bucket SET tokens = 1 WHERE principal = $1").bind(user).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_pinned_tool_whose_listing_drifted_errored_or_omits_it_is_tool_pin_unverified_and_costs_no_quota() {
    for case in ["drifted", "listing_error", "tool_missing"] {
        let rec = match case {
            "listing_error" => Recorder::default(), // no tools registered for the endpoint: the listing errors
            "tool_missing" => Recorder::default().with_tools(&ep("mail"), &["list"]),
            _ => Recorder::default().with_tools(&ep("mail"), &["send"]),
        };
        let (gw, rec) = start_mcp(cfg(), rec).await;
        let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let (user, tok) = tool_world(&gw).await;
        let pin = if case == "drifted" { "0".repeat(64) } else { kubeclaw_coordinator::capability::tool_policy::tool_digest(&Recorder::tool("send")) };
        set_tools(&gw.pool, json!({"pins": {"send": pin}})).await;
        let before = quota_tokens(&gw.pool, user).await;
        let (s, v) = call(&gw, &tok, "mail__send").await;
        assert_eq!(s, 403, "{case}: {v}");
        assert_eq!(msg_code(&v), "tool_pin_unverified", "{case}: {v}");
        assert_eq!(v["error"]["type"], "permission_error");
        assert_eq!(rec.calls().len(), 0, "{case}: never dialled");
        // N1 step 9 precedes the charge (step 10): verification now happens before any quota is spent.
        assert_eq!(quota_tokens(&gw.pool, user).await, before, "{case}: no quota consumed");
        assert_eq!(deny_rows(&gw.pool, user, "tool_pin_unverified").await, 1, "{case}: audited like every gateway refusal");
    }
}

#[tokio::test]
async fn a_listing_that_hangs_is_tool_pin_unverified_at_four_seconds_never_a_gateway_timeout() {
    let rec = Recorder { hang: true, ..Recorder::default() };
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"pins": {"send": "0".repeat(64)}})).await;
    let started = std::time::Instant::now();
    let (s, v) = call(&gw, &tok, "mail__send").await;
    let took = started.elapsed();
    assert_eq!((s, msg_code(&v).as_str()), (403, "tool_pin_unverified"), "{v}");
    assert!(took >= Duration::from_secs(3) && took < Duration::from_secs(20), "bounded by the 4 s listing deadline: {took:?}");
    assert_eq!(rec.calls().len(), 0);
}

/// A listing that times out is a health failure observation like every other listing failure.
#[tokio::test]
async fn a_listing_that_times_out_is_a_health_failure_observation() {
    let health = kubeclaw_coordinator::capability::health::CapabilityHealth::in_memory(kubeclaw_coordinator::capability::health::system_clock());
    let rec = Recorder { hang: true, ..Recorder::default() };
    let (gw, rec) = start_mcp_health(cfg(), rec, None, None, Some(health.clone())).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("could not verify the tool definition")), "{v}");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(health.snapshot("mail").map(|s| s.consecutive_failures), Some(1), "the timeout was observed");
}

#[tokio::test]
async fn the_gateway_refusal_codes_do_not_disturb_hook_refusals() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    set_tools(&gw.pool, json!({"allow": []})).await;
    let (s, v) = call(&gw, &tok, "mail__kubeclaw/on_turn_pre").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "hook_not_callable"), "a hook name is refused as before, not as not_allowed: {v}");
}

// ---------- N1 order: resolve the listed tool and check its arguments before any quota (docs/specs/2026-12-07-v2-tool-execution-hardening.md) ----------

/// The `isError` result text of a JSON-RPC 200 answer.
fn is_error_text(v: &Value) -> Option<String> {
    (v["result"]["isError"] == json!(true)).then(|| v["result"]["content"][0]["text"].as_str().unwrap_or("").to_string())
}

async fn call_with(gw: &Gw, token: &str, name: &str, args: Value) -> (u16, Value) {
    rpc(gw, token, "tools/call", json!({"name": name, "arguments": args})).await
}

#[tokio::test]
async fn mcp_unknown_tool_on_a_declared_capability_is_an_audited_is_error_without_quota() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__ghost").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("unknown tool")), "{v}");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert_eq!(quota_tokens(&gw.pool, user).await, before, "no quota consumed");
    assert_eq!(deny_rows(&gw.pool, user, "tool_unknown").await, 1, "audited tool_unknown");
    // A name no declared capability matches stays the plain 400.
    let (s, v) = call(&gw, &tok, "nosuch__x").await;
    assert_eq!((s, msg(&v).as_str()), (400, "invalid_request_error: unknown tool name"), "{v}");
    // Positive control: a listed tool is called and charged.
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert!(quota_tokens(&gw.pool, user).await < before);
}

#[tokio::test]
async fn mcp_listing_failure_is_tool_unverified_without_quota() {
    // No tools registered for the endpoint: the listing errors.
    let (gw, rec) = start_mcp(cfg(), Recorder::default()).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("could not verify the tool definition")), "{v}");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert_eq!(quota_tokens(&gw.pool, user).await, before, "no quota consumed");
    assert_eq!(deny_rows(&gw.pool, user, "tool_unverified").await, 1);
}

/// A slow listing is `tool_unverified`, never `tool_unknown`, and spends nothing.
#[tokio::test]
async fn mcp_listing_timeout_is_tool_unverified_not_tool_unknown_and_spends_nothing() {
    let rec = Recorder { hang: true, ..Recorder::default() };
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("could not verify the tool definition")), "{v}");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(quota_tokens(&gw.pool, user).await, before);
    assert_eq!((deny_rows(&gw.pool, user, "tool_unverified").await, deny_rows(&gw.pool, user, "tool_unknown").await), (1, 0));
}

/// N1 step 8: an unreachable capability is refused before the listing and the charge, and never dialled.
#[tokio::test]
async fn mcp_call_to_an_unreachable_capability_is_refused_without_quota_or_dial() {
    use kubeclaw_coordinator::capability::health::{system_clock, CapabilityHealth, Observation};
    let health = CapabilityHealth::in_memory(system_clock());
    let rec = Recorder::default().with_tools(&ep("mail"), &["list"]);
    let (gw, rec) = start_mcp_health(cfg(), rec, None, None, Some(health.clone())).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "control: healthy is called: {v}");
    let after_control = quota_tokens(&gw.pool, user).await;
    assert!(after_control < before);
    let calls_before = rec.calls().len();
    let series = r#"kubeclaw_gateway_tool_calls_total{capability="mail",outcome="capability_unavailable"}"#;
    let m0 = metric_value(series);
    let e = health.epoch("mail");
    for _ in 0..3 {
        health.record("mail", e, Observation::Failure(kubeclaw_coordinator::capability::ErrorClass::Timeout, None));
    }
    assert!(health.is_unreachable("mail"));
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("capability unavailable")), "{v}");
    assert_eq!(rec.calls().len(), calls_before, "nothing dialled, not even a listing");
    assert_eq!(quota_tokens(&gw.pool, user).await, after_control, "no quota consumed");
    assert_eq!(deny_rows(&gw.pool, user, "capability_unavailable").await, 1, "audited capability_unavailable");
    assert_eq!(metric_value(series) - m0, 1.0, "counted as capability_unavailable");
}

#[tokio::test]
async fn mcp_invalid_arguments_are_refused_before_quota() {
    let send = McpTool {
        name: "send".into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "required": ["to"], "properties": {"to": {"type": "string"}}}), title: None, output_schema: None, annotations: None,
    };
    let rec = Recorder::default().with_listed(&ep("mail"), vec![send]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call_with(&gw, &tok, "mail__send", json!({"to": 5})).await;
    let text = is_error_text(&v).unwrap_or_else(|| panic!("an isError result: {v}"));
    assert_eq!(s, 200);
    assert!(text.starts_with("arguments for tool mail__send do not match its input schema: "), "{text}");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert_eq!(quota_tokens(&gw.pool, user).await, before, "no quota consumed");
    assert_eq!(deny_rows(&gw.pool, user, "invalid_arguments").await, 1, "audited invalid_arguments");
    // Positive control: valid arguments are called and charged.
    let (s, v) = call_with(&gw, &tok, "mail__send", json!({"to": "a@b"})).await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(rec.calls().len(), 1);
    assert!(quota_tokens(&gw.pool, user).await < before);
}

/// Liveness is checked by `admit_session` (N1 step 1) before anything is listed or dialled.
#[tokio::test]
async fn ended_turn_call_is_refused_before_any_listing_dial() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, tok) = tool_world(&gw).await;
    // The turn `t1` is never registered live: it has ended.
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (401, "turn_ended"), "{v}");
    assert!(rec.list_identities.lock().unwrap().is_empty(), "nothing listed");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(quota_tokens(&gw.pool, user).await, before);
}

/// The value of the series `series` (`name{labels}`) in the process-wide metrics, 0 when absent.
fn metric_value(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.trim().parse::<f64>().ok()))
        .unwrap_or(0.0)
}

/// N1 step 14: every exit from the check phase on is counted exactly once, refusals included.
#[tokio::test]
async fn mcp_metrics_count_a_quota_refusal_and_a_gated_tool_exactly_once() {
    let rec = Recorder::default().with_tools(&ep("zmetq"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world_named(&gw, "zmetq").await;
    let series = |o: &str| format!(r#"kubeclaw_gateway_tool_calls_total{{capability="zmetq",outcome="{o}"}}"#);
    let (q0, a0, ok0, ce0) = (metric_value(&series("quota_exceeded")), metric_value(&series("approval_required")), metric_value(&series("ok")), metric_value(&series("callee_error")));
    // a gated tool: refused after the charge
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '["send"]'::jsonb WHERE name = 'zmetq'"#).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "zmetq__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "approval_required"), "{v}");
    assert_eq!(metric_value(&series("approval_required")) - a0, 1.0, "the static gate is counted");
    sqlx::query(r#"UPDATE capability_manifest SET approval_tools = '[]'::jsonb WHERE name = 'zmetq'"#).execute(&gw.pool).await.unwrap();
    // an exhausted quota
    sqlx::query("UPDATE quota_bucket SET tokens = 0 WHERE principal = $1").bind(user).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "zmetq__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (429, "quota_exceeded"), "{v}");
    assert_eq!(metric_value(&series("quota_exceeded")) - q0, 1.0, "the quota refusal is counted");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert_eq!((metric_value(&series("ok")) - ok0, metric_value(&series("callee_error")) - ce0), (0.0, 0.0));
    // a dialled call is counted once (not twice)
    sqlx::query("UPDATE quota_bucket SET tokens = 5 WHERE principal = $1").bind(user).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "zmetq__send").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(metric_value(&series("ok")) - ok0, 1.0, "a dialled call is counted exactly once");
}

#[tokio::test]
async fn mcp_metrics_count_method_not_found_and_tool_unknown() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["list"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = tool_world(&gw).await;
    let nf = r#"kubeclaw_gateway_requests_total{route="mcp",outcome="method_not_found"}"#;
    let tu = r#"kubeclaw_gateway_tool_calls_total{capability="mail",outcome="tool_unknown"}"#;
    let (nf0, tu0) = (metric_value(nf), metric_value(tu));
    let (s, v) = rpc(&gw, &tok, "bogus/method", json!({})).await;
    assert_eq!((s, v["error"]["code"].as_i64()), (200, Some(-32601)), "{v}");
    let (s, v) = call(&gw, &tok, "mail__ghost").await;
    assert_eq!((s, is_error_text(&v).as_deref()), (200, Some("unknown tool")), "{v}");
    assert_eq!(metric_value(nf) - nf0, 1.0, "method_not_found is counted, not ok");
    assert_eq!(metric_value(tu) - tu0, 1.0);
}

// ---------- C2 task 4: a nested call is cancelled when its turn or task ends ----------

const CANCELLED_TEXT: &str = "capability call cancelled: the turn ended";

/// Polls until the callee has been dialled `n` times (the blocking fake records a call before it blocks).
async fn until_dialled(rec: &Recorder, n: usize) {
    for _ in 0..500 {
        if rec.calls().len() >= n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the callee was never dialled");
}

async fn cancelled_rows(pool: &PgPool, principal: Uuid) -> i64 {
    reason_rows(pool, principal, "cancelled").await
}

/// The `deny` audit rows of `principal` with `reason`.
async fn reason_rows(pool: &PgPool, principal: Uuid, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND reason = $2 AND verdict = 'deny'")
        .bind(principal)
        .bind(reason)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn mcp_call_is_cancelled_when_the_turn_ends() {
    let health = kubeclaw_coordinator::capability::health::CapabilityHealth::in_memory(kubeclaw_coordinator::capability::health::system_clock());
    let (gw, rec) = start_mcp_health(cfg(), Recorder::blocking(), None, None, Some(health.clone())).await;
    let live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let series = r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="cancelled"}"#;
    let m0 = metric_value(series);
    let driver = async {
        until_dialled(&rec, 1).await;
        assert!(!rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "still in flight");
        drop(live);
    };
    let (_, (s, v)) = tokio::join!(driver, call(&gw, &tok, "rag__lookup"));
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["result"]["isError"].clone(), v["result"]["content"][0]["text"].clone()), (json!(true), json!(CANCELLED_TEXT)), "{v}");
    assert!(rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "the callee call future was dropped (notifications/cancelled)");
    assert_eq!(cancelled_rows(&gw.pool, user).await, 1, "audited `cancelled`");
    assert_eq!(metric_value(series) - m0, 1.0, "counted as cancelled");
    assert!(health.snapshot("rag").is_none_or(|s| s.consecutive_failures == 0), "a cancelled call is no callee failure");
}

/// A client that goes away mid-call is `client_closed`, never `gateway_timeout` (that label is the deadline's).
#[tokio::test]
async fn mcp_call_dropped_by_a_client_disconnect_is_counted_client_closed_not_gateway_timeout() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let closed = r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="client_closed"}"#;
    let timeout = r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="gateway_timeout"}"#;
    let (c0, t0) = (metric_value(closed), metric_value(timeout));
    let abandoned = tokio::time::timeout(Duration::from_millis(500), call(&gw, &tok, "rag__lookup")).await;
    assert!(abandoned.is_err(), "the callee blocks, so the client gave up");
    for _ in 0..200 {
        if metric_value(closed) > c0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(rec.calls().len(), 1, "the call was dialled before the client left");
    assert_eq!(metric_value(closed) - c0, 1.0, "a plain drop is client_closed");
    assert_eq!(metric_value(timeout) - t0, 0.0, "and not gateway_timeout");
}

#[tokio::test]
async fn mcp_call_for_an_already_ended_turn_is_not_dialled() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    drop(live);
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(s, 401, "an ended turn is refused at admission: {v}");
    assert!(rec.calls().is_empty());
}

#[tokio::test]
async fn mcp_call_is_cancelled_when_the_task_stops_running() {
    let (gw, rec) = start_mcp_poll(Recorder::blocking(), Duration::from_millis(100)).await;
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"capabilities": ["echo"]})).await;
    insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    grant(&gw.pool, "user", &user.to_string(), "capability:echo").await;
    grant(&gw.pool, "channel_instance", "chan", "capability:echo").await;
    kubeclaw_store::conversation::load_or_create_conversation(&gw.pool, "chan", "conv").await.unwrap();
    let id = new_task(&gw, user, "t-1").await;
    let tok = task_token(&gw, user, id);
    let driver = async {
        until_dialled(&rec, 1).await;
        assert!(!rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "still in flight");
        kubeclaw_store::task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user)).await.unwrap();
    };
    // The poll runs every 100 ms here (5 s in production).
    let (_, (s, v)) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(driver, call(&gw, &tok, "echo__x")) })
        .await
        .expect("cancelled within the poll interval");
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["content"][0]["text"], CANCELLED_TEXT, "{v}");
    assert!(rec.dropped.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(cancelled_rows(&gw.pool, user).await, 1);
}

#[tokio::test]
async fn service_mode_call_is_not_watched() {
    let rec = Recorder { call_delay: Duration::from_millis(400), ..Recorder::generic() };
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (svc, tok) = mcp_world(&gw, &["rag"], &[("rag", json!({}))], &["rag"]).await;
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], false, "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "called");
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(cancelled_rows(&gw.pool, svc).await, 0);
}

// ---------- C10 D7: `notifications/cancelled` ends the caller's own in-flight call ----------

const CLIENT_CANCELLED_TEXT: &str = "the caller cancelled the call";

/// A `tools/call` with a chosen JSON-RPC id.
async fn call_with_id(gw: &Gw, token: &str, id: Value, name: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": {"q": 1}}}))
        .send()
        .await
        .unwrap();
    let s = resp.status().as_u16();
    (s, resp.json::<Value>().await.unwrap_or(Value::Null))
}

/// A `notifications/cancelled` (no id) with `params`; answers the status.
async fn cancel_with(gw: &Gw, token: &str, params: Value) -> u16 {
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", token)
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params}))
        .send()
        .await
        .unwrap();
    resp.status().as_u16()
}

fn cancel_text(v: &Value) -> Value {
    v["result"]["content"][0]["text"].clone()
}

#[tokio::test]
async fn a_notifications_cancelled_from_the_same_caller_ends_the_call() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let series = r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="client_cancelled"}"#;
    let m0 = metric_value(series);
    let cancelled0 = metric_value(r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="cancelled"}"#);
    let driver = async {
        until_dialled(&rec, 1).await;
        assert!(!rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "still in flight");
        cancel_with(&gw, &tok, json!({"requestId": 41, "reason": "user gave up"})).await
    };
    let (status, (s, v)) = tokio::join!(driver, call_with_id(&gw, &tok, json!(41), "rag__lookup"));
    assert_eq!(status, 202, "the notification is always answered 202");
    assert_eq!(s, 200, "{v}");
    assert_eq!((v["result"]["isError"].clone(), cancel_text(&v)), (json!(true), json!(CLIENT_CANCELLED_TEXT)), "{v}");
    assert_eq!(v["id"], 41);
    assert!(rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "the callee call future was dropped (it receives notifications/cancelled)");
    assert_eq!(reason_rows(&gw.pool, user, "client_cancelled").await, 1, "audited `client_cancelled`");
    assert_eq!(cancelled_rows(&gw.pool, user).await, 0, "not under the turn-end code `cancelled`");
    assert_eq!(metric_value(series) - m0, 1.0, "counted as client_cancelled");
    assert_eq!(metric_value(r#"kubeclaw_gateway_tool_calls_total{capability="rag",outcome="cancelled"}"#), cancelled0, "the turn-end series did not move");
}

#[tokio::test]
async fn a_cancel_from_another_sub_via_depth_turn_or_id_type_has_no_effect() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    // a second live turn, so a token for it is admitted and its cancel is judged by the registry key alone
    let _live2 = gw.live.register("t2", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let other = insert_user(&gw.pool, "mallory", "human").await;
    let other_sub = mint(&gw, &turn_claims(other, "capability:summarise", "t1", "chan"));
    let user: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'ursula'"#).fetch_one(&gw.pool).await.unwrap();
    let other_via = mint(&gw, &turn_claims(user, "capability:rag", "t1", "chan"));
    let mut deeper = turn_claims(user, "capability:summarise", "t1", "chan");
    deeper.depth = 2;
    let other_depth = mint(&gw, &deeper);
    // same sub, via and depth, but another turn: the scope differs, so the cancel finds nothing
    let other_turn = mint(&gw, &turn_claims(user, "capability:summarise", "t2", "chan"));
    let driver = async {
        until_dialled(&rec, 1).await;
        for t in [&other_sub, &other_via, &other_depth, &other_turn] {
            assert_eq!(cancel_with(&gw, t, json!({"requestId": 41})).await, 202);
        }
        // the right caller with the wrong id type, an unknown id, and malformed params
        for p in [json!({"requestId": "41"}), json!({"requestId": 42}), json!({"requestId": null}), json!({"requestId": [41]}), json!({}), json!(null)] {
            assert_eq!(cancel_with(&gw, &tok, p).await, 202);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!rec.dropped.load(std::sync::atomic::Ordering::SeqCst), "none of those cancelled the call");
        drop(live);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(&gw, &tok, json!(41), "rag__lookup"));
    assert_eq!(s, 200, "{v}");
    assert_eq!(cancel_text(&v), json!(CANCELLED_TEXT), "only the turn's end ended it: {v}");
}

#[tokio::test]
async fn a_duplicate_live_id_runs_uncancellable_and_never_displaces_the_first() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let driver = async {
        until_dialled(&rec, 1).await;
        // the second call reuses the live id: it is dialled but unregistered
        let second = call_with_id(&gw, &tok, json!(5), "rag__lookup");
        let second_driver = async {
            until_dialled(&rec, 2).await;
            assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 5})).await, 202);
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(live);
        };
        tokio::join!(second, second_driver).0
    };
    let (second, first) = tokio::join!(driver, call_with_id(&gw, &tok, json!(5), "rag__lookup"));
    assert_eq!(cancel_text(&first.1), json!(CLIENT_CANCELLED_TEXT), "the first entry is the one the cancel ends: {}", first.1);
    assert_eq!(cancel_text(&second.1), json!(CANCELLED_TEXT), "the second ran uncancellable, so only the turn end stopped it: {}", second.1);
}

/// A call that ended in an error leaves nothing behind: a cancel for it is a no-op and a later call reusing the id is cancellable.
#[tokio::test]
async fn a_call_reusing_the_id_of_an_errored_call_is_cancellable() {
    let (gw, rec) = start_mcp(cfg(), Recorder::blocking()).await;
    let live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let (s, v) = call_with_id(&gw, &tok, json!(8), "rag__no_such_tool").await;
    assert_eq!((s, v["result"]["isError"].clone()), (200, json!(true)), "the first call errored: {v}");
    assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 8})).await, 202, "a cancel after the errored call");
    let driver = async {
        until_dialled(&rec, 1).await;
        assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 8})).await, 202);
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(live);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(&gw, &tok, json!(8), "rag__lookup"));
    assert_eq!(s, 200, "{v}");
    assert_eq!(cancel_text(&v), json!(CLIENT_CANCELLED_TEXT), "the second call under the id was cancellable: {v}");
    assert_eq!(reason_rows(&gw.pool, user, "client_cancelled").await, 1);
}

/// D7, pre-charge check: a call cancelled while its (slow) listing runs spends no quota unit and no nested budget.
#[tokio::test]
async fn a_call_cancelled_during_its_listing_spends_no_quota_and_no_nested_budget() {
    let mut c = cfg();
    c.max_nested_calls_per_turn = 1;
    let rec = Recorder { generic: true, list_delay: Duration::from_millis(1500), ..Recorder::default() };
    let (gw, rec) = start_mcp(c, rec).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, 'tool_invocation', 1, 1, 0)").bind(user).execute(&gw.pool).await.unwrap();
    let tokens = || async {
        sqlx::query_scalar::<_, f64>("SELECT tokens::float8 FROM quota_bucket WHERE principal = $1 AND kind = 'tool_invocation'")
            .bind(user)
            .fetch_one(&gw.pool)
            .await
            .unwrap()
    };
    let listing_started = || async {
        for _ in 0..500 {
            if !rec.list_identities.lock().unwrap().is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the callee was never listed");
    };
    let driver = async {
        listing_started().await;
        assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 61})).await, 202);
    };
    let (_, (s, v)) = tokio::join!(driver, call_with_id(&gw, &tok, json!(61), "rag__lookup"));
    assert_eq!(s, 200, "{v}");
    assert_eq!(cancel_text(&v), json!(CLIENT_CANCELLED_TEXT), "{v}");
    assert_eq!(rec.calls().len(), 0, "never dialled");
    assert_eq!(tokens().await, 1.0, "the quota unit was not spent");
    // the nested budget is 1: had the cancelled call been charged, this second call would be refused `nested_budget_exceeded`
    let (s, v) = call_with_id(&gw, &tok, json!(62), "rag__lookup").await;
    assert_eq!((s, v["result"]["isError"].clone()), (200, json!(false)), "the budget was not spent: {v}");
    assert_eq!(tokens().await, 0.0, "the second call is the one that was charged");
}

#[tokio::test]
async fn a_cancel_before_registration_or_after_completion_is_a_no_op() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 9})).await, 202, "before the call exists");
    let (s, v) = call_with_id(&gw, &tok, json!(9), "rag__lookup").await;
    assert_eq!((s, v["result"]["isError"].clone()), (200, json!(false)), "a cancel that came first does not poison the id: {v}");
    assert_eq!(cancel_with(&gw, &tok, json!({"requestId": 9})).await, 202, "after it finished");
    let (s, v) = call_with_id(&gw, &tok, json!(9), "rag__lookup").await;
    assert_eq!((s, v["result"]["isError"].clone()), (200, json!(false)), "{v}");
    assert_eq!(rec.calls().len(), 2);
}

// ---- C3: run and API-key scope on nested /mcp calls (docs/specs/2026-12-07-v2-tool-execution-hardening.md N1 step 5) ----

/// An agent run row of `profile` with `effective` tools (optionally a child of `parent`, optionally started by API key `key`), and a
/// turn token for `user` minted inside it.
async fn scoped_run(
    gw: &Gw,
    user: Uuid,
    profile: &str,
    effective: &[&str],
    parent: Option<Uuid>,
    key: Option<Uuid>,
) -> (Uuid, String) {
    use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
    let conv: Uuid = sqlx::query_scalar("INSERT INTO conversation (channel_instance_id, conversation_ref, owner_principal) VALUES ('chan', $1, $2) RETURNING id")
        .bind(Uuid::new_v4().to_string()).bind(user).fetch_one(&gw.pool).await.unwrap();
    let run = agent_run::insert(
        &gw.pool,
        &NewRun {
            id: None,
            profile: profile.into(),
            mode: "foreground".into(),
            principal: user,
            conversation_id: conv,
            channel_instance_id: "chan".into(),
            conversation_ref: "conv".into(),
            parent_turn_id: "t1".into(),
            parent_tool_use_id: "tu1".into(),
            task_id: None,
            status: RunStatus::Running,
            profile_snapshot: json!({"name": profile}),
            effective_tools: json!(effective),
            model: None,
            task_text: "do".into(),
            chain_depth: 0,
            attachments: vec![],
            started_by: StartedBy::Model,
            started_via: None,
            approval_reachable: false,
            run_depth: i32::from(parent.is_some()),
            parent_run_id: parent,
            api_key: key.map(|k| (k, "k".to_string())),
        },
        Uuid::new_v4(),
        Duration::from_secs(60), None,
    )
    .await
    .unwrap();
    let mut claims = turn_claims(user, "capability:summarise", "t1", "chan");
    claims.agent_run = Some(run.to_string());
    (run, mint(gw, &claims))
}

async fn run_audit_rows(pool: &PgPool, run: Uuid, verdict: &str, reason: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE agent_run_id = $1 AND verb = 'invoke' AND verdict = $2 AND reason = $3 AND resource = 'capability:mail'")
        .bind(run).bind(verdict).bind(reason).fetch_one(pool).await.unwrap()
}

fn register_turn(gw: &Gw) -> kubeclaw_coordinator::turn::live::LiveTurnGuard {
    gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap()
}

#[tokio::test]
async fn nested_call_outside_the_runs_effective_tools_is_refused_and_audited() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    let before = quota_tokens(&gw.pool, user).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(msg(&v), "outside_run_scope: the tool is outside this run's tools");
    assert_eq!(v["error"]["type"], "permission_error");
    assert_eq!(rec.calls().len(), 0, "nothing dialled");
    assert_eq!(quota_tokens(&gw.pool, user).await, before, "no quota spent");
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_run_scope").await, 1);
}

#[tokio::test]
async fn nested_call_inside_effective_tools_proceeds() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_run_scope").await, 0);
}

#[tokio::test]
async fn child_run_cannot_reach_what_its_parent_could_not_see() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (parent, _) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    // The child's effective tools are the parent's, narrowed: `mail__send` was never visible to the parent.
    let (child, tok) = scoped_run(&gw, user, "general", &["mail__list"], Some(parent), None).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "outside_run_scope"), "{v}");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(run_audit_rows(&gw.pool, child, "deny", "outside_run_scope").await, 1);
}

#[tokio::test]
async fn tool_call_run_with_scoped_key_refuses_nested_tool_outside_scope() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let key = match kubeclaw_store::api_key::create_scoped(&gw.pool, user, "scoped", None, &["mail__list".to_string()]).await.unwrap() {
        kubeclaw_store::api_key::CreateOutcome::Created { row, .. } => row.id,
        _ => panic!("key"),
    };
    // The reserved tool-call profile is exempt from the run check; its effective tools are not consulted.
    let (run, tok) = scoped_run(&gw, user, kubeclaw_store::agent_run::TOOL_CALL_PROFILE, &["summarise__go"], None, Some(key)).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "outside_key_scope"), "{v}");
    assert_eq!(msg(&v), "outside_key_scope: the tool is outside the API key's tool scope");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_key_scope").await, 1);
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "twin: the key's scope holds it: {v}");
}

async fn scope_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE reason LIKE 'outside\\_%'").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn ordinary_turn_delegation_is_not_scope_checked() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let _g = register_turn(&gw);
    let (user, tok) = tool_world(&gw).await;
    // A narrow run row exists; the tokens below do not use it as a turn delegation.
    let (run, _) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "ordinary turn: {v}");
    // (A task or service delegation cannot carry a run id: `mint_delegation` refuses it, and `run_of` is turn-mode only.)
    let _ = run;
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(scope_rows(&gw.pool).await, 0);
}

#[tokio::test]
async fn a_deleted_api_key_leaves_the_runs_nested_calls_refused() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let key = match kubeclaw_store::api_key::create_scoped(&gw.pool, user, "scoped", None, &["mail__list".to_string()]).await.unwrap() {
        kubeclaw_store::api_key::CreateOutcome::Created { row, .. } => row.id,
        _ => panic!("key"),
    };
    let (run, tok) = scoped_run(&gw, user, kubeclaw_store::agent_run::TOOL_CALL_PROFILE, &[], None, Some(key)).await;
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "control: the key's scope holds it: {v}");
    sqlx::query("DELETE FROM admin_api_key WHERE id = $1").bind(key).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "mail__list").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "outside_key_scope"), "{v}");
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_key_scope").await, 1);
}

#[tokio::test]
async fn a_run_of_another_principal_is_refused_bad_token_and_audited() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let other = insert_user(&gw.pool, "other", "human").await;
    let (run, _) = scoped_run(&gw, other, "general", &["mail__send"], None, None).await;
    let mut claims = turn_claims(user, "capability:summarise", "t1", "chan");
    claims.agent_run = Some(run.to_string());
    let (s, v) = call(&gw, &mint(&gw, &claims), "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (401, "invalid_token"), "{v}");
    assert_eq!(rec.calls().len(), 0);
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "invalid_token").await, 1);
}

#[tokio::test]
async fn a_non_array_effective_tools_refuses_every_nested_call() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__send"], None, None).await;
    sqlx::query("UPDATE agent_run SET effective_tools = '\"mail__send\"'::jsonb WHERE id = $1").bind(run).execute(&gw.pool).await.unwrap();
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "outside_run_scope"), "{v}");
    assert_eq!(rec.calls().len(), 0);
}

#[tokio::test]
async fn audit_mode_with_a_key_scope_writes_the_key_audit_row() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let config = GatewayConfig { run_scope: kubeclaw_coordinator::gateway::scope::ScopeMode::Audit, ..cfg() };
    let (gw, rec) = start_mcp(config, rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let key = match kubeclaw_store::api_key::create_scoped(&gw.pool, user, "scoped", None, &["mail__list".to_string()]).await.unwrap() {
        kubeclaw_store::api_key::CreateOutcome::Created { row, .. } => row.id,
        _ => panic!("key"),
    };
    let (run, tok) = scoped_run(&gw, user, kubeclaw_store::agent_run::TOOL_CALL_PROFILE, &[], None, Some(key)).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(rec.calls().len(), 1);
    assert_eq!(run_audit_rows(&gw.pool, run, "allow", "outside_key_scope_audit").await, 1);
    let denied: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE agent_run_id = $1 AND verdict = 'deny'").bind(run).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denied, 0, "no deny row");
}

#[tokio::test]
async fn tools_list_for_a_missing_run_row_is_bad_token() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__send"], None, None).await;
    sqlx::query("DELETE FROM agent_run WHERE id = $1").bind(run).execute(&gw.pool).await.unwrap();
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!((s, msg_code(&v).as_str()), (401, "invalid_token"), "{v}");
}

#[tokio::test]
async fn audit_mode_allows_and_writes_one_audit_row_and_does_not_filter_tools_list() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let config = GatewayConfig { run_scope: kubeclaw_coordinator::gateway::scope::ScopeMode::Audit, ..cfg() };
    let (gw, rec) = start_mcp(config, rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "{v}");
    assert_eq!(rec.calls().len(), 1, "the call went through");
    assert_eq!(run_audit_rows(&gw.pool, run, "allow", "outside_run_scope_audit").await, 1);
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_run_scope").await, 0);
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["mail__list", "mail__send"], "audit mode hides nothing");
}

#[tokio::test]
async fn enforce_mode_tools_list_keeps_colliding_producers_hidden_in_or_out_of_scope() {
    // `a` + `b__c` and `a__b` + `c` both qualify to `a__b__c`: collisions are judged over the full set, so the pair stays hidden
    // whether or not the run's tools hold that name; the run scope only filters what is left.
    let rec = Recorder::default()
        .with_tools(&ep("a"), &["b__c"])
        .with_tools(&ep("a__b"), &["c"])
        .with_tools(&ep("mail"), &["list", "send"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    sqlx::query("UPDATE capability_manifest SET uses = $1 WHERE name = 'summarise'")
        .bind(json!({"capabilities": ["a", "a__b", "mail"]}))
        .execute(&gw.pool)
        .await
        .unwrap();
    for y in ["a", "a__b"] {
        insert_capability(&gw.pool, y, json!({})).await;
        grant(&gw.pool, "user", &user.to_string(), &format!("capability:{y}")).await;
        grant(&gw.pool, "channel_instance", "chan", &format!("capability:{y}")).await;
    }
    let _g = register_turn(&gw);
    for effective in [&["a__b__c", "mail__list"][..], &["mail__list"][..]] {
        let (_, tok) = scoped_run(&gw, user, "general", effective, None, None).await;
        let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
        assert_eq!(s, 200, "{v}");
        let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["mail__list"], "effective {effective:?}");
    }
}

#[tokio::test]
async fn enforce_mode_tools_list_hides_out_of_scope_tools() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["mail__list"]);
    for reason in ["outside_run_scope", "outside_run_scope_audit"] {
        assert_eq!(run_audit_rows(&gw.pool, run, "deny", reason).await + run_audit_rows(&gw.pool, run, "allow", reason).await, 0, "listing is not a call: no {reason} row");
    }
}

// ---- C6 task 2: tool output rules on nested /mcp results ------------------------------------------------------------------

fn nested_rule(name: &str, action: &str, nested: bool) -> kubeclaw_store::tool_output_rule::ToolOutputRule {
    kubeclaw_store::tool_output_rule::ToolOutputRule {
        name: name.into(),
        matcher: kubeclaw_store::tool_output_rule::Matcher { kind: "literal".into(), value: "SECRET".into() },
        action: action.into(),
        tools: vec!["znest__echo".into()],
        label: None,
        rich: "keep".into(),
        enabled: true,
        apply_to_nested: nested,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    }
}

fn secret_result() -> CallResult {
    CallResult {
        content: json!([{"type": "text", "text": "a SECRET b"}]),
        is_error: false,
        structured_content: Some(json!({"top": "SECRET x", "list": ["y SECRET", {"deep": "SECRET", "n": 1, "ok": true}], "key": "stays"})),
    }
}

async fn nested_world(rules: Vec<kubeclaw_store::tool_output_rule::ToolOutputRule>) -> (Gw, String) {
    nested_world_with(rules, secret_result(), None).await
}

async fn nested_world_with(
    rules: Vec<kubeclaw_store::tool_output_rule::ToolOutputRule>,
    result: CallResult,
    budget: Option<Duration>,
) -> (Gw, String) {
    let rec = Recorder::default().with_listed(&ep("znest"), vec![Recorder::tool("echo")]).answering(result);
    let (gw, _rec) = start_mcp_full(cfg(), rec, None, None, None, None, budget).await;
    let (_svc, tok) = mcp_world(&gw, &["znest"], &[("znest", json!({}))], &["znest"]).await;
    gw.rules.install_rows(rules);
    (gw, tok)
}

#[tokio::test]
async fn nested_redaction_applies_to_content_and_structured_leaves() {
    let (gw, tok) = nested_world(vec![nested_rule("r", "redact", true)]).await;
    let (s, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["content"], json!([{"type": "text", "text": "a [redacted] b"}]), "{v}");
    assert_eq!(
        v["result"]["structuredContent"],
        json!({"top": "[redacted] x", "list": ["y [redacted]", {"deep": "[redacted]", "n": 1, "ok": true}], "key": "stays"}),
        "leaves are redacted, the JSON shape and the keys are kept"
    );
    assert_eq!(v["result"]["isError"], json!(false), "{v}");
    assert_eq!(v["result"]["_meta"], json!({"kubeclaw/filtered": true}), "a redaction marks the result, never naming a rule");
    assert!(!v.to_string().contains("\"r\""), "{v}");
}

/// The gateway's own structured-content mismatch text is run through the nested rules; when a rule changes it, the result is marked.
#[tokio::test]
async fn nested_redaction_of_the_structured_content_mismatch_text_marks_the_result() {
    let rec = Recorder::default()
        .with_listed(&ep("zstruct"), vec![structured_tool()])
        .answering(structured_result(json!({"n": "secret-not-an-integer"})));
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["zstruct"], &[("zstruct", json!({}))], &["zstruct"]).await;
    let mut rule = nested_rule("r", "redact", true);
    rule.matcher.value = "output schema".into();
    rule.tools = vec!["zstruct__echo".into()];
    gw.rules.install_rows(vec![rule]);
    let (s, v) = call(&gw, &tok, "zstruct__echo").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(
        v["result"],
        json!({"content": [{"type": "text", "text": "tool returned structured content that does not match its [redacted]"}], "isError": true, "_meta": {"kubeclaw/filtered": true}}),
        "{v}"
    );
}

#[tokio::test]
async fn nested_withhold_replaces_the_result_and_drops_structured_content() {
    let (gw, tok) = nested_world(vec![nested_rule("w", "withhold", true)]).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"], json!({"content": [{"type": "text", "text": "tool output withheld"}], "isError": true, "_meta": {"kubeclaw/filtered": true}}), "{v}");
}

/// A withhold found only in a structured leaf also replaces the whole result.
#[tokio::test]
async fn nested_withhold_found_only_in_a_structured_leaf_replaces_the_result() {
    let rec = Recorder::default().with_listed(&ep("znest"), vec![Recorder::tool("echo")]).answering(CallResult {
        content: json!([{"type": "text", "text": "clean"}]),
        is_error: false,
        structured_content: Some(json!({"a": ["fine", "SECRET"]})),
    });
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["znest"], &[("znest", json!({}))], &["znest"]).await;
    gw.rules.install_rows(vec![nested_rule("w", "withhold", true)]);
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"], json!({"content": [{"type": "text", "text": "tool output withheld"}], "isError": true, "_meta": {"kubeclaw/filtered": true}}), "{v}");
}

#[tokio::test]
async fn rule_without_the_flag_leaves_nested_results_untouched() {
    let (gw, tok) = nested_world(vec![nested_rule("r", "redact", false), nested_rule("w", "withhold", false)]).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    let want = secret_result();
    assert_eq!(v["result"]["content"], want.content, "{v}");
    assert_eq!(v["result"]["structuredContent"], want.structured_content.unwrap(), "{v}");
    assert!(v["result"].get("_meta").is_none(), "{v}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'tool_output_rule:%'").fetch_one(&gw.pool).await.unwrap();
    assert_eq!(rows, 0);
}

#[tokio::test]
async fn service_mode_nested_results_are_filtered_too() {
    // mcp_world mints a service-mode token (via capability:summarise)
    let (gw, tok) = nested_world(vec![nested_rule("r", "redact", true)]).await;
    let claims = gw.ring.verify_delegation(&tok).unwrap();
    assert_eq!(claims.mode, DelegationMode::Service);
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"]["content"][0]["text"], "a [redacted] b", "{v}");
}

#[tokio::test]
async fn nested_hit_writes_one_audit_row_naming_the_gateway() {
    let (gw, tok) = nested_world(vec![nested_rule("r", "redact", true)]).await;
    let hits0 = kubeclaw_coordinator::output_rules::metrics::hits_total("redact");
    let _ = call(&gw, &tok, "znest__echo").await;
    let rows: Vec<(String, String, String, String)> =
        sqlx::query_as("SELECT resource, verdict, reason, via FROM authz_audit WHERE resource LIKE 'tool_output_rule:%'").fetch_all(&gw.pool).await.unwrap();
    assert_eq!(
        rows,
        vec![(
            "tool_output_rule:r".to_string(),
            "allow".to_string(),
            "redact: znest__echo (gateway:capability:summarise)".to_string(),
            "tool_output_rules".to_string()
        )],
        "one row for the rule although several parts hit"
    );
    assert!(kubeclaw_coordinator::output_rules::metrics::hits_total("redact") > hits0, "nested hits are counted");
}

const WITHHELD_RESULT: &str = r#"{"content":[{"type":"text","text":"tool output withheld"}],"isError":true,"_meta":{"kubeclaw/filtered":true}}"#;

#[tokio::test]
async fn nested_overrun_withholds() {
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", true)], secret_result(), Some(Duration::from_millis(150))).await;
    gw.rules.set_test_scan_delay(Duration::from_millis(1000));
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"], serde_json::from_str::<Value>(WITHHELD_RESULT).unwrap(), "{v}");
    let rows: Vec<(String,)> = sqlx::query_as("SELECT resource FROM authz_audit WHERE resource LIKE 'tool_output_rule:%'").fetch_all(&gw.pool).await.unwrap();
    assert_eq!(rows, vec![("tool_output_rule:-".to_string(),)]);
}

/// One budget for the whole call: with N leaves under a slow scan the call ends after about one budget, not N.
#[tokio::test]
async fn nested_scan_budget_is_per_pass_not_per_leaf() {
    let many = CallResult {
        content: json!([{"type": "text", "text": "clean"}]),
        is_error: false,
        structured_content: Some(json!({"l": (0..20).map(|i| format!("leaf {i} SECRET")).collect::<Vec<_>>()})),
    };
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", true)], many, Some(Duration::from_millis(300))).await;
    gw.rules.set_test_scan_delay(Duration::from_millis(100));
    let started = std::time::Instant::now();
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    let took = started.elapsed();
    assert_eq!(v["result"], serde_json::from_str::<Value>(WITHHELD_RESULT).unwrap(), "{v}");
    assert!(took < Duration::from_millis(1500), "20 leaves at 100 ms each would take 2 s+; one pass budget took {took:?}");
}

#[tokio::test]
async fn nested_result_over_the_leaf_cap_is_withheld() {
    let big = CallResult {
        content: json!([{"type": "text", "text": "clean"}]),
        is_error: false,
        structured_content: Some(json!({"l": vec!["x"; 4097]})),
    };
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", true)], big, None).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"], serde_json::from_str::<Value>(WITHHELD_RESULT).unwrap(), "{v}");
    let reasons: Vec<(String,)> = sqlx::query_as("SELECT reason FROM authz_audit WHERE resource = 'tool_output_rule:-'").fetch_all(&gw.pool).await.unwrap();
    assert_eq!(reasons.len(), 1);
    assert!(reasons[0].0.contains("4096"), "{reasons:?}");
}

#[tokio::test]
async fn nested_result_at_the_leaf_cap_is_scanned() {
    let at = CallResult {
        content: json!([{"type": "text", "text": "clean"}]),
        is_error: false,
        structured_content: Some(json!({"l": vec!["x"; 4095]})),
    };
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", true)], at, Some(Duration::from_secs(10))).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"]["isError"], json!(false), "{v}");
}

fn clean_with(v: Value) -> CallResult {
    CallResult { content: json!([{"type": "text", "text": "clean"}]), is_error: false, structured_content: Some(v) }
}

/// One nested call under a redact rule on `znest__echo` returning `sc` as `structuredContent`; the call's `result`.
async fn nested_structured(sc: Value, rule_value: Option<&str>, budget: Option<Duration>) -> Value {
    let mut rule = nested_rule("r", "redact", true);
    if let Some(m) = rule_value {
        rule.matcher.value = m.into();
    }
    let (gw, tok) = nested_world_with(vec![rule], clean_with(sc), budget).await;
    call(&gw, &tok, "znest__echo").await.1["result"].take()
}

fn withheld() -> Value {
    serde_json::from_str(WITHHELD_RESULT).unwrap()
}

fn keys(n: usize) -> Value {
    Value::Object((0..n).map(|i| (format!("k{i}"), Value::Null)).collect())
}

/// D10: a secret in an object key at the top level withholds the whole result, even under a redact rule.
#[tokio::test]
async fn a_secret_in_a_top_level_nested_key_withholds_the_result() {
    assert_eq!(nested_structured(json!({"SECRET": "v"}), None, None).await, withheld());
}

/// D10: a secret in a deeply nested key withholds too.
#[tokio::test]
async fn a_secret_in_a_deep_nested_key_withholds_the_result() {
    assert_eq!(nested_structured(json!({"a": [{"b": {"x SECRET y": 1}}]}), None, None).await, withheld());
}

/// D10: a number whose decimal form matches withholds.
#[tokio::test]
async fn a_secret_number_withholds_the_result() {
    assert_eq!(nested_structured(json!({"a": [1, {"n": 31337}]}), Some("31337"), None).await, withheld());
}

/// D10: other numbers, booleans and null do not withhold and are returned untouched.
#[tokio::test]
async fn other_numbers_booleans_and_null_pass_untouched() {
    let sc = json!({"a": [1, {"n": 31338, "t": true, "z": null}]});
    let r = nested_structured(sc.clone(), Some("31337"), None).await;
    assert_eq!(r["isError"], json!(false), "{r}");
    assert_eq!(r["structuredContent"], sc, "{r}");
}

/// D10: string redaction is unchanged and a clean key or number does not disturb it.
#[tokio::test]
async fn string_redaction_is_unchanged_by_the_key_and_number_pass() {
    let r = nested_structured(json!({"k": ["a SECRET", 5]}), None, None).await;
    assert_eq!(r["structuredContent"], json!({"k": ["a [redacted]", 5]}), "{r}");
}

/// D10: keys count toward the 4096 cap: 4096 keys are scanned.
#[tokio::test]
async fn keys_at_the_nested_cap_are_scanned() {
    let r = nested_structured(keys(4096), None, Some(Duration::from_secs(60))).await;
    assert_eq!(r["isError"], json!(false), "{}", r["content"]);
}

/// D10: 4097 keys are withheld.
#[tokio::test]
async fn keys_over_the_nested_cap_are_withheld() {
    assert_eq!(nested_structured(keys(4097), None, None).await, withheld());
}

/// D10: strings, keys and numbers together count toward the cap: 4004 are scanned.
#[tokio::test]
async fn strings_keys_and_numbers_under_the_shared_cap_are_scanned() {
    let sc = json!({"s": vec!["x"; 2000], "n": vec![1; 2000], "k": 1});
    let r = nested_structured(sc, None, Some(Duration::from_secs(60))).await;
    assert_eq!(r["isError"], json!(false), "{}", r["content"]);
}

/// D10: 4097 strings, keys and numbers together are withheld.
#[tokio::test]
async fn strings_keys_and_numbers_over_the_shared_cap_are_withheld() {
    let sc = json!({"s": vec!["x"; 2000], "n": vec![1; 2093], "k": 1});
    assert_eq!(nested_structured(sc, None, None).await, withheld());
}

/// D10: the scan budget is shared with the key and number pass: slow scans over many keys end after about one budget.
#[tokio::test]
async fn the_key_and_number_pass_shares_the_scan_budget() {
    let sc = Value::Object((0..20).map(|i| (format!("k{i}"), json!(i))).collect());
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", true)], clean_with(sc), Some(Duration::from_millis(300))).await;
    gw.rules.set_test_scan_delay(Duration::from_millis(100));
    let started = std::time::Instant::now();
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"], serde_json::from_str::<Value>(WITHHELD_RESULT).unwrap(), "{v}");
    assert!(started.elapsed() < Duration::from_millis(1500), "one budget, not 40 scans");
}

#[tokio::test]
async fn without_a_flagged_rule_the_nested_pass_is_a_no_op() {
    let big = CallResult {
        content: json!([{"type": "text", "text": "SECRET"}]),
        is_error: false,
        structured_content: Some(json!({"l": vec!["x"; 5000]})),
    };
    let (gw, tok) = nested_world_with(vec![nested_rule("r", "redact", false)], big, None).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"]["content"][0]["text"], "SECRET", "{v}");
    assert_eq!(v["result"]["structuredContent"]["l"].as_array().unwrap().len(), 5000);
}

#[tokio::test]
async fn a_flagged_rule_for_another_tool_leaves_a_big_result_untouched() {
    let big = CallResult {
        content: json!([{"type": "text", "text": "SECRET"}]),
        is_error: false,
        structured_content: Some(json!({"l": vec!["x"; 5000]})),
    };
    let mut other = nested_rule("r", "redact", true);
    other.tools = vec!["znest__other".into()];
    let (gw, tok) = nested_world_with(vec![other], big, None).await;
    let (_, v) = call(&gw, &tok, "znest__echo").await;
    assert_eq!(v["result"]["isError"], json!(false), "{v}");
    assert_eq!(v["result"]["content"][0]["text"], "SECRET", "{v}");
    assert_eq!(v["result"]["structuredContent"]["l"].as_array().unwrap().len(), 5000);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE resource LIKE 'tool_output_rule:%'").fetch_one(&gw.pool).await.unwrap();
    assert_eq!(rows, 0);
}

// ---------- C10 D2/D3/D6: tools/list is cached, bounded and claim-free ----------

/// `n` callees `name00..`, each registered, granted and listing the one tool `t`, declared by the caller `summarise`.
async fn many_callees(gw: &Gw, n: usize) -> (Uuid, String, Vec<String>) {
    let names: Vec<String> = (1..=n).map(|i| format!("cc{i:02}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let registered: Vec<(&str, Value)> = refs.iter().map(|n| (*n, json!({}))).collect();
    let (svc, tok) = mcp_world(gw, &refs, &registered, &refs).await;
    (svc, tok, names)
}
fn many_recorder(n: usize) -> Recorder {
    (1..=n).fold(Recorder::default(), |r, i| r.with_tools(&ep(&format!("cc{i:02}")), &["t"]))
}

#[tokio::test]
async fn tools_list_within_the_ttl_does_not_dial_a_second_time() {
    let (gw, rec) = start_mcp(cfg(), many_recorder(3)).await;
    let (_svc, tok, _) = many_callees(&gw, 3).await;
    let (s, first) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{first}");
    assert_eq!(first["result"]["tools"].as_array().unwrap().len(), 3);
    assert_eq!(rec.list_identities.lock().unwrap().len(), 3, "the first list dials each callee once");
    let (_, second) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(second["result"]["tools"], first["result"]["tools"], "the same answer");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 3, "the second list is served from the cache: no dial");
    // the listing tools/call validates against is the same cache entry
    let (s, v) = call(&gw, &tok, "cc01__t").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 3, "tools/call reads the listing tools/list took");
}

#[tokio::test]
async fn tools_list_runs_at_most_eight_dials_at_once() {
    let rec = Recorder { list_delay: Duration::from_millis(150), ..many_recorder(20) };
    let (gw, rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok, _) = many_callees(&gw, 20).await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 20);
    assert_eq!(
        rec.list_max_active.load(std::sync::atomic::Ordering::SeqCst),
        8,
        "20 callees list 8 at a time (and 8 do run at once: the bound is reached)"
    );
}

#[tokio::test]
async fn a_stored_manifest_over_the_cap_lists_32_and_refuses_the_33rd_call_not_declared() {
    let (gw, rec) = start_mcp(cfg(), many_recorder(33)).await;
    let (_svc, tok, _) = many_callees(&gw, 33).await;
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    let names: Vec<&str> = v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 32, "{names:?}");
    assert!(names.contains(&"cc32__t") && !names.contains(&"cc33__t"), "the first 32 in sorted order: {names:?}");
    assert_eq!(rec.list_identities.lock().unwrap().len(), 32, "the 33rd callee is never dialled");
    let (s, v) = call(&gw, &tok, "cc33__t").await;
    assert_eq!((s, msg_code(&v).as_str()), (403, "not_declared"), "{v}");
    let (s, v) = call(&gw, &tok, "cc32__t").await;
    assert_eq!(s, 200, "control: the 32nd is callable: {v}");
}

#[tokio::test]
async fn the_listing_identity_carries_no_channel_or_conversation_while_the_call_identity_does() {
    let (gw, rec) = start_mcp(cfg(), Recorder::generic()).await;
    let _live = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (_user, tok) = turn_callee_world(&gw, "oidc_jwt").await;
    let (s, v) = call(&gw, &tok, "rag__lookup").await;
    assert_eq!(s, 200, "{v}");
    let listed = rec.list_identities.lock().unwrap().clone();
    assert_eq!(listed.len(), 1, "{listed:?}");
    let verifier = gw.ring.verifying_only();
    let l = verifier.verify_identity(&listed[0].1, "rag").unwrap();
    assert_eq!((l.channel_instance.as_str(), l.conversation_ref.as_str()), ("", ""), "the listing token has neither");
    let c = verifier.verify_identity(&rec.calls().pop().unwrap().identity, "rag").unwrap();
    assert_eq!((c.channel_instance.as_str(), c.conversation_ref.as_str()), ("chan", "conv"), "the call token keeps both");
    // tools/list mints the same claim-free form
    let (s, _) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200);
}

#[tokio::test]
async fn the_listing_metric_counts_hit_miss_and_failed() {
    // `bad` has no listing entry (and the recorder is not generic): its listing fails.
    let rec = Recorder::default().with_tools(&ep("good"), &["t"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (_svc, tok) = mcp_world(&gw, &["good", "bad"], &[("good", json!({})), ("bad", json!({}))], &["good", "bad"]).await;
    let series = |r: &str| format!(r#"kubeclaw_gateway_listing_total{{result="{r}"}}"#);
    let (h0, m0, f0) = (metric_value(&series("hit")), metric_value(&series("miss")), metric_value(&series("failed")));
    let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["tools"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(
        (metric_value(&series("hit")) - h0, metric_value(&series("miss")) - m0, metric_value(&series("failed")) - f0),
        (0.0, 1.0, 1.0),
        "one dialled listing, one failed"
    );
    let (_, _) = rpc(&gw, &tok, "tools/list", json!({})).await;
    assert_eq!(
        (metric_value(&series("hit")) - h0, metric_value(&series("miss")) - m0, metric_value(&series("failed")) - f0),
        (1.0, 1.0, 2.0),
        "the good callee now hits; the bad one is served its remembered failure (still failed)"
    );
}

// ---------- C10 D1: LLM proxy calls end with the turn or task ----------

/// An upstream that, for `path`, answers with `first` (when given, as an open SSE stream) and then stays silent for `delay`; with no
/// `first` it holds the whole answer back for `delay` and then sends `body`. Returns its base URL.
async fn slow_upstream(path: &'static str, first: Option<&'static str>, delay: Duration, body: &'static str) -> String {
    use axum::{body::Body, routing::post as axum_post, Router};
    let app = Router::new().route(
        path,
        axum_post(move || async move {
            match first {
                Some(first) => {
                    let s = async_stream::stream! {
                        yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(first.as_bytes()));
                        tokio::time::sleep(delay).await;
                    };
                    axum::response::Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(s)).unwrap()
                }
                None => {
                    tokio::time::sleep(delay).await;
                    axum::response::Response::builder().header("content-type", "application/json").body(Body::from(body)).unwrap()
                }
            }
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    base
}

/// Channel `chan`, human `u`, capability `rag` using all three LLM operations. Returns the user and a turn token for the live turn
/// `turn`, with the turn's guard (dropping it ends the turn).
async fn end_world(gw: &Gw, turn: &str) -> (Uuid, String, kubeclaw_coordinator::turn::live::LiveTurnGuard) {
    insert_channel(&gw.pool, "chan", "oidc_jwt").await;
    let user = insert_user(&gw.pool, "u", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true, "chat": true, "embeddings": true})).await;
    for res in ["llm:messages", "llm:chat", "llm:embeddings"] {
        grant(&gw.pool, "user", &user.to_string(), res).await;
        grant(&gw.pool, "channel_instance", "chan", res).await;
    }
    let guard = gw.live.register(turn, kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    (user, mint(gw, &turn_claims(user, "capability:rag", turn, "chan")), guard)
}

fn llm_request(gw: &Gw, path: &str, tok: &str, body: &Value) -> reqwest::RequestBuilder {
    reqwest::Client::new().post(format!("http://{}{path}", gw.addr)).header("x-api-key", tok).json(body)
}

fn request_outcomes(route: &str, outcome: &str) -> f64 {
    metric_value(&format!(r#"kubeclaw_gateway_requests_total{{route="{route}",outcome="{outcome}"}}"#))
}

const MSG_FIRST: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":11}}}\n\n";
const CHAT_FIRST: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n";

/// The three non-streaming calls (messages, embeddings, chat) return `turn_ended` as soon as the turn ends, before the upstream answers.
#[tokio::test]
async fn a_non_streaming_llm_call_is_cut_when_its_turn_ends_before_the_upstream_answers() {
    let cases = [
        ("messages", "/v1/messages", "/anthropic/v1/messages", body()),
        ("embeddings", "/v1/embeddings", "/embeddings/v1/embeddings", emb_body()),
        ("chat", "/v1/chat/completions", "/chat/v1/chat/completions", chat_body()),
    ];
    for (route, path, upstream_path, request) in cases {
        let base = slow_upstream(upstream_path, None, Duration::from_secs(3600), "{}").await;
        let gw = start_full(cfg_all(), None, None, Some(base)).await;
        let (_user, tok, guard) = end_world(&gw, "t-end").await;
        let before = request_outcomes(route, "turn_ended");
        let call = tokio::spawn({
            let req = llm_request(&gw, path, &tok, &request);
            async move { req.send().await.unwrap() }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!call.is_finished(), "{route}: the upstream has not answered, so the call is still open");
        drop(guard);
        let resp = tokio::time::timeout(Duration::from_secs(5), call).await.unwrap_or_else(|_| panic!("{route}: not cut")).unwrap();
        assert_eq!(resp.status().as_u16(), 401, "{route}");
        let v: Value = resp.json().await.unwrap();
        let text = v["error"]["message"].as_str().unwrap_or_default();
        assert!(text.starts_with("turn_ended"), "{route}: {v}");
        assert_eq!(request_outcomes(route, "turn_ended") - before, 1.0, "{route}: the request metric counts turn_ended");
    }
}

/// A turn that already ended is refused at once and never reaches the upstream.
#[tokio::test]
async fn an_llm_call_for_an_already_ended_turn_returns_turn_ended_at_once() {
    let base = slow_upstream("/anthropic/v1/messages", None, Duration::from_secs(3600), "{}").await;
    let gw = start_full(cfg_all(), None, None, Some(base)).await;
    let (_user, tok, guard) = end_world(&gw, "t-gone").await;
    drop(guard);
    let started = std::time::Instant::now();
    let resp = tokio::time::timeout(Duration::from_secs(5), llm_request(&gw, "/v1/messages", &tok, &body()).send()).await.unwrap().unwrap();
    assert_eq!(resp.status().as_u16(), 401);
    assert!(resp.text().await.unwrap().contains("turn_ended"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// Reads a cut stream to its end: the events that arrived before the cut, then the terminal error event, then the close.
async fn read_cut_stream(mut resp: reqwest::Response) -> String {
    let mut all = String::new();
    while let Some(chunk) = tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.expect("the stream must end").unwrap() {
        all.push_str(&String::from_utf8_lossy(&chunk));
    }
    all
}

/// A stream cut after its first event ends with the Anthropic error event, in the route's own shape.
#[tokio::test]
async fn a_messages_stream_cut_by_the_turn_ending_ends_with_the_anthropic_error_event() {
    let base = slow_upstream("/anthropic/v1/messages", Some(MSG_FIRST), Duration::from_secs(3600), "").await;
    let gw = start_full(cfg_all(), None, None, Some(base)).await;
    let (_user, tok, guard) = end_world(&gw, "t-end").await;
    let mut resp = llm_request(&gw, "/v1/messages", &tok, &json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let first = tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.unwrap().unwrap().unwrap();
    assert_eq!(String::from_utf8_lossy(&first), MSG_FIRST);
    drop(guard);
    let rest = read_cut_stream(resp).await;
    let (head, data) = rest.split_once("data: ").expect(&rest);
    assert_eq!(head, "event: error\n", "{rest}");
    assert!(data.ends_with("\n\n") && data.matches("\n\n").count() == 1, "one terminal event, then the close: {rest:?}");
    let v: Value = serde_json::from_str(data.trim()).unwrap();
    assert_eq!(v, json!({"type": "error", "error": {"type": "api_error", "message": "turn ended"}}));
}

/// The chat stream ends with the OpenAI error object. Its `type` is `server_error` by intent (the type the gateway uses for
/// upstream failures), with the machine-readable `code`.
#[tokio::test]
async fn a_chat_stream_cut_by_the_turn_ending_ends_with_the_openai_error_event() {
    let base = slow_upstream("/chat/v1/chat/completions", Some(CHAT_FIRST), Duration::from_secs(3600), "").await;
    let gw = start_full(cfg_all(), None, None, Some(base)).await;
    let (_user, tok, guard) = end_world(&gw, "t-end").await;
    let mut resp = llm_request(&gw, "/v1/chat/completions", &tok, &chat_stream_asking_usage()).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let first = tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.unwrap().unwrap().unwrap();
    assert_eq!(String::from_utf8_lossy(&first), CHAT_FIRST);
    drop(guard);
    let rest = read_cut_stream(resp).await;
    let data = rest.strip_prefix("data: ").expect(&rest);
    assert_eq!(data.matches("\n\n").count(), 1, "{rest:?}");
    let v: Value = serde_json::from_str(data.trim()).unwrap();
    assert_eq!(v, json!({"error": {"message": "turn ended", "type": "server_error", "code": "turn_ended"}}));
}

/// A partial event is held back and never reaches the client: after a cut the body is the whole events, then exactly the terminal event.
#[tokio::test]
async fn a_stream_cut_in_the_middle_of_an_event_ends_on_an_event_boundary_and_never_sends_the_partial_event() {
    const PARTIAL: &str = "event: content_block_delta\ndata: {\"type\":\"conten";
    let both: &'static str = Box::leak(format!("{MSG_FIRST}{PARTIAL}").into_boxed_str());
    let base = slow_upstream("/anthropic/v1/messages", Some(both), Duration::from_secs(3600), "").await;
    let gw = start_full(cfg_all(), None, None, Some(base)).await;
    let (_user, tok, guard) = end_world(&gw, "t-end").await;
    let mut resp = llm_request(&gw, "/v1/messages", &tok, &json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.unwrap().unwrap().unwrap();
    assert_eq!(String::from_utf8_lossy(&first), MSG_FIRST, "only the whole event is forwarded");
    drop(guard);
    let rest = read_cut_stream(resp).await;
    assert!(!rest.contains("conten"), "the partial event never reaches the client: {rest:?}");
    let terminal = rest.strip_prefix("event: error\ndata: ").unwrap_or_else(|| panic!("{rest:?}"));
    assert_eq!(
        serde_json::from_str::<Value>(terminal.trim()).unwrap(),
        json!({"type": "error", "error": {"type": "api_error", "message": "turn ended"}})
    );
    assert_eq!(terminal.matches("\n\n").count(), 1, "{rest:?}");
}

/// A stream that is not cut arrives byte-identical even when the upstream splits it in the middle of an event.
#[tokio::test]
async fn a_stream_split_mid_event_by_the_upstream_arrives_byte_identical() {
    use axum::{body::Body, routing::post as axum_post, Router};
    const A: &str = "event: message_start\ndata: {\"type\":\"mess";
    const B: &str = "age_start\"}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\nevent: ping\ndata: {}";
    let app = Router::new().route(
        "/anthropic/v1/messages",
        axum_post(|| async {
            let s = async_stream::stream! {
                yield Ok::<_, std::io::Error>(bytes::Bytes::from_static(A.as_bytes()));
                tokio::time::sleep(Duration::from_millis(150)).await;
                yield Ok(bytes::Bytes::from_static(B.as_bytes()));
            };
            axum::response::Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(s)).unwrap()
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let gw = start_full(cfg_all(), None, None, Some(base)).await;
    let (_user, tok, _guard) = end_world(&gw, "t-end").await;
    let resp = llm_request(&gw, "/v1/messages", &tok, &json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.text().await.unwrap(), format!("{A}{B}"), "including the unterminated final event, flushed at the clean end");
}

/// A stream cut counts in `kubeclaw_gateway_stream_cuts_total`, frees the route permit, and the next call gets through.
#[tokio::test]
async fn a_cut_stream_is_counted_and_releases_its_permit() {
    let base = slow_upstream("/anthropic/v1/messages", Some(MSG_FIRST), Duration::from_secs(3600), "").await;
    let gw = start_full(cfg_all(), Some(1), None, Some(base)).await;
    let (_user, tok, guard) = end_world(&gw, "t-end").await;
    let series = r#"kubeclaw_gateway_stream_cuts_total{route="messages",outcome="turn_ended"}"#;
    let before = metric_value(series);
    let mut resp = llm_request(&gw, "/v1/messages", &tok, &json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.unwrap().unwrap().unwrap();
    // The single permit is held while the stream is open.
    let during = llm_request(&gw, "/v1/messages", &tok, &body()).send().await.unwrap();
    assert_eq!(during.status().as_u16(), 429);
    drop(guard);
    read_cut_stream(resp).await;
    assert_eq!(metric_value(series) - before, 1.0);
    // A fresh turn's call (refused for its model, past the permit) is no longer 429.
    let (_u2, tok2, _g2) = {
        let g = gw.live.register("t-next", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
        let user: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'u'"#).fetch_one(&gw.pool).await.unwrap();
        (user, mint(&gw, &turn_claims(user, "capability:rag", "t-next", "chan")), g)
    };
    let mut status = 429;
    for _ in 0..40 {
        status = llm_request(&gw, "/v1/messages", &tok2, &json!({"model": "evil", "max_tokens": 1, "messages": []})).send().await.unwrap().status().as_u16();
        if status != 429 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, 400, "the permit was released by the cut");
}

/// Task mode cuts a stream too: the terminal event says `task ended`.
#[tokio::test]
async fn a_task_mode_stream_is_cut_with_the_task_ended_event() {
    let base = slow_upstream("/anthropic/v1/messages", Some(MSG_FIRST), Duration::from_secs(3600), "").await;
    let gw = start_full_poll(cfg_all(), None, None, Some(base), Some(Duration::from_millis(100))).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "t-1").await;
    let tok = task_token(&gw, user, id);
    let series = r#"kubeclaw_gateway_stream_cuts_total{route="messages",outcome="task_ended"}"#;
    let before = metric_value(series);
    let mut resp = llm_request(&gw, "/v1/messages", &tok, &json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    tokio::time::timeout(Duration::from_secs(5), resp.chunk()).await.unwrap().unwrap().unwrap();
    kubeclaw_store::task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user)).await.unwrap();
    let rest = read_cut_stream(resp).await;
    assert!(rest.starts_with("event: error\n") && rest.contains("\"message\":\"task ended\""), "{rest:?}");
    assert_eq!(metric_value(series) - before, 1.0);
}

/// Task mode: the first poll is one period in, then the end is seen within one period; the call answers `task_ended`.
#[tokio::test]
async fn a_task_mode_llm_call_is_cut_within_one_poll_interval_of_the_task_ending() {
    let base = slow_upstream("/anthropic/v1/messages", None, Duration::from_secs(3600), "{}").await;
    let poll = Duration::from_millis(700);
    let gw = start_full_poll(cfg_all(), None, None, Some(base), Some(poll)).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "t-1").await;
    let tok = task_token(&gw, user, id);
    let before = request_outcomes("messages", "task_ended");
    let started = std::time::Instant::now();
    let call = tokio::spawn({
        let req = llm_request(&gw, "/v1/messages", &tok, &body());
        async move { req.send().await.unwrap() }
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    kubeclaw_store::task::admin_cancel_task(&gw.pool, id, kubeclaw_store::PrincipalId(user)).await.unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(5), call).await.expect("cut within a poll interval").unwrap();
    let took = started.elapsed();
    assert_eq!(resp.status().as_u16(), 401);
    assert!(resp.text().await.unwrap().contains("task_ended"));
    assert!(took >= Duration::from_millis(600), "the first poll is one period in, not at once: {took:?}");
    assert!(took < Duration::from_millis(700 * 2 + 500), "{took:?}");
    assert_eq!(request_outcomes("messages", "task_ended") - before, 1.0);
}

/// Service mode has nothing to watch: a slow call is never cut.
#[tokio::test]
async fn a_service_mode_llm_call_is_never_cut() {
    const ANSWER: &str = r#"{"id":"msg_1","type":"message","usage":{"input_tokens":7,"output_tokens":3}}"#;
    let base = slow_upstream("/anthropic/v1/messages", None, Duration::from_millis(500), ANSWER).await;
    let gw = start_full_poll(cfg_all(), None, None, Some(base), Some(Duration::from_millis(50))).await;
    let (_svc, tok) = rag_with_llm(&gw).await;
    let resp = llm_request(&gw, "/v1/messages", &tok, &body()).send().await.unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.unwrap(), ANSWER);
}

// ---------- C11 D9: refusal audit rows are rate-limited ----------

async fn refusal_rows(pool: &PgPool, principal: Uuid, reason_prefix: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE $2")
        .bind(principal).bind(format!("{reason_prefix}%")).fetch_one(pool).await.unwrap()
}

fn suppressed(reason: &str) -> f64 {
    metric_value(&format!(r#"kubeclaw_gateway_audit_suppressed_total{{reason="{reason}"}}"#))
}

/// Same (code, via, principal, resource) inside the window: one row, the rest counted, and every refusal still answers with its own reason.
/// A different principal or resource is a different key and writes its own row.
#[tokio::test]
async fn d9_repeated_refusals_write_one_row_per_key_and_count_the_suppressed_ones() {
    let gw = start(cfg_all(), None).await;
    let a = insert_user(&gw.pool, "svc:a", "service").await;
    let b = insert_user(&gw.pool, "svc:b", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    for u in [a, b] {
        grant(&gw.pool, "user", &u.to_string(), "llm:messages").await;
        grant(&gw.pool, "user", &u.to_string(), "llm:embeddings").await;
    }
    let deep = |u: Uuid| {
        let mut c = service_claims(u, "capability:rag", 0);
        c.depth = 4;
        mint(&gw, &c)
    };
    let (ta, tb) = (deep(a), deep(b));
    let before = suppressed("depth_exceeded");
    for n in 0..4 {
        let (s, v) = post_tok(&gw, &ta, &body()).await;
        assert_eq!(s, 403, "{n}: {v}");
        assert!(msg(&v).starts_with("depth_exceeded"), "a suppressed refusal keeps its own reason: {v}");
    }
    assert_eq!(refusal_rows(&gw.pool, a, "depth_exceeded").await, 1, "one row for the key");
    assert!(suppressed("depth_exceeded") - before >= 3.0, "three suppressed rows are counted");
    // Another principal, same code/via/resource.
    assert_eq!(post_tok(&gw, &tb, &body()).await.0, 403);
    assert_eq!(refusal_rows(&gw.pool, b, "depth_exceeded").await, 1, "a different principal is not hidden");
    // Another resource, same principal.
    let (s, _) = post_emb_tok(&gw, &ta, &emb_body()).await;
    assert_eq!(s, 403);
    assert_eq!(refusal_rows(&gw.pool, a, "depth_exceeded").await, 2, "a different resource is not hidden");
    let resources: i64 = sqlx::query_scalar("SELECT count(DISTINCT resource) FROM authz_audit WHERE principal = $1 AND reason LIKE 'depth_exceeded%'")
        .bind(a).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(resources, 2);
}

/// The security-relevant codes write every time.
#[tokio::test]
async fn d9_the_never_limited_codes_always_write() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    let human = insert_user(&gw.pool, "h", "human").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    for u in [svc, human] {
        grant(&gw.pool, "user", &u.to_string(), "llm:messages").await;
    }
    // wrong_kind: a service token whose sub is a human row.
    let wk = mint(&gw, &service_claims(human, "capability:rag", 0));
    for _ in 0..3 {
        let (s, v) = post_tok(&gw, &wk, &body()).await;
        assert_eq!(s, 403);
        assert!(msg(&v).starts_with("wrong_kind"), "{v}");
    }
    assert_eq!(refusal_rows(&gw.pool, human, "wrong_kind").await, 3);
    // principal_disabled.
    let tok = mint(&gw, &service_claims(svc, "capability:rag", 0));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(svc).execute(&gw.pool).await.unwrap();
    for _ in 0..3 {
        let (s, v) = post_tok(&gw, &tok, &body()).await;
        assert_eq!(s, 403);
        assert!(msg(&v).starts_with("principal_disabled"), "{v}");
    }
    assert_eq!(refusal_rows(&gw.pool, svc, "principal_disabled").await, 3);
    // token_revoked: a stale epoch, repeated.
    sqlx::query(r#"UPDATE "user" SET status = 'active', token_epoch = 1 WHERE id = $1"#).bind(svc).execute(&gw.pool).await.unwrap();
    for _ in 0..3 {
        let (s, v) = post_tok(&gw, &tok, &body()).await;
        assert_eq!(s, 401, "{v}");
        assert!(msg(&v).starts_with("token_revoked"), "{v}");
    }
    assert_eq!(refusal_rows(&gw.pool, svc, "token_revoked").await, 3);
}

/// `/mcp`: invalid_token (a run of another principal), outside_run_scope and outside_key_scope are never suppressed either.
#[tokio::test]
async fn d9_the_never_limited_mcp_codes_always_write() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send", "list"]);
    let (gw, _rec) = start_mcp(cfg(), rec).await;
    let (user, _) = tool_world(&gw).await;
    let _g = register_turn(&gw);
    // outside_run_scope.
    let (run, tok) = scoped_run(&gw, user, "general", &["mail__list"], None, None).await;
    for _ in 0..3 {
        let (s, v) = call(&gw, &tok, "mail__send").await;
        assert_eq!((s, msg_code(&v).as_str()), (403, "outside_run_scope"), "{v}");
    }
    assert_eq!(run_audit_rows(&gw.pool, run, "deny", "outside_run_scope").await, 3);
    // invalid_token: the token's run belongs to another principal.
    let other = insert_user(&gw.pool, "other", "human").await;
    let (orun, _) = scoped_run(&gw, other, "general", &["mail__send"], None, None).await;
    let mut claims = turn_claims(user, "capability:summarise", "t1", "chan");
    claims.agent_run = Some(orun.to_string());
    let bad = mint(&gw, &claims);
    for _ in 0..3 {
        let (s, v) = call(&gw, &bad, "mail__send").await;
        assert_eq!((s, msg_code(&v).as_str()), (401, "invalid_token"), "{v}");
    }
    assert_eq!(run_audit_rows(&gw.pool, orun, "deny", "invalid_token").await, 3);
    // outside_key_scope.
    let key = match kubeclaw_store::api_key::create_scoped(&gw.pool, user, "scoped", None, &["mail__list".to_string()]).await.unwrap() {
        kubeclaw_store::api_key::CreateOutcome::Created { row, .. } => row.id,
        _ => panic!("key"),
    };
    let (krun, ktok) = scoped_run(&gw, user, kubeclaw_store::agent_run::TOOL_CALL_PROFILE, &[], None, Some(key)).await;
    sqlx::query("DELETE FROM admin_api_key WHERE id = $1").bind(key).execute(&gw.pool).await.unwrap();
    for _ in 0..3 {
        let (s, v) = call(&gw, &ktok, "mail__list").await;
        assert_eq!((s, msg_code(&v).as_str()), (403, "outside_key_scope"), "{v}");
    }
    assert_eq!(run_audit_rows(&gw.pool, krun, "deny", "outside_key_scope").await, 3);
}

/// A failed first write releases the slot: the request is a 500, and the next refusal writes its row.
#[tokio::test]
async fn d9_a_failed_write_releases_the_slot_and_the_next_refusal_writes() {
    let gw = start(cfg(), None).await;
    let svc = insert_user(&gw.pool, "svc:rag", "service").await;
    insert_capability(&gw.pool, "rag", json!({"llm": true})).await;
    grant(&gw.pool, "user", &svc.to_string(), "llm:messages").await;
    let mut deep = service_claims(svc, "capability:rag", 0);
    deep.depth = 4;
    let tok = mint(&gw, &deep);
    sqlx::query("ALTER TABLE authz_audit RENAME TO authz_audit_gone").execute(&gw.pool).await.unwrap();
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    sqlx::query("ALTER TABLE authz_audit_gone RENAME TO authz_audit").execute(&gw.pool).await.unwrap();
    assert_eq!(s, 500, "{v}");
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert_eq!(s, 403, "{v}");
    assert_eq!(refusal_rows(&gw.pool, svc, "depth_exceeded").await, 1, "the slot was released, so this refusal wrote");
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, 403);
    assert_eq!(refusal_rows(&gw.pool, svc, "depth_exceeded").await, 1, "and now it limits");
}

/// `/mcp`: the tool exits go through the same limiter; a different tool resource is a different key.
#[tokio::test]
async fn d9_mcp_tool_exits_are_limited_per_resource() {
    let (gw, _rec) = start_mcp(cfg(), Recorder::generic()).await;
    let (svc, tok) = mcp_world(&gw, &["echo", "other"], &[("echo", json!({})), ("other", json!({}))], &["echo", "other"]).await;
    for _ in 0..3 {
        let (s, v) = call(&gw, &tok, "echo__kubeclaw/on_turn_pre").await;
        assert_eq!(s, 403, "{v}");
        assert!(msg(&v).starts_with("hook_not_callable"), "{v}");
    }
    assert_eq!(refusal_rows(&gw.pool, svc, "hook_not_callable").await, 1);
    let (s, _) = call(&gw, &tok, "other__kubeclaw/on_turn_pre").await;
    assert_eq!(s, 403);
    assert_eq!(refusal_rows(&gw.pool, svc, "hook_not_callable").await, 2);
}

// ---------- C11 D12: the service-mode call rate window ----------

fn cfg_rate(limit: u32) -> GatewayConfig {
    GatewayConfig { max_service_calls_per_minute: limit, ..cfg_all() }
}

/// A service principal `svc:<cap>` whose capability `<cap>` declares every charged call kind plus `echo`, granted all of them. Returns
/// the principal and its service token (via `capability:<cap>`).
async fn rate_world(gw: &Gw, cap: &str, sub: Uuid) -> String {
    insert_capability(
        &gw.pool,
        cap,
        json!({"llm": true, "embeddings": true, "chat": true, "capabilities": ["echo"]}),
    )
    .await;
    mint(gw, &service_claims(sub, &format!("capability:{cap}"), 0))
}

async fn rate_principal(gw: &Gw, name: &str) -> Uuid {
    let svc = insert_user(&gw.pool, name, "service").await;
    for r in ["llm:messages", "llm:embeddings", "llm:chat", "capability:echo"] {
        grant(&gw.pool, "user", &svc.to_string(), r).await;
    }
    svc
}

fn is_service_budget(s: u16, v: &Value) -> bool {
    s == 429 && code_of(v) == "service_budget_exceeded" || s == 429 && msg(v).starts_with("service_budget_exceeded")
}

/// The boundary: the Nth call passes, the N+1th is 429 `service_budget_exceeded` with a Retry-After inside the window, in the
/// Anthropic envelope on `/mcp` and `/v1/messages` and the OpenAI one on embeddings and chat.
#[tokio::test]
async fn service_calls_over_the_window_limit_are_429_with_retry_after_in_every_envelope() {
    let (gw, _rec) = start_mcp(cfg_rate(2), Recorder::generic()).await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    let svc = rate_principal(&gw, "svc:summarise").await;
    let tok = rate_world(&gw, "summarise", svc).await;
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 200);
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 200);
    // /mcp: the HTTP 429 carries the fixed text
    let resp = reqwest::Client::new()
        .post(format!("http://{}/mcp", gw.addr))
        .header("x-kubeclaw-delegation", &tok)
        .json(&json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "echo__a", "arguments": {}}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 429);
    let retry: u64 = resp.headers().get("retry-after").unwrap().to_str().unwrap().parse().unwrap();
    assert!((1..=60).contains(&retry), "Retry-After is the seconds left in the 60 s window: {retry}");
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["type"], "error", "{v}");
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(
        msg(&v),
        "service_budget_exceeded: the capability's service call rate is exhausted"
    );
    // /v1/messages: Anthropic shape
    let (s, v, h) = post(&gw, &[("x-api-key", &tok)], &body()).await;
    assert!(is_service_budget(s, &v), "{s} {v}");
    assert_eq!(v["type"], "error");
    assert!(h.get("retry-after").is_some());
    // embeddings and chat: OpenAI shape
    for op in [&EMB_OP, &CHAT_OP] {
        let (s, v, h) = post_op(&gw, op, &[("x-api-key", &tok)], &(op.body)()).await;
        assert_eq!((s, code_of(&v).as_str()), (429, "service_budget_exceeded"), "{}: {v}", op.name);
        assert_eq!(v["error"]["type"], "rate_limit_error");
        assert!(v.get("type").is_none(), "no Anthropic envelope");
        let retry: u64 = h.get("retry-after").unwrap().to_str().unwrap().parse().unwrap();
        assert!((1..=60).contains(&retry), "{retry}");
    }
}

/// LLM, embeddings, chat and `/mcp` `tools/call` share ONE window; `tools/list` is not counted; a refused call is not counted
/// (so the window stays full, never over).
#[tokio::test]
async fn every_charged_service_call_kind_shares_one_window_and_tools_list_is_free() {
    let (gw, _rec) = start_mcp(cfg_rate(4), Recorder::generic()).await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    let svc = rate_principal(&gw, "svc:summarise").await;
    let tok = rate_world(&gw, "summarise", svc).await;
    for _ in 0..6 {
        let (s, v) = rpc(&gw, &tok, "tools/list", json!({})).await;
        assert_eq!(s, 200, "tools/list is never counted: {v}");
    }
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert!(!is_service_budget(s, &v), "messages is call 1: {s} {v}");
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_ne!(code_of(&v), "service_budget_exceeded", "embeddings is call 2: {s} {v}");
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_ne!(code_of(&v), "service_budget_exceeded", "chat is call 3: {s} {v}");
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 200, "the tools/call is call 4");
    // the window is full: every kind is refused, tools/list still is not
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert!(is_service_budget(s, &v), "{s} {v}");
    let (s, v) = post_emb_tok(&gw, &tok, &emb_body()).await;
    assert_eq!((s, code_of(&v).as_str()), (429, "service_budget_exceeded"), "{v}");
    let (s, v) = post_op_tok(&gw, &CHAT_OP, &tok).await;
    assert_eq!((s, code_of(&v).as_str()), (429, "service_budget_exceeded"), "{v}");
    assert_eq!(call(&gw, &tok, "echo__a").await.0, 429);
    assert_eq!(rpc(&gw, &tok, "tools/list", json!({})).await.0, 200, "tools/list is not charged");
}

/// One window per (`sub`, `via`): another via of the same sub, and another sub of the same via, are unaffected.
#[tokio::test]
async fn the_service_window_is_per_sub_and_via() {
    let (gw, _rec) = start_mcp(cfg_rate(1), Recorder::generic()).await;
    insert_capability(&gw.pool, "echo", json!({})).await;
    let a = rate_principal(&gw, "svc:summarise").await;
    let b = rate_principal(&gw, "svc:other").await;
    let a_summarise = rate_world(&gw, "summarise", a).await;
    let a_other = mint(&gw, &service_claims(a, "capability:other", 0));
    insert_capability(&gw.pool, "other", json!({"llm": true, "embeddings": true, "chat": true, "capabilities": ["echo"]})).await;
    let b_summarise = mint(&gw, &service_claims(b, "capability:summarise", 0));
    assert_eq!(call(&gw, &a_summarise, "echo__a").await.0, 200);
    assert_eq!(call(&gw, &a_summarise, "echo__a").await.0, 429, "(a, summarise) is spent");
    assert_eq!(call(&gw, &a_other, "echo__a").await.0, 200, "same sub, another via");
    assert_eq!(call(&gw, &b_summarise, "echo__a").await.0, 200, "same via, another sub");
    assert_eq!(call(&gw, &a_other, "echo__a").await.0, 429);
    assert_eq!(call(&gw, &b_summarise, "echo__a").await.0, 429);
}

/// Turn-mode calls are never counted by the service window (they have their own nested budget).
#[tokio::test]
async fn turn_mode_calls_are_not_counted_by_the_service_window() {
    let gw = start(GatewayConfig { max_service_calls_per_minute: 1, ..cfg() }, None).await;
    let (_user, turn_tok) = turn_world(&gw, "oidc_jwt", json!({"llm": true}), &["llm:messages"]).await;
    for n in 1..=4 {
        assert_eq!(post_tok(&gw, &turn_tok, &body()).await.0, PASSED, "turn-mode call {n}");
    }
}

/// Task-mode calls are never counted either (the per-task budget governs them).
#[tokio::test]
async fn task_mode_calls_are_not_counted_by_the_service_window() {
    let gw = start(GatewayConfig { max_service_calls_per_minute: 1, ..cfg() }, None).await;
    let user = task_user(&gw, json!({"llm": true}), &["llm:messages"]).await;
    let id = new_task(&gw, user, "d12").await;
    let tok = task_token(&gw, user, id);
    for n in 1..=4 {
        assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED, "task-mode call {n}");
    }
}

/// The window admits first (limit 2), then the quota (1 token) refuses the second call with its own `quota_exceeded`, and the third is the window's.
#[tokio::test]
async fn the_service_window_runs_before_the_quota_which_still_applies() {
    let gw = start(GatewayConfig { max_service_calls_per_minute: 2, ..cfg() }, None).await;
    let (svc, tok) = rag_with_llm(&gw).await;
    kubeclaw_coordinator::quota::ensure_principal_bucket(
        &gw.pool,
        svc,
        kubeclaw_coordinator::quota::QuotaKind::LlmCall,
        1.0,
        0.0,
    )
    .await
    .unwrap();
    assert_eq!(post_tok(&gw, &tok, &body()).await.0, PASSED);
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert!(s == 429 && msg(&v).starts_with("quota_exceeded"), "the window (2) admitted it, the quota (1) refused: {s} {v}");
    let (s, v) = post_tok(&gw, &tok, &body()).await;
    assert!(is_service_budget(s, &v), "{s} {v}");
}

/// HA-D11 rule 0b: a turn whose lease clock went stale (renewals stopped) is refused at the gateway's mode check, before quota or audit.
#[tokio::test]
async fn a_stale_clock_makes_admission_refuse_a_gateway_turn_call() {
    let rec = Recorder::default().with_tools(&ep("mail"), &["send"]);
    let (gw, rec) = start_mcp_clock(cfg(), rec, McpOpts { deadline: None, max_in_flight: None, health: None, task_poll: None, scan_budget: None, clock_allowed: Some(Duration::from_millis(200)), tool_max: None }).await;
    let _g = gw.live.register("t1", kubeclaw_store::PrincipalId(uuid::Uuid::nil()), 0, 4).unwrap();
    let (user, tok) = tool_world(&gw).await;
    gw.live.lease_clock().confirm(tokio::time::Instant::now());
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, is_error_text(&v)), (200, None), "positive control: a fresh clock admits: {v}");
    let after_ok = quota_tokens(&gw.pool, user).await;
    let audits = |pool: PgPool| async move {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE principal = $1").bind(user).fetch_one(&pool).await.unwrap()
    };
    let audit_before = audits(gw.pool.clone()).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let (s, v) = call(&gw, &tok, "mail__send").await;
    assert_eq!((s, msg_code(&v).as_str()), (401, "turn_ended"), "{v}");
    assert_eq!(rec.calls().len(), 1, "only the first call was dialled");
    assert_eq!(quota_tokens(&gw.pool, user).await, after_ok, "no quota consumed");
    // Only the refusal itself is audited (the F1 step-5 deny row); the call's own invoke row is behind the step.
    assert_eq!(audits(gw.pool.clone()).await - audit_before, 1, "one audit row: the refusal");
    let denies: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND verdict = 'deny' AND reason LIKE 'turn_ended%'")
        .bind(user).fetch_one(&gw.pool).await.unwrap();
    assert_eq!(denies, 1, "the new row is the turn_ended deny");
}

// ---- long-running tools: the nested call's own timeout ---------------------------------------------------------------------------------

/// A gateway with a 300 ms client default and a 3 s request deadline, whose callee `echo` answers after `delay`; `declared` is the
/// seconds of `tool_timeouts.x` (none: nothing declared).
async fn nested_timeout_world(delay: Duration, declared: Option<u32>) -> (Gw, Arc<Recorder>, String) {
    nested_world_max(delay, declared, None).await
}

/// `nested_timeout_world` with the operator ceiling set to `max`.
async fn nested_world_max(delay: Duration, declared: Option<u32>, max: Option<Duration>) -> (Gw, Arc<Recorder>, String) {
    let rec = Recorder { generic: true, call_delay: delay, default_timeout: Some(Duration::from_millis(300)), ..Default::default() };
    let opts = McpOpts { deadline: Some(Duration::from_secs(3)), max_in_flight: None, health: None, task_poll: None, scan_budget: None, clock_allowed: None, tool_max: max };
    let (gw, rec) = start_mcp_clock(cfg(), rec, opts).await;
    let (_svc, tok) = mcp_world(&gw, &["echo"], &[("echo", json!({}))], &["echo"]).await;
    if let Some(s) = declared {
        sqlx::query("UPDATE capability_manifest SET tool_timeouts = $1 WHERE name = 'echo'")
            .bind(json!({"x": s}))
            .execute(&gw.pool)
            .await
            .unwrap();
    }
    (gw, rec, tok)
}

/// LT9: a tool that declares a longer timeout than the request deadline lengthens the deadline and is not cut by the client.
#[tokio::test]
async fn gateway_nested_extended_call_stretches_the_deadline() {
    let (gw, rec, tok) = nested_timeout_world(Duration::from_millis(3800), Some(8)).await;
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], json!(false), "the call outlived the base deadline and the client default: {v}");
    assert_eq!(rec.calls()[0].call_ctx.call_timeout, Some(Duration::from_secs(8)), "the per-request timeout travels with the call");
}

/// LT9: without a declared value the call keeps the client's default timeout (300 ms here, far below the 3 s request deadline), which
/// cuts an answer that would have fit the request deadline; nothing is stretched.
#[tokio::test]
async fn gateway_nested_call_without_value_keeps_the_client_default() {
    let (gw, rec, tok) = nested_timeout_world(Duration::from_millis(2600), None).await;
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], json!(true), "{v}");
    assert!(v.to_string().contains("the capability did not answer in time"), "{v}");
    assert_eq!(rec.calls()[0].call_ctx.call_timeout, Some(Duration::from_millis(300)));
}

/// LT9: an extended call that does time out is counted `extended="true"`.
#[tokio::test]
async fn gateway_nested_extended_call_counts_the_timeout() {
    let ext = r#"kubeclaw_capability_call_timeouts_total{capability="echo",extended="true"}"#;
    let plain = r#"kubeclaw_capability_call_timeouts_total{capability="echo",extended="false"}"#;
    let (gw, _rec, tok) = nested_timeout_world(Duration::from_secs(30), Some(1)).await;
    // read after the world is up: it holds the log lock that serialises this binary's tests
    let (e0, p0) = (metric_value(ext), metric_value(plain));
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    assert!(v.to_string().contains("the capability did not answer in time"), "{v}");
    assert_eq!(metric_value(ext) - e0, 1.0);
    assert_eq!(metric_value(plain) - p0, 0.0);
}

/// LT7/LT9: a declared value above the operator ceiling is clamped at the gateway (and the clamped call is not an extended one).
#[tokio::test]
async fn gateway_nested_call_clamps_a_declared_value_to_the_ceiling() {
    let (gw, rec, tok) = nested_world_max(Duration::from_millis(100), Some(3000), Some(Duration::from_secs(5))).await;
    let (s, v) = call(&gw, &tok, "echo__x").await;
    assert_eq!(s, 200, "{v}");
    assert_eq!(v["result"]["isError"], json!(false), "{v}");
    assert_eq!(rec.calls()[0].call_ctx.call_timeout, Some(Duration::from_secs(5)), "clamped to the ceiling, not the declared 3000 s");
}
