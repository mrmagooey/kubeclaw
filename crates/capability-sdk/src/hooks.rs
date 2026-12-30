//! Typed hook arguments and results: one struct per `hook-*.schema.json` of `kubeclaw-proto`.
//!
//! The coordinator calls a capability's `kubeclaw/on_*` hooks with a JSON `arguments` object; these types are that object
//! (and the hook's result) as Rust structs. They are validated against the proto schemas by this crate's tests
//! (`kubeclaw_proto::validate`) and round-trip through serde. Optional members are `Option` and skipped when `None`.
//!
//! # Forward compatibility
//!
//! The proto schemas are the authority for what the coordinator sends TODAY; these types are what a capability compiled
//! against an older (or newer) SDK still has to be able to read. So they are tolerant on input:
//!
//! - no type refuses an unknown FIELD (it is ignored, and dropped when the value is serialised again), even where a schema says
//!   `additionalProperties: false`: a newer coordinator may add members;
//! - every string enum has an `Unknown` variant (`#[serde(other)]`) that an unrecognised value deserialises to, instead of
//!   failing the whole hook call. Match with a wildcard arm: the enums are `#[non_exhaustive]`;
//! - every struct is `#[non_exhaustive]`: read fields freely, but build a value through its constructor or `Default` (the result
//!   types have them: `HookResult::text`, `HookResult::veto`, `HookResult::default`, `Content::text`, `Retain::new`), then assign
//!   fields.
//!
//! Required members stay required. Tolerance is for reading: what a capability SENDS (a `HookResult`) must still satisfy the
//! result schema.
//!
//! ```
//! use kubeclaw_capability_sdk::hooks::{HookResult, OnTurnPreArgs};
//!
//! let args: OnTurnPreArgs =
//!     serde_json::from_value(serde_json::json!({"turn_kind": "inbound", "first_turn": true}))?;
//! let reply = if args.first_turn { HookResult::text("Welcome back.") } else { HookResult::veto("no") };
//! assert_eq!(serde_json::to_value(&reply)?["content"][0]["text"], "Welcome back.");
//! # Ok::<(), serde_json::Error>(())
//! ```
//!
//! Where one enum serves several hooks (`TurnKind`, `ToolSource`) it carries the UNION of the values of those hooks'
//! schemas; each hook's own schema is the narrower authority. `Unknown` serialises as the string `unknown`, which is not a valid
//! value of any schema: do not send one.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What kicked a turn off (`turn_kind` of the hook arguments).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnKind {
    /// A user message.
    Inbound,
    /// A scheduled task fired.
    Scheduled,
    /// A finished background task's result.
    TaskResult,
    /// A call a capability makes through the workload gateway, and its result (`on_tool_call` and `on_tool_result`).
    Gateway,
    /// A subagent run (`on_tool_call` and `on_tool_result`).
    AgentRun,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// Where a tool comes from (`source` of `on_tool_call` and `on_tool_result`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolSource {
    /// A `kubeclaw/*` builtin.
    Builtin,
    /// A registry tool.
    Registry,
    /// A capability's tool.
    Capability,
    /// A sandboxed tool.
    Sandbox,
    /// A background task's originating tool (`on_tool_result` only).
    Task,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// How a turn ended (`outcome` of `on_turn_post`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnOutcome {
    /// The model finished its reply.
    Completed,
    /// A guard refused the turn.
    Refused,
    /// The turn failed.
    Failed,
    /// The turn was cancelled.
    Cancelled,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// The source of a tool record in `on_turn_post` metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolRecordSource {
    /// A capability's tool.
    Capability,
    /// A registry tool.
    Registry,
    /// A `kubeclaw/*` builtin.
    Builtin,
    /// Not known: the coordinator's own `unknown`, and also any value this version of the SDK does not know.
    #[serde(other)]
    Unknown,
}

/// The outcome of one tool call in `on_turn_post` metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolOutcome {
    /// The call succeeded.
    Ok,
    /// The call returned an error.
    Error,
    /// The call was refused before dispatch.
    Refused,
    /// A guard denied the call.
    Denied,
    /// The result was withheld.
    Withheld,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// The kind of an attachment block of `on_attachment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AttachmentKind {
    /// An image (`image/*`).
    Image,
    /// Audio (`audio/*`).
    Audio,
    /// A document (`application/*` or `text/*`).
    Document,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// Where a rich attachment of `on_turn_reply` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RichSource {
    /// A tool result's user-audience block.
    Tool,
    /// A finished background task's output file.
    Task,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// The status of a finished task (`status` of `on_task_complete`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TaskStatus {
    /// The task completed.
    Completed,
    /// The task failed.
    Failed,
    /// The task timed out.
    TimedOut,
    /// The task was cancelled; `end_reason` and `actor` say why and by whom.
    Cancelled,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// A principal-lifecycle event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LifecycleEvent {
    /// The principal was disabled.
    Disabled,
    /// The principal was enabled.
    Enabled,
    /// The principal was erased.
    Erased,
    /// A value this version of the SDK does not know (a newer coordinator sent it); serialises as `unknown`.
    #[serde(other)]
    Unknown,
}

/// One attachment descriptor of `on_attachment`: `data` (inline) or `handle` (large items, by-handle capabilities only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Attachment {
    /// `image`, `audio` or `document`.
    #[serde(rename = "type")]
    pub kind: AttachmentKind,
    /// Standard base64 of the bytes (inline items).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// `att_` plus 12 hex digits (items fetched from `GET /v1/attachments/:handle`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// The MIME type.
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    /// The descriptor index (used by `kubeclaw/retain`).
    pub index: u64,
    /// Lowercase hex SHA-256 of the bytes.
    pub sha256: String,
    /// The size in bytes.
    pub size: u64,
    /// The file name, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The arguments of `kubeclaw/on_attachment`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnAttachmentArgs {
    /// At least one attachment.
    pub attachments: Vec<Attachment>,
}

/// The arguments of `kubeclaw/on_turn_pre`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnTurnPreArgs {
    /// What started the turn.
    pub turn_kind: TurnKind,
    /// Whether this is the conversation's first turn.
    pub first_turn: bool,
    /// The user text (only with `include_text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// One tool call of the turn (`on_turn_post` metadata; never carries arguments or results).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ToolRecord {
    /// The tool name.
    pub name: String,
    /// Where the tool comes from.
    pub source: ToolRecordSource,
    /// How the call ended.
    pub outcome: ToolOutcome,
    /// How long the call took.
    pub duration_ms: u64,
}

/// Token usage of a turn (`on_turn_post` metadata).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TurnUsage {
    /// Input tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    /// Output tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    /// Number of model calls.
    pub model_calls: u64,
}

/// The arguments of `kubeclaw/on_turn_post`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnTurnPostArgs {
    /// What started the turn.
    pub turn_kind: TurnKind,
    /// How the turn ended.
    pub outcome: TurnOutcome,
    /// The user text (only with `include_text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The final assistant text (only with `include_text`, and only when `outcome` is `completed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// The turn's tool calls (only with `include_metadata`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolRecord>>,
    /// Present (and `true`) only when `tools` was cut short.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools_truncated: Option<bool>,
    /// Token usage (only with `include_metadata`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TurnUsage>,
}

/// One attachment of the turn's `rich` view (`on_turn_reply` with `include_rich`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RichAttachment {
    /// `tool` or `task`.
    pub source: RichSource,
    /// The sanitised file name, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The MIME type.
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    /// The size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of the bytes.
    pub sha256: String,
    /// Standard base64 of the bytes (absent when `data_omitted`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
    /// `true` when the data did not fit the payload budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_omitted: Option<bool>,
}

/// One link of the turn's `rich` view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RichLink {
    /// The link target.
    pub uri: String,
    /// A title, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The `rich` member of `on_turn_reply`: the turn's attachments, then its links (both arrays always present).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Rich {
    /// The turn's attachments.
    pub attachments: Vec<RichAttachment>,
    /// The turn's links.
    pub links: Vec<RichLink>,
}

/// The arguments of `kubeclaw/on_turn_reply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnTurnReplyArgs {
    /// What started the turn.
    pub turn_kind: TurnKind,
    /// The whole turn's model text.
    pub reply: String,
    /// The user text (only with `include_text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The turn's attachments and links (only with `include_rich`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rich: Option<Rich>,
}

/// The arguments of `kubeclaw/on_tool_call`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnToolCallArgs {
    /// The model-visible tool name.
    pub tool: String,
    /// Where the tool comes from.
    pub source: ToolSource,
    /// What started the turn.
    pub turn_kind: TurnKind,
    /// The JSON the model sent.
    pub arguments: Value,
    /// The capability (only for source `capability`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    /// The capability's own tool name (only for source `capability`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tool: Option<String>,
    /// `capability:<name>` inside a subagent run that a capability started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_started_via: Option<String>,
}

/// The arguments of `kubeclaw/on_tool_result`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnToolResultArgs {
    /// The model-visible tool name.
    pub tool: String,
    /// Where the tool comes from.
    pub source: ToolSource,
    /// Whether the result was an error.
    pub is_error: bool,
    /// Whether the tool output rules redacted or withheld any part of the result you are shown (never which rule). Always sent by a
    /// coordinator of this release; reads `false` when absent.
    #[serde(default)]
    pub filtered: bool,
    /// What started the turn.
    pub turn_kind: TurnKind,
    /// The raw MCP content array (only with `include_content`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Vec<Value>>,
    /// `capability:<name>` inside a subagent run that a capability started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_started_via: Option<String>,
    /// The capability that made a nested `/mcp` call (turn kind `gateway` only; absent when a tool Job called).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calling_capability: Option<String>,
    /// The capability whose tool this result is: present for every result of source `capability` (a nested `/mcp` call included) and
    /// for a `task` result of a capability task that recorded its tool; together with `raw_tool`, never for another source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    /// The tool as the capability lists it (the same value `on_tool_call` sent for the call); together with `capability`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_tool: Option<String>,
    /// The task that holds the call's target scope, a UUID (turn kind `gateway` only; together with `target_scope`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// The task's canonical target scope, `{"targets": [...]}` (turn kind `gateway` only; together with `task_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_scope: Option<Value>,
    /// The nested result's `structuredContent` (turn kind `gateway` only, and only with `include_content`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
}

/// The arguments of `kubeclaw/on_task_complete`. Unknown fields are tolerated (the schema allows them).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OnTaskCompleteArgs {
    /// Always `task_completed`.
    pub event: String,
    /// Shared by every capability row of one event and stable across redeliveries: deduplicate on it.
    pub event_id: String,
    /// When the event occurred (RFC 3339).
    pub occurred_at: String,
    /// The task id.
    pub task_id: String,
    /// The task's principal.
    pub principal: String,
    /// The task's status.
    pub status: TaskStatus,
    /// The capability that started the task.
    pub origin_capability: String,
    /// The tool that started the task (`null` when none).
    pub origin_tool: Option<String>,
    /// The channel instance.
    pub channel_instance: String,
    /// When the task was created (RFC 3339).
    pub created_at: String,
    /// When the task ended (RFC 3339).
    pub ended_at: String,
    /// The task's last progress note (`null` when none).
    pub progress_note: Option<String>,
    /// The task description (untrusted text).
    pub description: String,
    /// The task result (only with `include_result`; untrusted text).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Whether `result` was truncated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_truncated: Option<bool>,
    /// Why the task was cancelled (`cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused` or
    /// `other`); present exactly when `status` is `cancelled`. Kept a string so a newer value still parses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_reason: Option<String>,
    /// Who cancelled the task (`user`, `operator`, `capability` or `system`); present exactly when `status` is `cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// The arguments of a principal-lifecycle hook (`on_principal_disabled`, `on_principal_enabled`, `on_principal_erased`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LifecycleArgs {
    /// The principal the event is about.
    pub principal: String,
    /// The event.
    pub event: LifecycleEvent,
    /// Stable across redeliveries: deduplicate on it.
    pub event_id: String,
    /// When the event occurred (RFC 3339).
    pub occurred_at: String,
}

/// One MCP content block of a hook result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Content {
    /// The block type (`text` for a text block).
    #[serde(rename = "type")]
    pub kind: String,
    /// The text of a `text` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// The URI of a `resource_link` block (required by the schema for that type).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// The title of a `resource_link` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Text to store with one attachment (`kubeclaw/retain`, `on_attachment` only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Retain {
    /// The descriptor index of the attachment.
    pub index: u64,
    /// The text to retain.
    pub text: String,
}

/// The `_meta` of a hook result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HookMeta {
    /// The message shown to the user on an `on_turn_pre` deny (or the reason of an `ask`).
    #[serde(
        rename = "kubeclaw/user_message",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub user_message: Option<String>,
    /// `deny`, `replace`, `rewrite` or `ask` (which hooks accept which is in the author guide); absent passes.
    #[serde(
        rename = "kubeclaw/verdict",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub verdict: Option<String>,
    /// `true` when an `on_attachment` hook handled every attachment without producing text.
    #[serde(
        rename = "kubeclaw/consumed",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub consumed: Option<bool>,
    /// Text to store with each attachment (`on_attachment` only).
    #[serde(
        rename = "kubeclaw/retain",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub retain: Option<Vec<Retain>>,
    /// A notice delivered to the user (read from `on_tool_result`, `on_turn_post` and `on_task_complete`).
    #[serde(
        rename = "kubeclaw/notice",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub notice: Option<String>,
    /// `on_turn_reply` only: `true` delivers the reply text without its staged attachments and links.
    #[serde(
        rename = "kubeclaw/drop_rich",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub drop_rich: Option<bool>,
    /// The replacement arguments of an `on_tool_call` `rewrite` (or `ask`); a JSON object.
    #[serde(
        rename = "kubeclaw/arguments",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub arguments: Option<Value>,
}

/// What a capability returns from a hook call: an MCP tool result plus an optional `_meta`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct HookResult {
    /// MCP `isError`.
    #[serde(rename = "isError", default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
    /// The content blocks (empty is the documented "not handled" reply).
    pub content: Vec<Content>,
    /// The `kubeclaw/*` metadata.
    #[serde(rename = "_meta", default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<HookMeta>,
}

impl Content {
    /// A `text` block.
    pub fn text(text: impl Into<String>) -> Self {
        Content {
            kind: "text".to_string(),
            text: Some(text.into()),
            uri: None,
            title: None,
        }
    }

    /// A `resource_link` block.
    pub fn resource_link(uri: impl Into<String>, title: impl Into<String>) -> Self {
        Content {
            kind: "resource_link".to_string(),
            text: None,
            uri: Some(uri.into()),
            title: Some(title.into()),
        }
    }
}

impl Retain {
    /// Text to store with the attachment at descriptor `index`.
    pub fn new(index: u64, text: impl Into<String>) -> Self {
        Retain {
            index,
            text: text.into(),
        }
    }
}

impl HookResult {
    /// The documented "not handled" reply: no content, no metadata (what `HookResult::default()` returns).
    pub fn not_handled() -> Self {
        HookResult::default()
    }

    /// A successful result with one text block and no metadata (the context an `on_turn_pre` hook injects, for example).
    pub fn text(text: impl Into<String>) -> Self {
        HookResult {
            is_error: Some(false),
            content: vec![Content::text(text)],
            meta: None,
        }
    }

    /// A guard veto: verdict `deny`, with `user_message` as `kubeclaw/user_message` (read for an `on_turn_pre` deny).
    pub fn veto(user_message: impl Into<String>) -> Self {
        HookResult {
            is_error: Some(false),
            content: Vec::new(),
            meta: Some(HookMeta {
                verdict: Some("deny".to_string()),
                user_message: Some(user_message.into()),
                ..HookMeta::default()
            }),
        }
    }
}
