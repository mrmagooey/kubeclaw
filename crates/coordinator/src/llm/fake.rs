//! A trait-level fake `LlmProvider`. Deferred from M1 §11 to M2a because M1
//! had no turn loop to drive. Every integration test for the turn loop
//! (`tests/turn_loop.rs`, a later task) scripts a conversation through this
//! rather than a live Anthropic call, so a CI run never depends on network
//! access, an API key, or a live broker.

use super::{CompletionRequest, CompletionStream, LlmProvider, StreamEvent};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;

/// One `Vec<StreamEvent>` per expected `complete()` call, consumed in order.
/// Running out is a loud `Err`, never a silent repeat of the last script —
/// a test whose turn loop calls `complete()` one more time than the test
/// author expected should fail with a clear message, not quietly reuse
/// stale events and pass for the wrong reason.
pub struct FakeLlm {
    turns: Mutex<VecDeque<Vec<StreamEvent>>>,
}

impl FakeLlm {
    pub fn scripted(turns: Vec<Vec<StreamEvent>>) -> Self {
        FakeLlm {
            turns: Mutex::new(turns.into()),
        }
    }
}

#[async_trait]
impl LlmProvider for FakeLlm {
    async fn complete(&self, _req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        let mut turns = self.turns.lock().expect("FakeLlm mutex poisoned");
        let events = turns
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("FakeLlm: no more scripted turns"))?;
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
}

#[cfg(test)]
fn empty_request() -> CompletionRequest {
    CompletionRequest {
        model: "claude-test".to_string(),
        system: None,
        messages: vec![super::Message {
            role: super::Role::User,
            content: serde_json::json!("hello"),
        }],
        tools: vec![],
        max_tokens: 1024,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::FakeLlm;
    use futures::StreamExt;

    #[tokio::test]
    async fn scripted_turns_are_delivered_in_order() {
        let fake = FakeLlm::scripted(vec![
            vec![StreamEvent::TextDelta("first".to_string())],
            vec![StreamEvent::TextDelta("second".to_string())],
        ]);

        let mut stream = fake.complete(empty_request()).await.expect("first turn");
        let events: Vec<StreamEvent> = stream
            .by_ref()
            .map(|e| e.expect("scripted event"))
            .collect()
            .await;
        assert_eq!(events, vec![StreamEvent::TextDelta("first".to_string())]);

        let mut stream2 = fake.complete(empty_request()).await.expect("second turn");
        let events2: Vec<StreamEvent> = stream2
            .by_ref()
            .map(|e| e.expect("scripted event"))
            .collect()
            .await;
        assert_eq!(events2, vec![StreamEvent::TextDelta("second".to_string())]);
    }

    #[tokio::test]
    async fn exhausting_the_script_is_a_loud_error_not_a_silent_repeat() {
        let fake = FakeLlm::scripted(vec![vec![StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        }]]);
        let _ = fake.complete(empty_request()).await.expect("only turn");
        // `CompletionStream` (the `Ok` side) is a `Pin<Box<dyn Stream>>` and
        // deliberately doesn't implement `Debug`, so `expect_err`/`unwrap_err`
        // (which require `T: Debug` to format the panic message) don't
        // compile here — match the `Result` by hand instead.
        let err = match fake.complete(empty_request()).await {
            Ok(_) => {
                panic!("a second call with no script left must fail, not repeat the last turn")
            }
            Err(e) => e,
        };
        assert!(err.to_string().contains("no more scripted turns"));
    }
}
