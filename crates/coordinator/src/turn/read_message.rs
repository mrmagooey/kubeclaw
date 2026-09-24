//! `kubeclaw/read_message`: the coordinator built-in that pages back the
//! full text of a stored row `context::render` elided behind its
//! `"...full content retained as message <id>..."` marker (M2d part 2,
//! docs/specs/2026-09-24-v2-m2d-findings.md). Registered as a `BuiltinTool`
//! next to `kubeclaw/schedule_turn`.

use std::sync::Arc;

use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::conversation::Role as StoreRole;

use super::context;
use super::tools::{authorize_capability, authorize_tool, BuiltinTool, CallMeta};
use super::TurnContext;

pub const READ_MESSAGE_TOOL: &str = "kubeclaw/read_message";

/// F4: the ONE error text for a missing row, a row in another conversation,
/// and a row the caller may not read -- never distinguished, so the model
/// (or a hostile principal probing offsets) learns nothing about what
/// exists elsewhere.
pub const NO_SUCH_MESSAGE: &str = "no such message in this conversation";

/// F8: bounds the header line's own length regardless of how large `id`,
/// `offset`, `end`, `total` and the `next_offset` echo get -- worst case is
/// `[message <19-digit i64::MAX> (assistant) chars <20-digit usize::MAX>..<20> \
/// of <20>; next_offset=<20>]` (148 chars), rounded up with margin. Checked
/// by this module's own `the_header_never_exceeds_header_max_chars` test.
const HEADER_MAX_CHARS: usize = 160;

const READ_MESSAGE_DESCRIPTION: &str = "Reads back the full content of a message this \
     conversation already received, when a tool result or a user message was too large to \
     show in full -- you will see a marker like \"[... N chars elided; full content retained \
     as message <id> ...]\" in place of the missing middle. Call this with that <id> as \
     message_id to retrieve it, paging by character offset if the content is still too large \
     for one call: pass the returned next_offset as your next call's offset. The reply's \
     first line is a header showing the byte range and total size; the rest is the raw text.";

/// The maximum page text this call can return, given the current turn's
/// parallel tool-call batch size (F3): `render`'s own per-result budget for
/// that batch, less this module's fixed header allowance, so a page it
/// hands back can never itself trip `render`'s cap on a later prompt.
fn max_page_chars(window: u32, group_size: usize) -> usize {
    (context::render_budget_chars(window) / group_size.max(1)).saturating_sub(HEADER_MAX_CHARS)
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

/// Re-authorizes the tool that PRODUCED a `Tool`-role row (F6) -- the same
/// registry/built-in -> `tool:<name>` vs capability -> `capability:<name>`
/// distinction `authorize_tool`/`authorize_capability` already encode, but
/// resolved here from nothing but `name` and the database: this builtin
/// captures no `CapabilityClient`/keyring, so it cannot re-list a
/// capability's tools over the network the way `visible_tool_list` does.
///
/// A registry or built-in tool's model-visible name is never qualified
/// (`qualify` -- `turn/tools.rs` -- is called ONLY for a capability tool),
/// so `name` is capability-produced iff it is an unambiguous
/// `"<capability row's name>__"` prefix match against exactly one
/// currently-registered capability -- never derived by splitting `name`
/// itself apart (two capabilities named `a` and `a__b` could otherwise both
/// plausibly "explain" `a__b__c`).
///
/// Controller ruling (binding): if ZERO or MORE THAN ONE capability
/// matches, the row must NOT be treated as authorized through the
/// capability path -- this falls through to `authorize_tool(name)` instead,
/// which will then correctly fail for a name that matches no
/// registry/builtin tool either. That fallback is safe ONLY because no
/// `tool:<a>__<b>` grant is ever provisioned in this system; it is not a
/// second authorization path for capability-shaped names, just
/// fail-closed-on-ambiguity reusing the ordinary tool check.
async fn producing_tool_still_authorized(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    name: &str,
) -> anyhow::Result<bool> {
    let capabilities = kubeclaw_store::capability::load_all_capability_manifests(pool).await?;
    let mut matches = capabilities
        .iter()
        .filter(|c| name.starts_with(&format!("{}__", c.name)));
    if let Some(only) = matches.next() {
        if matches.next().is_none() {
            return authorize_capability(policy, ctx, &only.name).await;
        }
    }
    authorize_tool(policy, ctx, name).await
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
        let Some(message_id) = arguments["message_id"].as_i64() else {
            anyhow::bail!("message_id is required");
        };
        let offset = arguments["offset"].as_u64().unwrap_or(0) as usize;
        let max_page = max_page_chars(self.window, meta.group_size);
        let length = arguments["length"]
            .as_u64()
            .map(|n| n as usize)
            .unwrap_or(max_page)
            .min(max_page);

        let Some(row) =
            kubeclaw_store::conversation::load_message(&self.pool, ctx.conversation, message_id)
                .await?
        else {
            tracing::warn!(
                message_id,
                conversation = %ctx.conversation.0,
                "read_message: no such row in this conversation"
            );
            anyhow::bail!(NO_SUCH_MESSAGE);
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
                anyhow::bail!(NO_SUCH_MESSAGE);
            }
        }

        let Some(text) = context::extract_text(&row) else {
            anyhow::bail!(NO_SUCH_MESSAGE);
        };
        let total = text.chars().count();
        let (page, end) = page_of(&text, offset, length);
        let next_or_end = if end >= total {
            "end".to_string()
        } else {
            format!("next_offset={end}")
        };
        let header = format!(
            "[message {} ({}) chars {}..{} of {}; {}]",
            row.id,
            row.role.as_db_str(),
            offset,
            end,
            total,
            next_or_end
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
    fn the_header_never_exceeds_header_max_chars() {
        let header = format!(
            "[message {} (assistant) chars {}..{} of {}; next_offset={}]",
            i64::MAX,
            usize::MAX,
            usize::MAX,
            usize::MAX,
            usize::MAX
        );
        assert!(
            header.chars().count() <= HEADER_MAX_CHARS,
            "header was {} chars: {header}",
            header.chars().count()
        );
    }
}
