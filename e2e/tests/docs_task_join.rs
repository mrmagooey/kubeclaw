//! Docs gate for the task join (docs/specs/2026-10-30-v2-task-join.md section 6). No cluster: string presence in the shipped docs,
//! whitespace-normalised.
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
fn the_author_guides_document_join_tasks() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &[
            "### Grouping several tasks' results (`kubeclaw/join_tasks`)",
            "`task <id> started: <description>; to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids`",
            "`results of task group <group> (<k> of <n> tasks)`",
            "`; cancelled: <id1>, <id2>`",
            "Each member is authorized on its own",
            "`wait_seconds` (60 to 86400, default 3600)",
            "your `on_task_complete` hook is unchanged",
        ],
    );
    assert_mentions(
        "tool-author-guide.md",
        &read_norm("docs/tool-author-guide.md"),
        &[
            "`task <id> started: background tool <name>; to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids`",
            "### Several Jobs, one reply (`kubeclaw/join_tasks`)",
            "A task still running when the wait is over leaves the group and delivers alone",
            "The group's model text is bounded at 64 000 characters",
            "`output attached as att_<12 hex> (...)`",
            "only for a member whose `on_tool_result` verdict is Pass and whose blob is readable",
        ],
    );
}

#[test]
fn install_and_admin_docs_describe_groups_the_wait_bound_the_give_up_and_the_migration() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "**Task groups (`kubeclaw/join_tasks`).**",
            "migration `0062_task_group.sql`",
            "at most 24 hours",
            "24 hours from the moment the group became ready, or 50 attempts",
            "roll every coordinator before the model is told to call the tool",
            "`kubeclaw/join_tasks` is granted like `kubeclaw/list_tasks`",
        ],
    );
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["`group` (the task group id from `kubeclaw/join_tasks`, or `null`)"],
    );
}

#[test]
fn the_older_specs_point_at_the_join_and_the_state_docs_record_it() {
    for (rel, needles) in [
        (
            "docs/specs/2026-10-06-v2-background-tasks.md",
            &["per task, or per group when the model joined tasks (see `2026-10-30-v2-task-join.md`)", "ungrouped tasks are unchanged"][..],
        ),
        (
            "docs/specs/2026-10-30-v2-task-progress-and-output.md",
            &["a joined group delivers all members' outputs in one follow-up per `2026-10-30-v2-task-join.md` section 4.7"][..],
        ),
        ("docs/scenario-gaps.md", &["the join delivered (cycle 5b, `kubeclaw/join_tasks`); partial-result streaming is not built.", "ungrouped tasks still yield one follow-up each"][..]),
        (
            "docs/PROJECT-STATE.md",
            &[
                "### From task join, `docs/specs/2026-10-30-v2-task-join.md`",
                "A member that outlives `wait_until` delivers alone and the model sees two replies",
                "migration `0062`",
            ][..],
        ),
        ("CHANGELOG.md", &["Task join:", "`kubeclaw/join_tasks`", "migration `0062`", "roll all coordinators before models are told to call it"][..]),
    ] {
        assert_mentions(rel, &read_norm(rel), needles);
    }
}

#[test]
fn the_changelog_entry_is_under_0_1_0_and_the_gate_files_list_the_new_stems() {
    let log = read_norm("CHANGELOG.md");
    let at_entry = log.find("Task join:").expect("entry");
    let at_released = log.find("## [0.1.0]").expect("[0.1.0]");
    let at_unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    assert!(at_unreleased < at_released && at_released < at_entry, "the entry is under [0.1.0], not [Unreleased]");
    let gate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gate");
    let no_cluster = std::fs::read_to_string(gate.join("no-cluster.txt")).unwrap();
    assert!(no_cluster.lines().any(|l| l.trim() == "docs_task_join"));
    let baseline = std::fs::read_to_string(gate.join("baseline-durations.txt")).unwrap();
    for stem in ["docs_task_join", "task_join"] {
        assert!(baseline.lines().any(|l| l.split_whitespace().nth(1) == Some(stem)), "{stem} has a baseline line");
    }
}

#[test]
fn the_start_texts_in_the_guides_carry_the_join_sentence() {
    let sentence = "to receive several tasks' results in one reply, call kubeclaw/join_tasks with their ids";
    for rel in ["docs/capability-author-guide.md", "docs/tool-author-guide.md"] {
        assert!(read_norm(rel).contains(sentence), "{rel}");
    }
}
