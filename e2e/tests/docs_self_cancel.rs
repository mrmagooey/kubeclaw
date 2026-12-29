//! Docs gate for capability self-cancel (docs/specs/2026-12-29-v2-capability-self-cancel.md SC1 to SC20, mainly SC17 to SC20):
//! the author guide section and its error texts compared with the source, the replaced actor sentences, the ADMIN-API keys, the
//! INSTALL sentences, the changelog, PROJECT-STATE (status row, "Current numbers", risks 609 and 610), the doc test list and the
//! gate lists, and the words the public docs avoid. No cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
    repo_root, risk_exists,
};

const ADMIN: &str = "docs/ADMIN-API.md";
const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SOURCE: &str = "crates/coordinator/src/gateway/task_state.rs";
const ROW_TITLE: &str = "| **Capability self-cancel (self-cancel)** |";
const BULLET: &str = "- **Capability self-cancel (";
const RISK_609: &str = "609. **A capability can end its own tasks at will and each one costs the user a model turn (capability self-cancel).**";
const RISK_610: &str = "610. **A capability's reason reaches the model (capability self-cancel).**";
const SECTION: &str = "### Cancel your own task\n";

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

fn guide_section(guide: &str) -> &str {
    between(guide, SECTION, "\n### ")
}

/// Every string literal of `src` that starts with `prefix` (escapes are not used by these texts).
fn literals_starting(src: &str, prefix: &str) -> Vec<String> {
    let needle = format!("\"{prefix}");
    let mut out = Vec::new();
    let mut rest = src;
    while let Some(at) = rest.find(&needle) {
        let tail = &rest[at + 1..];
        let end = tail.find('"').expect("closing quote");
        out.push(tail[..end].to_string());
        rest = &tail[end..];
    }
    out
}

fn changelog_unreleased(log: &str) -> &str {
    let from = log.find("## [Unreleased]").expect("Unreleased");
    let rest = &log[from + 5..];
    let to = rest.find("\n## [").unwrap_or(rest.len());
    &log[from..from + 5 + to]
}

const BODY_TEXTS: [&str; 6] = [
    "invalid_request_error: body is not valid JSON",
    "invalid_request_error: body must be a JSON object",
    "invalid_request_error: duplicate keys in the request body",
    "invalid_request_error: unknown field in the request body",
    "invalid_request_error: reason must be a string",
    "invalid_request_error: reason must be 1 to 200 characters with no control characters",
];

#[test]
fn the_guide_has_the_cancel_section_and_its_table() {
    let raw = read_raw(GUIDE);
    let ext = raw.find("### Extend the deadline\n").expect("extend");
    let cancel = raw.find(SECTION).expect("the cancel section");
    assert!(
        ext < cancel && cancel < raw.find("### What the model sees\n").expect("model"),
        "the section sits after Extend the deadline"
    );
    let section = normalise(guide_section(&raw));
    assert_mentions(
        "Cancel your own task",
        &section,
        &[
            "POST <gateway route>/v1/tasks/<external_id>/cancel",
            "The body is optional: zero bytes means no reason.",
            "a string of 1 to 200 characters with no control characters",
            "The body is at most 4 KiB.",
            "`status` `cancelled`, `end_reason` `cancelled`, `actor` `capability`",
            "The reason is not in it.",
            "cancelling lends no time",
            "| 200 |",
            "| 404, empty body |",
            "| 409 `task_not_running` |",
            "| 413 |",
            "| 429 `concurrency_cap`, 5xx, a network error |",
            "| 401 / 403 |",
            "You are not sent a cancel notice for your own cancel;",
            "the user hears of it through one follow-up turn: the model reads `task <id> cancelled by <capability>` and your reason, and tells the user in its own words",
            "up to 200 characters of untrusted text",
            "the `on_tool_result` guards judge it at delivery, and either can remove it",
            "is never filtered and stays",
            "`task cancelled by capability`",
            "A retry after a lost answer reads `409 task_not_running`",
            "read the task with `GET`",
            "Use `complete` with `isError` when the task failed; cancel when you chose to stop.",
            "`Tasks::cancel(external_id, reason)`",
        ],
    );
    for text in BODY_TEXTS {
        assert_mentions("Cancel your own task", &section, &[&format!("`{text}`")]);
    }
}

#[test]
fn the_six_400_texts_equal_the_source() {
    let src = read_raw(SOURCE);
    let found: Vec<String> = literals_starting(&src, "invalid_request_error: ")
        .into_iter()
        .filter(|t| BODY_TEXTS.contains(&t.as_str()))
        .collect();
    for text in BODY_TEXTS {
        assert!(
            found.iter().any(|f| f == text),
            "the source does not hold {text:?}"
        );
    }
    // The reason text is a constant in the source: compare it with the doc through its constant.
    let at = src.find("const CANCEL_REASON_TEXT").expect("constant");
    let tail = &src[at..];
    let open = tail.find('"').expect("open") + 1;
    let close = open + tail[open..].find('"').expect("close");
    assert_eq!(&tail[open..close], BODY_TEXTS[5]);
    assert!(
        src.contains("pub(crate) const CANCEL_BODY_CAP_BYTES: usize = super::tasks::PROGRESS_BODY_CAP_BYTES;"),
        "the body cap is the progress cap"
    );
    let progress = read_raw("crates/coordinator/src/gateway/tasks.rs");
    assert!(
        progress.contains("PROGRESS_BODY_CAP_BYTES: usize = 4 * 1024")
            || progress.contains("PROGRESS_BODY_CAP_BYTES: usize = 4096"),
        "the progress cap is 4 KiB"
    );
    let guide = normalise(&read_raw(GUIDE));
    assert_mentions(GUIDE, &guide, &["`409 task_not_running`"]);
    let core = read_raw("crates/coordinator/src/task/mod.rs");
    assert!(
        core.contains("format!(\"task {task_id} cancelled by {capability}\")"),
        "the core line the guide quotes"
    );
    assert!(
        core.contains("CANCEL_REASON_PREFIX: &str = \"reason: \""),
        "the reason prefix the guide quotes"
    );
}

#[test]
fn the_actor_sentences_are_replaced() {
    let guide = read_norm(GUIDE);
    assert_absent(
        GUIDE,
        &guide,
        &[
            "nothing sends it today",
            "The read never answers `capability` as an actor.",
            "`capability`: reserved",
            "Your task ends by a cancel, a timeout or the removal of your capability.",
        ],
    );
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "`capability` the capability itself, when it cancelled its own task",
            "its `actor` is `user`, `operator`, `capability` or `system`, or `null` for a task that completed or failed",
            "The read answers `capability` for a task you cancelled yourself",
            "| `cancelled` | the user, an operator or you cancelled it | `cancelled` | `user`, `operator` or `capability` |",
            "or you, with [the cancel route](#cancel-your-own-task) | `user`, `operator` or `capability` |",
            "To abort the whole task, cancel the task itself (`Tasks::cancel`, [Cancel your own task](#cancel-your-own-task)): its children end with it.",
            "Your task ends by a cancel (the user's, an operator's, or your own with [the cancel route](#cancel-your-own-task), for which you get no notice), a timeout or the removal of your capability.",
        ],
    );
    assert_mentions(
        GUIDE,
        &guide,
        &["has `get`, `extend`, `list` and `cancel`. A task that is not yours"],
    );
    for (name, rel) in [
        ("sdk lib", "crates/capability-sdk/src/lib.rs"),
        ("sdk readme", "crates/capability-sdk/README.md"),
    ] {
        let doc = normalise(&read_raw(rel));
        assert_mentions(name, &doc, &["get, extend, list and cancel"]);
        assert_absent(name, &doc, &["get, extend and list"]);
    }
}

#[test]
fn admin_api_and_install_state_the_keys_and_the_route() {
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "`cancelled_by_capability` (the name of the capability that cancelled its own task with `POST /v1/tasks/<external_id>/cancel`, or cancelled a child of its agent run through `POST /v1/agent-runs/<id>/cancel`, or `null`; always present)",
            "`cancel_note` (the reason it gave, as the tool output rules left it, or `null`; always present;",
            "`cancelled_by` stays a user reference and is `null` for such a cancel.",
            "A cancelled task whose capability cancelled it carries a `delivery`",
            "`cancelled` (also for a capability that cancelled its own task, see `cancelled_by_capability`)",
            "the same `progress`, `progress_at`, `cancel_reason`, `cancelled_by_capability` and `cancel_note` keys",
        ],
    );
    let doc: serde_json::Value =
        serde_json::from_str(&read_raw("docs/openapi.json")).expect("json");
    let props = &doc["components"]["schemas"]["Task"]["properties"];
    assert!(props["cancelled_by_capability"].is_object());
    assert!(props["cancel_note"].is_object());
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "and ends it as cancelled with `POST /v1/tasks/<external_id>/cancel` (author guide section 5g)",
            "Migration `0131_task_self_cancel.sql` adds the nullable column `task.cancel_note` (with a CHECK on its shape) and relaxes the CHECK on the task's delivery columns for one row kind.",
            "The cancel route does not re-check the task's user or grant (cancelling lends no time)",
        ],
    );
    assert_absent(INSTALL, &install, &["Upgrading to self-cancel"]);
}

#[test]
fn the_route_doc_comment_states_the_skipped_recheck() {
    let src = normalise(&read_raw(SOURCE));
    assert_mentions(
        SOURCE,
        &src,
        &["Unlike `extend`, the route does not re-check that the user may still run or that the grant holds"],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_the_risks() {
    let raw = read_raw(STATE);
    assert_table_row(STATE, &raw, ROW_TITLE);
    let row = raw
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row");
    for needle in [
        "docs/specs/2026-12-29-v2-capability-self-cancel.md",
        "`POST /v1/tasks/:external_id/cancel`",
        "`409 task_not_running`",
        "the empty `404`",
        "the capability gets no cancel notice",
        "`task <id> cancelled by <capability>`",
        "`cancelled_by_capability` and `cancel_note`",
        "`Tasks::cancel`",
        "migration `0131`",
        "Risks 609 and 610.",
    ] {
        assert!(
            normalise(row).contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    let bullet = raw
        .lines()
        .find(|l| l.starts_with(BULLET))
        .expect("Current numbers bullet");
    for needle in [
        "docs/specs/2026-12-29-v2-capability-self-cancel.md",
        "one migration (`0131_task_self_cancel.sql`)",
        "one gateway route",
        "two admin task keys",
        "one SDK method",
        "no new environment variable, metric, RBAC rule, network rule or chart value",
        "highest accepted risk 610 (next is 611; risks 609 and 610)",
    ] {
        assert!(
            normalise(bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
    let flat = normalise(&raw);
    assert_mentions(STATE, &flat, &[RISK_609, RISK_610]);
    assert!(
        raw.lines().any(|l| l.starts_with(RISK_609)),
        "risk 609 starts a line"
    );
    assert!(
        raw.lines().any(|l| l.starts_with(RISK_610)),
        "risk 610 starts a line"
    );
    assert_eq!(highest_risk(&raw), 610);
    assert!(risk_exists(&raw, 609) && risk_exists(&raw, 610));
    assert!(!risk_exists(&raw, 611), "risk 611 stays unused");
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = normalise(changelog_unreleased(&log));
    assert_mentions(
        "Unreleased",
        &unreleased,
        &[
            "- Gateway: `POST /v1/tasks/<external_id>/cancel` lets a capability end its own running task as `cancelled`",
            "The capability gets no cancel notice for it; the user hears of it through one follow-up turn",
            "- Admin API: the task views gain `cancelled_by_capability` and `cancel_note`",
            "- SDK (`kubeclaw-capability-sdk`, feature `gateway`): `Tasks::cancel`.",
            "- Operator change: the migration `0131_task_self_cancel.sql` adds the nullable column `task.cancel_note` and relaxes the delivery CHECK for one row kind.",
        ],
    );
    assert!(
        repo_root()
            .join("crates/store/migrations/0131_task_self_cancel.sql")
            .exists(),
        "the migration the docs name exists"
    );
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_self_cancel.rs`", "`Cancel your own task` section"],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_self_cancel"),
        "docs_self_cancel is a no-cluster file"
    );
    assert!(
        read_raw("e2e/gate/baseline-durations.txt")
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some("docs_self_cancel")),
        "the baseline durations list docs_self_cancel"
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
    let guide = read_raw(GUIDE);
    let admin = read_raw(ADMIN);
    let install = read_raw(INSTALL);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let line_of = |doc: &str, start: &str| -> String {
        doc.lines()
            .find(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("no line starting {start:?}"))
            .to_string()
    };
    let texts: Vec<(&str, String)> = vec![
        ("guide section", guide_section(&guide).to_string()),
        (
            "admin task list",
            line_of(
                &admin,
                "Grant `admin:tasks`, read. List of background tasks",
            ),
        ),
        (
            "install bullet",
            line_of(&install, "- **Reading, extending and cancelling a task"),
        ),
        ("status row", line_of(&state, ROW_TITLE)),
        ("bullet", line_of(&state, BULLET)),
        ("risk 609", line_of(&state, "609. **")),
        ("risk 610", line_of(&state, "610. **")),
        (
            "changelog",
            between(
                changelog_unreleased(&log),
                "- Gateway: `POST /v1/tasks/<external_id>/cancel`",
                "\n- Operator change (broker",
            )
            .to_string(),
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
        .strip_prefix("SC")
        .is_some_and(|d| !d.is_empty() && d.len() <= 2 && d.bytes().all(|b| b.is_ascii_digit()))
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
    let mut skip = vec![
        root.join("docs/specs"),
        root.join("e2e/tests/docs_self_cancel.rs"),
    ];
    skip.push(root.join("e2e/target"));
    // The schedule controls docs test has its own `SC` requirement ids (docs/specs/2026-12-27-v2-schedule-controls.md).
    skip.push(root.join("e2e/tests/docs_schedule_controls.rs"));
    let mut found = Vec::new();
    for dir in ["docs", "crates", "reference", "e2e/tests"] {
        scan(&root.join(dir), &skip, &mut found);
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
    assert!(is_requirement_id("SC4") && !is_requirement_id("SCALE") && !is_requirement_id("SC"));
}
