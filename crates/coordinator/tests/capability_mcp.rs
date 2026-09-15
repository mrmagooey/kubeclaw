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
