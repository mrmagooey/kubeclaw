//! Docs gate for parallel tool calls (docs/specs/2026-11-08-v2-parallel-tool-calls.md section 13). No cluster: string presence in the shipped
//! docs and sources, whitespace-normalised.
use std::path::PathBuf;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(root().join(rel))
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
fn the_author_guides_document_parallel_safe_and_parallel_tools() {
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "### `parallel_safe`",
            "The operator sets it to say concurrent calls of this tool, for the same user and conversation, are safe; your tool must tolerate that, and a retry is a separate call.",
            "It is ignored for a background or approval-gated tool",
            "`background`, `requires_approval`, `parallel_safe`, `scratch_mib`",
        ],
    );
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "## 5f-2. Parallel calls (`parallel_tools`)",
            "Your server may receive concurrent `tools/call` requests for the same user and conversation from one turn, but never two concurrent turns for one conversation.",
            "gated wins",
            "\"parallel_tools item matches no tool in this listing\"",
            "tasks started by overlapping calls are created in completion order",
            "runs in call order but sees the state from before the earlier overlapping calls ran",
            "may receive overlapping `tools/call` hook requests from one turn",
            "their `hook` audit rows are written in completion order",
        ],
    );
}

#[test]
fn install_and_admin_docs_describe_the_bound_the_flags_and_the_warnings() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_TURN_TOOL_CONCURRENCY` | `4` | Per turn: how many opted-in tool calls (registry tools with `parallel_safe`, capability tools in `parallel_tools`) of one model reply run at once, `1..=8`, digits only; `1` disables concurrency; anything else aborts startup. Turns of different users still run concurrently. | all |",
            "foreground tool Jobs have no coordinator-wide cap; up to KUBECLAW_TURN_TOOL_CONCURRENCY Jobs of one turn run at once when the tools are parallel_safe",
            "### Parallel tool calls",
            "a coordinator-wide cap on concurrent tool Jobs is a known limit, so use a ResourceQuota",
            "migration `0064_parallel_tool_calls.sql`",
            "or a registry tool whose bound egress profile requires approval or does not match its image",
            "had their `on_tool_call` guards run, even though they receive the failure/interrupted text instead of a result",
        ],
    );
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`parallel_safe` (default `false`)",
            "`requires_approval` and `parallel_safe` are always present",
            "`parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)`",
            "`parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)`",
            "| `parallel_tools` | array of strings |",
            "`parallel_tools item {item} is also in approval_tools; gated calls run alone`",
        ],
    );
}

#[test]
fn the_older_specs_and_the_state_docs_say_what_is_now_true() {
    assert_mentions(
        "m2a spec",
        &read_norm("docs/specs/2026-09-12-v2-m2a-coordinator-runtime.md"),
        &["sequential within a turn by default; the calls of one model reply that the operator marked `parallel_safe` or listed in `parallel_tools` run concurrently up to `KUBECLAW_TURN_TOOL_CONCURRENCY`"],
    );
    assert_mentions(
        "tool-approval spec",
        &read_norm("docs/specs/2026-10-22-v2-tool-approval.md"),
        &["approval-gated calls never overlap any other call, they are barriers in the parallel schedule"],
    );
    assert_mentions(
        "scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &["Tool calls in a turn run concurrently for opted-in tools ✔ (`parallel_safe`, `parallel_tools`, `KUBECLAW_TURN_TOOL_CONCURRENCY`, results in call order)"],
    );
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Parallel tool calls within a turn:", "migration `0064_parallel_tool_calls.sql`", "`CALL_TOOLS:`", "`sleep` / `sleep_serial`", "register `parallel_safe` and `parallel_tools` only after the coordinator upgrade"],
    );
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &["### From parallel tool calls", "a coordinator-wide cap on concurrent foreground tool Jobs", "parallel read-only built-ins"],
    );
}

#[test]
fn the_source_carries_the_two_synthetic_texts_and_the_three_warnings() {
    assert_mentions(
        "turn/mod.rs",
        &read_norm("crates/coordinator/src/turn/mod.rs"),
        &[
            "pub const TOOL_CALL_FAILED_MESSAGE: &str = \"tool call failed before completing\";",
            "\"tool call interrupted before its result was recorded (another call in the batch failed)\"",
        ],
    );
    assert_mentions(
        "admin/validation.rs",
        &read_norm("crates/coordinator/src/admin/validation.rs"),
        &[
            "parallel_safe has no effect while requires_approval is true (approval-gated calls run alone)",
            "parallel_safe has no effect for a background tool (its start returns at once and tasks are created in call order)",
            "parallel_tools item {p} is also in approval_tools; gated calls run alone",
        ],
    );
}
