//! Task budgets at the gateway (docs/specs/2026-12-26-v2-task-budgets.md TQ16 to TQ19): a delegation that carries a `tree` claim may
//! call a model only while its tree is under its ceiling. The check runs after admission and before the usage reservation and before
//! anything goes upstream, on the one operation path (messages, chat, embeddings); the usage recorder counts the call on the root row.
//! A call without a `tree` never reads the row. Real Postgres and a wiremock upstream.
mod common;

use common::insert_channel;
use kubeclaw_broker::{DelegationClaims, DelegationMode, KeyRing};
use kubeclaw_coordinator::gateway::{
    router, ChatConfig, EmbeddingsConfig, GatewayConfig, GatewayState,
};
use kubeclaw_coordinator::turn::live::LiveTurns;
use kubeclaw_coordinator::usage::{ModelPrices, UsageSettings};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;
use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

/// The refusal counters are process-global: every test of this binary holds this lock for its whole run.
static COUNTERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const MODEL: &str = "test-model";
/// input 1, output 2, cache write 0.5, cache read 0.1 micro-USD per token.
const PRICES: &str = "test-model=1,2,0.5,0.1;test-chat=3,4,0,0;test-embed=0.5,0,0,0";
/// The tokens one `MSG_JSON` call spends (7 + 2 + 3 + 4), and its cost in micro-USD.
const MSG_TOKENS: i64 = 16;
const MSG_COST: i64 = 16;

fn settings(prices: &str) -> Arc<UsageSettings> {
    Arc::new(UsageSettings {
        prices: ModelPrices::parse(prices).unwrap(),
        deployment_models: vec![],
    })
}

const CHAT_MODEL: &str = "test-chat";
const EMB_MODEL: &str = "test-embed";

struct Gw {
    _counters: tokio::sync::MutexGuard<'static, ()>,
    addr: std::net::SocketAddr,
    pool: PgPool,
    ring: KeyRing,
    live: Arc<LiveTurns>,
    upstream: MockServer,
    state: Arc<GatewayState>,
    _g: kubeclaw_test_support::Guard,
}

impl Gw {
    /// Mints `c`; a turn-mode delegation is bound to a call opened on its live turn, as the coordinator's mint sites do.
    fn mint(&self, mut c: DelegationClaims) -> String {
        common::bind_call(&self.live, &mut c);
        self.ring
            .mint_delegation(&c, Duration::from_secs(120))
            .unwrap()
    }
}

fn gw_cfg() -> GatewayConfig {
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
        embeddings: Some(EmbeddingsConfig {
            upstream: "embeddings".into(),
            path: "/v1/embeddings".into(),
            models: vec![EMB_MODEL.into()],
            max_response_bytes: 8 << 20,
        }),
        chat: Some(ChatConfig {
            upstream: "chat".into(),
            path: "/v1/chat/completions".into(),
            models: vec![CHAT_MODEL.into()],
            max_response_bytes: 8 << 20,
        }),
    }
}

async fn gateway(prices: &str) -> Gw {
    gateway_on(prices, None).await
}

/// `gateway` with the upstream base URL overridden (a custom upstream server instead of the wiremock one).
async fn gateway_on(prices: &str, base: Option<String>) -> Gw {
    let counters = COUNTERS.lock().await;
    let upstream = MockServer::start().await;
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let ring = KeyRing::generate("k1");
    let live = Arc::new(LiveTurns::default());
    let state = GatewayState::try_new(
        pool.clone(),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        Some(ring.clone()),
        live.clone(),
        gw_cfg(),
        &base.unwrap_or_else(|| upstream.uri()),
    )
    .unwrap()
    .with_usage(settings(prices));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(state);
    let app = router(state.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Gw {
        _counters: counters,
        addr,
        pool,
        ring,
        live,
        upstream,
        state,
        _g: g,
    }
}

async fn gw_user(pool: &PgPool, name: &str, kind: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username, kind) VALUES ($1, $2) RETURNING id"#)
        .bind(name)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn gw_grant(pool: &PgPool, subject_kind: &str, subject_id: &str, resource: &str) {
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

const RESOURCES: [&str; 3] = ["llm:messages", "llm:chat", "llm:embeddings"];

/// Channel `chan` and human `u` (both granted every LLM resource), capability `rag` using all three operations, a live turn `t1`.
/// Returns the user and its turn token (channel `chan`).
async fn turn_world(gw: &Gw) -> (Uuid, String) {
    insert_channel(&gw.pool, "chan").await;
    let u = gw_user(&gw.pool, "u", "human").await;
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ('rag', $1, 'http://rag:8080/mcp', '{}', '{}', $2)")
        .bind(format!("registry.example/rag@sha256:{}", "0".repeat(64)))
        .bind(json!({"llm": true, "chat": true, "embeddings": true}))
        .execute(&gw.pool)
        .await
        .unwrap();
    for r in RESOURCES {
        gw_grant(&gw.pool, "user", &u.to_string(), r).await;
        gw_grant(&gw.pool, "channel_instance", "chan", r).await;
    }
    std::mem::forget(
        gw.live
            .register("t1", PrincipalId(Uuid::nil()), 0, 4)
            .unwrap(),
    );
    let claims = DelegationClaims {
        tree: None,
        cid: Some(DelegationClaims::test_turn_cid()),
        agent_run: None,
        guard_hops: None,
        sub: u.to_string(),
        via: "capability:rag".into(),
        mode: DelegationMode::Turn,
        turn_id: Some("t1".into()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth: 1,
        epoch: None,
        task_id: None,
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    };
    (u, gw.mint(claims.clone()))
}

async fn mock(gw: &Gw, path: &str, status: u16, body: &str, content_type: &str) {
    Mock::given(matchers::method("POST"))
        .and(matchers::path(path))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body.to_string(), content_type))
        .mount(&gw.upstream)
        .await;
}

const MSG_PATH: &str = "/anthropic/v1/messages";
const CHAT_PATH: &str = "/chat/v1/chat/completions";
const EMB_PATH: &str = "/embeddings/v1/embeddings";
/// The tokens one `MSG_SSE` stream spends (11 + 6 + 5) and one `CHAT_SSE` stream spends (13 + 2).
const MSG_SSE_TOKENS: i64 = 22;
const CHAT_SSE_TOKENS: i64 = 15;
const MSG_JSON: &str = r#"{"id":"m","type":"message","usage":{"input_tokens":7,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4}}"#;
const MSG_SSE: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":11,\"cache_read_input_tokens\":6}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const MSG_SSE_NO_USAGE: &str = "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"a\"}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const CHAT_JSON: &str = r#"{"id":"c","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":9,"completion_tokens":3,"total_tokens":12}}"#;
const CHAT_SSE: &str = "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}],\"usage\":null}\n\n\
data: {\"id\":\"c1\",\"choices\":[],\"usage\":{\"prompt_tokens\":13,\"completion_tokens\":2,\"total_tokens\":15}}\n\n\
data: [DONE]\n\n";
const EMB_JSON: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.5],"index":0}],"model":"test-embed","usage":{"prompt_tokens":20,"total_tokens":20}}"#;

fn msg_body(stream: bool) -> Value {
    json!({"model": MODEL, "max_tokens": 10, "messages": [], "stream": stream})
}
fn chat_body(stream: bool) -> Value {
    let mut b = json!({"model": CHAT_MODEL, "max_tokens": 10, "messages": [{"role": "user", "content": "x"}]});
    if stream {
        b["stream"] = json!(true);
    }
    b
}
fn emb_body() -> Value {
    json!({"model": EMB_MODEL, "input": ["alpha"]})
}

async fn post(
    gw: &Gw,
    path: &str,
    token: &str,
    body: &Value,
) -> (u16, String, reqwest::header::HeaderMap) {
    let resp = reqwest::Client::new()
        .post(format!("http://{}{path}", gw.addr))
        .header("x-api-key", token)
        .json(body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    (status, resp.text().await.unwrap_or_default(), headers)
}

// ------------------------------------------------------------------------------------------------ the tests

const TOKENS_MSG: &str =
    "task_spend_exceeded: task budget reached (tokens); the task can make no more model calls";
const COST_MSG: &str =
    "task_spend_exceeded: task budget reached (cost); the task can make no more model calls";

/// The gateway, the human user `u`, capability `rag`, the live turn `t1`, and a running capability task `root` for that user. Returns the
/// user, the turn token (no `tree`) and the root task id.
async fn world(gw: &Gw) -> (Uuid, String, Uuid) {
    let (u, tok) = turn_world(gw).await;
    sqlx::query(r#"UPDATE "user" SET status = 'active' WHERE id = $1"#)
        .bind(u)
        .execute(&gw.pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (username, kind, status) VALUES ('svc:rag', 'service', 'active')"#,
    )
    .execute(&gw.pool)
    .await
    .unwrap();
    let root = common::create_task_row(
        &gw.pool,
        PrincipalId(u),
        "chan",
        "conv",
        "rag",
        "root",
        None,
    )
    .await
    .id
    .0;
    mock(gw, MSG_PATH, 200, MSG_JSON, "application/json").await;
    mock(gw, CHAT_PATH, 200, CHAT_JSON, "application/json").await;
    mock(gw, EMB_PATH, 200, EMB_JSON, "application/json").await;
    (u, tok, root)
}

fn claims(
    u: Uuid,
    mode: DelegationMode,
    tree: Option<Uuid>,
    depth: u8,
    task: Option<Uuid>,
) -> DelegationClaims {
    let turn = mode == DelegationMode::Turn;
    DelegationClaims {
        tree: tree.map(|t| t.to_string()),
        cid: turn.then(DelegationClaims::test_turn_cid),
        agent_run: None,
        guard_hops: None,
        sub: u.to_string(),
        via: "capability:rag".into(),
        mode,
        turn_id: turn.then(|| "t1".to_string()),
        channel_instance: Some("chan".into()),
        conversation_ref: Some("conv".into()),
        depth,
        epoch: (mode == DelegationMode::Task).then_some(0),
        task_id: task.map(|t| t.to_string()),
        scope: kubeclaw_broker::ScopeClaim::Unscoped,
    }
}

/// The capability task's own token: its task id is the tree.
fn task_token(gw: &Gw, u: Uuid, root: Uuid) -> String {
    gw.mint(claims(u, DelegationMode::Task, Some(root), 1, Some(root)))
}

async fn set_budget(
    gw: &Gw,
    root: Uuid,
    tokens: Option<i64>,
    cost: Option<i64>,
    spent_tokens: i64,
    spent_cost: i64,
) {
    sqlx::query("UPDATE task SET budget_tokens = $2, budget_cost_microusd = $3, spent_tokens = $4, spent_cost_microusd = $5 WHERE id = $1")
        .bind(root)
        .bind(tokens)
        .bind(cost)
        .bind(spent_tokens)
        .bind(spent_cost)
        .execute(&gw.pool)
        .await
        .unwrap();
}

async fn spent(gw: &Gw, root: Uuid) -> (i64, i64) {
    sqlx::query_as("SELECT spent_tokens, spent_cost_microusd FROM task WHERE id = $1")
        .bind(root)
        .fetch_one(&gw.pool)
        .await
        .unwrap()
}

/// The recorder runs when the response ends; wait for the counter to reach `tokens`.
async fn spent_reaches(gw: &Gw, root: Uuid, tokens: i64) -> (i64, i64) {
    for _ in 0..200 {
        let s = spent(gw, root).await;
        if s.0 >= tokens {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "the counter did not reach {tokens}: {:?}",
        spent(gw, root).await
    );
}

async fn message_of(text: &str) -> String {
    let v: Value = serde_json::from_str(text).unwrap();
    v["error"]["message"].as_str().unwrap().to_string()
}

async fn upstream_calls(gw: &Gw) -> usize {
    gw.upstream.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn gateway_messages_refuses_after_the_token_ceiling() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(100), None, 100 - 1, 0).await;
    let tok = task_token(&gw, u, root);
    // One token of room: the call passes and is counted.
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 200, "{text}");
    assert_eq!(upstream_calls(&gw).await, 1);
    let (tokens, _) = spent_reaches(&gw, root, 99 + MSG_TOKENS).await;
    assert_eq!(tokens, 99 + MSG_TOKENS, "the call is counted");
    // Now over the ceiling.
    let (s, text, h) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(message_of(&text).await, TOKENS_MSG);
    assert!(h.get("retry-after").is_none());
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["type"], "rate_limit_error");
    assert_eq!(
        upstream_calls(&gw).await,
        1,
        "the refused call went nowhere"
    );
    assert_eq!(
        gw.state
            .reservations
            .held(kubeclaw_store::usage::SubjectKind::User, "u")
            .tokens,
        0
    );
}

#[tokio::test]
async fn gateway_embeddings_refuses_after_the_cost_ceiling() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    // One embedding call costs 10 micro-USD: a ceiling of 15 with 9 spent passes once and refuses the next.
    set_budget(&gw, root, None, Some(15), 0, 9).await;
    let tok = task_token(&gw, u, root);
    let (s, text, _) = post(&gw, "/v1/embeddings", &tok, &emb_body()).await;
    assert_eq!(s, 200, "{text}");
    spent_reaches(&gw, root, 20).await;
    let (s, text, h) = post(&gw, "/v1/embeddings", &tok, &emb_body()).await;
    assert_eq!(s, 429, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["message"], COST_MSG);
    assert_eq!(v["error"]["code"], "task_spend_exceeded");
    assert!(h.get("retry-after").is_none());
    assert_eq!(upstream_calls(&gw).await, 1);
}

#[tokio::test]
async fn gateway_chat_refuses_after_the_ceiling() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(10), None, 0, 0).await;
    let tok = task_token(&gw, u, root);
    assert_eq!(
        post(&gw, "/v1/chat/completions", &tok, &chat_body(false))
            .await
            .0,
        200
    );
    spent_reaches(&gw, root, 12).await;
    let (s, text, _) = post(&gw, "/v1/chat/completions", &tok, &chat_body(false)).await;
    assert_eq!(s, 429, "{text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["error"]["code"], "task_spend_exceeded");
    assert_eq!(v["error"]["message"], TOKENS_MSG);
    assert_eq!(upstream_calls(&gw).await, 1);
}

#[tokio::test]
async fn a_tree_bearing_turn_and_task_token_always_check_and_count() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(1_000_000), None, 0, 0).await;
    let turn_tok = gw.mint(claims(u, DelegationMode::Turn, Some(root), 1, None));
    let task_tok = task_token(&gw, u, root);
    assert_eq!(
        post(&gw, "/v1/messages", &turn_tok, &msg_body(false))
            .await
            .0,
        200
    );
    spent_reaches(&gw, root, MSG_TOKENS).await;
    assert_eq!(
        post(&gw, "/v1/messages", &task_tok, &msg_body(false))
            .await
            .0,
        200
    );
    let s = spent_reaches(&gw, root, 2 * MSG_TOKENS).await;
    assert_eq!(
        s,
        (2 * MSG_TOKENS, 2 * MSG_COST),
        "both tokens count on the root row by the recorded amount"
    );
    // A tree that is not a task row is refused, never counted.
    let (st, text, _) = post(
        &gw,
        "/v1/messages",
        &gw.mint(claims(
            u,
            DelegationMode::Turn,
            Some(Uuid::new_v4()),
            1,
            None,
        )),
        &msg_body(false),
    )
    .await;
    assert_eq!(st, 503, "{text}");
}

#[tokio::test]
async fn the_gateway_check_precedes_reserve_budget() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(5), None, 5, 0).await;
    // The user's budget is also used up: whichever check ran first would name itself.
    kubeclaw_store::usage::put_budget(
        &gw.pool,
        &kubeclaw_store::usage::BudgetSubject::User("u".into()),
        kubeclaw_store::usage::Metric::Tokens,
        kubeclaw_store::usage::Period::Month,
        1,
    )
    .await
    .unwrap();
    kubeclaw_store::usage::record(
        &gw.pool,
        &kubeclaw_store::usage::Row {
            principal: u,
            channel_instance_id: None,
            conversation_id: None,
            turn_id: None,
            agent_run_id: None,
            source: kubeclaw_store::usage::Source::Gateway,
            via: None,
            model: MODEL.into(),
            input_tokens: 5,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 0,
            cost_microusd: Some(5),
        },
    )
    .await
    .unwrap();
    let tok = task_token(&gw, u, root);
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(
        message_of(&text).await,
        TOKENS_MSG,
        "the task refusal wins over the user budget"
    );
    assert_eq!(
        gw.state
            .reservations
            .held(kubeclaw_store::usage::SubjectKind::User, "u")
            .tokens,
        0
    );
    assert_eq!(upstream_calls(&gw).await, 0);
}

#[tokio::test]
async fn a_budgeted_tree_fails_closed_on_a_store_error_at_the_gateway() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(1_000_000), None, 0, 0).await;
    let plain = gw.mint(claims(u, DelegationMode::Turn, None, 1, None));
    let tree = gw.mint(claims(u, DelegationMode::Turn, Some(root), 1, None));
    sqlx::query("ALTER TABLE task RENAME COLUMN spent_tokens TO spent_tokens_old")
        .execute(&gw.pool)
        .await
        .unwrap();
    let before = upstream_calls(&gw).await;
    let (s, text, h) = post(&gw, "/v1/messages", &tree, &msg_body(false)).await;
    assert_eq!(s, 503, "{text}");
    assert_eq!(
        message_of(&text).await,
        "task_spend_unavailable: the task budget could not be checked; try again"
    );
    assert_eq!(h.get("retry-after").unwrap(), "1");
    assert_eq!(upstream_calls(&gw).await, before);
    // A call with no tree does not read the row and is served.
    assert_eq!(
        post(&gw, "/v1/messages", &plain, &msg_body(false)).await.0,
        200
    );
}

#[tokio::test]
async fn a_call_without_tree_never_reads_the_row() {
    let gw = gateway(PRICES).await;
    let (u, tok, root) = world(&gw).await;
    // Every budget column of the root is spent: a task token without a tree is still served.
    set_budget(&gw, root, Some(1), Some(1), 1, 1).await;
    let task = gw.mint(claims(u, DelegationMode::Task, None, 1, Some(root)));
    assert_eq!(
        post(&gw, "/v1/messages", &task, &msg_body(false)).await.0,
        200
    );
    // And with the columns renamed, a read would fail: a turn token without a tree never makes one.
    sqlx::query("ALTER TABLE task RENAME COLUMN budget_tokens TO budget_tokens_old")
        .execute(&gw.pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE task RENAME COLUMN spent_tokens TO spent_tokens_old")
        .execute(&gw.pool)
        .await
        .unwrap();
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
}

#[tokio::test]
async fn a_capability_call_from_a_run_carries_tree_and_is_bounded() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(10), None, 10, 0).await;
    // The Turn token a run's capability call receives: a turn-mode delegation at depth 1 that names the tree.
    let tok = gw.mint(claims(u, DelegationMode::Turn, Some(root), 1, None));
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(message_of(&text).await, TOKENS_MSG);
    assert_eq!(upstream_calls(&gw).await, 0);
}

#[tokio::test]
async fn a_background_tool_job_gateway_call_is_bounded() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(10), None, 10, 0).await;
    // The Task token of a background tool Job: the job's own task row is the tree root here (a one-task tree).
    let tok = gw.mint(claims(u, DelegationMode::Task, Some(root), 1, Some(root)));
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(upstream_calls(&gw).await, 0);
}

#[tokio::test]
async fn a_nested_callee_of_a_callee_is_bounded() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(10), None, 10, 0).await;
    // `mint_child` copies the tree: a callee's callee holds a depth-3 Task token with the same tree.
    let tok = gw.mint(claims(u, DelegationMode::Task, Some(root), 3, Some(root)));
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(upstream_calls(&gw).await, 0);
}

#[tokio::test]
async fn a_gateway_started_foreground_run_is_bounded() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(10), None, 10, 0).await;
    // A run started through the gateway carries the tree and its run id; its own model calls come back through this path.
    let mut c = claims(u, DelegationMode::Turn, Some(root), 1, None);
    c.agent_run = Some(Uuid::new_v4().to_string());
    let (s, text, _) = post(&gw, "/v1/messages", &gw.mint(c), &msg_body(false)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(message_of(&text).await, TOKENS_MSG);
    assert_eq!(upstream_calls(&gw).await, 0);
}

#[tokio::test]
async fn the_capabilitys_own_task_token_is_counted_with_no_run() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(1_000_000), None, 0, 0).await;
    let tok = task_token(&gw, u, root);
    assert_eq!(
        post(&gw, "/v1/messages", &tok, &msg_body(false)).await.0,
        200
    );
    let s = spent_reaches(&gw, root, MSG_TOKENS).await;
    assert_eq!(s.0, MSG_TOKENS);
    let run: Option<Uuid> = sqlx::query_scalar("SELECT agent_run_id FROM llm_usage")
        .fetch_one(&gw.pool)
        .await
        .unwrap();
    assert_eq!(run, None, "the capability's own call has no run");
}

#[tokio::test]
async fn streamed_calls_are_counted_on_the_root_and_an_unmeasured_stream_adds_nothing() {
    let gw = gateway(PRICES).await;
    let (u, _turn, root) = world(&gw).await;
    set_budget(&gw, root, Some(30), None, 0, 0).await;
    let tok = task_token(&gw, u, root);
    // A stream that ends with no usage block is served and adds nothing.
    gw.upstream.reset().await;
    mock(&gw, MSG_PATH, 200, MSG_SSE_NO_USAGE, "text/event-stream").await;
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(true)).await;
    assert_eq!(s, 200, "{text}");
    // A measured stream of each streaming operation is counted when it ends.
    gw.upstream.reset().await;
    mock(&gw, MSG_PATH, 200, MSG_SSE, "text/event-stream").await;
    mock(&gw, CHAT_PATH, 200, CHAT_SSE, "text/event-stream").await;
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(true)).await;
    assert_eq!(s, 200, "{text}");
    let (tokens, _) = spent_reaches(&gw, root, MSG_SSE_TOKENS).await;
    assert_eq!(
        tokens, MSG_SSE_TOKENS,
        "the measured stream is counted once; the unmeasured one added nothing"
    );
    let (s, text, _) = post(&gw, "/v1/chat/completions", &tok, &chat_body(true)).await;
    assert_eq!(s, 200, "{text}");
    let (tokens, _) = spent_reaches(&gw, root, MSG_SSE_TOKENS + CHAT_SSE_TOKENS).await;
    assert_eq!(tokens, MSG_SSE_TOKENS + CHAT_SSE_TOKENS);
    // The ceiling of 30 is crossed: the next stream is refused before it goes upstream.
    let before = upstream_calls(&gw).await;
    let (s, text, _) = post(&gw, "/v1/messages", &tok, &msg_body(true)).await;
    assert_eq!(s, 429, "{text}");
    assert_eq!(message_of(&text).await, TOKENS_MSG);
    assert_eq!(upstream_calls(&gw).await, before);
}
