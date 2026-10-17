//! TEST FIXTURE: a KubeClaw-agnostic MCP streamable-HTTP server standing in for
//! an unmodified upstream (spec §4). It requires its OWN bearer token (read from
//! a file on every request) and knows nothing of KubeClaw. Not production code.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use serde_json::{json, Value};

use crate::credential::read_upstream_token;

pub const WHOAMI_PREFIX: &str = "upstream_auth=";

pub struct FixtureState {
    token_file: PathBuf,
    requests: AtomicU64,
    sessions: Mutex<HashSet<String>>,
}

impl FixtureState {
    pub fn new(token_file: PathBuf) -> Arc<FixtureState> {
        Arc::new(FixtureState {
            token_file,
            requests: AtomicU64::new(0),
            sessions: Mutex::new(HashSet::new()),
        })
    }
    pub fn requests(&self) -> u64 {
        self.requests.load(Ordering::SeqCst)
    }
}

/// `upstream_auth=<auth> kubeclaw_headers=<none|a,b> requests=<n>`; header
/// names are lowercased, sorted and deduplicated.
pub fn whoami_text(auth: &str, kubeclaw_headers: &[String], requests: u64) -> String {
    let mut names: Vec<String> = kubeclaw_headers.iter().map(|h| h.to_lowercase()).collect();
    names.sort();
    names.dedup();
    let hdrs = if names.is_empty() {
        "none".to_string()
    } else {
        names.join(",")
    };
    format!("{WHOAMI_PREFIX}{auth} kubeclaw_headers={hdrs} requests={requests}")
}

/// The per-request log line the e2e greps for (logged before the bearer check).
fn log_line(method: Option<&str>) -> String {
    format!("fake-upstream-mcp request method={}", method.unwrap_or("-"))
}

pub fn router(state: Arc<FixtureState>) -> Router {
    Router::new().route("/mcp", any(mcp)).with_state(state)
}

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn json_response(v: &Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

async fn mcp(
    State(st): State<Arc<FixtureState>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let n = st.requests.fetch_add(1, Ordering::SeqCst) + 1;
    let rpc: Option<Value> = if method == Method::POST {
        serde_json::from_slice(&body).ok()
    } else {
        None
    };
    let rpc_method = rpc.as_ref().and_then(|v| v["method"].as_str());
    tracing::info!("{}", log_line(rpc_method));

    // The upstream's OWN credential, re-read every request.
    let expected = match read_upstream_token(&st.token_file) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("fake-upstream-mcp credential error: {e}");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let auth = headers.get(header::AUTHORIZATION);
    if auth != Some(expected.header_value()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    match method {
        Method::POST => {}
        Method::DELETE => {
            let known = headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|sid| st.sessions.lock().unwrap().remove(sid));
            return if known {
                StatusCode::OK.into_response()
            } else {
                StatusCode::NOT_FOUND.into_response()
            };
        }
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }

    let Some(rpc) = rpc else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    match rpc["method"].as_str().unwrap_or("") {
        "initialize" => {
            let sid = format!("s{n}");
            st.sessions.lock().unwrap().insert(sid.clone());
            let v = rpc_result(
                &id,
                json!({
                    "protocolVersion":"2025-06-18",
                    "capabilities":{"tools":{}},
                    "serverInfo":{"name":"fake-upstream-mcp","version":env!("CARGO_PKG_VERSION")}
                }),
            );
            let mut r = json_response(&v);
            r.headers_mut()
                .insert("mcp-session-id", HeaderValue::from_str(&sid).unwrap());
            r
        }
        m if m.starts_with("notifications/") => StatusCode::ACCEPTED.into_response(),
        "tools/list" => json_response(&rpc_result(
            &id,
            json!({"tools":[{"name":"whoami","description":"Reports what this upstream received","inputSchema":{"type":"object"}}]}),
        )),
        "tools/call" => {
            let v = if rpc["params"]["name"] == "whoami" {
                let kc: Vec<String> = headers
                    .keys()
                    .map(|k| k.as_str().to_string())
                    .filter(|k| k.starts_with("x-kubeclaw-"))
                    .collect();
                let auth = auth.and_then(|v| v.to_str().ok()).unwrap_or("");
                rpc_result(
                    &id,
                    json!({"content":[{"type":"text","text":whoami_text(auth, &kc, n)}]}),
                )
            } else {
                rpc_error(&id, -32602, "unknown tool")
            };
            let sse = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|a| a.contains("text/event-stream"));
            if sse {
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    format!("event: message\ndata: {v}\n\n"),
                )
                    .into_response()
            } else {
                json_response(&v)
            }
        }
        _ => json_response(&rpc_error(&id, -32601, "method not found")),
    }
}

pub async fn serve(bind: &str, state: Arc<FixtureState>) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(bind = %bind, "fake-upstream-mcp listening");
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    async fn spawn(token: &str) -> (String, Arc<FixtureState>, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("tok");
        std::fs::write(&p, format!("{token}\n")).unwrap();
        let st = FixtureState::new(p);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let app = router(st.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (format!("http://{addr}/mcp"), st, d)
    }

    fn call_body() -> Value {
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"whoami"}})
    }

    #[tokio::test]
    async fn rejects_any_bearer_but_its_own() {
        let (url, st, _d) = spawn("up").await;
        let c = reqwest::Client::new();
        let r = c.post(&url).json(&call_body()).send().await.unwrap();
        assert_eq!(r.status(), 401);
        for bad in [
            "Bearer wrong",
            "Bearer eyJhbGciOiJFZERTQSJ9.eyJpc3MiOiJrdWJlY2xhdyJ9.c2ln",
        ] {
            let r = c
                .post(&url)
                .header("authorization", bad)
                .json(&call_body())
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 401);
        }
        let r = c
            .post(&url)
            .header("authorization", "Bearer up")
            .json(&call_body())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(st.requests(), 4);
    }

    #[tokio::test]
    async fn unreadable_token_file_is_500() {
        let (url, st, d) = spawn("up").await;
        std::fs::remove_file(d.path().join("tok")).unwrap();
        let r = reqwest::Client::new()
            .post(&url)
            .header("authorization", "Bearer up")
            .json(&call_body())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 500);
        assert_eq!(st.requests(), 1);
    }

    async fn whoami(url: &str, extra: &[(&str, &str)]) -> String {
        let mut rb = reqwest::Client::new()
            .post(url)
            .header("authorization", "Bearer up");
        for (k, v) in extra {
            rb = rb.header(*k, *v);
        }
        let v: Value = rb
            .json(&call_body())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(v["id"], 7);
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[tokio::test]
    async fn whoami_reports_auth_kubeclaw_headers_and_count() {
        let (url, _st, _d) = spawn("up").await;
        let t = whoami(&url, &[("x-kubeclaw-a", "1"), ("X-KubeClaw-B", "2")]).await;
        assert_eq!(
            t,
            "upstream_auth=Bearer up kubeclaw_headers=x-kubeclaw-a,x-kubeclaw-b requests=1"
        );
        let t = whoami(&url, &[]).await;
        assert_eq!(
            t,
            "upstream_auth=Bearer up kubeclaw_headers=none requests=2"
        );
    }

    #[test]
    fn whoami_text_sorts_and_dedups() {
        let h = vec!["b".to_string(), "a".to_string(), "b".to_string()];
        assert_eq!(
            whoami_text("Bearer x", &h, 3),
            "upstream_auth=Bearer x kubeclaw_headers=a,b requests=3"
        );
    }

    #[tokio::test]
    async fn initialize_issues_a_session_and_delete_removes_it() {
        let (url, _st, _d) = spawn("up").await;
        let c = reqwest::Client::new();
        let r = c
            .post(&url)
            .header("authorization", "Bearer up")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let sid = r.headers()["mcp-session-id"].to_str().unwrap().to_string();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["result"]["serverInfo"]["name"], "fake-upstream-mcp");
        assert_eq!(v["result"]["protocolVersion"], "2025-06-18");
        let del = |sid: String| {
            let c = c.clone();
            let url = url.clone();
            async move {
                c.delete(&url)
                    .header("authorization", "Bearer up")
                    .header("mcp-session-id", sid)
                    .send()
                    .await
                    .unwrap()
                    .status()
            }
        };
        assert_eq!(del(sid.clone()).await, 200);
        assert_eq!(del(sid).await, 404);
    }

    #[tokio::test]
    async fn notifications_are_202_empty() {
        let (url, _st, _d) = spawn("up").await;
        let r = reqwest::Client::new()
            .post(&url)
            .header("authorization", "Bearer up")
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 202);
        assert!(r.text().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn get_is_405() {
        let (url, _st, _d) = spawn("up").await;
        let r = reqwest::Client::new()
            .get(&url)
            .header("authorization", "Bearer up")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 405);
    }

    #[tokio::test]
    async fn tools_list_unknown_tool_and_unknown_method() {
        let (url, _st, _d) = spawn("up").await;
        let post = |b: Value| {
            let url = url.clone();
            async move {
                reqwest::Client::new()
                    .post(&url)
                    .header("authorization", "Bearer up")
                    .json(&b)
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()
            }
        };
        let v = post(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
        assert_eq!(v["result"]["tools"][0]["name"], "whoami");
        let v =
            post(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope"}}))
                .await;
        assert_eq!(v["error"]["code"], -32602);
        assert_eq!(v["id"], 3);
        let v = post(json!({"jsonrpc":"2.0","id":4,"method":"bogus"})).await;
        assert_eq!(v["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn sse_when_accepted_for_tools_call() {
        let (url, _st, _d) = spawn("up").await;
        let c = reqwest::Client::new();
        let r = c
            .post(&url)
            .header("authorization", "Bearer up")
            .header("accept", "application/json, text/event-stream")
            .json(&call_body())
            .send()
            .await
            .unwrap();
        assert!(r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"));
        let body = r.text().await.unwrap();
        assert!(body.starts_with("event: message\ndata: "), "{body}");
        let line = body.lines().find(|l| l.starts_with("data: ")).unwrap();
        let v: Value = serde_json::from_str(&line["data: ".len()..]).unwrap();
        assert_eq!(v["id"], 7);
        assert!(v["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with(WHOAMI_PREFIX));
        // Without the Accept, plain JSON.
        let r = c
            .post(&url)
            .header("authorization", "Bearer up")
            .json(&call_body())
            .send()
            .await
            .unwrap();
        assert!(r.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json"));
    }

    #[test]
    fn log_line_format() {
        assert_eq!(
            log_line(Some("tools/call")),
            "fake-upstream-mcp request method=tools/call"
        );
        assert_eq!(log_line(None), "fake-upstream-mcp request method=-");
    }
}
