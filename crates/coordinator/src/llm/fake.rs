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
    /// Every `CompletionRequest` this fake has received, in call order — so
    /// a test can inspect what the turn loop actually sent (the assembled
    /// transcript, tool defs, `max_tokens`) without a live provider to spy
    /// on. Recorded unconditionally in `complete()`, even for the call that
    /// then finds the script empty and errors.
    requests: Mutex<Vec<CompletionRequest>>,
    images: bool,
    documents: bool,
    error_last: bool,
}

impl FakeLlm {
    pub fn scripted(turns: Vec<Vec<StreamEvent>>) -> Self {
        FakeLlm {
            turns: Mutex::new(turns.into()),
            requests: Mutex::new(Vec::new()),
            images: true,
            documents: false,
            error_last: false,
        }
    }

    /// Like `scripted`, but the LAST scripted turn yields its events and then an `Err` (a stream that breaks mid-turn).
    pub fn scripted_ending_in_error(turns: Vec<Vec<StreamEvent>>) -> Self {
        FakeLlm {
            error_last: true,
            ..Self::scripted(turns)
        }
    }

    /// A fake whose `supports_images` is false (the "provider without vision" case).
    pub fn without_images(mut self) -> Self {
        self.images = false;
        self
    }

    /// A fake whose `supports_document` is true for the shipped providers' readable types (`READABLE_DOCUMENT_MIME`). Off by
    /// default so a test that expects a document refusal keeps modelling a provider that cannot read it.
    pub fn with_documents(mut self) -> Self {
        self.documents = true;
        self
    }

    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests
            .lock()
            .expect("FakeLlm requests mutex poisoned")
            .clone()
    }
}

#[async_trait]
impl LlmProvider for FakeLlm {
    fn supports_images(&self) -> bool {
        self.images
    }

    fn supports_document(&self, mime: &str) -> bool {
        self.documents && super::READABLE_DOCUMENT_MIME.contains(&mime)
    }

    fn provider_label(&self) -> &str {
        "fake"
    }

    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
        self.requests
            .lock()
            .expect("FakeLlm requests mutex poisoned")
            .push(req);
        let mut turns = self.turns.lock().expect("FakeLlm mutex poisoned");
        let events = turns
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("FakeLlm: no more scripted turns"))?;
        let breaks = self.error_last && turns.is_empty();
        let items = events
            .into_iter()
            .map(Ok)
            .chain(breaks.then(|| Err(anyhow::anyhow!("fake stream error"))));
        Ok(Box::pin(futures::stream::iter(items.collect::<Vec<_>>())))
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
        thinking_budget: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::FakeLlm;
    use futures::StreamExt;

    #[test]
    fn images_are_supported_by_default_and_can_be_disabled() {
        assert!(FakeLlm::scripted(vec![]).supports_images());
        assert!(!FakeLlm::scripted(vec![]).without_images().supports_images());
    }

    #[test]
    fn documents_are_off_by_default_and_a_doc_capable_fake_reads_only_the_readable_types() {
        assert!(!FakeLlm::scripted(vec![]).supports_document("application/pdf"));
        let f = FakeLlm::scripted(vec![]).with_documents();
        for m in crate::llm::READABLE_DOCUMENT_MIME {
            assert!(f.supports_document(m), "{m}");
        }
        assert!(!f.supports_document(
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        ));
        assert!(!f.supports_document("image/png"));
    }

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
    async fn thinking_events_are_scripted_like_any_other_and_the_budget_is_recorded() {
        let block = serde_json::json!({"type": "thinking", "thinking": "t", "signature": "S"});
        let script = vec![
            StreamEvent::ThinkingDelta("t".to_string()),
            StreamEvent::ThinkingBlock(block.clone()),
            StreamEvent::TextDelta("x".to_string()),
        ];
        let fake = FakeLlm::scripted(vec![script.clone()]);
        let mut req = empty_request();
        req.thinking_budget = Some(2048);
        let got: Vec<StreamEvent> = fake
            .complete(req)
            .await
            .expect("turn")
            .map(|e| e.expect("scripted event"))
            .collect()
            .await;
        assert_eq!(got, script);
        assert_eq!(fake.requests()[0].thinking_budget, Some(2048));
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

    #[tokio::test]
    async fn requests_are_recorded_in_order() {
        let fake = FakeLlm::scripted(vec![vec![], vec![]]);
        let mut r1 = empty_request();
        r1.max_tokens = 1;
        let mut r2 = empty_request();
        r2.max_tokens = 2;
        let _ = fake.complete(r1).await.unwrap();
        let _ = fake.complete(r2).await.unwrap();
        assert_eq!(
            fake.requests()
                .iter()
                .map(|r| r.max_tokens)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[tokio::test]
    async fn a_request_is_recorded_even_when_the_call_then_errors_on_an_empty_script() {
        // A later task relies on this: even the call that discovers the
        // script is empty and errors must still show up in requests(), so
        // a test can assert on what was sent right up to the failure.
        let fake = FakeLlm::scripted(vec![]);
        let mut req = empty_request();
        req.max_tokens = 99;
        let err = match fake.complete(req).await {
            Ok(_) => panic!("an empty script must error, not succeed"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("no more scripted turns"));
        assert_eq!(
            fake.requests()
                .iter()
                .map(|r| r.max_tokens)
                .collect::<Vec<_>>(),
            vec![99]
        );
    }

    #[tokio::test]
    async fn the_last_scripted_turn_can_end_in_a_stream_error() {
        let fake = FakeLlm::scripted_ending_in_error(vec![
            vec![StreamEvent::TextDelta("a".to_string())],
            vec![StreamEvent::TextDelta("b".to_string())],
        ]);
        let s1 = fake.complete(empty_request()).await.expect("first turn");
        let first: Vec<anyhow::Result<StreamEvent>> = s1.collect().await;
        assert!(first.iter().all(|e| e.is_ok()), "only the last turn errors");
        let s2 = fake.complete(empty_request()).await.expect("last turn");
        let last: Vec<anyhow::Result<StreamEvent>> = s2.collect().await;
        assert_eq!(last.len(), 2);
        assert!(last[0].is_ok(), "its events come first");
        assert!(last[1]
            .as_ref()
            .unwrap_err()
            .to_string()
            .contains("fake stream error"));
    }
}
