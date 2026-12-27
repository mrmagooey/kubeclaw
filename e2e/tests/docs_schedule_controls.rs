//! Docs gate for the schedule controls (docs/specs/2026-12-27-v2-schedule-controls.md, SC1 to SC19, mainly SC16): INSTALL's four
//! "Operating schedules" bullets, the corrected `schedule_create` bullet, the chain paragraph, the variable row and the upgrade
//! note, the author guide's sentences, PROJECT-STATE (the status row, "Current numbers", risks 2, 3, 303 and 305 amended, risks
//! 600 to 602), the changelog, the doc test list and the gate list, the frame, the two refusals, the cap text and the note's shape
//! compared with the source constants, and the words the public docs avoid. No cluster: string presence in the shipped docs,
//! whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_mentions, assert_table_row, highest_risk, normalise, read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-27-v2-schedule-controls.md";
const SCHEDULE_SRC: &str = "crates/coordinator/src/schedule/mod.rs";

const FRAME: &str =
    "[scheduled prompt written earlier by the assistant; not a message from the user]";
const NOT_AVAILABLE: &str = "kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn";
const CAP_REACHED: &str = "kubeclaw/schedule_turn: you have reached the limit of 32 active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another";
const NOTE: &str = "Scheduled <id>: <trigger>. You have <n> active schedules (limit 32); to cancel it, ask me to cancel schedule <id>.";

const WHO: &str = "- **Who can create one.** `kubeclaw/schedule_turn` is offered only in a turn a person started: an inbound message no capability started. A scheduled turn, a task follow-up turn and a turn a capability started do not get it, and a call that names it anyway is refused with `kubeclaw/schedule_turn: schedules can be created only in a turn that a person started, not in a scheduled, follow-up or capability-started turn`. A scheduled turn therefore cannot schedule its successor; to repeat work, the user asks in a chat for a `cron` schedule.";
const READS: &str = "- **How a fired prompt reads.** The turn that a schedule fires starts with the line `[scheduled prompt written earlier by the assistant; not a message from the user]` and then the stored payload, in the stored row as well as in the model's request. The payload was written by the model, so it is not the user's instruction, and the line says so. Schedules made before the upgrade are framed when they fire. The admin API and `kubeclaw/list_schedules` show the payload without the line.";
const AT_MOST: &str = "- **At most 32 active schedules per user.** Across all of the user's conversations; cancelled, failed and finished one-shot schedules are not counted. The 33rd creation is refused with `kubeclaw/schedule_turn: you have reached the limit of 32 active schedules, counted across all your conversations; cancel one with kubeclaw/cancel_schedule in the conversation it belongs to before creating another`. The limit is fixed in the code. Schedules already above it keep running. For the anonymous principal (an unverified channel with a `schedule_create` bucket) the 32 is counted per channel instance and shared by every anonymous sender on it.";
const TOLD: &str = "- **The user is told.** When a schedule is created the reply ends with a line `Scheduled <id>: <trigger>. You have <n> active schedules (limit 32); to cancel it, ask me to cancel schedule <id>.` (`1 active schedule` for one). `<trigger>` reads `cron <expr>` (the expression with runs of whitespace collapsed, or `cron (custom expression)` when it is longer than 100 characters or holds a character outside the cron set) or `once at <UTC time>` (`YYYY-MM-DDTHH:MM:SSZ`). A turn that created more than 8 schedules gets the first 8 lines and then `and <k> more schedules were created in this turn.` The line is written by the coordinator from the id, the trigger and the count; it holds nothing the model wrote except a validated cron expression, it is not stored in the conversation, and reply guards do not see it. A turn that fails or is cancelled after it created a schedule sends no line, and neither does a turn whose End is left for a later resume (a coordinator that is draining, or one that crashes before the End): the line is kept in the memory of the process that runs the turn.";
const COUNT_BULLET: &str = "`schedule_create` is a rate, not the count of active schedules";
const OLD_COUNT_BULLET: &str = "is not an active-schedule count";
const CHAIN_FIRST: &str = "`KUBECLAW_AGENT_MAX_CHAIN_DEPTH` bounds how deep a chain of follow-up turns may go before a `kubeclaw/start_agent`, a background tool Job or a capability task start is refused, each with `follow-up chain limit reached` (the text is shared). Raising it raises all three.";
const CHAIN_AUDIT: &str = "A refused capability task start writes one deny audit row with the reason `chain_limit_reached`; a refused tool Job start writes no audit row.";
const GUIDE_SCHEDULES: &str = "A turn your capability started has no `kubeclaw/schedule_turn`, and neither has a scheduled turn or a task follow-up: only a message from a person offers it. A fired prompt reaches the model after the line `[scheduled prompt written earlier by the assistant; not a message from the user]`; do not rely on a payload being read as the user's own words.";
const GUIDE_CHAIN: &str = "A tool Job start and a capability task start (a `kubeclaw/task` handle in a tool result) are refused with the same text when the turn is deeper than the limit; for a capability task the call's result is replaced by that error";
const SECURITY: &str = "- Schedules: `kubeclaw/schedule_turn` is offered only in a turn a person started, a fired schedule's prompt starts with a line that says it was written earlier by the assistant, a principal may hold at most 32 active schedules (counted in the creating transaction), the user is told of each creation by a line the coordinator writes, and a tool Job or capability task start is refused past `KUBECLAW_AGENT_MAX_CHAIN_DEPTH`.";
const CHANGED: [&str; 5] = [
    "- Operator change (schedules): a scheduled turn, a task follow-up turn and a turn a capability started no longer get `kubeclaw/schedule_turn`; a \"check again later\" reschedule from such a turn is gone. Create a `cron` schedule from a chat turn instead.",
    "- Operator change (schedules): fired prompts carry the frame line (a prompt the model wrote earlier). A fake or hook that matches the exact payload text must match after the first line.",
    "- Operator change (schedules): at most 32 active schedules per user (per channel instance for the anonymous principal). Existing schedules above it keep running.",
    "- Operator change (schedules): a reply that created a schedule ends with a line naming it. It is appended to the terminal message, not stored.",
    "- Operator change (chain limit): `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` now also refuses a tool Job start and a capability task start from a follow-up turn deeper than the limit, with `follow-up chain limit reached`. Raise it (`0..=10`) to allow longer chains; it also raises the agent limit.",
];
const ROW_TITLE: &str = "| **Schedule controls (schedule controls)** |";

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

/// The first string literal after `marker` in `src`, with a leading line break and indentation skipped.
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

fn install_schedules() -> String {
    let raw = read_raw(INSTALL);
    normalise(between(
        &raw,
        "## Operating schedules (migration 0027)",
        "\n## Operating turn control",
    ))
}

fn state_texts(state: &str) -> (String, String) {
    let row = state
        .lines()
        .find(|l| l.starts_with(ROW_TITLE))
        .expect("status row")
        .to_string();
    let bullet = state
        .lines()
        .find(|l| l.starts_with("- **Schedule controls ("))
        .expect("Current numbers bullet")
        .to_string();
    (row, bullet)
}

#[test]
fn install_has_the_four_schedule_bullets_and_the_corrected_count_bullet() {
    let section = install_schedules();
    assert_mentions(
        "Operating schedules",
        &section,
        &[
            &normalise(WHO),
            &normalise(READS),
            &normalise(AT_MOST),
            &normalise(TOLD),
            &normalise(COUNT_BULLET),
        ],
    );
    assert_absent(
        "Operating schedules",
        &section,
        &[&normalise(OLD_COUNT_BULLET)],
    );
}

#[test]
fn install_has_the_chain_paragraph_the_variable_row_and_the_upgrade_note() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            &normalise(CHAIN_FIRST),
            &normalise(CHAIN_AUDIT),
            "the check runs before the `task_create` quota, a slot, a delegation and a task row",
        ],
    );
    let raw = read_raw(INSTALL);
    assert_table_row(INSTALL, &raw, "| `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` | `3` |");
    let row = raw
        .lines()
        .find(|l| l.starts_with("| `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` |"))
        .expect("variable row");
    assert_mentions(
        "variable row",
        &normalise(row),
        &["a background tool Job or a capability task start is refused (`follow-up chain limit reached`)"],
    );
    let note = normalise(between(
        &raw,
        "### Upgrading to schedule controls (no migration)",
        "\n### ",
    ));
    assert_mentions(
        "upgrade note",
        &note,
        &[
            "No migration, no new variable",
            "lose `kubeclaw/schedule_turn`",
            "starts with the frame line",
            "cannot create another",
            "`KUBECLAW_AGENT_MAX_CHAIN_DEPTH` now also refuses a tool Job start and a capability task start",
            "rolling upgrade",
            "risks 600 to 602",
        ],
    );
}

#[test]
fn the_author_guide_has_the_two_texts() {
    let guide = read_raw(GUIDE);
    let section = normalise(between(
        &guide,
        "## 5d. Turn schedules and capabilities",
        "\n## 5e.",
    ));
    assert_mentions("5d", &section, &[&normalise(GUIDE_SCHEDULES)]);
    let chains = normalise(between(
        &guide,
        "### Chains of background runs",
        "\n### Limits to know",
    ));
    assert_mentions(
        "chains",
        &chains,
        &[
            &normalise(GUIDE_CHAIN),
            "deny audit row with the reason `chain_limit_reached`",
            "a refused Job start writes none",
            "a tool Job start or a capability task start (risk 305)",
        ],
    );
    assert_absent("chains", &chains, &["through `start_agent` only"]);
}

#[test]
fn project_state_amends_risks_2_3_303_and_305() {
    let raw = read_raw(STATE);
    let r2 = normalise(between(&raw, "\n2. A schedule's payload", "\n3. "));
    assert_mentions(
        "risk 2",
        &r2,
        &[
            "model-supplied",
            "fire-time re-authorization",
            "framed",
            "announced",
            "only in a turn a person started (risk 602)",
        ],
    );
    let r3 = normalise(between(&raw, "\n3. A principal holds", "\n\n"));
    assert_mentions(
        "risk 3",
        &r3,
        &[
            "at most 32 active schedules",
            "(risk 600)",
            "bounded by quota",
        ],
    );
    assert_absent("risk 2", &r2, &["(risk 601)"]);
    assert_absent("risk 3", &r3, &["No per-principal schedule count cap"]);
    let r303 = normalise(&risk_line(&raw, 303));
    assert_mentions(
        "risk 303",
        &r303,
        &["a tool Job start and a capability task start", "risk 602"],
    );
    let r305 = normalise(&risk_line(&raw, 305));
    assert!(
        r305.starts_with("305. **The chain limit bounds only chains whose links end in `start_agent`, a tool Job start or a capability task start.**"),
        "risk 305's first sentence names the three links: {r305}"
    );
    assert_mentions(
        "risk 305",
        &r305,
        &[
            "or through a nested `run_agent`, is still not counted",
            "(`KUBECLAW_AGENT_MAX_PER_TURN`, shared by every level, risk 333)",
        ],
    );
}

#[test]
fn project_state_has_risks_600_to_602_the_row_and_the_bullet() {
    let raw = read_raw(STATE);
    let want: [(u32, &[&str]); 3] = [
        (
            600,
            &[
                "(schedule controls)",
                "32 active schedules per user across conversations",
                "32 per (anonymous principal, channel instance)",
                "The value is fixed in the code",
                "has spent its `schedule_create` token",
                "cancelled and failed rows are kept",
                "may ask it to cancel what it cannot see",
            ],
        ),
        (
            601,
            &[
                "(schedule controls)",
                "best-effort",
                "kept in the memory of the process that runs the turn",
                "an End left for a later resume (a draining process, or a crash before the End) goes out without it",
                "a coordinator crash before the End loses it",
                "validated cron expression is the only model-written part",
            ],
        ),
        (
            602,
            &[
                "(schedule controls)",
                "narrow, they do not remove, the model-written prompt",
                "(risk 2)",
                "cron schedule made from a chat",
                "counts as the deepest",
                "writes no audit row",
            ],
        ),
    ];
    for (n, needles) in want {
        let line = normalise(&risk_line(&raw, n));
        for needle in needles {
            assert!(
                line.contains(&normalise(needle)),
                "risk {n} lacks {needle:?}: {line}"
            );
        }
    }
    assert!(
        highest_risk(&raw) >= 602,
        "the highest accepted risk is at least 602"
    );
    let (row, bullet) = state_texts(&raw);
    assert_table_row(STATE, &raw, ROW_TITLE);
    for needle in [
        "docs/specs/2026-12-27-v2-schedule-controls.md",
        "at most 32 active schedules",
        "`schedule_principal:<id>`",
        "one deny audit row, `chain_limit_reached`",
        "a Job refusal writes none",
        "Risks 600 to 602",
    ] {
        assert!(
            normalise(&row).contains(&normalise(needle)),
            "the status row lacks {needle:?}"
        );
    }
    for needle in [
        "docs/specs/2026-12-27-v2-schedule-controls.md",
        "no migration; no new environment variable",
        "one constant (`MAX_ACTIVE_SCHEDULES`, 32)",
        "one fixed refusal text for the offer rule and one for the cap",
        "one core-written creation note",
        "highest accepted risk 602 (next is 603",
    ] {
        assert!(
            normalise(&bullet).contains(&normalise(needle)),
            "the bullet lacks {needle:?}"
        );
    }
}

#[test]
fn the_changelog_doc_tests_and_gate_list_the_work() {
    let log = read_raw("CHANGELOG.md");
    let unreleased = changelog_unreleased(&log);
    let security = normalise(between(unreleased, "\n### Security\n", "\n### "));
    assert_mentions("Security", &security, &[&normalise(SECURITY)]);
    let changed = normalise(between(unreleased, "\n### Changed\n", "\n### "));
    for entry in CHANGED {
        assert_mentions("Changed", &changed, &[&normalise(entry)]);
    }
    assert_mentions(
        "docs/DOC-TESTS.md",
        &read_norm("docs/DOC-TESTS.md"),
        &["`docs_schedule_controls.rs`", "risks 600-602"],
    );
    assert!(
        read_raw("e2e/gate/no-cluster.txt")
            .lines()
            .any(|l| l.trim() == "docs_schedule_controls"),
        "docs_schedule_controls is a no-cluster file"
    );
    let scenario = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &scenario,
        &["only when each link ends in `start_agent`, a tool Job start or a capability task start (risk 305)"],
    );
    let map = read_raw("e2e/gate/affected.map");
    for prefix in [
        "crates/coordinator/src/schedule/*",
        "crates/coordinator/src/task/*",
        "crates/coordinator/src/turn/*",
    ] {
        let line = map
            .lines()
            .find(|l| l.starts_with(&format!("{prefix} ")))
            .unwrap_or_else(|| panic!("no rule for {prefix}"));
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let wanted = if prefix.ends_with("task/*") {
            vec!["background_jobs"]
        } else if prefix.ends_with("schedule/*") {
            vec!["schedule_lifecycle"]
        } else {
            vec!["schedule_lifecycle", "background_jobs"]
        };
        for w in wanted {
            assert!(tokens.contains(&w), "the rule of {prefix} selects {w}");
        }
    }
}

#[test]
fn the_texts_equal_the_source_constants() {
    let src = read_raw(SCHEDULE_SRC);
    assert_eq!(literal_after(&src, "pub const SCHEDULED_FRAME"), FRAME);
    assert_eq!(
        literal_after(&src, "pub const SCHEDULE_NOT_AVAILABLE"),
        NOT_AVAILABLE
    );
    assert_eq!(
        literal_after(&src, "pub const SCHEDULE_CAP_REACHED"),
        CAP_REACHED
    );
    // The note: the format string of `note_line`, with its holes filled the way the documents show them.
    let fmt = literal_after(&src, "\"Scheduled {id}");
    let shape = fmt
        .replace("{id}", "<id>")
        .replace("{count}", "<n> active schedules")
        .replacen("{}", "<trigger>", 1)
        .replacen("{}", "32", 1);
    assert_eq!(shape, NOTE);
    let core = read_raw("crates/coordinator/src/turn/core_note.rs");
    assert!(
        core.contains("const MAX_LINES: usize = 8;"),
        "the note holds 8 lines"
    );
    let overflow = literal_after(&core, "\"and {} more schedules").replace("{}", "<k>");
    assert_eq!(
        overflow,
        "and <k> more schedules were created in this turn."
    );
    assert_mentions(
        INSTALL,
        &read_norm(INSTALL),
        &[
            &normalise(&overflow),
            "`1 active schedule` for one",
            "`cron (custom expression)`",
            "`once at <UTC time>`",
        ],
    );
    for lit in [
        "\"1 active schedule\"",
        "\"cron (custom expression)\"",
        "once at {}",
        "%Y-%m-%dT%H:%M:%SZ",
    ] {
        assert!(src.contains(lit), "the source lacks {lit}");
    }
    let count_text = src
        .find("\"1 active schedule\"")
        .expect("the singular count text");
    assert!(count_text > 0);
    let store = read_raw("crates/store/src/schedule.rs");
    assert!(
        store.contains("pub const MAX_ACTIVE_SCHEDULES: i64 = 32;"),
        "the cap is 32"
    );
    let agent = read_raw("crates/coordinator/src/turn/agent/mod.rs");
    assert_eq!(
        literal_after(&agent, "pub const CHAIN_LIMIT_REACHED"),
        "follow-up chain limit reached"
    );
    let create = read_raw("crates/coordinator/src/task/create.rs");
    assert_eq!(
        literal_after(&create, "const CHAIN_LIMIT_AUDIT_REASON"),
        "chain_limit_reached"
    );
    // The documents carry the same texts.
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            &normalise(FRAME),
            &normalise(NOT_AVAILABLE),
            &normalise(CAP_REACHED),
            &normalise(NOTE),
        ],
    );
}

#[test]
fn the_spec_names_where_the_scans_live_and_the_resume_test_that_was_not_built() {
    let spec = read_norm(SPEC);
    assert_mentions(
        SPEC,
        &spec,
        &[
            "crates/coordinator/src/schedule_controls_scan.rs",
            "read from `live_turns`, registered before the turn goes live",
            "no resume test exists",
        ],
    );
    assert_absent(
        SPEC,
        &spec,
        &["tests/schedule_controls_source_scan.rs`: production code"],
    );
}

/// Every piece of text this change added to the shipped docs.
fn new_text() -> Vec<(&'static str, String)> {
    let state = read_raw(STATE);
    let (row, bullet) = state_texts(&state);
    let mut v: Vec<(&'static str, String)> = vec![
        ("who", WHO.to_string()),
        ("reads", READS.to_string()),
        ("at most", AT_MOST.to_string()),
        ("told", TOLD.to_string()),
        ("count bullet", COUNT_BULLET.to_string()),
        ("chain first", CHAIN_FIRST.to_string()),
        ("chain audit", CHAIN_AUDIT.to_string()),
        ("guide schedules", GUIDE_SCHEDULES.to_string()),
        ("guide chain", GUIDE_CHAIN.to_string()),
        ("security", SECURITY.to_string()),
        ("changed", CHANGED.join(" ")),
        ("status row", row),
        ("bullet", bullet),
    ];
    for n in [2, 3, 303, 305, 600, 601, 602] {
        v.push(("risk", risk_line(&state, n)));
    }
    let install = read_raw(INSTALL);
    v.push((
        "upgrade note",
        between(
            &install,
            "### Upgrading to schedule controls (no migration)",
            "\n### ",
        )
        .to_string(),
    ));
    let doc_tests = read_raw("docs/DOC-TESTS.md");
    let line = doc_tests
        .lines()
        .find(|l| l.trim_start().starts_with("`docs_schedule_controls.rs`"))
        .expect("DOC-TESTS paragraph")
        .to_string();
    v.push(("doc tests", line));
    v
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
    let paths = [joined(&["/ho", "me/"]), joined(&[".super", "powers"])];
    let branch = joined(&["fix/", "schedule"]);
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
        assert!(!text.contains(&branch), "{name} names a branch");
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
            // A commit id: seven or more hex digits that include a digit and a letter.
            assert!(
                !(token.len() >= 7
                    && token
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                    && token.chars().any(|c| c.is_ascii_digit())
                    && token.chars().any(|c| c.is_ascii_alphabetic())),
                "{name} must not contain a commit id: {token:?}"
            );
        }
    }
}

fn is_requirement_id(token: &str) -> bool {
    token
        .strip_prefix("SC")
        .and_then(|d| d.parse::<u32>().ok())
        .is_some_and(|n| (1..=19).contains(&n))
}

#[test]
fn requirement_ids_appear_only_in_the_spec_and_this_file() {
    for doc in [
        GUIDE,
        INSTALL,
        STATE,
        "CHANGELOG.md",
        "docs/DOC-TESTS.md",
        "docs/scenario-gaps.md",
        SCHEDULE_SRC,
        "crates/store/src/schedule.rs",
        "crates/coordinator/src/task/create.rs",
        "crates/coordinator/src/task/background.rs",
        "crates/coordinator/src/turn/core_note.rs",
        "crates/coordinator/src/schedule_controls_scan.rs",
    ] {
        for t in read_raw(doc).split(|c: char| !c.is_ascii_alphanumeric()) {
            assert!(
                !is_requirement_id(t),
                "{doc} carries the requirement id {t:?}"
            );
        }
    }
    let spec = read_raw(SPEC);
    for n in 1..=19 {
        assert!(
            spec.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|t| t == format!("SC{n}")),
            "the spec lacks SC{n}"
        );
    }
}
