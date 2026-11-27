//! Docs gate for thinking (opt-in model thinking and thinking frames). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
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
fn adapter_guide_documents_thinking() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "## 6c. Thinking",
            "| `thinking` | render `ThinkingDelta` frames",
            "`Features.thinking` (field 15)",
            "It is independent of `reply_mode`",
            "the channel instance's verification is not `none` (unverified)",
            "`thinking_in_groups`",
            "the turn is not covered by a reply hook",
            "`ThinkingDelta` (`CoordinatorMsg` field 10)",
            "**Live-only.** Never buffered, stored, replayed after a reconnect or acknowledged",
            "so the numbers a turn shows may have gaps",
            "Key on `model_call`, never on counting frames",
            "A block the provider redacted is reported as one frame with `redacted` set",
            "**Thinking text is untrusted.**",
            "Render it escaped (as plain text), never act on it",
            "`thinking_feature_honoured`",
            "KUBECLAW_CHANNEL_DECLARE_THINKING",
        ],
    );
}

#[test]
fn admin_api_and_install_document_thinking() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`thinking_max` (`none` default, `stream`",
            "`thinking_in_groups`",
            "`output: thinking_max is stream and thinking_in_groups is true:",
            "INSTALL \"Operating thinking\"",
        ],
    );
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_THINKING_BUDGET_TOKENS` | unset (off) |",
            "The configured model must support thinking",
            "## Operating thinking",
            "**below `KUBECLAW_MAX_OUTPUT_TOKENS`**",
            "**raise `KUBECLAW_MAX_OUTPUT_TOKENS` well above the budget**",
            "**Thinking costs money**",
            "**Signatures are model-bound.**",
            "`output.thinking_max`",
            "**Thinking can quote the system prompt, tool results and other participants' messages**",
        ],
    );
}

#[test]
fn project_state_records_the_thinking_risks() {
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "Thinking can quote sensitive context, and the coordinator does not scrub it.",
            "Thinking frames are live-only and reach only verified, direct, uncovered turns.",
            "Thinking signatures are model-bound.",
            "Some calls think nothing.",
            "Stored thinking lives in message rows until erased.",
        ],
    );
    let raw = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("docs/PROJECT-STATE.md")).unwrap();
    for n in 381..=385 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
}

#[test]
fn changelog_records_thinking() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Thinking (`docs/specs/2026-11-27-v2-thinking.md`",
            "`KUBECLAW_THINKING_BUDGET_TOKENS`",
            "`Features.thinking`",
            "`ThinkingDelta`",
            "`output.thinking_max`",
            "`thinking_feature_honoured`",
            "`KUBECLAW_CHANNEL_DECLARE_THINKING`",
        ],
    );
}
