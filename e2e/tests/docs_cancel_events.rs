//! Docs gate for task cancel events (docs/specs/2026-12-29-v2-task-cancel-events.md CE1 to CE15, mainly CE12 to CE15): the author
//! guide's 5o sentences and payload rows with their value lists compared with the source, the replaced phrases, the hook spec's
//! amendment marks, PROJECT-STATE (status row, "Current numbers", the replaced bullet, risks 611 and 612), the server guide row, the
//! INSTALL and changelog lines, the doc test list and the gate lists, and the words the public docs avoid. No cluster: string
//! presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const SERVER_GUIDE: &str = "docs/capability-server-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const HOOK_SPEC: &str = "docs/specs/2026-10-28-v2-task-complete-hook.md";
const CAP_NOTICE: &str = "crates/coordinator/src/task/cap_notice.rs";
const ROW_TITLE: &str = "| **Task cancel events** |";
const BULLET: &str = "- **Task cancel events (";
const RISK_611: &str = "611. **Every cancel is now an event, so a notifier sees more traffic and the volume is not opt-out (task cancel events).**";
const RISK_612: &str = "612. **A notifier that reads only that an event arrived can announce a cancelled task as done (task cancel events).**";
const AMENDED: &str = "[Amended 2026-12-29: a cancel is now sent too, with `end_reason` and `actor`; see `docs/specs/2026-12-29-v2-task-cancel-events.md`.]";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next occurrence of `end` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let to = rest.find(end).unwrap_or(rest.len());
    &rest[..to]
}

fn guide_5o(guide: &str) -> &str {
    between(
        guide,
        "## 5o. Task completion hook (out-of-band notification)",
        "\n## 5o-1.",
    )
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

/// The string literals returned by the `as_str` of `ty` in the cancel notice source, in order.
fn as_str_values(src: &str, ty: &str) -> Vec<String> {
    let body = between(src, &format!("impl {ty} {{"), "\n}\n");
    body.lines()
        .filter_map(|l| l.split("=> \"").nth(1))
        .map(|r| r.split('"').next().expect("closing quote").to_string())
        .collect()
}

fn row_of<'a>(doc: &'a str, prefix: &str) -> &'a str {
    doc.lines()
        .find(|l| l.starts_with(prefix))
        .unwrap_or_else(|| panic!("no line starting {prefix:?}"))
}

#[test]
fn the_vocabulary_read_from_the_source_is_what_the_test_expects() {
    let src = read_raw(CAP_NOTICE);
    assert_eq!(
        as_str_values(&src, "EndReason"),
        [
            "deadline",
            "cancelled",
            "capability_removed",
            "tasks_undeclared",
            "conversation_deleted",
            "refused",
            "other"
        ]
    );
    assert_eq!(
        as_str_values(&src, "Actor"),
        ["user", "operator", "capability", "system"]
    );
}

#[test]
fn the_author_guide_says_a_cancel_is_sent_and_how_to_read_it() {
    let guide = read_norm(GUIDE);
    let s = guide_5o(&guide);
    assert_mentions(
        "guide 5o",
        s,
        &[
            "when the task becomes `completed`, `failed`, `timed_out` or `cancelled`",
            "A cancel by anyone is sent",
            "except when the user is erased: an erased user is never told",
            "The tasks of a deleted channel instance are the other exception: their rows are given up `channel_missing`, like a completion after its channel is gone, so you are not told of them",
            "Check `status`: it may be `cancelled`, and then `end_reason` and `actor` say why and who",
            "always `\"task_completed\"` (one name for all four statuses)",
            "`completed`, `failed`, `timed_out` or `cancelled`, read from the task at delivery time",
            "the result text, at most 16,000 characters. Absent, never null, and never for a cancel",
            "a `timed_out` task and a `cancelled` task have none",
            "Require `status` to be `completed` before sending \"your task is done\"",
            "Read `status` too (step 5).",
            "a cancelled task sends the hook subscriber an event with `status` `cancelled` plus `end_reason` and `actor`",
            "never by the arrival of an event alone",
        ],
    );
    let raw = read_raw(GUIDE);
    for prefix in [
        "| `end_reason` | string | present only when `status` is `cancelled`:",
        "| `actor` | string | present only when `status` is `cancelled`:",
    ] {
        assert_table_row(GUIDE, &raw, prefix);
    }
    let src = read_raw(CAP_NOTICE);
    let reason_row = row_of(&raw, "| `end_reason` | string |");
    let listed = reason_row.split("(never").next().expect("row");
    for v in as_str_values(&src, "EndReason") {
        if v == "deadline" {
            assert!(
                !listed.contains("`deadline`") && reason_row.contains("(never `deadline`)"),
                "the end_reason row must say never `deadline`"
            );
        } else {
            assert!(
                listed.contains(&format!("`{v}`")),
                "the end_reason row lacks {v}"
            );
        }
    }
    let actor_row = row_of(&raw, "| `actor` | string |");
    for v in as_str_values(&src, "Actor") {
        assert!(
            actor_row.contains(&format!("`{v}`")),
            "the actor row lacks {v}"
        );
    }
    assert_mentions(
        "guide cancellation section",
        &guide,
        &[
            "A cancel is also told to a notifier (except for an erased user): every capability that declares `kubeclaw.on_task_complete` is sent it as a hook event",
            "is told when a task completed, failed, timed out or was cancelled (a cancel carries `end_reason` and `actor`)",
        ],
    );
    assert_absent(
        "guide (whole)",
        &guide,
        &["is told when a task completed, failed or timed out"],
    );
}

#[test]
fn the_replaced_phrases_are_gone_everywhere() {
    let guide = read_norm(GUIDE);
    assert_absent(
        "guide 5o",
        guide_5o(&guide),
        &[
            "A cancelled task sends no event",
            "\"no event\" means \"not finished\"",
            "a notifier must not read silence as success",
            "so a notifier never learns of a cancel",
            "sends the hook subscriber nothing",
            "completed, failed or timed out:",
        ],
    );
    assert_absent(
        "server guide",
        &read_norm(SERVER_GUIDE),
        &["(never on cancel)"],
    );
    assert_absent(
        "INSTALL",
        &read_norm(INSTALL),
        &["(never on a cancelled task)", "never on a cancelled task"],
    );
    assert_absent(
        "PROJECT-STATE",
        &read_norm(STATE),
        &[
            "A cancel is not notified (cancelled tasks write no event)",
            "cancel is not notified",
            "cannot tell a cancelled task from a running one",
        ],
    );
    // the hook spec keeps its history: the old statements remain only on a line carrying the amendment mark
    let unmarked: String = read_raw(HOOK_SPEC)
        .lines()
        .filter(|l| !l.contains("[Amended 2026-12-29"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_absent(
        "hook spec (unmarked text)",
        &normalise(&unmarked),
        &[
            "Never on `cancelled`",
            "never cancel",
            "No notification on cancel",
            "Cancel is not notified",
            "Cancel writes none",
            "no event after waiting",
        ],
    );
}

#[test]
fn the_hook_spec_marks_each_amended_statement_and_carries_the_dated_note() {
    let raw = read_raw(HOOK_SPEC);
    for prefix in [
        "- No notification on cancel",
        "| T2 |",
        "  Content: the hook names and when it fires",
        "- Cancelled task -> no event after waiting",
        "- **Cancel writes none**",
        "- **Cancel is not notified (T2).**",
    ] {
        let line = row_of(&raw, prefix);
        // the T2 line is a table row: the mark sits in its last real cell, before the closing pipe
        let want = if prefix == "| T2 |" {
            format!("{AMENDED} |")
        } else {
            AMENDED.to_string()
        };
        assert!(
            normalise(line).ends_with(&normalise(&want)),
            "the line starting {prefix:?} lacks the amendment mark"
        );
    }
    assert_mentions(
        HOOK_SPEC,
        &normalise(&raw),
        &[
            "Note 2026-12-29: the decision that the hook is never sent for a cancelled task is reversed by `docs/specs/2026-12-29-v2-task-cancel-events.md`",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_the_replaced_bullet_and_the_risks() {
    let raw = read_raw(STATE);
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = normalise(row_of(&raw, ROW_TITLE));
    for needle in [
        "docs/specs/2026-12-29-v2-task-cancel-events.md",
        "`status` `cancelled` plus `end_reason` and `actor`",
        "never `result`, `cancel_note` or `cancelled_by`",
        "except a principal erase",
        "queues no hook notice",
        "Migration `0132`",
        "Risks 611 and 612.",
    ] {
        assert!(
            row.contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    let bullet = normalise(row_of(&raw, BULLET));
    for needle in [
        "docs/specs/2026-12-29-v2-task-cancel-events.md",
        "one migration (`0132_task_cancel_events.sql`)",
        "one trigger body replaced",
        "two payload members (`end_reason`, `actor`)",
        "no new route, environment variable, metric, RBAC rule, network rule or chart value",
        "highest accepted risk 612 (next is 613; risks 611 and 612)",
    ] {
        assert!(
            bullet.contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    assert_mentions(
        STATE,
        &normalise(&raw),
        &[
            "- A cancel is sent to a notifier as an event with `status` `cancelled`, `end_reason` and `actor`",
            "a notifier written for three statuses must read `status` (risk 612)",
            RISK_611,
            RISK_612,
        ],
    );
    for risk in [RISK_611, RISK_612] {
        assert!(
            raw.lines().any(|l| l.starts_with(risk)),
            "{risk:?} starts a line"
        );
    }
    assert!(
        normalise(&raw).contains("a user at its running-task limit, or an anonymous sender in a public channel, produces one per refused start"),
        "risk 611 names the anonymous refused start"
    );
    assert_eq!(highest_risk(&raw), 612);
    assert!(risk_exists(&raw, 611) && risk_exists(&raw, 612));
    assert!(!risk_exists(&raw, 613), "risk 613 stays unused");
}

#[test]
fn the_server_guide_install_and_changelog_state_the_change() {
    assert_mentions(
        SERVER_GUIDE,
        &read_norm(SERVER_GUIDE),
        &[
            "after a background task became `completed`, `failed`, `timed_out` or `cancelled` (not for an erased user)",
            "plus `end_reason`, `actor` only when `status` is `cancelled`",
            "(never for a cancel)",
        ],
    );
    assert_mentions(
        INSTALL,
        &read_norm(INSTALL),
        &[
            "`completed`, `failed`, `timed_out` or `cancelled` (a cancel carries `end_reason` and `actor`; an erased user's cancel is not sent)",
            "Migration `0132_task_cancel_events.sql` widens the outbox `status` check to accept `cancelled` and replaces the conversation-delete trigger so that it writes the event rows.",
        ],
    );
    let log = normalise(changelog_unreleased(&read_raw("CHANGELOG.md")));
    assert_mentions(
        "Unreleased",
        &log,
        &[
            "- Capability hooks: `kubeclaw.on_task_complete` is now also sent when a task becomes `cancelled`",
            "A notifier now receives `cancelled` events with `end_reason` and `actor`.",
            "**Behaviour change:** a notifier that treated every event as a completion must read `status`",
            "- Operator change: the migration `0132_task_cancel_events.sql` widens the `task_event_outbox` status check to accept `cancelled`",
        ],
    );
    assert!(
        repo_root()
            .join("crates/store/migrations/0132_task_cancel_events.sql")
            .exists(),
        "the migration the docs name exists"
    );
}

#[test]
fn the_doc_test_list_and_the_gate_lists_name_this_file() {
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_cancel_events.rs` pins the task cancel events docs"],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_cancel_events"),
        "docs_cancel_events is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_cancel_events")),
        "the baseline durations list docs_cancel_events"
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let guide = read_raw(GUIDE);
    let install = read_raw(INSTALL);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let server = read_raw(SERVER_GUIDE);
    let hook_spec = read_raw(HOOK_SPEC);
    let texts: Vec<(&str, String)> = vec![
        ("guide 5o", guide_5o(&guide).to_string()),
        (
            "guide cancellation sentence",
            row_of(
                &guide,
                "already in flight may complete, so make them idempotent",
            )
            .to_string(),
        ),
        (
            "server guide row",
            row_of(&server, "| `kubeclaw.on_task_complete` |").to_string(),
        ),
        (
            "install",
            between(
                &install,
                "### Task completion notifications",
                "\n### Hook notices",
            )
            .to_string(),
        ),
        ("status row", row_of(&state, ROW_TITLE).to_string()),
        ("bullet", row_of(&state, BULLET).to_string()),
        ("risk 611", row_of(&state, "611. **").to_string()),
        ("risk 612", row_of(&state, "612. **").to_string()),
        (
            "replaced bullet",
            row_of(&state, "- A cancel is sent to a notifier").to_string(),
        ),
        (
            "changelog",
            between(
                changelog_unreleased(&log),
                "- Capability hooks: `kubeclaw.on_task_complete` is now also sent",
                "\n- Admin API (capability registration)",
            )
            .to_string(),
        ),
        (
            "hook spec note",
            row_of(&hook_spec, "Note 2026-12-29").to_string(),
        ),
    ];
    let banned_phrases = [joined(&["por", "ter"]), joined(&["third", " ", "party"])];
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
        joined(&["wa", "ve"]),
        joined(&["wa", "ves"]),
    ];
    let paths = [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
    ];
    for (name, text) in texts {
        let lower = text.to_lowercase().replace('-', " ");
        for phrase in &banned_phrases {
            assert!(
                !lower.contains(phrase.as_str()),
                "{name} must not contain {phrase:?}"
            );
        }
        for p in &paths {
            assert!(
                !text.contains(p.as_str()),
                "{name} must not contain a local path: {p:?}"
            );
        }
        for token in text
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .filter(|t| !t.is_empty())
        {
            let t = token.to_lowercase();
            assert!(
                !banned_words.contains(&t),
                "{name} must not contain the word {t:?}"
            );
            assert!(
                !is_requirement_id(token),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

fn is_requirement_id(token: &str) -> bool {
    token
        .strip_prefix("CE")
        .and_then(|d| {
            d.parse::<u8>()
                .ok()
                .filter(|n| (1..=15).contains(n))
                .map(|_| d)
        })
        .is_some_and(|d| !d.starts_with('0'))
}

fn scan(dir: &std::path::Path, skip: &[std::path::PathBuf], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
        let name = entry.file_name();
        if name == "target" || name == "node_modules" || name == ".git" {
            continue;
        }
        if skip.iter().any(|s| path.starts_with(s)) {
            continue;
        }
        if path.is_dir() {
            scan(&path, skip, out);
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("rs" | "md" | "json" | "yaml" | "toml")
        ) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if let Some(id) = text
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .find(|t| is_requirement_id(t))
                {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn requirement_ids_appear_only_in_the_spec_and_this_file() {
    let root = repo_root();
    let skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_cancel_events.rs"),
        root.join("e2e/target"),
    ];
    let mut found = Vec::new();
    for dir in ["docs", "crates", "reference", "conformance", "e2e/tests"] {
        if root.join(dir).exists() {
            scan(&root.join(dir), &skip, &mut found);
        }
    }
    if let Some(id) = read_raw("CHANGELOG.md")
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| is_requirement_id(t))
    {
        found.push(format!("CHANGELOG.md: {id}"));
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec and this file: {found:?}"
    );
    assert!(
        is_requirement_id("CE4")
            && is_requirement_id("CE15")
            && !is_requirement_id("CE16")
            && !is_requirement_id("CE")
            && !is_requirement_id("CE0")
            && !is_requirement_id("CEO")
    );
}

#[test]
fn the_channel_instance_delete_is_stated_as_given_up_and_5g_names_the_erase_exception() {
    let spec = read_norm("docs/specs/2026-12-29-v2-task-cancel-events.md");
    assert_mentions(
        "cancel events spec",
        &spec,
        &[
            "| A conversation erase or delete | trigger `cancel_tasks_of_conversation` | sent (`conversation_deleted`, `user`) |",
            "| A channel-instance delete (cascade) | trigger `cancel_tasks_of_conversation` | row written, then given up `channel_missing`",
        ],
    );
    assert_absent(
        "cancel events spec",
        &spec,
        &["erase, delete or channel cascade"],
    );
    let guide = read_norm(GUIDE);
    assert_mentions(
        "guide",
        &guide,
        &["A cancel is also told to a notifier (except for an erased user): every capability that declares `kubeclaw.on_task_complete`"],
    );
}
