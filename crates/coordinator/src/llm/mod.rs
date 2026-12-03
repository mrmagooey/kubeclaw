//! `LlmProvider`: the seam between the turn loop and whichever model API
//! answers a turn. Two implementations ship — Anthropic Messages
//! (`anthropic.rs`) and OpenAI-compatible Chat Completions
//! (`openai_chat.rs`), both reached through the credential broker, never
//! directly, and sharing the error and retry vocabulary of `common.rs` —
//! plus a scripted fake for tests that must not depend on a live provider
//! or a live broker (`fake.rs`).
//!
//! The coordinator calls the broker like any other workload (architecture
//! spec §5): it never holds a provider API key. See `anthropic.rs` for the
//! full reasoning; this module only defines the shared vocabulary both
//! implementations speak.

use async_trait::async_trait;
use std::pin::Pin;

pub mod anthropic;
pub mod audio;
pub(crate) mod common;
pub mod fake;
pub mod openai_chat;
pub mod router;
pub mod routing_config;
pub mod upstream;

pub use anthropic::AnthropicProvider;
pub use common::{LlmRequestError, RequestFailure};
pub use fake::FakeLlm;
pub use openai_chat::{OpenAiChatProvider, TokensField};

/// One tool the model may call this turn, in Anthropic's `tools` shape.
/// `input_schema` is the tool's `args_json_schema` from its `tool_manifest`
/// row, forwarded unchanged — the model sees exactly what the registry
/// declares (architecture spec §6.4).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    Assistant,
    Tool,
}

/// A turn-history entry. `content` is a raw JSON value, not a typed enum of
/// content blocks: Anthropic's wire shape (text blocks, `tool_use` blocks,
/// `tool_result` blocks, each with their own fields) is exactly what has to
/// go out over HTTP, so typing it here would only be a lossy round trip
/// through a second representation and back. Whatever later task builds the
/// turn loop constructs these by building that same JSON shape directly.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CompletionRequest {
    pub model: String,
    pub system: Option<String>,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolDef>,
    pub max_tokens: u32,
    /// Opt-in model thinking (`budget_tokens`). `None` = the request carries no `thinking` field (byte-identical to a request from before
    /// thinking existed). Required, with no `Default`, so every construction site states it.
    pub thinking_budget: Option<u32>,
}

/// One decoded event off the stream. `ToolCall` carries the tool's
/// *complete, parsed* arguments — Anthropic's wire format streams a tool
/// call's JSON input as string fragments (`input_json_delta`), but nothing
/// downstream of this trait (the turn loop deciding whether to spawn a Job,
/// `authorize()` checking the tool name) can act on a half-parsed call. The
/// fragments are accumulated inside `anthropic.rs`; exactly one `ToolCall`
/// comes out per tool-use block, once its JSON is complete and parses.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// A fragment of the model's thinking text. Only the main turn loop reads it; never delivered or stored on its own.
    ThinkingDelta(String),
    /// One COMPLETE thinking block exactly as it must be replayed: `{"type":"thinking","thinking":…,"signature":…}` (non-empty
    /// signature) or `{"type":"redacted_thinking","data":…}` (non-empty data). Emitted at the block's stop; a block cut before its
    /// signature is dropped, never emitted.
    ThinkingBlock(serde_json::Value),
    End {
        stop_reason: String,
    },
    /// The provider's own count of one call's usage. `input_tokens` is the prompt size read off `message_start.usage` -- `input_tokens`
    /// plus both cache fields (creation and read), all tokens the provider charged against this turn's context window -- and is what
    /// the context-window budget measures. `output_tokens` is the completion size when the provider reported it (`message_delta`);
    /// `None` when it did not (a provider that never reports it sends `None`; a count of 0 is a real measurement and is `Some(0)`).
    /// A call may send two `Usage` events: the later one's figures replace the earlier one's for that call.
    ///
    /// `uncached_input_tokens`, `cache_creation_tokens` and `cache_read_tokens` are that same prompt size split by billing class
    /// (usage accounting, docs/specs/2026-12-01-v2-usage-budgets.md 5.1); `input_tokens` is always their sum.
    Usage {
        input_tokens: u32,
        uncached_input_tokens: u32,
        cache_creation_tokens: u32,
        cache_read_tokens: u32,
        output_tokens: Option<u32>,
    },
    /// The model and provider that actually answer this stream. Emitted FIRST by `RoutingProvider` on every stream (a fallback hop
    /// answers under another model than the one requested); a provider used on its own never emits it, and a consumer that never sees
    /// it records the requested model.
    Served { model: String, provider: String },
}

impl StreamEvent {
    /// A `Usage` whose whole prompt is uncached input (a provider with no cache fields, and the test fakes).
    pub fn usage(input_tokens: u32, output_tokens: Option<u32>) -> StreamEvent {
        StreamEvent::Usage {
            input_tokens,
            uncached_input_tokens: input_tokens,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens,
        }
    }
}

pub type CompletionStream =
    Pin<Box<dyn futures::Stream<Item = anyhow::Result<StreamEvent>> + Send>>;

/// One part of a tool result in the provider-neutral message model
/// (docs/specs/2026-10-05-v2-rich-results.md §5.1). `Message.content` stays raw
/// JSON; this is its typed form for the one part that is not Anthropic's wire
/// shape, so a provider maps it explicitly and an unmapped one is a bug, not a
/// silently forwarded block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentPart {
    Text(String),
    Image { mime: String, data_b64: String },
}

impl ContentPart {
    /// `{"type":"text","text":…}` or `{"type":"kubeclaw_image","mime":…,"data":…}`.
    pub fn to_block(&self) -> serde_json::Value {
        match self {
            ContentPart::Text(t) => serde_json::json!({"type": "text", "text": t}),
            ContentPart::Image { mime, data_b64 } => {
                serde_json::json!({"type": "kubeclaw_image", "mime": mime, "data": data_b64})
            }
        }
    }
}

/// The document types the shipped providers can read natively (spec 2.3): a PDF and the four plain-text types. The OOXML types
/// are never on it. `AnthropicProvider::supports_document` and the fake's toggle both answer from this list.
pub const READABLE_DOCUMENT_MIME: [&str; 5] = [
    "application/pdf",
    "text/plain",
    "text/markdown",
    "text/csv",
    "application/json",
];

/// The provider-neutral document part (spec 2.2). Core emits it only at the top level of the CURRENT turn's user message; a
/// provider maps it explicitly (`anthropic.rs`) and an unmapped one is a bug, not a silently forwarded block.
pub fn neutral_document_block(mime: &str, data_b64: &str, name: Option<&str>) -> serde_json::Value {
    let mut b = serde_json::json!({"type": "kubeclaw_document", "mime": mime, "data": data_b64});
    if let Some(n) = name {
        b["name"] = serde_json::json!(n);
    }
    b
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream>;

    /// Whether this provider can take `kubeclaw_image` parts. Default `false`:
    /// a provider must opt in, so a new provider is never handed bytes it
    /// cannot read (the turn loop then keeps only the text placeholder).
    fn supports_images(&self) -> bool {
        false
    }

    /// Whether this provider can read a `kubeclaw_document` part of `mime`. Default `false`: a provider must opt in, so a
    /// document no hook covers is refused (`DocumentExtractionUnavailable`) rather than handed to a model that cannot read it.
    fn supports_document(&self, _mime: &str) -> bool {
        false
    }

    /// [`supports_images`](Self::supports_images) for the provider that answers `model`. The default ignores the model; `RoutingProvider`
    /// overrides it. Capability is per PROVIDER, not per model (risk 453): a `noimages` provider hides images for every model it serves.
    fn supports_images_for(&self, _model: &str) -> bool {
        self.supports_images()
    }

    /// [`supports_document`](Self::supports_document) for the provider that answers `model` (see `supports_images_for`).
    fn supports_document_for(&self, _model: &str, mime: &str) -> bool {
        self.supports_document(mime)
    }

    /// The `provider` metric label of a provider used on its own (not behind the router). Default `"unknown"`.
    fn provider_label(&self) -> &str {
        "unknown"
    }

    /// Whether `complete` counts its own requests (`RoutingProvider`), so [`complete_metered`] must not count them again.
    fn meters_requests(&self) -> bool {
        false
    }
}

/// `provider.complete(req)` with the request counted in `kubeclaw_llm_requests_total` / `kubeclaw_llm_request_seconds`: the one
/// boundary every turn-loop call (main loop, summaries, compaction, subagent runs) goes through, for the real and the fake provider.
/// A failed `complete` records at once; a stream records when it yields its `End` event, ends, or yields an error. A request dropped
/// before any of those (the pending `complete` future or the stream, abandoned by a cancelled turn or the turn deadline) records
/// `cancelled`. Each request is counted under the provider's [`provider_label`](LlmProvider::provider_label). A provider that
/// meters itself ([`meters_requests`](LlmProvider::meters_requests), the router) is passed through without a second count.
pub async fn complete_metered(provider: &dyn LlmProvider, req: CompletionRequest) -> anyhow::Result<CompletionStream> {
    if provider.meters_requests() {
        return provider.complete(req).await;
    }
    complete_metered_with(provider, req, crate::turn::metrics::LlmTimer::start(provider.provider_label())).await
}

/// [`complete_metered`] recording through `timer` (a local one in tests).
async fn complete_metered_with(
    provider: &dyn LlmProvider,
    req: CompletionRequest,
    mut timer: crate::turn::metrics::LlmTimer<'static>,
) -> anyhow::Result<CompletionStream> {
    use crate::turn::metrics::LlmOutcome;
    match provider.complete(req).await {
        Err(e) => {
            timer.finish(LlmOutcome::from_error(&e));
            Err(e)
        }
        Ok(inner) => Ok(Box::pin(MeteredStream::new(inner, timer))),
    }
}

pub(crate) struct MeteredStream {
    inner: CompletionStream,
    timer: crate::turn::metrics::LlmTimer<'static>,
    /// An item (event or error) was already yielded: a stream that ends without ever yielding one is a failed call, not `ok`.
    seen: bool,
}

impl MeteredStream {
    pub(crate) fn new(inner: CompletionStream, timer: crate::turn::metrics::LlmTimer<'static>) -> Self {
        Self { inner, timer, seen: false }
    }
}

impl futures::Stream for MeteredStream {
    type Item = anyhow::Result<StreamEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<Option<Self::Item>> {
        use crate::turn::metrics::LlmOutcome;
        let polled = self.inner.as_mut().poll_next(cx);
        if let std::task::Poll::Ready(item) = &polled {
            match item {
                Some(Err(e)) => self.timer.finish(LlmOutcome::from_error(e)),
                Some(Ok(StreamEvent::End { .. })) => self.timer.finish(LlmOutcome::Ok),
                None if self.seen => self.timer.finish(LlmOutcome::Ok),
                None => self.timer.finish(LlmOutcome::Transport),
                Some(Ok(_)) => {}
            }
            if item.is_some() {
                self.seen = true;
            }
        }
        polled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use kubeclaw_metrics::{CounterVec, HistogramVec};

    /// A provider whose `complete` returns `events` as a stream that then stays pending forever (a hung model), or never returns
    /// at all when `events` is `None`.
    struct Scripted(Option<Vec<anyhow::Result<StreamEvent>>>);
    #[async_trait]
    impl LlmProvider for Scripted {
        async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
            match &self.0 {
                None => std::future::pending().await,
                Some(_) => {
                    let events = vec![Ok(StreamEvent::TextDelta("hi".into()))];
                    Ok(Box::pin(futures::stream::iter(events).chain(futures::stream::pending())))
                }
            }
        }
    }

    fn families() -> (&'static CounterVec, &'static HistogramVec) {
        (
            Box::leak(Box::new(CounterVec::new("l_total", "h", &["outcome", "provider"]))),
            Box::leak(Box::new(HistogramVec::new("l_seconds", "h", &["provider"], &[1.0]))),
        )
    }
    fn count(c: &CounterVec, outcome: &str) -> u64 {
        c.with(&[outcome, "p"]).get()
    }
    fn req() -> CompletionRequest {
        CompletionRequest { model: "m".into(), system: None, messages: vec![], tools: vec![], max_tokens: 1, thinking_budget: None }
    }

    #[tokio::test]
    async fn dropping_an_unfinished_metered_stream_records_cancelled_once() {
        let (c, h) = families();
        let timer = crate::turn::metrics::LlmTimer::start_into(c, h, "p");
        let mut s = complete_metered_with(&Scripted(Some(vec![])), req(), timer).await.unwrap();
        assert!(matches!(s.next().await, Some(Ok(StreamEvent::TextDelta(_)))));
        assert_eq!(count(c, "cancelled"), 0, "still streaming");
        drop(s);
        assert_eq!((count(c, "cancelled"), count(c, "ok")), (1, 0));
    }

    #[tokio::test]
    async fn a_finished_metered_stream_does_not_also_record_cancelled() {
        let (c, h) = families();
        let timer = crate::turn::metrics::LlmTimer::start_into(c, h, "p");
        let inner: CompletionStream = Box::pin(futures::stream::iter(vec![Ok(StreamEvent::End { stop_reason: "end_turn".into() })]));
        let mut s = MeteredStream { inner, timer, seen: false };
        assert!(matches!(s.next().await, Some(Ok(StreamEvent::End { .. }))));
        drop(s);
        assert_eq!((count(c, "ok"), count(c, "cancelled")), (1, 0));
    }

    #[tokio::test]
    async fn a_dropped_pending_complete_future_records_cancelled() {
        let (c, h) = families();
        let timer = crate::turn::metrics::LlmTimer::start_into(c, h, "p");
        let p = Scripted(None);
        let r = tokio::time::timeout(std::time::Duration::from_millis(20), complete_metered_with(&p, req(), timer)).await;
        assert!(r.is_err(), "the provider never answers");
        assert_eq!(count(c, "cancelled"), 1);
    }

    /// A provider yielding one `End`, with a chosen label and metering flag.
    struct Labelled(&'static str, bool);
    #[async_trait]
    impl LlmProvider for Labelled {
        async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
            Ok(Box::pin(futures::stream::iter(vec![Ok(StreamEvent::End { stop_reason: "end_turn".into() })])))
        }
        fn provider_label(&self) -> &str {
            self.0
        }
        fn meters_requests(&self) -> bool {
            self.1
        }
    }

    #[tokio::test]
    async fn a_provider_that_meters_itself_is_not_counted_again() {
        use crate::turn::metrics::LlmOutcome;
        let ok = |label: &str| {
            let mut out = String::new();
            crate::turn::metrics::render(&mut out);
            let key = format!("kubeclaw_llm_requests_total{{outcome=\"{}\",provider=\"{label}\"}} ", LlmOutcome::Ok.as_str());
            out.lines().find_map(|l| l.strip_prefix(key.as_str())).map_or(0, |v| v.parse::<u64>().unwrap())
        };
        let mut s = complete_metered(&Labelled("meters-itself-test", true), req()).await.unwrap();
        while s.next().await.is_some() {}
        assert_eq!(ok("meters-itself-test"), 0);
        let mut s = complete_metered(&Labelled("counted-by-wrapper-test", false), req()).await.unwrap();
        while s.next().await.is_some() {}
        assert_eq!(ok("counted-by-wrapper-test"), 1);
    }

    #[test]
    fn content_parts_serialise_to_the_documented_blocks() {
        assert_eq!(
            ContentPart::Text("hi".into()).to_block(),
            serde_json::json!({"type": "text", "text": "hi"})
        );
        assert_eq!(
            ContentPart::Image {
                mime: "image/png".into(),
                data_b64: "QUJD".into()
            }
            .to_block(),
            serde_json::json!({"type": "kubeclaw_image", "mime": "image/png", "data": "QUJD"})
        );
    }

    #[test]
    fn a_provider_does_not_support_images_unless_it_says_so() {
        struct Bare;
        #[async_trait]
        impl LlmProvider for Bare {
            async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
                anyhow::bail!("unused")
            }
        }
        assert!(!Bare.supports_images(), "the default must be opt-in");
    }

    #[test]
    fn the_per_model_capability_methods_default_to_the_plain_ones() {
        struct Capable;
        #[async_trait]
        impl LlmProvider for Capable {
            async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
                anyhow::bail!("unused")
            }
            fn supports_images(&self) -> bool {
                true
            }
            fn supports_document(&self, mime: &str) -> bool {
                mime == "application/pdf"
            }
        }
        assert!(Capable.supports_images_for("any-model"));
        assert!(Capable.supports_document_for("any-model", "application/pdf"));
        assert!(!Capable.supports_document_for("any-model", "text/plain"));
    }

    #[test]
    fn a_provider_does_not_support_documents_unless_it_says_so() {
        struct Bare;
        #[async_trait]
        impl LlmProvider for Bare {
            async fn complete(&self, _: CompletionRequest) -> anyhow::Result<CompletionStream> {
                anyhow::bail!("unused")
            }
        }
        for m in READABLE_DOCUMENT_MIME {
            assert!(
                !Bare.supports_document(m),
                "the default must be opt-in: {m}"
            );
        }
    }

    #[test]
    fn the_neutral_document_block_has_the_documented_shape() {
        assert_eq!(
            neutral_document_block("application/pdf", "QUJD", None),
            serde_json::json!({"type": "kubeclaw_document", "mime": "application/pdf", "data": "QUJD"})
        );
        assert_eq!(
            neutral_document_block("text/csv", "QUJD", Some("a.csv")),
            serde_json::json!({"type": "kubeclaw_document", "mime": "text/csv", "data": "QUJD", "name": "a.csv"})
        );
    }

    #[test]
    fn the_readable_document_list_is_the_pdf_and_the_four_text_types() {
        let mut got = READABLE_DOCUMENT_MIME.to_vec();
        got.sort();
        assert_eq!(
            got,
            [
                "application/json",
                "application/pdf",
                "text/csv",
                "text/markdown",
                "text/plain"
            ]
        );
    }
}
