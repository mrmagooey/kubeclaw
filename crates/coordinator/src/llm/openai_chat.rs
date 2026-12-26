//! OpenAI-compatible Chat Completions, spoken through the credential broker.
//!
//! One adapter reaches every server that speaks the Chat Completions streaming dialect (OpenAI, Azure OpenAI, OpenRouter, vLLM,
//! Ollama, LiteLLM, Groq, ...): `POST <bare broker>/<entry><path>` with `stream: true`. Like `AnthropicProvider` it holds no API key;
//! the broker's catalog entry owns the credential and the upstream URL, and this provider only mints a capability token naming the
//! entry (docs/specs/2026-12-02-v2-multi-llm.md sections 5.1 and 5.2 are the mapping tables this file implements).
//!
//! The neutral message history is Anthropic-shaped; `build_request` maps it to Chat Completions, and `sse_to_events` maps the stream
//! back. Tool names are encoded per request (`NameMap`) because built-in tool names contain `/`, which Chat Completions rejects.

use super::common::{
    check_buffer_within_cap, http_client, in_stream_error, send_with_retry, LlmRequestError,
    ToolArgsNotJson, OMITTED_DOCUMENT_TEXT, STRAY_IMAGE_TEXT, TOKEN_TTL,
};
use super::{
    CompletionRequest, CompletionStream, LlmProvider, Message, Role, StreamEvent, ToolDef,
};
use crate::turn::tools::is_valid_model_tool_name;
use async_trait::async_trait;
use kubeclaw_broker::{CredentialId, KeyRing};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

/// Which request member carries the output limit: `max_tokens` (the classic name, accepted by every compatible server) or
/// `max_completion_tokens` (the provider option of the same name; newer OpenAI models reject `max_tokens`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokensField {
    MaxTokens,
    MaxCompletionTokens,
}

pub struct OpenAiChatProvider {
    bare: String,
    entry: String,
    /// The `provider` metric label: the entry id until `with_provider_name` sets the configured provider name.
    provider: String,
    path: String,
    images: bool,
    tokens_field: TokensField,
    http: reqwest::Client,
    keyring: OnceLock<KeyRing>,
    /// Models whose `thinking_budget` was already reported as ignored (logged once per model).
    thinking_logged: Mutex<HashSet<String>>,
}

impl OpenAiChatProvider {
    pub fn new(
        bare: String,
        entry: &str,
        path: &str,
        images: bool,
        tokens_field: TokensField,
    ) -> Self {
        OpenAiChatProvider {
            bare,
            entry: entry.to_string(),
            provider: entry.to_string(),
            path: path.to_string(),
            images,
            tokens_field,
            http: http_client(),
            keyring: OnceLock::new(),
            thinking_logged: Mutex::new(HashSet::new()),
        }
    }

    /// Sets the `provider` metric label (the configured provider name; the default is the entry id).
    pub fn with_provider_name(mut self, name: &str) -> Self {
        self.provider = name.to_string();
        self
    }

    /// Supplies the `KeyRing` used to mint this process's capability tokens; call once before the first `complete()`.
    pub fn with_keyring(self, keyring: KeyRing) -> Self {
        let _ = self.keyring.set(keyring);
        self
    }

    fn mint_token(&self) -> anyhow::Result<String> {
        let keyring = self.keyring.get().ok_or_else(|| {
            anyhow::anyhow!(
                "OpenAiChatProvider::complete called before with_keyring() was configured"
            )
        })?;
        keyring.mint(
            "coordinator",
            "coordinator",
            &[CredentialId(self.entry.clone())],
            TOKEN_TTL,
            // unscoped: chat provider call
            &kubeclaw_broker::ScopeClaim::Unscoped,
        )
    }

    /// Logs once per model that the request's `thinking_budget` is not sent.
    fn note_ignored_thinking(&self, req: &CompletionRequest) {
        if req.thinking_budget.is_none() {
            return;
        }
        let first = self
            .thinking_logged
            .lock()
            .map(|mut seen| seen.insert(req.model.clone()))
            .unwrap_or(false);
        if first {
            tracing::debug!(model = %req.model, "thinking_budget is ignored by the chat completions provider");
        }
    }
}

/// The same retry set as Anthropic's plus the statuses a self-hosted server answers while it restarts.
fn is_retryable_status(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 429 | 500 | 502 | 503 | 529)
}

#[async_trait]
impl LlmProvider for OpenAiChatProvider {
    fn supports_images(&self) -> bool {
        self.images
    }

    // Documents are never sent to this provider kind (spec 5.1): the default `false` is written out so it reads as a decision.
    fn supports_document(&self, _mime: &str) -> bool {
        false
    }

    fn provider_label(&self) -> &str {
        &self.provider
    }

    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let (body, names) = build_request(&req, self.images, self.tokens_field)?;
        self.note_ignored_thinking(&req);
        let url = format!("{}/{}{}", self.bare, self.entry, self.path);
        let resp = send_with_retry(
            &self.http,
            &url,
            &body,
            is_retryable_status,
            &self.provider,
            || Ok(vec![(kubeclaw_proto::TOKEN_HEADER, self.mint_token()?)]),
        )
        .await?;
        Ok(Box::pin(sse_to_events(resp.bytes_stream(), names)))
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Tool-name encoding (spec 5.1, E1)
// ---------------------------------------------------------------------------------------------------------------------

/// The per-request reversible tool-name encoding: a name inside `^[a-zA-Z0-9_-]{1,64}$` is unchanged, any other byte becomes `_`
/// (truncated to 64), and a clash with a different original name gets a `_2`, `_3`, ... suffix.
#[derive(Debug, Default, Clone)]
pub(crate) struct NameMap {
    to_wire: HashMap<String, String>,
    from_wire: HashMap<String, String>,
}

impl NameMap {
    /// Encodes every name of `tools` in order, then every history name not yet seen. Names that are already valid claim their own
    /// spelling first, so an encoded name never displaces a valid one.
    pub(crate) fn build<'a>(
        tools: &'a [ToolDef],
        history_names: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut ordered: Vec<&str> = Vec::new();
        let mut seen = HashSet::new();
        for name in tools.iter().map(|t| t.name.as_str()).chain(history_names) {
            if seen.insert(name) {
                ordered.push(name);
            }
        }
        let mut map = NameMap::default();
        let (valid, invalid): (Vec<&str>, Vec<&str>) = ordered
            .into_iter()
            .partition(|n| is_valid_model_tool_name(n));
        for name in valid.into_iter().chain(invalid) {
            let wire = map.free_wire_name(name);
            map.from_wire.insert(wire.clone(), name.to_string());
            map.to_wire.insert(name.to_string(), wire);
        }
        map
    }

    /// The encoding of `name` that no other original name has taken.
    fn free_wire_name(&self, name: &str) -> String {
        let base = if is_valid_model_tool_name(name) {
            name.to_string()
        } else {
            sanitise(name)
        };
        if !self.from_wire.contains_key(&base) {
            return base;
        }
        (2u32..)
            .map(|n| {
                let suffix = format!("_{n}");
                let keep = base.len().min(64 - suffix.len());
                format!("{}{suffix}", &base[..keep])
            })
            .find(|candidate| !self.from_wire.contains_key(candidate))
            .expect("an unbounded counter always finds a free suffix")
    }

    /// The wire name for `name` (a name that was never registered is encoded without the clash check).
    fn encode(&self, name: &str) -> String {
        self.to_wire.get(name).cloned().unwrap_or_else(|| {
            if is_valid_model_tool_name(name) {
                name.to_string()
            } else {
                sanitise(name)
            }
        })
    }

    /// The original name for a wire name; an unknown name passes through unchanged.
    pub(crate) fn decode(&self, wire: &str) -> String {
        self.from_wire
            .get(wire)
            .cloned()
            .unwrap_or_else(|| wire.to_string())
    }
}

/// Every byte outside `[A-Za-z0-9_-]` becomes `_`; truncated to 64 bytes; never empty.
fn sanitise(name: &str) -> String {
    let mapped: String = name
        .bytes()
        .take(64)
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' {
                b as char
            } else {
                '_'
            }
        })
        .collect();
    if mapped.is_empty() {
        "_".to_string()
    } else {
        mapped
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Request mapper (spec 5.1)
// ---------------------------------------------------------------------------------------------------------------------

/// The Chat Completions request body for `req` and the name map the decoder reverses.
pub(crate) fn build_request(
    req: &CompletionRequest,
    images: bool,
    tokens_field: TokensField,
) -> anyhow::Result<(Value, NameMap)> {
    let names = NameMap::build(&req.tools, history_tool_names(&req.messages));
    let mut messages = Vec::new();
    if let Some(system) = &req.system {
        messages.push(json!({"role": "system", "content": system}));
    }
    messages.extend(map_messages(&req.messages, images, &names));
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    let limit_key = match tokens_field {
        TokensField::MaxTokens => "max_tokens",
        TokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    body[limit_key] = json!(req.max_tokens);
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(req.tools.iter().map(|t| map_tool_def(t, &names)).collect());
    }
    Ok((body, names))
}

fn map_tool_def(tool: &ToolDef, names: &NameMap) -> Value {
    json!({"type": "function", "function": {
        "name": names.encode(&tool.name),
        "description": tool.description,
        "parameters": tool.input_schema,
    }})
}

/// Every `tool_use` name in the history, in order.
fn history_tool_names(messages: &[Message]) -> impl Iterator<Item = &str> {
    messages
        .iter()
        .filter_map(|m| m.content.as_array())
        .flatten()
        .filter(|b| block_type(b) == Some("tool_use"))
        .filter_map(|b| b["name"].as_str())
}

fn block_type(block: &Value) -> Option<&str> {
    block.get("type").and_then(Value::as_str)
}

/// Walks the history. A run of consecutive non-assistant messages is one group (the Messages API combines such a run into one user
/// turn), so every tool message of a batch follows its assistant message directly.
fn map_messages(messages: &[Message], images: bool, names: &NameMap) -> Vec<Value> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role == Role::Assistant {
            out.extend(map_assistant(&messages[i].content, names));
            i += 1;
            continue;
        }
        let run = messages[i..]
            .iter()
            .take_while(|m| m.role != Role::Assistant)
            .count();
        out.extend(map_user_run(&messages[i..i + run], images));
        i += run;
    }
    out
}

/// One assistant message: the text blocks joined with `\n`, the `tool_use` blocks as `tool_calls`, thinking dropped. A message left
/// with neither text nor tool calls is skipped.
fn map_assistant(content: &Value, names: &NameMap) -> Option<Value> {
    let Some(blocks) = content.as_array() else {
        return Some(json!({"role": "assistant", "content": content}));
    };
    let mut texts: Vec<&str> = Vec::new();
    let mut calls: Vec<Value> = Vec::new();
    for b in blocks {
        match block_type(b) {
            Some("text") => texts.extend(b["text"].as_str().filter(|t| !t.is_empty())),
            Some("kubeclaw_image") => texts.push(STRAY_IMAGE_TEXT),
            Some("kubeclaw_document") => texts.push(OMITTED_DOCUMENT_TEXT),
            Some("tool_use") => calls.push(map_tool_call(b, names)),
            _ => {}
        }
    }
    if texts.is_empty() && calls.is_empty() {
        return None;
    }
    let mut message = json!({"role": "assistant", "content": texts.join("\n")});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    Some(message)
}

fn map_tool_call(block: &Value, names: &NameMap) -> Value {
    let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
    json!({
        "id": block["id"],
        "type": "function",
        "function": {
            "name": names.encode(block["name"].as_str().unwrap_or("")),
            "arguments": serde_json::to_string(&input).unwrap_or_else(|_| "{}".to_string()),
        },
    })
}

/// A run of user-side messages: every tool message first (block order), then ONE message holding the images of tool results
/// (spec P2) followed by the first message's remaining parts, then each further message's remaining parts.
fn map_user_run(run: &[Message], images: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut result_images: Vec<Value> = Vec::new();
    let mut remaining: Vec<Vec<Value>> = Vec::new();
    for m in run {
        remaining.push(map_user_blocks(
            &m.content,
            images,
            &mut out,
            &mut result_images,
        ));
    }
    if !result_images.is_empty() {
        match remaining.first_mut() {
            Some(first) => {
                first.splice(0..0, result_images);
            }
            None => remaining.push(result_images),
        }
    }
    out.extend(remaining.into_iter().filter_map(user_message));
    out
}

/// A user message from content parts: `None` when empty, a plain string when there is no image, the array form otherwise.
fn user_message(parts: Vec<Value>) -> Option<Value> {
    if parts.is_empty() {
        return None;
    }
    if parts.iter().any(|p| block_type(p) == Some("image_url")) {
        return Some(json!({"role": "user", "content": parts}));
    }
    let text: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
    Some(json!({"role": "user", "content": text.join("\n")}))
}

fn text_part(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

fn image_part(block: &Value) -> Value {
    let mime = block["mime"].as_str().unwrap_or("application/octet-stream");
    let data = block["data"].as_str().unwrap_or("");
    json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}})
}

/// One message's blocks: tool results become tool messages pushed onto `tool_messages` (their images onto `result_images`); the
/// returned parts are what is left for a user message.
fn map_user_blocks(
    content: &Value,
    images: bool,
    tool_messages: &mut Vec<Value>,
    result_images: &mut Vec<Value>,
) -> Vec<Value> {
    let Some(blocks) = content.as_array() else {
        return content
            .as_str()
            .filter(|s| !s.is_empty())
            .map(text_part)
            .into_iter()
            .collect();
    };
    let mut parts = Vec::new();
    for b in blocks {
        match block_type(b) {
            Some("text") => {
                parts.extend(b["text"].as_str().filter(|t| !t.is_empty()).map(text_part))
            }
            Some("kubeclaw_image") if images => parts.push(image_part(b)),
            Some("kubeclaw_image") => parts.push(text_part(STRAY_IMAGE_TEXT)),
            Some("kubeclaw_document") => parts.push(text_part(OMITTED_DOCUMENT_TEXT)),
            Some("tool_result") => tool_messages.push(map_tool_result(b, images, result_images)),
            _ => {}
        }
    }
    parts
}

/// One `tool_result` as a `role: tool` message. Text parts join with `\n`; an image becomes a marker (and, with images supported, a
/// pair of parts appended to `result_images` for the follow-up user message); a document becomes its omitted text.
fn map_tool_result(block: &Value, images: bool, result_images: &mut Vec<Value>) -> Value {
    let id = block["tool_use_id"].as_str().unwrap_or("");
    let mut segments: Vec<String> = Vec::new();
    match block.get("content") {
        Some(Value::String(s)) => segments.push(s.clone()),
        Some(Value::Array(parts)) => {
            for p in parts {
                match block_type(p) {
                    Some("text") => segments.extend(p["text"].as_str().map(str::to_string)),
                    Some("kubeclaw_image") if images => {
                        result_images.push(text_part(&format!("[image from tool call {id}]")));
                        result_images.push(image_part(p));
                        segments.push("[image attached in the next message]".to_string());
                    }
                    Some("kubeclaw_image") => segments.push(STRAY_IMAGE_TEXT.to_string()),
                    Some("kubeclaw_document") => segments.push(OMITTED_DOCUMENT_TEXT.to_string()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let mut text = segments.join("\n");
    if block["is_error"].as_bool() == Some(true) {
        text = format!("[tool error] {text}");
    }
    json!({"role": "tool", "tool_call_id": id, "content": text})
}

// ---------------------------------------------------------------------------------------------------------------------
// SSE decoder (spec 5.2)
// ---------------------------------------------------------------------------------------------------------------------

/// A tool call accumulating by `index`: the first non-empty `id` and `name` win, the argument fragments concatenate.
#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}

/// Per-stream decoder state.
#[derive(Default)]
struct ChatState {
    /// Short random value, fixed per stream: synthesised tool-call ids are `call_<nonce>_<index>`, so they never repeat across responses.
    nonce: String,
    calls: BTreeMap<u64, PartialCall>,
    /// The key of the call the latest delta fed: where a delta without `index` and without a new `id` continues.
    last: Option<u64>,
    /// Wire `index` -> the key of the call it currently feeds: a delta with a new non-empty `id` at an index that already holds a
    /// different id starts a new key (a server that numbers every parallel call 0), and later deltas of that index follow it.
    index_keys: std::collections::HashMap<u64, u64>,
    /// A `finish_reason` was already handled (a second one is ignored).
    finished: bool,
    /// `data: [DONE]` was read.
    done: bool,
}

/// The joined `data:` payload of one SSE block (`None` when it has no data line).
fn block_data(block: &str) -> Option<String> {
    let lines: Vec<&str> = block
        .lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .map(|d| d.strip_prefix(' ').unwrap_or(d))
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// `finish_reason` to the neutral `stop_reason`.
fn stop_reason(finish: &str) -> String {
    match finish {
        "stop" => "end_turn",
        "tool_calls" | "function_call" => "tool_use",
        "length" => "max_tokens",
        other => other,
    }
    .to_string()
}

/// Decodes one SSE block into the events it carries (possibly none).
fn decode_block(
    block: &str,
    st: &mut ChatState,
    names: &NameMap,
) -> anyhow::Result<Vec<StreamEvent>> {
    let Some(data) = block_data(block) else {
        return Ok(Vec::new());
    };
    let data = data.trim();
    if data == "[DONE]" {
        st.done = true;
        return Ok(Vec::new());
    }
    let chunk: Value = serde_json::from_str(data).map_err(|e| {
        anyhow::anyhow!(
            "undecodable chat completions chunk ({e}): {:?}",
            data.chars().take(200).collect::<String>()
        )
    })?;
    // `"error": null`, `{}` and `""` are placeholders some servers send on every chunk, not errors.
    let real_error = |e: &Value| match e {
        Value::Null => false,
        Value::String(s) => !s.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    };
    if let Some(err) = chunk.get("error").filter(|e| real_error(e)) {
        return Err(chunk_error(err));
    }
    let mut out = Vec::new();
    let choice = &chunk["choices"][0];
    if choice.is_object() {
        if let Some(text) = choice["delta"]["content"]
            .as_str()
            .filter(|t| !t.is_empty())
        {
            out.push(StreamEvent::TextDelta(text.to_string()));
        }
        accumulate_tool_calls(&choice["delta"]["tool_calls"], st);
        if let Some(finish) = choice["finish_reason"].as_str() {
            if !st.finished {
                st.finished = true;
                out.extend(finish_events(finish, st, names)?);
            }
        }
    }
    out.extend(usage_event(&chunk["usage"]));
    Ok(out)
}

/// The error of a chunk with a top-level `error` (a 200 stream that reports an overload or server error in-band): see
/// [`in_stream_error`] for the typing.
fn chunk_error(err: &Value) -> anyhow::Error {
    let text = |v: &Value| v.as_str().map(str::to_string);
    let message = text(err)
        .or_else(|| text(&err["message"]))
        .unwrap_or_else(|| err.to_string());
    let code = err["code"]
        .as_u64()
        .or_else(|| err["code"].as_str().and_then(|c| c.parse().ok()))
        .or_else(|| err["status"].as_u64());
    let kind = [text(&err["type"]), text(&err["code"])]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    in_stream_error("chat completions", &kind, code, &message)
}

/// The text of `function.arguments`: a string as sent, a JSON object or array (some gateways and older Ollama builds) serialised,
/// anything else empty.
fn arguments_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Object(_) | Value::Array(_) => v.to_string(),
        _ => String::new(),
    }
}

fn accumulate_tool_calls(deltas: &Value, st: &mut ChatState) {
    let Some(deltas) = deltas.as_array() else {
        return;
    };
    for d in deltas {
        let id = d["id"].as_str().unwrap_or("");
        let key = match d["index"].as_u64() {
            Some(index) => {
                let current = st.index_keys.get(&index).copied().unwrap_or(index);
                let differs = !id.is_empty()
                    && st
                        .calls
                        .get(&current)
                        .is_some_and(|c| !c.id.is_empty() && c.id != id);
                if differs {
                    let fresh = st.calls.keys().next_back().map_or(0, |k| k + 1);
                    st.index_keys.insert(index, fresh);
                    fresh
                } else {
                    current
                }
            }
            // No `index`: a non-empty `id` matching any existing call continues it; a new non-empty `id` starts a new call, except that
            // a latest call still without an id adopts it when the fragment names no function (a named fragment is a new call);
            // anything else continues the latest call.
            None => {
                let by_id = (!id.is_empty())
                    .then(|| st.calls.iter().find(|(_, c)| c.id == id).map(|(k, _)| *k))
                    .flatten();
                match (by_id, st.last) {
                    (Some(k), _) => k,
                    (None, Some(last))
                        if id.is_empty()
                            || (st.calls.get(&last).is_some_and(|c| c.id.is_empty())
                                && d["function"]["name"].as_str().unwrap_or("").is_empty()) =>
                    {
                        last
                    }
                    (None, Some(_)) => st.calls.keys().next_back().map_or(0, |k| k + 1),
                    (None, None) => 0,
                }
            }
        };
        st.last = Some(key);
        let call = st.calls.entry(key).or_default();
        if call.id.is_empty() {
            call.id = d["id"].as_str().unwrap_or("").to_string();
        }
        if call.name.is_empty() {
            call.name = d["function"]["name"].as_str().unwrap_or("").to_string();
        }
        call.args
            .push_str(&arguments_text(&d["function"]["arguments"]));
    }
}

/// The `ToolCall`s in index order, then the `End`. Unparseable arguments are `ToolArgsNotJson`: the cut call is discarded when the
/// finish reason is exactly `length`, and the error is returned otherwise.
fn finish_events(
    finish: &str,
    st: &mut ChatState,
    names: &NameMap,
) -> anyhow::Result<Vec<StreamEvent>> {
    let mut out = Vec::new();
    let mut pending_err: Option<anyhow::Error> = None;
    let calls = std::mem::take(&mut st.calls);
    let mut taken: std::collections::HashSet<String> = calls
        .values()
        .filter(|c| !c.id.is_empty())
        .map(|c| c.id.clone())
        .collect();
    for (index, mut call) in calls {
        // A server that omits the id gets `call_<nonce>_<index>` (unique per stream and never another call's id): the `ToolCall`
        // carries it, so the later `tool_result` echoes the same one.
        if call.id.is_empty() {
            let mut id = format!("call_{}_{index}", st.nonce);
            while taken.contains(&id) {
                id.push('_');
            }
            taken.insert(id.clone());
            call.id = id;
        }
        let arguments = if call.name.is_empty() {
            Err(anyhow::Error::new(ToolArgsNotJson(format!(
                "tool call {} has no tool name",
                call.id
            ))))
        } else if call.args.trim().is_empty() {
            Ok(json!({}))
        } else {
            serde_json::from_str::<Value>(&call.args).map_err(|e| {
                anyhow::Error::new(ToolArgsNotJson(format!(
                    "tool call {} for tool '{}' produced non-JSON arguments {:?}: {e}",
                    call.id, call.name, call.args
                )))
            })
        };
        match arguments {
            Ok(arguments) => out.push(StreamEvent::ToolCall {
                id: call.id,
                name: names.decode(&call.name),
                arguments,
            }),
            Err(e) => pending_err = pending_err.or(Some(e)),
        }
    }
    if let Some(e) = pending_err {
        if finish != "length" {
            return Err(e);
        }
    }
    out.push(StreamEvent::End {
        stop_reason: stop_reason(finish),
    });
    Ok(out)
}

/// The `Usage` event of a top-level `usage` object; `None` when absent or when `prompt_tokens` is not a non-negative integer.
fn usage_event(usage: &Value) -> Option<StreamEvent> {
    let to_u32 = |n: u64| u32::try_from(n).unwrap_or(u32::MAX);
    let prompt = to_u32(usage.get("prompt_tokens")?.as_u64()?);
    let cached = usage["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .map_or(0, to_u32)
        .min(prompt);
    Some(StreamEvent::Usage {
        input_tokens: prompt,
        uncached_input_tokens: prompt - cached,
        cache_creation_tokens: 0,
        cache_read_tokens: cached,
        output_tokens: usage["completion_tokens"].as_u64().map(to_u32),
    })
}

/// Appends `chunk` to `buf` as UTF-8, holding an incomplete trailing sequence in `pending` until the next chunk completes it.
fn push_utf8(buf: &mut String, pending: &mut Vec<u8>, chunk: &[u8]) {
    pending.extend_from_slice(chunk);
    loop {
        match std::str::from_utf8(pending) {
            Ok(s) => {
                buf.push_str(s);
                pending.clear();
                return;
            }
            Err(e) => {
                let valid = e.valid_up_to();
                buf.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                match e.error_len() {
                    // An incomplete sequence at the very end: wait for the next chunk.
                    None => {
                        pending.drain(..valid);
                        return;
                    }
                    Some(n) => {
                        buf.push('\u{FFFD}');
                        pending.drain(..valid + n);
                    }
                }
            }
        }
    }
}

/// Turns the raw byte stream of a Chat Completions SSE response into a `StreamEvent` stream. A stream that ends, or sends
/// `[DONE]`, without a `finish_reason` ends quietly (no `End`, no error; accumulating tool calls are dropped), like the Anthropic
/// decoder.
fn sse_to_events(
    mut bytes: impl futures::Stream<Item = reqwest::Result<bytes::Bytes>> + Unpin + Send + 'static,
    names: NameMap,
) -> impl futures::Stream<Item = anyhow::Result<StreamEvent>> + Send {
    async_stream::try_stream! {
        use futures::StreamExt;
        let mut buf = String::new();
        let mut pending_bytes: Vec<u8> = Vec::new();
        let mut state = ChatState {
            nonce: uuid::Uuid::new_v4().simple().to_string()[..12].to_string(),
            ..ChatState::default()
        };
        'read: while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|e| LlmRequestError::from_reqwest(&e, format!("reading broker response stream: {e}")))?;
            push_utf8(&mut buf, &mut pending_bytes, &chunk);
            if buf.contains('\r') {
                buf = buf.replace("\r\n", "\n");
            }
            check_buffer_within_cap(&buf)?;
            while let Some(pos) = buf.find("\n\n") {
                let block: String = buf.drain(..pos + 2).collect();
                for event in decode_block(&block, &mut state, &names)? {
                    yield event;
                }
                if state.done {
                    break 'read;
                }
            }
        }
        // A last block without its trailing blank line is still a block.
        // A final block cut mid-JSON is a cut stream, which ends quietly like any EOF without `[DONE]`.
        let complete = block_data(&buf).is_some_and(|d| serde_json::from_str::<Value>(d.trim()).is_ok());
        if !state.done && complete {
            for event in decode_block(&buf, &mut state, &names)? {
                yield event;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    fn tool(name: &str) -> ToolDef {
        ToolDef {
            name: name.into(),
            description: format!("{name} tool"),
            input_schema: json!({"type": "object"}),
        }
    }

    fn req(messages: Vec<(Role, Value)>) -> CompletionRequest {
        CompletionRequest {
            model: "gpt-test".into(),
            system: None,
            messages: messages
                .into_iter()
                .map(|(role, content)| Message { role, content })
                .collect(),
            tools: vec![],
            max_tokens: 256,
            thinking_budget: None,
        }
    }

    fn mapped(r: &CompletionRequest, images: bool) -> Value {
        build_request(r, images, TokensField::MaxTokens).unwrap().0
    }

    fn msgs(r: &CompletionRequest, images: bool) -> Vec<Value> {
        mapped(r, images)["messages"].as_array().unwrap().clone()
    }

    // ---- mapper -------------------------------------------------------------------------------------------------------

    #[test]
    fn the_5_1_table_row_by_row() {
        let mut r = req(vec![
            (Role::User, json!("hello")),
            (Role::Assistant, json!("hi there")),
            (
                Role::User,
                json!([{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]),
            ),
            (
                Role::User,
                json!([{"type": "text", "text": "see"}, {"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}]),
            ),
            (
                Role::User,
                json!([{"type": "kubeclaw_document", "mime": "application/pdf", "data": "QUJD"}]),
            ),
            (
                Role::Assistant,
                json!([
                    {"type": "thinking", "thinking": "hmm", "signature": "s"},
                    {"type": "text", "text": "one"},
                    {"type": "text", "text": "two"},
                    {"type": "tool_use", "id": "call_1", "name": "kubeclaw/list_schedules", "input": {"x": 1}},
                ]),
            ),
        ]);
        r.system = Some("be brief".into());
        r.tools = vec![tool("kubeclaw/list_schedules")];
        let body = mapped(&r, true);
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["stream"], true);
        assert_eq!(body["stream_options"], json!({"include_usage": true}));
        assert_eq!(body["max_tokens"], 256);
        assert_eq!(
            body["tools"],
            json!([{"type": "function", "function": {
                "name": "kubeclaw_list_schedules", "description": "kubeclaw/list_schedules tool", "parameters": {"type": "object"}}}])
        );
        for never in [
            "tool_choice",
            "parallel_tool_calls",
            "temperature",
            "thinking",
        ] {
            assert!(body.get(never).is_none(), "{never} must never be sent");
        }
        let m = body["messages"].as_array().unwrap();
        assert_eq!(m[0], json!({"role": "system", "content": "be brief"}));
        assert_eq!(m[1], json!({"role": "user", "content": "hello"}));
        assert_eq!(m[2], json!({"role": "assistant", "content": "hi there"}));
        assert_eq!(m[3], json!({"role": "user", "content": "a\nb"}));
        assert_eq!(
            m[4],
            json!({"role": "user", "content": [
                {"type": "text", "text": "see"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}]})
        );
        assert_eq!(
            m[5],
            json!({"role": "user", "content": "[document omitted]"})
        );
        assert_eq!(
            m[6],
            json!({"role": "assistant", "content": "one\ntwo", "tool_calls": [
                {"id": "call_1", "type": "function", "function": {"name": "kubeclaw_list_schedules", "arguments": "{\"x\":1}"}}]})
        );
    }

    #[test]
    fn an_unsupported_image_degrades_to_text() {
        let r = req(vec![(
            Role::User,
            json!([{"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}, {"type": "text", "text": "t"}]),
        )]);
        assert_eq!(
            msgs(&r, false),
            vec![json!({"role": "user", "content": "[image omitted]\nt"})]
        );
    }

    #[test]
    fn documents_nested_in_a_tool_result_are_omitted_and_errors_are_prefixed() {
        let r = req(vec![(
            Role::User,
            json!([{"type": "tool_result", "tool_use_id": "c1", "is_error": true,
                "content": [{"type": "text", "text": "boom"}, {"type": "kubeclaw_document", "mime": "application/pdf", "data": "QUJD"}]}]),
        )]);
        assert_eq!(
            msgs(&r, true),
            vec![
                json!({"role": "tool", "tool_call_id": "c1", "content": "[tool error] boom\n[document omitted]"})
            ]
        );
    }

    #[test]
    fn tool_results_come_first_in_block_order_then_the_user_text() {
        let r = req(vec![
            (
                Role::Assistant,
                json!([
                {"type": "tool_use", "id": "a", "name": "t1", "input": {}},
                {"type": "tool_use", "id": "b", "name": "t2", "input": {}}]),
            ),
            (
                Role::User,
                json!([
                {"type": "text", "text": "and then"},
                {"type": "tool_result", "tool_use_id": "a", "content": "ra"},
                {"type": "tool_result", "tool_use_id": "b", "content": "rb"}]),
            ),
        ]);
        let m = msgs(&r, true);
        assert_eq!(
            m[1],
            json!({"role": "tool", "tool_call_id": "a", "content": "ra"})
        );
        assert_eq!(
            m[2],
            json!({"role": "tool", "tool_call_id": "b", "content": "rb"})
        );
        assert_eq!(m[3], json!({"role": "user", "content": "and then"}));
        assert_eq!(m.len(), 4);
    }

    #[test]
    fn a_run_of_single_result_messages_keeps_every_tool_message_together() {
        let tr = |id: &str| {
            json!([{"type": "tool_result", "tool_use_id": id, "content": [
            {"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}]}])
        };
        let r = req(vec![
            (
                Role::Assistant,
                json!([
                {"type": "tool_use", "id": "a", "name": "t1", "input": {}},
                {"type": "tool_use", "id": "b", "name": "t1", "input": {}}]),
            ),
            (Role::User, tr("a")),
            (Role::User, tr("b")),
        ]);
        let roles: Vec<String> = msgs(&r, true)
            .iter()
            .map(|m| m["role"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(roles, ["assistant", "tool", "tool", "user"]);
    }

    #[test]
    fn an_image_in_a_tool_result_adds_one_following_user_message_only_with_images() {
        let r = req(vec![(
            Role::User,
            json!([{"type": "tool_result", "tool_use_id": "c1", "content": [
                {"type": "text", "text": "chart:"}, {"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"}]}]),
        )]);
        let with = msgs(&r, true);
        assert_eq!(with.len(), 2);
        assert_eq!(
            with[0],
            json!({"role": "tool", "tool_call_id": "c1", "content": "chart:\n[image attached in the next message]"})
        );
        assert_eq!(
            with[1],
            json!({"role": "user", "content": [
                {"type": "text", "text": "[image from tool call c1]"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}}]})
        );
        let without = msgs(&r, false);
        assert_eq!(
            without,
            vec![
                json!({"role": "tool", "tool_call_id": "c1", "content": "chart:\n[image omitted]"})
            ]
        );
    }

    #[test]
    fn thinking_blocks_are_dropped_and_an_empty_assistant_is_skipped() {
        let r = req(vec![
            (Role::User, json!("q")),
            (
                Role::Assistant,
                json!([{"type": "thinking", "thinking": "x", "signature": "s"}, {"type": "redacted_thinking", "data": "d"}]),
            ),
            (Role::User, json!("q2")),
            (
                Role::Assistant,
                json!([{"type": "tool_use", "id": "c", "name": "t", "input": {}}]),
            ),
        ]);
        let m = msgs(&r, true);
        assert_eq!(m.len(), 3);
        assert_eq!(m[1]["role"], "user");
        assert_eq!(
            m[2],
            json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "c", "type": "function", "function": {"name": "t", "arguments": "{}"}}]})
        );
    }

    #[test]
    fn tool_names_with_a_slash_round_trip_and_clashes_get_a_suffix() {
        let tools = vec![
            tool("kubeclaw/a"),
            tool("kubeclaw_a"),
            tool("kubeclaw a"),
            tool("ok-name"),
            tool(&"x/".repeat(60)),
        ];
        let map = NameMap::build(&tools, ["history/only"]);
        let mut wire = HashSet::new();
        for t in tools
            .iter()
            .map(|t| t.name.as_str())
            .chain(["history/only"])
        {
            let w = map.encode(t);
            assert!(is_valid_model_tool_name(&w), "{w} must be valid");
            assert!(wire.insert(w.clone()), "{w} must be unique");
            assert_eq!(map.decode(&w), t, "round trip of {t}");
        }
        assert_eq!(
            map.encode("kubeclaw_a"),
            "kubeclaw_a",
            "a valid name keeps its spelling"
        );
        assert_eq!(map.encode("kubeclaw/a"), "kubeclaw_a_2");
        assert_eq!(map.encode("ok-name"), "ok-name");
        assert_eq!(map.encode(&"x/".repeat(60)).len(), 64);
        assert_eq!(map.decode("never_seen"), "never_seen");
    }

    #[test]
    fn a_clash_on_a_full_length_name_keeps_the_suffixed_name_within_64() {
        let long = "a".repeat(64);
        let tools = vec![tool(&long), tool(&format!("{long}/"))];
        let map = NameMap::build(&tools, []);
        let w = map.encode(&format!("{long}/"));
        assert!(is_valid_model_tool_name(&w) && w.ends_with("_2"), "{w}");
        assert_eq!(map.decode(&w), format!("{long}/"));
    }

    #[test]
    fn max_completion_tokens_replaces_max_tokens() {
        let r = req(vec![(Role::User, json!("q"))]);
        let body = build_request(&r, true, TokensField::MaxCompletionTokens)
            .unwrap()
            .0;
        assert_eq!(body["max_completion_tokens"], 256);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn tools_are_omitted_when_empty() {
        assert!(mapped(&req(vec![(Role::User, json!("q"))]), true)
            .get("tools")
            .is_none());
    }

    #[test]
    fn a_thinking_budget_is_not_sent() {
        let mut r = req(vec![(Role::User, json!("q"))]);
        r.thinking_budget = Some(1000);
        assert!(mapped(&r, true).get("thinking").is_none());
    }

    // ---- decoder ------------------------------------------------------------------------------------------------------

    fn data(v: Value) -> String {
        format!("data: {v}\n\n")
    }

    fn delta(d: Value, finish: Option<&str>) -> String {
        data(json!({"choices": [{"index": 0, "delta": d, "finish_reason": finish}]}))
    }

    async fn run_with(chunks: Vec<String>, names: NameMap) -> Vec<anyhow::Result<StreamEvent>> {
        let items: Vec<reqwest::Result<bytes::Bytes>> = chunks
            .into_iter()
            .map(|c| Ok(bytes::Bytes::from(c)))
            .collect();
        sse_to_events(futures::stream::iter(items), names)
            .collect()
            .await
    }

    async fn run(chunks: Vec<String>) -> Vec<anyhow::Result<StreamEvent>> {
        run_with(chunks, NameMap::default()).await
    }

    fn ok(events: Vec<anyhow::Result<StreamEvent>>) -> Vec<StreamEvent> {
        events
            .into_iter()
            .map(|e| e.expect("no stream error"))
            .collect()
    }

    fn end(reason: &str) -> StreamEvent {
        StreamEvent::End {
            stop_reason: reason.into(),
        }
    }

    #[tokio::test]
    async fn text_deltas() {
        let events = ok(run(vec![
            delta(json!({"role": "assistant", "content": ""}), None),
            delta(json!({"content": "Hel"}), None),
            delta(json!({"content": "lo"}), None),
            delta(json!({}), Some("stop")),
            "data: [DONE]\n\n".into(),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".into()),
                StreamEvent::TextDelta("lo".into()),
                end("end_turn")
            ]
        );
    }

    #[tokio::test]
    async fn a_fragmented_tool_call_is_one_event() {
        let names = NameMap::build(&[tool("kubeclaw/list_schedules")], []);
        let events = ok(run_with(
            vec![
                delta(json!({"tool_calls": [{"index": 0, "id": "call_1", "function": {"name": "kubeclaw_list_schedules", "arguments": ""}}]}), None),
                delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "{\"a\":"}}]}), None),
                delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}), None),
                delta(json!({}), Some("tool_calls")),
            ],
            names,
        )
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "call_1".into(),
                    name: "kubeclaw/list_schedules".into(),
                    arguments: json!({"a": 1})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn two_parallel_calls_come_out_in_index_order() {
        let events = ok(run(vec![
            delta(
                json!({"tool_calls": [
                {"index": 1, "id": "c2", "function": {"name": "b", "arguments": "{\"k\":2}"}},
                {"index": 0, "id": "c1", "function": {"name": "a", "arguments": "{\"k\":1}"}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "a".into(),
                    arguments: json!({"k": 1})
                },
                StreamEvent::ToolCall {
                    id: "c2".into(),
                    name: "b".into(),
                    arguments: json!({"k": 2})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn a_call_without_arguments_parses_as_an_empty_object() {
        let events = ok(run(vec![
            delta(
                json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "t"}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events[0],
            StreamEvent::ToolCall {
                id: "c".into(),
                name: "t".into(),
                arguments: json!({})
            }
        );
    }

    #[tokio::test]
    async fn finish_reason_table() {
        for (finish, want) in [
            ("stop", "end_turn"),
            ("tool_calls", "tool_use"),
            ("function_call", "tool_use"),
            ("length", "max_tokens"),
            ("content_filter", "content_filter"),
        ] {
            let events = ok(run(vec![delta(json!({}), Some(finish))]).await);
            assert_eq!(events, vec![end(want)], "{finish}");
        }
    }

    #[tokio::test]
    async fn usage_after_the_end_with_and_without_cached_tokens() {
        let usage = |u: Value| data(json!({"choices": [], "usage": u}));
        let events = ok(run(vec![
            delta(json!({"content": "x"}), None),
            delta(json!({}), Some("stop")),
            usage(json!({"prompt_tokens": 100, "completion_tokens": 7, "prompt_tokens_details": {"cached_tokens": 40}})),
        ])
        .await);
        assert_eq!(
            events[1..],
            [
                end("end_turn"),
                StreamEvent::Usage {
                    input_tokens: 100,
                    uncached_input_tokens: 60,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 40,
                    output_tokens: Some(7)
                },
            ]
        );
        let events = ok(run(vec![
            delta(json!({}), Some("stop")),
            usage(json!({"prompt_tokens": 9, "completion_tokens": 0})),
        ])
        .await);
        assert_eq!(events[1], StreamEvent::usage(9, Some(0)));
    }

    #[tokio::test]
    async fn a_missing_or_malformed_usage_yields_no_usage_event() {
        for u in [
            json!(null),
            json!({}),
            json!({"completion_tokens": 3}),
            json!({"prompt_tokens": -1}),
            json!({"prompt_tokens": 1.5}),
            json!({"prompt_tokens": "9"}),
        ] {
            let events = ok(run(vec![
                delta(json!({}), Some("stop")),
                data(json!({"choices": [], "usage": u})),
            ])
            .await);
            assert_eq!(events, vec![end("end_turn")], "{u}");
        }
    }

    #[tokio::test]
    async fn done_without_finish_reason_ends_quietly_and_drops_calls() {
        let events = ok(run(vec![
            delta(json!({"content": "partial"}), None),
            delta(json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "t", "arguments": "{}"}}]}), None),
            "data: [DONE]\n\n".into(),
        ])
        .await);
        assert_eq!(events, vec![StreamEvent::TextDelta("partial".into())]);
    }

    #[tokio::test]
    async fn eof_without_done_ends_quietly() {
        let events = ok(run(vec![
            delta(json!({"content": "hi"}), None),
            "data: {\"choices\":[{\"delta\":{\"con".into(),
        ])
        .await);
        assert_eq!(events, vec![StreamEvent::TextDelta("hi".into())]);
    }

    #[tokio::test]
    async fn crlf_framing() {
        let crlf = |s: String| s.replace('\n', "\r\n");
        let c1 = crlf(delta(json!({"content": "a"}), None));
        // The CR and LF of one line ending arrive in different chunks.
        let (head, tail) = c1.split_at(c1.len() - 3);
        let events = ok(run(vec![
            head.to_string(),
            tail.to_string(),
            crlf(delta(json!({}), Some("stop"))),
        ])
        .await);
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("a".into()), end("end_turn")]
        );
    }

    #[tokio::test]
    async fn a_multibyte_character_split_across_chunks_survives() {
        let line = delta(json!({"content": "h\u{e9}llo \u{1f600}"}), None);
        let bytes = line.into_bytes();
        let at = bytes.iter().position(|b| *b == 0xC3).unwrap() + 1;
        let items: Vec<reqwest::Result<bytes::Bytes>> = vec![
            Ok(bytes::Bytes::copy_from_slice(&bytes[..at])),
            Ok(bytes::Bytes::copy_from_slice(&bytes[at..])),
        ];
        let events = ok(
            sse_to_events(futures::stream::iter(items), NameMap::default())
                .collect()
                .await,
        );
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("h\u{e9}llo \u{1f600}".into())]
        );
    }

    #[tokio::test]
    async fn unparseable_arguments_error_with_stop_and_are_dropped_with_length() {
        let chunks = |finish: &str| {
            vec![
                delta(
                    json!({"tool_calls": [{"index": 0, "id": "c", "function": {"name": "t", "arguments": "{\"cut\":"}}]}),
                    None,
                ),
                delta(json!({}), Some(finish)),
            ]
        };
        let events = run(chunks("stop")).await;
        let err = events.last().unwrap().as_ref().unwrap_err();
        assert!(err.downcast_ref::<ToolArgsNotJson>().is_some(), "{err}");
        assert!(events
            .iter()
            .all(|e| !matches!(e, Ok(StreamEvent::ToolCall { .. }))));
        assert_eq!(ok(run(chunks("length")).await), vec![end("max_tokens")]);
    }

    fn call_ids(events: &[StreamEvent]) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    fn one_idless_call() -> Vec<String> {
        vec![
            delta(
                json!({"tool_calls": [{"index": 0, "function": {"name": "a", "arguments": "{}"}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ]
    }

    #[tokio::test]
    async fn synthesised_ids_differ_between_responses_and_never_equal_a_real_id() {
        let a = call_ids(&ok(run(one_idless_call()).await));
        let b = call_ids(&ok(run(one_idless_call()).await));
        assert_ne!(a, b);
        let mut st = ChatState {
            nonce: "n".into(),
            ..ChatState::default()
        };
        accumulate_tool_calls(
            &json!([
                {"index": 0, "function": {"name": "a", "arguments": "{}"}},
                {"index": 1, "id": "call_n_0", "function": {"name": "b", "arguments": "{}"}}
            ]),
            &mut st,
        );
        let ids = call_ids(&finish_events("tool_calls", &mut st, &NameMap::default()).unwrap());
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
    }

    #[tokio::test]
    async fn without_an_index_an_id_continues_any_matching_call() {
        let events = ok(run(vec![
            delta(json!({"tool_calls": [{"id": "c1", "function": {"name": "a", "arguments": "{\"x\""}}]}), None),
            delta(json!({"tool_calls": [{"id": "c2", "function": {"name": "b", "arguments": "{}"}}]}), None),
            delta(json!({"tool_calls": [{"id": "c1", "function": {"arguments": ":1}"}}]}), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        let calls: Vec<(String, Value)> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall { id, arguments, .. } => {
                    Some((id.clone(), arguments.clone()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            vec![("c1".into(), json!({"x": 1})), ("c2".into(), json!({}))]
        );
    }

    #[tokio::test]
    async fn without_an_index_a_late_id_is_adopted_by_an_id_less_latest_call() {
        let events = ok(run(vec![
            delta(
                json!({"tool_calls": [{"function": {"name": "a", "arguments": "{"}}]}),
                None,
            ),
            delta(
                json!({"tool_calls": [{"id": "late", "function": {"arguments": "}"}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(call_ids(&events), vec!["late".to_string()]);
    }

    #[tokio::test]
    async fn without_an_index_a_named_fragment_with_an_id_is_a_new_call_not_a_late_id() {
        let events = ok(run(vec![
            delta(
                json!({"tool_calls": [{"function": {"name": "a", "arguments": "{}"}}]}),
                None,
            ),
            delta(
                json!({"tool_calls": [{"id": "b1", "function": {"name": "b", "arguments": "{}"}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        let ids = call_ids(&events);
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(ids[1], "b1");
        assert!(ids[0].starts_with("call_"), "{ids:?}");
    }

    #[tokio::test]
    async fn a_missing_id_is_synthesised_per_stream_and_an_empty_name_is_an_error() {
        let events = ok(run(vec![
            delta(json!({"tool_calls": [{"index": 0, "function": {"name": "a", "arguments": "{}"}}, {"index": 2, "id": "real", "function": {"name": "b", "arguments": ""}}]}), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        let ids: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[1], "real");
        let rest = ids[0].strip_prefix("call_").unwrap();
        let (nonce, index) = rest.split_once('_').unwrap();
        assert_eq!((nonce.len(), index), (12, "0"));

        let chunks = |finish: &str| {
            vec![
                delta(
                    json!({"tool_calls": [{"index": 0, "id": "c", "function": {"arguments": "{}"}}]}),
                    None,
                ),
                delta(json!({}), Some(finish)),
            ]
        };
        let events = run(chunks("tool_calls")).await;
        let err = events.last().unwrap().as_ref().unwrap_err();
        assert!(err.downcast_ref::<ToolArgsNotJson>().is_some(), "{err}");
        assert_eq!(ok(run(chunks("length")).await), vec![end("max_tokens")]);
    }

    #[tokio::test]
    async fn without_an_index_a_new_non_empty_id_starts_a_new_call() {
        let events = ok(run(vec![
            delta(json!({"tool_calls": [{"id": "c1", "function": {"name": "a", "arguments": "{\"x\":"}}]}), None),
            delta(json!({"tool_calls": [{"function": {"arguments": "1}"}}]}), None),
            delta(json!({"tool_calls": [{"id": "c1", "function": {"arguments": ""}}]}), None),
            delta(json!({"tool_calls": [{"id": "c2", "function": {"name": "b", "arguments": "{}"}}]}), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "a".into(),
                    arguments: json!({"x": 1})
                },
                StreamEvent::ToolCall {
                    id: "c2".into(),
                    name: "b".into(),
                    arguments: json!({})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn a_last_block_without_a_trailing_blank_line_is_decoded() {
        let last = format!(
            "data: {}",
            json!({"choices": [{"index": 0, "delta": {"content": "tail"}, "finish_reason": "stop"}]})
        );
        let events = ok(run(vec![delta(json!({"content": "head"}), None), last]).await);
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("head".into()),
                StreamEvent::TextDelta("tail".into()),
                end("end_turn")
            ]
        );
    }

    #[tokio::test]
    async fn unknown_members_are_ignored() {
        let events = ok(run(vec![
            ": keep-alive\n\n".into(),
            "event: ping\n\n".into(),
            data(json!({"id": "z", "object": "chat.completion.chunk", "weird": [1, 2]})),
            delta(json!({"role": "assistant", "reasoning": "r", "reasoning_content": "r", "refusal": null, "content": "ok"}), None),
            delta(json!({}), Some("stop")),
        ])
        .await);
        assert_eq!(
            events,
            vec![StreamEvent::TextDelta("ok".into()), end("end_turn")]
        );
    }

    fn failure_of(e: &anyhow::Error) -> Option<crate::llm::common::RequestFailure> {
        e.downcast_ref::<LlmRequestError>().map(|r| r.failure)
    }

    #[tokio::test]
    async fn an_error_chunk_is_a_typed_stream_error_by_class() {
        use crate::llm::common::RequestFailure::Status;
        let cases = [
            (
                json!({"message": "busy", "type": "server_error", "code": 503}),
                Some(Status(503)),
            ),
            (
                json!({"message": "busy", "code": "overloaded"}),
                Some(Status(529)),
            ),
            (
                json!({"message": "slow down", "type": "rate_limit_error"}),
                Some(Status(429)),
            ),
            (
                json!({"message": "bad", "type": "invalid_request_error", "code": 400}),
                None,
            ),
        ];
        for (error, want) in cases {
            let events = run(vec![
                data(json!({"error": error})),
                delta(json!({"content": "never"}), None),
            ])
            .await;
            assert_eq!(events.len(), 1, "the stream stops at the error: {error}");
            let e = events[0].as_ref().unwrap_err();
            assert_eq!(failure_of(e), want, "{error}");
            assert!(e.to_string().contains("stream error"), "{e}");
        }
        // a string error
        let events = run(vec![data(json!({"error": "boom"}))]).await;
        let e = events[0].as_ref().unwrap_err();
        assert_eq!(
            (failure_of(e), e.to_string().contains("boom")),
            (None, true)
        );
    }

    #[tokio::test]
    async fn empty_error_placeholders_are_not_errors() {
        for placeholder in [json!(null), json!({}), json!("")] {
            let events = ok(run(vec![
                data(json!({"error": placeholder, "choices": [{"index": 0, "delta": {"content": "hi"}}]})),
                delta(json!({}), Some("stop")),
            ])
            .await);
            assert_eq!(
                events,
                vec![StreamEvent::TextDelta("hi".into()), end("end_turn")]
            );
        }
    }

    #[tokio::test]
    async fn an_error_chunk_after_text_surfaces_after_that_text() {
        let events = run(vec![
            delta(json!({"content": "part"}), None),
            data(json!({"error": {"type": "server_error", "message": "x"}})),
        ])
        .await;
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], Ok(StreamEvent::TextDelta(t)) if t == "part"));
        assert!(events[1].is_err());
    }

    #[tokio::test]
    async fn arguments_sent_as_a_json_object_are_serialised() {
        let events = ok(run(vec![
            delta(
                json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "a", "arguments": {"x": 1}}}]}),
                None,
            ),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "a".into(),
                    arguments: json!({"x": 1})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn a_new_id_at_an_existing_index_starts_a_new_call() {
        // every parallel call numbered 0, each with its own id; the argument fragments follow their call
        let events = ok(run(vec![
            delta(json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "a", "arguments": "{\"p\":"}}]}), None),
            delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}), None),
            delta(json!({"tool_calls": [{"index": 0, "id": "c2", "function": {"name": "b", "arguments": "{\"q\":"}}]}), None),
            delta(json!({"tool_calls": [{"index": 0, "function": {"arguments": "2}"}}]}), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "a".into(),
                    arguments: json!({"p": 1})
                },
                StreamEvent::ToolCall {
                    id: "c2".into(),
                    name: "b".into(),
                    arguments: json!({"q": 2})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn the_same_id_repeated_at_its_index_stays_one_call() {
        let events = ok(run(vec![
            delta(json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "a", "arguments": "{\"p\":"}}]}), None),
            delta(json!({"tool_calls": [{"index": 0, "id": "c1", "function": {"arguments": "1}"}}]}), None),
            delta(json!({}), Some("tool_calls")),
        ])
        .await);
        assert_eq!(
            events,
            vec![
                StreamEvent::ToolCall {
                    id: "c1".into(),
                    name: "a".into(),
                    arguments: json!({"p": 1})
                },
                end("tool_use"),
            ]
        );
    }

    #[tokio::test]
    async fn the_buffer_cap_errors() {
        let big = format!(
            "data: {}",
            "x".repeat(super::super::common::MAX_SSE_BUFFER_BYTES + 1)
        );
        let events = run(vec![big]).await;
        assert!(events
            .last()
            .unwrap()
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("SSE buffer exceeded"));
    }

    #[tokio::test]
    async fn a_non_json_chunk_is_a_stream_error() {
        let events = run(vec![
            "data: not json\n\n".into(),
            delta(json!({"content": "never"}), None),
        ])
        .await;
        assert_eq!(events.len(), 1);
        assert!(events[0].is_err());
    }
}

#[cfg(test)]
mod broker_tests {
    use super::*;
    use crate::llm::common::{RequestFailure, MAX_RETRIES};
    use futures::StreamExt;
    use kubeclaw_broker::KeyRing;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const OK_BODY: &str = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );

    fn request() -> CompletionRequest {
        CompletionRequest {
            model: "gpt-test".to_string(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                content: json!("hi"),
            }],
            tools: vec![],
            max_tokens: 100,
            thinking_budget: None,
        }
    }

    fn provider(server: &MockServer, ring: &KeyRing) -> OpenAiChatProvider {
        OpenAiChatProvider::new(
            server.uri(),
            "openai",
            "/v1/chat/completions",
            true,
            TokensField::MaxTokens,
        )
        .with_keyring(ring.clone())
    }

    fn ok_mock(p: &str) -> Mock {
        Mock::given(method("POST"))
            .and(path(p.to_string()))
            .respond_with(ResponseTemplate::new(200).set_body_raw(OK_BODY, "text/event-stream"))
    }

    async fn drain(p: &OpenAiChatProvider) -> Vec<StreamEvent> {
        let mut stream = p
            .complete(request())
            .await
            .expect("complete should succeed");
        let mut out = Vec::new();
        while let Some(e) = stream.next().await {
            out.push(e.unwrap());
        }
        out
    }

    #[tokio::test]
    async fn the_request_goes_to_entry_and_path_with_a_token_naming_the_entry() {
        let server = MockServer::start().await;
        ok_mock("/openai/v1/chat/completions").mount(&server).await;
        let ring = KeyRing::generate("k1");
        let p = provider(&server, &ring);
        assert_eq!(
            p.provider_label(),
            "openai",
            "the label defaults to the entry id"
        );
        assert_eq!(p.with_provider_name("named").provider_label(), "named");
        let events = drain(&provider(&server, &ring)).await;
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("hi".into()),
                StreamEvent::End {
                    stop_reason: "end_turn".into()
                }
            ]
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let token = requests[0]
            .headers
            .get(kubeclaw_proto::TOKEN_HEADER)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            ring.verify(token).unwrap().creds,
            vec!["openai".to_string()]
        );
        let sent: Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(sent["model"], "gpt-test");
        assert_eq!(sent["stream"], true);
    }

    #[tokio::test]
    async fn an_azure_style_path_with_a_query_reaches_the_server() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/azure/openai/deployments/d1/chat/completions"))
            .and(query_param("api-version", "2024-06-01"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(OK_BODY, "text/event-stream"))
            .mount(&server)
            .await;
        let ring = KeyRing::generate("k1");
        let p = OpenAiChatProvider::new(
            server.uri(),
            "azure",
            "/openai/deployments/d1/chat/completions?api-version=2024-06-01",
            true,
            TokensField::MaxTokens,
        )
        .with_keyring(ring);
        assert_eq!(drain(&p).await.len(), 2);
    }

    #[tokio::test]
    async fn status_429_500_and_502_are_retried_then_succeed() {
        for status in [429u16, 500, 502] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/openai/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(status))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            ok_mock("/openai/v1/chat/completions").mount(&server).await;
            let ring = KeyRing::generate("k1");
            assert_eq!(drain(&provider(&server, &ring)).await.len(), 2, "{status}");
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                2,
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_503_exhausts_after_four_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let ring = KeyRing::generate("k1");
        let err = match provider(&server, &ring).complete(request()).await {
            Ok(_) => panic!("must fail"),
            Err(e) => e,
        };
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            (MAX_RETRIES + 1) as usize
        );
        assert_eq!(
            err.downcast_ref::<LlmRequestError>().unwrap().failure,
            RequestFailure::Status(503)
        );
    }

    #[tokio::test]
    async fn a_400_is_not_retried_and_is_status_400() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let ring = KeyRing::generate("k1");
        let err = match provider(&server, &ring).complete(request()).await {
            Ok(_) => panic!("must fail"),
            Err(e) => e,
        };
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        assert_eq!(
            err.downcast_ref::<LlmRequestError>().unwrap().failure,
            RequestFailure::Status(400)
        );
    }

    #[tokio::test]
    async fn no_api_key_ever_leaves_this_process() {
        const CANARY: &str = "sk-canary-should-never-appear-anywhere";
        std::env::set_var("OPENAI_API_KEY", CANARY);
        let server = MockServer::start().await;
        ok_mock("/openai/v1/chat/completions").mount(&server).await;
        let ring = KeyRing::generate("k1");
        drain(&provider(&server, &ring)).await;
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];
        assert!(
            !String::from_utf8_lossy(&sent.body).contains(CANARY),
            "the canary API key leaked into the request body"
        );
        for (name, value) in sent.headers.iter() {
            assert!(
                !value.to_str().unwrap_or("").contains(CANARY),
                "the canary API key leaked into header {name}"
            );
        }
        assert!(
            !sent.url.as_str().contains(CANARY),
            "the canary API key leaked into the URL"
        );
        // Positive control: the capability token DOES reach the broker.
        assert!(sent.headers.get(kubeclaw_proto::TOKEN_HEADER).is_some());
        std::env::remove_var("OPENAI_API_KEY");
    }

    #[tokio::test]
    async fn complete_fails_closed_without_a_keyring() {
        let p = OpenAiChatProvider::new(
            "http://unused.invalid".into(),
            "openai",
            "/v1/chat/completions",
            true,
            TokensField::MaxTokens,
        );
        let err = match p.complete(request()).await {
            Ok(_) => panic!("complete() must fail without with_keyring()"),
            Err(e) => e,
        };
        assert!(err
            .to_string()
            .contains("OpenAiChatProvider::complete called before with_keyring()"));
    }

    #[tokio::test]
    async fn a_non_json_chunk_is_a_stream_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("data: <html>oops</html>\n\n", "text/event-stream"),
            )
            .mount(&server)
            .await;
        let ring = KeyRing::generate("k1");
        let mut stream = provider(&server, &ring).complete(request()).await.unwrap();
        assert!(stream.next().await.unwrap().is_err());
    }

    #[test]
    fn capabilities_follow_the_constructor() {
        let p =
            OpenAiChatProvider::new("http://x".into(), "e", "/p", false, TokensField::MaxTokens);
        assert!(!p.supports_images());
        assert!(!p.supports_document("application/pdf"));
        assert!(OpenAiChatProvider::new(
            "http://x".into(),
            "e",
            "/p",
            true,
            TokensField::MaxTokens
        )
        .supports_images());
    }
}
