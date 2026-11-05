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
            "a later call to the same tool in the same turn, after a refusal, is reported as `approval_declined` (even if the first refusal was for an oversized argument)",
            "the arguments named an unknown service",
            "the inert task-result marker tool",
            "a delegation or identity token could not be minted, the keyring is missing, an approval audit row could not be written",
            "a built-in tool returned an error it did not mark as user-facing",
            "only the exact value `true` declares them",
            "(`tool_error` for a failed tool Job, `capability_error` for a failed capability task, `tool_timed_out` for a timeout)",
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
            "`the tool's pod was lost`",
            "only that call fails",
        ],
    );
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "is currently unavailable; its tools are not offered in this turn",
            "the model is told once, in the turn's system prompt, `capability <name> is currently unavailable;",
            "capability tool <name> failed: <code>",
            "`capability_unavailable`",
            "no `tool_failures` entry",
            "keeping your own JSON-RPC `error.message`",
            "`capability tool <name> failed: <code>: <message>`",
            "only for a principal granted the whole capability",
        ],
    );
}

#[test]
fn operator_docs_and_status_files_record_the_change() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["its tools are not offered in this turn", "A capability granted only per tool gets no note."],
    );
    assert_mentions(
        "capability health spec",
        &read_norm("docs/specs/2026-10-08-v2-capability-health.md"),
        &["Amended by `docs/specs/2026-10-30-v2-typed-tool-failures.md`"],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &["RESOLVED by typed tool failures", "`a_job_runner_err_is_a_per_call_result_and_the_turn_completes`", "`a_real_result_that_cannot_be_persisted_gets_synthetic_error_results_for_every_pending_id`", "per-call `isError` result", "Typed tool failures did not add a `turn_error` code"],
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
