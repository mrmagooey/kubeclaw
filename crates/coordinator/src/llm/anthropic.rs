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

/// Ceiling on a single `POST /v1/messages` round trip, streaming included.
///
/// `reqwest` applies NO request timeout by default, and nothing above this
/// call imposes one either, so without this a provider that accepts the
/// connection and then stalls hangs `run_turn` forever. That is not merely
/// one slow turn: `fire_due_schedules` awaits each `fire_one` serially, so
/// a single wedged originated turn stops EVERY schedule in the deployment
/// from firing again for the life of the process, silently -- the poll loop
/// logs nothing because it never comes back round. Observed directly during
/// M2a Task 10, as four minutes of total scheduler silence on a starved
/// cluster.
///
/// Generous on purpose: a long reply from a real model legitimately streams
/// for minutes, so this is a deadlock breaker, not a latency budget. It must
/// stay comfortably above the tool-Job ceiling in `jobs/k8s.rs` for the same
/// reason -- expiring first would turn a slow-but-healthy tool result into a
/// failed turn.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub struct AnthropicProvider {
    broker_base_url: String,
    http: reqwest::Client,
    keyring: OnceLock<KeyRing>,
}

impl AnthropicProvider {
    pub fn new(broker_base_url: String) -> Self {
        AnthropicProvider {
            broker_base_url,
            http: reqwest::Client::builder()
                .timeout(REQUEST_TIMEOUT)
                .build()
                .expect("reqwest client with only a timeout set cannot fail to build"),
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
/// no actionable content for the turn loop (`ping`, a text block's own
/// `content_block_start`, an in-progress tool-call fragment) — this is a
/// real outcome, not a placeholder for "unimplemented". `message_start`
/// carries the provider's usage count for this turn's prompt and yields
/// `StreamEvent::Usage` — except it too can decode to `Ok(None)`: when
/// `usage` is absent, when it's present but not shaped like a usage object
/// (missing or invalid `input_tokens`), or when a cache field is present
/// but not a valid non-negative integer (each of the latter two logged via
/// `tracing::warn!` and treated as unmeasured rather than undercounted).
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
        "message_start" => {
            // `input_tokens` plus both cache fields: a cache write or read
            // is still prompt content the provider charged against this
            // turn's context window, so all three count toward the budget
            // this event exists to report.
            //
            // No `usage` at all (JSON null, or the key missing) is a real,
            // common outcome, not a malformed response — return `Ok(None)`.
            //
            // Otherwise `input_tokens` is mandatory: the provider always
            // sends it, so its absence (or an invalid value) means `usage`
            // isn't shaped like real usage at all — including the case
            // where `usage` itself isn't a JSON object (a string, a
            // number, an array, ...): indexing a non-object `Value` by a
            // string key falls back to `Null` for every key, same as a
            // genuinely missing field, so requiring `input_tokens` to
            // decode as a `u64` rejects that shape too, with no separate
            // `is_object()` check needed. Only the two cache fields are
            // optional (absent counts as 0 — most turns carry no cache
            // fields at all).
            //
            // Any of the three fields present but NOT a valid non-negative
            // integer (a float, a negative number, a string, ...) — or
            // `input_tokens` missing — means the usage payload as a whole
            // is unmeasured: `unwrap_or(0)` would silently undercount the
            // prompt and let an oversized turn slip past a later
            // compaction check, so instead we warn and return `Ok(None)`
            // — no Usage event — leaving the caller to fall back to its
            // own (coarser, but honest) chars/4 estimate. This must not be
            // an `Err`: a malformed usage payload is not a reason to fail
            // the whole LLM call.
            let usage = &value["message"]["usage"];
            if usage.is_null() {
                return Ok(None);
            }
            let input_tokens_value = &usage["input_tokens"];
            let Some(mut total) = input_tokens_value.as_u64() else {
                tracing::warn!(
                    field = "input_tokens",
                    value = %input_tokens_value,
                    "message_start.usage.input_tokens is missing, or usage itself isn't \
                     a valid non-negative integer field; treating usage as unmeasured"
                );
                return Ok(None);
            };
            for key in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
                let field = &usage[key];
                if field.is_null() {
                    continue;
                }
                match field.as_u64() {
                    Some(n) => total += n,
                    None => {
                        tracing::warn!(
                            field = key,
                            value = %field,
                            "message_start.usage field is present but not a valid \
                             non-negative integer; treating usage as unmeasured"
                        );
                        return Ok(None);
                    }
                }
            }
            Ok(Some(StreamEvent::Usage {
                input_tokens: u32::try_from(total).unwrap_or(u32::MAX),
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

/// Caps how large the unterminated tail of the SSE buffer is allowed to
/// grow. Anthropic's docs don't state a hard per-event size limit, but a
/// real event (a text delta, a `content_block_start`/`_stop`, even an
/// unusually large `input_json_delta` fragment for a big tool argument)
/// stays in the tens-to-low-hundreds-of-bytes range — at most a few KB.
/// 1 MiB is generous enough that no legitimate single event should ever
/// approach it, while still bounding this long-running process's memory
/// against a truncated or adversarial response that never sends the
/// blank-line terminator at all: without a cap, `buf` grows without bound
/// for as long as the connection stays open.
const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;

fn check_buffer_within_cap(buf: &str) -> anyhow::Result<()> {
    if buf.len() > MAX_SSE_BUFFER_BYTES {
        anyhow::bail!(
            "SSE buffer exceeded {MAX_SSE_BUFFER_BYTES} bytes without a terminating blank \
             line; aborting to bound memory"
        );
    }
    Ok(())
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
            check_buffer_within_cap(&buf)?;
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

    #[test]
    fn message_start_usage_sums_input_and_both_cache_fields() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"id": "m", "usage": {
                    "input_tokens": 100,
                    "cache_creation_input_tokens": 20,
                    "cache_read_input_tokens": 3,
                    "output_tokens": 1
                }}
            }),
        );
        assert_eq!(
            decode_sse_event(&ev, &mut blocks).unwrap(),
            Some(StreamEvent::Usage { input_tokens: 123 })
        );
    }

    #[test]
    fn message_start_usage_treats_absent_cache_fields_as_zero() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start", "message": {"usage": {"input_tokens": 7}}
            }),
        );
        assert_eq!(
            decode_sse_event(&ev, &mut blocks).unwrap(),
            Some(StreamEvent::Usage { input_tokens: 7 })
        );
    }

    #[test]
    fn message_start_usage_with_a_non_integer_field_is_treated_as_unmeasured() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": 100.5}}
            }),
        );
        assert_eq!(decode_sse_event(&ev, &mut blocks).unwrap(), None);
    }

    #[test]
    fn message_start_usage_with_a_negative_field_is_treated_as_unmeasured() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": -1}}
            }),
        );
        assert_eq!(decode_sse_event(&ev, &mut blocks).unwrap(), None);
    }

    #[test]
    fn message_start_usage_positive_control_same_fixture_with_a_valid_integer() {
        // Same fixture shape as the two malformed-field tests above, with a
        // valid value — a positive control proving those two fail because
        // of the bad field value, not because the fixture itself is wrong.
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"input_tokens": 100}}
            }),
        );
        assert_eq!(
            decode_sse_event(&ev, &mut blocks).unwrap(),
            Some(StreamEvent::Usage { input_tokens: 100 })
        );
    }

    #[test]
    fn message_start_usage_that_is_not_a_json_object_is_treated_as_unmeasured() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": "oops"}
            }),
        );
        assert_eq!(decode_sse_event(&ev, &mut blocks).unwrap(), None);
    }

    #[test]
    fn message_start_usage_as_an_empty_object_is_treated_as_unmeasured() {
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {}}
            }),
        );
        assert_eq!(decode_sse_event(&ev, &mut blocks).unwrap(), None);
    }

    #[test]
    fn message_start_usage_missing_input_tokens_is_treated_as_unmeasured() {
        // The provider always sends input_tokens; only the two cache
        // fields are optional. A usage object with cache fields but no
        // input_tokens is exactly as unmeasured as no usage at all — the
        // positive control for this shape is
        // `message_start_usage_treats_absent_cache_fields_as_zero`
        // (input_tokens present, both cache fields absent).
        let mut blocks = HashMap::new();
        let ev = sse(
            "message_start",
            serde_json::json!({
                "type": "message_start",
                "message": {"usage": {"cache_read_input_tokens": 5}}
            }),
        );
        assert_eq!(decode_sse_event(&ev, &mut blocks).unwrap(), None);
    }

    #[test]
    fn a_malformed_data_line_is_a_parse_error_not_a_silent_skip() {
        let mut blocks = HashMap::new();
        let block = "event: content_block_delta\ndata: not-json-at-all\n\n".to_string();
        let err = decode_sse_event(&block, &mut blocks)
            .expect_err("a non-JSON data line must be a parse error, not Ok(None)");
        assert!(err.to_string().contains("malformed SSE data line"));
    }

    #[test]
    fn a_tool_call_with_unparseable_arguments_is_a_parse_error_not_a_silent_skip() {
        let mut blocks = HashMap::new();
        let start = sse(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "tool_use", "id": "toolu_3", "name": "broken_tool" }
            }),
        );
        decode_sse_event(&start, &mut blocks).unwrap();

        let delta = sse(
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "input_json_delta", "partial_json": "{not valid json" }
            }),
        );
        decode_sse_event(&delta, &mut blocks).unwrap();

        let stop = sse(
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        );
        let err = decode_sse_event(&stop, &mut blocks).expect_err(
            "an accumulated tool_use argument buffer that isn't valid JSON must be a parse \
             error, not silently skipped",
        );
        assert!(err.to_string().contains("produced non-JSON arguments"));
    }
}

#[cfg(test)]
mod stream_tests {
    use super::*;
    use crate::llm::StreamEvent;
    use futures::StreamExt;

    #[tokio::test]
    async fn an_unterminated_sse_stream_errors_instead_of_growing_without_bound() {
        // One SSE event that never gets its terminating blank line —
        // simulating a truncated or adversarial upstream response — sized
        // comfortably past MAX_SSE_BUFFER_BYTES without ever completing.
        let oversized = "event: content_block_delta\ndata: ".to_string()
            + &"x".repeat(MAX_SSE_BUFFER_BYTES + 1);
        let chunks = vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(oversized))];
        let mut stream = Box::pin(sse_to_events(futures::stream::iter(chunks)));

        let first = stream
            .next()
            .await
            .expect("the stream must yield the cap error, not hang forever");
        let err = first
            .expect_err("an unbounded, unterminated SSE buffer must error, not succeed silently");
        assert!(
            err.to_string().contains("exceeded") && err.to_string().contains("bytes"),
            "expected a buffer-cap error, got: {err}"
        );
        // The stream must end after reporting the error, not keep buffering.
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn a_parse_failure_surfaces_as_a_stream_item_not_a_silent_skip() {
        let payload = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":",
            "{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: content_block_delta\n",
            "data: not-json-at-all\n\n",
        );
        let chunks = vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(payload))];
        let mut stream = Box::pin(sse_to_events(futures::stream::iter(chunks)));

        let first = stream
            .next()
            .await
            .expect("expected the valid text delta first")
            .expect("the first event is well-formed");
        assert_eq!(first, StreamEvent::TextDelta("hi".to_string()));

        let second = stream.next().await.expect(
            "expected the malformed event to surface as a stream item, not be silently dropped",
        );
        assert!(
            second.is_err(),
            "a malformed SSE event must surface as an Err stream item"
        );

        assert!(
            stream.next().await.is_none(),
            "the stream must end after surfacing the parse error, not keep going"
        );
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
