//! Docs gate for tool approval. No cluster: string presence in the shipped docs, whitespace-normalised.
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
fn tool_guide_documents_requires_approval() {
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "### `requires_approval`",
            "/approve <code>",
            "/deny <code>",
            "The user declined this tool call.",
            "This tool call was not approved before the approval request expired.",
            "This tool requires approval but no user is present to approve it.",
            "This tool call needs approval but its arguments are too large to review.",
            "The approval request could not be delivered to the user, so the tool call was not run.",
            "The approval could not be recorded, so the tool call was not run.",
            "receives exactly the approved arguments",
            "Scheduled and task-result turns are denied automatically",
            "a coordinator restart drops a pending approval",
            "arguments over the configured limit (default 4000 bytes)",
            "KUBECLAW_APPROVAL_MAX_ARGS_BYTES",
            "1000 to 32768",
            "counts the canonical arguments in UTF-8 bytes",
            "an adapter that silently truncated a long message would defeat",
            "Invisible formatting and bidirectional control characters in arguments are shown escaped as \\uXXXX",
            "a flagged background tool is approved once, before the Job starts",
        ],
    );
}

#[test]
fn capability_guide_documents_approval_tools() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "## 5f-1. Approval for sensitive tools (`approval_tools`)",
            "\"approval_tools\": [\"*\"]",
            "use \"*\" for capabilities whose tool names may change",
            "Hooks are never gated",
            "approval_required: this tool requires user approval and cannot be called by a workload",
            "A cancelled or timed-out pending call never reaches the capability",
            "matches no tool in this listing",
        ],
    );
}

#[test]
fn admin_api_lists_both_fields() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "a non-boolean `requires_approval` is refused with `400`",
            "a stored `false` is returned as false, never omitted",
            "| `approval_tools` | array of strings |",
            "or an item not matching `^(\\*|[A-Za-z0-9_-]{1,64})$`",
        ],
    );
}

#[test]
fn adapter_guide_notes() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "No adapter change is required",
            "`/approve` and `/deny` are ordinary text intercepted by the coordinator",
            "and are not DM-only",
            "in a conversation owned by another user the command is refused with `conversation_not_owned`",
            "one-shot Start + End pairs on fresh turn ids",
            "not stored in the coordinator's durable outbox or history",
            "an adapter's own transcript may keep them",
            "must not assume one in-flight `turn_id` per `conversation_ref`",
        ],
    );
}

#[test]
fn install_documents_the_timeout() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["| `KUBECLAW_APPROVAL_TIMEOUT_SECONDS` | `120` |", "`10..=3600`, digits only; anything else aborts startup"],
    );
}

#[test]
fn install_and_changelog_document_the_ceiling() {
    assert_mentions("INSTALL.md", &read_norm("docs/INSTALL.md"), &["| `KUBECLAW_APPROVAL_MAX_ARGS_BYTES` | `4000` |"]);
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["`KUBECLAW_APPROVAL_MAX_ARGS_BYTES`", "the default stays 4000"],
    );
}

#[test]
fn commands_and_replies_are_documented() {
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "Approved.",
            "Denied.",
            "No pending approval matches that code.",
            "Usage: /approve <code> or /deny <code>",
        ],
    );
}

#[test]
fn changelog_entry() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "0052_tool_approval.sql",
            "a tool manifest flag `requires_approval` and a capability manifest list `approval_tools`",
            "`KUBECLAW_APPROVAL_TIMEOUT_SECONDS` sets the wait (default 120)",
            "403 `approval_required`",
            "a message that starts with /approve or /deny is now intercepted",
            "register the new fields only after the coordinator upgrade",
        ],
    );
}
