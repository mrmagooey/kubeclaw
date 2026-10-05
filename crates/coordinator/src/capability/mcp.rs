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

use super::{CallResult, CapabilityClient, McpTool};
use async_trait::async_trait;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// MCP protocol version this client speaks in `initialize`. Not
/// negotiated — the brief pins one version, and negotiating a range is
/// exactly the kind of scope this task's minimal subset skips.
pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

const MCP_SESSION_HEADER: &str = "Mcp-Session-Id";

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
        HttpMcpClient {
            http: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("reqwest client with only a timeout set cannot fail to build"),
            next_id: AtomicU64::new(1),
        }
    }

    /// Sends one JSON-RPC request and returns its `result` value plus any
    /// `Mcp-Session-Id` the server handed back on THIS response — the
    /// caller decides whether to carry it forward. An `error` member is
    /// surfaced as an `Err` carrying the server's own message; an absent
    /// `result` with no `error` either is malformed and also an `Err` —
    /// never a silent empty value standing in for either case.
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

        let resp = req
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("calling capability at {endpoint}: {e}"))?;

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
        let mut body_bytes: Vec<u8> = Vec::new();
        {
            use futures::StreamExt;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| {
                    anyhow::anyhow!("reading capability response body from {endpoint}: {e}")
                })?;
                if body_bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    anyhow::bail!(
                        "capability response from {endpoint} exceeded \
                         {MAX_RESPONSE_BYTES} bytes; aborting to bound memory"
                    );
                }
                body_bytes.extend_from_slice(&chunk);
            }
        }
        let body_text = String::from_utf8(body_bytes).map_err(|e| {
            anyhow::anyhow!("capability response from {endpoint} was not valid UTF-8: {e}")
        })?;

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
        let trimmed = body_text.trim_start();
        let looks_like_sse = content_type.contains("text/event-stream")
            || trimmed.starts_with("data:")
            || trimmed.starts_with("event:");
        let envelope: serde_json::Value = if looks_like_sse {
            decode_sse_response(&body_text)?
        } else {
            serde_json::from_str(&body_text).map_err(|e| {
                anyhow::anyhow!("capability response at {endpoint} is not valid JSON: {e}")
            })?
        };

        if let Some(error) = envelope.get("error") {
            let message = error
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("capability returned a JSON-RPC error with no message");
            anyhow::bail!("capability {endpoint} returned a JSON-RPC error: {message}");
        }

        let result = envelope.get("result").cloned().ok_or_else(|| {
            anyhow::anyhow!("capability {endpoint} response has neither 'result' nor 'error'")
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
                anyhow::anyhow!("tools/list result at {endpoint} is missing a 'tools' array")
            })?;

        tools
            .iter()
            .map(|t| {
                let name = t
                    .get("name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        anyhow::anyhow!("a tool in {endpoint}'s tools/list is missing 'name'")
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

    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallResult> {
        let session_id = self.initialize(endpoint, token).await?;
        let params = serde_json::json!({ "name": tool, "arguments": arguments });
        let (result, _session_id) = self
            .send(
                endpoint,
                token,
                "tools/call",
                params,
                session_id.as_deref(),
                delegation,
            )
            .await?;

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
        Ok(CallResult { content, is_error })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
