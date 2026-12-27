//! Docs gate for task state, deadline extension, the nested-call limit and admin task visibility
//! (docs/specs/2026-12-26-v2-task-state-and-visibility.md TV2 to TV15, TV20 to TV26, sections 8 and 9.5): the author guide's
//! `### Read your task` and `### Extend the deadline`, the read's end vocabulary beside (and apart from) the notice's, the request
//! `_meta` row, the manifest row, the corrected progress text, ADMIN-API, INSTALL, PROJECT-STATE (status row, "Current numbers",
//! risks 587 to 591), the changelog, the doc test list, and the words the public docs avoid. No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, normalise, read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

/// The text after `start` up to the next line that begins with `end_prefix` (or the end of the document).
fn between<'a>(doc: &'a str, start: &str, end_prefix: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let end = rest.find(end_prefix).unwrap_or(rest.len());
    &rest[..end]
}

fn read_section(guide: &str) -> &str {
    between(guide, "### Read your task\n", "\n### ")
}

fn extend_section(guide: &str) -> &str {
    between(guide, "### Extend the deadline\n", "\n### ")
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

/// Every string literal that follows `"` in the array body of a `const NAME: &[&str] = &[ ... ];` of `src`.
fn str_array(src: &str, name: &str) -> Vec<String> {
    let at = src
        .find(&format!("const {name}"))
        .unwrap_or_else(|| panic!("no const {name}"));
    let rest = &src[at..];
    let open = rest.find("&[").expect("array start") + 2;
    let close = rest[open..].find("];").expect("array end");
    rest[open..open + close]
        .split('"')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// The new text of this change, to scan for the words and identifiers the shipped docs avoid.
fn new_text() -> Vec<(&'static str, String)> {
    let guide = read_raw(GUIDE);
    let admin = read_raw(ADMIN);
    let install = read_raw(INSTALL);
    let state = read_raw(STATE);
    let log = read_raw("CHANGELOG.md");
    let mut out = vec![
        ("guide read", read_section(&guide).to_string()),
        ("guide extend", extend_section(&guide).to_string()),
        (
            "guide progress",
            between(&guide, "### Progress and activity today\n", "\n## ").to_string(),
        ),
        (
            "guide read vocabulary",
            between(
                &guide,
                "**The read has its own vocabulary.**",
                "\n### Limits",
            )
            .to_string(),
        ),
        (
            "admin tree",
            between(&admin, "### GET /admin/tasks/:id/tree\n", "\n### ").to_string(),
        ),
    ];
    let mut bullets = String::new();
    for lead in [
        "- **Following an engine task.**",
        "- **Reading and extending a task (capability routes).**",
        "- **Nested-call limit per capability.**",
        "- **`kubeclaw/tasks_allowed`.**",
    ] {
        bullets.push_str(between(&install, lead, "\n- **"));
        bullets.push('\n');
    }
    out.push(("install", bullets));
    let mut risks = String::new();
    for n in 587..=591 {
        risks.push_str(&risk_line(&state, n));
        risks.push('\n');
    }
    out.push(("risks", risks));
    let from = log
        .find("- Gateway: `GET /v1/tasks/<external_id>`")
        .expect("changelog entry");
    out.push((
        "changelog",
        log[from..].lines().take(4).collect::<Vec<_>>().join("\n"),
    ));
    out
}

#[test]
fn the_guide_has_the_two_headings_in_place() {
    let raw = read_raw(GUIDE);
    assert_heading(GUIDE, &raw, "### Read your task");
    assert_heading(GUIDE, &raw, "### Extend the deadline");
    let progress = raw
        .find("\n### Report progress\n")
        .expect("### Report progress");
    let read = raw.find("\n### Read your task\n").unwrap();
    let extend = raw.find("\n### Extend the deadline\n").unwrap();
    let model = raw
        .find("\n### What the model sees\n")
        .expect("### What the model sees");
    assert!(
        progress < read && read < extend && extend < model,
        "the sections follow ### Report progress"
    );
}

#[test]
fn read_your_task_pins_its_sentences() {
    let raw = read_raw(GUIDE);
    let section = normalise(read_section(&raw));
    assert_mentions(
        "read your task",
        &section,
        &[
            "GET <gateway route>/v1/tasks/<external_id>",
            "`status` is the EFFECTIVE status",
            "a running task whose deadline has passed reads `timed_out` before the coordinator's sweep writes the row",
            "`ended_at` is `null`",
            "The read never shows `cancelled_by` or `cancel_reason`, the description, the result or the progress note",
            "404, empty body",
            "indistinguishable on purpose",
            "`wrong_kind`",
            "`not_declared`",
            "`Cache-Control: no-store`",
        ],
    );
}

#[test]
fn extend_the_deadline_pins_its_sentences() {
    let raw = read_raw(GUIDE);
    let section = normalise(extend_section(&raw));
    assert_mentions(
        "extend the deadline",
        &section,
        &[
            "POST <gateway route>/v1/tasks/<external_id>/extend",
            "{\"deadline_seconds\": 7200}",
            "an integer from 1 to 604800, counted from the task's CREATION",
            "equal to the current deadline is a `200` no-op",
            "an earlier one is a `400`",
            "empty `404`, then `409 task_not_running`, then `400 invalid_deadline`",
            "a malformed body (`400`, before any row is read)",
            "`409 task_not_running`",
            "`400 invalid_deadline`",
            "at most 1 KiB",
            "task deadline extended by capability",
            "Seven days from creation is the ceiling",
        ],
    );
    // The gateway refusal table names the code too.
    assert_mentions(
        "gateway refusal table",
        &read_norm(GUIDE),
        &["| 400 `invalid_deadline` on `POST /v1/tasks/<id>/extend`"],
    );
}

#[test]
fn the_read_vocabulary_matches_the_source_and_the_notice_is_unchanged() {
    let src = read_raw("crates/coordinator/src/gateway/task_state.rs");
    let reasons = str_array(&src, "READ_END_REASONS");
    let actors = str_array(&src, "READ_ACTORS");
    assert_eq!(reasons.len(), 9, "{reasons:?}");
    assert_eq!(actors, ["user", "operator", "system"], "{actors:?}");
    let guide = read_raw(GUIDE);
    let vocab = between(
        &guide,
        "**The read has its own vocabulary.**",
        "\n### Limits",
    );
    for r in &reasons {
        assert!(
            vocab.contains(&format!("| `{r}` |")),
            "the read table has no row for `{r}`"
        );
    }
    for a in &actors {
        assert!(
            vocab.contains(&format!("`{a}`")),
            "the read table names the actor `{a}`"
        );
    }
    let norm = normalise(vocab);
    assert_mentions(
        "read vocabulary",
        &norm,
        &[
            "a client treats any value it does not know as `other`",
            "The notice's table above is unchanged",
            "it never carries `completed` or `failed`",
            "or `null` for a task that completed or failed",
        ],
    );
    // The notice's seven reasons and four actors are still the ones the guide lists before the read's table.
    let notice = between(
        &guide,
        "### Cancellation and timeouts\n",
        "**The read has its own vocabulary.**",
    );
    assert_mentions(
        "notice vocabulary",
        &normalise(notice),
        &[
            "`end_reason` is one of `deadline`, `cancelled`, `capability_removed`, `tasks_undeclared`, `conversation_deleted`, `refused`, `other`; `actor` is one of `user`, `operator`, `capability`, `system`",
        ],
    );
    assert!(
        !notice.contains("| `completed` |") && !notice.contains("| `failed` |"),
        "the notice's table never carries completed or failed"
    );
    let cap = read_raw("crates/coordinator/src/task/cap_notice.rs");
    let from = cap.find("impl EndReason").expect("impl EndReason");
    let to = cap.find("fn prefix(").expect("fn prefix");
    let notice_values: Vec<&str> = cap[from..to]
        .lines()
        .filter(|l| l.contains("=> \""))
        .filter_map(|l| l.split("=> \"").nth(1))
        .filter_map(|r| r.split('"').next())
        .collect();
    assert_eq!(
        notice_values.len(),
        11,
        "seven end reasons and four actors: {notice_values:?}"
    );
    for v in notice_values
        .iter()
        .filter(|v| !matches!(**v, "capability"))
    {
        assert!(
            reasons.iter().any(|r| r == v) || actors.iter().any(|a| a == v),
            "{v} is in the read vocabulary"
        );
    }
}

#[test]
fn the_meta_row_and_the_hint_wording_are_present() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        "request _meta",
        &guide,
        &[
            "| `kubeclaw/tasks_allowed` | a JSON boolean: whether a task handle you return from this call may start a task |",
            "only on a call of the turn loop to a capability whose manifest declares `uses.tasks`",
            "`true` means a returned task handle may start a task, not that it will",
            "It is `true` in a model's turn and in a scheduled turn, and `false` in a foreground run, a background run and an agent-run API run",
            "It is absent on hooks and lifecycle calls, on a nested `/mcp` call and on an upstream (broker) target",
            "It is also `false` when the turn is a follow-up deeper than the follow-up chain limit (`KUBECLAW_AGENT_MAX_CHAIN_DEPTH`",
            "and when the capability has no active service principal",
            "the flag does not reflect the quota or the running-task limit",
            "Treat the key as a hint",
        ],
    );
    let src = read_raw("crates/coordinator/src/capability/mod.rs");
    assert!(
        src.contains("\"kubeclaw/tasks_allowed\""),
        "the coordinator spells the key as the docs do"
    );
}

#[test]
fn the_manifest_reference_names_the_member_and_its_range() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        "manifest",
        &guide,
        &[
            "- `nested_calls_per_task`: capabilities only (a tool manifest cannot): an integer from 1 to 100000",
            "`nested_calls_per_task` (capabilities only: an integer from 1 to 100000",
            "the effective value is the smaller of this and the deployment value, and at least 1",
            "Set it only after every coordinator replica is upgraded",
        ],
    );
    let schema = read_raw("crates/proto/schemas/manifest-capability.schema.json");
    assert!(
        schema.contains("nested_calls_per_task"),
        "the schema has the member"
    );
}

#[test]
fn the_progress_text_is_corrected() {
    let guide = read_raw(GUIDE);
    assert_absent(
        GUIDE,
        &normalise(&guide),
        &[
            "The progress note is not in any admin view",
            "neither `GET /admin/tasks` nor `GET /admin/agent-runs` shows it",
            "which stay hidden from admin views",
        ],
    );
    let install = read_norm(INSTALL);
    assert_absent(INSTALL, &install, &["The admin task views do not show it"]);
    let part = normalise(between(
        &guide,
        "### Progress and activity today\n",
        "\n## ",
    ));
    assert_mentions(
        "progress and activity",
        &part,
        &[
            "`progress` and `progress_at` on `GET /admin/tasks[/:id]` and on `GET /admin/agent-runs[/:id]`",
            "`GET /admin/tasks/<id>/tree`",
            "`admin:tasks` and `admin:agent_runs`",
        ],
    );
}

#[test]
fn admin_api_documents_the_new_keys_and_the_tree() {
    let raw = read_raw(ADMIN);
    assert_heading(ADMIN, &raw, "### GET /admin/tasks/:id/tree");
    let list = normalise(between(
        &raw,
        "### GET /admin/tasks\n",
        "\n### GET /admin/tasks/:id\n",
    ));
    assert_mentions(
        "GET /admin/tasks",
        &list,
        &[
            "`progress`",
            "`progress_at`",
            "`cancel_reason`",
            "On the task of a direct tool call only `progress` and `progress_at` are omitted",
        ],
    );
    let runs = normalise(between(
        &raw,
        "### GET /admin/agent-runs\n",
        "\n### GET /admin/agent-runs/:id\n",
    ));
    assert_mentions(
        "GET /admin/agent-runs",
        &runs,
        &[
            "| `progress`, `progress_at` |",
            "progress, progress_at, api_key}",
            "`progress`, `progress_at` and, on the task",
        ],
    );
    let tree = normalise(between(&raw, "### GET /admin/tasks/:id/tree\n", "\n### "));
    assert_mentions(
        "GET /admin/tasks/:id/tree",
        &tree,
        &[
            "Grants `admin:tasks`, read, AND `admin:agent_runs`, read",
            "checks the second before it reads any row",
            "a malformed id still answers `400 invalid_id` first",
            "`run_id` and `run_status` are `null` when it has none",
            "joined to its NEWEST run",
            "At most 256 children are listed; `truncated` is `true` when there were more",
            "answers `200` with `children: []`",
            "omitted for a direct tool call",
            "show them as text",
        ],
    );
}

#[test]
fn install_states_the_paragraphs_and_the_upgrade_note() {
    let install = read_norm(INSTALL);
    assert_mentions(
        "INSTALL",
        &install,
        &[
            "**Following an engine task.**",
            "`GET /admin/tasks/<id>/tree` (grants `admin:tasks` and `admin:agent_runs`)",
            "at most 256 children (`truncated` says more exist)",
            "an empty list for a task that is not a capability task",
            "a client shows it as text and never acts on it",
            "**Reading and extending a task (capability routes).**",
            "**Nested-call limit per capability.**",
            "`uses.nested_calls_per_task` (an integer from 1 to 100000)",
            "it never rises above the deployment value",
            "**Upgrade note:** set the member only after every coordinator replica runs this release",
            "**`kubeclaw/tasks_allowed`.**",
            "It is a hint; creation can still be refused.",
        ],
    );
}

#[test]
fn project_state_has_the_row_the_bullet_and_risks_587_to_591() {
    let raw = read_raw(STATE);
    for n in 587..=591 {
        assert_risk_exists(n);
    }
    let want: [(u32, &[&str]); 5] = [
        (
            587,
            &[
                "`kubeclaw/tasks_allowed: true` is a hint",
                "Creation can still be refused",
                "absent where the flag is not decided",
            ],
        ),
        (
            588,
            &[
                "extend its task repeatedly",
                "no rate limit",
                "seven days from its creation",
                "running slot",
            ],
        ),
        (
            589,
            &[
                "read from the manifest on every call",
                "refuses a running task's further calls at once",
                "one more indexed read",
                "predates the member",
            ],
        ),
        (
            590,
            &[
                "progress note and the tree show capability-written text",
                "at most 200 characters",
                "render it as text",
            ],
        ),
        (
            591,
            &[
                "overdue running task as `timed_out` before the sweep writes it",
                "`ended_at` is `null`",
                "still says `running`",
            ],
        ),
    ];
    for (n, needles) in want {
        let line = risk_line(&raw, n);
        assert!(
            line.contains("(task state and visibility)"),
            "risk {n} names the feature: {line}"
        );
        for needle in needles {
            assert!(
                normalise(&line).contains(&normalise(needle)),
                "risk {n} lacks {needle:?}: {line}"
            );
        }
    }
    assert!(
        highest_risk(&raw) >= 591,
        "the highest accepted risk is at least 591"
    );
    assert_table_row(
        STATE,
        &raw,
        "| **Capability task state, deadline extension, nested-call limit and admin task visibility (task state and visibility)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "docs/specs/2026-12-26-v2-task-state-and-visibility.md",
            "highest accepted risk 591 (next is 592",
            "no migration",
            "no new environment variable",
            "`GET /admin/tasks/:id/tree`",
        ],
    );
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    assert_changelog_mentions(&[
        "GET /v1/tasks/<external_id>",
        "/extend",
        "kubeclaw/tasks_allowed",
        "uses.nested_calls_per_task",
        "GET /admin/tasks/:id/tree",
        "invalid_deadline",
    ]);
    let doc_tests = read_norm("docs/DOC-TESTS.md");
    assert_mentions(
        "docs/DOC-TESTS.md",
        &doc_tests,
        &[
            "`docs_task_state_visibility.rs`",
            "risks 587-591",
            "`### Read your task`",
        ],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines()
            .any(|l| l.trim() == "docs_task_state_visibility"),
        "docs_task_state_visibility is a no-cluster file"
    );
}

#[test]
fn the_new_text_avoids_the_words_identifiers_and_paths_public_docs_avoid() {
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
    for (name, text) in new_text() {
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
            // A letter-digit identifier of a review, finding or task (one capital letter and one or two digits).
            assert!(
                !((b.len() == 2 || b.len() == 3)
                    && b[0].is_ascii_uppercase()
                    && b[1..].iter().all(char::is_ascii_digit)),
                "{name} must not contain the identifier {token:?}"
            );
        }
        assert!(
            !text.to_lowercase().contains("exactly once"),
            "{name} makes no exactly-once promise"
        );
    }
}

#[test]
fn no_shipped_doc_carries_a_requirement_id() {
    for doc in [
        GUIDE,
        INSTALL,
        ADMIN,
        STATE,
        "CHANGELOG.md",
        "docs/DOC-TESTS.md",
        "docs/capability-server-guide.md",
    ] {
        let raw = read_raw(doc);
        let tokens = raw.split(|c: char| !c.is_ascii_alphanumeric());
        for t in tokens {
            let digits = t.strip_prefix("TV");
            assert!(
                !digits.is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
                "{doc} carries the requirement id {t:?}"
            );
        }
    }
}
