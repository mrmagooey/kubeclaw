//! Docs gate for task progress notes and output spill (docs/specs/2026-10-30-v2-task-progress-and-output.md section 6). No cluster:
//! string presence in the shipped docs, whitespace-normalised.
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
fn the_tool_author_guide_documents_reporting_progress_and_output() {
    let doc = read_norm("docs/tool-author-guide.md");
    assert_mentions(
        "tool-author-guide.md",
        &doc,
        &[
            "### Reporting progress and large output (`background.reporting`)",
            "\"background\": {\"deadline_seconds\": 14400, \"reporting\": true}",
            "`POST $KUBECLAW_GATEWAY_URL/v1/tasks/self/progress`",
            "`POST $KUBECLAW_GATEWAY_URL/v1/tasks/self/output?offset=<n>`",
            "`POST $KUBECLAW_GATEWAY_URL/v1/tasks/self/output/finish`",
            "`x-kubeclaw-delegation: $KUBECLAW_DELEGATION_TOKEN`",
            "at most 4 MiB per chunk",
            "`KUBECLAW_TASK_OUTPUT_MAX_BYTES` (default 32 MiB, at most 64 MiB)",
            "valid UTF-8 as a whole",
            "`409` with `\"code\":\"offset_mismatch\"` carries the `size` already staged: resume by sending the chunk at that offset",
            "`503` with `Retry-After`: sleep that many seconds (5 if the header is absent) and send the same request again, at most 12 attempts",
            "`409 {\"code\":\"already_finished\"}` on a second finish means the first one succeeded",
            "the task COMPLETES with the single text block `the tool's result is in its attached output`",
            "model sees a header and the first 16 000 characters of the output, never the file",
            "user receives the whole file as an attachment named `output.txt`",
            "`output-failed.txt`",
            "`read_attachment` refuses items over 5 MiB",
            "guard that withholds or replaces the Job's result also suppresses the output",
            "`kubeclaw.on_task_complete` sees only the result text",
            "`403 not_declared`",
            "an empty `404` means the task has ended: stop reporting",
            "`reference/tool-slow`",
        ],
    );
    assert!(!doc.contains("Jobs have no reporting channel"), "the old claim is gone");
    // the nmap walkthrough keeps its conditional wording (pinned by docs_egress_profiles.rs) and points at the recipe
    assert_mentions(
        "tool-author-guide.md (section 11)",
        &doc,
        &["declare `background.reporting` (section 2)", "Without it there is no progress channel"],
    );
    // the worked example's list_tasks line and the intro line say when progress is not null
    assert_mentions("tool-author-guide.md (list_tasks)", &doc, &["`progress: null`", "unless the tool declares `background.reporting`"]);
}

#[test]
fn the_capability_adapter_install_and_admin_docs_are_updated() {
    assert_mentions(
        "capability-author-guide.md",
        &read_norm("docs/capability-author-guide.md"),
        &["A tool Job reports through `background.reporting` instead", "tool-author-guide.md#reporting-progress-and-large-output-backgroundreporting"],
    );
    assert!(!read_norm("docs/capability-author-guide.md").contains("There is no progress for tool Jobs"));
    assert_mentions(
        "channel-adapter-guide.md",
        &read_norm("docs/channel-adapter-guide.md"),
        &[
            "A `GET /v1/blobs/:sha` fetch may return `503` and should be retried with backoff",
            "a task output above 5 MiB (`MAX_ATTACHMENT_BYTES`; the check is size strictly greater than 5 MiB) takes a large-download permit",
        ],
    );
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "Four coordinator variables",
            "| `KUBECLAW_TASK_OUTPUT_MAX_BYTES` | 33554432 | 1048576..=67108864 |",
            "32 jobs x 32 MiB = 1 GiB at defaults",
            "two to three times the cap",
            "a reporting Job needs the `kubeclaw-gateway` catalog entry",
            "migration `0061`",
            "`tool_manifest_reporting_needs_background`",
            "up to the gateway body-read timeout (`BODY_READ_TIMEOUT`, 30 seconds)",
        ],
    );
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &["`background.reporting`", "optional boolean, default false"],
    );
}

#[test]
fn the_old_claims_are_gone_from_the_shipped_docs_and_the_specs_point_at_the_new_one() {
    for (rel, needles) in [
        ("docs/specs/2026-10-06-v2-background-tasks.md", &["Job progress notes and final-output spill shipped: `2026-10-30-v2-task-progress-and-output.md`"][..]),
        ("docs/specs/2026-10-07-v2-background-tool-jobs.md", &["superseded for notes and output spill: `2026-10-30-v2-task-progress-and-output.md`"][..]),
        ("docs/specs/2026-10-24-v2-tool-grants-and-task-progress.md", &["superseded for tools declaring `background.reporting`: `2026-10-30-v2-task-progress-and-output.md`"][..]),
        ("docs/specs/2026-10-28-v2-attachment-handles.md", &["a background tool Job can now spill its final output as a blob: see `2026-10-30-v2-task-progress-and-output.md`"][..]),
        ("docs/scenario-gaps.md", &["Progress notes + final-output spill delivered", "delivered: task progress notes and output spill", "partial-result streaming is not built"][..]),
        ("docs/PROJECT-STATE.md", &["### From task progress notes and output spill, `docs/specs/2026-10-30-v2-task-progress-and-output.md`", "can re-run the `on_tool_result` guard under a new turn id and queue a second hook notice", "the model text still describes the dropped block as a user-facing attachment"][..]),
        ("CHANGELOG.md", &["Task progress and output spill:", "migration `0061`", "`background.reporting`"][..]),
    ] {
        assert_mentions(rel, &read_norm(rel), needles);
    }
    assert!(!read_norm("docs/scenario-gaps.md").contains("No Job progress; 8 MiB output ceiling"), "the scenario 8 bullet is updated");
}

#[test]
fn the_changelog_entry_is_under_0_1_0_and_the_gate_files_list_the_new_stems() {
    let log = read_norm("CHANGELOG.md");
    let at_entry = log.find("Task progress and output spill:").expect("entry");
    let at_released = log.find("## [0.1.0]").expect("[0.1.0]");
    let at_unreleased = log.find("## [Unreleased]").expect("[Unreleased]");
    assert!(at_unreleased < at_released && at_released < at_entry, "the entry is under [0.1.0], not [Unreleased]");
    let gate = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gate");
    let no_cluster = std::fs::read_to_string(gate.join("no-cluster.txt")).unwrap();
    assert!(no_cluster.lines().any(|l| l.trim() == "docs_task_progress_output"));
    let baseline = std::fs::read_to_string(gate.join("baseline-durations.txt")).unwrap();
    // Task 9 adds `task_progress_output` to this list together with its baseline line (P12): the stem's file does not exist yet
    for stem in ["docs_task_progress_output"] {
        assert!(baseline.lines().any(|l| l.split_whitespace().nth(1) == Some(stem)), "{stem} has a baseline line");
    }
}
