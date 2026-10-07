//! Wiremock-based tests for `HttpMcpClient` against a fake MCP server —
//! the same treatment `AnthropicProvider` gets from the broker side in
//! `crates/coordinator/src/llm/anthropic.rs`'s `broker_tests`.

use kubeclaw_coordinator::{CapabilityClient, HttpMcpClient};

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
