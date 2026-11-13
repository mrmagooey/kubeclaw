//! Docs gate for the task completion hook (docs/specs/2026-10-28-v2-task-complete-hook.md section 5). No cluster: string presence in
//! the shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf()
}
fn read_norm(rel: &str) -> String {
    std::fs::read_to_string(repo_root().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel}: {e}"))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}
fn assert_mentions(name: &str, doc: &str, needles: &[&str]) {
    let missing: Vec<&&str> = needles.iter().filter(|n| !doc.contains(**n)).collect();
    assert!(missing.is_empty(), "{name} does not mention: {missing:?}");
}
/// The text from `start` up to the next `## ` heading (or the end).
fn section<'a>(doc: &'a str, start: &str) -> &'a str {
    let at = doc.find(start).unwrap_or_else(|| panic!("no section starting {start:?}"));
    let rest = &doc[at + start.len()..];
    &doc[at..at + start.len() + rest.find(" ## ").unwrap_or(rest.len())]
}

const GUIDE: &str = "docs/capability-author-guide.md";
const S5O: &str = "## 5o. Task completion hook (out-of-band notification)";
const PAYLOAD_KEYS: [&str; 15] = [
    "`event`", "`event_id`", "`occurred_at`", "`task_id`", "`principal`", "`status`", "`origin_capability`", "`origin_tool`",
    "`channel_instance`", "`created_at`", "`ended_at`", "`progress_note`", "`description`", "`result`", "`result_truncated`",
];

#[test]
fn section_5o_documents_the_whole_contract() {
    let guide = read_norm(GUIDE);
    let s = section(&guide, S5O);
    assert_mentions("guide 5o", s, &PAYLOAD_KEYS);
    assert_mentions("guide 5o", s, &[
        "`kubeclaw.on_task_complete`", "`kubeclaw/on_task_complete`",
        "`completed`, `failed` or `timed_out`",
        "A cancelled task sends no event",
        "\"no event\" means \"not finished\"",
        "`purpose` = `task_event`",
        "`conversation_ref` is empty",
        "no `x-kubeclaw-delegation`",
        "any token with a `purpose` may call only the hook it is for",
        "deduplicate by `event_id`",
        "at-least-once",
        "no ordering",
        "24 hours",
        "`max_age`",
        "`include_result`", "`budget_secs`", "16,000 characters",
        "`skipped:not_authorized`",
        "`capability:<name>`",
        "not retroactive",
        "untrusted text",
        "C18",
        "notify_when_done",
        "Refuse at subscribe time",
        "require the payload's `principal` to equal the stored user UUID",
        "the `sub` of the verified hook token",
        "The verified token is the authority",
        "Check whether `event_id` was already handled",
        "then record `event_id`",
        "log it, return success, do not retry",
        "`channel_verified` is `false`",
        "does not send email",
        "unless your manifest sets `hook_config` `budget_secs` (1 to 120)",
        "a budget of 10 seconds",
        "leases a row for 150 seconds",
        "capped at 1 hour",
        "at most 200 characters",
        "the token lives about 60 seconds",
        "`internal_error`",
        "`hook_not_declared`",
        "`identity_too_large`",
        "`principal_not_active`",
        "`channel_missing`",
    ]);
}

#[test]
fn section_5o_sits_after_5n_2_and_before_6() {
    let guide = read_norm(GUIDE);
    let n2 = guide.find("## 5n-2. Reply hooks").expect("5n-2");
    let o = guide.find(S5O).expect("5o");
    let six = guide.find("## 6. What to expect").expect("6");
    assert!(n2 < o && o < six, "5o must sit between 5n-2 and 6");
}

#[test]
fn the_other_guide_spots_name_the_purpose_the_check_and_the_cross_links() {
    let guide = read_norm(GUIDE);
    assert_mentions("guide identity table", &guide, &["`\"task_event\"`"]);
    let l = section(&guide, "## 5l. Conformance suite");
    assert_mentions("guide 5l", l, &[
        "| C18 | task_event token refused on tools/call (5o)",
        "`kubeclaw.on_task_complete`",
        "Some(\"task_event\") => is_task_complete_hook(tool)",
        "Some(\"lifecycle\") => is_lifecycle_hook(tool)",
        "a new suite check that fails a capability that passed the previous release's checks",
    ]);
    assert_mentions("guide 5g", section(&guide, "## 5g. Background tasks"), &["section 5o"]);
    assert_mentions("guide 5m", section(&guide, "## 5m. Principal lifecycle hooks"), &["any token with a `purpose` may call only the hook it is for"]);
    let server = read_norm("docs/capability-server-guide.md");
    assert_mentions("server guide", &server, &["`kubeclaw.on_task_complete`", "hook-on-task-complete-args.schema.json", "not checked against"]);
    assert_mentions("admin api", &read_norm("docs/ADMIN-API.md"), &["`kubeclaw.on_task_complete`", "`include_result`"]);
}

#[test]
fn install_documents_the_migration_the_audit_query_the_retry_and_the_grant() {
    let install = read_norm("docs/INSTALL.md");
    let g5b = section(&install, "## Operating background tasks (G5b)");
    let sub = &g5b[g5b.find("### Task completion notifications").expect("INSTALL.md needs a 'Task completion notifications' subsection")..];
    assert_mentions("INSTALL.md task completion notifications", sub, &[
        "migration `0058_task_event_outbox.sql`",
        "`via = 'task_event'`",
        "`capability:<name>`",
        "`skipped:not_authorized`",
        "`max_age`",
        "24 hours",
        "`capability_unregistered`",
        "`include_result`",
        "sensitive",
        "FROM task_event_outbox WHERE delivered_at IS NULL AND gave_up_at IS NULL",
        "`principal_not_active`",
        "never on a cancelled task",
        "takes up to 8 due rows per pass and leases each for 150 seconds",
        "ticks every 5 seconds",
        "capped at 1 hour",
        "`principal_erased`", "`channel_missing`", "`capability_unregistered`", "`hook_not_declared`", "`not_authorized`", "`internal_error`",
        "Retries write no task_event row",
    ]);
}

#[test]
fn the_changelog_the_state_file_and_the_breaking_note_record_the_feature() {
    let log = read_norm("CHANGELOG.md");
    let release = section(&log, "## [0.1.0]");
    assert_mentions("CHANGELOG [0.1.0]", release, &[
        "`kubeclaw.on_task_complete`", "`kubeclaw/on_task_complete`", "migration `0058`", "`include_result`", "`budget_secs`",
        "`task_event`", "C18", "fail it",
    ]);
    assert_mentions("PROJECT-STATE.md", &read_norm("docs/PROJECT-STATE.md"), &[
        "From the task completion hook, `docs/specs/2026-10-28-v2-task-complete-hook.md`",
        "principal-to-channel routing", "cancel is not notified", "relaxing D4",
    ]);
}
