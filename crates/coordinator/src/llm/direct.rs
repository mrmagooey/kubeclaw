//! The "model" of a direct tool call (docs/specs/2026-12-05-v2-tool-call-api.md section 4).
//!
//! `POST /v1/tool-calls` runs one tool call with no model in between, yet through the SAME path as every other tool call: the call
//! is an API run of the reserved profile whose model is [`DIRECT_MODEL`]. [`DirectCallProvider`] answers that model in process:
//!
//! - the first request (the run's task is its only message) is answered with exactly the tool call the task names;
//! - a request that carries a tool result is answered with that result, as the run's final text (see [`DirectResult`]);
//! - anything else is answered with an error result and NEVER with a tool call, so nothing can make the tool run twice (a history
//!   the run compacted, a summarize request, a task that does not parse).
//!
//! Every other model is passed to the wrapped provider untouched. Nothing here reaches the network and no tokens are reported.
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use super::{CompletionRequest, CompletionStream, LlmProvider, Role, StreamEvent};

/// The model name of a direct tool call. Not a slug an operator's model list or route can carry (it has a `/`).
pub const DIRECT_MODEL: &str = "kubeclaw/direct-tool-call";
/// The `provider` label of the calls this provider answers itself.
pub const DIRECT_PROVIDER: &str = "kubeclaw";
/// The id of the one tool call of a direct run.
pub const DIRECT_TOOL_USE_ID: &str = "toolu_direct_01";
const UNAVAILABLE_TEXT: &str = "the tool's result is not available";

/// The task text of a direct tool call: what the run stores as its task and what this provider reads back.
pub fn direct_task(tool: &str, arguments: &Value) -> String {
    json!({"tool": tool, "arguments": arguments}).to_string()
}

/// The tool and arguments of a task written by [`direct_task`]; `None` for anything else.
pub fn parse_direct_task(task: &str) -> Option<(String, Value)> {
    let v: Value = serde_json::from_str(task).ok()?;
    let map = v.as_object()?;
    if map.len() != 2 {
        return None;
    }
    let tool = map.get("tool")?.as_str()?.to_string();
    let arguments = map.get("arguments")?;
    arguments.is_object().then(|| (tool, arguments.clone()))
}

/// The outcome of a direct tool call, as the run's final text (JSON, so the route can tell an error result from a result).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DirectResult {
    pub is_error: bool,
    pub text: String,
    /// The tool's text was longer than a run's report can carry and was cut (see [`MAX_RESULT_JSON_CHARS`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

/// The longest final text this provider writes, in characters. A run's report is cut at 16 000 characters
/// (`turn::agent::MAX_RESULT_CHARS`), and a cut JSON text would not parse, so the tool's text is shortened here first.
pub const MAX_RESULT_JSON_CHARS: usize = 15_000;

impl DirectResult {
    fn error(text: &str) -> DirectResult {
        DirectResult {
            is_error: true,
            text: text.to_string(),
            truncated: false,
        }
    }

    /// The final text: this result as JSON, with `text` shortened (and `truncated` set) until the JSON fits [`MAX_RESULT_JSON_CHARS`].
    fn to_final_text(&self) -> String {
        let mut out = self.clone();
        let mut keep = out.text.chars().count();
        loop {
            let json = serde_json::to_string(&out).unwrap_or_default();
            if json.chars().count() <= MAX_RESULT_JSON_CHARS || keep == 0 {
                return json;
            }
            // Escapes make the JSON longer than the text by an unknown factor: shrink by a tenth until it fits.
            keep = (keep * 9 / 10).min(MAX_RESULT_JSON_CHARS);
            out.text = self.text.chars().take(keep).collect();
            out.truncated = true;
        }
    }

    /// Reads a run's final text back. `None` when the text is not a direct result (a run that ended any other way: a timeout's or a
    /// cancellation's report).
    pub fn parse(final_text: &str) -> Option<DirectResult> {
        serde_json::from_str(final_text).ok()
    }
}

fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| p["type"] == "text")
            .filter_map(|p| p["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The last tool result in the request, if any.
fn last_tool_result(req: &CompletionRequest) -> Option<DirectResult> {
    req.messages.iter().rev().find_map(|m| {
        m.content
            .as_array()?
            .iter()
            .rev()
            .find(|b| b["type"] == "tool_result")
            .map(|b| DirectResult {
                is_error: b["is_error"].as_bool().unwrap_or(false),
                text: text_of(&b["content"]),
                truncated: false,
            })
    })
}

fn answer(req: &CompletionRequest) -> Vec<StreamEvent> {
    let served = StreamEvent::Served {
        model: DIRECT_MODEL.to_string(),
        provider: DIRECT_PROVIDER.to_string(),
    };
    // The call is issued only for the untouched first request: the task and nothing else.
    if let [only] = req.messages.as_slice() {
        if only.role == Role::User {
            if let Some((name, arguments)) = parse_direct_task(&text_of(&only.content)) {
                return vec![
                    served,
                    StreamEvent::ToolCall {
                        id: DIRECT_TOOL_USE_ID.to_string(),
                        name,
                        arguments,
                    },
                    StreamEvent::End {
                        stop_reason: "tool_use".to_string(),
                    },
                ];
            }
        }
    }
    let result = last_tool_result(req).unwrap_or_else(|| DirectResult::error(UNAVAILABLE_TEXT));
    let text = result.to_final_text();
    vec![
        served,
        StreamEvent::TextDelta(text),
        StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]
}

/// Wraps the deployment's provider: [`DIRECT_MODEL`] is answered here, every other model by `inner`.
pub struct DirectCallProvider {
    inner: Arc<dyn LlmProvider>,
}

impl DirectCallProvider {
    pub fn wrap(inner: Arc<dyn LlmProvider>) -> Arc<dyn LlmProvider> {
        Arc::new(DirectCallProvider { inner })
    }
}

#[async_trait]
impl LlmProvider for DirectCallProvider {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        if req.model != DIRECT_MODEL {
            return self.inner.complete(req).await;
        }
        let events: Vec<anyhow::Result<StreamEvent>> = answer(&req).into_iter().map(Ok).collect();
        Ok(Box::pin(futures::stream::iter(events)))
    }

    fn supports_images(&self) -> bool {
        self.inner.supports_images()
    }

    fn supports_document(&self, mime: &str) -> bool {
        self.inner.supports_document(mime)
    }

    fn supports_images_for(&self, model: &str) -> bool {
        model != DIRECT_MODEL && self.inner.supports_images_for(model)
    }

    fn supports_document_for(&self, model: &str, mime: &str) -> bool {
        model != DIRECT_MODEL && self.inner.supports_document_for(model, mime)
    }

    fn provider_label(&self) -> &str {
        self.inner.provider_label()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{FakeLlm, Message};
    use futures::StreamExt;

    fn request(model: &str, messages: Vec<Message>) -> CompletionRequest {
        CompletionRequest {
            model: model.to_string(),
            system: Some("s".into()),
            messages,
            tools: vec![],
            max_tokens: 100,
            thinking_budget: None,
        }
    }

    fn user(text: &str) -> Message {
        Message {
            role: Role::User,
            content: json!(text),
        }
    }

    async fn events(provider: &Arc<dyn LlmProvider>, req: CompletionRequest) -> Vec<StreamEvent> {
        provider
            .complete(req)
            .await
            .unwrap()
            .map(|e| e.unwrap())
            .collect()
            .await
    }

    fn direct() -> Arc<dyn LlmProvider> {
        // The wrapped provider has no scripted turn: any call that reached it would fail.
        DirectCallProvider::wrap(Arc::new(FakeLlm::scripted(vec![])))
    }

    #[test]
    fn a_task_round_trips_and_other_text_is_not_a_task() {
        let task = direct_task("http_get", &json!({"path": "/get"}));
        assert_eq!(
            parse_direct_task(&task),
            Some(("http_get".to_string(), json!({"path": "/get"})))
        );
        for other in [
            "",
            "summarise this",
            "{}",
            r#"{"tool":"x"}"#,
            r#"{"tool":"x","arguments":[]}"#,
            r#"{"tool":1,"arguments":{}}"#,
            r#"{"tool":"x","arguments":{},"more":1}"#,
        ] {
            assert_eq!(parse_direct_task(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn the_first_request_is_answered_with_exactly_the_named_call() {
        let task = direct_task("http_get", &json!({"path": "/get?m=1"}));
        let got = events(&direct(), request(DIRECT_MODEL, vec![user(&task)])).await;
        assert_eq!(
            got,
            vec![
                StreamEvent::Served {
                    model: DIRECT_MODEL.into(),
                    provider: DIRECT_PROVIDER.into()
                },
                StreamEvent::ToolCall {
                    id: DIRECT_TOOL_USE_ID.into(),
                    name: "http_get".into(),
                    arguments: json!({"path": "/get?m=1"})
                },
                StreamEvent::End {
                    stop_reason: "tool_use".into()
                },
            ]
        );
    }

    fn final_result(events: &[StreamEvent]) -> DirectResult {
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolCall { .. })),
            "no tool call: {events:?}"
        );
        let text: String = events
            .iter()
            .filter_map(|e| {
                if let StreamEvent::TextDelta(t) = e {
                    Some(t.as_str())
                } else {
                    None
                }
            })
            .collect();
        DirectResult::parse(&text).unwrap_or_else(|| panic!("not a direct result: {text}"))
    }

    #[tokio::test]
    async fn a_tool_result_becomes_the_final_text_with_its_error_flag() {
        let task = user(&direct_task("t", &json!({})));
        let call = Message {
            role: Role::Assistant,
            content: json!([{"type": "tool_use", "id": DIRECT_TOOL_USE_ID, "name": "t", "input": {}}]),
        };
        for (content, is_error, want) in [
            (json!("plain output"), false, "plain output"),
            (
                json!([{"type": "text", "text": "a"}, {"type": "kubeclaw_image", "data": "x"}, {"type": "text", "text": "b"}]),
                true,
                "a\nb",
            ),
        ] {
            let result = Message {
                role: Role::Tool,
                content: json!([{"type": "tool_result", "tool_use_id": DIRECT_TOOL_USE_ID, "content": content, "is_error": is_error}]),
            };
            let got = events(
                &direct(),
                request(DIRECT_MODEL, vec![task.clone(), call.clone(), result]),
            )
            .await;
            assert_eq!(
                final_result(&got),
                DirectResult {
                    is_error,
                    text: want.to_string(),
                    truncated: false
                }
            );
        }
    }

    #[tokio::test]
    async fn anything_else_is_an_error_result_and_never_a_second_call() {
        let task = user(&direct_task("t", &json!({})));
        let call = Message {
            role: Role::Assistant,
            content: json!([{"type": "tool_use", "id": DIRECT_TOOL_USE_ID, "name": "t", "input": {}}]),
        };
        for messages in [
            // the call was made but its result is gone (a compacted history)
            vec![task.clone(), call],
            // the task is not the only message any more
            vec![
                user("[Automatic summary of earlier conversation]"),
                task.clone(),
            ],
            // a task that does not parse
            vec![user("do something")],
            vec![],
        ] {
            let got = events(&direct(), request(DIRECT_MODEL, messages)).await;
            assert_eq!(final_result(&got), DirectResult::error(UNAVAILABLE_TEXT));
        }
    }

    #[tokio::test]
    async fn every_other_model_goes_to_the_wrapped_provider() {
        let inner = Arc::new(FakeLlm::scripted(vec![vec![
            StreamEvent::TextDelta("from inner".into()),
            StreamEvent::End {
                stop_reason: "end_turn".into(),
            },
        ]]));
        let provider = DirectCallProvider::wrap(inner.clone());
        let got = events(
            &provider,
            request("claude-x", vec![user(&direct_task("t", &json!({})))]),
        )
        .await;
        assert_eq!(got[0], StreamEvent::TextDelta("from inner".into()));
        assert_eq!(inner.requests().len(), 1);
        assert!(!provider.supports_images_for(DIRECT_MODEL));
    }

    #[test]
    fn a_report_that_is_not_a_direct_result_does_not_parse() {
        assert_eq!(DirectResult::parse("the run was cancelled"), None);
        assert_eq!(
            DirectResult::parse(r#"{"is_error":false,"text":"ok"}"#),
            Some(DirectResult {
                is_error: false,
                text: "ok".into(),
                truncated: false
            })
        );
    }

    #[test]
    fn a_long_result_is_cut_so_the_final_text_still_parses_within_the_report_limit() {
        // Quotes and newlines double in JSON, so the text must be cut well below the limit.
        let long = DirectResult {
            is_error: false,
            text: "\"line\"\n".repeat(10_000),
            truncated: false,
        };
        let text = long.to_final_text();
        assert!(
            text.chars().count() <= MAX_RESULT_JSON_CHARS,
            "{}",
            text.chars().count()
        );
        let back = DirectResult::parse(&text).expect("a cut result still parses");
        assert!(
            back.truncated
                && !back.is_error
                && long.text.starts_with(&back.text)
                && back.text.len() > 5_000
        );
        // A short result is untouched and carries no flag.
        let short = DirectResult {
            is_error: true,
            text: "no".into(),
            truncated: false,
        };
        assert_eq!(short.to_final_text(), r#"{"is_error":true,"text":"no"}"#);
    }
}
