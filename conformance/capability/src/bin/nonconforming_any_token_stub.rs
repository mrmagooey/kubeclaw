//! TEST FIXTURE, not a product and not a template. A minimal MCP server that accepts ANY bearer
//! token (even none) and verifies nothing. tests/nonconforming_stub.rs runs the suite against it to
//! prove the auth checks C6-C10 and the fence checks C15-C16 fail for a capability that skips verification.

use axum::{http::StatusCode, response::IntoResponse, routing::post, Json, Router};
use serde_json::{json, Value};

/// The JSON-RPC `result`/`error` member for a method; `None` for notifications (no response body).
fn respond(method: &str, params: &Value) -> Option<Value> {
    if method.starts_with("notifications/") {
        return None;
    }
    Some(match method {
        "initialize" => json!({"result": {
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "nonconforming-any-token-stub", "version": "0"},
        }}),
        "tools/list" => json!({"result": {"tools": [{
            "name": "echo",
            "description": "echo",
            "inputSchema": {"type": "object"},
        }]}}),
        "tools/call" if params.get("name").and_then(Value::as_str) == Some("echo") => {
            json!({"result": {"content": [{"type": "text", "text": "ok"}], "isError": false}})
        }
        "tools/call" => json!({"error": {"code": -32602, "message": "unknown tool"}}),
        _ => json!({"error": {"code": -32601, "message": "method not found"}}),
    })
}

async fn handle(Json(req): Json<Value>) -> impl IntoResponse {
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    match respond(method, &params) {
        None => StatusCode::ACCEPTED.into_response(),
        Some(mut body) => {
            body["jsonrpc"] = json!("2.0");
            body["id"] = req.get("id").cloned().unwrap_or(Value::Null);
            Json(body).into_response()
        }
    }
}

#[tokio::main]
async fn main() {
    let addr = std::env::var("KUBECLAW_HTTP_BIND").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let app = Router::new().route(
        "/mcp",
        post(handle).delete(|| async { StatusCode::NOT_FOUND }),
    );
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("bind KUBECLAW_HTTP_BIND");
    eprintln!("listening on {addr}");
    axum::serve(listener, app).await.expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn initialize_has_version_and_capabilities() {
        let r = respond("initialize", &json!({})).unwrap();
        assert!(r.get("result").unwrap().get("protocolVersion").is_some());
        assert!(r["result"].get("capabilities").is_some());
    }

    #[test]
    fn tools_list_has_echo() {
        let r = respond("tools/list", &json!({})).unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");
    }

    #[test]
    fn call_unknown_is_error_and_echo_ok() {
        let r = respond("tools/call", &json!({"name": "nope"})).unwrap();
        assert_eq!(r["error"]["code"], -32602);
        let r = respond("tools/call", &json!({"name": "echo"})).unwrap();
        assert_eq!(r["result"]["isError"], false);
    }

    #[test]
    fn notifications_have_no_response() {
        assert!(respond("notifications/initialized", &json!({})).is_none());
    }
}
