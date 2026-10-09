//! Wiremock-based tests for `HttpMcpClient` against a fake MCP server —
//! the same treatment `AnthropicProvider` gets from the broker side in
//! `crates/coordinator/src/llm/anthropic.rs`'s `broker_tests`.

use kubeclaw_coordinator::capability::{classify, ErrorClass};
use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};
use wiremock::matchers::{body_partial_json, method};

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
    // initialize
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                       "serverInfo": {"name": "fake", "version": "1"}}
        })),
    )
    .mount(&server)
    .await;
    // tools/list
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/list"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "result": {"tools": [{"name": "search", "description": "find things",
                                  "inputSchema": {"type": "object"}}]}
        })),
    )
    .mount(&server)
    .await;
    // tools/call
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 3,
            "result": {"content": [{"type": "text", "text": "found it"}], "isError": false}
        })),
    )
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
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "error": {"code": -32601, "message": "method not found"}
            })),
        )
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
    let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n";
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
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
    // Built by concatenation rather than a multi-line literal: SSE treats
    // leading whitespace as significant, so an indented "data:" line is
    // correctly NOT a data field, and a continued string literal would
    // smuggle the source indentation into the payload.
    let body = concat!(
        "event: message\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[",
        "{\"name\":\"search\",\"description\":\"find things\",",
        "\"inputSchema\":{\"type\":\"object\",\"properties\":",
        "{\"q\":{\"type\":\"string\"}}}}]}}\n\n"
    );
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(body),
        )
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

    // Positive control: a small body through the identical path succeeds, so
    // the assertion above is about the cap and not about the client being
    // broken for every response.
    let small = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "result": {"tools": []}
            })),
        )
        .mount(&small)
        .await;
    assert!(client.list_tools(&small.uri(), "tok").await.is_ok());
}

/// Only `tools/call` carries `x-kubeclaw-delegation` (never `initialize` or
/// `tools/list`, which never need nested authority); `None` sends no header.
#[tokio::test]
async fn only_tools_call_carries_the_delegation_header() {
    let server = wiremock::MockServer::start().await;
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
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})),
        )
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
        )
        .await
        .unwrap();
    client
        .call_tool(&server.uri(), "tok", "t", serde_json::json!({}), None)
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
    let by_method: Vec<(String, Option<String>)> =
        reqs.iter().map(|r| (method_of(r), header_for(r))).collect();
    assert_eq!(
        by_method,
        vec![
            ("initialize".into(), None),
            ("tools/list".into(), None),
            ("initialize".into(), None),
            ("tools/call".into(), Some("dtok".into())),
            ("initialize".into(), None),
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
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "result": result
                })),
            )
            .mount(&server)
            .await;
        let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
        let out = client
            .call_tool(&server.uri(), "tok", "t", serde_json::json!({}), None)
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
        .call_tool(&ok_uri, "tok", "fast", json!({}), None)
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
    assert_eq!(ok_server.methods(), vec!["initialize", "tools/call"]);
}

#[tokio::test]
async fn a_call_that_errors_sends_no_cancellation_but_a_dropped_one_does() {
    let (uri, server) = spawn_mcp(true).await;
    let client = Arc::new(HttpMcpClient::new(Duration::from_secs(60)));
    // The server answers `bad` with a JSON-RPC error: `send` returns Err, the guard is disarmed.
    let err = client
        .call_tool(&uri, "tok", "bad", json!({}), None)
        .await
        .expect_err("a JSON-RPC error is an Err");
    assert!(err.to_string().contains("boom"), "{err}");
    // Positive control on the SAME server: a held call that is dropped DOES notify.
    let c = client.clone();
    let u = uri.clone();
    let call = tokio::spawn(async move { c.call_tool(&u, "tok", "slow", json!({}), None).await });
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
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
        })))
        .mount(&server).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "tools/call"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "result": {"content": [{"type": "text", "text": "started"}], "isError": false,
                       "_meta": {"kubeclaw/task": {"external_id": "x-1", "deadline_seconds": 60, "description": "d"}}}
        })))
        .mount(&server).await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    let out = client
        .call_tool_with_meta(&server.uri(), "tok", "slow", serde_json::json!({}), None)
        .await
        .unwrap();
    assert_eq!(out.result.content[0]["text"], "started");
    assert_eq!(
        out.meta.as_ref().unwrap()["kubeclaw/task"]["external_id"],
        "x-1"
    );
    // The plain call returns the same result and has nowhere to put the meta (hooks use this one).
    let plain = client
        .call_tool(&server.uri(), "tok", "slow", serde_json::json!({}), None)
        .await
        .unwrap();
    assert_eq!(plain.content[0]["text"], "started");
    // A result with no _meta: None, not an empty object (positive control for the Some above).
    let server2 = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
        })))
        .mount(&server2).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "tools/call"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 2, "result": {"content": [], "isError": false}
        })),
    )
    .mount(&server2)
    .await;
    let none = client
        .call_tool_with_meta(&server2.uri(), "tok", "slow", serde_json::json!({}), None)
        .await
        .unwrap();
    assert!(none.meta.is_none());
}

#[tokio::test]
async fn notify_task_ended_sends_one_bearer_authenticated_notification_with_no_id() {
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
        })))
        .mount(&server).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(202))
    .mount(&server)
    .await;
    let client = HttpMcpClient::new(std::time::Duration::from_secs(5));
    client
        .notify_task_ended(&server.uri(), "tok-1", "scan-9", "timed_out")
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
        serde_json::json!({"external_id": "scan-9", "status": "timed_out"})
    );
    assert_eq!(note.headers.get("authorization").unwrap(), "Bearer tok-1");
    assert!(
        note.headers.get("x-kubeclaw-delegation").is_none(),
        "no delegation travels with a notification"
    );
    // A refusal by the capability is an Err (the sweeper counts it as a failed attempt).
    let refusing = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(serde_json::json!({"method": "initialize"})))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
        })))
        .mount(&refusing).await;
    wiremock::Mock::given(wiremock::matchers::body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(500))
    .mount(&refusing)
    .await;
    assert!(client
        .notify_task_ended(&refusing.uri(), "tok", "x", "cancelled")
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
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"jsonrpc":"2.0","id":1,"result":{"tools":[]}})),
        )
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
    // tools/list without a `tools` array, and a tool without a name
    for tools_result in [
        serde_json::json!({}),
        serde_json::json!({"tools": [{"description": "nameless"}]}),
    ] {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(body_partial_json(
            serde_json::json!({"method": "initialize"}),
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}})),
        )
        .mount(&server)
        .await;
        wiremock::Mock::given(body_partial_json(
            serde_json::json!({"method": "tools/list"}),
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"jsonrpc":"2.0","id":2,"result":tools_result})),
        )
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
        .notify_task_ended(&server.uri(), "tok", "ext", "failed")
        .await
        .unwrap_err();
    assert_eq!(classify(&e), Some((ErrorClass::Http5xx, Some(503))));
    // initialize ok, the notification itself refused with 404
    let server = wiremock::MockServer::start().await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "initialize"}),
    ))
    .respond_with(
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}})),
    )
    .mount(&server)
    .await;
    wiremock::Mock::given(body_partial_json(
        serde_json::json!({"method": "notifications/cancelled"}),
    ))
    .respond_with(wiremock::ResponseTemplate::new(404))
    .mount(&server)
    .await;
    let e = client()
        .notify_task_ended(&server.uri(), "tok", "ext", "failed")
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
        )
        .await
        .unwrap_err();
    assert_eq!(classify(&e), Some((ErrorClass::ConnectRefused, None)));
}
