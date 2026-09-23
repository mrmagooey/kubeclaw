//! `LlmProvider`: the seam between the turn loop and whichever model API
//! answers a turn. One implementation ships in M2a — Anthropic Messages,
//! reached through the credential broker, never directly (`anthropic.rs`) —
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
pub mod fake;

pub use anthropic::AnthropicProvider;
pub use fake::FakeLlm;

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
    End {
        stop_reason: String,
    },
    /// The provider's own count of this turn's prompt size, read off
    /// `message_start.usage` — `input_tokens` plus both cache fields
    /// (creation and read), since all three are tokens the provider charged
    /// against this turn's context window. A later task records this for
    /// the context-window budget; nothing downstream of the turn loop needs
    /// it yet.
    Usage {
        input_tokens: u32,
    },
}

pub type CompletionStream =
    Pin<Box<dyn futures::Stream<Item = anyhow::Result<StreamEvent>> + Send>>;

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn complete(&self, req: CompletionRequest) -> anyhow::Result<CompletionStream>;
}
