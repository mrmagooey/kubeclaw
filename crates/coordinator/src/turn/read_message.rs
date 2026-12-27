//! `kubeclaw/read_message`: the coordinator built-in that pages back the
//! full text of a stored row `context::render` elided behind its
//! `"...full content retained as message <id>..."` marker (M2d part 2,
//! docs/specs/2026-09-24-v2-m2d-findings.md). Registered as a `BuiltinTool`
//! next to `kubeclaw/schedule_turn`.

use std::sync::Arc;

use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::conversation::Role as StoreRole;

use super::context;
use super::tools::{authorize_capability_tool, authorize_tool, BuiltinTool, CallMeta};
use super::TurnContext;
use crate::turn::tools::user_bail;

pub const READ_MESSAGE_TOOL: &str = "kubeclaw/read_message";

/// F4: the ONE error text for a missing row, a row in another conversation,
/// and a row the caller may not read -- never distinguished, so the model
/// (or a hostile principal probing offsets) learns nothing about what
/// exists elsewhere.
pub const NO_SUCH_MESSAGE: &str = "no such message in this conversation";

/// F3/F8: `max_page_chars` can be 0 when `render`'s per-result share of the
/// window, divided across a large parallel tool-call batch (`group_size`),
/// no longer leaves room for even the fixed `HEADER_MAX_CHARS` allowance
/// (e.g. the 64k minimum window with `group_size` around 200 or more).
/// `call()` returns this BEFORE touching the database (see its own
/// ordering comment), so it reveals nothing about whether `message_id`
/// exists -- it is a batch-shape problem, not a lookup result.
pub const TOO_MANY_TOOL_CALLS_TO_PAGE: &str =
    "too many tool calls in this batch to page a message; call kubeclaw/read_message on its own";

/// F8: bounds the header line's own length regardless of how large `id`,
/// `offset`, `end`, `total` and the `next_offset` echo get, and how long the
/// sender label is -- worst case is `[message <19-digit i64::MAX> (user, from
/// "<64-char name>~<8 hex>") chars <20-digit usize::MAX>..<20> of <20>;
/// next_offset=<20>]` (225 chars), rounded up with margin. Checked by this
/// module's own `the_header_never_exceeds_header_max_chars` tests.
const HEADER_MAX_CHARS: usize = 256;

const READ_MESSAGE_DESCRIPTION: &str = "Reads back the full content of a message this \
     conversation already received, when a tool result or a user message was too large to \
     show in full -- you will see a marker like \"[... N chars elided; full content retained \
     as message <id> ...]\" in place of the missing middle. Call this with that <id> as \
     message_id to retrieve it, paging by character offset if the content is still too large \
     for one call: pass the returned next_offset as your next call's offset. The reply's \
     first line is a header showing the char range and total size; the rest is the raw text.";

/// The maximum page text this call can return, given the current turn's
/// parallel tool-call batch size (F3): `render`'s own per-result budget for
/// that batch, less this module's fixed header allowance, so a page it
/// hands back can never itself trip `render`'s cap on a later prompt.
fn max_page_chars(window: u32, group_size: usize) -> usize {
    (context::render_budget_chars(window) / group_size.max(1)).saturating_sub(HEADER_MAX_CHARS)
}

/// The `length` this call actually pages with: the caller's request (or
/// `max_page` when none was given), clamped to `max_page` so a page can
/// never itself need re-capping, then floored at 1 so `length: 0` with
/// `offset < total` can never come back with `next_offset` equal to the
/// same `offset` -- which would make a caller that mechanically follows
/// `next_offset` loop forever instead of making forward progress.
///
/// The floor is only reachable when `max_page >= 1` -- `call()` rejects
/// `max_page == 0` (`TOO_MANY_TOOL_CALLS_TO_PAGE`) before this is ever
/// called, so flooring at 1 here can never itself exceed `max_page` and
/// silently reopen the re-capping problem the clamp exists to prevent.
fn effective_length(requested: Option<u64>, max_page: usize) -> usize {
    debug_assert!(max_page >= 1, "call() must reject max_page == 0 first");
    requested
        .map(|n| n as usize)
        .unwrap_or(max_page)
        .min(max_page)
        .max(1)
}

/// Pure paging arithmetic (F2/F7/F8) over `text`'s Unicode scalar chars.
/// Returns `(page_text, end)`; `end >= text.chars().count()` is the
/// "nothing more to page" signal `call()`'s header formats as `end` rather
/// than `next_offset=<end>`. An `offset` past the end is not an error: the
/// page comes back empty and `end` equals `total`.
fn page_of(text: &str, offset: usize, length: usize) -> (String, usize) {
    let total = text.chars().count();
    let end = offset.saturating_add(length).min(total);
    let page: String = text
        .chars()
        .skip(offset)
        .take(end.saturating_sub(offset))
        .collect();
    (page, end)
}

/// The single place the F8 header line is built, so
/// `the_header_never_exceeds_header_max_chars` exercises the SAME format
/// string `call()` actually sends, rather than a hand-maintained copy that
/// could silently drift out of sync with it. `end >= total` is the
/// "nothing more to page" signal, formatted as `end` rather than
/// `next_offset=<end>` -- see `page_of`.
fn format_header(
    message_id: i64,
    role: &str,
    from: Option<&str>,
    offset: usize,
    end: usize,
    total: usize,
) -> String {
    let next_or_end = if end >= total {
        "end".to_string()
    } else {
        format!("next_offset={end}")
    };
    let who = match from {
        Some(label) => format!("{role}, from {label}"),
        None => role.to_string(),
    };
    format!("[message {message_id} ({who}) chars {offset}..{end} of {total}; {next_or_end}]")
}

/// A registry or built-in tool's model-visible name is never qualified
/// (`qualify` -- `turn/tools.rs` -- is called ONLY for a capability tool),
/// so `name` is capability-produced iff it is an unambiguous
/// `"<capability row's name>__"` prefix match against exactly one
/// currently-registered capability -- never derived by splitting `name`
/// itself apart (two capabilities named `a` and `a__b` could otherwise both
/// plausibly "explain" `a__b__c`).
///
/// The pure part of that resolution: `name` matches a capability iff it is
/// an unambiguous `"<capability>__"` prefix match against EXACTLY ONE entry
/// of `capabilities` -- `None` on zero matches (not capability produced) or
/// more than one (ambiguous, fail closed), never on a bare string prefix
/// without the `__` separator (`"ab"` must not match `"abc__x"`).
fn unique_capability_prefix<'a>(name: &str, capabilities: &'a [String]) -> Option<&'a str> {
    let mut matches = capabilities
        .iter()
        .filter(|c| name.starts_with(&format!("{c}__")));
    let only = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(only.as_str())
}

/// Re-authorizes the tool that PRODUCED a `Tool`-role row (F6) -- the same
/// registry/built-in -> `tool:<name>` vs capability -> `capability:<name>/<tool>`
/// distinction `authorize_tool`/`authorize_capability_tool` already encode, but
/// resolved here from nothing but `name` and the database: this builtin
/// captures no `CapabilityClient`/keyring, so it cannot re-list a
/// capability's tools over the network the way `visible_tool_list` does.
///
/// Controller ruling (binding): if `unique_capability_prefix` finds ZERO or
/// MORE THAN ONE capability match, the row must NOT be treated as
/// authorized through the capability path -- this falls through to
/// `authorize_tool(name)` instead, which will then correctly fail for a
/// name that matches no registry/builtin tool either. That fallback is safe
/// ONLY because no `tool:<a>__<b>` grant is ever provisioned in this
/// system; it is not a second authorization path for capability-shaped
/// names, just fail-closed-on-ambiguity reusing the ordinary tool check.
async fn producing_tool_still_authorized(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    name: &str,
) -> anyhow::Result<bool> {
    let capabilities = kubeclaw_store::capability::load_all_capability_manifests(pool).await?;
    let names: Vec<String> = capabilities.into_iter().map(|c| c.name).collect();
    match unique_capability_prefix(name, &names) {
        Some(cap_name) => {
            // The raw tool name is what follows `<cap>__` (`unique_capability_prefix` matched exactly that prefix).
            let raw = &name[cap_name.len() + 2..];
            authorize_capability_tool(policy, ctx, cap_name, raw, None).await
        }
        None => authorize_tool(policy, ctx, name, None).await,
    }
}

pub struct ReadMessageBuiltin {
    pool: sqlx::PgPool,
    policy: Arc<dyn PolicyEngine + Send + Sync>,
    window: u32,
}

impl ReadMessageBuiltin {
    pub fn new(
        pool: sqlx::PgPool,
        policy: Arc<dyn PolicyEngine + Send + Sync>,
        window: u32,
    ) -> Self {
        Self {
            pool,
            policy,
            window,
        }
    }
}

#[async_trait::async_trait]
impl BuiltinTool for ReadMessageBuiltin {
    fn name(&self) -> &'static str {
        READ_MESSAGE_TOOL
    }

    fn description(&self) -> &'static str {
        READ_MESSAGE_DESCRIPTION
    }

    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "message_id": {
                    "type": "integer",
                    "description": "The retained message id from a render marker, e.g. \"...retained as message 42...\"."
                },
                "offset": {
                    "type": "integer",
                    "description": "Char offset to start reading from (0-based). Defaults to 0."
                },
                "length": {
                    "type": "integer",
                    "description": "Max chars to return. Defaults to, and is clamped to, this call's page size."
                }
            },
            "required": ["message_id"]
        })
    }

    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        // Computed FIRST, before any DB query (controller ruling): a batch
        // too large to leave this call any page budget at all is rejected
        // here, before `load_message` ever runs, so the rejection reveals
        // nothing about whether `message_id` exists.
        let max_page = max_page_chars(self.window, meta.group_size);
        if max_page == 0 {
            user_bail!(TOO_MANY_TOOL_CALLS_TO_PAGE);
        }

        let Some(message_id) = arguments["message_id"].as_i64() else {
            user_bail!("message_id is required");
        };
        let offset = arguments["offset"].as_u64().unwrap_or(0) as usize;
        let length = effective_length(arguments["length"].as_u64(), max_page);

        let Some(row) =
            kubeclaw_store::conversation::load_message(&self.pool, ctx.conversation, message_id)
                .await?
        else {
            tracing::warn!(
                message_id,
                conversation = %ctx.conversation.0,
                "read_message: no such row in this conversation"
            );
            user_bail!(NO_SUCH_MESSAGE);
        };

        if row.role == StoreRole::Tool {
            let tool_use_id = context::tool_result_block(&row.content)
                .and_then(|b| b["tool_use_id"].as_str())
                .map(str::to_string);
            let authorized = match tool_use_id {
                Some(id) => {
                    match kubeclaw_store::conversation::find_tool_use_name(
                        &self.pool,
                        ctx.conversation,
                        &id,
                    )
                    .await?
                    {
                        Some(name) => {
                            producing_tool_still_authorized(
                                &self.pool,
                                self.policy.as_ref(),
                                ctx,
                                &name,
                            )
                            .await?
                        }
                        None => false,
                    }
                }
                None => false,
            };
            if !authorized {
                tracing::warn!(
                    message_id,
                    conversation = %ctx.conversation.0,
                    "read_message: producing tool is no longer authorized"
                );
                user_bail!(NO_SUCH_MESSAGE);
            }
        }

        let Some(text) = context::extract_text(&row) else {
            user_bail!(NO_SUCH_MESSAGE);
        };
        let total = text.chars().count();
        let (page, end) = page_of(&text, offset, length);
        let from = super::speaker::header_label(&row, ctx.conversation.0);
        let header = format_header(
            row.id,
            row.role.as_db_str(),
            from.as_deref(),
            offset,
            end,
            total,
        );
        tracing::debug!(
            message_id,
            conversation = %ctx.conversation.0,
            offset,
            served = page.chars().count(),
            total,
            "read_message: page served"
        );
        Ok(serde_json::json!({
            "content": [{"type": "text", "text": format!("{header}\n{page}")}],
            "isError": false,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_of_returns_the_whole_text_when_length_covers_it() {
        let (page, end) = page_of("hello world", 0, 100);
        assert_eq!(page, "hello world");
        assert_eq!(end, 11);
    }

    #[test]
    fn page_of_clamps_length_to_what_remains() {
        let (page, end) = page_of("hello world", 6, 100);
        assert_eq!(page, "world");
        assert_eq!(end, 11);
    }

    #[test]
    fn page_of_respects_multi_byte_char_boundaries() {
        let text = "日本語abc";
        let (page, end) = page_of(text, 1, 2);
        assert_eq!(page, "本語", "chars 1 and 2, not bytes 1..2");
        assert_eq!(end, 3);
    }

    #[test]
    fn page_of_past_the_end_is_empty_and_not_an_error() {
        let (page, end) = page_of("short", 5, 10);
        assert_eq!(page, "");
        assert_eq!(end, 5);
        let (page2, end2) = page_of("short", 999, 10);
        assert_eq!(page2, "");
        assert_eq!(end2, 5, "end is clamped to total, never past it");
    }

    #[test]
    fn max_page_chars_matches_renders_per_result_budget_for_common_group_sizes() {
        let window = context::MIN_CONTEXT_WINDOW_TOKENS;
        for group_size in [1usize, 2, 5] {
            let per_result_budget = context::render_budget_chars(window) / group_size;
            assert_eq!(
                max_page_chars(window, group_size),
                per_result_budget - HEADER_MAX_CHARS
            );
        }
    }

    #[test]
    fn max_page_chars_follows_the_constant() {
        let window = context::MIN_CONTEXT_WINDOW_TOKENS;
        let budget = context::render_budget_chars(window);
        assert_eq!(max_page_chars(window, 1), budget - HEADER_MAX_CHARS);
        assert_eq!(max_page_chars(window, 4), budget / 4 - HEADER_MAX_CHARS);
        assert_eq!(max_page_chars(window, budget / HEADER_MAX_CHARS), 0);
    }

    #[test]
    fn max_page_chars_is_zero_at_the_minimum_window_with_a_large_group_size() {
        // At the minimum window, a group size whose per-result share is
        // at most HEADER_MAX_CHARS leaves no room for any page text at all --
        // this is the batch shape call() must reject before touching the
        // database.
        let window = context::MIN_CONTEXT_WINDOW_TOKENS;
        let group = context::render_budget_chars(window) / HEADER_MAX_CHARS;
        assert_eq!(max_page_chars(window, group), 0);
    }

    #[test]
    fn the_header_never_exceeds_header_max_chars() {
        // `end < total` is required to hit the longer `next_offset=<n>`
        // form rather than the shorter `end` one, so `end` is `total - 1`
        // here rather than `usize::MAX` itself -- both have the same digit
        // count, so this is still the worst case for length.
        let header = format_header(
            i64::MAX,
            "assistant",
            None,
            usize::MAX,
            usize::MAX - 1,
            usize::MAX,
        );
        assert!(
            header.chars().count() <= HEADER_MAX_CHARS,
            "header was {} chars: {header}",
            header.chars().count()
        );
    }

    #[test]
    fn the_labelled_header_never_exceeds_header_max_chars() {
        let label = super::super::speaker::sender_label(
            Some(&format!("{}\u{200B}", "n".repeat(64))),
            None,
            Some(uuid::Uuid::from_u128(1)),
            uuid::Uuid::nil(),
        );
        let header = format_header(
            i64::MAX,
            "user",
            Some(&label),
            usize::MAX,
            usize::MAX - 1,
            usize::MAX,
        );
        assert!(header.chars().count() <= 225, "{header}");
        assert!(header.chars().count() <= HEADER_MAX_CHARS, "{header}");
    }

    #[test]
    fn format_header_with_a_label_and_without() {
        assert_eq!(
            format_header(7, "user", Some("\"alice\""), 0, 5, 20),
            "[message 7 (user, from \"alice\") chars 0..5 of 20; next_offset=5]"
        );
        assert_eq!(
            format_header(7, "user", Some("unverified unknown"), 5, 20, 20),
            "[message 7 (user, from unverified unknown) chars 5..20 of 20; end]"
        );
        assert_eq!(
            format_header(7, "user", None, 0, 5, 20),
            "[message 7 (user) chars 0..5 of 20; next_offset=5]"
        );
    }

    #[test]
    fn format_header_uses_end_when_there_is_nothing_more_to_page() {
        let header = format_header(1, "user", None, 0, 5, 5);
        assert_eq!(header, "[message 1 (user) chars 0..5 of 5; end]");
    }

    #[test]
    fn format_header_uses_next_offset_when_more_remains() {
        let header = format_header(1, "tool", None, 0, 5, 20);
        assert_eq!(header, "[message 1 (tool) chars 0..5 of 20; next_offset=5]");
    }

    #[test]
    fn effective_length_defaults_to_max_page_when_not_requested() {
        assert_eq!(effective_length(None, 100), 100);
    }

    #[test]
    fn effective_length_clamps_a_too_large_request_to_max_page() {
        assert_eq!(effective_length(Some(1_000), 100), 100);
    }

    #[test]
    fn effective_length_passes_through_a_request_within_bounds() {
        assert_eq!(effective_length(Some(50), 100), 50);
    }

    #[test]
    fn effective_length_floors_a_zero_request_at_one_so_paging_always_progresses() {
        assert_eq!(
            effective_length(Some(0), 100),
            1,
            "length: 0 must never produce next_offset == offset, or a caller \
             that follows next_offset loops forever"
        );
    }

    #[test]
    fn unique_capability_prefix_matches_a_single_candidate() {
        let capabilities = vec!["echo".to_string()];
        assert_eq!(
            unique_capability_prefix("echo__ping", &capabilities),
            Some("echo")
        );
    }

    #[test]
    fn unique_capability_prefix_is_none_on_zero_matches() {
        let capabilities = vec!["echo".to_string()];
        assert_eq!(unique_capability_prefix("secret_tool", &capabilities), None);
    }

    #[test]
    fn unique_capability_prefix_is_none_on_ambiguous_matches() {
        // Both "a" and "a__b" are plausible prefixes of "a__b__c" -- the
        // controller ruling requires failing closed rather than guessing.
        let capabilities = vec!["a".to_string(), "a__b".to_string()];
        assert_eq!(unique_capability_prefix("a__b__c", &capabilities), None);
    }

    #[test]
    fn unique_capability_prefix_requires_the_double_underscore_separator() {
        // "ab" is a string prefix of "abc__x" but not an "ab__"-separated
        // one, so it must not match.
        let capabilities = vec!["ab".to_string()];
        assert_eq!(unique_capability_prefix("abc__x", &capabilities), None);
    }
}
