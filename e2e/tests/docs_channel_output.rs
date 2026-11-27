//! Docs gate for channel output (reply mode and tool activity). No cluster: string presence in the shipped docs, whitespace-normalised.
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
fn adapter_guide_documents_reply_mode_and_tool_activity() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "## 6b. Reply mode and tool activity",
            // features table rows and the two fields
            "| `reply_mode` | say how much of a turn's output you want",
            "| `tool_activity` | render `ToolActivityEvent` frames",
            "`Features.reply_mode` (field 13)",
            "`Features.tool_activity` (field 14)",
            // effective values and the clamps
            "the lower of what you declared and what the operator allows applies",
            "`NARRATED` > `FINAL` > `SUMMARY`",
            "the channel instance's verification is `none` (unverified)",
            "the conversation is not recorded as DIRECT",
            "`detail_in_groups`",
            "the turn is covered by a reply hook",
            "the per-turn values are authoritative",
            // delivery table and no chunks
            "(a summary of this reply is unavailable)",
            "send **no `OutboundChunk`**, even if you declared `streaming`",
            "A summary is a model-generated paraphrase, not a subset guarantee",
            // History
            "`History` follows the same setting.",
            "It is a per-request view, not a replay",
            // ToolActivityEvent semantics
            "`ToolActivityEvent` (`CoordinatorMsg` field 9)",
            "Never buffered, stored, replayed after a reconnect or acknowledged",
            "**`FINISHED` without `STARTED` is legal**",
            "`call_index` is 1-based within the turn: key on it.",
            "`arguments_truncated`",
            "**`arguments_json` and `result_text` are untrusted text**",
            "The coordinator does not scrub values from them",
            "`on_tool_result` guard",
            // conformance and the reference adapter
            "`tool_activity_feature_honoured`",
            "`reply_mode_feature_honoured`",
            "KUBECLAW_CHANNEL_DECLARE_REPLY_MODE",
            "KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY",
        ],
    );
}

#[test]
fn admin_api_install_and_project_state_document_channel_output() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "An optional `output` object caps what an adapter on the instance may receive",
            "`reply_max`",
            "`reply_default`",
            "`tool_activity_max`",
            "`detail_in_groups`",
            "`channel_instance:<id>:output`",
        ],
    );
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "## Operating channel output (migration 0085)",
            "**`detail` sends tool arguments and results to the channel.**",
            "**`summary` costs a model call.**",
            "`kubeclaw_reply_summary_total{outcome}`",
            "`kubeclaw_reply_summary_store_failures_total`",
        ],
    );
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &state,
        &[
            "`detail` tool activity exposes tool arguments and results to the channel.",
            "The coordinator does not scrub `detail` text.",
            "A reply summary is a model-generated paraphrase.",
            "`History` is a per-request view.",
            "A stored summary keeps the text that was delivered.",
            "The summary call adds latency and one `LlmCall`.",
        ],
    );
    let raw = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().unwrap().join("docs/PROJECT-STATE.md")).unwrap();
    for n in 375..=380 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
}

#[test]
fn changelog_records_channel_output() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Channel output (`docs/specs/2026-11-27-v2-channel-output.md`",
            "`Features.reply_mode`",
            "`Features.tool_activity`",
            "`ToolActivityEvent`",
            "`tool_activity_feature_honoured`",
            "`reply_mode_feature_honoured`",
            "`kubeclaw_reply_summary_total{outcome}`",
        ],
    );
}
