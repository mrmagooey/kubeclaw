use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::Duration;

pub const MAX_BODY: usize = 1_048_576;
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
pub const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub session_id: Option<String>,
    pub content_type: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Rpc {
    Result(Value),
    Error(Value),
}

impl Reply {
    pub fn is_sse(&self) -> bool {
        self.content_type
            .to_ascii_lowercase()
            .starts_with("text/event-stream")
    }

    /// The JSON-RPC outcome of a 2xx reply; any other status is an Err naming it.
    pub fn rpc(&self, id: u64) -> Result<Rpc, String> {
        if !(200..300).contains(&self.status) {
            let snippet: String = self.body.chars().take(200).collect();
            return Err(format!("HTTP {}: {snippet}", self.status));
        }
        // Mirrors the coordinator: SSE by content type or by a body that starts with `data:`/`event:`.
        let trimmed = self.body.trim_start();
        let v: Value =
            if self.is_sse() || trimmed.starts_with("data:") || trimmed.starts_with("event:") {
                crate::sse::decode_sse(&self.body, &json!(id))?
            } else {
                let v: Value = serde_json::from_str(&self.body)
                    .map_err(|e| format!("HTTP {} body is not JSON: {e}", self.status))?;
                if !crate::sse::id_matches(&v, id) && !crate::sse::null_id_error(&v) {
                    return Err(format!(
                        "JSON reply answers a different request (expected id {id})"
                    ));
                }
                v
            };
        if let Some(r) = v.get("result") {
            return Ok(Rpc::Result(r.clone()));
        }
        if let Some(e) = v.get("error") {
            return Ok(Rpc::Error(e.clone()));
        }
        Err("JSON-RPC reply has neither result nor error".into())
    }
}

pub struct Opened {
    pub session: Option<String>,
    pub init: Reply,
    pub init_rpc: Result<Rpc, String>,
    pub initialized: Result<Reply, String>,
}

pub struct Driver {
    http: reqwest::Client,
    url: String,
    next_id: AtomicU64,
    redirects: Mutex<Vec<String>>,
    requests: AtomicU64,
}

impl Driver {
    pub fn new(url: &str) -> Driver {
        Driver {
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("reqwest client"),
            url: url.to_string(),
            next_id: AtomicU64::new(1),
            redirects: Mutex::new(Vec::new()),
            requests: AtomicU64::new(0),
        }
    }

    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn request_count(&self) -> u64 {
        self.requests.load(Ordering::Relaxed)
    }

    pub fn redirects(&self) -> Vec<String> {
        self.redirects.lock().unwrap().clone()
    }

    async fn send(
        &self,
        what: &str,
        mut req: reqwest::RequestBuilder,
        token: Option<&str>,
        session: Option<&str>,
    ) -> Result<Reply, String> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        if let Some(s) = session {
            req = req.header("Mcp-Session-Id", s);
        }
        let mut resp = req
            .send()
            .await
            .map_err(|e| format!("{what}: transport error: {e}"))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .map(|l| format!(" Location: {l}"))
                .unwrap_or_default();
            self.redirects
                .lock()
                .unwrap()
                .push(format!("{what} -> HTTP {status}{loc}"));
        }
        let h = |n: &str| {
            resp.headers()
                .get(n)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (session_id, content_type) =
            (h("mcp-session-id"), h("content-type").unwrap_or_default());
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("{what}: reading body: {e}"))?
        {
            buf.extend_from_slice(&chunk);
            if buf.len() > MAX_BODY {
                return Err(format!("{what}: response body exceeds {MAX_BODY} bytes"));
            }
        }
        Ok(Reply {
            status,
            session_id,
            content_type,
            body: String::from_utf8_lossy(&buf).into_owned(),
        })
    }

    pub async fn post(
        &self,
        token: Option<&str>,
        session: Option<&str>,
        body: &Value,
    ) -> Result<Reply, String> {
        let what = format!("POST {}", body["method"].as_str().unwrap_or("?"));
        let req = self
            .http
            .post(&self.url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .body(body.to_string());
        self.send(&what, req, token, session).await
    }

    pub async fn delete(
        &self,
        token: Option<&str>,
        session: Option<&str>,
    ) -> Result<Reply, String> {
        self.send("DELETE", self.http.delete(&self.url), token, session)
            .await
    }

    pub async fn initialize(
        &self,
        token: Option<&str>,
    ) -> Result<(Reply, Result<Rpc, String>), String> {
        let id = self.next_id();
        let body = json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":{
            "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
            "clientInfo": {"name": "kubeclaw-conformance-capability", "version": env!("CARGO_PKG_VERSION")}}});
        let reply = self.post(token, None, &body).await?;
        let rpc = reply.rpc(id);
        Ok((reply, rpc))
    }

    pub async fn notify_initialized(
        &self,
        token: Option<&str>,
        session: Option<&str>,
    ) -> Result<Reply, String> {
        self.post(
            token,
            session,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .await
    }

    pub async fn open(&self, token: &str) -> Result<Opened, String> {
        let (init, init_rpc) = self.initialize(Some(token)).await?;
        let session = init.session_id.clone();
        let initialized = if matches!(init_rpc, Ok(Rpc::Result(_))) {
            self.notify_initialized(Some(token), session.as_deref())
                .await
        } else {
            Err("not sent: initialize did not return a result".into())
        };
        Ok(Opened {
            session,
            init,
            init_rpc,
            initialized,
        })
    }

    pub async fn call(
        &self,
        token: &str,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<(Reply, Result<Rpc, String>), String> {
        let id = self.next_id();
        let reply = self
            .post(
                Some(token),
                session,
                &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
            )
            .await?;
        let rpc = reply.rpc(id);
        Ok((reply, rpc))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{spawn_fake, Handler};
    use std::sync::Arc;

    type Log = Arc<Mutex<Vec<String>>>;

    fn hdr(h: &axum::http::HeaderMap, n: &str) -> String {
        h.get(n)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    #[tokio::test]
    async fn post_sends_accept_and_bearer() {
        let log: Log = Default::default();
        let l = log.clone();
        let h: Handler = Arc::new(move |_, hd, _| {
            l.lock().unwrap().push(format!(
                "{}|{}",
                hdr(hd, "accept"),
                hdr(hd, "authorization")
            ));
            (
                200,
                vec![("content-type".into(), "application/json".into())],
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.into(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        d.post(Some("t"), None, &json!({"method":"ping"}))
            .await
            .unwrap();
        assert_eq!(
            log.lock().unwrap()[0],
            "application/json, text/event-stream|Bearer t"
        );
    }

    #[tokio::test]
    async fn json_reply_is_result() {
        let h: Handler = Arc::new(|_, _, _| {
            (
                200,
                vec![("content-type".into(), "application/json".into())],
                r#"{"jsonrpc":"2.0","id":4,"result":{"a":1}}"#.into(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        assert_eq!(r.rpc(4).unwrap(), Rpc::Result(json!({"a":1})));
    }

    #[tokio::test]
    async fn sse_reply_decodes() {
        let body = "id: 1\ndata:\n\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":5,\"error\":{\"code\":-1}}\n\n";
        let h: Handler = Arc::new(move |_, _, _| {
            (
                200,
                vec![("content-type".into(), "text/event-stream".into())],
                body.into(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        assert!(r.is_sse());
        assert_eq!(r.rpc(5).unwrap(), Rpc::Error(json!({"code":-1})));
    }

    #[tokio::test]
    async fn session_id_is_echoed() {
        let log: Log = Default::default();
        let l = log.clone();
        let h: Handler = Arc::new(move |_, hd, body| {
            let m = body["method"].as_str().unwrap_or("").to_string();
            l.lock()
                .unwrap()
                .push(format!("{m}|{}", hdr(hd, "mcp-session-id")));
            let id = body["id"].as_u64().unwrap_or(0);
            (
                200,
                vec![
                    ("content-type".into(), "application/json".into()),
                    ("mcp-session-id".into(), "sess-1".into()),
                ],
                format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{}}}}"#),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let o = d.open("t").await.unwrap();
        assert_eq!(o.session.as_deref(), Some("sess-1"));
        assert!(o.initialized.is_ok());
        let (_, rpc) = d
            .call("t", o.session.as_deref(), "tools/list", json!({}))
            .await
            .unwrap();
        assert!(matches!(rpc, Ok(Rpc::Result(_))));
        let log = log.lock().unwrap();
        assert_eq!(log[0], "initialize|");
        assert_eq!(log[1], "notifications/initialized|sess-1");
        assert_eq!(log[2], "tools/list|sess-1");
    }

    #[tokio::test]
    async fn redirect_recorded_not_followed() {
        let hits = Arc::new(Mutex::new(0usize));
        let hc = hits.clone();
        let h: Handler = Arc::new(move |_, _, _| {
            *hc.lock().unwrap() += 1;
            (
                302,
                vec![("location".into(), "/elsewhere".into())],
                String::new(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        assert_eq!(r.status, 302);
        let red = d.redirects();
        assert_eq!(red.len(), 1);
        assert!(red[0].contains("/elsewhere"), "{red:?}");
        // Exactly the one original request; the Location target was never fetched.
        assert_eq!(*hits.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn json_reply_for_other_id_is_err() {
        let h: Handler = Arc::new(|_, _, _| {
            (
                200,
                vec![("content-type".into(), "application/json".into())],
                r#"{"jsonrpc":"2.0","id":9,"result":{}}"#.into(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        assert!(r.rpc(4).unwrap_err().contains("different request"));
        assert!(r.rpc(9).is_ok());
    }

    #[tokio::test]
    async fn sse_sniffed_from_body_without_content_type() {
        let h: Handler = Arc::new(|_, _, _| {
            (
                200,
                vec![("content-type".into(), "text/plain".into())],
                "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{}}\n\n".into(),
            )
        });
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        assert!(r.rpc(3).is_ok());
    }

    #[tokio::test]
    async fn oversize_body_is_bounded_error() {
        let h: Handler = Arc::new(|_, _, _| (200, vec![], "x".repeat(2 * 1024 * 1024)));
        let d = Driver::new(&spawn_fake(h).await);
        let e = d
            .post(None, None, &json!({"method":"x"}))
            .await
            .unwrap_err();
        assert!(e.contains("1048576"), "{e}");
    }

    #[tokio::test]
    async fn non_2xx_rpc_is_err() {
        let h: Handler = Arc::new(|_, _, _| (401, vec![], "no".into()));
        let d = Driver::new(&spawn_fake(h).await);
        let r = d.post(None, None, &json!({"method":"x"})).await.unwrap();
        let e = r.rpc(1).unwrap_err();
        assert!(e.starts_with("HTTP 401") && e.contains("no"), "{e}");
    }

    #[tokio::test]
    async fn closed_port_is_err() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let d = Driver::new(&format!("http://127.0.0.1:{port}/mcp"));
        assert!(d.post(None, None, &json!({"method":"x"})).await.is_err());
    }
}
