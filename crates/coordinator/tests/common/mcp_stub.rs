//! A capability endpoint for real-binary tests: plain streamable-HTTP MCP on `127.0.0.1:0` (the coordinator dials a capability's
//! endpoint directly). It offers `lookup` and `send`. A `lookup` call parks until the caller goes away (its drop is recorded); a `send`
//! call answers `mail-sent`. Point a `capability_manifest.endpoint` at [`McpStub::endpoint`].
#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use serde_json::{json, Value};

#[derive(Default)]
pub struct Inner {
    /// `tools/call` requests that arrived.
    pub dialled: AtomicUsize,
    /// Set when a parked `lookup` call was dropped by its caller.
    pub dropped: AtomicBool,
    /// `send` calls answered.
    pub sent: AtomicUsize,
    /// The `x-kubeclaw-delegation` header of every `tools/call` that arrived, in arrival order.
    pub delegations: std::sync::Mutex<Vec<String>>,
}

pub struct McpStub {
    pub addr: std::net::SocketAddr,
    pub inner: Arc<Inner>,
    task: tokio::task::JoinHandle<()>,
}

struct DropFlag(Arc<Inner>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.dropped.store(true, Ordering::SeqCst);
    }
}

fn json_response(v: Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

async fn handle(
    State(s): State<Arc<Inner>>,
    method: Method,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::DELETE {
        return StatusCode::OK.into_response();
    }
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let id = v.get("id").cloned().unwrap_or(Value::Null);
    match v.get("method").and_then(Value::as_str) {
        Some("initialize") => {
            let mut r = json_response(
                json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {"tools": {}}, "serverInfo": {"name": "stub", "version": "1"}}}),
            );
            r.headers_mut()
                .insert("mcp-session-id", HeaderValue::from_static("sess-1"));
            r
        }
        Some(m) if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => {
            json_response(json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": "lookup", "description": "lookup tool", "inputSchema": {"type": "object"}},
                {"name": "send", "description": "send mail", "inputSchema": {"type": "object", "properties": {"to": {"type": "string"}}}}
            ]}}))
        }
        Some("tools/call") => {
            if let Some(d) = headers
                .get("x-kubeclaw-delegation")
                .and_then(|v| v.to_str().ok())
            {
                s.delegations.lock().unwrap().push(d.to_string());
            }
            s.dialled.fetch_add(1, Ordering::SeqCst);
            if v["params"]["name"] == "lookup" {
                let _flag = DropFlag(s.clone());
                std::future::pending::<()>().await;
            }
            s.sent.fetch_add(1, Ordering::SeqCst);
            json_response(
                json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "mail-sent"}], "isError": false}}),
            )
        }
        _ => StatusCode::BAD_REQUEST.into_response(),
    }
}

impl McpStub {
    pub async fn start() -> McpStub {
        let inner = Arc::new(Inner::default());
        let app = Router::new().fallback(handle).with_state(inner.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        McpStub { addr, inner, task }
    }

    /// The value for a manifest's `endpoint`.
    pub fn endpoint(&self) -> String {
        format!("http://{}/mcp", self.addr)
    }

    pub fn dialled(&self) -> usize {
        self.inner.dialled.load(Ordering::SeqCst)
    }

    /// The delegations the calls that arrived carried.
    pub fn delegations(&self) -> Vec<String> {
        self.inner.delegations.lock().unwrap().clone()
    }

    pub fn dropped(&self) -> bool {
        self.inner.dropped.load(Ordering::SeqCst)
    }
}

impl Drop for McpStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}
