//! Anthropic Messages, spoken through the credential broker.
//!
//! `AnthropicProvider`'s base URL points at the broker
//! (e.g. `http://broker.<ns>.svc:8443`), never at `api.anthropic.com` — the
//! broker owns the plaintext key and originates the real TLS connection
//! (architecture spec §5.1); this struct only ever talks to the cluster-
//! internal broker Service. There is no field here capable of holding an
//! API key, and `no_api_key_ever_leaves_this_process` below proves it by
//! setting a canary in the environment and asserting it never appears on
//! the wire.
//!
//! Every call still needs *a* credential to reach the broker at all — the
//! broker requires a valid capability token on every credentialled route
//! (`crates/broker/src/proxy.rs`), and being the most-trusted tier doesn't
//! exempt the coordinator from that (architecture spec §3.1: "the
//! coordinator is subject to its own egress policy"). So `AnthropicProvider`
//! mints its own token, the same way it mints one for a tool Job (Task 4),
//! using the same `KeyRing` the broker verifies against — the two processes
//! share signing key material via `KeyRing::to_json`/`from_json`, never a
//! live RPC to "ask the broker for a token".

use super::{CompletionRequest, CompletionStream, LlmProvider, Message, Role, StreamEvent};
use async_trait::async_trait;
use kubeclaw_broker::{CredentialId, KeyRing};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Duration;

/// The catalog id this provider spends — must match a `CatalogEntry.id` the
/// operator has configured to front `api.anthropic.com` (architecture spec
/// §5.1). Not configurable in M2a: one provider, one catalog entry.
const ANTHROPIC_CREDENTIAL: &str = "anthropic";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// The coordinator's own workload token is short-lived and re-minted on
/// every call rather than cached: caching would mean tracking expiry and
/// refreshing near the boundary, for a mint operation that's a local
/// signature (microseconds), not a network round trip. There's nothing to
/// amortize.
const TOKEN_TTL: Duration = Duration::from_secs(300);

pub struct AnthropicProvider {
    broker_base_url: String,
    http: reqwest::Client,
    keyring: OnceLock<KeyRing>,
}

impl AnthropicProvider {
    pub fn new(broker_base_url: String) -> Self {
        AnthropicProvider {
            broker_base_url,
            http: reqwest::Client::new(),
            keyring: OnceLock::new(),
        }
    }

    /// Supplies the `KeyRing` used to mint this process's own capability
    /// tokens. Must be called once, before the first `complete()` — startup
    /// wiring loads the same keyring file the broker loads (§5.1's shared
    /// signing material) and passes it here and to `K8sJobRunner` (Task 4)
    /// alike. Returns `self` so it composes at the construction site:
    /// `AnthropicProvider::new(url).with_keyring(ring)`.
    pub fn with_keyring(self, keyring: KeyRing) -> Self {
        let _ = self.keyring.set(keyring);
        self
    }

    fn mint_token(&self) -> anyhow::Result<String> {
        let keyring = self.keyring.get().ok_or_else(|| {
            anyhow::anyhow!(
                "AnthropicProvider::complete called before with_keyring() was configured"
            )
        })?;
        keyring.mint(
            "coordinator",
            "coordinator",
            &[CredentialId(ANTHROPIC_CREDENTIAL.to_string())],
            TOKEN_TTL,
        )
    }
}

fn wire_role(role: &Role) -> &'static str {
    match role {
        Role::User => "user",
        // Anthropic's Messages API has no third role: a tool result is
        // itself sent as a `user`-role message containing a `tool_result`
        // content block. `Role::Tool` exists in our own vocabulary (it's
        // useful for the turn loop and audit log to say "this message *is*
        // a tool result", not just "this is a user message that happens to
        // contain one") but collapses to "user" on the wire.
        Role::Assistant => "assistant",
        Role::Tool => "user",
    }
}

fn build_request_body(req: &CompletionRequest) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = req
        .messages
        .iter()
        .map(|m: &Message| serde_json::json!({ "role": wire_role(&m.role), "content": m.content }))
        .collect();
    let tools: Vec<serde_json::Value> = req
        .tools
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect();
    let mut body = serde_json::json!({
        "model": req.model,
        "messages": messages,
        "tools": tools,
        "max_tokens": req.max_tokens,
        "stream": true,
    });
    if let Some(system) = &req.system {
        body["system"] = serde_json::Value::String(system.clone());
    }
    body
}

/// State accumulated for one `tool_use` content block between its
/// `content_block_start` and `content_block_stop` events.
struct ToolBlockState {
    id: String,
    name: String,
    json_buf: String,
}

/// Decodes one SSE event block (`event: <type>\ndata: <json>\n\n`) into at
/// most one `StreamEvent`. `Ok(None)` covers every event kind that carries
/// no actionable content for the turn loop (`message_start`, `ping`, a text
/// block's own `content_block_start`, an in-progress tool-call fragment) —
/// this is a real outcome, not a placeholder for "unimplemented".
///
/// A pure function deliberately: it takes the already-read text of one
/// event and the running `tool_blocks` accumulator, and returns without
/// touching the network. That's what makes the SSE parsing logic testable
/// without a live HTTP stream (Step 7's tests) — `sse_to_events` below is
/// the only thing that has to deal with the actual byte stream, and its job
/// is reduced to "split on blank lines, hand each block to this function".
fn decode_sse_event(
    block: &str,
    tool_blocks: &mut HashMap<u64, ToolBlockState>,
) -> anyhow::Result<Option<StreamEvent>> {
    let data_line = block.lines().find_map(|line| {
        line.strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
    });
    let Some(data_line) = data_line else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(data_line.trim())
        .map_err(|e| anyhow::anyhow!("malformed SSE data line {data_line:?}: {e}"))?;
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match kind {
        "content_block_start" => {
            let index = value["index"].as_u64().unwrap_or(0);
            let block_type = value["content_block"]["type"].as_str().unwrap_or("");
            if block_type == "tool_use" {
                let id = value["content_block"]["id"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("tool_use content_block missing id"))?
                    .to_string();
                let name = value["content_block"]["name"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("tool_use content_block missing name"))?
                    .to_string();
                tool_blocks.insert(
                    index,
                    ToolBlockState {
                        id,
                        name,
                        json_buf: String::new(),
                    },
                );
            }
            Ok(None)
        }
        "content_block_delta" => {
            let index = value["index"].as_u64().unwrap_or(0);
            let delta_type = value["delta"]["type"].as_str().unwrap_or("");
            match delta_type {
                "text_delta" => {
                    let text = value["delta"]["text"].as_str().unwrap_or("").to_string();
                    Ok(Some(StreamEvent::TextDelta(text)))
                }
                "input_json_delta" => {
                    if let Some(state) = tool_blocks.get_mut(&index) {
                        let fragment = value["delta"]["partial_json"].as_str().unwrap_or("");
                        state.json_buf.push_str(fragment);
                    }
                    Ok(None)
                }
                _ => Ok(None),
            }
        }
        "content_block_stop" => {
            let index = value["index"].as_u64().unwrap_or(0);
            let Some(state) = tool_blocks.remove(&index) else {
                return Ok(None);
            };
            let arguments: serde_json::Value = if state.json_buf.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&state.json_buf).map_err(|e| {
                    anyhow::anyhow!(
                        "tool_use block {} for tool '{}' produced non-JSON arguments {:?}: {e}",
                        state.id,
                        state.name,
                        state.json_buf
                    )
                })?
            };
            Ok(Some(StreamEvent::ToolCall {
                id: state.id,
                name: state.name,
                arguments,
            }))
        }
        "message_delta" => {
            let stop_reason = value["delta"]["stop_reason"].as_str();
            Ok(stop_reason.map(|r| StreamEvent::End {
                stop_reason: r.to_string(),
            }))
        }
        _ => Ok(None),
    }
}

/// Turns the raw byte stream of an SSE HTTP response into a `StreamEvent`
/// stream: buffer bytes, split on the blank line that terminates each SSE
/// event, hand each block to `decode_sse_event`.
fn sse_to_events(
    mut bytes: impl futures::Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin + Send + 'static,
) -> impl futures::Stream<Item = anyhow::Result<StreamEvent>> + Send {
    async_stream::try_stream! {
        use futures::StreamExt;
        let mut buf = String::new();
        let mut tool_blocks: HashMap<u64, ToolBlockState> = HashMap::new();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| anyhow::anyhow!("reading broker response stream: {e}"))?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(pos) = buf.find("\n\n") {
                let event_block: String = buf.drain(..pos + 2).collect();
                if let Some(event) = decode_sse_event(&event_block, &mut tool_blocks)? {
                    yield event;
                }
            }
        }
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let token = self.mint_token()?;
        let url = format!("{}/anthropic/v1/messages", self.broker_base_url);
        let body = build_request_body(&req);
        let resp = self
            .http
            .post(&url)
            .header(kubeclaw_proto::TOKEN_HEADER, token)
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .json(&body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("calling broker at {url}: {e}"))?
            .error_for_status()
            .map_err(|e| anyhow::anyhow!("broker rejected LLM request: {e}"))?;
        Ok(Box::pin(sse_to_events(resp.bytes_stream())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::StreamEvent;
    use std::collections::HashMap;

    fn sse(event: &str, data: serde_json::Value) -> String {
        format!("event: {event}\ndata: {}\n\n", data)
    }

    #[test]
    fn a_text_delta_event_becomes_a_text_delta_stream_event() {
        let mut blocks = HashMap::new();
        let block = sse(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "text_delta", "text": "hi there" }
            }),
        );
        let event = decode_sse_event(&block, &mut blocks)
            .expect("valid event")
            .expect("a text delta must produce a StreamEvent");
        assert_eq!(event, StreamEvent::TextDelta("hi there".to_string()));
    }

    #[test]
    fn a_tool_call_split_across_fragments_is_assembled_into_one_event() {
        let mut blocks = HashMap::new();

        let start = sse(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "tool_use", "id": "toolu_1", "name": "web_search" }
            }),
        );
        assert!(decode_sse_event(&start, &mut blocks).unwrap().is_none());

        let delta1 = sse(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "{\"query\":" }
            }),
        );
        assert!(decode_sse_event(&delta1, &mut blocks).unwrap().is_none());

        let delta2 = sse(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "\"weather today\"}" }
            }),
        );
        assert!(decode_sse_event(&delta2, &mut blocks).unwrap().is_none());

        let stop = sse(
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        );
        let event = decode_sse_event(&stop, &mut blocks)
            .expect("valid event")
            .expect("content_block_stop on a tool_use block must emit ToolCall");
        assert_eq!(
            event,
            StreamEvent::ToolCall {
                id: "toolu_1".to_string(),
                name: "web_search".to_string(),
                arguments: serde_json::json!({ "query": "weather today" }),
            }
        );
    }

    #[test]
    fn a_tool_call_with_no_arguments_still_parses_as_an_empty_object() {
        // Some tools take no arguments at all, so the accumulated JSON
        // fragment string can be empty ("no input_json_delta ever arrived")
        // rather than "{}" — this must not be treated as a parse failure.
        let mut blocks = HashMap::new();
        let start = sse(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "tool_use", "id": "toolu_2", "name": "list_status" }
            }),
        );
        decode_sse_event(&start, &mut blocks).unwrap();
        let stop = sse(
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        );
        let event = decode_sse_event(&stop, &mut blocks).unwrap().unwrap();
        assert_eq!(
            event,
            StreamEvent::ToolCall {
                id: "toolu_2".to_string(),
                name: "list_status".to_string(),
                arguments: serde_json::json!({}),
            }
        );
    }

    #[test]
    fn message_delta_stop_reason_becomes_an_end_event() {
        let mut blocks = HashMap::new();
        let block = sse(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": { "stop_reason": "tool_use" },
                "usage": { "output_tokens": 42 }
            }),
        );
        let event = decode_sse_event(&block, &mut blocks).unwrap().unwrap();
        assert_eq!(
            event,
            StreamEvent::End {
                stop_reason: "tool_use".to_string()
            }
        );
    }

    #[test]
    fn events_with_no_actionable_content_decode_to_none_not_an_error() {
        let mut blocks = HashMap::new();
        let ping = "event: ping\ndata: {\"type\": \"ping\"}\n\n".to_string();
        assert!(decode_sse_event(&ping, &mut blocks).unwrap().is_none());

        let message_start = sse(
            "message_start",
            serde_json::json!({ "type": "message_start" }),
        );
        assert!(decode_sse_event(&message_start, &mut blocks)
            .unwrap()
            .is_none());
    }
}

#[cfg(test)]
mod broker_tests {
    use super::*;
    use crate::llm::{CompletionRequest, Message, Role};
    use kubeclaw_broker::KeyRing;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "claude-test".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: serde_json::json!("hi"),
            }],
            tools: vec![],
            max_tokens: 100,
        }
    }

    #[tokio::test]
    async fn no_api_key_ever_leaves_this_process() {
        // Planted where a naive implementation would read a real key from.
        // AnthropicProvider must never read this env var at all — it has no
        // code path that does, which this test exists to keep true.
        std::env::set_var(
            "ANTHROPIC_API_KEY",
            "sk-canary-should-never-appear-anywhere",
        );

        let server = MockServer::start().await;
        let body = concat!(
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n"
        );
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&server)
            .await;

        let keyring = KeyRing::generate("k1");
        let provider = AnthropicProvider::new(server.uri()).with_keyring(keyring);

        use futures::StreamExt;
        let mut stream = provider
            .complete(request())
            .await
            .expect("complete should succeed");
        while stream.next().await.is_some() {}

        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        let body_text = String::from_utf8_lossy(&sent.body);
        assert!(
            !body_text.contains("sk-canary-should-never-appear-anywhere"),
            "the canary API key leaked into the request body"
        );
        for (name, value) in sent.headers.iter() {
            let value_str = value.to_str().unwrap_or("");
            assert!(
                !value_str.contains("sk-canary-should-never-appear-anywhere"),
                "the canary API key leaked into header {name}"
            );
        }
        assert!(
            !sent
                .url
                .as_str()
                .contains("sk-canary-should-never-appear-anywhere"),
            "the canary API key leaked into the URL"
        );

        // Positive control: the capability token DOES reach the broker, on
        // the documented header — proving this test can actually detect a
        // secret arriving, not just that it found nothing because nothing
        // was sent at all.
        assert!(
            sent.headers.get(kubeclaw_proto::TOKEN_HEADER).is_some(),
            "expected a capability token on {}",
            kubeclaw_proto::TOKEN_HEADER
        );

        std::env::remove_var("ANTHROPIC_API_KEY");
    }

    #[tokio::test]
    async fn complete_fails_closed_when_no_keyring_was_configured() {
        let provider = AnthropicProvider::new("http://unused.invalid".to_string());
        // See the comment on the analogous match in fake.rs: `CompletionStream`
        // doesn't implement `Debug`, so `expect_err` won't compile here.
        let err = match provider.complete(request()).await {
            Ok(_) => panic!("complete() must fail without with_keyring(), not silently proceed"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("with_keyring"));
    }
}
