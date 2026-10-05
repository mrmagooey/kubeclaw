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
