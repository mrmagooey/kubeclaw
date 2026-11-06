//! Docs gate for per-tool grants and task progress (docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md). No cluster:
//! string presence in the shipped docs, whitespace-normalised, plus the stale phrases that must be gone.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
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

const NARROWING_WARNING: &str = "Narrowing a principal from `capability:<name>` to `capability:<name>/<tool>` removes that capability's guard and lifecycle hooks for them, including over its own tool output; bind guards at capability level.";

#[test]
fn the_author_guide_documents_per_tool_grants_and_the_progress_note() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "`capability:<name>/<tool>`",
            "`capability:<name>` covers every tool",
            "`^[a-z0-9_-]+$`",
            "guard and lifecycle hooks and the gateway route are decided at capability level",
            "per-tool grants are enforced by the coordinator only",
            "filters the tool list by grants",
            NARROWING_WARNING,
            "progress note | 200 characters, 4 KiB body, one update per task per 10 s",
            "`progress` and `progress_at`",
        ],
    );
    let start = doc.find("### Report progress").expect("capability-author-guide.md: the Report progress section is gone");
    let rest = &doc[start + 3..];
    let section = &rest[..rest.find(" ### ").map_or(rest.len(), |i| i)];
    assert_mentions(
        "capability-author-guide.md (Report progress section)",
        section,
        &[
            "POST <gateway route>/v1/tasks/<external_id>/progress",
            "the body may not exceed 4 KiB (a larger body is 413)",
            "409 `task_not_running` | finished, cancelled, timed out or past its deadline",
            "429 `task_progress_rate_limited` with `Retry-After: <seconds>`",
            "`note must be a string`",
            "A tool Job reports through `background.reporting` instead",
        ],
    );
    for stale in [
        "and that is the only resource the coordinator checks",
        "You cannot show different tools to different users",
        "Every authorized user sees the same list",
    ] {
        assert!(!doc.contains(stale), "capability-author-guide.md still says: {stale}");
    }
}

#[test]
fn the_install_guide_documents_the_per_tool_grant_the_audit_rows_and_the_note() {
    let doc = read_norm("docs/INSTALL.md");
    assert_mentions(
        "INSTALL.md",
        &doc,
        &[
            r#"{"verb":"invoke","resource":"capability:echo/echo"}"#,
            "`capability:<name>` covers `capability:<name>/<tool>`",
            "no per-tool wildcard",
            "one `capability:<name>/<tool>` row per call",
            "holding only `capability:<name>/<tool>` is not guarded",
            "`progress` and `progress_at`",
            "erased with the task content",
            NARROWING_WARNING,
        ],
    );
}

#[test]
fn the_server_and_tool_guides_are_amended() {
    let server = read_norm("docs/capability-server-guide.md");
    assert_mentions(
        "capability-server-guide.md",
        &server,
        &["per capability or, when the operator grants `capability:<name>/<tool>`, per tool"],
    );
    assert!(
        !server.contains("per capability, not per tool"),
        "capability-server-guide.md still says per capability, not per tool"
    );
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &["`progress: null`", "unless the tool declares `background.reporting`"],
    );
}

#[test]
fn the_changelog_has_both_entries_under_0_1_0_and_not_under_unreleased() {
    let doc = read_norm("CHANGELOG.md");
    let unreleased = doc.find("## [Unreleased]").expect("[Unreleased]");
    let released = doc.find("## [0.1.0]").expect("[0.1.0]");
    let (unrel, rel) = (&doc[unreleased..released], &doc[released..]);
    for needle in ["Per-tool grants for capability tools:", "Task progress:", "0053_task_progress.sql"] {
        assert!(rel.contains(needle), "[0.1.0] lacks {needle}");
        assert!(!unrel.contains(needle), "[Unreleased] must not carry {needle}");
    }
}

#[test]
fn the_earlier_specs_point_at_the_progress_note() {
    assert_mentions(
        "2026-10-06-v2-background-tasks.md",
        &read_norm("docs/specs/2026-10-06-v2-background-tasks.md"),
        &["partial results (a short progress note shipped: `2026-10-24-v2-tool-grants-and-task-progress.md`)"],
    );
    assert_mentions(
        "2026-10-07-v2-background-tool-jobs.md",
        &read_norm("docs/specs/2026-10-07-v2-background-tool-jobs.md"),
        &["(a capability task has a progress note; a Job has no reporting channel, so it has none)"],
    );
}
