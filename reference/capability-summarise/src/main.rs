//! `capability-summarise`: the capability-composition reference vehicle
//! (docs/specs/2026-10-02-v2-capability-composition.md §7, D18). One tool,
//! `summarise {text}`. It reads `x-kubeclaw-delegation` from the inbound
//! `tools/call` and POSTs a hand-built Anthropic Messages body to the gateway
//! with a plain `reqwest` client configured with ONLY a base URL and an
//! `x-api-key` header -- the same wire behaviour as an unmodified SDK. A test
//! vehicle, not a product: no retries, no polish.

use anyhow::Context;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use axum::{Json, Router};
use kubeclaw_broker::IdentityClaims;
use kubeclaw_broker::VerifyingKeyRing;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::RwLock;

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
    broker_url: String,
    keys: RwLock<VerifyingKeyRing>,
    gateway_url: String,
    model: String,
    /// Test affordance (the post-turn replay e2e): the last delegation token seen.
    last_delegation: Mutex<Option<String>>,
}

/// One `GET {broker_url}/keys` call. Callers that need this to actually
/// succeed retry it themselves (`fetch_keys_at_startup`,
/// `verify_with_refresh`) -- this function makes exactly one attempt so
/// each caller's retry policy stays its own.
async fn fetch_keys(http: &reqwest::Client, broker_url: &str) -> anyhow::Result<VerifyingKeyRing> {
    let resp = http
        .get(format!("{broker_url}/keys"))
        .send()
        .await
        .with_context(|| format!("GET {broker_url}/keys failed"))?
        .error_for_status()
        .with_context(|| format!("GET {broker_url}/keys returned an error status"))?;
    resp.json::<VerifyingKeyRing>()
        .await
        .with_context(|| format!("{broker_url}/keys did not return a valid key set"))
}

/// Startup: retries with capped exponential backoff, forever. This process
/// has no useful work to do until it holds a key set at all -- the broker
/// legitimately might not be up yet -- so it does not bind its listener
/// (and therefore never reports ready) until the first fetch succeeds.
async fn fetch_keys_at_startup(http: &reqwest::Client, broker_url: &str) -> VerifyingKeyRing {
    let mut backoff = Duration::from_millis(500);
    loop {
        match fetch_keys(http, broker_url).await {
            Ok(ring) => return ring,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "fetching verifying keys from broker failed at startup; retrying"
                );
                tokio::time::sleep(backoff).await;
                backoff = std::cmp::min(backoff * 2, Duration::from_secs(30));
            }
        }
    }
}

/// Verifies `token` against the cached key set; on failure, refreshes the
/// cache exactly once and retries exactly once more before giving up. A
/// merely-stale cache (the broker rotated since this process last fetched)
/// and a genuinely bad token look identical from here until the refresh is
/// tried -- this is what lets a broker-side rotation keep working without
/// restarting this process, while a token that still fails against a
/// freshly fetched key set is rejected for real, not retried forever.
async fn verify_with_refresh(state: &AppState, token: &str) -> anyhow::Result<IdentityClaims> {
    let first_err = {
        let keys = state.keys.read().await;
        match keys.verify_identity(token, &state.capability_name) {
            Ok(claims) => return Ok(claims),
            Err(e) => e,
        }
    };
    tracing::warn!(error = %first_err, "identity verification failed against the cached key set; refreshing and retrying once");
    // Refresh once. A failed refresh leaves the existing (still
    // possibly-useful) cached set in place rather than clobbering it with
    // nothing; either way, exactly one more verification attempt follows.
    match fetch_keys(&state.http, &state.broker_url).await {
        Ok(fresh) => *state.keys.write().await = fresh,
        Err(e) => {
            tracing::warn!(error = %e, "refreshing verifying keys failed; retrying verification against the stale cache");
        }
    }
    let keys = state.keys.read().await;
    keys.verify_identity(token, &state.capability_name)
        .map_err(|e| {
            tracing::warn!(error = %e, first_error = %first_err, "identity verification failed again after refresh");
            e
        })
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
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

fn tools_list_result() -> Value {
    json!({"tools": [{
        "name": "summarise",
        "description": "Summarises the given text by calling the LLM through the KubeClaw workload gateway.",
        "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}
    }]})
}

async fn mcp_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Json<Value> {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(token) = bearer_token(&headers) else {
        return Json(jsonrpc_error(id, "missing Authorization: Bearer token"));
    };
    if let Err(e) = verify_with_refresh(&state, &token).await {
        return Json(jsonrpc_error(id, &format!("identity token rejected: {e}")));
    }
    let params = req.get("params").cloned().unwrap_or(json!({}));
    match method {
        "initialize" => Json(jsonrpc_result(
            id,
            json!({
                "protocolVersion": "2025-06-18", "capabilities": {},
                "serverInfo": {"name": "capability-summarise", "version": env!("CARGO_PKG_VERSION")}
            }),
        )),
        "tools/list" => Json(jsonrpc_result(id, tools_list_result())),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            match name {
                "summarise" => Json(jsonrpc_result(
                    id,
                    summarise(&state, delegation_header(&headers), &arguments).await,
                )),
                other => Json(jsonrpc_error(id, &format!("unknown tool: {other}"))),
            }
        }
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
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client");
    let keys = fetch_keys_at_startup(&http, &cfg.broker_url).await;
    let state = Arc::new(AppState {
        capability_name: cfg.capability_name,
        http,
        broker_url: cfg.broker_url,
        keys: RwLock::new(keys),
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
    use kubeclaw_broker::KeyRing;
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
            broker_url: "http://unused".into(),
            keys: RwLock::new(ring.verifying_only()),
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

    async fn call_summarise(
        addr: std::net::SocketAddr,
        ring: &KeyRing,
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
        let mut req = reqwest::Client::new()
            .post(format!("http://{addr}/mcp"))
            .bearer_auth(ident)
            .json(
                &serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                  "params": {"name": "summarise", "arguments": {"text": "the quick brown fox"}}}),
            );
        if let Some(d) = delegation {
            req = req.header("x-kubeclaw-delegation", d);
        }
        req.send().await.unwrap().json().await.unwrap()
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
    async fn tools_list_offers_summarise_only_in_cycle_one() {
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
        assert_eq!(names, vec!["summarise"]);
    }
}
