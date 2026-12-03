//! Multiple LLM providers, cycle 7a (docs/specs/2026-12-02-v2-multi-llm.md sections 4, 5, 10): a turn, and an agent run, are routed to the
//! provider that owns their model, through the real `RoutingProvider` over one wiremock server that plays the broker.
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
use kubeclaw_coordinator::FakeCapability;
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
    let llm = build_routing_provider(&routing(providers), &server.uri(), &KeyRing::generate("k1"))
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
