//! A stub broker for capability `upstream` tests: answers MCP streamable-HTTP the way an upstream server behind the broker route
//! would, and records every request it receives (docs/specs/2026-11-09-v2-capability-upstream.md section 7).
#![allow(dead_code)]

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

/// One request the stub saw. Header names are lowercase.
#[derive(Debug, Clone)]
pub struct Seen {
    pub method: String,
    pub path: String,
    pub query: Option<String>,
    pub headers: Vec<(String, String)>,
    pub rpc_method: Option<String>,
    pub body: Value,
}

impl Seen {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
    /// Names of every `x-kubeclaw-*` header, sorted.
    pub fn kubeclaw_headers(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .headers
            .iter()
            .map(|(k, _)| k.clone())
            .filter(|k| k.starts_with("x-kubeclaw-"))
            .collect();
        v.sort();
        v
    }
}

#[derive(Default)]
pub struct Stub {
    seen: Mutex<Vec<Seen>>,
    refuse: Mutex<Option<u16>>,
    result_meta: Mutex<Option<Value>>,
}

impl Stub {
    pub fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
    /// Every POST (not the DELETE) now answers `status` with an empty body.
    pub fn refuse_with(&self, status: u16) {
        *self.refuse.lock().unwrap() = Some(status);
    }
    /// The `_meta` the next `tools/call` results carry.
    pub fn set_result_meta(&self, meta: Value) {
        *self.result_meta.lock().unwrap() = Some(meta);
    }
}

async fn handle(State(s): State<Arc<Stub>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let bytes = to_bytes(body, 1 << 20).await.unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let rpc_method = body
        .get("method")
        .and_then(Value::as_str)
        .map(str::to_string);
    s.seen.lock().unwrap().push(Seen {
        method: parts.method.to_string(),
        path: parts.uri.path().to_string(),
        query: parts.uri.query().map(str::to_string),
        headers: parts
            .headers
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_string(),
                    v.to_str().unwrap_or("<binary>").to_string(),
                )
            })
            .collect(),
        rpc_method: rpc_method.clone(),
        body: body.clone(),
    });
    if parts.method == Method::DELETE {
        return StatusCode::OK.into_response();
    }
    if let Some(status) = *s.refuse.lock().unwrap() {
        return StatusCode::from_u16(status).unwrap().into_response();
    }
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match rpc_method.as_deref() {
        Some("initialize") => {
            let v = json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "stub", "version": "1"}}});
            let mut r =
                ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response();
            r.headers_mut()
                .insert("mcp-session-id", HeaderValue::from_static("sess-1"));
            r
        }
        Some(m) if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => {
            let v = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "search", "description": "d", "inputSchema": {"type": "object"}}]}});
            ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
        }
        Some("tools/call") => {
            let mut result =
                json!({"content": [{"type": "text", "text": "found it"}], "isError": false});
            if let Some(meta) = s.result_meta.lock().unwrap().clone() {
                result["_meta"] = meta;
            }
            // SSE on purpose: the broker hop must carry a streamed answer.
            let v = json!({"jsonrpc": "2.0", "id": id, "result": result});
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                format!("event: message\ndata: {v}\n\n"),
            )
                .into_response()
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// Starts the stub on an ephemeral port; returns its base URL (no trailing slash) and the handle.
pub async fn spawn() -> (String, Arc<Stub>) {
    let stub = Arc::new(Stub::default());
    let app = Router::new().fallback(handle).with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), stub)
}
