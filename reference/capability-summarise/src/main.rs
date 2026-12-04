//! `capability-summarise`: the capability-composition reference vehicle
//! (docs/specs/2026-10-02-v2-capability-composition.md §7, D18). One tool,
//! `summarise {text}`. It reads `x-kubeclaw-delegation` from the inbound
//! `tools/call` and POSTs a hand-built Anthropic Messages body to the gateway
//! with a plain `reqwest` client configured with ONLY a base URL and an
//! `x-api-key` header -- the same wire behaviour as an unmodified SDK. A test
//! vehicle, not a product: no retries, no polish.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use kubeclaw_capability_sdk::{bearer_token, KeyClient};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

struct Config {
    broker_url: String,
    capability_name: String,
    http_bind: String,
    gateway_url: String,
    model: String,
}

impl Config {
    fn from_env() -> Self {
        let broker_url =
            std::env::var("KUBECLAW_BROKER_URL").expect("KUBECLAW_BROKER_URL must be set");
        Config {
            gateway_url: std::env::var("KUBECLAW_GATEWAY_URL")
                .unwrap_or_else(|_| format!("{broker_url}/kubeclaw-gateway")),
            capability_name: std::env::var("KUBECLAW_CAPABILITY_NAME")
                .unwrap_or_else(|_| "summarise".to_string()),
            http_bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
            model: std::env::var("KUBECLAW_SUMMARISE_MODEL")
                .unwrap_or_else(|_| "claude-3-5-sonnet-fake".to_string()),
            broker_url,
        }
    }
}

struct AppState {
    capability_name: String,
    http: reqwest::Client,
    keys: KeyClient,
    gateway_url: String,
    model: String,
    /// Test affordance (the post-turn replay e2e): the last delegation token seen.
    last_delegation: Mutex<Option<String>>,
}

/// The bearer token of a request, via the SDK's `bearer_token` (exactly one case-sensitive `Bearer ` scheme).
fn bearer(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
        .map(|s| s.to_string())
}

fn jsonrpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn jsonrpc_error(id: Value, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": message}})
}

async fn healthz() -> &'static str {
    "ok"
}

fn delegation_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-kubeclaw-delegation")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

fn build_messages_body(model: &str, text: &str) -> Value {
    json!({
        "model": model,
        "max_tokens": 64,
        "messages": [{"role": "user", "content": format!("Summarise in one sentence: {text}")}]
    })
}

fn reply_text(v: &Value) -> Result<String, String> {
    v["content"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|b| b["text"].as_str())
        .map(str::to_string)
        .ok_or_else(|| "gateway reply had no text block".to_string())
}

fn error_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

async fn summarise(state: &AppState, delegation: Option<String>, arguments: &Value) -> Value {
    let Some(token) = delegation else {
        return error_result(
            "no delegation token on this call (does the manifest declare uses.llm?)".into(),
        );
    };
    *state.last_delegation.lock().unwrap() = Some(token.clone());
    let text = arguments.get("text").and_then(Value::as_str).unwrap_or("");
    let resp = match state
        .http
        .post(format!("{}/v1/messages", state.gateway_url))
        .header("x-api-key", &token)
        .header("anthropic-version", "2023-06-01")
        .json(&build_messages_body(&state.model, text))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return error_result(format!("gateway unreachable: {e}")),
    };
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("(no error message)");
        return error_result(format!("gateway {}: {msg}", status.as_u16()));
    }
    match reply_text(&body) {
        Ok(t) => json!({"content": [{"type": "text", "text": t}], "isError": false}),
        Err(e) => error_result(e),
    }
}

/// Cycle 2: calls `capability-echo`'s `echo` tool THROUGH the gateway's aggregated `/mcp`
/// (spec 4.9) -- plain MCP over `reqwest`, the delegation as `x-kubeclaw-delegation`; no
/// kubeclaw crate involved.
async fn summarise_via_echo(
    state: &AppState,
    delegation: Option<String>,
    arguments: &Value,
) -> Value {
    let Some(token) = delegation else {
        return error_result(
            "no delegation token on this call (does the manifest declare uses.capabilities?)"
                .into(),
        );
    };
    *state.last_delegation.lock().unwrap() = Some(token.clone());
    let text = arguments.get("text").and_then(Value::as_str).unwrap_or("");
    // /mcp is plain MCP (the delegation rides `x-kubeclaw-delegation`); /v1/messages above uses
    // `x-api-key` because that is the only credential header a stock Anthropic SDK can send.
    let resp = match state
        .http
        .post(format!("{}/mcp", state.gateway_url))
        .header("x-kubeclaw-delegation", &token)
        .header("accept", "application/json")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "echo__echo", "arguments": {"text": text}}}))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return error_result(format!("gateway unreachable: {e}")),
    };
    let status = resp.status();
    let raw = match resp.text().await {
        Ok(t) => t,
        Err(e) => return error_result(format!("gateway reply unreadable: {e}")),
    };
    let body: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) if status.is_success() => {
            return error_result(format!("gateway reply was not JSON: {e}"))
        }
        Err(_) => {
            let snippet: String = raw.chars().take(200).collect();
            return error_result(format!("gateway {}: {snippet}", status.as_u16()));
        }
    };
    if !status.is_success() {
        let msg = body["error"]["message"]
            .as_str()
            .unwrap_or("(no error message)");
        return error_result(format!("gateway {}: {msg}", status.as_u16()));
    }
    if let Some(err) = body.get("error") {
        return error_result(format!(
            "gateway rpc error: {}",
            err["message"].as_str().unwrap_or("?")
        ));
    }
    body.get("result")
        .cloned()
        .unwrap_or_else(|| error_result("gateway reply had no result".into()))
}

fn tools_list_result() -> Value {
    json!({"tools": [{
        "name": "summarise",
        "description": "Summarises the given text by calling the LLM through the KubeClaw workload gateway.",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}
    }, {
        "name": "summarise_via_echo",
        "description": "Calls capability-echo's echo tool through the KubeClaw workload gateway's /mcp.",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}
    }]})
}

/// The slash spelling of a reserved hook name (`kubeclaw.on_x` -> `kubeclaw/on_x`); anything else unchanged. Both spellings
/// of an unknown tool reach the same "unknown tool" answer, and only after a strict verify.
fn canonical_name(name: &str) -> std::borrow::Cow<'_, str> {
    match name.strip_prefix("kubeclaw.") {
        Some(rest) => std::borrow::Cow::Owned(format!("kubeclaw/{rest}")),
        None => std::borrow::Cow::Borrowed(name),
    }
}

/// Which verifier a request needs. Chosen from the parsed body only, never from the token (fail-closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// A token of any purpose: only for requests that run no tool (`initialize`, `tools/list`, `notifications/*`).
    AnyPurpose,
    /// A token with NO purpose (a probe, lifecycle or task_event token is refused). This vehicle serves no hooks, so
    /// every `tools/call` is strict.
    Strict,
}

/// Fail-closed choice of verifier, plus the canonical tool name on `tools/call` (the ONE canonicalisation: dispatch uses it).
/// Any-purpose ONLY for a JSON object whose `method` is exactly `initialize`, exactly `tools/list` or starts with
/// `notifications/`. Everything else is `Strict`: a batch (array) body, an absent, non-string or unknown `method`, and a
/// `tools/call` with an absent or non-string `params.name`.
fn verifier_for(body: &Value) -> (Choice, Option<String>) {
    let Some(method) = body
        .as_object()
        .and_then(|o| o.get("method"))
        .and_then(Value::as_str)
    else {
        return (Choice::Strict, None);
    };
    match method {
        "initialize" | "tools/list" => (Choice::AnyPurpose, None),
        m if m.starts_with("notifications/") => (Choice::AnyPurpose, None),
        "tools/call" => match body["params"]["name"].as_str() {
            Some(n) => (Choice::Strict, Some(canonical_name(n).into_owned())),
            None => (Choice::Strict, None),
        },
        _ => (Choice::Strict, None),
    }
}

async fn mcp_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(token) = bearer(&headers) else {
        return Json(jsonrpc_error(id, "missing Authorization: Bearer token")).into_response();
    };
    // The order: bearer, parse the body (the `Json` extractor), choose, verify, dispatch.
    let (choice, canonical) = verifier_for(&req);
    let verified = match choice {
        Choice::AnyPurpose => {
            state
                .keys
                .verify_any_purpose_with_refresh(&token, &state.capability_name)
                .await
        }
        Choice::Strict => {
            state
                .keys
                .verify_with_refresh(&token, &state.capability_name)
                .await
        }
    };
    if let Err(e) = verified {
        return Json(jsonrpc_error(id, &format!("identity token rejected: {e}"))).into_response();
    }
    // A notification has no JSON-RPC response: 202 with an empty body (docs/capability-server-guide.md).
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let arguments = req["params"]
        .get("arguments")
        .cloned()
        .unwrap_or(json!({}));
    dispatch(&state, &headers, id, method, canonical, arguments)
        .await
        .into_response()
}

async fn dispatch(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    id: Value,
    method: &str,
    tool: Option<String>,
    arguments: Value,
) -> Json<Value> {
    match method {
        "initialize" => Json(jsonrpc_result(
            id,
            json!({
                "protocolVersion": "2025-06-18", "capabilities": {},
                "serverInfo": {"name": "capability-summarise", "version": env!("CARGO_PKG_VERSION")}
            }),
        )),
        "tools/list" => Json(jsonrpc_result(id, tools_list_result())),
        "tools/call" => match tool.as_deref().unwrap_or("") {
            "summarise" => Json(jsonrpc_result(
                id,
                summarise(state, delegation_header(headers), &arguments).await,
            )),
            "summarise_via_echo" => Json(jsonrpc_result(
                id,
                summarise_via_echo(state, delegation_header(headers), &arguments).await,
            )),
            other => Json(jsonrpc_error(id, &format!("unknown tool: {other}"))),
        },
        other => Json(jsonrpc_error(id, &format!("unknown method: {other}"))),
    }
}

async fn last_delegation(State(state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({"token": *state.last_delegation.lock().unwrap()}))
}

fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/mcp", post(mcp_handler))
        .route("/healthz", get(healthz))
        .route("/debug/last-delegation", get(last_delegation))
        .with_state(state)
}

#[tokio::main]
async fn main() {
    // PID 1 gets no default SIGTERM action: exit promptly (0) instead of
    // making the kubelet wait out the grace period. Test vehicle, so no drain.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            std::process::exit(0);
        });
    }
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client");
    let keys = KeyClient::connect(http.clone(), cfg.broker_url.clone()).await;
    let state = Arc::new(AppState {
        capability_name: cfg.capability_name,
        http,
        keys,
        gateway_url: cfg.gateway_url,
        model: cfg.model,
        last_delegation: Mutex::new(None),
    });
    let listener = tokio::net::TcpListener::bind(&cfg.http_bind)
        .await
        .expect("binding KUBECLAW_HTTP_BIND");
    tracing::info!(bind = %cfg.http_bind, "capability-summarise listening");
    axum::serve(listener, router(state))
        .await
        .expect("axum::serve");
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_capability_sdk::KeyRing;
    use wiremock::{matchers, Mock, MockServer, ResponseTemplate};

    #[test]
    fn the_messages_body_is_a_plain_anthropic_request() {
        let b = build_messages_body("claude-x", "hello world");
        assert_eq!(b["model"], "claude-x");
        assert_eq!(b["max_tokens"], 64);
        assert_eq!(b["messages"][0]["role"], "user");
        assert!(b["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("hello world"));
    }

    #[test]
    fn the_reply_text_is_the_first_text_block_and_a_malformed_reply_is_an_error() {
        let ok = serde_json::json!({"content": [{"type": "text", "text": "SUM"}]});
        assert_eq!(reply_text(&ok).unwrap(), "SUM");
        assert!(reply_text(&serde_json::json!({"content": []})).is_err());
        assert!(reply_text(&serde_json::json!({})).is_err());
    }

    #[test]
    fn the_delegation_comes_from_the_inbound_header_only() {
        let mut h = HeaderMap::new();
        assert_eq!(delegation_header(&h), None);
        h.insert("x-kubeclaw-delegation", "tok".parse().unwrap());
        assert_eq!(delegation_header(&h).as_deref(), Some("tok"));
        let mut h2 = HeaderMap::new();
        h2.insert("authorization", "Bearer identity".parse().unwrap());
        assert_eq!(
            delegation_header(&h2),
            None,
            "the identity bearer is NOT a delegation"
        );
    }

    async fn serve(gateway_url: String) -> (std::net::SocketAddr, Arc<AppState>, KeyRing) {
        let ring = KeyRing::generate("k1");
        let state = Arc::new(AppState {
            capability_name: "summarise".into(),
            http: reqwest::Client::new(),
            keys: KeyClient::from_ring(ring.verifying_only(), "http://unused"),
            gateway_url,
            model: "claude-x".into(),
            last_delegation: std::sync::Mutex::new(None),
        });
        let app = router(state.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (addr, state, ring)
    }

    async fn call_tool(
        addr: std::net::SocketAddr,
        ring: &KeyRing,
        tool: &str,
        delegation: Option<&str>,
    ) -> serde_json::Value {
        let ident = ring
            .mint_identity(
                "user-1",
                "chan-1",
                "conv-1",
                "summarise",
                Duration::from_secs(60),
            )
            .unwrap();
        call_tool_with_identity(addr, &ident, tool, delegation).await
    }

    async fn call_tool_with_identity(
        addr: std::net::SocketAddr,
        ident: &str,
        tool: &str,
        delegation: Option<&str>,
    ) -> serde_json::Value {
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .bearer_auth(ident)
            .json(
                &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                  "params": {"name": tool, "arguments": {"text": "ping"}}}),
            );
        if let Some(d) = delegation {
            req = req.header("x-kubeclaw-delegation", d);
        }
        req.send().await.unwrap().json().await.unwrap()
    }

    async fn call_summarise(
        addr: std::net::SocketAddr,
        ring: &KeyRing,
        delegation: Option<&str>,
    ) -> serde_json::Value {
        call_tool(addr, ring, "summarise", delegation).await
    }

    /// Posts `body` to /mcp with a valid identity (or none) and returns the status and raw body text.
    async fn post_raw(
        addr: std::net::SocketAddr,
        ring: &KeyRing,
        authed: bool,
        body: serde_json::Value,
    ) -> (u16, String) {
        let mut req = reqwest::Client::new().post(format!("http://{addr}/mcp")).json(&body);
        if authed {
            let ident = ring
                .mint_identity("user-1", "chan-1", "conv-1", "summarise", Duration::from_secs(60))
                .unwrap();
            req = req.bearer_auth(ident);
        }
        let r = req.send().await.unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    #[tokio::test]
    async fn notifications_get_202_with_an_empty_body_and_delete_is_405() {
        let (addr, _state, ring) = serve("http://unused".into()).await;
        let note = serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        let (status, body) = post_raw(addr, &ring, true, note.clone()).await;
        assert_eq!((status, body.as_str()), (202, ""));
        // Positive controls: a request still gets a JSON-RPC answer, and an unauthenticated notification is
        // not accepted (the 202 is not a blanket reply).
        let (status, body) = post_raw(
            addr,
            &ring,
            true,
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("summarise"), "{body}");
        let (status, _) = post_raw(addr, &ring, false, note).await;
        assert_ne!(status, 202);
        // The session DELETE has no route: 405.
        let del = reqwest::Client::new().delete(format!("http://{addr}/mcp")).send().await.unwrap();
        assert_eq!(del.status().as_u16(), 405);
    }

    #[tokio::test]
    async fn summarise_calls_the_gateway_like_a_stock_sdk_with_the_delegation_as_the_api_key() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .and(matchers::path("/v1/messages"))
            .and(matchers::header("x-api-key", "the-delegation"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"content": [{"type": "text", "text": "A FOX SUMMARY"}]}),
            ))
            .mount(&gw)
            .await;
        let (addr, state, ring) = serve(gw.uri()).await;
        let v = call_summarise(addr, &ring, Some("the-delegation")).await;
        assert_eq!(v["result"]["isError"], false, "{v}");
        assert_eq!(v["result"]["content"][0]["text"], "A FOX SUMMARY");
        let reqs = gw.received_requests().await.unwrap();
        assert_eq!(reqs.len(), 1);
        // no kubeclaw-specific header on the wire: just what a stock SDK sends
        assert!(
            reqs[0].headers.get("x-kubeclaw-token").is_none()
                && reqs[0].headers.get("authorization").is_none()
        );
        assert_eq!(
            reqs[0].headers.get("anthropic-version").unwrap(),
            "2023-06-01"
        );
        // the debug route exposes what was seen (for the post-turn replay e2e)
        assert_eq!(
            state.last_delegation.lock().unwrap().as_deref(),
            Some("the-delegation")
        );
    }

    #[tokio::test]
    async fn a_gateway_refusal_becomes_an_error_result_naming_status_and_message() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST")).respond_with(ResponseTemplate::new(403).set_body_json(
            serde_json::json!({"type": "error", "error": {"type": "permission_error", "message": "not_declared: x"}}))).mount(&gw).await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let v = call_summarise(addr, &ring, Some("tok")).await;
        assert_eq!(v["result"]["isError"], true);
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("403") && text.contains("not_declared"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn without_a_delegation_header_the_gateway_is_never_called() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&gw)
            .await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let v = call_summarise(addr, &ring, None).await;
        assert_eq!(v["result"]["isError"], true);
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("no delegation"));
        assert_eq!(
            gw.received_requests().await.unwrap().len(),
            0,
            "no token -> zero gateway calls"
        );
    }

    #[tokio::test]
    async fn identity_is_still_verified_a_request_without_one_is_rejected() {
        let (addr, _s, _ring) = serve("http://unused".into()).await;
        let v: serde_json::Value = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(v["error"]["message"].as_str().unwrap().contains("Bearer"));
    }

    #[tokio::test]
    async fn tools_list_offers_both_tools() {
        let (addr, _s, ring) = serve("http://unused".into()).await;
        let ident = ring
            .mint_identity("u", "c", "r", "summarise", Duration::from_secs(60))
            .unwrap();
        let v: serde_json::Value = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .bearer_auth(ident)
            .json(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let names: Vec<&str> = v["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["summarise", "summarise_via_echo"]);
    }

    #[tokio::test]
    async fn summarise_via_echo_speaks_mcp_to_the_gateway_with_the_delegation_header() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST")).and(matchers::path("/mcp"))
            .and(matchers::header("x-kubeclaw-delegation", "the-delegation"))
            .and(matchers::body_partial_json(serde_json::json!({"method": "tools/call", "params": {"name": "echo__echo", "arguments": {"text": "ping"}}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {"content": [{"type": "text", "text": "ping (verified principal: p-1)"}], "isError": false}})))
            .mount(&gw).await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("the-delegation")).await;
        assert_eq!(v["result"]["isError"], false, "{v}");
        assert_eq!(
            v["result"]["content"][0]["text"], "ping (verified principal: p-1)",
            "echo's result is returned unchanged"
        );
        let reqs = gw.received_requests().await.unwrap();
        assert_eq!(
            reqs[0].headers.get("x-kubeclaw-delegation").unwrap(),
            "the-delegation",
            "the inbound delegation is forwarded verbatim"
        );
        assert!(
            reqs[0].headers.get("authorization").is_none(),
            "the identity bearer must not be forwarded to the gateway"
        );
        assert_eq!(reqs[0].headers.get("accept").unwrap(), "application/json");
    }

    #[tokio::test]
    async fn summarise_via_echo_reports_a_gateway_refusal_and_never_calls_without_a_delegation() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST")).respond_with(ResponseTemplate::new(400).set_body_json(
            serde_json::json!({"type": "error", "error": {"type": "invalid_request_error", "message": "invalid_request_error: unknown tool name"}}))).mount(&gw).await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("tok")).await;
        assert_eq!(v["result"]["isError"], true);
        let text = v["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("400") && text.contains("unknown tool name"),
            "{text}"
        );
        let before = gw.received_requests().await.unwrap().len();
        assert_eq!(before, 1, "positive control: the delegated call did dial");
        let v = call_tool(addr, &ring, "summarise_via_echo", None).await;
        assert_eq!(v["result"]["isError"], true);
        assert_eq!(
            gw.received_requests().await.unwrap().len(),
            before,
            "no delegation -> no gateway call"
        );
    }

    #[tokio::test]
    async fn summarise_via_echo_reports_a_403_refusal_and_a_jsonrpc_error_and_non_json_bodies() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST")).and(matchers::header("x-kubeclaw-delegation", "t403"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({"type": "error", "error": {"type": "permission_error", "message": "not_permitted: x"}})))
            .mount(&gw).await;
        Mock::given(matchers::method("POST")).and(matchers::header("x-kubeclaw-delegation", "trpc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32601, "message": "method not found"}})))
            .mount(&gw).await;
        Mock::given(matchers::method("POST"))
            .and(matchers::header("x-kubeclaw-delegation", "t502"))
            .respond_with(ResponseTemplate::new(502).set_body_string("upstream <html> gone"))
            .mount(&gw)
            .await;
        Mock::given(matchers::method("POST"))
            .and(matchers::header("x-kubeclaw-delegation", "tbad"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&gw)
            .await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let text = |v: &serde_json::Value| {
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("t403")).await;
        assert_eq!(v["result"]["isError"], true);
        assert!(
            text(&v).contains("403") && text(&v).contains("not_permitted"),
            "{v}"
        );
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("trpc")).await;
        assert_eq!(v["result"]["isError"], true);
        assert!(
            text(&v).contains("gateway rpc error") && text(&v).contains("method not found"),
            "{v}"
        );
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("t502")).await;
        assert!(
            text(&v).contains("502") && text(&v).contains("upstream <html> gone"),
            "{v}"
        );
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("tbad")).await;
        assert_eq!(v["result"]["isError"], true);
        assert!(text(&v).contains("not JSON"), "{v}");
    }

    /// Third-party-exemplar carry: a wrong-audience identity token (valid signature, wrong
    /// capability) with a delegation header is rejected and the gateway is never called.
    #[tokio::test]
    async fn a_wrong_audience_identity_with_a_delegation_makes_zero_gateway_calls() {
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}})))
            .mount(&gw)
            .await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        // positive control: the right audience does reach the gateway
        let v = call_tool(addr, &ring, "summarise_via_echo", Some("tok")).await;
        assert_eq!(v["result"]["isError"], false, "{v}");
        let before = gw.received_requests().await.unwrap().len();
        assert_eq!(before, 1);
        let wrong_aud = ring
            .mint_identity(
                "u",
                "c",
                "r",
                "some-other-capability",
                Duration::from_secs(60),
            )
            .unwrap();
        let v = call_tool_with_identity(addr, &wrong_aud, "summarise_via_echo", Some("tok")).await;
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("identity token rejected"),
            "{v}"
        );
        // unknown kid: signed by a ring the vehicle has never seen
        let stranger = KeyRing::generate("unknown-kid");
        let bad_kid = stranger
            .mint_identity("u", "c", "r", "summarise", Duration::from_secs(60))
            .unwrap();
        let v = call_tool_with_identity(addr, &bad_kid, "summarise_via_echo", Some("tok")).await;
        assert!(v["error"]["message"].is_string(), "{v}");
        assert_eq!(
            gw.received_requests().await.unwrap().len(),
            before,
            "a rejected identity must make zero gateway calls"
        );
    }

    // ---- the per-request verifier choice (fail-closed) ----

    #[test]
    fn verifier_for_is_any_purpose_only_for_the_non_tool_methods() {
        let m = |method: &str| serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": method});
        for method in ["initialize", "tools/list", "notifications/initialized", "notifications/cancelled"] {
            assert_eq!(verifier_for(&m(method)), (Choice::AnyPurpose, None), "{method}");
        }
        for method in ["ping", "resources/list", "tools/call", "", "Initialize", "tools/list ", "notifications", "xnotifications/x"] {
            assert_eq!(verifier_for(&m(method)).0, Choice::Strict, "{method:?}");
        }
        for body in [
            serde_json::json!([m("initialize")]),
            serde_json::json!([]),
            serde_json::json!({"id": 1}),
            serde_json::json!({"method": 5}),
            serde_json::json!({"method": null}),
            serde_json::json!("initialize"),
            Value::Null,
        ] {
            assert_eq!(verifier_for(&body), (Choice::Strict, None), "{body}");
        }
        for params in [serde_json::json!({}), serde_json::json!({"name": 7}), serde_json::json!({"name": null}), Value::Null] {
            let body = serde_json::json!({"method": "tools/call", "params": params});
            assert_eq!(verifier_for(&body), (Choice::Strict, None));
        }
        let call = |n: &str| verifier_for(&serde_json::json!({"method": "tools/call", "params": {"name": n}}));
        assert_eq!(call("summarise"), (Choice::Strict, Some("summarise".to_string())));
        assert_eq!(call("kubeclaw.x"), (Choice::Strict, Some("kubeclaw/x".to_string())));
        assert_eq!(call("kubeclaw/x"), (Choice::Strict, Some("kubeclaw/x".to_string())));
    }

    /// Whether the verifier refused the request (the shape conformance classifies: a JSON-RPC error with the rejection prefix).
    fn refused(body: &str) -> bool {
        serde_json::from_str::<Value>(body).is_ok_and(|v| {
            v["error"]["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("identity token rejected: "))
        })
    }

    #[tokio::test]
    async fn the_verifier_choice_matrix_accepts_each_token_kind_only_where_it_belongs() {
        use kubeclaw_capability_sdk::PrincipalClaims;
        let gw = MockServer::start().await;
        Mock::given(matchers::method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "content": [{"type": "text", "text": "SUM"}],
                "jsonrpc": "2.0", "id": 1,
                "result": {"content": [{"type": "text", "text": "ok"}], "isError": false}})))
            .mount(&gw)
            .await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let ttl = Duration::from_secs(60);
        let purposed = |purpose: &str| {
            ring.mint_identity_with_purpose("p", "c", "", "summarise", &PrincipalClaims::default(), Some(purpose), ttl)
                .unwrap()
        };
        let tokens = vec![
            ("none", ring.mint_identity("p", "c", "r", "summarise", ttl).unwrap()),
            ("probe", ring.mint_probe_identity("summarise", ttl).unwrap()),
            ("lifecycle", ring.mint_lifecycle_identity("summarise", ttl).unwrap()),
            ("task_event", purposed(kubeclaw_capability_sdk::TASK_EVENT_PURPOSE)),
            ("other", purposed("other")),
        ];
        let all = vec!["none", "probe", "lifecycle", "task_event", "other"];
        let tool = |name: &str| serde_json::json!({"jsonrpc": "2.0", "id": 9, "method": "tools/call", "params": {"name": name, "arguments": {"text": "t"}}});
        let list = serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let mut cases: Vec<(String, Value, Vec<&str>)> = vec![
            ("initialize".into(), serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}), all.clone()),
            ("tools/list".into(), list.clone(), all.clone()),
            ("notifications/initialized".into(), serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), all.clone()),
            ("summarise".into(), tool("summarise"), vec!["none"]),
            ("summarise_via_echo".into(), tool("summarise_via_echo"), vec!["none"]),
            ("ping".into(), serde_json::json!({"jsonrpc": "2.0", "id": 4, "method": "ping"}), vec!["none"]),
            ("batch".into(), serde_json::json!([tool("summarise"), list.clone()]), vec!["none"]),
            ("no method".into(), serde_json::json!({"jsonrpc": "2.0", "id": 4}), vec!["none"]),
            ("nameless tools/call".into(), serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"arguments": {}}}), vec!["none"]),
            ("non-string name".into(), serde_json::json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": 3}}), vec!["none"]),
        ];
        for name in ["kubeclaw.x", "kubeclaw/x", "kubeclaw.on_principal_disabled", "kubeclaw/on_task_complete"] {
            cases.push((name.into(), tool(name), vec!["none"]));
        }
        for (label, body, accepted) in &cases {
            for (kind, token) in &tokens {
                let r = reqwest::Client::new()
                    .post(format!("http://{addr}/mcp"))
                    .bearer_auth(token)
                    .header("x-kubeclaw-delegation", "tok")
                    .json(body)
                    .send()
                    .await
                    .unwrap();
                let status = r.status().as_u16();
                let text = r.text().await.unwrap();
                assert_eq!(!refused(&text), accepted.contains(kind), "{label} with a {kind} token: {status} {text}");
            }
        }
        // Only the no-purpose token reached the gateway: summarise and summarise_via_echo, once each.
        assert_eq!(
            gw.received_requests().await.unwrap().len(),
            2,
            "probe, lifecycle, task_event and unknown-purpose tokens make zero gateway calls"
        );
    }

    #[tokio::test]
    async fn a_batch_is_never_dispatched_and_the_strict_paths_keep_todays_results() {
        let gw = MockServer::start().await;
        let (addr, _s, ring) = serve(gw.uri()).await;
        let call = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "summarise", "arguments": {"text": "t"}}});
        let (status, body) = post_raw(addr, &ring, true, serde_json::json!([call])).await;
        assert_eq!(status, 200);
        assert!(!body.contains("\"result\""), "{body}");
        let (_, body) = post_raw(addr, &ring, true, serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await;
        assert!(body.contains("unknown method: ping"), "{body}");
        let (_, body) = post_raw(addr, &ring, true, serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "kubeclaw.x"}})).await;
        assert!(body.contains("unknown tool: kubeclaw/x"), "{body}");
        assert!(gw.received_requests().await.unwrap().is_empty());
    }
}
