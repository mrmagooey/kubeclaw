use axum::body::Body;
use axum::http::{Request, StatusCode};
use fake_llm::app;
use futures::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use tokio_tungstenite::tungstenite::Message as WsMessage;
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

/// Extracts every SSE `data:` payload for `content_block_delta` events
/// whose `delta.type` is `input_json_delta`, in order -- the fragments an
/// `AnthropicProvider`-shaped consumer would accumulate into `json_buf`
/// before parsing at `content_block_stop`.
fn input_json_delta_fragments(sse_text: &str) -> Vec<String> {
    sse_text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter(|v| v["type"] == "content_block_delta" && v["delta"]["type"] == "input_json_delta")
        .map(|v| {
            v["delta"]["partial_json"]
                .as_str()
                .unwrap_or("")
                .to_string()
        })
        .collect()
}

#[tokio::test]
async fn a_streamed_tool_call_fragments_its_arguments_across_multiple_events() {
    // Task 10 review fix: the fake previously emitted a tool call's whole
    // JSON `input` as a single `input_json_delta`, so nothing exercised
    // `AnthropicProvider`'s multi-fragment reassembly path end-to-end --
    // only its own unit test (with hand-built fragments) proved that logic
    // worked at all. This asserts the fake genuinely drives that shape.
    let body = serde_json::json!({
        "stream": true,
        "messages": [{"role": "user", "content": "CALL_TOOL:http_get:{\"path\":\"/get\",\"query\":{\"a\":1}}"}]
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

    let fragments = input_json_delta_fragments(&text);
    assert!(
        fragments.len() >= 2,
        "expected the tool call's arguments split across >=2 input_json_delta events, got {}: {text}",
        fragments.len()
    );
    // Positive control: naively wrapping the same whole blob in two events
    // (e.g. [whole, ""]) would also pass a bare length check -- so also
    // confirm no single fragment already carries the complete JSON on its
    // own, and that the fragments really do reassemble into it.
    let whole = fragments.concat();
    let parsed: serde_json::Value =
        serde_json::from_str(&whole).expect("reassembled fragments must be valid JSON");
    assert_eq!(
        parsed,
        serde_json::json!({"path": "/get", "query": {"a": 1}})
    );
    assert!(
        fragments.iter().all(|f| f != &whole),
        "no single fragment may already be the complete arguments blob: {fragments:?}"
    );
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

/// D3 (docs/specs/2026-09-30-v2-broker-websocket.md): a real client-side
/// WS upgrade against `/ws-echo`, round-tripping a text frame end to end
/// -- `oneshot` (every other test in this file) never actually switches
/// the connection's protocol, so this is the one route that needs a real
/// bound listener. Also confirms the handshake landed on the SAME
/// `last_headers`/`GET /debug/headers` surface the HTTP routes use (see
/// `debug_headers_echoes_the_last_messages_request_headers` above), by
/// reusing the identical `AppState` (a clone of the same `Router`, not a
/// second `app()` call) for both the served listener and the follow-up
/// `oneshot` check.
#[tokio::test]
async fn ws_echo_round_trips_a_text_frame_and_records_the_handshake_headers() {
    let router = app();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let served = router.clone();
    tokio::spawn(async move {
        axum::serve(listener, served).await.unwrap();
    });

    let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws-echo"))
        .await
        .expect("ws upgrade against /ws-echo failed");
    ws.send(WsMessage::Text("e2e-ping".into())).await.unwrap();
    let reply = ws
        .next()
        .await
        .expect("connection closed before echoing")
        .expect("ws read error");
    assert_eq!(
        reply.into_text().unwrap(),
        "e2e-ping",
        "the echoed text frame must match what was sent"
    );

    let debug_req = Request::builder()
        .method("GET")
        .uri("/debug/headers")
        .body(Body::empty())
        .unwrap();
    let debug_resp = router.oneshot(debug_req).await.unwrap();
    let bytes = debug_resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let headers = v["headers"]
        .as_array()
        .expect("headers field must be an array");
    assert!(
        headers.iter().any(|h| h[0] == "upgrade"
            && h[1]
                .as_str()
                .unwrap_or("")
                .eq_ignore_ascii_case("websocket")),
        "expected the WS handshake's Upgrade header to be recorded, got: {v}"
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

fn plain_request(text: &str) -> Request<Body> {
    let body = serde_json::json!({
        "stream": false,
        "messages": [{"role": "user", "content": text}]
    });
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn delay_ms_holds_the_response_then_replies_normally() {
    let started = std::time::Instant::now();
    let resp = app()
        .oneshot(plain_request("DELAY_MS:500 hello"))
        .await
        .unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(500),
        "responded after only {:?}",
        started.elapsed()
    );
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("echo: DELAY_MS:500 hello"));
}

#[tokio::test]
async fn delay_ms_holds_a_chat_completion_too_and_a_drop_ends_the_wait() {
    let chat = |text: &str| {
        let body = serde_json::json!({"model": "fake-chat-1", "messages": [{"role": "user", "content": text}]});
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let started = std::time::Instant::now();
    let resp = app().oneshot(chat("DELAY_MS:400 hi")).await.unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(400), "responded after only {:?}", started.elapsed());
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&bytes).contains("fake chat reply to: DELAY_MS:400 hi"));
    let r = tokio::time::timeout(std::time::Duration::from_millis(200), app().oneshot(chat("DELAY_MS:600000"))).await;
    assert!(r.is_err(), "a dropped chat request stops waiting");
}

#[tokio::test]
async fn a_dropped_request_stops_the_delay() {
    // Dropping the in-flight future (what axum does on client disconnect)
    // must end the wait at once, not after the 10 minute cap.
    let fut = app().oneshot(plain_request("DELAY_MS:600000"));
    let started = std::time::Instant::now();
    let r = tokio::time::timeout(std::time::Duration::from_millis(200), fut).await;
    assert!(r.is_err(), "should still be waiting");
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

#[tokio::test]
async fn cut_at_limit_streams_a_max_tokens_stop_and_the_call_recorder_keeps_max_tokens() {
    let app = app();
    let post = |app: axum::Router, stream: bool, max: Option<u64>| async move {
        let mut body = serde_json::json!({"stream": stream, "messages": [{"role": "user", "content": "CUT_AT_LIMIT"}]});
        if let Some(m) = max {
            body["max_tokens"] = serde_json::json!(m);
        }
        let req = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap()
    };
    let sse = post(app.clone(), true, Some(3000)).await;
    assert!(sse.contains("\"stop_reason\":\"max_tokens\""), "{sse}");
    assert!(sse.contains("partial reply that stopped at the output limit"), "{sse}");
    let plain: serde_json::Value = serde_json::from_str(&post(app.clone(), false, None).await).unwrap();
    assert_eq!(plain["stop_reason"], "max_tokens");
    let calls = app
        .oneshot(Request::get("/debug/calls").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&calls.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["calls"][0]["max_tokens"], 3000, "the recorded limit");
    assert!(v["calls"][1]["max_tokens"].is_null(), "absent when the request had none (control)");
}

/// docs/specs/2026-11-08-v2-parallel-tool-calls.md 12.1: `CALL_TOOLS:` over HTTP, non-streaming and streaming.
#[tokio::test]
async fn call_tools_returns_one_tool_use_block_per_element_over_both_wire_shapes() {
    let directive = r#"CALL_TOOLS:[{"name":"echo__sleep","input":{"ms":40}},{"name":"echo__sleep_serial","input":{"ms":1}}]"#;
    let post = |stream: bool| {
        let body = serde_json::json!({"stream": stream, "messages": [{"role": "user", "content": directive}]});
        Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let resp = app().oneshot(post(false)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["stop_reason"], "tool_use");
    let blocks = v["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_eq!((blocks[0]["id"].as_str(), blocks[0]["name"].as_str()), (Some("toolu_fake_01"), Some("echo__sleep")));
    assert_eq!((blocks[1]["id"].as_str(), blocks[1]["input"]["ms"].as_u64()), (Some("toolu_fake_02"), Some(1)));

    let resp = app().oneshot(post(true)).await.unwrap();
    let text = String::from_utf8(resp.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    let starts: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|l| l.strip_prefix("data: "))
        .filter_map(|d| serde_json::from_str::<serde_json::Value>(d).ok())
        .filter(|v| v["type"] == "content_block_start")
        .collect();
    assert_eq!(starts.iter().map(|s| s["index"].as_u64().unwrap()).collect::<Vec<_>>(), vec![0, 1], "{text}");
    assert_eq!(text.matches("event: content_block_stop").count(), 2, "one stop per block: {text}");
    assert!(text.contains("\"stop_reason\":\"tool_use\""), "{text}");
    assert!(input_json_delta_fragments(&text).len() >= 4, "each call's arguments are fragmented: {text}");
}

#[tokio::test]
async fn a_malformed_call_tools_directive_is_rejected_with_400() {
    for directive in ["CALL_TOOLS:[]", "CALL_TOOLS:nope", r#"CALL_TOOLS:[{"name":"t"}]"#] {
        let body = serde_json::json!({"stream": false, "messages": [{"role": "user", "content": directive}]});
        let req = Request::builder()
            .method("POST")
            .uri("/v1/messages")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        assert_eq!(app().oneshot(req).await.unwrap().status(), StatusCode::BAD_REQUEST, "{directive}");
    }
}

fn post_messages(body: serde_json::Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[tokio::test]
async fn system_as_text_blocks_is_accepted_and_echoed() {
    let app = app();
    let body = serde_json::json!({
        "stream": false,
        "system": [
            {"type": "text", "text": "be", "cache_control": {"type": "ephemeral"}},
            {"type": "text", "text": "brief"}
        ],
        "messages": [{"role": "user", "content": "SHOW_SYSTEM"}]
    });
    let resp = app.clone().oneshot(post_messages(body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["content"][0]["text"], "system: be\nbrief");

    let resp = app
        .oneshot(Request::get("/debug/calls").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let calls = v["calls"].as_array().unwrap();
    assert_eq!(calls.last().unwrap()["system"], "be\nbrief");
}

#[tokio::test]
async fn a_malformed_system_is_a_400() {
    let body = serde_json::json!({
        "stream": false,
        "system": 5,
        "messages": [{"role": "user", "content": "hi"}]
    });
    let resp = app().oneshot(post_messages(body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!((v["type"].as_str(), v["error"]["type"].as_str()), (Some("error"), Some("invalid_request_error")), "{v}");

    // A block of another type is refused the same way.
    let body = serde_json::json!({
        "stream": false,
        "system": [{"type": "image", "text": "x"}],
        "messages": [{"role": "user", "content": "hi"}]
    });
    let resp = app().oneshot(post_messages(body)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}
