//! Docs gate for typed tool failures. No cluster: string presence in the shipped docs, whitespace-normalised.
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
fn adapter_guide_documents_tool_failures() {
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "## 6a. Tool failures",
            "| `tool_events` | render `OutboundEnd.tool_failures` (field 8)",
            "`Features.tool_events` (field 10",
            // the 13-code table, codes with their fixed messages
            "| `tool_error` | the tool reported an error |",
            "| `tool_timed_out` | the tool did not finish in time |",
            "| `tool_resource_limit` | the tool was stopped for exceeding a resource limit |",
            "| `tool_unavailable` | the tool could not be run |",
            "| `capability_unavailable` | a service this tool depends on is not reachable |",
            "| `capability_error` | a service this tool depends on reported an error |",
            "| `not_permitted` | this tool call is not permitted |",
            "| `approval_declined` | this tool call was not approved |",
            "| `quota_exceeded` | a usage limit was reached for this tool |",
            "| `credential_required` | a credential is needed for this tool |",
            "| `invalid_call` | the tool call was not valid |",
            "| `internal_error` | the tool call failed unexpectedly |",
            "| `more_failures` | further tool calls failed |",
            // the normative rule, the cap, durability, the deviation
            "Render an unknown code by its `message`.",
            "At most 32 entries.",
            "{tool: \"\", code: \"more_failures\", message: \"further tool calls failed\"}",
            "Under `acks` the End is stored with the field intact and gated per session when it is replayed",
            "a live per-tool frame",
            "No tool stderr is removed from the model's view",
            "`tool_events_feature_honoured`",
            "`turn_error` is unchanged",
            "A follow-up can report a failed task.",
            "KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS",
            "even if the first refusal was for an oversized argument",
            "the entry's `tool` is the capability name",
        ],
    );
}

#[test]
fn tool_and_capability_guides_document_failure_behaviour() {
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "## 12. Failures: what the model sees and what the user is told",
            "stderr is unchanged and still model-visible",
            "`tool_resource_limit`",
            "only that call fails",
        ],
    );
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "is currently unavailable; its tools are not offered in this turn",
            "capability tool <name> failed: <code>",
            "`capability_unavailable`",
            "no `tool_failures` entry",
            "keeping your own JSON-RPC `error.message`",
            "only for a principal granted the whole capability",
        ],
    );
}

#[test]
fn operator_docs_and_status_files_record_the_change() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["its tools are not offered in this turn"],
    );
    assert_mentions(
        "capability health spec",
        &read_norm("docs/specs/2026-10-08-v2-capability-health.md"),
        &["Amended by `docs/specs/2026-10-30-v2-typed-tool-failures.md`"],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &["RESOLVED by typed tool failures", "Typed tool failures did not add a `turn_error` code"],
    );
    assert_mentions(
        "scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &["delivered: typed tool failures", "OutboundEnd.tool_failures"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Typed tool failures:", "KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS"],
    );
}
