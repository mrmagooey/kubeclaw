//! Docs gate for the on_tool_call `ask` verdict. No cluster: string presence in the shipped docs, whitespace-normalised.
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
fn author_guide_documents_the_ask_verdict() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "| `\"ask\"` |",
            "ask is only valid on kubeclaw.on_tool_call",
            "approval requested by guard",
            "reason given by guard",
            "tool call refused: guard <cap> requires user approval, which a workload cannot give",
            "call_asked",
            "keep `on_error` `\"closed\"`",
        ],
    );
}

#[test]
fn tool_author_guide_documents_guard_asked_prompts() {
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &["approval requested by guard", "reason given by guard"],
    );
}

#[test]
fn install_guide_documents_the_ask_audit_reason() {
    assert_mentions("INSTALL.md", &read_norm("docs/INSTALL.md"), &["call_asked"]);
}

#[test]
fn changelog_records_the_ask_verdict_and_upgrade_note() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["ask verdict", "an older coordinator reads `ask` as an unknown verdict"],
    );
}

#[test]
fn parallel_spec_names_guard_asked_calls() {
    assert_mentions(
        "2026-11-08-v2-parallel-tool-calls.md",
        &read_norm("docs/specs/2026-11-08-v2-parallel-tool-calls.md"),
        &["guard-asked"],
    );
}
