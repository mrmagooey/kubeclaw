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
pub(crate) const ANTHROPIC_CREDENTIAL: &str = "anthropic";
pub(crate) const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// The coordinator's own workload token is short-lived and re-minted on
/// every call rather than cached: caching would mean tracking expiry and
/// refreshing near the boundary, for a mint operation that's a local
/// signature (microseconds), not a network round trip. There's nothing to
/// amortize.
pub(crate) const TOKEN_TTL: Duration = Duration::from_secs(300);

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
/// stay comfortably above the tool-Job ceiling in `jobs/k8s/` for the same
/// reason -- expiring first would turn a slow-but-healthy tool result into a
/// failed turn.
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

/// How a failed LLM request failed, as the request metrics classify it (`LlmOutcome::from_error`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestFailure {
    /// The broker answered with this non-success HTTP status.
    Status(u16),
    /// The HTTP client's own timeout fired.
    Timeout,
    /// Any other failure to reach the broker or read its stream.
    Transport,
}

/// A failed LLM request: `Display` is the complete message and nothing is chained below it (so `{}`, `{:#}` and `{:?}` print the
/// text once), while the typed [`RequestFailure`] lets the request metrics classify it without parsing text.
#[derive(Debug)]
pub struct LlmRequestError {
    text: String,
    pub failure: RequestFailure,
}

impl LlmRequestError {
    fn new(text: String, failure: RequestFailure) -> anyhow::Error {
        anyhow::Error::new(LlmRequestError { text, failure })
    }

    /// A failed send or read: `text` is the full message; the failure is `Timeout` when `e` is a client timeout.
    pub(crate) fn from_reqwest(e: &reqwest::Error, text: String) -> anyhow::Error {
        let failure = if e.is_timeout() { RequestFailure::Timeout } else { RequestFailure::Transport };
        Self::new(text, failure)
    }
}

#[cfg(test)]
impl LlmRequestError {
    /// A value for tests in other modules (the constructors need a live `reqwest` error or response).
    pub(crate) fn for_test(text: &str, failure: RequestFailure) -> Self {
        LlmRequestError { text: text.to_string(), failure }
    }
}

impl std::fmt::Display for LlmRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for LlmRequestError {}

/// Bounded retry for the request/response-status phase only (architecture
/// spec §7.2's failure-mode table: "LLM 429 / overload -> bounded retry
/// with backoff, then a turn error to the channel"). This never touches an
/// already-returned stream -- retrying mid-stream would re-send the whole
/// request and duplicate whatever text/tool-calls the turn loop already
/// saw, which is worse than just failing the turn.
///
/// 3 retries (4 attempts total): small on purpose. `RETRY_BASE_DELAY`
/// doubles each attempt (250ms, 500ms, 1s), so exhausting every retry
/// against a provider that never recovers costs under 2s of real backoff
/// before this bails out to `run_turn`'s existing "turn error to the
/// channel" path -- there's no separate sleep-injection seam because the
/// constants are already small enough for a unit test to eat directly.
const MAX_RETRIES: u32 = 3;
const RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
/// Caps both the exponential backoff above AND a provider-supplied
/// `retry-after` header -- a broker or upstream asking for an hour-long
/// wait is not a request this coordinator process can honour without
/// wedging every other schedule behind it the same way `REQUEST_TIMEOUT`'s
/// doc comment describes.
const MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

/// True for the statuses architecture spec §7.2 names as transient
/// ("LLM 429 / overload"): rate-limited, Anthropic's own 529 overloaded
/// signal, and a 503 from the broker or upstream being briefly
/// unavailable. Every other 4xx (400 bad request, 401/403 auth) is a
/// request that will never succeed by itself retried, so those propagate
/// immediately.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 503 | 529)
}

/// Reads `retry-after` as a whole number of seconds (the only form
/// Anthropic's own API sends); a missing or non-numeric header (including
/// the rarely-used HTTP-date form) falls back to `None`, letting the
/// caller use its own exponential backoff instead.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// The delay before the (attempt+1)-th request, given the previous
/// response's `retry-after` if it sent one. `attempt` is 0 for the delay
/// before the first retry (i.e. after the initial attempt failed).
fn retry_delay(attempt: u32, retry_after: Option<Duration>) -> Duration {
    let backoff = retry_after.unwrap_or_else(|| RETRY_BASE_DELAY * 2u32.pow(attempt));
    backoff.min(MAX_RETRY_DELAY)
}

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
                // The broker is the only upstream; a redirect is never followed
                // (the gateway passes responses through as-is).
                .redirect(reqwest::redirect::Policy::none())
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

const STRAY_IMAGE_TEXT: &str = "[image omitted]";
const OMITTED_DOCUMENT_TEXT: &str = "[document omitted]";

/// Maps the provider-neutral parts to Anthropic's wire blocks. `kubeclaw_image` becomes an image block inside every
/// `tool_result` whose `content` is an array; `kubeclaw_document` becomes a `document` block at the top level of a USER
/// message and inside any `tool_result` whose `content` is an array (spec A3, verified against the tool-use docs:
/// `tool_result.content` accepts text, image and document blocks). A `kubeclaw_image` anywhere else becomes
/// `STRAY_IMAGE_TEXT`, a `kubeclaw_document` anywhere else (an assistant or tool-role top-level message) becomes `OMITTED_DOCUMENT_TEXT`: never sent in a shape the API
/// would reject. A string `content` (every history row) and every non-array message are returned unchanged.
fn map_neutral_blocks(role: &Role, content: &serde_json::Value) -> serde_json::Value {
    let Some(blocks) = content.as_array() else {
        return content.clone();
    };
    let mapped: Vec<serde_json::Value> = blocks
        .iter()
        .map(
            |b| match b.get("type").and_then(serde_json::Value::as_str) {
                Some("tool_result") => match b.get("content") {
                    Some(serde_json::Value::Array(parts)) => {
                        let mut nb = b.clone();
                        nb["content"] = serde_json::Value::Array(
                            parts.iter().map(neutral_part_to_wire).collect(),
                        );
                        nb
                    }
                    _ => b.clone(),
                },
                Some("kubeclaw_image") => {
                    serde_json::json!({"type": "text", "text": STRAY_IMAGE_TEXT})
                }
                Some("kubeclaw_document") if *role == Role::User => document_part_to_wire(b),
                Some("kubeclaw_document") => omitted_document(),
                _ => b.clone(),
            },
        )
        .collect();
    serde_json::Value::Array(mapped)
}

fn neutral_part_to_wire(p: &serde_json::Value) -> serde_json::Value {
    match p.get("type").and_then(serde_json::Value::as_str) {
        Some("kubeclaw_image") => serde_json::json!({"type": "image",
            "source": {"type": "base64", "media_type": p["mime"], "data": p["data"]}}),
        Some("kubeclaw_document") => document_part_to_wire(p),
        _ => p.clone(),
    }
}

fn omitted_document() -> serde_json::Value {
    serde_json::json!({"type": "text", "text": OMITTED_DOCUMENT_TEXT})
}

/// A `kubeclaw_document` at the top level of a user message -> Anthropic `document` block. A PDF is passed through as base64;
/// the four text types are decoded (lossy UTF-8: a non-UTF-8 file reaches the model with replacement characters, documented)
/// into a `text` source. `name` becomes `title`. A missing field, a non-base64 text payload or an unsupported MIME is
/// `OMITTED_DOCUMENT_TEXT`, so a malformed block is never sent. An empty `data` string (any MIME) or an empty-after-trim
/// decoded text document are also omitted.
fn document_part_to_wire(p: &serde_json::Value) -> serde_json::Value {
    use base64::Engine as _;
    let (Some(mime), Some(data)) = (p["mime"].as_str(), p["data"].as_str()) else {
        return omitted_document();
    };
    if data.is_empty() {
        return omitted_document();
    }
    let source = if mime == "application/pdf" {
        serde_json::json!({"type": "base64", "media_type": "application/pdf", "data": data})
    } else if super::READABLE_DOCUMENT_MIME.contains(&mime) {
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
            return omitted_document();
        };
        let decoded = String::from_utf8_lossy(&bytes);
        if decoded.trim().is_empty() {
            return omitted_document();
        }
        serde_json::json!({"type": "text", "media_type": "text/plain",
            "data": decoded})
    } else {
        return omitted_document();
    };
    let mut block = serde_json::json!({"type": "document", "source": source});
    if let Some(name) = p["name"].as_str() {
        block["title"] = serde_json::json!(name);
    }
    block
}

fn build_request_body(req: &CompletionRequest) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = req
        .messages
        .iter()
        .map(|m: &Message| {
            serde_json::json!({ "role": wire_role(&m.role), "content": map_neutral_blocks(&m.role, &m.content) })
        })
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
    if let Some(budget) = req.thinking_budget {
        body["thinking"] = serde_json::json!({"type": "enabled", "budget_tokens": budget});
    }
    body
}

/// A data line for an error message: at most 200 characters, and withheld entirely when it could carry model thinking or a signature.
fn loggable_data_line(line: &str) -> String {
    if line.contains("thinking") || line.contains("signature") {
        return "(redacted)".to_string();
    }
    format!("{:?}", line.chars().take(200).collect::<String>())
}

/// A tool block whose accumulated `input_json_delta` fragments are not JSON at `content_block_stop`. A distinct type so
/// `decode_sse_events` can hold it PENDING (the block may have been cut by `max_tokens`, docs/specs/2026-10-29-v2-small-interface-items.md
/// 5.3) without losing the text: `Display` is exactly the message this error has always had.
#[derive(Debug)]
struct ToolArgsNotJson(String);

impl std::fmt::Display for ToolArgsNotJson {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolArgsNotJson {}

/// State accumulated for one `tool_use` content block between its
/// `content_block_start` and `content_block_stop` events.
struct ToolBlockState {
    id: String,
    name: String,
    json_buf: String,
}

/// State accumulated for one `thinking` content block (text from `thinking_delta`, signature from `signature_delta`).
struct ThinkingBlockState {
    text: String,
    signature: String,
}

/// What an open content block at an index is accumulating: a tool call's arguments, a thinking block, or a redacted thinking block
/// (whose `data` arrives whole in `content_block_start`).
enum BlockState {
    Tool(ToolBlockState),
    Thinking(ThinkingBlockState),
    Redacted(String),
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
/// event and the running `open_blocks` accumulator, and returns without
/// touching the network. That's what makes the SSE parsing logic testable
/// without a live HTTP stream (Step 7's tests) — `sse_to_events` below is
/// the only thing that has to deal with the actual byte stream, and its job
/// is reduced to "split on blank lines, hand each block to this function".
fn decode_sse_event(
    block: &str,
    open_blocks: &mut HashMap<u64, BlockState>,
) -> anyhow::Result<Option<StreamEvent>> {
    let data_line = block.lines().find_map(|line| {
        line.strip_prefix("data: ")
            .or_else(|| line.strip_prefix("data:"))
    });
    let Some(data_line) = data_line else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(data_line.trim())
        .map_err(|e| anyhow::anyhow!("malformed SSE data line {}: {e}", loggable_data_line(data_line)))?;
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
                open_blocks.insert(
                    index,
                    BlockState::Tool(ToolBlockState {
                        id,
                        name,
                        json_buf: String::new(),
                    }),
                );
            } else if block_type == "thinking" {
                open_blocks.insert(
                    index,
                    BlockState::Thinking(ThinkingBlockState {
                        text: String::new(),
                        signature: String::new(),
                    }),
                );
            } else if block_type == "redacted_thinking" {
                let data = value["content_block"]["data"].as_str().unwrap_or("");
                open_blocks.insert(index, BlockState::Redacted(data.to_string()));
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
                    if let Some(BlockState::Tool(state)) = open_blocks.get_mut(&index) {
                        let fragment = value["delta"]["partial_json"].as_str().unwrap_or("");
                        state.json_buf.push_str(fragment);
                    }
                    Ok(None)
                }
                "thinking_delta" => {
                    let text = value["delta"]["thinking"].as_str().unwrap_or("");
                    match open_blocks.get_mut(&index) {
                        Some(BlockState::Thinking(st)) if !text.is_empty() => {
                            st.text.push_str(text);
                            Ok(Some(StreamEvent::ThinkingDelta(text.to_string())))
                        }
                        _ => Ok(None),
                    }
                }
                "signature_delta" => {
                    if let Some(BlockState::Thinking(st)) = open_blocks.get_mut(&index) {
                        st.signature
                            .push_str(value["delta"]["signature"].as_str().unwrap_or(""));
                    }
                    Ok(None)
                }
                _ => Ok(None),
            }
        }
        "content_block_stop" => {
            let index = value["index"].as_u64().unwrap_or(0);
            let state = match open_blocks.remove(&index) {
                None => return Ok(None),
                Some(BlockState::Tool(state)) => state,
                // only a complete block is ever emitted: an unsigned / empty one is dropped silently
                // A NUL anywhere in a block cannot survive the transcript's NUL scrub unchanged, so such a block is dropped too. Thinking
                // comes once at the start of each call (no interleaved-thinking header is sent), so the dropped block leaves the row without
                // a leading thinking block and the loop's next call falls back to no thinking (`loop_has_thinking`).
                Some(BlockState::Thinking(st)) => {
                    let nul = st.text.contains('\0') || st.signature.contains('\0');
                    if nul {
                        tracing::warn!(block = "thinking", "dropped a thinking block carrying a NUL character");
                    }
                    return Ok((!st.signature.is_empty() && !nul).then(|| {
                        StreamEvent::ThinkingBlock(serde_json::json!({
                            "type": "thinking", "thinking": st.text, "signature": st.signature
                        }))
                    }));
                }
                Some(BlockState::Redacted(data)) => {
                    if data.contains('\0') {
                        tracing::warn!(block = "redacted_thinking", "dropped a redacted thinking block carrying a NUL character");
                    }
                    return Ok((!data.is_empty() && !data.contains('\0')).then(|| {
                        StreamEvent::ThinkingBlock(
                            serde_json::json!({"type": "redacted_thinking", "data": data}),
                        )
                    }));
                }
            };
            let arguments: serde_json::Value = if state.json_buf.trim().is_empty() {
                serde_json::json!({})
            } else {
                serde_json::from_str(&state.json_buf).map_err(|e| {
                    anyhow::Error::new(ToolArgsNotJson(format!(
                        "tool_use block {} for tool '{}' produced non-JSON arguments {:?}: {e}",
                        state.id, state.name, state.json_buf
                    )))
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
            let Some(uncached) = input_tokens_value.as_u64() else {
                tracing::warn!(
                    field = "input_tokens",
                    value = %input_tokens_value,
                    "message_start.usage.input_tokens is missing, or usage itself isn't \
                     a valid non-negative integer field; treating usage as unmeasured"
                );
                return Ok(None);
            };
            let mut cache = [0u64; 2];
            for (slot, key) in cache
                .iter_mut()
                .zip(["cache_creation_input_tokens", "cache_read_input_tokens"])
            {
                let field = &usage[key];
                if field.is_null() {
                    continue;
                }
                match field.as_u64() {
                    Some(n) => *slot = n,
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
            let sat = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
            Ok(Some(StreamEvent::Usage {
                input_tokens: sat(uncached.saturating_add(cache[0]).saturating_add(cache[1])),
                uncached_input_tokens: sat(uncached),
                cache_creation_tokens: sat(cache[0]),
                cache_read_tokens: sat(cache[1]),
                output_tokens: None,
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
pub(crate) const MAX_SSE_BUFFER_BYTES: usize = 1024 * 1024;

fn check_buffer_within_cap(buf: &str) -> anyhow::Result<()> {
    if buf.len() > MAX_SSE_BUFFER_BYTES {
        anyhow::bail!(
            "SSE buffer exceeded {MAX_SSE_BUFFER_BYTES} bytes without a terminating blank \
             line; aborting to bound memory"
        );
    }
    Ok(())
}

/// The input figures `message_start` reported: the summed total plus its billing split.
#[derive(Clone, Copy)]
struct InputSplit {
    total: u32,
    uncached: u32,
    cache_creation: u32,
    cache_read: u32,
}

/// Per-stream decoder state beside the tool-call accumulator: the input total `message_start` reported, which a later
/// `message_delta` re-reports with its output count. `None` = no usable usage in the current message.
#[derive(Default)]
struct DecodeState {
    open_blocks: HashMap<u64, BlockState>,
    input_total: Option<InputSplit>,
    /// An invalid-JSON tool block seen at `content_block_stop`, not yet resolved: only a `message_delta` whose `stop_reason` is exactly
    /// `max_tokens` discards it (the block was cut); anything else returns it unchanged (spec 5.3).
    pending_tool_error: Option<anyhow::Error>,
}

/// The `type` and, for a `message_delta`, the valid non-negative `usage.output_tokens` of one event block (saturating at
/// `u32::MAX`); both `None` when the block has no readable `data:` line.
fn message_kind_and_output(block: &str) -> (Option<String>, Option<u32>) {
    let Some(line) = block
        .lines()
        .find_map(|l| l.strip_prefix("data: ").or_else(|| l.strip_prefix("data:")))
    else {
        return (None, None);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
        return (None, None);
    };
    let kind = v.get("type").and_then(|t| t.as_str()).map(str::to_string);
    let output = (kind.as_deref() == Some("message_delta"))
        .then(|| v["usage"]["output_tokens"].as_u64())
        .flatten()
        .map(|n| u32::try_from(n).unwrap_or(u32::MAX));
    (kind, output)
}

/// `decode_sse_event` plus the usage that spans two events: before a `message_delta`'s `End`, an output-token `Usage` carrying the
/// input total `message_start` reported. A malformed output count, or a message with no usable input total, adds nothing.
fn decode_sse_events(block: &str, st: &mut DecodeState) -> anyhow::Result<Vec<StreamEvent>> {
    let (kind, output) = message_kind_and_output(block);
    // A pending cut-block error is resolved by the very next event: only a `message_delta` can keep the stream going.
    let pending = match st.pending_tool_error.take() {
        Some(p) if kind.as_deref() != Some("message_delta") => return Err(p),
        p => p,
    };
    let decoded = match decode_sse_event(block, &mut st.open_blocks) {
        Err(e) if e.downcast_ref::<ToolArgsNotJson>().is_some() => {
            st.pending_tool_error = Some(e);
            return Ok(Vec::new());
        }
        other => other?,
    };
    if let Some(p) = pending {
        // the `message_delta` that follows a pending error must say max_tokens, exactly, or the error stands
        match &decoded {
            Some(StreamEvent::End { stop_reason }) if stop_reason == "max_tokens" => {}
            _ => return Err(p),
        }
    }
    let mut out = Vec::new();
    match kind.as_deref() {
        Some("message_start") => {
            st.input_total = match &decoded {
                Some(StreamEvent::Usage {
                    input_tokens,
                    uncached_input_tokens,
                    cache_creation_tokens,
                    cache_read_tokens,
                    ..
                }) => Some(InputSplit {
                    total: *input_tokens,
                    uncached: *uncached_input_tokens,
                    cache_creation: *cache_creation_tokens,
                    cache_read: *cache_read_tokens,
                }),
                _ => None,
            };
        }
        Some("message_delta") => {
            if let (Some(input), Some(n)) = (st.input_total, output) {
                out.push(StreamEvent::Usage {
                    input_tokens: input.total,
                    uncached_input_tokens: input.uncached,
                    cache_creation_tokens: input.cache_creation,
                    cache_read_tokens: input.cache_read,
                    output_tokens: Some(n),
                });
            }
        }
        _ => {}
    }
    out.extend(decoded);
    Ok(out)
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
        let mut state = DecodeState::default();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| LlmRequestError::from_reqwest(&e, format!("reading broker response stream: {e}")))?;
            buf.push_str(&String::from_utf8_lossy(&chunk));
            check_buffer_within_cap(&buf)?;
            while let Some(pos) = buf.find("\n\n") {
                let event_block: String = buf.drain(..pos + 2).collect();
                for event in decode_sse_events(&event_block, &mut state)? {
                    yield event;
                }
            }
        }
        // The stream ended with a cut block unresolved (no `message_delta`): the original error, as today.
        if let Some(pending) = state.pending_tool_error.take() {
            Err(pending)?;
        }
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn supports_images(&self) -> bool {
        true
    }

    fn supports_document(&self, mime: &str) -> bool {
        super::READABLE_DOCUMENT_MIME.contains(&mime)
    }

    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let url = format!("{}/anthropic/v1/messages", self.broker_base_url);
        let body = build_request_body(&req);

        // Retries only happen here, in the request/response-status phase --
        // `sse_to_events(resp.bytes_stream())` below is the first point a
        // stream is ever handed back, and this loop always returns before
        // that happens on a failed attempt.
        let mut attempt = 0u32;
        loop {
            // Minted fresh every attempt (never cached across the loop): the
            // simplest correct answer to "could this token expire before a
            // retry lands" is to not ask the question -- `mint_token` is a
            // local signature, not a network round trip (see its own TTL
            // comment above), so there is nothing to amortize by reusing one.
            let token = self.mint_token()?;
            let attempt_started = std::time::Instant::now();
            let resp = self
                .http
                .post(&url)
                .header(kubeclaw_proto::TOKEN_HEADER, token)
                .header("anthropic-version", ANTHROPIC_API_VERSION)
                .json(&body)
                .send()
                .await
                .map_err(|e| LlmRequestError::from_reqwest(&e, format!("calling broker at {url}: {e}")))?;

            let status = resp.status();
            if status.is_success() {
                return Ok(Box::pin(sse_to_events(resp.bytes_stream())));
            }
            if attempt >= MAX_RETRIES || !is_retryable_status(status) {
                let err = resp
                    .error_for_status()
                    .expect_err("a non-success status must produce an error here");
                return Err(LlmRequestError::new(
                    format!("broker rejected LLM request: {err}"),
                    RequestFailure::Status(status.as_u16()),
                ));
            }
            // A retried attempt is its own request for the metrics; the final attempt is counted by the caller of `complete`.
            crate::turn::metrics::record_llm_request(
                crate::turn::metrics::LlmOutcome::from_status(status.as_u16()),
                attempt_started.elapsed().as_secs_f64(),
            );
            let delay = retry_delay(attempt, parse_retry_after(resp.headers()));
            tracing::warn!(
                %status,
                attempt = attempt + 1,
                max_retries = MAX_RETRIES,
                delay_ms = delay.as_millis() as u64,
                "LLM request failed with a retryable status; retrying"
            );
            tokio::time::sleep(delay).await;
            attempt += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::StreamEvent;
    use std::collections::HashMap;

    fn req_with(role: Role, content: serde_json::Value) -> CompletionRequest {
        CompletionRequest {
            model: "m".into(),
            system: None,
            messages: vec![Message { role, content }],
            tools: vec![],
            max_tokens: 10,
            thinking_budget: None,
        }
    }

    #[test]
    fn a_kubeclaw_image_inside_a_tool_result_becomes_an_anthropic_image_block() {
        let body = build_request_body(&req_with(
            Role::Tool,
            serde_json::json!([{"type": "tool_result", "tool_use_id": "c1", "is_error": false,
            "content": [
                {"type": "text", "text": "[image: image/png, 3 bytes]"},
                {"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}
            ]}]),
        ));
        let inner = &body["messages"][0]["content"][0]["content"];
        assert_eq!(
            inner[0],
            serde_json::json!({"type": "text", "text": "[image: image/png, 3 bytes]"})
        );
        assert_eq!(
            inner[1],
            serde_json::json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"}})
        );
        assert!(!body.to_string().contains("kubeclaw_image"));
    }

    /// P16: a parked call's result is stored after the "Not run" results of its own batch. On the wire every `Role::Tool` row is a `user`
    /// message holding its `tool_result` block, so a batch is a run of consecutive `user` messages, which the Messages API combines into the
    /// one user turn that answers the assistant's `tool_use` blocks; the order of the `tool_result` blocks inside that turn does not matter.
    /// This pins the shape: every `tool_use` of the assistant turn is answered, each by a bare `tool_result`, in a contiguous `user` run
    /// directly after it, with nothing else between.
    #[test]
    fn a_late_parked_result_after_the_not_run_rows_is_one_valid_user_turn() {
        let tr = |id: &str, text: &str| serde_json::json!([{"type": "tool_result", "tool_use_id": id, "content": text, "is_error": false}]);
        let req = CompletionRequest {
            model: "m".into(),
            system: None,
            messages: vec![
                Message { role: Role::User, content: serde_json::json!("task") },
                Message {
                    role: Role::Assistant,
                    content: serde_json::json!([
                        {"type": "tool_use", "id": "a", "name": "plain", "input": {}},
                        {"type": "tool_use", "id": "g", "name": "gated", "input": {}},
                        {"type": "tool_use", "id": "b", "name": "plain", "input": {}}
                    ]),
                },
                Message { role: Role::Tool, content: tr("a", "A") },
                Message { role: Role::Tool, content: tr("b", "Not run") },
                Message { role: Role::Tool, content: tr("g", "LATE") },
                Message { role: Role::Assistant, content: serde_json::json!("done") },
            ],
            tools: vec![],
            max_tokens: 10,
            thinking_budget: None,
        };
        let body = build_request_body(&req);
        let msgs = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = msgs.iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "user", "user", "assistant"]);
        let answered: std::collections::BTreeSet<&str> = msgs[2..5]
            .iter()
            .map(|m| {
                let blocks = m["content"].as_array().unwrap();
                assert_eq!(blocks.len(), 1);
                assert_eq!(blocks[0]["type"], "tool_result");
                blocks[0]["tool_use_id"].as_str().unwrap()
            })
            .collect();
        assert_eq!(answered, ["a", "b", "g"].into_iter().collect(), "every tool_use of the assistant turn is answered, each exactly once");
    }

    #[test]
    fn a_plain_string_tool_result_and_a_string_message_are_byte_identical() {
        let content = serde_json::json!([{"type": "tool_result", "tool_use_id": "c1", "content": "plain", "is_error": false}]);
        let body = build_request_body(&req_with(Role::Tool, content.clone()));
        assert_eq!(body["messages"][0]["content"], content);
        let body = build_request_body(&req_with(Role::User, serde_json::json!("hello")));
        assert_eq!(body["messages"][0]["content"], serde_json::json!("hello"));
    }

    #[test]
    fn a_stray_kubeclaw_image_outside_a_tool_result_is_never_sent_unmapped() {
        let body = build_request_body(&req_with(
            Role::User,
            serde_json::json!([{"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}]),
        ));
        assert_eq!(
            body["messages"][0]["content"][0],
            serde_json::json!({"type": "text", "text": "[image omitted]"})
        );
    }

    #[test]
    fn the_anthropic_provider_supports_images() {
        assert!(AnthropicProvider::new("http://broker.test".into()).supports_images());
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn user_doc(mime: &str, bytes: &[u8], name: Option<&str>) -> serde_json::Value {
        serde_json::json!([
            {"type": "text", "text": "look"},
            crate::llm::neutral_document_block(mime, &b64(bytes), name)
        ])
    }

    #[test]
    fn the_anthropic_provider_reads_a_pdf_and_four_text_types_but_not_office_files() {
        let p = AnthropicProvider::new("http://broker.test".into());
        for m in [
            "application/pdf",
            "text/plain",
            "text/markdown",
            "text/csv",
            "application/json",
        ] {
            assert!(p.supports_document(m), "{m}");
        }
        for m in [
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            "text/html",
            "image/png",
            "",
        ] {
            assert!(!p.supports_document(m), "{m}");
        }
    }

    #[test]
    fn a_pdf_document_maps_to_a_base64_document_block_with_a_title() {
        let body = build_request_body(&req_with(
            Role::User,
            user_doc("application/pdf", b"%PDF-1.7", Some("report.pdf")),
        ));
        assert_eq!(
            body["messages"][0]["content"][1],
            serde_json::json!({"type": "document", "title": "report.pdf",
                "source": {"type": "base64", "media_type": "application/pdf", "data": b64(b"%PDF-1.7")}})
        );
        assert_eq!(body["messages"][0]["content"][0]["text"], "look");
        assert!(!body.to_string().contains("kubeclaw_document"));
    }

    #[test]
    fn a_text_document_maps_to_a_text_source_with_decoded_bytes_and_no_title_without_a_name() {
        for mime in [
            "text/plain",
            "text/markdown",
            "text/csv",
            "application/json",
        ] {
            let body =
                build_request_body(&req_with(Role::User, user_doc(mime, b"a,b\n1,2\n", None)));
            assert_eq!(
                body["messages"][0]["content"][1],
                serde_json::json!({"type": "document",
                    "source": {"type": "text", "media_type": "text/plain", "data": "a,b\n1,2\n"}}),
                "{mime}"
            );
        }
    }

    #[test]
    fn a_non_utf8_text_document_is_decoded_lossily_not_rejected() {
        let body = build_request_body(&req_with(
            Role::User,
            user_doc("text/plain", &[b'h', b'i', 0xFF, b'!'], None),
        ));
        assert_eq!(
            body["messages"][0]["content"][1]["source"]["data"],
            "hi\u{FFFD}!"
        );
    }

    #[test]
    fn a_document_that_cannot_be_mapped_becomes_the_omitted_text_never_a_forwarded_block() {
        let omitted = serde_json::json!({"type": "text", "text": "[document omitted]"});
        // Unsupported MIME (an Office file), missing fields, and a non-base64 text payload.
        for part in [
            crate::llm::neutral_document_block(
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                &b64(b"PK"),
                None,
            ),
            serde_json::json!({"type": "kubeclaw_document", "mime": "application/pdf"}),
            serde_json::json!({"type": "kubeclaw_document", "data": "QUJD"}),
            crate::llm::neutral_document_block("text/plain", "!!not base64!!", None),
        ] {
            let body = build_request_body(&req_with(Role::User, serde_json::json!([part])));
            assert_eq!(body["messages"][0]["content"][0], omitted);
            assert!(!body.to_string().contains("kubeclaw_document"));
        }
    }

    #[test]
    fn a_document_nested_in_a_tool_result_maps_to_a_document_block_but_stays_omitted_at_the_top_of_assistant_and_tool_messages(
    ) {
        let doc = crate::llm::neutral_document_block("application/pdf", &b64(b"%PDF"), None);
        let omitted = serde_json::json!({"type": "text", "text": "[document omitted]"});
        // Inside a tool_result's content array: the same document block a user message gets (spec A3).
        let body = build_request_body(&req_with(
            Role::Tool,
            serde_json::json!([{"type": "tool_result", "tool_use_id": "c1", "is_error": false, "content": [doc.clone()]}]),
        ));
        assert_eq!(
            body["messages"][0]["content"][0]["content"][0],
            serde_json::json!({"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": b64(b"%PDF")}})
        );
        assert!(!body.to_string().contains("kubeclaw_document"));
        // At the top level of an assistant message and of a tool-role message: still omitted.
        for role in [Role::Assistant, Role::Tool] {
            let body = build_request_body(&req_with(role, serde_json::json!([doc.clone()])));
            assert_eq!(body["messages"][0]["content"][0], omitted);
        }
    }

    #[test]
    fn a_nested_text_document_gets_a_text_source_a_title_and_an_unmappable_one_is_omitted() {
        let tr = |part: serde_json::Value| {
            req_with(
                Role::Tool,
                serde_json::json!([{"type": "tool_result", "tool_use_id": "c1", "is_error": false,
                    "content": [{"type": "text", "text": "label"}, part]}]),
            )
        };
        let body = build_request_body(&tr(crate::llm::neutral_document_block(
            "text/csv",
            &b64(b"a,b\n1,2\n"),
            Some("t.csv"),
        )));
        let content = &body["messages"][0]["content"][0]["content"];
        assert_eq!(content[0]["text"], "label");
        assert_eq!(
            content[1],
            serde_json::json!({"type": "document", "title": "t.csv",
                "source": {"type": "text", "media_type": "text/plain", "data": "a,b\n1,2\n"}})
        );
        let office = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
        let body = build_request_body(&tr(crate::llm::neutral_document_block(
            office,
            &b64(b"PK"),
            None,
        )));
        assert_eq!(
            body["messages"][0]["content"][0]["content"][1],
            serde_json::json!({"type": "text", "text": "[document omitted]"})
        );
        // Control: a nested image is unchanged by this mapping.
        let body = build_request_body(&tr(
            serde_json::json!({"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}),
        ));
        assert_eq!(
            body["messages"][0]["content"][0]["content"][1]["type"],
            "image"
        );
        assert!(!body.to_string().contains("kubeclaw_document"));
    }

    #[test]
    fn an_empty_data_pdf_document_maps_to_the_omitted_block() {
        let body = build_request_body(&req_with(
            Role::User,
            user_doc("application/pdf", b"", None),
        ));
        assert_eq!(
            body["messages"][0]["content"][1],
            serde_json::json!({"type": "text", "text": "[document omitted]"})
        );
    }

    #[test]
    fn an_empty_data_text_document_maps_to_the_omitted_block() {
        let body = build_request_body(&req_with(Role::User, user_doc("text/plain", b"", None)));
        assert_eq!(
            body["messages"][0]["content"][1],
            serde_json::json!({"type": "text", "text": "[document omitted]"})
        );
    }

    #[test]
    fn a_whitespace_only_text_document_maps_to_the_omitted_block() {
        let body = build_request_body(&req_with(
            Role::User,
            user_doc("text/plain", b"  \n\t", None),
        ));
        assert_eq!(
            body["messages"][0]["content"][1],
            serde_json::json!({"type": "text", "text": "[document omitted]"})
        );
    }

    #[test]
    fn a_non_blank_text_document_maps_to_a_document_block() {
        let body = build_request_body(&req_with(
            Role::User,
            user_doc("text/plain", b"hello", None),
        ));
        assert_eq!(body["messages"][0]["content"][1]["type"], "document");
        assert_eq!(body["messages"][0]["content"][1]["source"]["type"], "text");
        assert_eq!(body["messages"][0]["content"][1]["source"]["data"], "hello");
    }

    fn sse(event: &str, data: serde_json::Value) -> String {
        format!("event: {event}\ndata: {}\n\n", data)
    }

    #[test]
    fn is_retryable_status_covers_exactly_429_503_and_529() {
        for code in [429u16, 503, 529] {
            assert!(
                is_retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} must be retryable"
            );
        }
        // Positive control: other 4xx that will never succeed by themselves
        // retried must NOT be retryable.
        for code in [400u16, 401, 403, 404] {
            assert!(
                !is_retryable_status(reqwest::StatusCode::from_u16(code).unwrap()),
                "{code} must not be retryable"
            );
        }
    }

    #[test]
    fn retry_delay_doubles_with_no_retry_after_header() {
        assert_eq!(retry_delay(0, None), RETRY_BASE_DELAY);
        assert_eq!(retry_delay(1, None), RETRY_BASE_DELAY * 2);
        assert_eq!(retry_delay(2, None), RETRY_BASE_DELAY * 4);
    }

    #[test]
    fn retry_delay_honours_a_provided_retry_after_over_the_exponential_default() {
        let honoured = Duration::from_secs(1);
        assert_eq!(retry_delay(0, Some(honoured)), honoured);
        // Positive control: the same attempt with no header falls back to
        // the exponential default, proving the difference above really came
        // from the header, not from some other branch.
        assert_eq!(retry_delay(0, None), RETRY_BASE_DELAY);
    }

    #[test]
    fn retry_delay_caps_an_oversized_retry_after_header() {
        assert_eq!(
            retry_delay(0, Some(Duration::from_secs(3600))),
            MAX_RETRY_DELAY
        );
    }

    #[test]
    fn parse_retry_after_reads_whole_seconds_and_ignores_anything_else() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "5".parse().unwrap());
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(5)));

        // Missing header entirely.
        assert_eq!(parse_retry_after(&reqwest::header::HeaderMap::new()), None);

        // The HTTP-date form real servers may send is deliberately not
        // supported (see this function's doc comment) -- must fall back to
        // `None`, not panic or misparse.
        let mut date_headers = reqwest::header::HeaderMap::new();
        date_headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2026 07:28:00 GMT".parse().unwrap(),
        );
        assert_eq!(parse_retry_after(&date_headers), None);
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
            Some(StreamEvent::Usage {
                input_tokens: 123,
                uncached_input_tokens: 100,
                cache_creation_tokens: 20,
                cache_read_tokens: 3,
                output_tokens: None
            })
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
            Some(StreamEvent::usage(7, None))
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
            Some(StreamEvent::usage(100, None))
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

    async fn events_of(blocks: &[(&str, serde_json::Value)]) -> Vec<StreamEvent> {
        use futures::StreamExt;
        let body: String = blocks
            .iter()
            .map(|(n, v)| format!("event: {n}\ndata: {v}\n\n"))
            .collect();
        let bytes = futures::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(body))]);
        let mut s = Box::pin(sse_to_events(bytes));
        let mut out = Vec::new();
        while let Some(e) = s.next().await {
            out.push(e.expect("a well-formed stream"));
        }
        out
    }
    fn start(usage: serde_json::Value) -> (&'static str, serde_json::Value) {
        (
            "message_start",
            serde_json::json!({"type": "message_start", "message": {"id": "m", "usage": usage}}),
        )
    }
    fn delta(usage: Option<serde_json::Value>) -> (&'static str, serde_json::Value) {
        let mut v =
            serde_json::json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}});
        if let Some(u) = usage {
            v["usage"] = u;
        }
        ("message_delta", v)
    }
    fn usage(input: u32, output: Option<u32>) -> StreamEvent {
        StreamEvent::usage(input, output)
    }
    /// A `Usage` with the provider's cache split: `input_tokens` is the sum of the three input classes.
    fn usage_split(uncached: u32, cache_creation: u32, cache_read: u32, output: Option<u32>) -> StreamEvent {
        StreamEvent::Usage {
            input_tokens: uncached + cache_creation + cache_read,
            uncached_input_tokens: uncached,
            cache_creation_tokens: cache_creation,
            cache_read_tokens: cache_read,
            output_tokens: output,
        }
    }
    fn end() -> StreamEvent {
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        }
    }

    #[tokio::test]
    async fn message_delta_output_tokens_yield_a_usage_before_the_end_with_the_remembered_input() {
        let got = events_of(&[
            start(serde_json::json!({"input_tokens": 100, "cache_creation_input_tokens": 20, "cache_read_input_tokens": 3, "output_tokens": 1})),
            delta(Some(serde_json::json!({"output_tokens": 214}))),
        ])
        .await;
        assert_eq!(
            got,
            vec![usage_split(100, 20, 3, None), usage_split(100, 20, 3, Some(214)), end()],
            "the message_start output count is a placeholder"
        );
    }

    #[tokio::test]
    async fn an_absent_or_malformed_output_tokens_yields_only_the_end() {
        for bad in [
            None,
            Some(serde_json::json!({})),
            Some(serde_json::json!({"output_tokens": -1})),
            Some(serde_json::json!({"output_tokens": 1.5})),
            Some(serde_json::json!({"output_tokens": "7"})),
            Some(serde_json::json!({"output_tokens": null})),
            Some(serde_json::json!("oops")),
        ] {
            let got = events_of(&[
                start(serde_json::json!({"input_tokens": 100})),
                delta(bad.clone()),
            ])
            .await;
            assert_eq!(got, vec![usage(100, None), end()], "{bad:?}");
        }
    }

    #[tokio::test]
    async fn a_malformed_message_start_usage_adds_no_output_event() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"input_tokens": -1}),
            serde_json::json!({"input_tokens": 100.5}),
            serde_json::json!("oops"),
            serde_json::json!(null),
        ] {
            let got = events_of(&[
                start(bad.clone()),
                delta(Some(serde_json::json!({"output_tokens": 9}))),
            ])
            .await;
            assert_eq!(
                got,
                vec![end()],
                "{bad}: no usable input, so the call reports no usage at all"
            );
        }
    }

    #[tokio::test]
    async fn an_output_count_beyond_u32_saturates() {
        let got = events_of(&[
            start(serde_json::json!({"input_tokens": 1})),
            delta(Some(serde_json::json!({"output_tokens": 5_000_000_000u64}))),
        ])
        .await;
        assert_eq!(got[1], usage(1, Some(u32::MAX)));
    }

    #[tokio::test]
    async fn the_remembered_input_does_not_leak_into_a_second_message() {
        let got = events_of(&[
            start(serde_json::json!({"input_tokens": 50})),
            delta(Some(serde_json::json!({"output_tokens": 5}))),
            start(serde_json::json!({})), // a second message_start with no usable usage
            delta(Some(serde_json::json!({"output_tokens": 6}))),
        ])
        .await;
        assert_eq!(got, vec![usage(50, None), usage(50, Some(5)), end(), end()]);
    }

    async fn results_of(blocks: &[(&str, serde_json::Value)]) -> Vec<anyhow::Result<StreamEvent>> {
        use futures::StreamExt;
        let body: String = blocks.iter().map(|(n, v)| format!("event: {n}\ndata: {v}\n\n")).collect();
        let bytes = futures::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(body))]);
        let mut s = Box::pin(sse_to_events(bytes));
        let mut out = Vec::new();
        while let Some(e) = s.next().await {
            out.push(e);
        }
        out
    }
    fn tool_start(index: u64) -> (&'static str, serde_json::Value) {
        (
            "content_block_start",
            serde_json::json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "tool_use", "id": format!("toolu_{index}"), "name": format!("t{index}")}}),
        )
    }
    fn tool_delta(index: u64, fragment: &str) -> (&'static str, serde_json::Value) {
        (
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "input_json_delta", "partial_json": fragment}}),
        )
    }
    fn tool_stop(index: u64) -> (&'static str, serde_json::Value) {
        ("content_block_stop", serde_json::json!({"type": "content_block_stop", "index": index}))
    }
    fn delta_stop(reason: &str) -> (&'static str, serde_json::Value) {
        ("message_delta", serde_json::json!({"type": "message_delta", "delta": {"stop_reason": reason}}))
    }
    fn max_tokens_end() -> StreamEvent {
        StreamEvent::End { stop_reason: "max_tokens".into() }
    }

    fn think_start(index: u64) -> (&'static str, serde_json::Value) {
        (
            "content_block_start",
            serde_json::json!({"type": "content_block_start", "index": index,
                "content_block": {"type": "thinking", "thinking": ""}}),
        )
    }
    fn think_delta(index: u64, t: &str) -> (&'static str, serde_json::Value) {
        (
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "thinking_delta", "thinking": t}}),
        )
    }
    fn sig_delta(index: u64, sig: &str) -> (&'static str, serde_json::Value) {
        (
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "signature_delta", "signature": sig}}),
        )
    }
    fn text_delta(index: u64, t: &str) -> (&'static str, serde_json::Value) {
        (
            "content_block_delta",
            serde_json::json!({"type": "content_block_delta", "index": index,
                "delta": {"type": "text_delta", "text": t}}),
        )
    }
    fn tb(v: serde_json::Value) -> StreamEvent {
        StreamEvent::ThinkingBlock(v)
    }

    #[test]
    fn the_body_carries_thinking_only_when_a_budget_is_set() {
        let mut r = req_with(Role::User, serde_json::json!("hi"));
        let plain = build_request_body(&r);
        assert!(plain.get("thinking").is_none());
        assert_eq!(
            plain.to_string(),
            r#"{"max_tokens":10,"messages":[{"content":"hi","role":"user"}],"model":"m","stream":true,"tools":[]}"#
        );
        r.thinking_budget = Some(2048);
        let body = build_request_body(&r);
        assert_eq!(
            body["thinking"],
            serde_json::json!({"type": "enabled", "budget_tokens": 2048})
        );
        let mut without = body.clone();
        without.as_object_mut().unwrap().remove("thinking");
        assert_eq!(without, plain);
    }

    #[tokio::test]
    async fn a_thinking_block_with_empty_text_and_a_signature_is_emitted_whole() {
        let got = events_of(&[
            think_start(0),
            sig_delta(0, "SIG"),
            tool_stop(0),
            delta_stop("end_turn"),
        ])
        .await;
        assert_eq!(
            got,
            vec![
                tb(serde_json::json!({"type": "thinking", "thinking": "", "signature": "SIG"})),
                end()
            ]
        );
    }

    #[tokio::test]
    async fn a_block_carrying_a_nul_is_dropped() {
        // text, signature (thinking) and data (redacted): each with U+0000 is dropped; a clean block after them still comes through
        let got = events_of(&[
            think_start(0),
            sig_delta(0, "SIG"),
            tool_stop(0),
            think_start(1),
            sig_delta(1, "S\0IG"),
            tool_stop(1),
            think_start(2),
            think_delta(2, "a\0b"),
            sig_delta(2, "SIG"),
            tool_stop(2),
            (
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 3,
                    "content_block": {"type": "redacted_thinking", "data": "E\0NC"}}),
            ),
            tool_stop(3),
        ])
        .await;
        let blocks: Vec<_> = got.iter().filter(|e| matches!(e, StreamEvent::ThinkingBlock(_))).collect();
        assert_eq!(blocks, vec![&tb(serde_json::json!({"type": "thinking", "thinking": "", "signature": "SIG"}))]);
    }

    #[tokio::test]
    async fn thinking_text_streams_as_deltas_and_accumulates_into_the_block() {
        let got = events_of(&[
            think_start(0),
            think_delta(0, "ab"),
            think_delta(0, "cd"),
            sig_delta(0, "S1"),
            sig_delta(0, "S2"),
            tool_stop(0),
        ])
        .await;
        assert_eq!(
            got,
            vec![
                StreamEvent::ThinkingDelta("ab".into()),
                StreamEvent::ThinkingDelta("cd".into()),
                tb(serde_json::json!({"type": "thinking", "thinking": "abcd", "signature": "S1S2"})),
            ]
        );
    }

    #[tokio::test]
    async fn a_redacted_block_carries_its_data_from_content_block_start() {
        let got = events_of(&[
            (
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 0,
                    "content_block": {"type": "redacted_thinking", "data": "ENC"}}),
            ),
            tool_stop(0),
            (
                "content_block_start",
                serde_json::json!({"type": "content_block_start", "index": 1,
                    "content_block": {"type": "redacted_thinking", "data": ""}}),
            ),
            tool_stop(1),
        ])
        .await;
        assert_eq!(got, vec![tb(serde_json::json!({"type": "redacted_thinking", "data": "ENC"}))]);
    }

    #[tokio::test]
    async fn thinking_text_and_tool_use_blocks_at_different_indices_stay_apart() {
        let got = events_of(&[
            think_start(0),
            think_delta(0, "hm"),
            sig_delta(0, "SIG"),
            tool_stop(0),
            text_delta(1, "hello"),
            tool_stop(1),
            tool_start(2),
            tool_delta(2, "{\"a\":1}"),
            tool_stop(2),
            delta_stop("tool_use"),
        ])
        .await;
        assert_eq!(
            got,
            vec![
                StreamEvent::ThinkingDelta("hm".into()),
                tb(serde_json::json!({"type": "thinking", "thinking": "hm", "signature": "SIG"})),
                StreamEvent::TextDelta("hello".into()),
                StreamEvent::ToolCall {
                    id: "toolu_2".into(),
                    name: "t2".into(),
                    arguments: serde_json::json!({"a": 1})
                },
                StreamEvent::End { stop_reason: "tool_use".into() },
            ]
        );
    }

    #[tokio::test]
    async fn a_thinking_block_without_a_signature_is_dropped_silently() {
        let got = events_of(&[think_start(0), think_delta(0, "x"), tool_stop(0), delta_stop("end_turn")]).await;
        assert_eq!(got, vec![StreamEvent::ThinkingDelta("x".into()), end()]);
    }

    #[tokio::test]
    async fn a_thinking_block_may_reuse_the_index_of_a_stopped_tool_block() {
        let got = events_of(&[
            tool_start(0),
            tool_delta(0, "{}"),
            tool_stop(0),
            think_start(0),
            sig_delta(0, "S"),
            tool_stop(0),
        ])
        .await;
        assert_eq!(
            got,
            vec![
                StreamEvent::ToolCall { id: "toolu_0".into(), name: "t0".into(), arguments: serde_json::json!({}) },
                tb(serde_json::json!({"type": "thinking", "thinking": "", "signature": "S"})),
            ]
        );
    }

    #[tokio::test]
    async fn thinking_and_signature_deltas_at_an_unknown_index_are_ignored() {
        let got = events_of(&[think_delta(7, "stray"), sig_delta(7, "S"), tool_stop(7), delta_stop("end_turn")]).await;
        assert_eq!(got, vec![end()]);
        // and an empty thinking_delta carries nothing
        let got = events_of(&[think_start(0), think_delta(0, ""), sig_delta(0, "S"), tool_stop(0)]).await;
        assert_eq!(got, vec![tb(serde_json::json!({"type": "thinking", "thinking": "", "signature": "S"}))]);
    }

    #[tokio::test]
    async fn a_cut_in_thinking_beside_a_cut_tool_block_ends_at_max_tokens_through_the_stream() {
        let got = results_of(&[
            think_start(0),
            think_delta(0, "long"),
            tool_start(1),
            tool_delta(1, "{\"a\":"),
            tool_stop(1),
            delta_stop("max_tokens"),
        ])
        .await;
        let got: Vec<_> = got.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(got, vec![StreamEvent::ThinkingDelta("long".into()), max_tokens_end()]);
    }

    #[test]
    fn a_malformed_data_line_is_truncated_and_withheld_when_it_could_carry_thinking() {
        let long = format!("{{not json {}", "x".repeat(500));
        let e = decode_sse_event(&format!("data: {long}\n\n"), &mut HashMap::new()).unwrap_err().to_string();
        assert!(e.len() < 400, "{}", e.len());
        let e = decode_sse_event("data: {\"thinking\": oops\n\n", &mut HashMap::new()).unwrap_err().to_string();
        assert!(e.contains("(redacted)") && !e.contains("oops"), "{e}");
    }

    #[tokio::test]
    async fn a_cut_during_thinking_emits_no_block_and_ends_at_max_tokens() {
        let got = results_of(&[think_start(0), think_delta(0, "long"), delta_stop("max_tokens")]).await;
        let got: Vec<_> = got.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(got, vec![StreamEvent::ThinkingDelta("long".into()), max_tokens_end()]);
    }

    #[tokio::test]
    async fn invalid_tool_json_then_a_max_tokens_delta_drops_the_cut_block_and_ends_normally() {
        let got = results_of(&[tool_start(0), tool_delta(0, "{\"a\":"), tool_stop(0), delta_stop("max_tokens")]).await;
        assert_eq!(got.len(), 1, "no ToolCall and no error: {got:?}");
        assert_eq!(got[0].as_ref().unwrap(), &max_tokens_end());
    }

    #[tokio::test]
    async fn invalid_tool_json_with_any_other_stop_reason_is_the_original_stream_error() {
        for reason in ["end_turn", "tool_use", "max_tokens ", "MAX_TOKENS"] {
            let got = results_of(&[tool_start(0), tool_delta(0, "{not json"), tool_stop(0), delta_stop(reason)]).await;
            assert_eq!(got.len(), 1, "{reason}: {got:?}");
            let e = got[0].as_ref().unwrap_err().to_string();
            assert!(e.contains("tool_use block toolu_0 for tool 't0' produced non-JSON arguments"), "{reason}: {e}");
        }
    }

    #[tokio::test]
    async fn invalid_tool_json_at_the_end_of_the_stream_is_flushed_as_the_original_error() {
        let got = results_of(&[tool_start(0), tool_delta(0, "{not json"), tool_stop(0)]).await;
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].as_ref().unwrap_err().to_string().contains("produced non-JSON arguments"));
    }

    #[tokio::test]
    async fn any_event_other_than_a_message_delta_after_a_cut_block_returns_the_pending_error() {
        // Spec 5.3: a cut block is always the last; a later ping, message_start or next block is an error (and the first error wins).
        for next in [
            ("ping", serde_json::json!({"type": "ping"})),
            tool_start(1),
            ("message_start", serde_json::json!({"type": "message_start", "message": {"usage": {"input_tokens": 5}}})),
            ("message_stop", serde_json::json!({"type": "message_stop"})),
        ] {
            let got = results_of(&[tool_start(0), tool_delta(0, "{not json"), tool_stop(0), next.clone(), delta_stop("max_tokens")]).await;
            assert_eq!(got.len(), 1, "{next:?}: {got:?}");
            assert!(got[0].as_ref().unwrap_err().to_string().contains("toolu_0"), "{next:?}");
        }
    }

    #[tokio::test]
    async fn an_undecodable_event_after_a_cut_block_returns_the_pending_error_not_the_decode_error() {
        use futures::StreamExt;
        let body = format!(
            "{}{}{}event: content_block_delta\ndata: not-json-at-all\n\n",
            format_args!("event: {}\ndata: {}\n\n", tool_start(0).0, tool_start(0).1),
            format_args!("event: {}\ndata: {}\n\n", tool_delta(0, "{not json").0, tool_delta(0, "{not json").1),
            format_args!("event: {}\ndata: {}\n\n", tool_stop(0).0, tool_stop(0).1),
        );
        let bytes = futures::stream::iter(vec![Ok::<_, reqwest::Error>(bytes::Bytes::from(body))]);
        let got: Vec<_> = Box::pin(sse_to_events(bytes)).collect().await;
        assert_eq!(got.len(), 1, "{got:?}");
        let e = got[0].as_ref().unwrap_err().to_string();
        assert!(e.contains("toolu_0") && e.contains("non-JSON arguments"), "{e}");
        assert!(!e.contains("malformed SSE data line"), "{e}");
    }

    #[tokio::test]
    async fn a_whole_block_before_a_cut_one_is_kept_and_a_cut_block_that_parses_is_indistinguishable() {
        // block 0 is whole, block 1 is cut and invalid: only block 0's ToolCall survives
        let got = results_of(&[
            tool_start(0), tool_delta(0, "{\"a\":1}"), tool_stop(0),
            tool_start(1), tool_delta(1, "{\"b\":"), tool_stop(1),
            delta_stop("max_tokens"),
        ])
        .await;
        let events: Vec<StreamEvent> = got.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall { id: "toolu_0".into(), name: "t0".into(), arguments: serde_json::json!({"a": 1}) },
                max_tokens_end()
            ]
        );
        // a block cut at a point where the prefix is valid JSON (here `{}`) IS emitted: the parser cannot tell, the turn loop drops it
        let got = results_of(&[tool_start(0), tool_stop(0), delta_stop("max_tokens")]).await;
        let events: Vec<StreamEvent> = got.into_iter().map(|r| r.unwrap()).collect();
        assert_eq!(
            events,
            vec![StreamEvent::ToolCall { id: "toolu_0".into(), name: "t0".into(), arguments: serde_json::json!({}) }, max_tokens_end()],
            "a_cut_block_whose_json_parses_is_indistinguishable_so_the_turn_loop_drops_it"
        );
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
    use futures::StreamExt;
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
            thinking_budget: None,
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

    /// A single 429, then a normal 200 stream: proves the retry loop
    /// actually recovers a transient rate limit and hands the resulting
    /// stream back intact, not just that it swallows the error.
    #[tokio::test]
    async fn a_429_then_200_succeeds_and_streams_after_one_retry() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        let body = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":",
            "{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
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

        let mut stream = provider
            .complete(request())
            .await
            .expect("the second attempt must succeed after the first 429");
        let mut events = Vec::new();
        while let Some(ev) = stream.next().await {
            events.push(ev.expect("valid stream event"));
        }
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta(t) if t == "hi")),
            "expected the streamed text delta to come through after the retry: {events:?}"
        );

        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(
            requests.len(),
            2,
            "expected exactly one retry (two total requests)"
        );
    }

    /// A provider that never recovers exhausts every retry and returns an
    /// error -- this is what lets `run_turn` fall through to its existing
    /// "turn error to the channel" path (turn/mod.rs); it does not itself
    /// send anything to a channel.
    #[tokio::test]
    async fn a_529_exhausts_retries_and_errs_after_exactly_n_plus_1_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(529))
            .mount(&server)
            .await;

        let keyring = KeyRing::generate("k1");
        let provider = AnthropicProvider::new(server.uri()).with_keyring(keyring);

        let err = match provider.complete(request()).await {
            Ok(_) => panic!("complete() must fail once every retry is exhausted"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("broker rejected LLM request"));

        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(
            requests.len(),
            (MAX_RETRIES + 1) as usize,
            "must send exactly the initial attempt plus every retry, no more"
        );
    }

    /// Positive control for the two tests above: a 400 (never retryable,
    /// per `is_retryable_status`) must fail on the very first attempt, with
    /// no retry at all -- proving the retry loop discriminates on status,
    /// rather than either always retrying or never retrying.
    #[tokio::test]
    async fn a_400_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;

        let keyring = KeyRing::generate("k1");
        let provider = AnthropicProvider::new(server.uri()).with_keyring(keyring);

        let err = match provider.complete(request()).await {
            Ok(_) => panic!("complete() must fail on a 400"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("broker rejected LLM request"));

        let requests = server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(
            requests.len(),
            1,
            "a non-retryable status must send exactly one request, never retried"
        );
    }

    /// End-to-end (real HTTP, real retry loop) proof that a `retry-after`
    /// header actually changes the wait, not just that `parse_retry_after`
    /// and `retry_delay` agree with each other in isolation (the pure unit
    /// tests above). `retry-after: 0` must be honoured instead of falling
    /// back to `RETRY_BASE_DELAY` (250ms) -- so a wall-clock elapsed time
    /// comfortably under `RETRY_BASE_DELAY` is real, load-bearing evidence
    /// the header was read, not noise.
    #[tokio::test]
    async fn a_retry_after_header_is_honoured_instead_of_the_exponential_default() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/anthropic/v1/messages"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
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

        let started = std::time::Instant::now();
        let mut stream = provider
            .complete(request())
            .await
            .expect("must succeed after the retry-after-honoured wait");
        while stream.next().await.is_some() {}
        let elapsed = started.elapsed();

        assert!(
            elapsed < RETRY_BASE_DELAY,
            "a retry-after: 0 header must be honoured instead of the (larger) exponential \
             default of {RETRY_BASE_DELAY:?}, took {elapsed:?}"
        );
    }
}
