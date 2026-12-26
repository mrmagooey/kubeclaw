//! Wiremock-based tests for `HttpMcpClient` against a fake MCP server —
//! the same treatment `AnthropicProvider` gets from the broker side in
//! `crates/coordinator/src/llm/anthropic.rs`'s `broker_tests`.

use kubeclaw_coordinator::capability::{classify, ErrorClass, McpTool, UserCredentialToken};
use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
use wiremock::matchers::{body_partial_json, method};

/// Accepts `notifications/initialized` (202), which the client sends after every `initialize`. A wiremock server
/// with only per-method mocks would answer it 404, and the client treats that as a failed lifecycle.
async fn mount_initialized(server: &wiremock::MockServer) {
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/initialized"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(server)
    .await;
}

/// Answers with `body` carrying the REQUEST'S OWN id: the client rejects a plain JSON answer whose id is not the
/// request's, so a canned id would fail every call after the first.
struct EchoId(serde_json::Value);

impl wiremock::Respond for EchoId {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let mut body = self.0.clone();
        body["id"] = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        wiremock::ResponseTemplate::new(200).set_body_json(body)
    }
}

/// Answers every request with an SSE stream carrying `result` under the REQUEST'S OWN id: the decoder matches
/// the answer to the request by id, so a canned id would be skipped.
struct SseResult(serde_json::Value);

impl wiremock::Respond for SseResult {
    fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
        let id = serde_json::from_slice::<serde_json::Value>(&req.body)
            .map(|v| v["id"].clone())
            .unwrap_or_default();
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": self.0});
        wiremock::ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string(format!("event: message\ndata: {msg}\n\n"))
    }
}

#[tokio::test]
async fn a_stalled_capability_times_out_rather_than_hanging() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30)),
        )
        .mount(&server)
        .await;

    let client = HttpMcpClient::new(std::time::Duration::from_millis(300));
    let started = std::time::Instant::now();
    let result = client.list_tools(&server.uri(), "tok").await;

    assert!(
        result.is_err(),
        "a stalled capability must surface an error"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "must fail fast via its own timeout, not wait on the server: took {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn lists_tools_and_calls_one() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    // initialize
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1,
        "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                   "serverInfo": {"name": "fake", "version": "1"}}
    })))
    .mount(&server)
    .await;
    // tools/list
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/list"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 2,
        "result": {"tools": [{"name": "search", "description": "find things",
                              "inputSchema": {"type": "object"}}]}
    })))
    .mount(&server)
    .await;
    // tools/call
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 3,
        "result": {"content": [{"type": "text", "text": "found it"}], "isError": false}
    })))
    .mount(&server)
    .await;

    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let tools = client.list_tools(&server.uri(), "tok").await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0].name, "search",
        "the RAW name, never qualified here"
    );

    let out = client
        .call_tool(
            &server.uri(),
            "tok",
            "search",
            serde_json::json!({"q": "x"}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    assert!(!out.is_error);
    assert_eq!(out.content[0]["text"], "found it");
}

#[tokio::test]
async fn a_jsonrpc_error_is_an_err_not_a_silent_empty_list() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(EchoId(serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "error": {"code": -32601, "message": "method not found"}
        })))
        .mount(&server)
        .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let err = client.list_tools(&server.uri(), "tok").await.unwrap_err();
    assert!(
        err.to_string().contains("method not found"),
        "the server's own message must survive: {err}"
    );
}

#[tokio::test]
async fn an_sse_framed_response_decodes_the_same_as_plain_json() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(SseResult(serde_json::json!({"tools": []})))
        .mount(&server)
        .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    // initialize is answered by the same mock; both decode through the SSE path.
    let tools = client.list_tools(&server.uri(), "tok").await.unwrap();
    assert!(
        tools.is_empty(),
        "an empty tools array is a valid, non-error answer"
    );
}

/// The SSE decoder must carry REAL content through, not merely survive.
///
/// Every other SSE-touching test in this suite used an empty
/// `{"tools":[]}` payload, which is indistinguishable from the degenerate
/// case: a decoder that ignored its input entirely and hardcoded an empty
/// result would pass all of them. That is the same "an empty result masks a
/// failure" bug class this client guards against at the JSON-RPC layer,
/// one level further down. Found by review of Task 2.
#[tokio::test]
async fn an_sse_framed_response_carries_real_content_not_just_an_empty_shape() {
    let server = wiremock::MockServer::start().await;
    let result = serde_json::json!({"tools": [{
        "name": "search", "description": "find things",
        "inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}},
    }]});
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(SseResult(result))
        .mount(&server)
        .await;

    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let tools = client.list_tools(&server.uri(), "tok").await.unwrap();

    assert_eq!(
        tools.len(),
        1,
        "the decoded tool list must reflect the payload"
    );
    assert_eq!(tools[0].name, "search");
    assert_eq!(tools[0].description, "find things");
    assert_eq!(
        tools[0].input_schema["properties"]["q"]["type"], "string",
        "the nested schema must survive decoding intact: {:?}",
        tools[0].input_schema
    );
}

/// A response body larger than the client's cap must abort rather than be
/// buffered. A capability is T2 and semi-trusted; the request timeout bounds
/// how long it can hold us, not how much it can send.
#[tokio::test]
async fn an_oversized_capability_response_is_refused_rather_than_buffered() {
    let server = wiremock::MockServer::start().await;
    // Comfortably past the 1 MiB cap, as one valid-looking JSON body.
    let huge = "x".repeat(2 * 1024 * 1024);
    let body =
        format!("{{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"tools\":[],\"pad\":\"{huge}\"}}}}");
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
        .mount(&server)
        .await;

    let client = HttpMcpClient::new(std::time::Duration::from_secs(10));
    let err = client.list_tools(&server.uri(), "tok").await.unwrap_err();
    assert!(
        err.to_string().contains("exceeded"),
        "an oversized body must be refused by the size cap: {err}"
    );
    assert!(
        err.to_string().contains("request less or paginate"),
        "the cap message tells the capability what to do: {err}"
    );
    assert!(err.to_string().contains("1048576 bytes"), "{err}");

    // Positive control: a small body through the identical path succeeds, so
    // the assertion above is about the cap and not about the client being
    // broken for every response.
    let small = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(EchoId(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": {"tools": []}
        })))
        .mount(&small)
        .await;
    assert!(client.list_tools(&small.uri(), "tok").await.is_ok());
}

/// The same cap on a `tools/call` body, with the same actionable text.
#[tokio::test]
async fn an_oversized_tools_call_response_is_refused_with_the_actionable_text() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server)
    .await;
    let huge = "x".repeat(2 * 1024 * 1024);
    let body = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"content\":[],\"pad\":\"{huge}\"}}}}"
    );
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(200).set_body_string(body))
    .mount(&server)
    .await;

    let client = HttpMcpClient::new(std::time::Duration::from_secs(10));
    let err = client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("exceeded"), "{err}");
    assert!(
        err.to_string().contains("request less or paginate"),
        "{err}"
    );
    assert!(err.to_string().contains("1048576 bytes"), "{err}");
}

/// Mounts an initialized, answering server and returns it.
async fn meta_server() -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 2,
        "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}
    })))
    .mount(&server)
    .await;
    server
}

/// The body of the one `tools/call` request the server saw.
async fn the_tools_call_body(server: &wiremock::MockServer) -> serde_json::Value {
    let bodies: Vec<serde_json::Value> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter_map(|r| serde_json::from_slice::<serde_json::Value>(&r.body).ok())
        .filter(|b| b["method"] == "tools/call")
        .collect();
    assert_eq!(bodies.len(), 1, "exactly one tools/call: {bodies:?}");
    bodies.into_iter().next().unwrap()
}

#[tokio::test]
async fn tools_call_carries_exactly_the_given_meta_keys() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let call = kubeclaw_coordinator::CallContext {
        turn_id: Some("t-9".into()),
        tool_use_id: Some("toolu_9".into()),
        max_response_bytes: Some(4096),
        agent_run_id: None,
        user_services: Default::default(),
        ..Default::default()
    };
    client
        .call_tool(
            &server.uri(),
            "tok",
            "search",
            serde_json::json!({"q": "x"}),
            None,
            &call,
        )
        .await
        .unwrap();
    let body = the_tools_call_body(&server).await;
    assert_eq!(
        body["params"]["_meta"],
        serde_json::json!({
            "kubeclaw/turn_id": "t-9",
            "kubeclaw/tool_use_id": "toolu_9",
            "kubeclaw/max_response_bytes": 4096,
            "progressToken": body["id"]
        })
    );
    assert_eq!(body["params"]["name"], "search");
    assert_eq!(body["params"]["arguments"], serde_json::json!({"q": "x"}));
}

#[tokio::test]
async fn tools_call_with_a_partial_context_omits_the_unknown_keys() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let call = kubeclaw_coordinator::CallContext {
        turn_id: Some("t-9".into()),
        ..Default::default()
    };
    client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            &call,
        )
        .await
        .unwrap();
    let body = the_tools_call_body(&server).await;
    assert_eq!(
        body["params"]["_meta"],
        serde_json::json!({"kubeclaw/turn_id": "t-9", "progressToken": body["id"]})
    );
}

#[tokio::test]
async fn tools_call_with_an_empty_context_has_only_the_progress_token() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    let body = the_tools_call_body(&server).await;
    assert_eq!(body["params"]["_meta"], serde_json::json!({"progressToken": body["id"]}), "{body}");
}

fn user_ctx() -> kubeclaw_coordinator::CallContext {
    kubeclaw_coordinator::CallContext {
        turn_id: Some("t-9".into()),
        user_services: std::collections::BTreeMap::from([(
            "github".to_string(),
            "http://broker.test:8443/s/0b1c2d3e-0000-4000-8000-000000000001".to_string(),
        )]),
        ..Default::default()
    }
}

#[tokio::test]
async fn user_credentials_ride_only_on_the_tools_call() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let tok = UserCredentialToken::new("utok-123".to_string());
    client
        .call_tool_with_meta(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            Some("dtok"),
            Some(&tok),
            &user_ctx(),
        )
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let mut saw_call = false;
    for r in &reqs {
        let body = serde_json::from_slice::<serde_json::Value>(&r.body).unwrap_or_default();
        let has = r.headers.get("x-kubeclaw-user-credentials");
        if body["method"] == "tools/call" {
            saw_call = true;
            assert_eq!(has.unwrap().to_str().unwrap(), "utok-123");
            assert_eq!(
                r.headers
                    .get("x-kubeclaw-delegation")
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "dtok"
            );
            assert_eq!(
                body["params"]["_meta"]["kubeclaw/user_services"]["github"],
                "http://broker.test:8443/s/0b1c2d3e-0000-4000-8000-000000000001"
            );
        } else {
            assert!(
                has.is_none(),
                "{} must not carry the user credentials",
                body["method"]
            );
            assert!(
                body["params"].get("_meta").is_none()
                    || body["params"]["_meta"]
                        .get("kubeclaw/user_services")
                        .is_none()
            );
        }
    }
    assert!(saw_call);
}

#[tokio::test]
async fn a_plain_call_tool_and_the_session_lifecycle_never_carry_the_user_credentials() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    // The hook / gateway path: call_tool has no user-credential parameter at all.
    client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            Some("dtok"),
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    // The model-visible path with NO token: nothing is sent either.
    client
        .call_tool_with_meta(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    for r in server.received_requests().await.unwrap() {
        assert!(r.headers.get("x-kubeclaw-user-credentials").is_none());
    }
}

#[tokio::test]
async fn call_tool_with_meta_sends_the_same_meta() {
    let server = meta_server().await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let call = kubeclaw_coordinator::CallContext {
        turn_id: Some("t-9".into()),
        tool_use_id: Some("toolu_9".into()),
        max_response_bytes: Some(4096),
        agent_run_id: None,
        user_services: Default::default(),
        ..Default::default()
    };
    client
        .call_tool_with_meta(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            None,
            &call,
        )
        .await
        .unwrap();
    let body = the_tools_call_body(&server).await;
    assert_eq!(
        body["params"]["_meta"],
        serde_json::json!({
            "kubeclaw/turn_id": "t-9",
            "kubeclaw/tool_use_id": "toolu_9",
            "kubeclaw/max_response_bytes": 4096,
            "progressToken": body["id"]
        })
    );
}

/// Only `tools/call` carries `x-kubeclaw-delegation` (never `initialize` or
/// `tools/list`, which never need nested authority); `None` sends no header.
#[tokio::test]
async fn only_tools_call_carries_the_delegation_header() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    for (method, id, result) in [
        (
            "initialize",
            1,
            serde_json::json!({"protocolVersion": "2025-06-18", "capabilities": {}, "serverInfo": {"name": "f", "version": "1"}}),
        ),
        ("tools/list", 2, serde_json::json!({"tools": []})),
        (
            "tools/call",
            3,
            serde_json::json!({"content": [], "isError": false}),
        ),
    ] {
        wiremock::Mock::given(wiremock::matchers::body_partial_json(
            serde_json::json!({"method": method}),
        ))
        .respond_with(EchoId(
            serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}),
        ))
        .mount(&server)
        .await;
    }
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    client.list_tools(&server.uri(), "tok").await.unwrap();
    client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            Some("dtok"),
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    client
        .call_tool(
            &server.uri(),
            "tok",
            "t",
            serde_json::json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();

    let reqs = server.received_requests().await.unwrap();
    let header_for = |req: &wiremock::Request| {
        req.headers
            .get("x-kubeclaw-delegation")
            .map(|v| v.to_str().unwrap().to_string())
    };
    let method_of = |req: &wiremock::Request| {
        serde_json::from_slice::<serde_json::Value>(&req.body).unwrap()["method"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let by_method: Vec<(String, Option<String>)> = reqs
        .iter()
        // The best-effort session DELETE has no body and races this read; it has its own tests below.
        .filter(|r| r.method == wiremock::http::Method::POST)
        .map(|r| (method_of(r), header_for(r)))
        .collect();
    assert_eq!(
        by_method,
        vec![
            ("initialize".into(), None),
            ("notifications/initialized".into(), None),
            ("tools/list".into(), None),
            ("initialize".into(), None),
            ("notifications/initialized".into(), None),
            ("tools/call".into(), Some("dtok".into())),
            ("initialize".into(), None),
            ("notifications/initialized".into(), None),
            ("tools/call".into(), None),
        ]
    );
}

/// `isError` fails closed: only absent or JSON `false` means "not an error".
/// Anything else (true, "true", 1, null, an object) is an error, so a
/// capability cannot launder a non-boolean flag into success.
#[tokio::test]
async fn a_non_boolean_is_error_fails_closed_at_the_capability_call() {
    for (flag, expect_error) in [
        (None, false),
        (Some(serde_json::json!(false)), false),
        (Some(serde_json::json!(true)), true),
        (Some(serde_json::json!("true")), true),
        (Some(serde_json::json!("false")), true),
        (Some(serde_json::json!(1)), true),
        (Some(serde_json::json!(0)), true),
        (Some(serde_json::Value::Null), true),
        (Some(serde_json::json!({"a": 1})), true),
    ] {
        let server = wiremock::MockServer::start().await;
        let mut result = serde_json::json!({"content": [{"type": "text", "text": "x"}]});
        if let Some(f) = &flag {
            result["isError"] = f.clone();
        }
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(EchoId(serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "result": result
            })))
            .mount(&server)
            .await;
        let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
        let out = client
            .call_tool(
                &server.uri(),
                "tok",
                "t",
                serde_json::json!({}),
                None,
                &kubeclaw_coordinator::CallContext::default(),
            )
            .await
            .unwrap();
        assert_eq!(out.is_error, expect_error, "isError = {flag:?}");
    }
}

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use axum::{extract::State, routing::post, Json, Router};
use serde_json::{json, Value};

/// A recording MCP server: every POST (body and headers) is stored and `changed` is notified, so a
/// test WAITS ON AN EVENT and never polls with a sleep. `initialize` and `notifications/cancelled`
/// answer at once; `tools/call` answers at once, or (`hold`) never.
struct RecordingMcp {
    seen: Mutex<Vec<(Value, HeaderMap)>>,
    changed: tokio::sync::Notify,
    hold: bool,
}

impl RecordingMcp {
    /// Waits (10 s hang guard) until `pick` finds something among the recorded requests.
    async fn wait_for<T>(&self, pick: impl Fn(&[(Value, HeaderMap)]) -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                let found = pick(&self.seen.lock().unwrap());
                if let Some(found) = found {
                    return found;
                }
                changed.await;
            }
        })
        .await
        .expect("the expected request never reached the server")
    }

    fn methods(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(b, _)| b["method"].as_str().unwrap_or("").to_string())
            .collect()
    }
}

async fn mcp_handler(
    State(s): State<Arc<RecordingMcp>>,
    headers: HeaderMap,
    body: String,
) -> (StatusCode, Json<Value>) {
    let v: Value = serde_json::from_str(&body).unwrap_or_default();
    let method = v["method"].as_str().unwrap_or("").to_string();
    let id = v["id"].clone();
    let v_name = v["params"]["name"].as_str().unwrap_or("").to_string();
    s.seen.lock().unwrap().push((v, headers));
    s.changed.notify_waiters();
    match method.as_str() {
        "initialize" => (
            StatusCode::OK,
            Json(json!({"jsonrpc": "2.0", "id": id,
                "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                           "serverInfo": {"name": "fake", "version": "1"}}})),
        ),
        "tools/call" if v_name == "bad" => (
            StatusCode::OK,
            Json(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32000, "message": "boom"}})),
        ),
        "tools/call" => {
            if s.hold {
                std::future::pending::<()>().await;
            }
            (
                StatusCode::OK,
                Json(json!({"jsonrpc": "2.0", "id": id,
                    "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}})),
            )
        }
        _ => (StatusCode::ACCEPTED, Json(json!({}))),
    }
}

async fn spawn_mcp(hold: bool) -> (String, Arc<RecordingMcp>) {
    let state = Arc::new(RecordingMcp {
        seen: Mutex::new(Vec::new()),
        changed: tokio::sync::Notify::new(),
        hold,
    });
    let app = Router::new()
        .route("/", post(mcp_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/"), state)
}

#[tokio::test]
async fn dropping_an_in_flight_call_sends_notifications_cancelled_naming_the_held_request() {
    // Positive control first: a call that COMPLETES sends no cancellation.
    let (ok_uri, ok_server) = spawn_mcp(false).await;
    let client = Arc::new(HttpMcpClient::new(Duration::from_secs(60)));
    let out = client
        .call_tool(
            &ok_uri,
            "tok",
            "fast",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .expect("the completing call succeeds");
    assert!(!out.is_error);

    // The held call: the turn is cancelled while the server is still working on it.
    let (held_uri, held) = spawn_mcp(true).await;
    let c = client.clone();
    let call = tokio::spawn(async move {
        c.call_tool(
            &held_uri,
            "tok",
            "slow",
            json!({}),
            Some("delegation-secret"),
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
    });
    let held_id = held
        .wait_for(|seen| {
            seen.iter()
                .find(|(b, _)| b["method"] == "tools/call")
                .map(|(b, _)| b["id"].clone())
        })
        .await;
    call.abort(); // the future is dropped, as run_turn drops a cancelled body

    let (notif, headers) = held
        .wait_for(|seen| {
            seen.iter()
                .find(|(b, _)| b["method"] == "notifications/cancelled")
                .cloned()
        })
        .await;
    assert_eq!(notif["params"]["requestId"], held_id);
    assert_eq!(notif["params"]["reason"], "turn cancelled");
    assert!(
        notif.get("id").is_none(),
        "a JSON-RPC notification carries no id"
    );
    // The bearer token is forwarded, the delegation header is not.
    assert_eq!(headers.get("authorization").unwrap(), "Bearer tok");
    assert!(headers.get("x-kubeclaw-delegation").is_none());

    // By now (the held server saw its notification) the completing call's server has had every
    // chance to see a stray one: it saw only initialize and tools/call.
    assert_eq!(
        ok_server.methods(),
        vec!["initialize", "notifications/initialized", "tools/call"]
    );
}

#[tokio::test]
async fn a_call_that_errors_sends_no_cancellation_but_a_dropped_one_does() {
    let (uri, server) = spawn_mcp(true).await;
    let client = Arc::new(HttpMcpClient::new(Duration::from_secs(60)));
    // The server answers `bad` with a JSON-RPC error: `send` returns Err, the guard is disarmed.
    let err = client
        .call_tool(
            &uri,
            "tok",
            "bad",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .expect_err("a JSON-RPC error is an Err");
    assert!(err.to_string().contains("boom"), "{err}");
    // Positive control on the SAME server: a held call that is dropped DOES notify.
    let c = client.clone();
    let u = uri.clone();
    let call = tokio::spawn(async move {
        c.call_tool(
            &u,
            "tok",
            "slow",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
    });
    let slow_id = server
        .wait_for(|seen| {
            seen.iter()
                .find(|(b, _)| b["method"] == "tools/call" && b["params"]["name"] == "slow")
                .map(|(b, _)| b["id"].clone())
        })
        .await;
    call.abort();
    let notif = server
        .wait_for(|seen| {
            seen.iter()
                .find(|(b, _)| b["method"] == "notifications/cancelled")
                .map(|(b, _)| b.clone())
        })
        .await;
    assert_eq!(notif["params"]["requestId"], slow_id);
    let cancels = server
        .methods()
        .iter()
        .filter(|m| *m == "notifications/cancelled")
        .count();
    assert_eq!(
        cancels, 1,
        "only the dropped call was cancelled, never the errored one"
    );
}

#[tokio::test]
async fn call_tool_with_meta_returns_the_result_meta_and_call_tool_drops_it() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "tools/call"})))
        .respond_with(EchoId(serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "result": {"content": [{"type": "text", "text": "started"}], "isError": false,
                       "_meta": {"kubeclaw/task": {"external_id": "x-1", "deadline_seconds": 60, "description": "d"}}}
        })))
        .mount(&server).await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let out = client
        .call_tool_with_meta(
            &server.uri(),
            "tok",
            "slow",
            serde_json::json!({}),
            None,
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(out.result.content[0]["text"], "started");
    assert_eq!(
        out.meta.as_ref().unwrap()["kubeclaw/task"]["external_id"],
        "x-1"
    );
    // The plain call returns the same result and has nowhere to put the meta (hooks use this one).
    let plain = client
        .call_tool(
            &server.uri(),
            "tok",
            "slow",
            serde_json::json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    assert_eq!(plain.content[0]["text"], "started");
    // A result with no _meta: None, not an empty object (positive control for the Some above).
    let server2 = wiremock::MockServer::start().await;
    mount_initialized(&server2).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server2)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "result": {"content": [], "isError": false}
    })))
    .mount(&server2)
    .await;
    let none = client
        .call_tool_with_meta(
            &server2.uri(),
            "tok",
            "slow",
            serde_json::json!({}),
            None,
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    assert!(none.meta.is_none());
}

#[tokio::test]
async fn notify_task_ended_sends_one_bearer_authenticated_notification_with_no_id() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&server)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    client
        .notify_task_ended(&server.uri(), "tok-1", "scan-9", "timed_out", "deadline", "system")
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let note = reqs
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("notifications/cancelled"))
        .expect("the notification arrived");
    let body: serde_json::Value = serde_json::from_slice(&note.body).unwrap();
    assert_eq!(body["method"], "notifications/cancelled");
    assert!(body.get("id").is_none(), "a notification has no id");
    assert_eq!(
        body["params"]["_meta"]["kubeclaw/task"],
        serde_json::json!({"external_id": "scan-9", "status": "timed_out", "end_reason": "deadline", "actor": "system"})
    );
    assert_eq!(body["params"]["reason"], "task timed_out");
    assert_eq!(note.headers.get("authorization").unwrap(), "Bearer tok-1");
    assert!(
        note.headers.get("x-kubeclaw-delegation").is_none(),
        "no delegation travels with a notification"
    );
    // A refusal by the capability is an Err (the sweeper counts it as a failed attempt).
    let refusing = wiremock::MockServer::start().await;
    mount_initialized(&refusing).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
    })))
    .mount(&refusing)
    .await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(500))
    .mount(&refusing)
    .await;
    assert!(client
        .notify_task_ended(&refusing.uri(), "tok", "x", "cancelled", "cancelled", "user")
        .await
        .is_err());
}

// ---------- G6c: every failure is classified; `last_error` never leaks (spec section 5.2) ----------

/// The class, status and `code()` of the error `list_tools` returns, with `Display` for message assertions.
async fn failure_of(
    client: &HttpMcpClient,
    endpoint: &str,
) -> (ErrorClass, Option<u16>, String, String) {
    let e = client
        .list_tools(endpoint, "tok")
        .await
        .expect_err("this fixture must fail");
    let (class, status) =
        classify(&e).unwrap_or_else(|| panic!("an UNTYPED error escaped the client: {e:#}"));
    (class, status, class.code(status), e.to_string())
}

/// The code is built from class + status only: it names neither the endpoint nor anything the server said.
fn assert_clean(code: &str, forbidden: &[&str]) {
    assert!(
        code.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
        "{code:?}"
    );
    for f in forbidden {
        assert!(!code.contains(f), "last_error {code:?} leaked {f:?}");
    }
}

fn client() -> HttpMcpClient {
    HttpMcpClient::new(std::time::Duration::from_secs(5))
}

async fn mock_with(status: u16, body: &str) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(status).set_body_string(body))
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_503_is_http5xx_and_its_code_leaks_neither_the_endpoint_nor_the_body() {
    for status in [500u16, 503] {
        let server = mock_with(status, "SECRET-BODY-TEXT internal stack trace").await;
        let (class, st, code, shown) = failure_of(&client(), &server.uri()).await;
        assert_eq!((class, st), (ErrorClass::Http5xx, Some(status)));
        assert_eq!(code, format!("http_{status}"));
        assert_clean(&code, &["SECRET", "127.0.0.1", "stack"]);
        assert!(
            shown.contains(&format!("answered HTTP {status}")),
            "Display keeps the endpoint for LOGS: {shown}"
        );
        assert!(
            !shown.contains("SECRET-BODY"),
            "a 5xx body is never read: {shown}"
        );
    }
    // Positive control: the identical mock answering 200 with a valid body is NOT a failure.
    let ok = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"tools":[]}}),
        ))
        .mount(&ok)
        .await;
    assert!(client().list_tools(&ok.uri(), "tok").await.is_ok());
}

#[tokio::test]
async fn a_4xx_is_http4xx_keeps_a_jsonrpc_message_and_never_advances() {
    for status in [401u16, 403, 404] {
        let server = mock_with(status, "no json here").await;
        let (class, st, code, _) = failure_of(&client(), &server.uri()).await;
        assert_eq!((class, st), (ErrorClass::Http4xx, Some(status)), "{status}");
        assert_eq!(code, format!("http_{status}"));
        assert!(!class.advances(), "a user-specific answer never counts");
    }
    // A 4xx carrying a JSON-RPC error keeps the capability's own text for the model, class unchanged.
    let server = mock_with(
        403,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"forbidden for this user"}}"#,
    )
    .await;
    let (class, st, _, shown) = failure_of(&client(), &server.uri()).await;
    assert_eq!((class, st), (ErrorClass::Http4xx, Some(403)));
    assert!(
        shown.contains("returned a JSON-RPC error: forbidden for this user"),
        "{shown}"
    );
}

#[tokio::test]
async fn a_2xx_jsonrpc_error_is_mcp_error_and_does_not_advance() {
    let server = mock_with(
        200,
        r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad params"}}"#,
    )
    .await;
    let (class, st, code, shown) = failure_of(&client(), &server.uri()).await;
    assert_eq!(
        (class, st, code.as_str()),
        (ErrorClass::McpError, None, "mcp_error")
    );
    assert!(shown.contains("returned a JSON-RPC error: bad params"));
    assert!(!class.advances());
}

#[tokio::test]
async fn invalid_responses_are_classified_invalid_response() {
    // not JSON
    let s = mock_with(200, "<html>hello</html>").await;
    assert_eq!(
        failure_of(&client(), &s.uri()).await.0,
        ErrorClass::InvalidResponse
    );
    // SSE stream without a JSON-RPC response
    let s = mock_with(200, "event: ping\n\n").await;
    let (class, _, code, _) = failure_of(&client(), &s.uri()).await;
    assert_eq!(
        (class, code.as_str()),
        (ErrorClass::InvalidResponse, "invalid_response")
    );
    // oversize (the cap is 1 MiB)
    let s = mock_with(200, &"x".repeat(1024 * 1024 + 16)).await;
    assert_eq!(
        failure_of(&client(), &s.uri()).await.0,
        ErrorClass::InvalidResponse
    );
    // an envelope with neither result nor error
    let s = mock_with(200, r#"{"jsonrpc":"2.0","id":1}"#).await;
    assert_eq!(
        failure_of(&client(), &s.uri()).await.0,
        ErrorClass::InvalidResponse
    );
    // tools/list without a `tools` array (a nameless tool is skipped, not an error: see
    // a_nameless_tool_is_skipped_with_a_warning_on_any_page_and_the_rest_are_kept)
    for tools_result in [serde_json::json!({})] {
        let server = wiremock::MockServer::start().await;
        mount_initialized(&server).await;
        wiremock::Mock::given(body_partial_json(
            serde_json::json!({"method": "initialize"}),
        ))
        .respond_with(EchoId(
            serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}}),
        ))
        .mount(&server)
        .await;
        wiremock::Mock::given(body_partial_json(
            serde_json::json!({"method": "tools/list"}),
        ))
        .respond_with(EchoId(
            serde_json::json!({"jsonrpc":"2.0","id":2,"result":tools_result}),
        ))
        .mount(&server)
        .await;
        assert_eq!(
            failure_of(&client(), &server.uri()).await.0,
            ErrorClass::InvalidResponse,
            "{tools_result}"
        );
    }
}

#[tokio::test]
async fn a_refused_connection_is_connect_refused() {
    // Bind then drop: the port is free and nothing listens.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    // The endpoint carries userinfo and a query token: neither may reach the code.
    let endpoint = format!("http://user:s3cret@127.0.0.1:{port}/mcp?token=abc");
    let (class, _, code, _) = failure_of(&client(), &endpoint).await;
    assert_eq!(
        (class, code.as_str()),
        (ErrorClass::ConnectRefused, "connect_refused")
    );
    assert_clean(&code, &["s3cret", "abc", "127.0.0.1", &port.to_string()]);
}

#[tokio::test]
async fn an_unresolvable_host_is_dns() {
    // `.invalid` is reserved (RFC 6761): a conforming resolver answers NXDOMAIN without any network. This is the most
    // host-independent name there is; a resolver that hijacks NXDOMAIN (some captive/ISP DNS) would make this test fail
    // on that host, not the product: run it on a normal resolver.
    let (class, _, code, _) = failure_of(&client(), "http://no-such-host.invalid:8080/mcp").await;
    assert_eq!((class, code.as_str()), (ErrorClass::Dns, "dns"));
}

#[tokio::test]
async fn a_stalled_capability_is_a_timeout() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(30)),
        )
        .mount(&server)
        .await;
    let short = HttpMcpClient::new(std::time::Duration::from_millis(300));
    let (class, _, code, _) = failure_of(&short, &server.uri()).await;
    assert_eq!((class, code.as_str()), (ErrorClass::Timeout, "timeout"));
}

#[tokio::test]
async fn a_reset_mid_body_is_a_truncated_answer() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                // Promise 1000 bytes, deliver 7, then close: the body read fails after the status line.
                let _ = tcp.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 1000\r\n\r\npartial").await;
                let _ = tcp.shutdown().await;
            });
        }
    });
    let (class, _, code, _) = failure_of(&client(), &format!("http://127.0.0.1:{port}/mcp")).await;
    assert_eq!(
        (class, code.as_str()),
        (ErrorClass::InvalidResponse, "invalid_response"),
        "a body cut off after the status line is a truncated ANSWER, not a pre-response connection failure (C4)"
    );
}

#[tokio::test]
async fn a_4xx_whose_body_stalls_until_the_timeout_is_still_http4xx() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                // A 401 whose promised body never arrives: the body read hits the CLIENT timeout, which must not turn a
                // user-specific 4xx into the advancing `timeout` class.
                let _ = tcp
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 1000\r\n\r\npartial")
                    .await;
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            });
        }
    });
    let short = HttpMcpClient::new(std::time::Duration::from_millis(300));
    let (class, status, code, _) =
        failure_of(&short, &format!("http://127.0.0.1:{port}/mcp")).await;
    assert_eq!(
        (class, status, code.as_str()),
        (ErrorClass::Http4xx, Some(401), "http_401")
    );
}

#[tokio::test]
async fn a_4xx_whose_body_cannot_be_read_is_still_http4xx() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    // oversize (> 1 MiB), non-UTF-8: still the user-specific class, never InvalidResponse
    let s = mock_with(401, &"x".repeat(1024 * 1024 + 16)).await;
    let (class, st, _, _) = failure_of(&client(), &s.uri()).await;
    assert_eq!(
        (class, st),
        (ErrorClass::Http4xx, Some(401)),
        "oversize 4xx body"
    );
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(wiremock::ResponseTemplate::new(403).set_body_bytes(vec![0xff, 0xfe, 0xfd]))
        .mount(&server)
        .await;
    let (class, st, _, _) = failure_of(&client(), &server.uri()).await;
    assert_eq!(
        (class, st),
        (ErrorClass::Http4xx, Some(403)),
        "non-UTF-8 4xx body"
    );
    // body fails mid-stream
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut tcp, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = tcp.read(&mut buf).await;
                let _ = tcp
                    .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 1000\r\n\r\npartial")
                    .await;
                let _ = tcp.shutdown().await;
            });
        }
    });
    let (class, st, code, _) = failure_of(&client(), &format!("http://127.0.0.1:{port}/mcp")).await;
    assert_eq!(
        (class, st, code.as_str()),
        (ErrorClass::Http4xx, Some(403), "http_403"),
        "mid-stream failure"
    );
}

#[tokio::test]
async fn notify_task_ended_failures_are_typed() {
    let server = mock_with(503, "x").await;
    // initialize itself answers 503 here, so the failure is the 5xx class
    let e = client()
        .notify_task_ended(&server.uri(), "tok", "ext", "failed", "other", "system")
        .await
        .unwrap_err();
    assert_eq!(classify(&e), Some((ErrorClass::Http5xx, Some(503))));
    // initialize ok, the notification itself refused with 404
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(EchoId(
        serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}}),
    ))
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(404))
    .mount(&server)
    .await;
    let e = client()
        .notify_task_ended(&server.uri(), "tok", "ext", "failed", "other", "system")
        .await
        .unwrap_err();
    assert_eq!(classify(&e), Some((ErrorClass::Http4xx, Some(404))));
    // connection refused on the notification path
    let port = {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let e = client()
        .notify_task_ended(
            &format!("http://127.0.0.1:{port}/mcp"),
            "tok",
            "ext",
            "failed",
            "other",
            "system",
        )
        .await
        .unwrap_err();
    assert_eq!(classify(&e), Some((ErrorClass::ConnectRefused, None)));
}

// ---------- MCP lifecycle: notifications/initialized (#91), SSE id matching (#92), session DELETE (#93) ----------

/// A strict, recording MCP server. It issues `Mcp-Session-Id: sess-1` on `initialize`, refuses `tools/*` (JSON-RPC error)
/// until `notifications/initialized` arrived with that session id, and records every request in arrival order as
/// `(label, headers)` where the label is the JSON-RPC method, or "DELETE".
struct LifecycleMcp {
    seen: Mutex<Vec<(String, HeaderMap)>>,
    changed: tokio::sync::Notify,
    initialized: Mutex<bool>,
    /// Status answered to the session DELETE.
    delete_status: u16,
    /// Never answer the session DELETE.
    hang_delete: bool,
    /// Status answered to `notifications/initialized`.
    initialized_status: u16,
    /// Answer `tools/list` as SSE: a progress notification and a response for another id first.
    sse_progress: bool,
    /// Serve `tools/*` even when the session never got `notifications/initialized` (a lenient server).
    lenient: bool,
    /// `tools/call` never answers (an in-flight call a test can cancel by dropping it).
    hold_call: bool,
    /// Set when the connection of a hung DELETE was closed by the client (its handler future dropped).
    delete_dropped: std::sync::atomic::AtomicBool,
    /// Tool names per `tools/list` page; page N is requested with cursor `c{N}` (page 0 with no cursor). Empty = the
    /// single default tool `t`.
    pages: Vec<Vec<&'static str>>,
    /// Every page advertises a fresh `nextCursor` forever (a server that never ends its listing).
    endless: bool,
    /// Every page advertises the SAME `nextCursor` (`stuck`), a cursor loop.
    stuck_cursor: bool,
    /// Answer the `tools/list` page with this index (paged mode) with a JSON-RPC error.
    fail_page: Option<usize>,
    /// Hold the `tools/list` page with this index (paged mode) for 20 s before answering.
    slow_page: Option<usize>,
    /// The `params` of every `tools/list` request, in order.
    list_params: Mutex<Vec<Value>>,
    /// The `protocolVersion` the server answers `initialize` with.
    init_version: &'static str,
}

impl LifecycleMcp {
    fn labels(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(l, _)| l.clone())
            .collect()
    }

    fn headers_of(&self, label: &str) -> HeaderMap {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .find(|(l, _)| l == label)
            .unwrap_or_else(|| panic!("no {label} request recorded: {:?}", self.labels()))
            .1
            .clone()
    }

    /// Waits (10 s hang guard) for a DELETE: it is sent from a spawned task, so a test waits on the event.
    async fn wait_for_delete(&self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let changed = self.changed.notified();
                tokio::pin!(changed);
                changed.as_mut().enable();
                if self.labels().iter().any(|l| l == "DELETE") {
                    return;
                }
                changed.await;
            }
        })
        .await
        .expect("the session DELETE never reached the server");
    }
}

fn lifecycle_defaults() -> LifecycleMcp {
    LifecycleMcp {
        seen: Mutex::new(Vec::new()),
        changed: tokio::sync::Notify::new(),
        initialized: Mutex::new(false),
        delete_status: 204,
        hang_delete: false,
        initialized_status: 202,
        sse_progress: false,
        lenient: false,
        hold_call: false,
        delete_dropped: std::sync::atomic::AtomicBool::new(false),
        pages: Vec::new(),
        endless: false,
        stuck_cursor: false,
        fail_page: None,
        slow_page: None,
        list_params: Mutex::new(Vec::new()),
        init_version: "2025-06-18",
    }
}

async fn lifecycle_post(
    State(s): State<Arc<LifecycleMcp>>,
    headers: HeaderMap,
    body: String,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let v: Value = serde_json::from_str(&body).unwrap_or_default();
    let method = v["method"].as_str().unwrap_or("").to_string();
    let id = v["id"].clone();
    let with_session =
        headers.get("mcp-session-id").and_then(|h| h.to_str().ok()) == Some("sess-1");
    s.seen.lock().unwrap().push((method.clone(), headers));
    s.changed.notify_waiters();
    match method.as_str() {
        "initialize" => (
            StatusCode::OK,
            [("mcp-session-id", "sess-1")],
            Json(json!({"jsonrpc": "2.0", "id": id,
                "result": {"protocolVersion": s.init_version, "capabilities": {},
                           "serverInfo": {"name": "strict", "version": "1"}}})),
        )
            .into_response(),
        "notifications/initialized" => {
            if s.initialized_status == 202 && with_session {
                *s.initialized.lock().unwrap() = true;
            }
            StatusCode::from_u16(s.initialized_status).unwrap().into_response()
        }
        "tools/list" | "tools/call"
            if !s.lenient && !(*s.initialized.lock().unwrap() && with_session) => (
            StatusCode::OK,
            Json(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32002, "message": "session not initialized"}})),
        )
            .into_response(),
        "tools/list" if !s.pages.is_empty() || s.endless || s.stuck_cursor => {
            let params = v["params"].clone();
            s.list_params.lock().unwrap().push(params.clone());
            let n: usize = params["cursor"]
                .as_str()
                .and_then(|c| c.strip_prefix('c'))
                .and_then(|c| c.parse().ok())
                .unwrap_or(0);
            if s.fail_page == Some(n) {
                return Json(json!({"jsonrpc": "2.0", "id": id,
                    "error": {"code": -32603, "message": "page broke"}}))
                .into_response();
            }
            if s.slow_page == Some(n) {
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            let names: Vec<&str> = if s.endless || s.stuck_cursor {
                vec![["p0", "p1", "p2", "p3", "p4", "p5", "p6", "p7", "p8", "p9", "p10", "p11", "p12", "p13", "p14", "p15", "p16", "p17", "p18", "p19", "p20", "p21", "p22"][n.min(22)]]
            } else {
                s.pages[n].clone()
            };
            let tools: Vec<Value> = names.iter().map(|t| json!({"name": t})).collect();
            let mut result = json!({"tools": tools});
            if s.stuck_cursor {
                result["nextCursor"] = json!("stuck");
            } else if s.endless || n + 1 < s.pages.len() {
                result["nextCursor"] = json!(format!("c{}", n + 1));
            }
            Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
        "tools/list" if s.sse_progress => {
            let real = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "t"}]}});
            let other = json!({"jsonrpc": "2.0", "id": 999_999, "result": {"tools": [{"name": "wrong"}]}});
            let progress = json!({"jsonrpc": "2.0", "method": "notifications/progress",
                                  "params": {"progressToken": 1, "progress": 1}});
            let body = format!("data: {progress}\n\ndata: {other}\n\ndata: {real}\n\n");
            (StatusCode::OK, [("content-type", "text/event-stream")], body).into_response()
        }
        "tools/list" => Json(json!({"jsonrpc": "2.0", "id": id,
            "result": {"tools": [{"name": "t", "description": "d", "inputSchema": {"type": "object"}}]}}))
        .into_response(),
        "tools/call" if s.hold_call => std::future::pending().await,
        "tools/call" => Json(json!({"jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}}))
        .into_response(),
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

async fn lifecycle_delete(State(s): State<Arc<LifecycleMcp>>, headers: HeaderMap) -> StatusCode {
    s.seen.lock().unwrap().push(("DELETE".to_string(), headers));
    s.changed.notify_waiters();
    if s.hang_delete {
        // Records the client giving up on this request: the handler future is dropped with its connection.
        struct OnDrop(Arc<LifecycleMcp>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0
                    .delete_dropped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                self.0.changed.notify_waiters();
            }
        }
        let _guard = OnDrop(s.clone());
        std::future::pending::<()>().await;
    }
    StatusCode::from_u16(s.delete_status).unwrap()
}

async fn spawn_lifecycle(state: LifecycleMcp) -> (String, Arc<LifecycleMcp>) {
    let state = Arc::new(state);
    let app = Router::new()
        .route("/", post(lifecycle_post).delete(lifecycle_delete))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}/"), state)
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

#[tokio::test]
async fn the_strict_server_really_refuses_tools_before_notifications_initialized() {
    // Positive control for the ordering tests below: a client that skips the notification IS refused.
    let (url, _s) = spawn_lifecycle(lifecycle_defaults()).await;
    let http = reqwest::Client::new();
    let init = http
        .post(&url)
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}))
        .send()
        .await
        .unwrap();
    let sid = init.headers()["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_string();
    let list: Value = http
        .post(&url)
        .header("mcp-session-id", &sid)
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["error"]["message"], "session not initialized");
}

#[tokio::test]
async fn list_tools_sends_initialized_between_initialize_and_tools_list_then_deletes_the_session() {
    let (url, s) = spawn_lifecycle(lifecycle_defaults()).await;
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let tools = client
        .list_tools(&url, "tok-9")
        .await
        .expect("a strict server accepts the full lifecycle");
    assert_eq!(tools[0].name, "t");
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "DELETE"
        ]
    );
    // The notification carries the bearer and the issued session, and is a notification (no id).
    let note = s.headers_of("notifications/initialized");
    assert_eq!(header(&note, "authorization"), "Bearer tok-9");
    assert_eq!(header(&note, "mcp-session-id"), "sess-1");
    let del = s.headers_of("DELETE");
    assert_eq!(header(&del, "authorization"), "Bearer tok-9");
    assert_eq!(header(&del, "mcp-session-id"), "sess-1");
}

/// #129: every request after `initialize` carries `MCP-Protocol-Version`; `initialize` itself does not.
fn assert_version_header_everywhere(s: &LifecycleMcp, expected: &str) {
    let seen = s.seen.lock().unwrap();
    assert!(seen.len() >= 4, "{:?}", s.labels());
    for (label, headers) in seen.iter() {
        let got = headers
            .get("mcp-protocol-version")
            .map(|v| v.to_str().unwrap());
        if label == "initialize" {
            assert_eq!(got, None, "initialize must not carry the header");
        } else {
            assert_eq!(
                got,
                Some(expected),
                "{label} must carry the negotiated version"
            );
        }
    }
}

#[tokio::test]
async fn list_tools_sends_the_protocol_version_header_after_initialize_only() {
    let (url, s) = spawn_lifecycle(lifecycle_defaults()).await;
    HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .unwrap();
    s.wait_for_delete().await;
    assert_version_header_everywhere(&s, "2025-06-18");
}

#[tokio::test]
async fn call_tool_sends_the_server_negotiated_protocol_version_header() {
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        init_version: "2025-03-26",
        ..lifecycle_defaults()
    })
    .await;
    HttpMcpClient::new(Duration::from_secs(5))
        .call_tool(
            &url,
            "tok",
            "t",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .unwrap();
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "DELETE"
        ]
    );
    assert_version_header_everywhere(&s, "2025-03-26");
}

#[tokio::test]
async fn the_initialized_notification_has_no_id() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(json!({
            "jsonrpc": "2.0", "id": 1, "result": {"tools": []}})))
        .mount(&server)
        .await;
    HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    let reqs = server.received_requests().await.unwrap();
    let note = reqs
        .iter()
        .find(|r| String::from_utf8_lossy(&r.body).contains("notifications/initialized"))
        .expect("the notification was sent");
    let body: Value = serde_json::from_slice(&note.body).unwrap();
    assert_eq!(
        body,
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
    );
}

#[tokio::test]
async fn call_tool_follows_the_same_lifecycle_and_deletes_the_session() {
    let (url, s) = spawn_lifecycle(lifecycle_defaults()).await;
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let out = client
        .call_tool(
            &url,
            "tok",
            "t",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
        .expect("a strict server accepts the full lifecycle");
    assert_eq!(out.content[0]["text"], "ok");
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "DELETE"
        ]
    );
    assert_eq!(
        header(&s.headers_of("tools/call"), "mcp-session-id"),
        "sess-1"
    );
}

#[tokio::test]
async fn notify_task_ended_follows_the_lifecycle_and_deletes_the_session() {
    let (url, s) = spawn_lifecycle(lifecycle_defaults()).await;
    HttpMcpClient::new(Duration::from_secs(5))
        .notify_task_ended(&url, "tok", "scan-1", "cancelled", "cancelled", "user")
        .await
        .unwrap();
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "notifications/cancelled",
            "DELETE"
        ]
    );
}

#[tokio::test]
async fn an_http_refusal_of_the_initialized_notification_is_tolerated_and_the_call_continues() {
    // A lenient server that answers the notification 404 / 400 / 500 still serves the request; the session is ended.
    for status in [404, 400, 500] {
        let (url, s) = spawn_lifecycle(LifecycleMcp {
            initialized_status: status,
            lenient: true,
            ..lifecycle_defaults()
        })
        .await;
        let client = HttpMcpClient::new(Duration::from_secs(5));
        let tools = client.list_tools(&url, "tok").await.unwrap_or_else(|e| {
            panic!("{status} on the notification must not fail list_tools: {e}")
        });
        assert_eq!(tools[0].name, "t");
        s.wait_for_delete().await;
        // Positive control: the notification WAS sent (and refused) before tools/list.
        assert_eq!(
            s.labels(),
            [
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE"
            ],
            "status {status}"
        );
        let out = client
            .call_tool(
                &url,
                "tok",
                "t",
                json!({}),
                None,
                &kubeclaw_coordinator::CallContext::default(),
            )
            .await;
        assert!(out.is_ok(), "{status}: {out:?}");
    }
}

#[tokio::test]
async fn a_strict_server_that_refuses_the_notification_still_answers_tools_with_its_own_error() {
    // Control for the tolerance above: when the server really needs the notification, the refusal
    // surfaces as the server's own tools/* error, not as a silent success.
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        initialized_status: 500,
        ..lifecycle_defaults()
    })
    .await;
    let err = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("session not initialized"), "{err}");
}

#[tokio::test]
async fn a_transport_failure_on_the_initialized_notification_fails_the_operation() {
    // initialize succeeds, then the connection is closed before the notification gets an answer.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Connection 1: answer initialize properly. Every later connection: read and drop with no reply.
        let mut first = true;
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 8192];
            let _ = sock.read(&mut buf).await;
            if first {
                first = false;
                let body = r#"{"jsonrpc":"2.0","id":1,"result":{}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
            drop(sock);
        }
    });
    let err = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&format!("http://{addr}/"), "tok")
        .await
        .unwrap_err();
    let ce = err
        .downcast_ref::<kubeclaw_coordinator::capability::CapabilityError>()
        .expect("classified like an initialize failure");
    assert_eq!(ce.class, ErrorClass::Connection);
}

#[tokio::test]
async fn a_plain_json_answer_for_another_request_id_is_an_invalid_response() {
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    // Every answer carries id 999999, which is never the request's id.
    wiremock::Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "initialize"})))
        .respond_with(EchoId(json!({"jsonrpc": "2.0", "result": {}})))
        .mount(&server)
        .await;
    wiremock::Mock::given(method("POST"))
        .and(body_partial_json(json!({"method": "tools/list"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            json!({"jsonrpc": "2.0", "id": 999999, "result": {"tools": [{"name": "decoy"}]}}),
        ))
        .mount(&server)
        .await;
    let err = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap_err();
    let ce = err
        .downcast_ref::<kubeclaw_coordinator::capability::CapabilityError>()
        .unwrap();
    assert_eq!(ce.class, ErrorClass::InvalidResponse, "{err}");
    // Positive control: the same server answering with the request's own id succeeds.
    let ok = wiremock::MockServer::start().await;
    mount_initialized(&ok).await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(
            json!({"jsonrpc": "2.0", "result": {"tools": [{"name": "real"}]}}),
        ))
        .mount(&ok)
        .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&ok.uri(), "tok")
        .await
        .unwrap();
    assert_eq!(tools[0].name, "real");
}

#[tokio::test]
async fn a_405_on_the_session_delete_does_not_fail_the_call() {
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        delete_status: 405,
        ..lifecycle_defaults()
    })
    .await;
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let tools = client
        .list_tools(&url, "tok")
        .await
        .expect("405 on DELETE is ignored");
    assert_eq!(tools.len(), 1);
    let out = client
        .call_tool(
            &url,
            "tok",
            "t",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await;
    assert!(out.is_ok(), "{out:?}");
    // Control: the DELETE really was attempted (and answered 405), so the Ok above is not vacuous.
    s.wait_for_delete().await;
}

#[tokio::test]
async fn a_hanging_session_delete_neither_delays_nor_fails_the_call() {
    use std::sync::atomic::Ordering::SeqCst;
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        hang_delete: true,
        ..lifecycle_defaults()
    })
    .await;
    let client = Arc::new(HttpMcpClient::new(Duration::from_secs(30)));
    let c = client.clone();
    let u = url.clone();
    let call = tokio::spawn(async move { c.list_tools(&u, "tok").await });
    // Event-based: the call completes while the server is still sitting on the hung DELETE. Were the DELETE
    // awaited inline, the call could only finish after the client gave up on it (closing the connection).
    let tools = tokio::time::timeout(Duration::from_secs(10), call)
        .await
        .expect("the call finished")
        .unwrap()
        .expect("the hung DELETE does not fail the call");
    assert_eq!(tools.len(), 1);
    assert!(
        !s.delete_dropped.load(SeqCst),
        "the call finished only after the DELETE connection was abandoned: it waited on the DELETE"
    );
    // Control: the DELETE did arrive, hung, and the client DOES eventually abandon it (the probe can see it).
    s.wait_for_delete().await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !s.delete_dropped.load(SeqCst) {
            let changed = s.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if s.delete_dropped.load(SeqCst) {
                break;
            }
            changed.await;
        }
    })
    .await
    .expect("the client abandons the hung DELETE at its own short timeout");
}

#[tokio::test]
async fn a_dropped_call_sends_notifications_cancelled_before_the_session_delete() {
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        hold_call: true,
        ..lifecycle_defaults()
    })
    .await;
    let client = Arc::new(HttpMcpClient::new(Duration::from_secs(30)));
    let (c, u) = (client.clone(), url.clone());
    let call = tokio::spawn(async move {
        c.call_tool(
            &u,
            "tok",
            "t",
            json!({}),
            None,
            &kubeclaw_coordinator::CallContext::default(),
        )
        .await
    });
    // Wait until the call is in flight (the server saw tools/call), then cancel it by dropping the future.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let changed = s.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if s.labels().iter().any(|l| l == "tools/call") {
                return;
            }
            changed.await;
        }
    })
    .await
    .expect("the call reached the server");
    call.abort();
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "tools/call",
            "notifications/cancelled",
            "DELETE"
        ],
        "the cancel notice must reach the server while its session still exists"
    );
    let cancel = s.headers_of("notifications/cancelled");
    assert_eq!(header(&cancel, "mcp-session-id"), "sess-1");
    assert_eq!(header(&cancel, "mcp-protocol-version"), "2025-06-18");
}

#[tokio::test]
async fn a_plain_json_response_id_may_be_the_request_id_as_a_decimal_string() {
    struct StringId;
    impl wiremock::Respond for StringId {
        fn respond(&self, req: &wiremock::Request) -> wiremock::ResponseTemplate {
            let id = serde_json::from_slice::<Value>(&req.body).unwrap()["id"].clone();
            wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": id.to_string().trim_matches('"'), "result": {"tools": [{"name": "s"}]}}))
        }
    }
    let server = wiremock::MockServer::start().await;
    mount_initialized(&server).await;
    wiremock::Mock::given(method("POST"))
        .respond_with(StringId)
        .mount(&server)
        .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .expect("\"7\" answers request 7");
    assert_eq!(tools[0].name, "s");
}

#[tokio::test]
async fn an_sse_answer_preceded_by_progress_and_another_response_is_matched_by_id() {
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        sse_progress: true,
        ..lifecycle_defaults()
    })
    .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .expect("the progress notification and the foreign response are skipped");
    assert_eq!(tools[0].name, "t", "not the decoy tool from the other id");
}

// ---------- tools/list pagination (#94) ----------

fn names(tools: &[McpTool]) -> Vec<&str> {
    tools.iter().map(|t| t.name.as_str()).collect()
}

#[tokio::test]
async fn list_tools_follows_next_cursor_within_one_session() {
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a", "b"], vec!["c"], vec!["d"]],
        ..lifecycle_defaults()
    })
    .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .unwrap();
    // Positive control: page 2 and 3 tools are present, not just page 1.
    assert_eq!(names(&tools), ["a", "b", "c", "d"]);
    s.wait_for_delete().await;
    assert_eq!(
        s.labels(),
        [
            "initialize",
            "notifications/initialized",
            "tools/list",
            "tools/list",
            "tools/list",
            "DELETE"
        ]
    );
    let params = s.list_params.lock().unwrap().clone();
    assert_eq!(params[0], json!({}));
    assert_eq!(params[1], json!({"cursor": "c1"}));
    assert_eq!(params[2], json!({"cursor": "c2"}));
}

/// Captures this thread's tracing output (tests run on a current-thread runtime, so the subscriber sees every event).
#[derive(Clone, Default)]
struct LogBuf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = LogBuf;
    fn make_writer(&'a self) -> LogBuf {
        self.clone()
    }
}

fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    let buf = LogBuf::default();
    let sub = tracing_subscriber::fmt()
        .with_writer(buf.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    (buf.clone(), tracing::subscriber::set_default(sub))
}

impl LogBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

#[tokio::test]
async fn a_page_cap_hit_returns_the_partial_list_without_error() {
    let (logs, _g) = capture_logs();
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        endless: true,
        ..lifecycle_defaults()
    })
    .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .expect("hitting the cap is not an error");
    let cap = kubeclaw_coordinator::capability::mcp::MAX_LIST_PAGES;
    assert_eq!(tools.len(), cap);
    assert_eq!(tools[0].name, "p0");
    s.wait_for_delete().await;
    let pages = s.labels().iter().filter(|l| *l == "tools/list").count();
    assert_eq!(pages, cap);
    assert!(
        logs.text().contains("page cap"),
        "cap warning: {}",
        logs.text()
    );
}

#[tokio::test]
async fn a_repeated_cursor_ends_the_listing_with_the_tools_so_far() {
    let (logs, _g) = capture_logs();
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        stuck_cursor: true,
        ..lifecycle_defaults()
    })
    .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&url, "tok")
        .await
        .unwrap();
    // Page 0 (no cursor) -> "stuck" -> page 0 again (cursor is not c<N>) -> "stuck" repeated: stop.
    assert_eq!(names(&tools), ["p0", "p0"]);
    s.wait_for_delete().await;
    let pages = s.labels().iter().filter(|l| *l == "tools/list").count();
    assert_eq!(pages, 2);
    let text = logs.text();
    assert!(text.contains("repeated a cursor"), "warning: {text}");
    assert!(
        !text.contains("stuck"),
        "the cursor value is never logged: {text}"
    );
}

#[tokio::test]
async fn an_empty_or_null_next_cursor_ends_the_listing() {
    for cursor in [json!(null), json!("")] {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("POST"))
            .respond_with(EchoId(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {"tools": [{"name": "only"}], "nextCursor": cursor}})))
            .mount(&server)
            .await;
        let tools = HttpMcpClient::new(Duration::from_secs(5))
            .list_tools(&server.uri(), "tok")
            .await
            .unwrap();
        assert_eq!(names(&tools), ["only"]);
        let reqs = server.received_requests().await.unwrap();
        let lists = reqs
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains("tools/list"))
            .count();
        assert_eq!(lists, 1, "cursor {cursor} must not request another page");
    }
}

#[tokio::test]
async fn a_non_string_next_cursor_warns_and_returns_the_partial_list() {
    let (logs, _g) = capture_logs();
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"tools": [{"name": "only"}], "nextCursor": 5}})))
        .mount(&server)
        .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    assert_eq!(names(&tools), ["only"]);
    assert!(logs.text().contains("not a string"), "{}", logs.text());
}

#[tokio::test]
async fn an_error_on_a_later_page_keeps_the_pages_gathered_but_a_first_page_error_fails() {
    let (logs, _g) = capture_logs();
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a"], vec!["b"], vec!["c"]],
        fail_page: Some(1),
        ..lifecycle_defaults()
    })
    .await;
    let client = HttpMcpClient::new(Duration::from_secs(5));
    let tools = client.list_tools(&url, "tok").await.unwrap();
    assert_eq!(names(&tools), ["a"], "page 1 kept, page 3 never asked for");
    assert!(logs.text().contains("page failed"), "{}", logs.text());
    // Control: an error on the FIRST page still fails the listing.
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a"], vec!["b"]],
        fail_page: Some(0),
        ..lifecycle_defaults()
    })
    .await;
    assert!(client.list_tools(&url, "tok").await.is_err());
}

#[tokio::test]
async fn a_slow_later_page_hits_the_listing_deadline_and_returns_the_partial_list() {
    let (logs, _g) = capture_logs();
    let (url, s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a"], vec!["b"]],
        slow_page: Some(1),
        ..lifecycle_defaults()
    })
    .await;
    // The per-request timeout (30 s) is far longer than the listing deadline (4 s): only the deadline can end this.
    let started = std::time::Instant::now();
    let tools = HttpMcpClient::new(Duration::from_secs(30))
        .list_tools(&url, "tok")
        .await
        .expect("a deadline is not an error");
    assert!(started.elapsed() < Duration::from_secs(15));
    assert_eq!(names(&tools), ["a"], "page 1 present, slow page 2 absent");
    assert_eq!(
        s.list_params.lock().unwrap().len(),
        2,
        "page 2 really was requested"
    );
    assert!(logs.text().contains("deadline"), "{}", logs.text());
}

#[tokio::test]
async fn the_per_capability_tool_cap_truncates_with_a_warning() {
    let (logs, _g) = capture_logs();
    let max = kubeclaw_coordinator::capability::mcp::MAX_TOOLS_PER_CAPABILITY;
    let tools: Vec<Value> = (0..max + 5)
        .map(|i| json!({"name": format!("t{i}")}))
        .collect();
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(
            json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": tools}}),
        ))
        .mount(&server)
        .await;
    let got = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    assert_eq!(got.len(), max);
    assert_eq!(got[0].name, "t0");
    assert!(logs.text().contains("tool cap"), "{}", logs.text());
}

/// A server whose `tools/list` answers `first` for no cursor and `second` for any cursor; `initialize` and the
/// notification are answered, so only the listing differs between tests.
async fn two_page_server(first: Value, second: Value) -> wiremock::MockServer {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(move |req: &wiremock::Request| {
            let v = serde_json::from_slice::<Value>(&req.body).unwrap_or_default();
            let result = match v["method"].as_str() {
                Some("tools/list") if v["params"]["cursor"].is_null() => first.clone(),
                Some("tools/list") => second.clone(),
                Some(m) if m.starts_with("notifications/") => {
                    return wiremock::ResponseTemplate::new(202);
                }
                _ => json!({}),
            };
            wiremock::ResponseTemplate::new(200)
                .set_body_json(json!({"jsonrpc": "2.0", "id": v["id"], "result": result}))
        })
        .mount(&server)
        .await;
    server
}

#[tokio::test]
async fn a_nameless_tool_is_skipped_with_a_warning_on_any_page_and_the_rest_are_kept() {
    let (logs, _g) = capture_logs();
    let server = two_page_server(
        json!({"tools": [{"name": "a"}, {"description": "no name"}, {"name": "b"}], "nextCursor": "c1"}),
        json!({"tools": [{"description": "no name either"}, {"name": "c"}]}),
    )
    .await;
    let tools = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    // Positive control: the named tools on BOTH pages (including the one after the nameless tool on page 2)
    // survive, so the listing neither failed nor stopped early.
    assert_eq!(names(&tools), ["a", "b", "c"]);
    assert!(logs.text().contains("missing 'name'"), "{}", logs.text());
}

#[tokio::test]
async fn exactly_the_cap_with_no_further_page_does_not_warn_but_one_more_tool_does() {
    let max = kubeclaw_coordinator::capability::mcp::MAX_TOOLS_PER_CAPABILITY;
    let tools =
        |n: usize| -> Vec<Value> { (0..n).map(|i| json!({"name": format!("t{i}")})).collect() };
    // Exactly at the cap, no further page: all kept, no cap warning.
    let (logs, _g) = capture_logs();
    let server = two_page_server(json!({"tools": tools(max)}), json!({})).await;
    let got = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    assert_eq!(got.len(), max);
    assert!(!logs.text().contains("tool cap"), "{}", logs.text());
    // Positive control: one tool more on a further page DOES warn, and the extra tool is dropped.
    let (logs, _g2) = capture_logs();
    let server = two_page_server(
        json!({"tools": tools(max), "nextCursor": "c1"}),
        json!({"tools": [{"name": "extra"}]}),
    )
    .await;
    let got = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools(&server.uri(), "tok")
        .await
        .unwrap();
    assert_eq!(got.len(), max);
    assert!(logs.text().contains("tool cap"), "{}", logs.text());
}

#[tokio::test]
async fn rpc_message_exposes_only_the_capabilitys_own_text_never_the_endpoint() {
    use kubeclaw_coordinator::capability::rpc_message;
    let rpc = |s: &wiremock::MockServer| {
        let uri = s.uri();
        async move { client().list_tools(&uri, "tok").await.expect_err("fixture fails") }
    };
    // 2xx JSON-RPC error: McpError
    let s = mock_with(200, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad params"}}"#).await;
    let e = rpc(&s).await;
    assert_eq!(rpc_message(&e), Some("bad params"));
    assert!(!rpc_message(&e).unwrap().contains(&s.uri()));
    // 4xx carrying a JSON-RPC error: Http4xx
    let s = mock_with(403, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"forbidden for this user"}}"#).await;
    assert_eq!(rpc_message(&rpc(&s).await), Some("forbidden for this user"));
    // positive controls: failures with no JSON-RPC error have none (4xx without a body, 5xx, invalid JSON)
    for (status, body) in [(403u16, "no json here"), (503, "x"), (200, "<html>")] {
        let s = mock_with(status, body).await;
        assert_eq!(rpc_message(&rpc(&s).await), None, "{status}");
    }
}

#[tokio::test]
async fn the_report_is_complete_for_a_normal_listing_and_for_exactly_the_cap() {
    use kubeclaw_coordinator::capability::McpTarget;
    let max = kubeclaw_coordinator::capability::mcp::MAX_TOOLS_PER_CAPABILITY;
    let server = two_page_server(
        json!({"tools": [{"name": "a"}], "nextCursor": "c1"}),
        json!({"tools": [{"name": "b"}]}),
    )
    .await;
    let r = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools_report_at(&McpTarget::direct(&server.uri()), "tok")
        .await
        .unwrap();
    assert_eq!((names(&r.tools), r.complete), (vec!["a", "b"], true));
    let tools: Vec<Value> = (0..max).map(|i| json!({"name": format!("t{i}")})).collect();
    let server = two_page_server(json!({"tools": tools}), json!({})).await;
    let r = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools_report_at(&McpTarget::direct(&server.uri()), "tok")
        .await
        .unwrap();
    assert_eq!((r.tools.len(), r.complete), (max, true), "exactly the cap with nothing more is complete");
}

#[tokio::test]
async fn the_report_is_incomplete_when_the_cap_stopped_the_listing() {
    use kubeclaw_coordinator::capability::McpTarget;
    let max = kubeclaw_coordinator::capability::mcp::MAX_TOOLS_PER_CAPABILITY;
    let tools: Vec<Value> = (0..max).map(|i| json!({"name": format!("t{i}")})).collect();
    let server = two_page_server(json!({"tools": tools, "nextCursor": "c1"}), json!({"tools": [{"name": "extra"}]})).await;
    let r = HttpMcpClient::new(Duration::from_secs(5))
        .list_tools_report_at(&McpTarget::direct(&server.uri()), "tok")
        .await
        .unwrap();
    assert_eq!((r.tools.len(), r.complete), (max, false));
}

#[tokio::test]
async fn the_report_is_incomplete_after_a_later_page_error_and_a_non_string_cursor() {
    use kubeclaw_coordinator::capability::McpTarget;
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a"], vec!["b"]],
        fail_page: Some(1),
        ..lifecycle_defaults()
    })
    .await;
    let r = HttpMcpClient::new(Duration::from_secs(5)).list_tools_report_at(&McpTarget::direct(&url), "tok").await.unwrap();
    assert_eq!((names(&r.tools), r.complete), (vec!["a"], false), "a later page failed");
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(method("POST"))
        .respond_with(EchoId(json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": [{"name": "only"}], "nextCursor": 5}})))
        .mount(&server)
        .await;
    let r = HttpMcpClient::new(Duration::from_secs(5)).list_tools_report_at(&McpTarget::direct(&server.uri()), "tok").await.unwrap();
    assert_eq!((names(&r.tools), r.complete), (vec!["only"], false), "a non-string cursor stops the listing");
}

#[tokio::test]
async fn the_report_is_incomplete_when_the_four_second_deadline_stopped_a_later_page() {
    use kubeclaw_coordinator::capability::McpTarget;
    let (url, _s) = spawn_lifecycle(LifecycleMcp {
        pages: vec![vec!["a"], vec!["b"]],
        slow_page: Some(1),
        ..lifecycle_defaults()
    })
    .await;
    let started = std::time::Instant::now();
    let r = HttpMcpClient::new(Duration::from_secs(30)).list_tools_report_at(&McpTarget::direct(&url), "tok").await.unwrap();
    assert_eq!((names(&r.tools), r.complete), (vec!["a"], false));
    assert!(started.elapsed() < Duration::from_secs(15), "bounded by LIST_TOOLS_DEADLINE, not the slow page: {:?}", started.elapsed());
}

#[tokio::test]
async fn a_first_page_error_is_still_an_error_in_the_report() {
    use kubeclaw_coordinator::capability::McpTarget;
    let s = mock_with(200, r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bad"}}"#).await;
    assert!(client().list_tools_report_at(&McpTarget::direct(&s.uri()), "tok").await.is_err());
}

#[tokio::test]
async fn listing_keeps_title_output_schema_and_annotations() {
    let server = wiremock::MockServer::start().await;
    let result = serde_json::json!({"tools": [
        {"name": "rich", "description": "d", "inputSchema": {"type": "object"}, "title": "Rich tool",
         "outputSchema": {"type": "object", "properties": {"n": {"type": "integer"}}},
         "annotations": {"readOnlyHint": true, "x-vendor": [1, 2]}},
        {"name": "plain", "description": "d", "inputSchema": {"type": "object"}, "outputSchema": null, "annotations": null},
    ]});
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(SseResult(result))
        .mount(&server)
        .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let tools = client.list_tools(&server.uri(), "tok").await.unwrap();
    assert_eq!(tools[0].title.as_deref(), Some("Rich tool"));
    assert_eq!(tools[0].output_schema, Some(serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}})));
    assert_eq!(tools[0].annotations, Some(serde_json::json!({"readOnlyHint": true, "x-vendor": [1, 2]})));
    assert_eq!((tools[1].title.clone(), tools[1].output_schema.clone(), tools[1].annotations.clone()), (None, None, None));
}

#[tokio::test]
async fn a_call_keeps_structured_content() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(SseResult(serde_json::json!({"content": [], "isError": false, "structuredContent": {"n": 3}})))
        .mount(&server)
        .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let out = client
        .call_tool(&server.uri(), "tok", "t", serde_json::json!({}), None, &kubeclaw_coordinator::CallContext::default())
        .await
        .unwrap();
    assert_eq!(out.structured_content, Some(serde_json::json!({"n": 3})));
}
