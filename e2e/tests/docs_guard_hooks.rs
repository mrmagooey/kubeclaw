//! Docs gate for guard hooks. No cluster: string presence in the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("e2e crate has a parent")
        .to_path_buf();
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
            "| `\"deny\"` | veto | `on_turn_pre`, `on_tool_result` |",
            "| `\"replace\"` | replace the tool result with your text blocks | `on_tool_result` only |",
            "hook_config on_error is only allowed on kubeclaw.on_turn_pre, kubeclaw.on_turn_reply and kubeclaw.on_tool_result, not {hook}",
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
            "The workload gateway is not guarded",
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
            "The failure policy is fixed per hook kind except for the three guard hooks.",
            "`on_turn_pre` (default open), `on_tool_result` (default closed) and `on_turn_reply` (default closed) take a per-capability `hook_config` `on_error`",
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
