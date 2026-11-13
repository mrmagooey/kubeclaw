//! Docs gate for hook extensions (reply hook, turn metadata, credentials on on_turn_pre). No cluster: string presence in the
//! shipped docs, whitespace-normalised, plus the stale phrases that must be gone.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
    std::fs::read_to_string(root.join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}

const INCLUDE_TEXT_ERROR: &str =
    "hook_config include_text is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_turn_post, not {hook}";
const ON_ERROR_ERROR: &str =
    "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {hook}";
/// The message as the 0.1.0 reply-hook changelog entry recorded it, before `on_tool_call` joined the list.
const ON_ERROR_ERROR_AT_REPLY_HOOK: &str =
    "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_tool_result, not {hook}";
const INCLUDE_METADATA_ERROR: &str = "hook_config include_metadata is only allowed on kubeclaw.on_turn_post, not {hook}";
const SUPERSEDED: &str = "Superseded: pre-send reply veto is `kubeclaw.on_turn_reply` (2026-10-23-v2-hook-extensions.md); covered turns do not stream.";

#[test]
fn the_author_guide_documents_reply_hooks_metadata_and_the_credential_header() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "## 5n-2. Reply hooks: vetoing or rewriting the reply",
            "`kubeclaw.on_turn_reply` (preferred) or `kubeclaw/on_turn_reply`",
            "crates/proto/schemas/hook-on-turn-reply-args.schema.json",
            "at most 65536 bytes",
            "`<cap>: <message>`",
            "`<cap>: reply declined`",
            "`reply withheld: guard <cap> unavailable`",
            "`reply withheld by <cap>`",
            "closed reply guard withholds every covered reply",
            "Covered turns do not stream.",
            "a principal revoked mid-turn still has its reply sent to the snapshotted reply hook",
            "hold what the user saw",
            "Not guarded: refused, failed, cancelled and timed-out endings",
            "install at most one redacting guard per principal",
            "`reply_denied`",
            "`reply_guard_failed`",
            "`reply_replaced`",
            "`reply_ambiguous`",
            "`reply-deny`",
            INCLUDE_TEXT_ERROR,
            ON_ERROR_ERROR,
            INCLUDE_METADATA_ERROR,
            "admin registry hook include_metadata widened",
            "`tools_truncated: true` when more ran",
            "`kubeclaw/unknown_tool`",
            "input tokens count the repeated prefix of every call",
            "compaction summaries are not counted",
            "the six turn-path hooks",
            "also receives, on a direct turn only and best effort, the user's credential token in the `x-kubeclaw-user-credentials` header",
            "`_meta[\"kubeclaw/user_services\"]`",
        ],
    );
    for stale in [
        "there is no reply veto",
        "only for the four turn-path hooks",
        "hook_config include_text is only allowed on kubeclaw.on_turn_pre and kubeclaw.on_turn_post, not {hook}",
        "hook_config on_error is only allowed on kubeclaw.on_turn_pre and kubeclaw.on_tool_result, not {hook}",
    ] {
        assert!(!doc.contains(stale), "capability-author-guide.md still says: {stale}");
    }
}

#[test]
fn the_server_guide_has_the_hook_row_the_keys_the_policy_and_the_covered_turn_paragraph() {
    let doc = read_norm("docs/capability-server-guide.md");
    assert_mentions(
        "capability-server-guide.md",
        &doc,
        &[
            "| `kubeclaw.on_turn_reply` |",
            "x-kubeclaw-user-credentials",
            "`tools`, `usage` (and `tools_truncated`) only when it sets `include_metadata`",
            "`include_metadata` (boolean, default false) is for `on_turn_post` only",
            "`budget_secs` (1 to 120) is for seven hooks: the six turn-path hooks and `on_task_complete`",
            INCLUDE_TEXT_ERROR,
            INCLUDE_METADATA_ERROR,
            "The failure policy is fixed per hook kind except for the four guard hooks.",
            "`on_turn_pre` (default open), `on_tool_result` (default closed), `on_turn_reply` (default closed) and `on_tool_call` (default closed) take a per-capability `hook_config` `on_error`",
            "**Covered turns.**",
            "the turn sends no `OutboundChunk` at all",
            "a principal revoked mid-turn still has its reply sent to the snapshotted reply hook",
        ],
    );
    for stale in [
        "The failure policy is fixed per hook kind except for the two guard hooks.",
        "except for the three guard hooks.",
        "is for the four turn-path hooks only",
    ] {
        assert!(!doc.contains(stale), "capability-server-guide.md still says: {stale}");
    }
}

#[test]
fn install_documents_what_hooks_can_see_and_the_covered_turn_behaviour() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "`include_metadata: true` on `kubeclaw.on_turn_post`",
            "admin registry hook include_metadata widened",
            "`kubeclaw.on_turn_pre` also receives the user's credential token",
            "### Reply hooks",
            "Covered turns do not stream.",
            "a down reply guard withholds every covered reply",
            "`on_error` is allowed on those two hooks, on `kubeclaw.on_turn_reply` and on `kubeclaw.on_tool_call` only",
            "Register a manifest carrying `kubeclaw.on_turn_reply` or `include_metadata` only after the coordinator upgrade.",
        ],
    );
}

#[test]
fn the_older_specs_point_at_the_new_one() {
    let guard = read_norm("docs/specs/2026-10-22-v2-guard-hooks.md");
    assert!(guard.matches(SUPERSEDED).count() == 2, "both the non-goal and the section 9 bullet carry the pointer");
    for stale in ["A pre-send reply veto (G10b). Reply text is already streamed", "Reply text that the model has already streamed (G10b)."] {
        assert!(!guard.contains(stale), "guard-hooks spec still says: {stale}");
    }
    let creds = read_norm("docs/specs/2026-10-18-v2-capability-user-credentials.md");
    assert_mentions(
        "capability-user-credentials spec",
        &creds,
        &[
            "tasks and gateway calls carrying user credentials",
            "`on_turn_pre` (only) carries them since the hook-extensions spec, best effort and direct turns only.",
        ],
    );
    assert!(!creds.contains("hooks, tasks and gateway calls carrying user credentials"));
}

#[test]
fn the_changelog_records_the_hook_the_keys_and_the_behaviour_changes() {
    let log = read_norm("CHANGELOG.md");
    let top = &log[log.find("## [0.1.0]").expect("0.1.0 section")..];
    assert_mentions(
        "CHANGELOG.md [0.1.0]",
        top,
        &[
            "Hook extensions: a new hook `kubeclaw.on_turn_reply`",
            "`reply_denied`",
            "`reply_ambiguous`",
            "`include_metadata`",
            "`x-kubeclaw-user-credentials`",
            "A turn covered by a reply hook no longer streams",
            "`StreamEvent::Usage` has a new field `output_tokens`",
            INCLUDE_TEXT_ERROR,
            ON_ERROR_ERROR_AT_REPLY_HOOK,
            INCLUDE_METADATA_ERROR,
        ],
    );
}

#[test]
fn the_conformance_hook_flag_accepts_on_turn_reply_in_both_spellings() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "[--hook kubeclaw.on_attachment|kubeclaw.on_turn_pre|kubeclaw.on_turn_post|kubeclaw.on_tool_result|kubeclaw.on_turn_reply|kubeclaw.on_tool_call|kubeclaw.on_task_complete]",
            "`kubeclaw.on_tool_result`, `kubeclaw/on_tool_result`, `kubeclaw.on_turn_reply`, `kubeclaw/on_turn_reply`, `kubeclaw.on_tool_call`, `kubeclaw/on_tool_call`, `kubeclaw.on_task_complete` or `kubeclaw/on_task_complete` (nothing else; a usage error otherwise)",
            "for `on_turn_reply` `{\"turn_kind\":\"inbound\",\"reply\":...,\"text\":...}`",
        ],
    );
    assert!(
        !doc.contains("`kubeclaw.on_tool_result` or `kubeclaw/on_tool_result` (nothing else"),
        "author guide still lists --hook without on_turn_reply"
    );
}

#[test]
fn the_credential_token_rules_cover_on_turn_pre_and_the_disclosures_are_complete() {
    let guide = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &guide,
        &[
            "on `tools/call` and, for a capability that declares `user_credentials`, on `kubeclaw.on_turn_pre` (direct turns only, best effort), never on `initialize`",
            "rides on `tools/call` and on `kubeclaw.on_turn_pre` (direct turn only, best effort) and on no other hook",
            "never put in what you return, because returned context is injected into the model's prompt",
            "(and on `kubeclaw.on_turn_pre`, direct turns only, best effort)",
            "the separate `include_metadata` opt-in adds tool names, outcomes and durations, never arguments or results",
            "If you store `text`, `reply` or the `tools`/`usage` metadata, declare",
        ],
    );
    for stale in ["The token is sent on `tools/call` only", "rides on `tools/call` only"] {
        assert!(!guide.contains(stale), "capability-author-guide.md still says: {stale}");
    }
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "A `kubeclaw.on_turn_reply` hook is different: it always receives `reply`",
            "because declaring the hook is the opt-in",
            "Its `text` field (the inbound user text) is still opt-in through `include_text`",
            "never log, cache, forward it or put it in what it returns",
            "\"Rules for the token\"",
            "a replacement is limited to 65536 bytes",
            "when two or more guards replace the same reply the reply is withheld",
            "the separate `include_metadata` opt-in adds tool names, outcomes and durations, never arguments or results",
        ],
    );
}
