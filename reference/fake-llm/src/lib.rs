//! fake-llm: an HTTP stand-in for Anthropic's Messages API (`POST /v1/messages`),
//! speaking the same wire shape a real `AnthropicProvider` talks to through the
//! broker. It has no model behind it — replies are decided by simple, documented
//! rules on the conversation content (see this crate's module docs in the plan),
//! so an e2e test can script a turn deterministically without a provider key.
//! This is the fake LLM deferred from M1 §11 to M2a.

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::sse::{Event, Sse},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures::stream::{self, BoxStream};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
pub struct AppState {
    /// The most recently received request's headers, exposed via
    /// `GET /debug/headers` so an e2e test can confirm the broker actually
    /// stamped a credential onto this request before it arrived here — the
    /// same "observe what really happened" style as e2e/tests/egress.rs's
    /// echo-upstream `/headers` check.
    last_headers: Arc<Mutex<Vec<(String, String)>>>,
}

#[derive(Deserialize)]
pub struct WireMessage {
    #[allow(dead_code)]
    pub role: String,
    pub content: Value,
}

#[derive(Deserialize)]
pub struct MessagesRequest {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub stream: bool,
    pub messages: Vec<WireMessage>,
}

/// Extracts the human-readable text from an Anthropic-shaped `content` field
/// — either a bare string, or an array of content blocks in which case the
/// first `type: "text"` block wins.
pub fn extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

/// True if any message in the conversation carries a `tool_result` content
/// block — the signal that this call is a follow-up after a tool ran, not
/// the turn's opening call.
pub fn contains_tool_result(messages: &[WireMessage]) -> bool {
    messages.iter().any(|m| match &m.content {
        Value::Array(blocks) => blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")),
        _ => false,
    })
}

/// The first `tool_result` block's own content, for rule 1's summary. Falls
/// back to an empty string on an unexpected shape — that produces an
/// obviously-wrong-looking reply rather than a panic, which matters because
/// this function runs on the request path of a process the e2e test depends
/// on staying up.
fn first_tool_result_text(messages: &[WireMessage]) -> String {
    for m in messages {
        if let Value::Array(blocks) = &m.content {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    return match b.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                }
            }
        }
    }
    String::new()
}

#[derive(Debug, Clone, PartialEq)]
pub enum ScriptedReply {
    Text(String),
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
}

const TOOL_TRIGGER_PREFIX: &str = "CALL_TOOL:";

/// The three scripting rules documented at the top of this file. Pure and
/// synchronous, so it is covered directly by unit tests with no HTTP or
/// async machinery in the way.
pub fn decide_reply(messages: &[WireMessage]) -> Result<ScriptedReply, String> {
    if contains_tool_result(messages) {
        return Ok(ScriptedReply::Text(format!(
            "tool result received: {}",
            first_tool_result_text(messages)
        )));
    }
    let last_text = messages
        .last()
        .map(|m| extract_text(&m.content))
        .unwrap_or_default();
    if let Some(rest) = last_text.strip_prefix(TOOL_TRIGGER_PREFIX) {
        let mut parts = rest.splitn(2, ':');
        let name = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| {
            format!("malformed {TOOL_TRIGGER_PREFIX} directive, missing tool name: {rest:?}")
        })?;
        let args_json = parts.next().ok_or_else(|| {
            format!("malformed {TOOL_TRIGGER_PREFIX} directive, missing JSON arguments: {rest:?}")
        })?;
        let input: Value = serde_json::from_str(args_json).map_err(|e| {
            format!("{TOOL_TRIGGER_PREFIX} arguments are not valid JSON: {args_json:?}: {e}")
        })?;
        return Ok(ScriptedReply::ToolUse {
            id: "toolu_fake_01".to_string(),
            name: name.to_string(),
            input,
        });
    }
    Ok(ScriptedReply::Text(format!("echo: {last_text}")))
}

fn content_block(reply: &ScriptedReply) -> Value {
    match reply {
        ScriptedReply::Text(t) => json!({ "type": "text", "text": t }),
        ScriptedReply::ToolUse { id, name, input } => {
            json!({ "type": "tool_use", "id": id, "name": name, "input": input })
        }
    }
}

fn stop_reason(reply: &ScriptedReply) -> &'static str {
    match reply {
        ScriptedReply::Text(_) => "end_turn",
        ScriptedReply::ToolUse { .. } => "tool_use",
    }
}

fn non_streaming_body(model: &str, reply: &ScriptedReply, input_tokens: u32) -> Value {
    json!({
        "id": "msg_fake_001",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [content_block(reply)],
        "stop_reason": stop_reason(reply),
        "stop_sequence": Value::Null,
        "usage": { "input_tokens": input_tokens, "output_tokens": 1 },
    })
}

/// Builds the full SSE event sequence for a streamed reply. The whole reply
/// is known upfront (there is no real model generating tokens), so this
/// emits it as one content_block_delta rather than faking token-by-token
/// latency nobody needs.
fn streaming_events(model: &str, reply: &ScriptedReply, input_tokens: u32) -> Vec<Event> {
    let mut events = Vec::new();
    let mut push = |name: &'static str, data: Value| {
        events.push(Event::default().event(name).data(data.to_string()));
    };
    push(
        "message_start",
        json!({
            "type": "message_start",
            "message": {
                "id": "msg_fake_001", "type": "message", "role": "assistant",
                "model": model, "content": [], "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": { "input_tokens": input_tokens, "output_tokens": 0 },
            }
        }),
    );
    match reply {
        ScriptedReply::Text(t) => {
            push(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" } }),
            );
            push(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0,
                        "delta": { "type": "text_delta", "text": t } }),
            );
        }
        ScriptedReply::ToolUse { id, name, input } => {
            push(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "tool_use", "id": id, "name": name, "input": {} } }),
            );
            push(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0,
                        "delta": { "type": "input_json_delta", "partial_json": input.to_string() } }),
            );
        }
    }
    push(
        "content_block_stop",
        json!({ "type": "content_block_stop", "index": 0 }),
    );
    push(
        "message_delta",
        json!({ "type": "message_delta",
                "delta": { "stop_reason": stop_reason(reply), "stop_sequence": Value::Null },
                "usage": { "output_tokens": 1 } }),
    );
    push("message_stop", json!({ "type": "message_stop" }));
    events
}

type EventStream = BoxStream<'static, Result<Event, Infallible>>;

async fn healthz() -> &'static str {
    "ok"
}

async fn debug_headers(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "headers": state.last_headers.lock().unwrap().clone() }))
}

async fn messages(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<MessagesRequest>,
) -> Response {
    *state.last_headers.lock().unwrap() = headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_string(),
                v.to_str().unwrap_or("<non-utf8>").to_string(),
            )
        })
        .collect();

    let model = req.model.clone().unwrap_or_else(|| "fake-llm".to_string());
    let input_tokens = req.messages.len() as u32;
    let reply = match decide_reply(&req.messages) {
        Ok(r) => r,
        Err(msg) => return (StatusCode::BAD_REQUEST, msg).into_response(),
    };

    if req.stream {
        let events = streaming_events(&model, &reply, input_tokens);
        let stream: EventStream = Box::pin(stream::iter(events.into_iter().map(Ok)));
        Sse::new(stream).into_response()
    } else {
        Json(non_streaming_body(&model, &reply, input_tokens)).into_response()
    }
}

pub fn app() -> Router {
    Router::new()
        .route("/v1/messages", post(messages))
        .route("/healthz", get(healthz))
        .route("/debug/headers", get(debug_headers))
        .with_state(AppState::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: Value) -> WireMessage {
        WireMessage {
            role: role.to_string(),
            content,
        }
    }

    #[test]
    fn plain_message_echoes() {
        let messages = vec![msg("user", json!("hello there"))];
        assert_eq!(
            decide_reply(&messages).unwrap(),
            ScriptedReply::Text("echo: hello there".into())
        );
    }

    #[test]
    fn call_tool_directive_produces_tool_use() {
        let messages = vec![msg("user", json!("CALL_TOOL:http_get:{\"path\":\"/get\"}"))];
        assert_eq!(
            decide_reply(&messages).unwrap(),
            ScriptedReply::ToolUse {
                id: "toolu_fake_01".into(),
                name: "http_get".into(),
                input: json!({"path": "/get"}),
            }
        );
    }

    #[test]
    fn malformed_call_tool_directive_is_an_error_not_a_silent_echo() {
        // Missing the ':<json>' half entirely -- a fixture bug, not a valid
        // trigger. Must fail loudly (rule 2), never fall through to rule 3's
        // echo, which would make a broken test fixture look like a pass.
        let messages = vec![msg("user", json!("CALL_TOOL:onlyname"))];
        assert!(decide_reply(&messages).is_err());
    }

    #[test]
    fn tool_result_in_history_produces_final_text() {
        let messages = vec![
            msg("user", json!("CALL_TOOL:http_get:{}")),
            msg(
                "assistant",
                json!([{"type":"tool_use","id":"toolu_fake_01","name":"http_get","input":{}}]),
            ),
            msg(
                "user",
                json!([{"type":"tool_result","tool_use_id":"toolu_fake_01","content":"200 ok"}]),
            ),
        ];
        assert_eq!(
            decide_reply(&messages).unwrap(),
            ScriptedReply::Text("tool result received: 200 ok".into())
        );
    }

    #[test]
    fn extract_text_prefers_first_text_block_in_an_array() {
        let content = json!([{"type":"tool_use","id":"x"},{"type":"text","text":"hi"}]);
        assert_eq!(extract_text(&content), "hi");
    }
}
