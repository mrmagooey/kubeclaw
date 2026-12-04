//! Multiple LLM providers, cycle 7a (docs/specs/2026-12-02-v2-multi-llm.md sections 4, 5, 10): a turn, and an agent run, are routed to the
//! provider that owns their model, through the real `RoutingProvider` over one wiremock server that plays the broker.
//!
//! Cycle 7b adds fallback between models (spec [7b], errata E6-E11): the hop, the served model in the ledger, budgets, what a hop never
//! does, thinking stripped for another Anthropic-kind target, and the metric labels. The process-global metric counters are asserted
//! only under model and provider ids unique to one test.
//!
//! `model-a` is unrouted (the Anthropic provider); `routed-model` goes to the `openai_chat` provider on catalog entry `chat`.

mod common;

use base64::Engine;
use common::{
    grant_both, insert_channel, insert_tool, insert_user, rich_deps, turn_ctx, RecordingSink,
};
use kubeclaw_broker::KeyRing;
use kubeclaw_coordinator::jobs::{FakeJobRunner, JobResult};
use kubeclaw_coordinator::llm::router::build_routing_provider;
use kubeclaw_coordinator::llm::routing_config::LlmRouting;
use kubeclaw_coordinator::schedule::ListSchedulesBuiltin;
use kubeclaw_coordinator::turn::control::{AgentRunLimits, TurnControl};
use kubeclaw_coordinator::turn::{run_turn, TurnDeps, TURN_ERROR_MESSAGE};
use kubeclaw_coordinator::usage::{ModelPrices, UsageSettings};
use kubeclaw_coordinator::FakeCapability;
use kubeclaw_store::usage::{BudgetSubject, Metric, Period};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const CHAN: &str = "chan-route";
const ANTHROPIC_PATH: &str = "/anthropic/v1/messages";
const CHAT_PATH: &str = "/chat/v1/chat/completions";
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\r";

// ------------------------------------------------------------------------------------------------ scripted wire bodies

/// Answers each request with the next body, the last one repeating.
struct Seq(Mutex<VecDeque<String>>);

impl Respond for Seq {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let mut q = self.0.lock().unwrap();
        let body = if q.len() > 1 {
            q.pop_front().unwrap()
        } else {
            q.front().cloned().unwrap_or_default()
        };
        ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
    }
}

async fn mount(server: &MockServer, at: &str, bodies: Vec<String>) {
    Mock::given(method("POST"))
        .and(path(at))
        .respond_with(Seq(Mutex::new(bodies.into())))
        .mount(server)
        .await;
}

fn sse(event: &str, data: Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn anthropic_text(text: &str) -> String {
    [
        sse("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 7}}})),
        sse("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}})),
        sse("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 2}})),
    ]
    .concat()
}

fn anthropic_tool(id: &str, name: &str, args: &str) -> String {
    [
        sse("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 7}}})),
        sse(
            "content_block_start",
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "tool_use", "id": id, "name": name}}),
        ),
        sse(
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": args}}),
        ),
        sse("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
        sse("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}})),
    ]
    .concat()
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    )
}

fn usage_chunk(prompt: u64, completion: u64) -> String {
    format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({"choices": [], "usage": {"prompt_tokens": prompt, "completion_tokens": completion}})
    )
}

/// A tool call whose arguments arrive in two fragments, then the usage chunk.
fn chat_tool(
    id: &str,
    name: &str,
    frag_a: &str,
    frag_b: &str,
    prompt: u64,
    completion: u64,
) -> String {
    [
        chunk(json!({"tool_calls": [{"index": 0, "id": id, "type": "function", "function": {"name": name, "arguments": ""}}]}), None),
        chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": frag_a}}]}), None),
        chunk(json!({"tool_calls": [{"index": 0, "function": {"arguments": frag_b}}]}), None),
        chunk(json!({}), Some("tool_calls")),
        usage_chunk(prompt, completion),
    ]
    .concat()
}

fn chat_text(text: &str, prompt: u64, completion: u64) -> String {
    [
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some("stop")),
        usage_chunk(prompt, completion),
    ]
    .concat()
}

// ------------------------------------------------------------------------------------------------ the world

struct W {
    pool: PgPool,
    _g: kubeclaw_test_support::Guard,
    server: MockServer,
    deps: TurnDeps,
    sink: Arc<RecordingSink>,
    principal: PrincipalId,
}

fn routing(providers: &str) -> LlmRouting {
    LlmRouting::parse(
        Some(providers.as_ref()),
        Some("routed-model=openai".as_ref()),
    )
    .expect("routing")
}

fn page_jobs(result: Value) -> FakeJobRunner {
    FakeJobRunner::new(HashMap::from([(
        "http_get".to_string(),
        JobResult::Ok(result),
    )]))
}

fn text_result(t: &str) -> Value {
    json!({"content": [{"type": "text", "text": t}], "isError": false})
}

fn image_result() -> Value {
    let data = base64::engine::general_purpose::STANDARD.encode(PNG);
    json!({"content": [{"type": "image", "data": data, "mimeType": "image/png"}], "isError": false})
}

/// A user granted the built-in `list_schedules`, `run_agent` and the seeded `general` profile on [`CHAN`], with the registry tool
/// `http_get` answering `jobs`; the turn's model is `model`, routed through providers `providers`.
async fn world(model: &str, providers: &str, jobs: FakeJobRunner) -> W {
    world_with(routing(providers), model, jobs).await
}

/// `routing` with its fallbacks, from the three environment values.
fn routing_with(providers: &str, routes: &str, fallbacks: &str) -> LlmRouting {
    LlmRouting::parse(Some(providers.as_ref()), Some(routes.as_ref()))
        .expect("routing")
        .with_fallbacks(Some(fallbacks.as_ref()))
        .expect("fallbacks")
}

/// [`world`] over an explicit routing table.
async fn world_with(routing: LlmRouting, model: &str, jobs: FakeJobRunner) -> W {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    let server = MockServer::start().await;
    let principal = insert_user(&pool, "ann").await;
    insert_channel(&pool, CHAN).await;
    insert_tool(&pool, "http_get").await;
    for r in [
        "tool:kubeclaw/list_schedules",
        "tool:kubeclaw/run_agent",
        "tool:http_get",
        "agent:general",
    ] {
        grant_both(&pool, &principal, CHAN, r).await;
    }
    let llm = build_routing_provider(&routing, &server.uri(), &KeyRing::generate("k1"))
        .expect("provider");
    let sink = Arc::new(RecordingSink::default());
    let mut deps = rich_deps(
        pool.clone(),
        llm,
        Arc::new(FakeCapability::new(vec![], HashMap::new())),
        sink.clone(),
    );
    deps.jobs = Arc::new(jobs);
    deps.model = model.to_string();
    deps.default_system_prompt = Some("be brief".to_string());
    deps.builtins = vec![Arc::new(ListSchedulesBuiltin::new(pool.clone()))];
    W {
        pool,
        _g: g,
        server,
        deps,
        sink,
        principal,
    }
}

async fn say(w: &W) {
    let ctx = turn_ctx(&w.pool, w.principal, CHAN, "thread-1").await;
    tokio::time::timeout(
        Duration::from_secs(30),
        run_turn(&w.deps, ctx, Some("hi".to_string()), Vec::new()),
    )
    .await
    .expect("run_turn must not hang")
    .expect("run_turn");
}

/// The JSON bodies of the requests that reached `at`, in order.
async fn bodies(w: &W, at: &str) -> Vec<Value> {
    let reqs = w
        .server
        .received_requests()
        .await
        .expect("request recording");
    reqs.iter()
        .filter(|r| r.url.path() == at)
        .map(|r| serde_json::from_slice(&r.body).expect("json body"))
        .collect()
}

/// The ledger's `(model, source, input, output)` rows, waiting for the asynchronous write to reach `n` rows.
async fn ledger(pool: &PgPool, n: usize) -> Vec<(String, String, i64, i64)> {
    let mut rows = Vec::new();
    for _ in 0..100 {
        rows = sqlx::query_as(
            "SELECT model, source, input_tokens, output_tokens FROM llm_usage ORDER BY id",
        )
        .fetch_all(pool)
        .await
        .unwrap();
        if rows.len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    rows
}

fn tool_names(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["function"]["name"].as_str().expect("name").to_string())
        .collect()
}

// ------------------------------------------------------------------------------------------------ tests

#[tokio::test]
async fn a_turn_on_a_routed_model_goes_to_the_chat_provider_and_decodes_names() {
    let w = world(
        "routed-model",
        "openai=openai_chat:chat",
        page_jobs(text_result("x")),
    )
    .await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![
            chat_tool("call_1", "kubeclaw_list_schedules", "{", "}", 11, 4),
            chat_text("all clear", 20, 6),
        ],
    )
    .await;
    say(&w).await;

    let chat = bodies(&w, CHAT_PATH).await;
    assert_eq!(chat.len(), 2, "the tool call and the follow-up");
    assert!(
        bodies(&w, ANTHROPIC_PATH).await.is_empty(),
        "nothing reached the Anthropic path"
    );
    let first = &chat[0];
    assert_eq!(first["model"], "routed-model");
    assert_eq!(first["stream_options"]["include_usage"], true);
    assert_eq!(first["messages"][0]["role"], "system");
    let names = tool_names(first);
    let valid = |n: &String| {
        !n.is_empty()
            && n.len() <= 64
            && n.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    assert!(
        names.iter().all(valid),
        "every wire name matches the charset: {names:?}"
    );
    assert!(
        names.contains(&"kubeclaw_list_schedules".to_string()),
        "{names:?}"
    );

    // The decoded name ran the real tool: the stored assistant row names the registry spelling.
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT content::text FROM message WHERE role = 'assistant' ORDER BY id")
            .fetch_all(&w.pool)
            .await
            .unwrap();
    assert!(
        rows.iter().any(|r| r.0.contains("kubeclaw/list_schedules")),
        "{rows:?}"
    );

    // The follow-up replays the call under the wire name, answered by a tool message with the same id.
    let messages = chat[1]["messages"].as_array().unwrap();
    let assistant = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message");
    assert_eq!(
        assistant["tool_calls"][0]["function"]["name"],
        "kubeclaw_list_schedules"
    );
    let id = assistant["tool_calls"][0]["id"].as_str().unwrap();
    assert!(
        messages
            .iter()
            .any(|m| m["role"] == "tool" && m["tool_call_id"] == id),
        "{messages:?}"
    );

    assert_eq!(w.sink.last_end().text, "all clear");
    let rows = ledger(&w.pool, 2).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert!(
        rows.iter().all(|r| r.0 == "routed-model" && r.1 == "turn"),
        "{rows:?}"
    );
    assert_eq!(
        rows.iter()
            .map(|r| (r.2, r.3))
            .fold((0, 0), |a, r| (a.0 + r.0, a.1 + r.1)),
        (31, 10),
        "the scripted usage"
    );
}

#[tokio::test]
async fn an_unrouted_model_goes_to_the_anthropic_provider() {
    let w = world(
        "model-a",
        "openai=openai_chat:chat",
        page_jobs(text_result("x")),
    )
    .await;
    mount(
        &w.server,
        ANTHROPIC_PATH,
        vec![anthropic_text("from anthropic")],
    )
    .await;
    mount(&w.server, CHAT_PATH, vec![chat_text("from chat", 1, 1)]).await;
    say(&w).await;

    assert_eq!(bodies(&w, ANTHROPIC_PATH).await.len(), 1);
    assert!(
        bodies(&w, CHAT_PATH).await.is_empty(),
        "the chat provider was not reached"
    );
    assert_eq!(w.sink.last_end().text, "from anthropic");
    let rows = ledger(&w.pool, 1).await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.0.as_str(), r.1.as_str()))
            .collect::<Vec<_>>(),
        [("model-a", "turn")]
    );
}

#[tokio::test]
async fn a_run_whose_profile_model_is_routed_uses_the_chat_provider_while_the_parent_does_not() {
    let mut w = world(
        "model-a",
        "openai=openai_chat:chat",
        page_jobs(text_result("PAGE-BODY")),
    )
    .await;
    sqlx::query("UPDATE agent_profile SET model = 'routed-model', tools = '[\"http_get\"]'::jsonb WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    let limits = AgentRunLimits {
        allowed_models: vec!["routed-model".to_string()],
        ..AgentRunLimits::default()
    };
    w.deps.turn_control = Arc::new(TurnControl::default().with_agent_run_limits(limits));
    mount(
        &w.server,
        ANTHROPIC_PATH,
        vec![
            anthropic_tool(
                "toolu_1",
                "kubeclaw/run_agent",
                r#"{"profile":"general","task":"go"}"#,
            ),
            anthropic_text("parent done"),
        ],
    )
    .await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![
            chat_tool("call_1", "http_get", "{", "}", 11, 4),
            chat_text("REPORT", 20, 6),
        ],
    )
    .await;
    say(&w).await;

    let chat = bodies(&w, CHAT_PATH).await;
    assert_eq!(chat.len(), 2, "the run's tool call and its report");
    assert!(
        chat.iter().all(|b| b["model"] == "routed-model"),
        "{chat:?}"
    );
    assert!(
        chat[0]["messages"].to_string().contains("go"),
        "the run's own task"
    );
    let parent = bodies(&w, ANTHROPIC_PATH).await;
    assert_eq!(parent.len(), 2, "the parent's call and its follow-up");
    assert!(parent.iter().all(|b| b["model"] == "model-a"), "{parent:?}");
    assert_eq!(w.sink.last_end().text, "parent done");

    let rows = ledger(&w.pool, 4).await;
    let count = |m: &str, s: &str| rows.iter().filter(|r| r.0 == m && r.1 == s).count();
    assert_eq!(count("routed-model", "agent"), 2, "{rows:?}");
    assert_eq!(count("model-a", "turn"), 2, "{rows:?}");
}

#[tokio::test]
async fn a_provider_declared_noimages_hides_images_for_its_models() {
    // The provider's capability is per model.
    let w = world(
        "routed-model",
        "openai=openai_chat:chat:noimages",
        page_jobs(image_result()),
    )
    .await;
    assert!(!w.deps.llm.supports_images_for("routed-model"));
    assert!(w.deps.llm.supports_images_for("model-a"));

    // A tool that returns an image: the noimages provider's request carries only the placeholder, its twin carries the image.
    async fn chat_wire(providers: &str) -> String {
        let w = world("routed-model", providers, page_jobs(image_result())).await;
        mount(
            &w.server,
            CHAT_PATH,
            vec![
                chat_tool("call_1", "http_get", "{", "}", 5, 1),
                chat_text("seen", 6, 1),
            ],
        )
        .await;
        say(&w).await;
        let chat = bodies(&w, CHAT_PATH).await;
        assert_eq!(chat.len(), 2);
        chat[1]["messages"].to_string()
    }
    let without = chat_wire("openai=openai_chat:chat:noimages").await;
    assert!(!without.contains("image_url"), "{without}");
    assert!(
        without.contains("[image: image/png"),
        "the placeholder text: {without}"
    );
    let with = chat_wire("openai=openai_chat:chat").await;
    assert!(
        with.contains("image_url"),
        "twin: a provider with images gets the image: {with}"
    );
}

#[tokio::test]
async fn a_chat_provider_400_is_a_turn_error_and_a_503_then_200_recovers() {
    let w = world(
        "routed-model",
        "openai=openai_chat:chat",
        page_jobs(text_result("x")),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(ResponseTemplate::new(400))
        .mount(&w.server)
        .await;
    say(&w).await;
    assert_eq!(
        w.sink.last_end().error.as_deref(),
        Some(TURN_ERROR_MESSAGE),
        "a 400 is a turn error"
    );
    assert_eq!(bodies(&w, CHAT_PATH).await.len(), 1, "a 400 is not retried");

    let w = world(
        "routed-model",
        "openai=openai_chat:chat",
        page_jobs(text_result("x")),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&w.server)
        .await;
    mount(&w.server, CHAT_PATH, vec![chat_text("after retry", 3, 1)]).await;
    say(&w).await;
    assert_eq!(w.sink.last_end().text, "after retry");
    assert_eq!(w.sink.last_end().error, None);
    assert_eq!(
        bodies(&w, CHAT_PATH).await.len(),
        2,
        "the 503 and the retry"
    );
}

// ------------------------------------------------------------------------------------------------ cycle 7b: fallback

/// A mock whose answer is chosen by the request body.
async fn mount_fn(
    server: &MockServer,
    at: &str,
    f: impl Fn(&Value) -> ResponseTemplate + Send + Sync + 'static,
) {
    Mock::given(method("POST"))
        .and(path(at))
        .respond_with(move |r: &Request| f(&serde_json::from_slice(&r.body).expect("json body")))
        .mount(server)
        .await;
}

fn sse_ok(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
}

async fn mount_status(server: &MockServer, at: &str, status: u16) {
    Mock::given(method("POST"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(status))
        .mount(server)
        .await;
}

/// One value of the rendered metrics (0 when the series does not exist yet).
fn sample(series: &str) -> f64 {
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .map_or(0.0, |v| v.parse().unwrap())
}

fn no_jobs() -> FakeJobRunner {
    page_jobs(text_result("x"))
}

async fn with_prices(w: &mut W, prices: &str) {
    w.deps.usage = Arc::new(UsageSettings {
        prices: ModelPrices::parse(prices).unwrap(),
        deployment_models: vec![],
    });
}

#[tokio::test]
async fn a_503_on_the_primary_is_answered_by_the_fallback_and_the_ledger_names_the_served_model() {
    // unique ids: the calls counter is process-global
    let (primary, served) = ("m1-primary", "m1-served");
    let mut w = world_with(
        routing_with(
            "openai=openai_chat:chat",
            &format!("{served}=openai"),
            &format!("{primary}={served}"),
        ),
        primary,
        no_jobs(),
    )
    .await;
    with_prices(&mut w, &format!("{primary}=1,1,0,0;{served}=10,20,0,0")).await;
    let subject = BudgetSubject::User("ann".into());
    kubeclaw_store::usage::put_budget(&w.pool, &subject, Metric::CostUsd, Period::Month, 1_000_000)
        .await
        .unwrap();
    mount_status(&w.server, ANTHROPIC_PATH, 503).await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![chat_text("from the fallback", 100, 50)],
    )
    .await;
    let calls = |m: &str, p: &str| {
        sample(&format!(
            "kubeclaw_llm_calls_total{{source=\"turn\",model=\"{m}\",priced=\"{p}\"}}"
        ))
    };
    let (before_served, before_primary) = (calls(served, "true"), calls(primary, "true"));

    say(&w).await;

    assert_eq!(w.sink.last_end().text, "from the fallback");
    assert_eq!(w.sink.last_end().error, None);
    assert_eq!(
        bodies(&w, ANTHROPIC_PATH).await.len(),
        4,
        "MAX_RETRIES + 1 attempts"
    );
    let chat = bodies(&w, CHAT_PATH).await;
    assert_eq!(chat.len(), 1);
    assert_eq!(chat[0]["model"], served);

    let rows = ledger(&w.pool, 1).await;
    assert_eq!(
        rows.iter()
            .map(|r| (r.0.as_str(), r.1.as_str(), r.2, r.3))
            .collect::<Vec<_>>(),
        [(served, "turn", 100, 50)]
    );
    let (cost,): (Option<i64>,) = sqlx::query_as("SELECT cost_microusd FROM llm_usage")
        .fetch_one(&w.pool)
        .await
        .unwrap();
    assert_eq!(
        cost,
        Some(100 * 10 + 50 * 20),
        "the served price, never the primary's"
    );
    let spent = kubeclaw_store::usage::budget_with_spend(
        &w.pool,
        &subject,
        Metric::CostUsd,
        Period::Month,
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .expect("budget")
    .spent;
    assert_eq!(spent, 2000, "the budget is charged the served cost");
    assert_eq!(calls(served, "true") - before_served, 1.0);
    assert_eq!(calls(primary, "true") - before_primary, 0.0);
}

#[tokio::test]
async fn a_run_whose_profile_model_falls_back_records_its_run_rows_under_the_served_model() {
    let mut w = world_with(
        routing_with(
            "openai=openai_chat:chat",
            "routed-model=openai",
            "model-a=routed-model",
        ),
        "model-p",
        page_jobs(text_result("PAGE-BODY")),
    )
    .await;
    sqlx::query("UPDATE agent_profile SET model = 'model-a', tools = '[\"http_get\"]'::jsonb WHERE name = 'general'")
        .execute(&w.pool)
        .await
        .unwrap();
    let limits = AgentRunLimits {
        allowed_models: vec!["model-a".to_string()],
        ..AgentRunLimits::default()
    };
    w.deps.turn_control = Arc::new(TurnControl::default().with_agent_run_limits(limits));
    // the parent's model answers; the profile's model is down
    let parent = Mutex::new(VecDeque::from([
        anthropic_tool(
            "toolu_1",
            "kubeclaw/run_agent",
            r#"{"profile":"general","task":"go"}"#,
        ),
        anthropic_text("parent done"),
    ]));
    mount_fn(&w.server, ANTHROPIC_PATH, move |b| {
        if b["model"] == "model-p" {
            sse_ok(parent.lock().unwrap().pop_front().expect("parent script"))
        } else {
            ResponseTemplate::new(503)
        }
    })
    .await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![
            chat_tool("call_1", "http_get", "{", "}", 11, 4),
            chat_text("REPORT", 20, 6),
        ],
    )
    .await;
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "parent done");
    assert_eq!(
        bodies(&w, CHAT_PATH).await.len(),
        2,
        "the run's two calls hopped"
    );
    let rows = ledger(&w.pool, 4).await;
    let of = |s: &str| {
        rows.iter()
            .filter(|r| r.1 == s)
            .map(|r| r.0.as_str())
            .collect::<Vec<_>>()
    };
    assert_eq!(of("agent"), ["routed-model", "routed-model"], "{rows:?}");
    assert_eq!(of("turn"), ["model-p", "model-p"], "{rows:?}");
}

#[tokio::test]
async fn compaction_is_recorded_under_the_served_model() {
    // The reply-summary site (channel_output) needs a channel-output setup out of proportion here: its `Served` arm is covered by
    // `channel_output_turn.rs::the_summary_call_is_recorded_under_the_model_that_served_it`.
    let mut w = world_with(
        routing_with(
            "openai=openai_chat:chat",
            "routed-model=openai",
            "model-a=routed-model",
        ),
        "model-a",
        no_jobs(),
    )
    .await;
    w.deps.context_window_tokens = 64_000;
    // call 1 reports a prompt over the compaction threshold of the next turn; every later call to the primary is down
    let first = Mutex::new(Some(
        anthropic_text("ok").replace(r#""input_tokens":7"#, r#""input_tokens":60000"#),
    ));
    mount_fn(&w.server, ANTHROPIC_PATH, move |_| {
        match first.lock().unwrap().take() {
            Some(body) => sse_ok(body),
            None => ResponseTemplate::new(503),
        }
    })
    .await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![
            chat_text("SUMMARY: earlier", 500, 40),
            chat_text("after", 5, 1),
        ],
    )
    .await;
    say(&w).await;
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "after");
    let rows = ledger(&w.pool, 3).await;
    let compaction: Vec<_> = rows.iter().filter(|r| r.1 == "compaction").collect();
    assert_eq!(compaction.len(), 1, "{rows:?}");
    assert_eq!(
        (compaction[0].0.as_str(), compaction[0].2, compaction[0].3),
        ("routed-model", 500, 40)
    );
}

#[tokio::test]
async fn a_400_on_the_primary_is_final_and_the_fallback_is_never_called() {
    let (primary, served) = ("m4-primary", "m4-served");
    let w = world_with(
        routing_with(
            "openai=openai_chat:chat",
            &format!("{served}=openai"),
            &format!("{primary}={served}"),
        ),
        primary,
        no_jobs(),
    )
    .await;
    mount_status(&w.server, ANTHROPIC_PATH, 400).await;
    mount(&w.server, CHAT_PATH, vec![chat_text("never", 1, 1)]).await;
    say(&w).await;

    assert_eq!(w.sink.last_end().error.as_deref(), Some(TURN_ERROR_MESSAGE));
    assert_eq!(
        bodies(&w, ANTHROPIC_PATH).await.len(),
        1,
        "a 400 is not retried"
    );
    assert!(bodies(&w, CHAT_PATH).await.is_empty(), "no hop");
    let rendered = kubeclaw_coordinator::metrics::render_all();
    assert!(
        !rendered.contains(&format!("from_model=\"{primary}\"")),
        "no fallback counted: {rendered}"
    );
}

#[tokio::test]
async fn an_error_after_the_first_event_is_not_retried_or_hopped() {
    let w = world_with(
        routing_with(
            "openai=openai_chat:chat",
            "routed-model=openai",
            "model-a=routed-model",
        ),
        "model-a",
        no_jobs(),
    )
    .await;
    let broken = format!("{}data: {{not json\n\n", {
        let t = anthropic_text("partial");
        t[..t.find("event: message_delta").unwrap()].to_string()
    });
    mount(&w.server, ANTHROPIC_PATH, vec![broken]).await;
    mount(&w.server, CHAT_PATH, vec![chat_text("never", 1, 1)]).await;
    say(&w).await;

    assert_eq!(
        bodies(&w, ANTHROPIC_PATH).await.len(),
        1,
        "no retry after the first event"
    );
    assert!(
        bodies(&w, CHAT_PATH).await.is_empty(),
        "no hop after the first event"
    );
    assert_eq!(w.sink.last_end().error.as_deref(), Some(TURN_ERROR_MESSAGE));
}

/// A thinking block (signed) then a tool call, as one Messages stream.
fn anthropic_thinking_tool(sig: &str, id: &str, name: &str) -> String {
    [
        sse("message_start", json!({"type": "message_start", "message": {"usage": {"input_tokens": 7}}})),
        sse("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}})),
        sse("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hm"}})),
        sse("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": sig}})),
        sse("content_block_stop", json!({"type": "content_block_stop", "index": 0})),
        sse("content_block_start", json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": id, "name": name}})),
        sse("content_block_delta", json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{}"}})),
        sse("content_block_stop", json!({"type": "content_block_stop", "index": 1})),
        sse("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 3}})),
    ]
    .concat()
}

fn thinking_blocks(body: &Value) -> usize {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m["content"].as_array())
        .flatten()
        .filter(|b| matches!(b["type"].as_str(), Some("thinking" | "redacted_thinking")))
        .count()
}

#[tokio::test]
async fn a_hop_to_another_anthropic_provider_drops_thinking_and_the_budget() {
    let mut w = world_with(
        routing_with("alt=anthropic:alt", "model-b=alt", "model-a=model-b"),
        "model-a",
        no_jobs(),
    )
    .await;
    w.deps.thinking_budget = Some(2048);
    // one loop: call 1 thinks and calls a tool, call 2 (same loop, thinking replayed) meets the 503 and hops
    Mock::given(method("POST"))
        .and(path(ANTHROPIC_PATH))
        .respond_with(Seq(Mutex::new(
            vec![anthropic_thinking_tool(
                "SIG1",
                "toolu_1",
                "kubeclaw/list_schedules",
            )]
            .into(),
        )))
        .up_to_n_times(1)
        .mount(&w.server)
        .await;
    mount_status(&w.server, ANTHROPIC_PATH, 503).await;
    mount(
        &w.server,
        "/alt/v1/messages",
        vec![anthropic_text("from alt")],
    )
    .await;
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "from alt");
    let primary = bodies(&w, ANTHROPIC_PATH).await;
    assert_eq!(
        primary.len(),
        5,
        "the thinking call and the four attempts of the next"
    );
    assert!(primary[0].get("thinking").is_some());
    for b in &primary[1..] {
        assert!(
            b.get("thinking").is_some(),
            "the primary keeps thinking: {b}"
        );
        assert_eq!(thinking_blocks(b), 1, "and the replayed block: {b}");
    }
    let alt = bodies(&w, "/alt/v1/messages").await;
    assert_eq!(alt.len(), 1);
    assert_eq!(alt[0]["model"], "model-b");
    assert!(
        alt[0].get("thinking").is_none(),
        "no thinking budget on the hop: {}",
        alt[0]
    );
    assert_eq!(
        thinking_blocks(&alt[0]),
        0,
        "no thinking blocks on the hop: {}",
        alt[0]
    );
}

#[tokio::test]
async fn the_metrics_count_each_attempt_once_with_provider_and_fallback_labels() {
    let w = world_with(
        routing_with(
            "pa=anthropic:anthropic;pb=openai_chat:chat",
            "m-pa=pa;m-pb=pb",
            "m-pa=m-pb",
        ),
        "m-pa",
        no_jobs(),
    )
    .await;
    mount_status(&w.server, ANTHROPIC_PATH, 503).await;
    mount(&w.server, CHAT_PATH, vec![chat_text("answered", 3, 1)]).await;
    let series = [
        "kubeclaw_llm_requests_total{outcome=\"http_5xx\",provider=\"pa\"}",
        "kubeclaw_llm_requests_total{outcome=\"ok\",provider=\"pb\"}",
        "kubeclaw_llm_fallbacks_total{from_model=\"m-pa\",to_model=\"m-pb\",reason=\"http_5xx\"}",
        "kubeclaw_llm_request_seconds_count{provider=\"pa\"}",
        "kubeclaw_llm_request_seconds_count{provider=\"pb\"}",
    ];
    let before = series.map(sample);
    say(&w).await;
    let delta = series.map(sample);
    let delta: Vec<f64> = delta.iter().zip(before).map(|(a, b)| a - b).collect();
    assert_eq!(delta, [4.0, 1.0, 1.0, 4.0, 1.0], "{series:?}");
}

// ------------------------------------------------------------------------------------------------ SR3: a hop in the middle of a tool loop

/// A loop of three model calls on a thinking primary: call 1 thinks (signed) and calls a tool, call 2 meets a 503 on the primary and hops
/// to `alt` (which answers with another tool call, stored without thinking), call 3 is the interesting one. `cooldown_secs` is the
/// router's cooldown; the primary's answer to call 3 (when it is asked) is plain text.
async fn mid_loop_world(a: &str, b: &str, cooldown_secs: u64) -> W {
    let mut routing = routing_with(
        "alt=anthropic:alt",
        &format!("{b}=alt"),
        &format!("{a}={b}"),
    );
    routing.fallback_cooldown_secs = cooldown_secs;
    let mut w = world_with(routing, a, no_jobs()).await;
    w.deps.thinking_budget = Some(2048);
    Mock::given(method("POST"))
        .and(path(ANTHROPIC_PATH))
        .respond_with(Seq(Mutex::new(
            vec![anthropic_thinking_tool(
                "SIG1",
                "toolu_1",
                "kubeclaw/list_schedules",
            )]
            .into(),
        )))
        .up_to_n_times(1)
        .mount(&w.server)
        .await;
    Mock::given(method("POST"))
        .and(path(ANTHROPIC_PATH))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(4)
        .mount(&w.server)
        .await;
    mount(
        &w.server,
        ANTHROPIC_PATH,
        vec![anthropic_text("back on the primary")],
    )
    .await;
    w
}

#[tokio::test]
async fn a_mid_loop_hop_then_a_return_to_the_primary_replays_no_signed_thinking() {
    let w = mid_loop_world("ml-a", "ml-b", 0).await;
    mount(
        &w.server,
        "/alt/v1/messages",
        vec![anthropic_tool("toolu_alt", "kubeclaw/list_schedules", "{}")],
    )
    .await;
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "back on the primary");
    assert_eq!(w.sink.last_end().error, None);
    let primary = bodies(&w, ANTHROPIC_PATH).await;
    assert_eq!(
        primary.len(),
        6,
        "call 1, the four attempts of call 2, then call 3 back on the primary"
    );
    assert!(primary[0].get("thinking").is_some());
    for b in &primary[1..=4] {
        assert!(
            b.get("thinking").is_some(),
            "the primary keeps thinking while the loop is all-thinking: {b}"
        );
        assert_eq!(thinking_blocks(b), 1, "{b}");
    }
    let alt = bodies(&w, "/alt/v1/messages").await;
    assert_eq!(alt.len(), 1);
    assert!(
        alt[0].get("thinking").is_none() && thinking_blocks(&alt[0]) == 0,
        "the hop carries no thinking: {}",
        alt[0]
    );
    // the loop now holds an assistant row without thinking (the hop's): the call back on the primary must not replay the old signature
    let back = &primary[5];
    assert!(
        back.get("thinking").is_none(),
        "no thinking budget once the loop is mixed: {back}"
    );
    assert_eq!(
        thinking_blocks(back),
        0,
        "and no signed block replayed to the primary: {back}"
    );
    assert_eq!(back["model"], "ml-a");
}

#[tokio::test]
async fn a_cooled_primary_mid_loop_is_skipped_straight_to_the_target_and_counted() {
    let (a, b) = ("cd-a", "cd-b");
    let w = mid_loop_world(a, b, 60).await;
    mount(
        &w.server,
        "/alt/v1/messages",
        vec![
            anthropic_tool("toolu_alt", "kubeclaw/list_schedules", "{}"),
            anthropic_text("alt again"),
        ],
    )
    .await;
    let series = format!(
        "kubeclaw_llm_fallbacks_total{{from_model=\"{a}\",to_model=\"{b}\",reason=\"http_5xx\"}}"
    );
    let before = sample(&series);
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "alt again");
    assert_eq!(w.sink.last_end().error, None);
    assert_eq!(
        bodies(&w, ANTHROPIC_PATH).await.len(),
        5,
        "call 1 and the four attempts of call 2: call 3 never reaches the cooled primary"
    );
    let alt = bodies(&w, "/alt/v1/messages").await;
    assert_eq!(alt.len(), 2);
    for r in &alt {
        assert_eq!(r["model"], b);
        assert!(
            r.get("thinking").is_none() && thinking_blocks(r) == 0,
            "no thinking on either hop: {r}"
        );
    }
    assert_eq!(
        sample(&series) - before,
        2.0,
        "the hop and the cooldown skip count alike"
    );
}

#[tokio::test]
async fn a_hop_to_a_noimages_target_sends_the_image_placeholder_and_the_turn_completes() {
    let (a, b) = ("img-a", "img-b");
    let w = world_with(
        routing_with(
            "openai=openai_chat:chat:noimages",
            &format!("{b}=openai"),
            &format!("{a}={b}"),
        ),
        a,
        page_jobs(image_result()),
    )
    .await;
    // call 1 (primary): a tool call whose result is an image; call 2 (primary): 503 on every attempt, so the hop carries the image
    Mock::given(method("POST"))
        .and(path(ANTHROPIC_PATH))
        .respond_with(Seq(Mutex::new(
            vec![anthropic_tool("toolu_1", "http_get", "{}")].into(),
        )))
        .up_to_n_times(1)
        .mount(&w.server)
        .await;
    mount_status(&w.server, ANTHROPIC_PATH, 503).await;
    mount(
        &w.server,
        CHAT_PATH,
        vec![chat_text("answered without the image", 5, 1)],
    )
    .await;
    say(&w).await;

    assert_eq!(w.sink.last_end().text, "answered without the image");
    assert_eq!(w.sink.last_end().error, None);
    let primary = bodies(&w, ANTHROPIC_PATH).await;
    assert!(
        primary[1].to_string().contains("\"type\":\"image\""),
        "the primary is sent the image: {}",
        primary[1]
    );
    let chat = bodies(&w, CHAT_PATH).await;
    assert_eq!(chat.len(), 1);
    let wire = chat[0]["messages"].to_string();
    assert!(
        !wire.contains("image_url") && !wire.contains("iVBOR"),
        "no image reaches the target: {wire}"
    );
    assert!(
        wire.contains("[image: image/png"),
        "only the placeholder text: {wire}"
    );
}
