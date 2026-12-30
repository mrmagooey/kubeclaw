//! Docs gate for guard hooks. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm};

#[test]
fn author_guide_documents_guard_hooks() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "## 5n-1. Guard hooks: vetoing a message and filtering tool results",
            "kubeclaw.on_tool_result",
            "`kubeclaw.on_tool_result` (preferred) or `kubeclaw/on_tool_result`",
            "\"on_error\": \"open\"",
            "\"on_error\": \"closed\"",
            "`include_content` | boolean | `on_tool_result` only | false |",
            "_meta[\"kubeclaw/verdict\"]",
            "| `\"deny\"` | veto | `on_turn_pre`, `on_tool_result`, `on_tool_call` |",
            "| `\"replace\"` | replace the tool result with your text blocks | `on_tool_result` only |",
            "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {hook}",
            "hook_config on_error must be \"open\" or \"closed\"",
            "hook_config include_content is only allowed on kubeclaw.on_tool_result, not {hook}",
            "admin registry hook include_content widened",
            "tool result withheld by <cap>",
            "tool result withheld: guard <cap> unavailable",
            "<cap>: message declined",
            "<cap>: guard unavailable",
            "kubeclaw/tool_use_id",
            "tool arguments are never sent",
            "install at most one redacting guard per principal",
            "bind guards to every principal",
            "a replacement text is trusted and is not re-scanned by peer guards",
            "the user's message is no longer stored when a guard vetoes it",
            "receive every message text, including one another guard denies",
            "on_turn_post receives neither text nor reply after a guard deny",
            "`kubeclaw/user_message` is not honoured on `on_tool_result`",
            "guard:<capability>",
            "turn_denied",
            "turn_guard_failed",
            "result_denied",
            "result_replaced",
            "result_guard_failed",
            "result_ambiguous",
            "The workload gateway: a tool call a capability makes through `/mcp` (service mode included) is shown to the `on_tool_call` guards before the callee is dialled",
            "A guard outage permanently withholds a background task result",
            "guard-withhold",
            "guard-redact",
            "guard-deny",
        ],
    );
}

#[test]
fn server_guide_documents_the_hook_and_replaces_the_fixed_policy_sentence() {
    let doc = read_norm("docs/capability-server-guide.md");
    assert_mentions(
        "capability-server-guide.md",
        &doc,
        &[
            "| `kubeclaw.on_tool_result` |",
            "The failure policy is fixed per hook kind except for the four guard hooks.",
            "`on_turn_pre` (default open), `on_tool_result` (default closed), `on_turn_reply` (default closed) and `on_tool_call` (default closed) take a per-capability `hook_config` `on_error`",
            "decides only what a malfunction does and never overrides a verdict",
        ],
    );
    assert!(
        !doc.contains("You cannot change it, because the manifest has nowhere to carry an override"),
        "the old sentence is false now and must be gone"
    );
}

#[test]
fn install_guide_has_the_guard_note() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "### Guard hooks",
            "A guard runs only for principals that hold `invoke capability:<name>`",
            "bind a guard capability to every principal",
            "`on_turn_pre` defaults to `on_error: \"open\"`, `on_tool_result` to `\"closed\"`",
            "kubeclaw.on_tool_result",
            "stays pending and is re-guarded on redelivery",
            "Each non-pass guard writes one `authz_audit` row",
            "The runner error itself writes no audit rows",
        ],
    );
}

#[test]
fn changelog_records_guard_hooks() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Guard hooks: a new hook kind `kubeclaw.on_tool_result`",
            "`hook_config` `on_error`",
            "`include_content`",
            "`_meta[\"kubeclaw/verdict\"]`",
            "`guard:<capability>`",
            "Upgrade note: a vetoed or otherwise refused-before-the-model user message is no longer stored",
        ],
    );
}

#[test]
fn author_guide_documents_the_tool_call_guard() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "## 5n-3. Argument guard: `kubeclaw.on_tool_call`",
            "`kubeclaw.on_tool_call` (preferred) or `kubeclaw/on_tool_call`",
            "{\"tool\": \"mail__send\", \"source\": \"capability\", \"turn_kind\": \"inbound\", \"arguments\": {...}, \"capability\": \"mail\", \"raw_tool\": \"send\"}",
            "hook-on-tool-call-args.schema.json",
            "| `\"rewrite\"` | replace the call's arguments with the object in `_meta[\"kubeclaw/arguments\"]` | `on_tool_call` only |",
            "at most 65,536 bytes",
            "runs after the tool's input-schema validation and before the approval prompt",
            "tool call refused by <cap>",
            "tool call refused: guard <cap> unavailable",
            "tool call refused: guards disagree",
            "arguments were modified by guard <cap>",
            "a rewrite of a builtin tool is a failure",
            "Service-mode `/mcp` calls (a capability acting as itself) are guarded by `on_tool_call` guards, including `all` guards, as the capability's service principal `svc:<capability>` with no channel, and their results by `on_tool_result` guards. What stays open: a capability's own guard never guards its own calls or their results; a guard's `ask` is refused, because a service call has nobody to ask; a guard's notice on a nested result is dropped; no `/v1/messages` guard sees a service call; `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` restores the old skip for both phases; and a guard's own chain of `/mcp` calls is bounded (hop limit 2, `guard_chain_too_deep`, and a guard must call through the delegation it was handed or is refused `guard_hops_required`).",
            "is shown to the `on_tool_call` guards (5n-4)",
            "adds up to the largest guard budget to every tool call",
            "call_denied",
            "call_rewritten",
            "call_guard_failed",
            "call_ambiguous",
            "guard-call-deny",
            "guard-call-rewrite",
            "guard-call-tag",
            "guard-call-bad-rewrite",
            "guard-call-fail",
            "guard-call-sleep",
            "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply, kubeclaw.on_tool_result and kubeclaw.on_tool_call, not {hook}",
            "capability <name> now receives tool arguments",
            "admin registry hook on_tool_call widened",
            "is the one hook that receives arguments",
        ],
    );
}

#[test]
fn server_admin_install_and_changelog_document_the_tool_call_guard() {
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &[
            "| `kubeclaw.on_tool_call` |",
            "A `tools/call` carries the model's arguments only, except to a `kubeclaw.on_tool_call` guard",
            "`on_error` (`\"open\"` or `\"closed\"`) is for `on_turn_pre`, `on_turn_reply`, `on_tool_result` and `on_tool_call` only",
        ],
    );
    assert_mentions("ADMIN-API.md", &read_norm("docs/ADMIN-API.md"), &["ten reserved hooks", "kubeclaw.on_tool_call"]);
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["kubeclaw.on_tool_call", "now receives tool arguments", "user-mode `/mcp` capability tool call is guarded too"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Tool-call guard: a new hook kind `kubeclaw.on_tool_call`",
            "`_meta[\"kubeclaw/verdict\"]` `rewrite`",
            "`_meta[\"kubeclaw/arguments\"]`",
            "`guard:<capability>`",
            "Upgrade note: a manifest declaring `kubeclaw.on_tool_call` is refused by an older coordinator",
        ],
    );
    assert_mentions(
        "2026-10-22-v2-guard-hooks.md",
        &read_norm("docs/specs/2026-10-22-v2-guard-hooks.md"),
        &["superseded for `on_tool_call` by docs/specs/2026-10-30-v2-tool-call-guard.md"],
    );
    assert_mentions(
        "2026-10-22-v2-tool-approval.md",
        &read_norm("docs/specs/2026-10-22-v2-tool-approval.md"),
        &["the `kubeclaw.on_tool_call` guard runs before the approval prompt"],
    );
    assert_mentions("scenario-gaps.md", &read_norm("docs/scenario-gaps.md"), &["delivered: `kubeclaw.on_tool_call`"]);
}
