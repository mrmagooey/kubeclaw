//! `HttpMcpClient`: a minimal MCP streamable-HTTP client. MCP is JSON-RPC
//! 2.0 over HTTP POST to the capability's endpoint, bearer-authenticated.
//! Follows `crates/coordinator/src/llm/anthropic.rs`'s shape — a
//! hand-rolled client with a bounded request timeout and an SSE decode
//! path — for a different protocol.
//!
//! Deliberately minimal: no session resumption (`Last-Event-ID`), no
//! request batching, no handling of server-initiated requests. The spec
//! has a recorded bail-out — if this hand-rolled client fails against a
//! real off-the-shelf MCP server, the fallback is the `rmcp` SDK — and
//! keeping this small is what makes that switch cheap.

use super::{
    classify_status, CallOutcome, CallResult, CapabilityClient, CapabilityError, ErrorClass,
    McpTool,
};
use async_trait::async_trait;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// MCP protocol version this client speaks in `initialize`. Not
/// negotiated — the brief pins one version, and negotiating a range is
/// exactly the kind of scope this task's minimal subset skips.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";

/// A cancel notification is best-effort and must never hold anything up.
const CANCEL_NOTIFY_TIMEOUT: Duration = Duration::from_secs(2);

/// Sends `notifications/cancelled` for an in-flight `tools/call` if, and only if, the
/// `call_tool` future is DROPPED while it is armed (spec R11): the turn was cancelled or hit
/// its deadline. It is disarmed the moment `send` returns, success or error (the 30 s client
/// timeout is an error, not a drop), and is never created for `initialize` (which a
/// notification must not cancel). A capability may ignore the notification; the connection
/// is dropped either way. The bearer token is the same one the call used (kept in memory
/// only); the delegation header is NOT sent.
struct CancelNotifier {
    http: reqwest::Client,
    endpoint: String,
    token: String,
    session_id: Option<String>,
    request_id: u64,
    armed: bool,
}

impl CancelNotifier {
    fn body(request_id: u64) -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": request_id, "reason": "turn cancelled" },
        })
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CancelNotifier {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // No runtime (process shutdown): nothing can send it.
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let http = self.http.clone();
        let endpoint = std::mem::take(&mut self.endpoint);
        let token = std::mem::take(&mut self.token);
        let session = self.session_id.take();
        let body = Self::body(self.request_id);
        handle.spawn(async move {
            let mut req = http
                .post(&endpoint)
                .header("Authorization", format!("Bearer {token}"))
                .header("Accept", "application/json, text/event-stream")
                .timeout(CANCEL_NOTIFY_TIMEOUT)
                .json(&body);
            if let Some(sid) = session {
                req = req.header(MCP_SESSION_HEADER, sid);
            }
            // Best-effort: the result is discarded.
            let _ = req.send().await;
        });
    }
}

/// Ceiling on a single capability response body.
///
/// The request timeout bounds how long a capability can hold the turn; this
/// bounds how much it can send while it does. Mirrors
/// `llm/anthropic.rs`'s `MAX_SSE_BUFFER_BYTES` and exists for the same
/// reason -- a T2 peer is semi-trusted, and a long-running coordinator
/// process should not grow without bound because one of them misbehaves.
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub struct HttpMcpClient {
    http: reqwest::Client,
    /// JSON-RPC request ids, monotonically increasing across every request
    /// this client instance ever sends. Only has to be unique per request
    /// on the wire; nothing here correlates a response back to a specific
    /// id (there's exactly one in-flight request at a time per call), so a
    /// plain counter is enough.
    next_id: AtomicU64,
}

impl HttpMcpClient {
    /// `timeout` bounds every single request this client makes — the same
    /// construction and the same reasoning as `AnthropicProvider`'s
    /// `REQUEST_TIMEOUT` (`llm/anthropic.rs`): without a request timeout, a
    /// capability that accepts the connection and then stalls hangs the
    /// turn loop forever. Unlike the LLM call, a capability's tool call has
    /// no legitimate reason to run for minutes, so callers should pass
    /// something tool-Job-sized, not LLM-sized.
    pub fn new(timeout: Duration) -> Self {
        Self::with_extra_roots(timeout, Vec::new())
    }

    /// `new` plus operator-supplied CA roots (`KUBECLAW_CAPABILITY_CA_BUNDLE`, G6a). The built-in roots stay enabled
    /// (extra, not replacement) and hostname verification is reqwest's default ON: there is no
    /// `danger_accept_invalid_*` anywhere. Redirects are never followed: a capability answering 3xx must not steer the
    /// coordinator, with its identity bearer and `x-kubeclaw-delegation` header, to another host.
    pub fn with_extra_roots(timeout: Duration, roots: Vec<reqwest::Certificate>) -> Self {
        let mut builder = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none());
        for root in roots {
            builder = builder.add_root_certificate(root);
        }
        HttpMcpClient {
            http: builder.build().expect(
                "reqwest client with only a timeout, a redirect policy and root certificates set cannot fail to build",
            ),
            next_id: AtomicU64::new(1),
        }
    }

    /// `send_with_id` with a freshly allocated request id.
    async fn send(
        &self,
        endpoint: &str,
        token: &str,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
        delegation: Option<&str>,
    ) -> anyhow::Result<(serde_json::Value, Option<String>)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.send_with_id(id, endpoint, token, method, params, session_id, delegation)
            .await
    }

    /// Sends one JSON-RPC request and returns its `result` value plus any
    /// `Mcp-Session-Id` the server handed back on THIS response — the
    /// caller decides whether to carry it forward. An `error` member is
    /// surfaced as an `Err` carrying the server's own message; an absent
    /// `result` with no `error` either is malformed and also an `Err` —
    /// never a silent empty value standing in for either case.
    // ponytail: eight positional arguments is the honest shape here, as `build_job_spec`.
    #[allow(clippy::too_many_arguments)]
    async fn send_with_id(
        &self,
        id: u64,
        endpoint: &str,
        token: &str,
        method: &str,
        params: serde_json::Value,
        session_id: Option<&str>,
        delegation: Option<&str>,
    ) -> anyhow::Result<(serde_json::Value, Option<String>)> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        let mut req = self
            .http
            .post(endpoint)
            .header("Authorization", format!("Bearer {token}"))
            // Streamable HTTP requires the client to accept either wire
            // shape; the server picks which one it answers with.
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(sid) = session_id {
            req = req.header(MCP_SESSION_HEADER, sid);
        }
        if let Some(d) = delegation {
            // Sensitive: a bearer-equivalent token must not appear in debug output.
            let mut v = reqwest::header::HeaderValue::from_str(d)
                .map_err(|e| anyhow::anyhow!("invalid delegation header value: {e}"))?;
            v.set_sensitive(true);
            req = req.header("x-kubeclaw-delegation", v);
        }

        let resp = req.send().await.map_err(|e| {
            CapabilityError::err(
                classify_transport(&e),
                None,
                format!("calling capability at {endpoint}: {e}"),
            )
        })?;

        let status = resp.status();
        let client_error = status.is_client_error();
        if !status.is_success() && !client_error {
            // 5xx, or a 1xx/3xx (redirects are never followed): the body is not read.
            return Err(CapabilityError::err(
                classify_status(status.as_u16()),
                Some(status.as_u16()),
                format!("capability at {endpoint} answered HTTP {status}"),
            ));
        }

        let session_id_out = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        // Bounded by SIZE as well as by time. The request timeout above caps
        // how LONG a capability can hold us, but says nothing about how MUCH
        // it can send in that window -- a fast connection can buffer a great
        // deal into one String in a few seconds. A capability is T2:
        // semi-trusted, and explicitly expected to sometimes be third-party
        // code. `llm/anthropic.rs` bounds its own SSE buffer for exactly this
        // reason (MAX_SSE_BUFFER_BYTES, "against a truncated or adversarial
        // response"); this is the same guard for the same class of peer.
        //
        // Streamed rather than `resp.text()` so the cap is enforced as bytes
        // arrive, not after they have already been buffered -- checking the
        // length of a String you have already built does not bound anything.
        let body_read: anyhow::Result<String> = async {
            let mut body_bytes: Vec<u8> = Vec::new();
            use futures::StreamExt;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| {
                    // The status line already arrived: the capability ANSWERED, so this is never `Connection` (a
                    // pre-response class that may advance the breaker from a call site, Correction C4).
                    let class = if e.is_timeout() {
                        ErrorClass::Timeout
                    } else {
                        ErrorClass::InvalidResponse
                    };
                    CapabilityError::err(
                        class,
                        None,
                        format!("reading capability response body from {endpoint}: {e}"),
                    )
                })?;
                if body_bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return Err(invalid(format!(
                        "capability response from {endpoint} exceeded \
                         {MAX_RESPONSE_BYTES} bytes; aborting to bound memory"
                    )));
                }
                body_bytes.extend_from_slice(&chunk);
            }
            String::from_utf8(body_bytes).map_err(|e| {
                invalid(format!(
                    "capability response from {endpoint} was not valid UTF-8: {e}"
                ))
            })
        }
        .await;

        if client_error {
            // A 4xx is user-specific (spec 5.3): it is Http4xx by status ONLY. Any failure reading its body
            // (oversize, non-UTF-8, reset, timeout) just means "no JSON-RPC message"; it must never become a class
            // that advances the breaker, or one user's 4xx could hide a capability from everyone.
            let rpc_message = body_read
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
                .and_then(|v| rpc_error_message(&v));
            let message = match rpc_message {
                Some(m) => format!("capability {endpoint} returned a JSON-RPC error: {m}"),
                None => format!("capability at {endpoint} answered HTTP {status}"),
            };
            return Err(CapabilityError::err(
                ErrorClass::Http4xx,
                Some(status.as_u16()),
                message,
            ));
        }

        // Prefer the declared content-type, but a real SSE body is also
        // unambiguous by its own shape (`data:`/`event:` lines, never a
        // bare '{'), so fall back to sniffing it. This is not just
        // defensiveness: `wiremock::ResponseTemplate::set_body_string`
        // unconditionally stamps `Content-Type: text/plain` at response
        // generation time, even after an explicit `insert_header("content-
        // type", "text/event-stream")` earlier in the same builder chain —
        // so a test server emitting SSE cannot always be trusted to carry
        // the header a real capability would. Body-shape is the ground
        // truth either way.
        let body_text = body_read?;
        let trimmed = body_text.trim_start();
        let looks_like_sse = content_type.contains("text/event-stream")
            || trimmed.starts_with("data:")
            || trimmed.starts_with("event:");
        let envelope: serde_json::Value = if looks_like_sse {
            decode_sse_response(&body_text).map_err(|e| invalid(e.to_string()))?
        } else {
            serde_json::from_str(&body_text).map_err(|e| {
                invalid(format!(
                    "capability response at {endpoint} is not valid JSON: {e}"
                ))
            })?
        };

        if let Some(message) = rpc_error_message(&envelope) {
            return Err(CapabilityError::err(
                ErrorClass::McpError,
                None,
                format!("capability {endpoint} returned a JSON-RPC error: {message}"),
            ));
        }

        let result = envelope.get("result").cloned().ok_or_else(|| {
            invalid(format!(
                "capability {endpoint} response has neither 'result' nor 'error'"
            ))
        })?;
        Ok((result, session_id_out))
    }

    /// `initialize`, once per trait call. Returns the `Mcp-Session-Id` to
    /// echo back on the request that follows, if the server issued one —
    /// this client holds no session state across separate `list_tools`/
    /// `call_tool` calls, so each call establishes its own.
    async fn initialize(&self, endpoint: &str, token: &str) -> anyhow::Result<Option<String>> {
        let params = serde_json::json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "kubeclaw-coordinator",
                "version": env!("CARGO_PKG_VERSION"),
            },
        });
        let (_result, session_id) = self
            .send(endpoint, token, "initialize", params, None, None)
            .await?;
        Ok(session_id)
    }
}

/// Classifies a reqwest transport failure from its source chain ONLY (never its text, except the connector's fixed
/// "dns error" marker): `tls` when a rustls error is in the chain, `connect_refused` when an `io::Error` says so, `dns`
/// for a failed name lookup, `timeout` for the client timeout, else `connection`.
fn classify_transport(e: &reqwest::Error) -> ErrorClass {
    if e.is_timeout() {
        return ErrorClass::Timeout;
    }
    let (mut refused, mut dns, mut tls) = (false, false, false);
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(c) = cause {
        if let Some(io) = c.downcast_ref::<std::io::Error>() {
            refused |= io.kind() == std::io::ErrorKind::ConnectionRefused;
            tls |= io_holds_rustls(io);
        }
        tls |= c.downcast_ref::<rustls::Error>().is_some();
        // ponytail: hyper-util marks a failed lookup ONLY by this fixed text -- its `ConnectError` type is not exported, so
        // there is no type to downcast to (checked against hyper-util 0.1.20). It is a constant of the connector, not
        // endpoint-derived text; the error's message is never stored.
        dns |= c.to_string().contains("dns error");
        cause = c.source();
    }
    if tls {
        ErrorClass::Tls
    } else if refused {
        ErrorClass::ConnectRefused
    } else if dns && e.is_connect() {
        ErrorClass::Dns
    } else {
        ErrorClass::Connection
    }
}

/// `io::Error::source()` skips the boxed inner error and tokio-rustls nests `Other(InvalidData(rustls::Error))`:
/// walk `get_ref()` through every nested `io::Error` (a single `get_ref().downcast_ref::<rustls::Error>()` is false).
fn io_holds_rustls(io: &std::io::Error) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = io.get_ref().map(|e| e as _);
    while let Some(c) = cur {
        if c.downcast_ref::<rustls::Error>().is_some() {
            return true;
        }
        cur = match c.downcast_ref::<std::io::Error>() {
            Some(i) => i.get_ref().map(|e| e as _),
            None => c.source(),
        };
    }
    false
}

/// The `error.message` of a JSON-RPC envelope carrying an `error` member (a fixed text when it has no message).
fn rpc_error_message(envelope: &serde_json::Value) -> Option<String> {
    envelope.get("error").map(|e| {
        e.get("message")
            .and_then(|m| m.as_str())
            .unwrap_or("capability returned a JSON-RPC error with no message")
            .to_string()
    })
}

fn invalid(message: String) -> anyhow::Error {
    CapabilityError::err(ErrorClass::InvalidResponse, None, message)
}

/// The JSON-RPC NOTIFICATION (no `id`) telling a capability its task ended without a completion (spec §6).
/// MCP's `requestId` is omitted on purpose: there is no request to name; the task is named in `_meta`.
fn task_ended_body(external_id: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {
            "reason": format!("task {status}"),
            "_meta": { "kubeclaw/task": { "external_id": external_id, "status": status } },
        },
    })
}

/// Reads `data:` lines out of an SSE response body and parses the first
/// complete JSON-RPC response object found. Deliberately does not
/// implement resumability (`Last-Event-ID`) or wait for further events: a
/// streamable-HTTP POST response carries exactly one JSON-RPC response for
/// the request that opened it, so the first `data:` line IS the answer. A
/// stream that ends without ever producing one is an error, not an empty
/// result.
fn decode_sse_response(body: &str) -> anyhow::Result<serde_json::Value> {
    for line in body.lines() {
        let Some(data) = line
            .strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
        else {
            continue;
        };
        return serde_json::from_str(data.trim())
            .map_err(|e| anyhow::anyhow!("malformed SSE data line {data:?}: {e}"));
    }
    anyhow::bail!("SSE stream ended without a JSON-RPC response object")
}

#[async_trait]
impl CapabilityClient for HttpMcpClient {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        let session_id = self.initialize(endpoint, token).await?;
        let (result, _session_id) = self
            .send(
                endpoint,
                token,
                "tools/list",
                serde_json::json!({}),
                session_id.as_deref(),
                None,
            )
            .await?;

        let tools = result
            .get("tools")
            .and_then(|v| v.as_array())
            .ok_or_else(|| {
                invalid(format!(
                    "tools/list result at {endpoint} is missing a 'tools' array"
                ))
            })?;

        tools
            .iter()
            .map(|t| {
                let name = t
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        invalid(format!(
                            "a tool in {endpoint}'s tools/list is missing 'name'"
                        ))
                    })?
                    .to_string();
                let description = t
                    .get("description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let input_schema = t
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or(serde_json::json!({}));
                Ok(McpTool {
                    name,
                    description,
                    input_schema,
                })
            })
            .collect()
    }

    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallOutcome> {
        let session_id = self.initialize(endpoint, token).await?;
        let params = serde_json::json!({ "name": tool, "arguments": arguments });
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        // Armed only while the request is in flight (spec R11).
        let mut notifier = CancelNotifier {
            http: self.http.clone(),
            endpoint: endpoint.to_string(),
            token: token.to_string(),
            session_id: session_id.clone(),
            request_id: id,
            armed: true,
        };
        let sent = self
            .send_with_id(
                id,
                endpoint,
                token,
                "tools/call",
                params,
                session_id.as_deref(),
                delegation,
            )
            .await;
        notifier.disarm();
        let (result, _session_id) = sent?;

        let content = result
            .get("content")
            .cloned()
            .unwrap_or(serde_json::json!([]));
        // Fail closed: only an absent flag or JSON `false` means "not an
        // error". A non-boolean (`"true"`, 1, null, ...) is an error, so a
        // capability cannot launder it into success.
        let is_error = !matches!(
            result.get("isError"),
            None | Some(serde_json::Value::Bool(false))
        );
        Ok(CallOutcome {
            result: CallResult { content, is_error },
            meta: result.get("_meta").cloned(),
        })
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallResult> {
        self.call_tool_with_meta(endpoint, token, tool, arguments, delegation)
            .await
            .map(|o| o.result)
    }

    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        let session_id = self.initialize(endpoint, token).await?;
        let mut req = self
            .http
            .post(endpoint)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&task_ended_body(external_id, status));
        if let Some(sid) = session_id {
            req = req.header(MCP_SESSION_HEADER, sid);
        }
        let resp = req.send().await.map_err(|e| {
            CapabilityError::err(
                classify_transport(&e),
                None,
                format!("notifying capability at {endpoint}: {e}"),
            )
        })?;
        // A notification has no JSON-RPC response: any 2xx (normally 202) means it was received.
        let status = resp.status();
        if !status.is_success() {
            return Err(CapabilityError::err(
                classify_status(status.as_u16()),
                Some(status.as_u16()),
                format!("capability at {endpoint} answered the task notification with {status}"),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cancel_notification_is_a_json_rpc_notification_naming_the_request() {
        let b = CancelNotifier::body(42);
        assert_eq!(b["jsonrpc"], "2.0");
        assert_eq!(b["method"], "notifications/cancelled");
        assert_eq!(b["params"]["requestId"], 42);
        assert_eq!(b["params"]["reason"], "turn cancelled");
        assert!(b.get("id").is_none(), "a notification has no id");
    }

    #[test]
    fn decode_sse_response_parses_the_first_data_line() {
        let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n";
        let value = decode_sse_response(body).expect("valid SSE body decodes");
        assert_eq!(value["result"]["tools"], serde_json::json!([]));
    }

    #[test]
    fn decode_sse_response_errors_when_no_data_line_is_present() {
        let err = decode_sse_response("event: ping\n\n")
            .expect_err("a stream with no data line must be an error, not an empty Ok");
        assert!(err
            .to_string()
            .contains("ended without a JSON-RPC response"));
    }

    #[test]
    fn decode_sse_response_errors_on_malformed_json_rather_than_skipping_it() {
        let err = decode_sse_response("data: not-json-at-all\n\n")
            .expect_err("a malformed data line must be a parse error, not a silent skip");
        assert!(err.to_string().contains("malformed SSE data line"));
    }

    #[test]
    fn the_task_ended_notification_names_the_task_in_meta_and_has_no_id() {
        let b = task_ended_body("scan-9", "cancelled");
        assert_eq!(b["method"], "notifications/cancelled");
        assert!(b.get("id").is_none());
        assert_eq!(b["params"]["reason"], "task cancelled");
        assert_eq!(
            b["params"]["_meta"]["kubeclaw/task"],
            serde_json::json!({"external_id": "scan-9", "status": "cancelled"})
        );
    }
}
