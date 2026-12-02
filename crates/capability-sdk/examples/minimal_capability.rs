//! A minimal kubeclaw capability: one ordinary tool and one typed hook, verified with the fail-closed per-request choice.
//!
//! Run it with `cargo run -p kubeclaw-capability-sdk --example minimal_capability --features fetch`
//! (`KUBECLAW_BROKER_URL`, `KUBECLAW_CAPABILITY_NAME` (default `minimal`) and `KUBECLAW_HTTP_BIND` (default `0.0.0.0:8080`)).
//!
//! This capability serves no lifecycle or task-completion hooks, so it has only two verifiers: any-purpose and strict.

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::State,
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use kubeclaw_capability_sdk::hooks::{HookResult, OnTurnPreArgs};
use kubeclaw_capability_sdk::{bearer_token, IdentityClaims, KeyClient, VerifyError};
use serde_json::{json, Value};

#[derive(Clone)]
struct App {
    keys: Arc<KeyClient>,
    audience: &'static str,
}

/// The routes of the capability: `POST /mcp` (and `DELETE /mcp`, which ends a session).
pub fn router(keys: Arc<KeyClient>, audience: &'static str) -> Router {
    Router::new()
        .route("/mcp", post(mcp).delete(mcp_delete))
        .with_state(App { keys, audience })
}

// --- choose the verifier ---

/// Which verifier a request needs. It is chosen from the parsed body only, never from the token.
enum Choice {
    /// Accepts a token of any purpose: only for requests that run no tool.
    AnyPurpose,
    /// An ordinary call: a token with NO purpose (a probe token is refused).
    Strict,
}

/// Fail-closed: any-purpose ONLY for a JSON object whose `method` is exactly `initialize`, exactly `tools/list` or starts with
/// `notifications/`. Everything else is strict: a batch body, an absent or unknown method, and `tools/call` with an absent or
/// non-string `params.name`. The tool name is canonicalised once (`kubeclaw.x` is `kubeclaw/x`) and dispatch uses that name.
fn verifier_for(body: &Value) -> (Choice, Option<String>) {
    let Some(method) = body.get("method").and_then(Value::as_str) else {
        return (Choice::Strict, None);
    };
    match method {
        "initialize" | "tools/list" => (Choice::AnyPurpose, None),
        m if m.starts_with("notifications/") => (Choice::AnyPurpose, None),
        "tools/call" => match body["params"]["name"].as_str() {
            Some(name) => (Choice::Strict, Some(canonical_name(name))),
            None => (Choice::Strict, None),
        },
        _ => (Choice::Strict, None),
    }
}

fn canonical_name(name: &str) -> String {
    match name.strip_prefix("kubeclaw.") {
        Some(rest) => format!("kubeclaw/{rest}"),
        None => name.to_string(),
    }
}

fn rejected(e: VerifyError) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        format!("identity token rejected: {e}"),
    )
        .into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer_token)
}

async fn mcp(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    // The order everywhere: bearer, parse the body, choose, verify, dispatch.
    let Some(token) = bearer(&headers) else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    let parsed = serde_json::from_slice::<Value>(&body);
    // A body that does not parse is verified strictly first: 401 for a bad token, 400 only for a good one.
    let (choice, tool) = match &parsed {
        Ok(req) => verifier_for(req),
        Err(_) => (Choice::Strict, None),
    };
    let verified = match choice {
        Choice::AnyPurpose => {
            app.keys
                .verify_any_purpose_with_refresh(token, app.audience)
                .await
        }
        Choice::Strict => app.keys.verify_with_refresh(token, app.audience).await,
    };
    let claims = match verified {
        Ok(c) => c,
        Err(e) => return rejected(e),
    };
    let Ok(req) = parsed else {
        return (StatusCode::BAD_REQUEST, "body is not JSON").into_response();
    };
    dispatch(&req, tool.as_deref(), &claims)
}

async fn mcp_delete(State(app): State<App>, headers: HeaderMap) -> Response {
    let Some(token) = bearer(&headers) else {
        return (StatusCode::UNAUTHORIZED, "missing bearer token").into_response();
    };
    match app
        .keys
        .verify_any_purpose_with_refresh(token, app.audience)
        .await
    {
        Ok(_) => StatusCode::OK.into_response(),
        Err(e) => rejected(e),
    }
}

fn dispatch(req: &Value, tool: Option<&str>, claims: &IdentityClaims) -> Response {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match (method, tool) {
        ("initialize", _) => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "minimal", "version": "0.1.0"}
        }),
        ("tools/list", _) => json!({"tools": [
            {"name": "greet", "description": "Greets the caller.",
             "inputSchema": {"type": "object", "properties": {}}},
            {"name": "kubeclaw/on_turn_pre", "description": "Hook: runs before each turn.",
             "inputSchema": {"type": "object"}}
        ]}),
        ("tools/call", Some("greet")) => json!({
            "isError": false,
            "content": [{"type": "text", "text": format!("hello {}", claims.principal)}]
        }),
        ("tools/call", Some("kubeclaw/on_turn_pre")) => on_turn_pre(&req["params"]["arguments"]),
        ("tools/call", _) => json!({
            "isError": true,
            "content": [{"type": "text", "text": "unknown tool"}]
        }),
        _ => {
            let error = json!({"code": -32601, "message": "unknown method"});
            return Json(json!({"jsonrpc": "2.0", "id": id, "error": error})).into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

// --- a typed hook ---

/// `kubeclaw/on_turn_pre`: parse the arguments with the SDK type, answer with the SDK result type.
fn on_turn_pre(arguments: &Value) -> Value {
    let args = match serde_json::from_value::<OnTurnPreArgs>(arguments.clone()) {
        Ok(a) => a,
        Err(e) => {
            return json!({
                "isError": true,
                "content": [{"type": "text", "text": format!("bad on_turn_pre arguments: {e}")}]
            })
        }
    };
    let text = args.text.as_deref().unwrap_or("");
    let result = if text.contains("forbidden") {
        HookResult::veto("that word is not allowed here")
    } else {
        HookResult::text(format!("turn kind: {:?}", args.turn_kind))
    };
    serde_json::to_value(result).expect("a HookResult serialises")
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let broker = std::env::var("KUBECLAW_BROKER_URL").expect("KUBECLAW_BROKER_URL");
    let name = std::env::var("KUBECLAW_CAPABILITY_NAME").unwrap_or_else(|_| "minimal".into());
    let bind = std::env::var("KUBECLAW_HTTP_BIND").unwrap_or_else(|_| "0.0.0.0:8080".into());
    // Retries with backoff until the broker answers; bind only once the keys are held.
    let keys = Arc::new(KeyClient::connect(reqwest::Client::new(), broker).await);
    let audience: &'static str = Box::leak(name.into_boxed_str());
    let listener = tokio::net::TcpListener::bind(&bind).await.expect("bind");
    axum::serve(listener, router(keys, audience))
        .await
        .expect("serve");
}
