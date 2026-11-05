//! Docs gate for hook notices (docs/specs/2026-10-30-v2-hook-notices.md section 6). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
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

#[test]
fn author_guide_documents_notices_and_cross_links_them() {
    let doc = read_norm("docs/capability-author-guide.md");
    assert_mentions(
        "capability-author-guide.md",
        &doc,
        &[
            "## 5o-1. Notices: telling the user",
            "Set `_meta[\"kubeclaw/notice\"]` to a string in the result of `kubeclaw.on_tool_result`, `kubeclaw.on_turn_post` or `kubeclaw.on_task_complete`",
            "It is not a verdict",
            "The key is ignored on every other hook, `kubeclaw.on_tool_call` included",
            "`<capability>: <text>`",
            "cut to 500 characters",
            "At most one notice per hook per turn, and one per task event",
            "At most 20 notices per user per capability per rolling hour",
            "`notice_rate_limited`",
            "`notice_queued`",
            "dropped after 24 hours",
            "Delivery is at least once.",
            "A notice from an `on_tool_result` call that is mid-flight when the turn is cancelled or times out is lost",
            "a coordinator crash before the turn finishes loses that turn's buffered notices",
            "honoured from an ok result and from an `isError` result",
            "It does not pass through `kubeclaw.on_turn_reply`",
            "is never shown to the model and never stored in the conversation history",
            "there is no principal-to-channel routing",
            "the 256-frame in-memory buffer",
            "A notice carries plain text only: no severity, structure, links or attachments.",
            "`echo noticed a tool result`",
            "`echo noticed a finished turn`",
            "`echo noticed a finished task`",
            "`notice-me-long`",
            "The notice itself needs no manifest declaration or `hook_config` key",
            "`include_content` for `on_tool_result` (otherwise no `content` arrives)",
            "`include_text` for `on_turn_post`",
            "`include_result` for `on_task_complete`",
            // cross-links
            "section 5o-1",
            "a string `_meta[\"kubeclaw/notice\"]` is accepted on `on_tool_result`, `on_turn_post` and `on_task_complete`",
            "An argument guard cannot notify the user",
        ],
    );
    // the new section sits after 5o and before section 6
    let at5o = doc.find("## 5o. Task completion hook").expect("5o");
    let at5o1 = doc.find("## 5o-1. Notices: telling the user").expect("5o-1");
    let at6 = doc.find("## 6. What to expect").expect("6");
    assert!(at5o < at5o1 && at5o1 < at6, "5o-1 is between 5o and 6");
}

#[test]
fn server_adapter_and_install_guides_document_notices() {
    assert_mentions(
        "capability-server-guide.md",
        &read_norm("docs/capability-server-guide.md"),
        &["optional string `_meta[\"kubeclaw/notice\"]`", "honoured on an ok and an `isError` result"],
    );
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "**A hook's notice.**",
            "`origin = ORIGIN_UNSOLICITED`",
            "`<capability name>: <text>`",
            "capped at 500 characters before the prefix",
            "never markup, and do not turn a URL in it into a trusted link",
            "No `Features` flag is needed.",
        ],
    );
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "### Hook notices",
            "`NOTICE_HOURLY_LIMIT = 20`",
            "resource `notice:<capability>`",
            "reason `notice_queued`",
            "reason `notice_rate_limited`",
            "pruned 24 hours after creation",
            "migration `0060`",
            "Erasing a conversation deletes its queued notices",
        ],
    );
}

#[test]
fn specs_state_project_and_changelog_point_at_notices() {
    for (rel, needles) in [
        ("docs/specs/2026-10-28-v2-task-complete-hook.md", &["## Addendum (2026-10-30): result notices", "The result's `_meta[\"kubeclaw/notice\"]` is now honoured"][..]),
        ("docs/specs/2026-10-22-v2-guard-hooks.md", &["## Addendum (2026-10-30): notices", "A notice never passes through `on_turn_reply` (decision D14)"][..]),
        ("docs/specs/2026-10-30-v2-tool-call-guard.md", &["on_tool_call cannot notify", "A notice also bypasses `on_turn_reply` by design, which gap 6 must honour"][..]),
        ("docs/PROJECT-STATE.md", &["docs/specs/2026-10-30-v2-hook-notices.md", "reaches the conversation the task was started in"][..]),
        ("docs/scenario-gaps.md", &["delivered: hook notices"][..]),
        ("CHANGELOG.md", &["Hook notices:", "migration `0060`", "`notice_rate_limited`"][..]),
    ] {
        assert_mentions(rel, &read_norm(rel), needles);
    }
}

#[test]
fn the_changelog_entry_is_under_0_1_0_and_the_gate_files_list_the_new_stems() {
    let log = read_norm("CHANGELOG.md");
    let at_entry = log.find("Hook notices:").expect("entry");
    let at_released = log.find("## [0.1.0]").expect("[0.1.0]");
    let at_unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    assert!(at_unreleased < at_released && at_released < at_entry, "the entry is under [0.1.0], not [Unreleased]");
    let no_cluster = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gate/no-cluster.txt")).unwrap();
    assert!(no_cluster.lines().any(|l| l.trim() == "docs_hook_notices"));
    let baseline = std::fs::read_to_string(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gate/baseline-durations.txt")).unwrap();
    assert!(baseline.lines().any(|l| l.split_whitespace().nth(1) == Some("docs_hook_notices")));
}

#[test]
fn the_notice_sentence_sits_on_the_task_complete_row_and_not_on_the_principal_rows() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("parent").to_path_buf();
    let raw = std::fs::read_to_string(root.join("docs/capability-server-guide.md")).expect("server guide");
    let row = |hook: &str| raw.lines().find(|l| l.starts_with(&format!("| `{hook}`"))).unwrap_or_else(|| panic!("row {hook}"));
    let needle = "honoured on an ok and an `isError` result";
    assert!(row("kubeclaw.on_task_complete").contains(needle), "on_task_complete row carries the notice sentence");
    for other in ["kubeclaw.on_principal_disabled", "kubeclaw.on_principal_enabled", "kubeclaw.on_principal_erased"] {
        assert!(!row(other).contains("kubeclaw/notice"), "{other} row must not mention notices");
    }
}
