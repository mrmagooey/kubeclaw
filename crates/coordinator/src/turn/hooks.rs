//! Hooks at turn-loop steps 7 and 10 (architecture spec §6.3): reserved
//! `kubeclaw/`-prefixed MCP tools a capability may declare in
//! `capability_manifest.hooks[]`, called by the coordinator at fixed points
//! in a turn and hidden from the model (`tools::visible_capability_tools`
//! filters every `kubeclaw/`-prefixed name out of the model-visible list;
//! this module is the only caller of those same names).
//!
//! `on_error` is fixed per hook KIND, never per capability -- `hooks[]` is a
//! flat array of reserved names with nowhere to carry a per-capability
//! override. The asymmetry is deliberate (architecture §6.3): `on_attachment`
//! *transforms* content (e.g. audio -> transcription), so a broken one fails
//! the turn -- "an agent silently receiving an empty audio message is worse
//! than an error". `on_turn_pre`/`on_turn_post` are additive context, so a
//! broken one fails open -- "a RAG outage degrades the answer rather than
//! taking the system down".

use super::rich::is_format_char;
use super::tools::authorize_capability;
use super::{TurnContext, TurnDeps, TurnKind};
use crate::capability::health::Source;
use crate::capability::CallContext;
use kubeclaw_store::capability::load_all_capability_manifests;
use kubeclaw_store::hook_config::mime_matches;
use unicode_normalization::UnicodeNormalization;

/// Ceiling on bytes the coordinator will inline into an MCP call. Distinct
/// from `Features.max_message_bytes`, which caps a channel's INBOUND wire
/// message and says nothing about outbound inlining.
pub const MAX_INLINE_CONTENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    OnAttachment,
    OnTurnPre,
    OnTurnPost,
}

impl HookKind {
    pub fn reserved_name(&self) -> &'static str {
        match self {
            HookKind::OnAttachment => "kubeclaw/on_attachment",
            HookKind::OnTurnPre => "kubeclaw/on_turn_pre",
            HookKind::OnTurnPost => "kubeclaw/on_turn_post",
        }
    }

    /// The shared hook identity (both spellings live in `kubeclaw_store::hook_names`).
    pub fn hook(&self) -> kubeclaw_store::hook_names::HookKind {
        use kubeclaw_store::hook_names::HookKind as H;
        match self {
            HookKind::OnAttachment => H::OnAttachment,
            HookKind::OnTurnPre => H::OnTurnPre,
            HookKind::OnTurnPost => H::OnTurnPost,
        }
    }

    /// Fixed per kind by architecture §6.3 -- see module doc for why there
    /// is no per-capability override. `OnAttachment` is the one
    /// content-transforming hook; the other two are additive and fail
    /// open.
    pub fn fails_closed(&self) -> bool {
        matches!(self, HookKind::OnAttachment)
    }
}

/// How one called capability's hook ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookOutcome {
    /// The call returned a non-error result.
    Ok,
    /// The call returned `isError: true`.
    IsError,
    /// The capability's own budget (`hook_config.budget_secs`, default 10 s) elapsed.
    Timeout,
    /// The call itself failed (transport, protocol, classified HTTP error).
    TransportError,
}

/// One record per capability a hook phase called (a capability that was skipped -- not declared, not authorized, no
/// matching attachment -- has none). `content` is the MCP `content` array as returned (`[]` for a timeout or a
/// transport error); `meta` is the result's `_meta` object, if any.
#[derive(Debug, Clone, PartialEq)]
pub struct HookRecord {
    pub capability: String,
    /// The spelling the manifest declared, which is also the tool name that was called.
    pub hook: &'static str,
    /// Whether the payload this capability received contained an `audio/*` attachment.
    pub received_audio: bool,
    pub content: serde_json::Value,
    pub meta: Option<serde_json::Value>,
    pub outcome: HookOutcome,
}

/// The `content` of every record that succeeded and has something to say, in record order: what a turn splices into
/// its prompt. The documented "not handled" reply (`[]`, or only blank text blocks) is skipped, so it never becomes an
/// empty user message (a real LLM API rejects one). Content that is neither an array nor a non-blank string (`null`,
/// `""`, a number, an object) is not a valid message either and is skipped too.
pub fn injected_content(records: &[HookRecord]) -> Vec<serde_json::Value> {
    records
        .iter()
        .filter(|r| r.outcome == HookOutcome::Ok)
        .filter(|r| has_something_to_say(&r.content))
        .map(|r| r.content.clone())
        .collect()
}

fn has_something_to_say(content: &serde_json::Value) -> bool {
    match content {
        serde_json::Value::Array(blocks) => blocks.iter().any(|b| {
            !(b["type"] == "text" && b["text"].as_str().is_none_or(|t| t.trim().is_empty()))
        }),
        serde_json::Value::String(s) => !s.trim().is_empty(),
        _ => false,
    }
}

/// #124: whether the audio in a message was handled. True when some capability that received an `audio/*`
/// attachment answered successfully with at least one MCP text block whose text is not blank. Empty `content` is
/// the documented "not handled" reply, and a capability that received only images never counts.
pub fn audio_covered(records: &[HookRecord]) -> bool {
    records
        .iter()
        .filter(|r| r.received_audio && r.outcome == HookOutcome::Ok)
        .any(|r| {
            r.content.as_array().is_some_and(|blocks| {
                blocks.iter().any(|b| {
                    b["type"] == "text" && b["text"].as_str().is_some_and(|t| !t.trim().is_empty())
                })
            })
        })
}

/// One attachment as `on_attachment` sees it: the MIME the per-capability filter is matched against, and the ready
/// MCP content block sent for it.
#[derive(Debug, Clone)]
pub struct AttachmentDescriptor {
    pub mime: String,
    pub block: serde_json::Value,
}

/// A hook failure the user may be told about (#146): a fail-closed hook returned `isError: true` and opted in with a
/// string `_meta["kubeclaw/user_message"]`. `user_message` is already sanitised ([`sanitize_user_message`]); it is the
/// only part that may reach the wire, as `<capability>: <message>`. `Display` carries internal detail for the log only.
pub struct HookFailed {
    pub capability: String,
    pub user_message: String,
    detail: String,
}

impl HookFailed {
    pub fn new(capability: String, user_message: String, detail: String) -> Self {
        Self {
            capability,
            user_message,
            detail,
        }
    }

    /// The text shown to the user.
    pub fn wire_text(&self) -> String {
        format!("{}: {}", self.capability, self.user_message)
    }
}

impl std::fmt::Display for HookFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

// Manual Debug: third-party text must not appear in a `{:?}` of the error either.
impl std::fmt::Debug for HookFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HookFailed")
            .field("capability", &self.capability)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for HookFailed {}

/// Maximum characters of a capability-supplied user message.
pub const USER_MESSAGE_MAX_CHARS: usize = 300;
/// The `_meta` key a hook sets, on an `isError` result, to opt into a user-visible message.
pub const USER_MESSAGE_META_KEY: &str = "kubeclaw/user_message";

/// NFC-normalise, turn whitespace (including newlines and tabs) into single spaces, drop control (Cc) and format
/// (Cf: bidi overrides, zero-width) characters, trim, then truncate to [`USER_MESSAGE_MAX_CHARS`] characters.
/// `None` when nothing is left.
pub fn sanitize_user_message(raw: &str) -> Option<String> {
    // Control and format characters go BEFORE normalisation so a base and its combining mark separated by a
    // zero-width character still compose. Whitespace (also Cc: \n, \t) is kept for the collapse below.
    let kept = raw
        .chars()
        .filter(|c| c.is_whitespace() || !(c.is_control() || is_format_char(*c)));
    let mut out = String::new();
    let mut pending_space = false;
    for c in kept.nfc() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    let out: String = out.chars().take(USER_MESSAGE_MAX_CHARS).collect();
    let out = out.trim_end().to_string();
    (!out.is_empty()).then_some(out)
}

/// Runs every authorized capability that declares `kind`, in `capability_manifest` name order so a turn's behaviour is
/// reproducible, with the same fixed `payload` for each. See [`run_attachment_hooks`] for the per-capability form.
/// Returns one [`HookRecord`] per capability called (failed fail-open ones included, marked by their outcome); `Ok(vec![])`
/// is valid and common. `Err` only when a fail-closed hook failed.
pub async fn run_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    kind: HookKind,
    payload: serde_json::Value,
) -> anyhow::Result<Vec<HookRecord>> {
    run_phase(deps, ctx, kind, Payload::Fixed(payload)).await
}

/// `on_attachment`: each capability receives `{"attachments": [..]}` holding only the attachments its `mime` filter
/// accepts (all when it has none); a capability with no matching attachment is not called.
pub async fn run_attachment_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    attachments: &[AttachmentDescriptor],
) -> anyhow::Result<Vec<HookRecord>> {
    run_phase(
        deps,
        ctx,
        HookKind::OnAttachment,
        Payload::Attachments(attachments),
    )
    .await
}

/// `on_turn_pre`: every capability receives `args` (`turn_kind`, `first_turn`); `text` is added per row, and only for a
/// capability whose `hook_config` opted in with `include_text`. `text: None` (task result, no user row) adds nothing.
pub async fn run_turn_pre_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    args: serde_json::Value,
    text: Option<String>,
) -> anyhow::Result<Vec<HookRecord>> {
    run_phase(
        deps,
        ctx,
        HookKind::OnTurnPre,
        Payload::TurnPre { args, text },
    )
    .await
}

/// The base `on_turn_pre` arguments (pinned to `hook-on-turn-pre-args.schema.json`, minus the opt-in `text`).
pub fn turn_pre_args(kind: TurnKind, first_turn: bool) -> serde_json::Value {
    serde_json::json!({ "turn_kind": kind.as_str(), "first_turn": first_turn })
}

/// One row's `on_turn_pre` arguments: `args`, plus `text` only when the row opted in and there is text to send.
pub(super) fn turn_pre_row_payload(
    args: &serde_json::Value,
    text: Option<&str>,
    include_text: bool,
) -> serde_json::Value {
    let mut payload = args.clone();
    if let (true, Some(t)) = (include_text, text) {
        payload["text"] = serde_json::Value::String(t.to_string());
    }
    payload
}

/// `on_turn_post`: every capability receives `args` (`turn_kind`, `outcome`); `text` and `reply` are added per row, and
/// only for a capability whose `hook_config` opted in with `include_text`. `None` adds nothing.
pub async fn run_turn_post_hooks(
    deps: &TurnDeps,
    ctx: &TurnContext,
    args: serde_json::Value,
    text: Option<String>,
    reply: Option<String>,
) -> anyhow::Result<Vec<HookRecord>> {
    run_phase(
        deps,
        ctx,
        HookKind::OnTurnPost,
        Payload::TurnPost { args, text, reply },
    )
    .await
}

/// The base `on_turn_post` arguments (pinned to `hook-on-turn-post-args.schema.json`, minus the opt-in fields).
pub fn turn_post_args(kind: TurnKind, outcome: &'static str) -> serde_json::Value {
    serde_json::json!({ "turn_kind": kind.as_str(), "outcome": outcome })
}

/// One row's `on_turn_post` arguments: `args`, plus `text` and `reply` only when the row opted in and each is present.
pub(super) fn turn_post_row_payload(
    args: &serde_json::Value,
    text: Option<&str>,
    reply: Option<&str>,
    include_text: bool,
) -> serde_json::Value {
    let mut payload = args.clone();
    if include_text {
        if let Some(t) = text {
            payload["text"] = serde_json::Value::String(t.to_string());
        }
        if let Some(r) = reply {
            payload["reply"] = serde_json::Value::String(r.to_string());
        }
    }
    payload
}

/// The `arguments` object of one `on_attachment` call (pinned to `hook-on-attachment-args.schema.json`).
pub(super) fn attachments_payload(selected: &[&AttachmentDescriptor]) -> serde_json::Value {
    let blocks: Vec<&serde_json::Value> = selected.iter().map(|a| &a.block).collect();
    serde_json::json!({ "attachments": blocks })
}

enum Payload<'a> {
    Fixed(serde_json::Value),
    Attachments(&'a [AttachmentDescriptor]),
    /// Built per row (never shared): `text` reaches only rows that opted in.
    TurnPre {
        args: serde_json::Value,
        text: Option<String>,
    },
    /// Built per row (never shared): `text` and `reply` reach only rows that opted in.
    TurnPost {
        args: serde_json::Value,
        text: Option<String>,
        reply: Option<String>,
    },
}

struct Planned {
    row: kubeclaw_store::capability::CapabilityRow,
    token: String,
    delegation: Option<String>,
    epoch: u64, // the health epoch, read before dialling (SD5)
    declared: &'static str,
    payload: serde_json::Value,
    received_audio: bool,
    budget: std::time::Duration,
}

async fn run_phase(
    deps: &TurnDeps,
    ctx: &TurnContext,
    kind: HookKind,
    source: Payload<'_>,
) -> anyhow::Result<Vec<HookRecord>> {
    // Same binding constraint as `tools::visible_tool_list`: no keyring
    // means this coordinator cannot mint an identity token, so no
    // capability -- and thus no hook -- is ever called anonymously.
    let Some(keyring) = deps.keyring.as_ref() else {
        return Ok(Vec::new());
    };

    let mut rows = load_all_capability_manifests(&deps.pool).await?;
    rows.sort_by(|a, b| a.name.cmp(&b.name));

    // Authorize and mint FIRST, serially: both are local (a policy query and
    // an EdDSA signature), and a capability the principal cannot reach must
    // never be dialled at all. Hooks are hidden from the model but NOT
    // outside RBAC -- and because they are invisible, an authorization gap
    // here would leave no trace in anything the model or user ever sees.
    let mut to_call: Vec<Planned> = Vec::new();
    for row in rows {
        // The spelling this manifest declared (dotted when both are stored) is the name the capability is called with.
        let Some(declared) = kubeclaw_store::hook_names::declared_spelling(&row.hooks, kind.hook())
        else {
            continue;
        };
        // This capability's own payload: for `on_attachment` only the attachments its filter accepts.
        let (payload, received_audio) = match &source {
            Payload::Fixed(p) => (p.clone(), false),
            Payload::TurnPre { args, text } => (
                turn_pre_row_payload(args, text.as_deref(), row.hook_include_text(kind.hook())),
                false,
            ),
            Payload::TurnPost { args, text, reply } => (
                turn_post_row_payload(
                    args,
                    text.as_deref(),
                    reply.as_deref(),
                    row.hook_include_text(kind.hook()),
                ),
                false,
            ),
            Payload::Attachments(all) => {
                let filter = row.hook_mime_filter(kind.hook());
                let selected: Vec<&AttachmentDescriptor> = all
                    .iter()
                    .filter(|a| filter.as_ref().is_none_or(|f| mime_matches(f, &a.mime)))
                    .collect();
                if selected.is_empty() {
                    continue;
                }
                let audio = selected.iter().any(|a| a.mime.starts_with("audio/"));
                (attachments_payload(&selected), audio)
            }
        };
        if !authorize_capability(deps.policy.as_ref(), ctx, &row.name).await? {
            continue;
        }
        // The ceiling applies to the payload THIS capability receives, so a narrow filter is never failed for bytes it
        // never gets.
        let payload_bytes = serde_json::to_vec(&payload)
            .map_err(|e| anyhow::anyhow!("serialising hook payload: {e}"))?
            .len();
        if payload_bytes > MAX_INLINE_CONTENT_BYTES {
            let err = anyhow::anyhow!(
                "hook {declared} payload for capability '{}' of {payload_bytes} bytes is too large to inline \
                 (ceiling {MAX_INLINE_CONTENT_BYTES} bytes)",
                row.name
            );
            if kind.fails_closed() {
                return Err(err);
            }
            tracing::warn!(error = %err, "fail-open hook payload over ceiling; skipping this capability");
            continue;
        }
        // A mint failure (identity OR delegation) follows the hook kind's own
        // posture: fail-closed hooks abort (as any other hook failure does),
        // fail-open hooks skip THIS row only -- one capability's bad token must
        // not abort the turn or starve healthy hooks.
        let workload = format!("hook:{}", row.name);
        let token = match crate::principal_claims::mint_workload_identity(
            crate::principal_claims::WorkloadIdentityRequest {
                pool: &deps.pool,
                keyring,
                principal: ctx.principal,
                context: crate::principal_claims::ClaimsContext::Channel(&ctx.channel_instance),
                conversation_ref: &ctx.conversation_ref,
                audience: &row.name,
                decl: row.identity_claims.as_ref(),
                ttl: deps.capability_token_ttl,
                max_bytes: deps.identity_token_max_bytes,
                workload: &workload,
            },
        )
        .await
        {
            Ok(minted) => minted.token,
            Err(e) => {
                let err = anyhow::anyhow!(
                    "hook {} on capability '{}': minting identity failed: {e}",
                    declared,
                    row.name
                );
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook skipped: identity mint failed");
                continue;
            }
        };
        let delegation = match super::delegation::turn_delegation(
            keyring,
            ctx,
            format!("capability:{}", row.name),
            &row.uses,
            crate::capability::delegation_ttl(),
        ) {
            Ok(d) => d,
            Err(e) => {
                let err = anyhow::anyhow!(
                    "hook {} on capability '{}': minting delegation failed: {e}",
                    declared,
                    row.name
                );
                if kind.fails_closed() {
                    return Err(err);
                }
                tracing::warn!(error = %err, "fail-open hook skipped: delegation mint failed");
                continue;
            }
        };
        let epoch = deps.health.epoch(&row.name);
        let budget = row.hook_budget(kind.hook());
        to_call.push(Planned {
            row,
            token,
            delegation,
            epoch,
            declared,
            payload,
            received_audio,
            budget,
        });
    }

    // CONCURRENTLY, each call under ITS OWN budget -- the same discipline
    // `visible_capability_tools` uses, and for the same reason: a serial loop
    // adds every capability's latency to every turn. Because each call is
    // timed separately, the phase ends after at most the largest budget among
    // the called capabilities, and a fail-open hook that times out loses only
    // its own contribution, not those of capabilities that answered in time.
    let call_ctx = CallContext {
        turn_id: Some(ctx.turn_id.0.clone()),
        ..Default::default()
    };
    // `call_tool_with_meta` (no user credentials) so the result's `_meta` is readable. It cannot start a task:
    // nothing here calls the task-meta parser.
    let results = futures::future::join_all(to_call.iter().map(|p| {
        tokio::time::timeout(
            p.budget,
            deps.capabilities.call_tool_with_meta(
                &p.row.endpoint,
                &p.token,
                p.declared,
                p.payload.clone(),
                p.delegation.as_deref(),
                None,
                &call_ctx,
            ),
        )
    }))
    .await;

    let mut records = Vec::with_capacity(to_call.len());
    for (p, result) in to_call.into_iter().zip(results) {
        let name = &p.row.name;
        let mut record = HookRecord {
            capability: name.clone(),
            hook: p.declared,
            received_audio: p.received_audio,
            content: serde_json::json!([]),
            meta: None,
            outcome: HookOutcome::Ok,
        };
        // Named error, not a nested `anyhow` context: `anyhow::Error`'s `Display` shows only the outermost message,
        // so the specific failure is folded into this one message.
        let failure: anyhow::Error = match result {
            Err(_elapsed) => {
                record.outcome = HookOutcome::Timeout;
                anyhow::anyhow!(
                    "hook {} on capability '{name}' failed: timed out after its {}s budget",
                    p.declared,
                    p.budget.as_secs()
                )
            }
            Ok(call) => {
                // Spec 9.1 site 3: an `Ok` with `is_error` is still a success signal (the server answered), although
                // the hook itself is treated as failed below.
                deps.health
                    .record_outcome(name, p.epoch, Source::Call, &call);
                match call {
                    Err(e) => {
                        record.outcome = HookOutcome::TransportError;
                        anyhow::anyhow!("hook {} on capability '{name}' failed: {e}", p.declared)
                    }
                    Ok(outcome) => {
                        record.content = outcome.result.content;
                        record.meta = outcome.meta;
                        if !outcome.result.is_error {
                            records.push(record);
                            continue;
                        }
                        record.outcome = HookOutcome::IsError;
                        let detail = format!(
                            "hook {} on capability '{name}' failed: capability returned isError: true",
                            p.declared
                        );
                        // #146: only a fail-closed hook's opt-in message can reach the user.
                        let user_message = if kind.fails_closed() {
                            record
                                .meta
                                .as_ref()
                                .and_then(|m| m.get(USER_MESSAGE_META_KEY))
                                .and_then(|v| v.as_str())
                                .and_then(|raw| {
                                    // Third-party text: DEBUG only, never above.
                                    tracing::debug!(capability = %name, raw_user_message = %raw, "hook user_message");
                                    sanitize_user_message(raw)
                                })
                        } else {
                            None
                        };
                        match user_message {
                            Some(user_message) => anyhow::Error::new(HookFailed::new(
                                name.clone(),
                                user_message,
                                detail,
                            )),
                            None => anyhow::anyhow!(detail),
                        }
                    }
                }
            }
        };
        if kind.fails_closed() {
            return Err(failure);
        }
        tracing::warn!(error = %failure, "fail-open hook failed; continuing without its contribution");
        records.push(record);
    }

    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drift pin (#131): the schema's `_meta` key is the constant the runtime reads.
    #[test]
    fn hook_result_schema_names_the_user_message_key_the_runtime_reads() {
        let raw: serde_json::Value = serde_json::from_str(include_str!(
            "../../../proto/schemas/hook-result.schema.json"
        ))
        .unwrap();
        assert!(raw["properties"]["_meta"]["properties"]
            .get(USER_MESSAGE_META_KEY)
            .is_some());
        let r = serde_json::json!({"content": [], "isError": true,
            "_meta": {USER_MESSAGE_META_KEY: "nope"}});
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookResult, &r).unwrap();
    }

    #[test]
    fn turn_pre_args_carry_the_kind_and_first_turn_flag() {
        assert_eq!(
            turn_pre_args(TurnKind::Inbound, true),
            serde_json::json!({"turn_kind": "inbound", "first_turn": true})
        );
        assert_eq!(
            turn_pre_args(TurnKind::TaskResult, false),
            serde_json::json!({"turn_kind": "task_result", "first_turn": false})
        );
    }

    #[test]
    fn turn_kind_strings() {
        assert_eq!(TurnKind::Inbound.as_str(), "inbound");
        assert_eq!(TurnKind::Scheduled.as_str(), "scheduled");
        assert_eq!(TurnKind::TaskResult.as_str(), "task_result");
    }

    /// Review focus 1: the shared `args` never gains `text` through one row, and a row that did not opt in never gets it.
    #[test]
    fn text_reaches_only_the_row_that_opted_in() {
        let args = turn_pre_args(TurnKind::Inbound, true);
        let with = turn_pre_row_payload(&args, Some("hi"), true);
        let without = turn_pre_row_payload(&args, Some("hi"), false);
        assert_eq!(with["text"], "hi");
        assert!(without.get("text").is_none());
        assert!(args.get("text").is_none(), "the shared args are untouched");
        let no_text = turn_pre_row_payload(&args, None, true);
        assert!(no_text.get("text").is_none(), "opted in but nothing to send");
    }

    #[test]
    fn row_payloads_validate_against_the_on_turn_pre_schema() {
        for (kind, first, text) in [
            (TurnKind::Inbound, true, Some("")),
            (TurnKind::Scheduled, true, Some("payload")),
            (TurnKind::TaskResult, false, None),
        ] {
            let p = turn_pre_row_payload(&turn_pre_args(kind, first), text, true);
            kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPreArgs, &p)
                .unwrap_or_else(|e| panic!("{e}"));
        }
    }

    #[test]
    fn turn_post_args_carry_the_kind_and_outcome() {
        assert_eq!(
            turn_post_args(TurnKind::Scheduled, "failed"),
            serde_json::json!({"turn_kind": "scheduled", "outcome": "failed"})
        );
    }

    #[test]
    fn post_text_and_reply_reach_only_the_row_that_opted_in() {
        let args = turn_post_args(TurnKind::Inbound, "completed");
        let with = turn_post_row_payload(&args, Some("hi"), Some("yo"), true);
        assert_eq!((&with["text"], &with["reply"]), (&"hi".into(), &"yo".into()));
        let without = turn_post_row_payload(&args, Some("hi"), Some("yo"), false);
        assert_eq!(without, args);
        assert_eq!(args.as_object().unwrap().len(), 2, "the shared args are untouched");
        let empty_reply = turn_post_row_payload(&args, None, Some(""), true);
        assert_eq!(empty_reply["reply"], "");
        assert!(empty_reply.get("text").is_none());
        let none = turn_post_row_payload(&args, None, None, true);
        assert_eq!(none, args);
    }

    #[test]
    fn row_payloads_validate_against_the_on_turn_post_schema() {
        for outcome in ["completed", "refused", "failed", "cancelled"] {
            for kind in [TurnKind::Inbound, TurnKind::Scheduled, TurnKind::TaskResult] {
                for (text, reply) in [(None, None), (Some("t"), None), (None, Some("")), (Some(""), Some("r"))] {
                    let p = turn_post_row_payload(&turn_post_args(kind, outcome), text, reply, true);
                    kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnTurnPostArgs, &p)
                        .unwrap_or_else(|e| panic!("{p}: {e}"));
                }
            }
        }
    }

    fn rec(received_audio: bool, outcome: HookOutcome, content: serde_json::Value) -> HookRecord {
        HookRecord {
            capability: "c".into(),
            hook: "kubeclaw/on_attachment",
            received_audio,
            content,
            meta: None,
            outcome,
        }
    }

    #[test]
    fn injected_content_skips_the_not_handled_reply() {
        let text = serde_json::json!([{"type": "text", "text": "hello"}]);
        let records = [
            rec(false, HookOutcome::Ok, serde_json::json!([])),
            rec(
                false,
                HookOutcome::Ok,
                serde_json::json!([{"type": "text", "text": "  "}]),
            ),
            rec(false, HookOutcome::Ok, serde_json::json!("")),
            rec(false, HookOutcome::Ok, serde_json::Value::Null),
            rec(false, HookOutcome::Ok, serde_json::json!({})),
            rec(false, HookOutcome::Ok, serde_json::json!(7)),
            rec(false, HookOutcome::Ok, text.clone()),
            rec(false, HookOutcome::Ok, serde_json::json!("a summary")),
        ];
        assert_eq!(
            injected_content(&records),
            vec![text, serde_json::json!("a summary")]
        );
    }

    #[test]
    fn audio_coverage_needs_a_text_block_from_a_capability_that_received_audio() {
        let text = serde_json::json!([{"type": "text", "text": "hello"}]);
        // A no-filter capability that got the audio and returned [] does not cover it.
        assert!(!audio_covered(&[rec(
            true,
            HookOutcome::Ok,
            serde_json::json!([])
        )]));
        // No records at all (nobody registered).
        assert!(!audio_covered(&[]));
        // An image captioner that got only the image does not count, even with text.
        assert!(!audio_covered(&[rec(false, HookOutcome::Ok, text.clone())]));
        // Whitespace-only text and non-text blocks do not count.
        assert!(!audio_covered(&[rec(
            true,
            HookOutcome::Ok,
            serde_json::json!([{"type": "text", "text": " \n\t"}, {"type": "image", "data": "x"}])
        )]));
        // A non-text block that merely carries a `text` field does not count.
        assert!(!audio_covered(&[rec(
            true,
            HookOutcome::Ok,
            serde_json::json!([{"type": "image", "text": "hello"}])
        )]));
        // Content that is not an array does not count.
        assert!(!audio_covered(&[rec(
            true,
            HookOutcome::Ok,
            serde_json::json!({"type": "text", "text": "hello"})
        )]));
        // A failed outcome does not count.
        assert!(!audio_covered(&[rec(
            true,
            HookOutcome::IsError,
            text.clone()
        )]));
        // A transcriber with text passes, alongside an empty captioner.
        assert!(audio_covered(&[
            rec(false, HookOutcome::Ok, serde_json::json!([])),
            rec(true, HookOutcome::Ok, text),
        ]));
    }

    #[test]
    fn sanitize_strips_bidi_and_zero_width_and_collapses_whitespace() {
        let raw = "  Too\u{202E}  big\u{200B}\n\tfile\u{FEFF} \u{2066}x\u{2069} ";
        assert_eq!(
            sanitize_user_message(raw).as_deref(),
            Some("Too big file x")
        );
    }

    #[test]
    fn sanitize_composes_across_a_stripped_format_character() {
        assert_eq!(
            sanitize_user_message("e\u{200B}\u{301}").as_deref(),
            Some("\u{e9}")
        );
    }

    #[test]
    fn sanitize_nfc_normalises() {
        // e + combining acute -> precomposed U+00E9
        assert_eq!(sanitize_user_message("e\u{301}").as_deref(), Some("\u{e9}"));
    }

    #[test]
    fn sanitize_truncates_by_characters_not_bytes() {
        let raw = "\u{e9}".repeat(500); // 2 bytes each
        let out = sanitize_user_message(&raw).unwrap();
        assert_eq!(out.chars().count(), USER_MESSAGE_MAX_CHARS);
    }

    #[test]
    fn sanitize_blank_after_stripping_is_none() {
        assert_eq!(sanitize_user_message(""), None);
        assert_eq!(
            sanitize_user_message(" \n\t\u{200B}\u{202E}\u{0007} "),
            None
        );
    }

    #[test]
    fn sanitize_drops_other_control_characters() {
        assert_eq!(
            sanitize_user_message("a\u{0000}b\u{001B}[31mc").as_deref(),
            Some("ab[31mc")
        );
    }

    #[test]
    fn hook_failed_debug_and_display_omit_the_message() {
        let e = HookFailed::new(
            "stt".into(),
            "secret words".into(),
            "hook x on capability 'stt' failed: capability returned isError: true".into(),
        );
        assert!(!format!("{e:?}").contains("secret"));
        assert!(!e.to_string().contains("secret"));
        assert_eq!(e.wire_text(), "stt: secret words");
    }
}
