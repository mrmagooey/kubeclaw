//! Docs gate for the tool-call rationale (docs/specs/2026-11-21-v2-tool-call-rationale.md). No cluster: string presence in
//! the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm};

#[test]
fn admin_api_documents_the_rationale_field() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "decided_at, rationale}`",
            "\"rationale\": \"to remove the stale export you asked me to clean up\"",
            "**untrusted model text**",
            "**not part of `arguments_sha256`**",
            "`kubeclaw_rationale`",
            "`KUBECLAW_TOOL_RATIONALE`",
            "They carry `rationale` (string or `null`) exactly as the user API does",
            "`verdict`, `reason`, `rationale`, `created_at`",
            "the admit-time tool authorization row",
            "`approval:<tool>`",
            "look for a non-null value instead of counting rows",
        ],
    );
}

#[test]
fn adapter_guide_documents_the_proto_field_and_the_prompt_line() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "`rationale` (field 15; empty means none",
            "**untrusted model text**",
            "The assistant gave this reason (unverified): \"<rationale>\"",
            "JSON-string encoded",
            "an older adapter ignores field 15",
            "`KUBECLAW_TOOL_RATIONALE`",
        ],
    );
}

#[test]
fn install_changelog_and_state_record_the_feature() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["| `KUBECLAW_TOOL_RATIONALE` | `on` |", "`kubeclaw_rationale`", "untrusted model text", "prompt-cache prefix"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Tool-call rationale",
            "`kubeclaw_rationale`",
            "`KUBECLAW_TOOL_RATIONALE=on|off`",
            "Migration `0071`",
            "`kubeclaw.channel.v1.Approval.rationale` (field 15, empty means none)",
            "`The assistant gave this reason (unverified): \"<json-escaped rationale>\"`",
            "an older adapter ignores field 15",
        ],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "### From tool-call rationale, `docs/specs/2026-11-21-v2-tool-call-rationale.md`",
            "`feat/tool-rationale` (merged to `main` 2026-11-21 at `66c0ac20`",
            "The rationale is untrusted model text",
            "migration `0071_tool_call_rationale.sql`",
        ],
    );
}

/// The strings the docs quote must exist in the code they describe.
#[test]
fn the_code_carries_the_prompt_line_and_the_proto_field() {
    assert_mentions(
        "turn/approval.rs",
        &read_norm("crates/coordinator/src/turn/approval.rs"),
        &["The assistant gave this reason (unverified):"],
    );
    assert_mentions(
        "channel.proto",
        &read_norm("crates/proto/proto/kubeclaw/channel/v1/channel.proto"),
        &["string rationale = 15;"],
    );
}
