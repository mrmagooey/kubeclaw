use axum::body::Body;
use axum::http::{Request, StatusCode};
use fake_llm::app;
use http_body_util::BodyExt;
use tower::ServiceExt;

#[tokio::test]
async fn plain_turn_streams_echo_over_sse() {
    let body = serde_json::json!({
        "model": "test-model",
        "stream": true,
        "messages": [{"role": "user", "content": "hello there"}]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(
        text.contains("event: content_block_delta"),
        "not a real SSE stream: {text}"
    );
    assert!(
        text.contains("\"text\":\"echo: hello there\""),
        "delta didn't carry the expected echoed text: {text}"
    );
    assert!(
        text.contains("event: message_stop"),
        "stream never terminated with message_stop: {text}"
    );
}

#[tokio::test]
async fn tool_trigger_returns_tool_use_block_non_streaming() {
    let body = serde_json::json!({
        "stream": false,
        "messages": [{"role": "user", "content": "CALL_TOOL:http_get:{\"path\":\"/get\"}"}]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["stop_reason"], "tool_use");
    assert_eq!(v["content"][0]["type"], "tool_use");
    assert_eq!(v["content"][0]["name"], "http_get");
}

#[tokio::test]
async fn debug_headers_echoes_the_last_messages_request_headers() {
    let router = app();
    let body = serde_json::json!({
        "stream": false,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .header("x-kubeclaw-token", "a-fake-capability-token")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    let debug_req = Request::builder()
        .method("GET")
        .uri("/debug/headers")
        .body(Body::empty())
        .unwrap();
    let debug_resp = router.oneshot(debug_req).await.unwrap();
    assert_eq!(debug_resp.status(), StatusCode::OK);
    let bytes = debug_resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let headers = v["headers"]
        .as_array()
        .expect("headers field must be an array");
    assert!(
        headers
            .iter()
            .any(|h| h[0] == "x-kubeclaw-token" && h[1] == "a-fake-capability-token"),
        "expected the credential header from the /v1/messages call to be echoed back, got: {v}"
    );
}

#[tokio::test]
async fn malformed_tool_directive_is_rejected_with_400() {
    let body = serde_json::json!({
        "stream": false,
        "messages": [{"role": "user", "content": "CALL_TOOL:noargs"}]
    });
    let req = Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app().oneshot(req).await.unwrap();
    assert_eq!(
        resp.status(),
        StatusCode::BAD_REQUEST,
        "a malformed CALL_TOOL directive must fail loudly, not silently echo"
    );
}
