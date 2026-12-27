//! Docs gate for task listing (docs/specs/2026-12-27-v2-task-listing.md TL1 to TL18, mainly TL16): the author guide's
//! `### List your tasks`, ADMIN-API's overdue sentence, INSTALL's bullet, PROJECT-STATE (status row, "Current numbers", risks 603
//! and 604), the changelog, the doc test list and the gate list, the four `400` texts and the two `invalid_deadline` messages
//! compared with the source constants, and the words the public docs avoid. No cluster: string presence in the shipped docs,
//! whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const TASK_STATE_SRC: &str = "crates/coordinator/src/gateway/task_state.rs";
const RUNS_SRC: &str = "crates/coordinator/src/gateway/agent_runs_bg.rs";
const SDK_SRC: &str = "crates/capability-sdk/src/gateway.rs";
const SDK_TESTS: &str = "crates/capability-sdk/tests/gateway.rs";

const STATUSES: [&str; 5] = ["running", "completed", "failed", "cancelled", "timed_out"];
const BAD_REQUESTS: [&str; 4] = [
    "invalid_request_error: the query string is not valid",
    "invalid_request_error: status must be a task status",
    "invalid_request_error: limit must be an integer from 1 to 500",
    "invalid_request_error: the cursor is not valid",
];
const DEADLINES: [&str; 2] = [
    "invalid_deadline: deadline_seconds must be an integer from 1 to 604800",
    "invalid_deadline: the new deadline cannot be earlier than the current one",
];
const ROW_TITLE: &str = "| **Capability task listing (task listing)** |";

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

fn list_section(guide: &str) -> &str {
    between(guide, "### List your tasks\n", "\n### ")
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

/// The first string literal after `marker` in `src` (escapes resolved, the break of a wrapped literal skipped).
fn literal_after(src: &str, marker: &str) -> String {
    let at = src.find(marker).unwrap_or_else(|| panic!("no {marker:?}"));
    let rest = &src[at..];
    let open = rest.find('"').expect("literal start") + 1;
    let mut out = String::new();
    let mut chars = rest[open..].chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return out,
            '\\' => out.push(chars.next().expect("escape")),
            c => out.push(c),
        }
    }
    panic!("unterminated literal after {marker:?}");
}

#[test]
fn the_guide_documents_the_list() {
    let guide = read_raw(GUIDE);
    let section = normalise(list_section(&guide));
    assert_mentions(
        "### List your tasks",
        &section,
        &[
            "GET <gateway route>/v1/tasks?status=running&limit=100",
            "`200` with `Cache-Control: no-store`",
            "{\"items\": [<task>, ...], \"next_cursor\": \"<opaque>\" | null}",
            "newest first, where each task is the object of the read",
            "Follow `next_cursor` (pass it back as `cursor`) until it is `null`",
            "`status` (`running`, `completed`, `failed`, `cancelled`, `timed_out`: the effective status of the read, so a running task past its deadline is `timed_out`, not `running`)",
            "`limit` (1 to 500, default 100)",
            "You see only your own tasks; a task of an erased user is never listed (the read answers the empty `404` for it); the id of a tool Job or of an agent run is never listed.",
            "A list is not a snapshot: a task can change status between two pages.",
            "Errors are those of the read, except there is no `404`; a bad filter is `400 invalid_request_error`.",
            "A malformed query is a `400` only after the caller is admitted",
            "A refusal before admission, such as a token of the wrong kind, is audited as on the single-task read; only a successful list writes no audit row.",
            "list `status=running`, compare the answer with your own state, then read or extend each task you still want",
            "`kubeclaw_capability_sdk::gateway::Tasks`",
            "`GatewayError::NotFound`",
            "an older core that has no list route also answers the empty `404`, so a caller sees `NotFound` there too",
            "`GatewayError::InvalidDeadline`, which carries the gateway's message",
            "`TaskState::is_over` is false for a status the SDK does not know (a future one), so a caller that polls on it must also bound its wait",
        ],
    );
    for text in BAD_REQUESTS.iter().chain(DEADLINES.iter()) {
        assert_mentions("### List your tasks", &section, &[&format!("`{text}`")]);
    }
    for status in STATUSES {
        assert_mentions("### List your tasks", &section, &[&format!("`{status}`")]);
    }
    let after_read = guide.find("### Read your task\n").expect("read heading");
    let list_at = guide.find("### List your tasks\n").expect("list heading");
    let extend_at = guide
        .find("### Extend the deadline\n")
        .expect("extend heading");
    assert!(
        after_read < list_at && list_at < extend_at,
        "the list sits between the read and the extend"
    );
    assert_mentions(
        GUIDE,
        &normalise(&guide),
        &["The empty `404` is the same on every task route that names an id (read, extend, `complete`, `progress` and `delegation`); the list has none:"],
    );
    assert_absent(
        GUIDE,
        &normalise(&guide),
        &["The empty `404` is the same on every task route (read, extend, `complete`, `progress` and `delegation`):"],
    );
}

#[test]
fn admin_api_and_install_state_the_list_facts() {
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "`source=capability|job|agent` (`400 invalid_source`)",
            "`capability=<name>` (`400 invalid_capability`; implies `source=capability` and is `400 conflicting_parameters` with `source=job` or `source=agent`; an unknown name is an empty page)",
            "a running task past its deadline that the sweep has not yet written reads `running` here, with a `deadline_at` in the past, while the capability's own read and list (`GET /v1/tasks`) report it as `timed_out`",
            "| `invalid_source` | 400 | - | an unknown usage, egress event or task source |",
        ],
    );
    let install = read_raw(INSTALL);
    let bullet = normalise(between(
        &install,
        "- **Listing a capability's tasks.**",
        "\n- **",
    ));
    assert_mentions(
        "INSTALL listing bullet",
        &bullet,
        &[
            "`GET /v1/tasks[?status=&limit=&cursor=]`",
            "needs `uses.tasks` and no migration, variable, grant or network rule",
            "never a task of an erased user, a tool Job or an agent run",
            "an overdue running task reads `timed_out`",
            "no audit row on success and has no `404`",
            "`capability=<name>` and `source=capability|job|agent`",
            "reads `running` there with a past `deadline_at`",
            "marks such a task as overdue",
            "`kubeclaw-admin task list --capability <name>` and `kubeclaw-admin task tree <id>`",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_risks_603_and_604() {
    let raw = read_raw(STATE);
    let first = normalise(&risk_line(&raw, 603));
    let second = normalise(&risk_line(&raw, 604));
    for (line, needles) in [
        (
            &first,
            &[
                "(task listing)",
                "`task_source_capability_external_id_idx`",
                "no index orders them by creation time",
                "a bitmap index scan on the `(source, capability)` prefix",
                "every page reads all of the capability's rows",
                "the sort is a bounded top-N",
                "no `total`, no offset and no per-capability list rate",
                "not measured",
                "retention",
            ][..],
        ),
        (
            &second,
            &[
                "(task listing)",
                "A list is not a snapshot",
                "`timed_out` on the capability's own read and list but `running` with a past deadline on the admin list",
                "The admin routes have no concurrency pool",
                "30 s request timeout",
                "scrubbed row of an erased user",
                "control characters are escaped but bidirectional characters are not",
            ][..],
        ),
    ] {
        for needle in needles {
            assert!(
                line.contains(&normalise(needle)),
                "risk lacks {needle:?}: {line}"
            );
        }
    }
    assert!(
        first.starts_with(
            "603. **A capability list reads all of a capability's rows (task listing).**"
        ),
        "risk 603 heading"
    );
    assert!(
        second.starts_with("604. **Lists show moving state and unverified text (task listing).**"),
        "risk 604 heading"
    );
    assert!(
        highest_risk(&raw) >= 604,
        "the highest accepted risk is at least 604"
    );
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = raw
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row");
    for needle in [
        "docs/specs/2026-12-27-v2-task-listing.md",
        "`GET /v1/tasks[?status=&limit=&cursor=]`",
        "no audit row on a successful list",
        "`capability` and `source`",
        "`NotFound` and `InvalidDeadline`",
        "Risks 603 and 604",
    ] {
        assert!(
            normalise(row).contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    let bullet = raw
        .lines()
        .find(|l| l.starts_with("- **Task listing ("))
        .expect("Current numbers bullet");
    for needle in [
        "docs/specs/2026-12-27-v2-task-listing.md",
        "no migration; no new environment variable",
        "one gateway route",
        "two admin parameters",
        "highest accepted risk 604",
    ] {
        assert!(
            normalise(bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let api = normalise(between(unreleased, "\n### API\n", "\n### "));
    assert_mentions(
        "API",
        &api,
        &[
            "- Capability gateway: `GET /v1/tasks` lists the calling capability's own tasks (filter `status`; keyset paging).",
            "- Admin: `GET /admin/tasks` takes `capability` and `source`.",
        ],
    );
    let sdk = normalise(between(unreleased, "\n### SDK\n", "\n### "));
    assert_mentions(
        "SDK",
        &sdk,
        &["- `kubeclaw_capability_sdk::gateway::Tasks` (`get`, `extend`, `list`) with `GatewayError::NotFound` and `GatewayError::InvalidDeadline`."],
    );
    let changed = normalise(between(unreleased, "\n### Changed\n", "\n### "));
    assert_mentions(
        "Changed",
        &changed,
        &["- `kubeclaw-admin task list` takes `--capability`, and `kubeclaw-admin task tree <id>` prints a task with its children as JSON."],
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &[
            "`docs_task_listing.rs`",
            "risks 603-604",
            "`### List your tasks`",
        ],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_task_listing"),
        "docs_task_listing is a no-cluster file"
    );
    let map = read_raw("e2e/gate/affected.map");
    for prefix in [
        "crates/coordinator/src/gateway/task_state.rs",
        "crates/store/src/task.rs",
        "crates/coordinator/src/admin/task_routes.rs",
        "crates/capability-sdk/src/gateway.rs",
        "crates/coordinator/src/bin/kubeclaw-admin.rs",
    ] {
        assert!(
            map.lines().any(|l| {
                let mut t = l.split_whitespace();
                t.next() == Some(prefix) && t.any(|s| s == "task_state")
            }),
            "the rule of {prefix} selects task_state"
        );
    }
}

#[test]
fn the_texts_equal_the_source_constants() {
    let task_state = read_raw(TASK_STATE_SRC);
    let runs = read_raw(RUNS_SRC);
    assert_eq!(
        literal_after(&runs, "pub(crate) const BAD_QUERY_TEXT"),
        BAD_REQUESTS[0]
    );
    assert_eq!(
        literal_after(&task_state, "pub(crate) const BAD_TASK_STATUS_TEXT"),
        BAD_REQUESTS[1]
    );
    assert_eq!(
        literal_after(&runs, "pub(crate) const BAD_LIMIT_TEXT"),
        BAD_REQUESTS[2]
    );
    assert_eq!(
        literal_after(&runs, "pub(crate) const BAD_CURSOR_TEXT"),
        BAD_REQUESTS[3]
    );
    assert_eq!(
        literal_after(&task_state, "const DEADLINE_RANGE"),
        DEADLINES[0]
    );
    assert_eq!(
        literal_after(&task_state, "const DEADLINE_EARLIER"),
        DEADLINES[1]
    );
    // The SDK maps by code and carries the message; its tests use both gateway texts.
    let sdk = read_raw(SDK_SRC);
    assert!(
        sdk.contains("\"invalid_deadline\""),
        "the SDK maps the invalid_deadline code"
    );
    let sdk_tests = read_raw(SDK_TESTS);
    for text in DEADLINES {
        assert!(sdk_tests.contains(text), "the SDK tests use {text:?}");
    }
    // The status vocabulary of the list equals the five statuses the guide names.
    let store = read_raw("crates/store/src/task.rs");
    let parse = between(&store, "impl OwnListStatus {", "_ => return None");
    for status in STATUSES {
        assert!(
            parse.contains(&format!("\"{status}\" => Self::")),
            "the store's list status parser accepts {status}"
        );
    }
    assert_eq!(parse.matches("=> Self::").count(), STATUSES.len());
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let guide = read_raw(GUIDE);
    let install = read_raw(INSTALL);
    let admin = read_raw(ADMIN);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let texts: Vec<(&str, String)> = vec![
        ("guide list", list_section(&guide).to_string()),
        (
            "install bullet",
            between(&install, "- **Listing a capability's tasks.**", "\n- **").to_string(),
        ),
        (
            "admin list",
            between(&admin, "### GET /admin/tasks\n", "\n### ").to_string(),
        ),
        (
            "risks",
            format!("{}\n{}", risk_line(&state, 603), risk_line(&state, 604)),
        ),
        (
            "status row",
            state
                .lines()
                .find(|l| l.starts_with(ROW_TITLE))
                .expect("status row")
                .to_string(),
        ),
        (
            "bullet",
            state
                .lines()
                .find(|l| l.starts_with("- **Task listing ("))
                .expect("bullet")
                .to_string(),
        ),
        (
            "changelog",
            format!(
                "{}\n{}",
                between(changelog_unreleased(&log), "\n### API\n", "\n## "),
                between(
                    changelog_unreleased(&log),
                    "\n### Changed\n",
                    "\n- Operator"
                )
            ),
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
            let b: Vec<char> = token.chars().collect();
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
        }
    }
}

fn has_requirement_id(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_alphanumeric())
        .find(|t| {
            t.strip_prefix("TL")
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(str::to_string)
}

fn scan(dir: &std::path::Path, skip: &[&std::path::Path], out: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).expect("read_dir").flatten() {
        let path = entry.path();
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
                if let Some(id) = has_requirement_id(&text) {
                    out.push(format!("{}: {id}", path.display()));
                }
            }
        }
    }
}

#[test]
fn no_shipped_file_carries_a_requirement_id() {
    let root = repo_root();
    let specs = root.join("docs/specs");
    let mut found = Vec::new();
    scan(&root.join("docs"), &[specs.as_path()], &mut found);
    scan(&root.join("crates"), &[], &mut found);
    if let Some(id) = has_requirement_id(&read_raw("CHANGELOG.md")) {
        found.push(format!("CHANGELOG.md: {id}"));
    }
    assert!(
        found.is_empty(),
        "requirement ids outside the spec: {found:?}"
    );
}

#[test]
fn the_helpers_see_a_requirement_id() {
    assert_eq!(has_requirement_id("see TL5."), Some("TL5".into()));
    assert_eq!(has_requirement_id("TLS and TL"), None);
}
