//! Docs gate for guard coverage of agent engines and the durable cancel notice
//! (docs/specs/2026-12-26-v2-guard-coverage.md GC2 to GC9, GC17 to GC21, GC24 to GC28, sections 8 and 9.4): the author guide section
//! `## Guarding an agent engine` (its place, the coverage matrix with every cell pinned, the known gaps and their levers, the
//! recipes, the progress and activity paragraph), the corrected "Cancellation and timeouts" text and "Scope today" sentence, the
//! INSTALL text (keyring, levers, window, metric row, the upgrade note), PROJECT-STATE (status row, "Current numbers", risks 582 to
//! 586), the changelog, the doc test list, the words the public docs avoid, and the two vocabularies compared with the source. No
//! cluster: string presence in the shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-26-v2-guard-coverage.md";
const HEADING: &str = "## Guarding an agent engine";

/// The words are built from parts so that this file does not hold them as one literal.
fn joined(parts: &[&str]) -> String {
    parts.concat()
}

fn section_of(doc: &str, heading: &str) -> String {
    let marker = format!("\n{heading}\n");
    let from = doc.find(&marker).unwrap_or_else(|| panic!("no {heading}"));
    let rest = &doc[from + marker.len()..];
    let end = rest.find("\n## ").unwrap_or(rest.len());
    rest[..end].to_string()
}

fn guide_section() -> String {
    section_of(&read_raw(GUIDE), HEADING)
}

/// The text between `start` and the next line that begins with `end_prefix` (or the end of the section).
fn between<'a>(doc: &'a str, start: &str, end_prefix: &str) -> &'a str {
    let from = doc.find(start).unwrap_or_else(|| panic!("no {start:?}"));
    let rest = &doc[from + start.len()..];
    let end = rest.find(end_prefix).unwrap_or(rest.len());
    &rest[..end]
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

const COLUMNS: [&str; 5] = [
    "`on_tool_call` guard",
    "`on_tool_result` guard",
    "Output rules",
    "Approvals",
    "Target scope",
];

/// Every row of the matrix with its five cells, in the order of COLUMNS. A cell is `yes`, `no`, `lever` or `n/a`.
const MATRIX: [(&str, [&str; 5]); 13] = [
    (
        "A model turn call (built-in, registry, capability, sandbox, agent outer call)",
        ["yes", "yes", "yes", "yes", "n/a"],
    ),
    (
        "Calls in a parallel segment",
        ["yes", "yes", "yes", "yes", "n/a"],
    ),
    (
        "Inner calls of a model-started foreground run",
        ["yes", "yes", "yes", "yes", "n/a"],
    ),
    (
        "Inner calls of a model-started background run",
        ["yes", "yes", "yes", "yes", "n/a"],
    ),
    (
        "Inner calls of a capability-started background run",
        ["yes", "yes", "yes", "lever", "yes"],
    ),
    (
        "An in-line background tool inside a run",
        ["yes", "yes", "yes", "lever", "yes"],
    ),
    (
        "Sandbox exec (`kubeclaw/sandbox_exec`)",
        ["yes", "yes", "yes", "lever", "yes"],
    ),
    (
        "`POST /v1/tool-calls`",
        ["yes", "yes", "yes", "lever", "lever"],
    ),
    (
        "A nested `/mcp` call, user mode",
        ["yes", "yes", "lever", "yes", "n/a"],
    ),
    (
        "A nested `/mcp` call, task mode",
        ["yes", "yes", "lever", "no", "n/a"],
    ),
    (
        "A nested `/mcp` call, service mode",
        ["yes", "yes", "lever", "no", "n/a"],
    ),
    (
        "A task result delivered in a follow-up turn",
        ["n/a", "yes", "yes", "n/a", "no"],
    ),
    (
        "The capability pod's own traffic (its own model turn, egress, `/v1/messages`)",
        ["no", "no", "no", "no", "no"],
    ),
];

/// The cells of one table row, trimmed, without the outer bars.
fn cells(line: &str) -> Vec<String> {
    line.trim()
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn matrix_rows(section: &str) -> Vec<Vec<String>> {
    let table = between(section, "### Hook coverage matrix", "\n### Known gaps");
    table
        .lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| ---") && !l.starts_with("|---"))
        .map(cells)
        .collect()
}

#[test]
fn the_guide_has_the_new_section_in_place() {
    let raw = read_raw(GUIDE);
    assert_heading(GUIDE, &raw, HEADING);
    let recipes = raw
        .find("\n## Orchestration recipes\n")
        .expect("## Orchestration recipes");
    let here = raw.find(&format!("\n{HEADING}\n")).expect(HEADING);
    let porting = raw
        .find("\n## Porting an agent framework\n")
        .expect("## Porting an agent framework");
    assert!(
        recipes < here && here < porting,
        "the section sits after the orchestration recipes and before the porting section"
    );
    for h in [
        "### What an engine gets and what it does not",
        "### Hook coverage matrix",
        "### Known gaps and their levers",
        "### Recipes",
        "### Progress and activity today",
    ] {
        assert_heading(GUIDE, &raw, h);
    }
    // The recipes section pins its own forbidden mechanisms, and this section sits inside its range: keep it clear of them.
    let lower = guide_section().to_lowercase();
    for forbidden in [
        "originate",
        "the platform retries",
        "retried by the platform",
        "retries the run",
        "automatic retry",
        "automatically retried",
        "nested run",
        "shared store of the platform",
    ] {
        assert!(
            !lower.contains(forbidden),
            "the new section must not mention {forbidden:?} (docs_task_budgets.rs reads the range it sits in)"
        );
    }
    let norm = support_docs::normalise(&guide_section());
    assert_mentions(
        "guide section",
        &norm,
        &[
            "every inner call of a native run goes through one admission step and one result step",
            "its result is shown to the `on_tool_result` guards before it comes back to you",
            "An output rule reaches the result only when the rule sets `apply_to_nested`",
            "A guard's notice on a nested result is dropped",
            "so do not describe all of its calls as covered the same way",
        ],
    );
}

#[test]
fn the_matrix_has_its_rows_columns_and_pinned_cells() {
    let section = guide_section();
    let table = between(&section, "### Hook coverage matrix", "\n### Known gaps");
    let header = table
        .lines()
        .find(|l| l.starts_with("| Call path"))
        .expect("the matrix header");
    let head = cells(header);
    assert_eq!(head.len(), 6, "{head:?}");
    assert_eq!(head[0], "Call path");
    for (i, col) in COLUMNS.iter().enumerate() {
        assert_eq!(&head[i + 1], col, "column {i}");
    }
    let rows = matrix_rows(&section);
    // The header row is among them: skip it.
    let body: Vec<&Vec<String>> = rows.iter().filter(|r| r[0] != "Call path").collect();
    assert_eq!(body.len(), MATRIX.len(), "{body:?}");
    for (row, (label, want)) in body.iter().zip(MATRIX.iter()) {
        assert_eq!(&row[0], label, "row label");
        assert_eq!(row.len(), 6, "{row:?}");
        for (i, cell) in want.iter().enumerate() {
            assert_eq!(&row[i + 1], cell, "{label}: {} must be {cell}", COLUMNS[i]);
            assert!(
                ["yes", "no", "lever", "n/a"].contains(&row[i + 1].as_str()),
                "{label}: a cell is yes, no, lever or n/a"
            );
        }
    }
    // The nested rows: `on_tool_result` is `yes` and the output rules are a lever that names its setting.
    for label in [
        "A nested `/mcp` call, user mode",
        "A nested `/mcp` call, task mode",
        "A nested `/mcp` call, service mode",
    ] {
        let row = body.iter().find(|r| r[0] == label).expect(label);
        assert_eq!(
            (row[2].as_str(), row[3].as_str()),
            ("yes", "lever"),
            "{label}"
        );
    }
    let norm = support_docs::normalise(&section);
    assert_mentions(
        "matrix text",
        &norm,
        &[
            "In the approvals column `no` means nobody can be asked",
            "`lever`: it runs only when the named setting is also made",
            "`apply_to_nested`",
            "kubeclaw-admin tool-output-rule put --apply-to-nested",
            "Every `on_tool_result` guard in scope judges the result of a nested `/mcp` call",
            "A coordinator built without a keyring runs no guard hook",
            "the shipped coordinator refuses to start without `KUBECLAW_KEYRING_PATH`",
            "`KUBECLAW_GATEWAY_SERVICE_GUARDS=off`",
            "A capability's own guard never judges its own calls",
            "(risk 498; recipe 6)",
            "a model turn on your capability's task",
        ],
    );
}

#[test]
fn the_nested_rows_rest_on_tests_that_exist() {
    // The cells of the nested rows are checked against these tests; a deleted or renamed one breaks the page until it is re-checked.
    let evidence: [(&str, &[&str]); 6] = [
        (
            "crates/coordinator/tests/mcp_tool_call_guard.rs",
            &[
                "an_mcp_call_under_a_turn_delegation_is_denied_by_an_on_tool_call_guard",
                "an_mcp_call_under_a_task_delegation_is_guarded_and_audited_with_the_task_id",
                "a_service_mode_mcp_call_is_guarded_by_an_all_guard",
                "service_guards_off_restores_the_skip",
                "an_mcp_guard_sees_the_scope_of_a_scoped_delegation_and_not_otherwise",
                "a_service_mode_ask_is_refused_and_audited_as_service",
                "an_mcp_ask_under_a_task_delegation_is_refused_and_audited_with_the_task_id",
                "an_mcp_gated_tool_under_a_task_delegation_is_audited_with_the_task_id",
                "activity_filtered_reflects_the_nested_pass",
            ],
        ),
        (
            "crates/coordinator/tests/nested_approvals.rs",
            &[
                "nested_gated_call_in_a_live_inbound_turn_prompts_and_proceeds_on_approve",
                "nested_guard_ask_prompts_the_user",
                "non_inbound_turn_is_still_refused_without_prompt",
                "agent_run_nested_call_is_still_refused",
                "task_and_service_mode_still_refused",
            ],
        ),
        (
            "crates/coordinator/tests/gateway_pipeline.rs",
            &[
                "nested_redaction_applies_to_content_and_structured_leaves",
                "rule_without_the_flag_leaves_nested_results_untouched",
                "service_mode_nested_results_are_filtered_too",
                "the_gateway_refuses_to_start_without_a_keyring_or_a_broker_url",
            ],
        ),
        (
            "crates/coordinator/src/gateway/mcp.rs",
            &["mint_child_inherits_the_parents_scope"],
        ),
        (
            "crates/coordinator/tests/mcp_tool_result_guard.rs",
            &[
                "a_replace_returns_the_replacement_and_drops_structured_content_and_non_text_blocks",
                "a_denied_or_failed_result_never_reaches_the_caller_on_any_path",
                "result_and_call_phases_select_the_same_guards",
                "the_callers_own_guard_never_sees_its_own_result_and_a_callee_that_is_a_guard_is_judged",
                "a_nested_result_notice_is_dropped_and_counted_in_every_mode",
                "structured_content_reaches_an_opted_in_guard_and_is_never_forwarded_after_a_replace",
                "a_callee_answer_at_the_deadline_still_gets_its_guard_time",
                "result_only_guards_calling_mcp_with_their_own_tokens_are_refused_guard_hops_required",
            ],
        ),
        (
            "crates/coordinator/tests/hook_extensions_turn.rs",
            &["no_declaring_capability_or_no_keyring_means_no_plan"],
        ),
    ];
    for (file, names) in evidence {
        let src = read_raw(file);
        for name in names {
            assert!(
                src.contains(&format!("fn {name}(")),
                "{file} lost the test {name} that the coverage matrix rests on"
            );
        }
    }
    // `on_tool_result` has one dispatch for model calls and one for delivered task results; the gateway has its own entry, which
    // it calls and the turn path's function it does not.
    let gateway = read_raw("crates/coordinator/src/gateway/mcp.rs");
    assert!(
        gateway.contains("run_gateway_tool_result_hooks"),
        "the gateway runs the result guards through its own entry: the nested rows of the matrix rest on it"
    );
    assert!(
        !gateway.contains("run_tool_result_hooks"),
        "the gateway never calls the turn path's result dispatch"
    );
    let nested = read_raw("crates/coordinator/src/gateway/nested_rules.rs");
    assert!(
        nested.contains("Scope::Nested"),
        "nested output rules are scoped by `apply_to_nested`"
    );
}

#[test]
fn the_known_gaps_each_name_their_lever() {
    let section = guide_section();
    let table = between(&section, "### Known gaps and their levers", "\n### Recipes");
    let rows: Vec<Vec<String>> = table
        .lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| ---") && !l.starts_with("|---"))
        .map(cells)
        .filter(|r| r[0] != "Gap")
        .collect();
    assert_eq!(
        rows.len(),
        11,
        "eleven gaps (nine, and the two guard rewrite rows): {rows:?}"
    );
    let want: [(&str, &[&str]); 11] = [
        (
            "A nested `/mcp` result is guarded with limits: your own guard never judges it, `KUBECLAW_GATEWAY_SERVICE_GUARDS=off` leaves service-mode results unguarded, a guard's notice on it is dropped, and a closed guard that is down withholds it",
            &["separate guard capability", "kubeclaw_gateway_nested_result_notices_dropped_total", "risk 586"],
        ),
        (
            "No keyring: hooks and cancel notices are skipped silently",
            &["`KUBECLAW_KEYRING_PATH`", "risk 584"],
        ),
        (
            "A `granted` guard misses runs on channels whose ceiling lacks the grant",
            &["`scope: \"all\"`", "`admin:roles`", "risk 585"],
        ),
        (
            "A capability's own guard never judges its own `/mcp` calls",
            &["separate guard capability", "risk 499"],
        ),
        (
            "`KUBECLAW_GATEWAY_SERVICE_GUARDS=off` reopens service-mode calls",
            &["Leave it unset", "risk 499"],
        ),
        (
            "`on_error: open` on an asking guard drops its `ask` when it crashes",
            &["`on_error: closed`"],
        ),
        (
            "A background task's output file preview reaches the model without an `on_tool_result` guard",
            &["Output rules filter the preview"],
        ),
        (
            "The capability pod's own traffic is not scoped or guarded",
            &[
                "egress catalog",
                "NetworkPolicy",
                "cluster test has run and passed on Cilium",
            ],
        ),
        (
            "A guard cannot tell whether its `ask` is answerable",
            &["`approvals: true`"],
        ),
        (
            "A guard's own rewrite is not shown to that guard",
            &["must validate its own output", "risk 598"],
        ),
        (
            "The rewritten arguments are judged once, by the peers that ran on the first pass",
            &["not authorized, out of scope", "`scope: \"all\"`"],
        ),
    ];
    for (gap, levers) in want {
        let row = rows
            .iter()
            .find(|r| r[0] == gap)
            .unwrap_or_else(|| panic!("no gap row {gap:?}: {rows:?}"));
        assert_eq!(row.len(), 2, "{gap}: a gap and its lever");
        for lever in levers {
            assert!(
                row[1].contains(lever),
                "{gap}: the lever names {lever:?}: {}",
                row[1]
            );
        }
    }
    // The per-task NetworkPolicy cluster test has run: the lever text no longer says it has not.
    let pod_row = rows
        .iter()
        .find(|r| r[0] == "The capability pod's own traffic is not scoped or guarded")
        .expect("the pod traffic gap row");
    for stale in ["has not been run", "never run", "not yet been run"] {
        assert!(
            !pod_row[1].contains(stale),
            "the pod traffic lever still says {stale:?}: {}",
            pod_row[1]
        );
    }
}

#[test]
fn the_recipes_are_present() {
    let section = guide_section();
    let norm = support_docs::normalise(&section);
    for h in [
        "#### 1. A guard for deny, rewrite and ask",
        "#### 2. Redacting a result",
        "#### 3. Scoping a task",
        "#### 4. Approval before an engine persists something",
        "#### 5. Cancellation signals",
        "#### 6. A gated call under a task: the parked agent-run route",
        "#### 7. A task handle that was dropped",
        "#### 8. A guard for nested results",
        "#### 9. Verify the evidence of your own runs",
    ] {
        assert!(
            section.contains(&format!("\n{h}\n")),
            "no recipe heading {h:?}"
        );
    }
    // Each recipe cites the section that defines its primitive.
    assert_mentions(
        "recipes",
        &norm,
        &[
            "[5n-3](#5n-3-argument-guard-kubeclawon_tool_call)",
            "[5n-4](#5n-4-mandatory-scope-hook_configscope)",
            "[5n-1](#5n-1-guard-hooks-vetoing-a-message-and-filtering-tool-results)",
            "[5e-1](#5e-1-output-rules-your-result-may-be-filtered)",
            "[5f-1](#5f-1-approval-for-sensitive-tools-approval_tools)",
            "[5q, \"The target scope\"](#5q-starting-subagent-runs-post-v1agent-runs)",
            "[5q, \"Approvals inside background runs\"](#approvals-inside-background-runs)",
            "[5g, \"Cancellation and timeouts\"](#cancellation-and-timeouts)",
            "`kubeclaw/agent_run_id`",
            "`agent_started_via`",
            "`task_id`",
            "`target_scope`",
            "`rich: \"drop\"`",
            "Rules run first",
            "`scoped: true`",
            "`approval_tools`",
            "reads no approval decision from `annotations`",
        ],
    );
    // Recipe 6: the supported route for a gated call under a task.
    assert_mentions(
        "recipe 6",
        &norm,
        &[
            "A gated `/mcp` call under a task delegation is refused (accepted risk 498)",
            "`uses.agents` entry has `approvals: true`",
            "the run parks and the user decides",
            "`status` `waiting`",
        ],
    );
    // Recipe 7: the dropped handle and the empty 404.
    assert_mentions(
        "recipe 7",
        &norm,
        &[
            "A `kubeclaw/task` handle returned from a call made inside a subagent run, or from a nested `/mcp` call, is dropped",
            "one warning is logged on the server",
            "an empty `404`",
            "do not retry it for more than 30 seconds",
        ],
    );
}

#[test]
fn scope_today_points_at_the_target_scope() {
    let raw = read_raw(GUIDE);
    let norm = read_norm(GUIDE);
    assert_absent(
        GUIDE,
        &norm,
        &["there is no per-run policy object", "no per-run policy"],
    );
    assert_mentions(
        GUIDE,
        &norm,
        &[
            "**Scope today.** A scope is part of the task",
            "send `target_scope` on your first background start",
            "[5q, \"The target scope\"](#5q-starting-subagent-runs-post-v1agent-runs)",
            "INSTALL \"Task target scopes\"",
            "[Guarding an agent engine](#guarding-an-agent-engine)",
        ],
    );
    // The existing statement of what a scope does not cover stays next to it.
    assert!(
        raw.contains("**A target scope does not cover** your capability's own pod"),
        "the limits sentence is kept"
    );
}

#[test]
fn the_cancellation_text_states_the_new_contract() {
    let raw = read_raw(GUIDE);
    let section = between(&raw, "### Cancellation and timeouts\n", "\n### Limits").to_string();
    let norm = support_docs::normalise(&section);
    assert_mentions(
        "cancellation",
        &norm,
        &[
            "You are told with one JSON-RPC notification; if your endpoint does not accept it, KubeClaw retries with growing pauses (5 seconds, doubling, at most 10 minutes) for 24 hours from the end of the task, then gives up. Delivery is at least once: dedupe on `external_id` and `status`.",
            "\"external_id\":\"<your id>\",\"status\":\"cancelled\",\"end_reason\":\"cancelled\",\"actor\":\"user\"",
            "`status` is `cancelled` or `timed_out`, and `params.reason` is `task cancelled` or `task timed_out`",
            "`params.reason` and the other members keep their text",
            "`end_reason` is one of",
            "`actor` is one of",
            "Treat both members as optional and any value you do not know as `other` and `system`",
            "A notice about a user whose data was erased is not sent",
            "a user who is only disabled is still told",
            "not sent at all when the coordinator has no keyring",
            "a late completion is the reliable signal (409)",
            "Removing `uses.tasks` from your manifest cancels your running tasks too (you are told the same way)",
            "the task passed its deadline",
            "`capability_removed`",
            "`tasks_undeclared`",
            "`conversation_deleted`",
            "`refused`",
            "`capability` the capability itself, when it cancelled its own task",
        ],
    );
    for value in [
        "deadline",
        "cancelled",
        "capability_removed",
        "tasks_undeclared",
        "conversation_deleted",
        "refused",
        "other",
        "user",
        "operator",
        "capability",
        "system",
    ] {
        assert!(
            section.contains(&format!("`{value}`")),
            "the cancellation text names `{value}`"
        );
    }
    assert_absent(
        GUIDE,
        &read_norm(GUIDE),
        &["at most three attempts", "best-effort, at most three"],
    );
    assert!(
        section.contains("24 hours") && section.contains("at least once"),
        "the window and the delivery guarantee"
    );
    assert!(
        !section.contains("exactly once"),
        "no text promises exactly once delivery to the capability"
    );
}

#[test]
fn install_states_the_keyring_levers_window_metric_and_upgrade() {
    let raw = read_raw(INSTALL);
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "**Guard coverage without a keyring.**",
            "Without a keyring no guard hook runs and no cancel notice is sent",
            "the sweep still expires old rows and counts them",
            "`scope: \"all\"`",
            "`apply_to_nested`",
            "The shipped coordinator cannot start without `KUBECLAW_KEYRING_PATH`",
            "A startup refusal for a coordinator embedded without one is not built",
            "the capability is notified, retried for 24 hours",
        ],
    );
    assert!(
        !install.contains("notified best-effort, three attempts"),
        "the old cancel text is gone"
    );
    assert_table_row(
        INSTALL,
        &raw,
        "| `kubeclaw_capability_cancel_notices_total{outcome}` |",
    );
    let row = raw
        .lines()
        .find(|l| l.starts_with("| `kubeclaw_capability_cancel_notices_total{outcome}` |"))
        .expect("the metric row");
    for outcome in ["`delivered`", "`retried`", "`expired`", "`skipped`"] {
        assert!(
            row.contains(outcome),
            "the metric row names {outcome}: {row}"
        );
    }
    let note = between(
        &install,
        "### Upgrading to durable cancel notices (migration 0129)",
        "### Upgrading to ",
    );
    assert_mentions(
        "INSTALL upgrade",
        note,
        &[
            "`0129_cap_notify_next_at.sql`",
            "one nullable column",
            "replaces one partial index",
            "no row is rewritten",
            "Rolling upgrade is safe apart from that pause",
            "scans the whole `task` table once to build the index",
            "blocks every read and write of `task` from the other replicas until the migration commits",
            "a notice can be sent twice",
            "An older leader keeps three attempts and never writes `cap_notify_next_at`",
            "A row it left at three attempts that ended within the last 24 hours is retried once more",
            "the first sweeps after the upgrade close every older undelivered row at once as `expired`, in batches of 500",
            "at least once",
            "5 seconds, doubling to a cap of 10 minutes",
            "24 hours",
            "kubeclaw_capability_cancel_notices_total{outcome}",
            "is not counted while it waits and is counted once, `expired`, at the 24 hour window",
            "`skipped` counts only rows closed without a call",
            "Erased principals are never notified",
            "disabled principals still are",
            "only when this replica changed the row",
        ],
    );
}

#[test]
fn project_state_has_the_row_numbers_and_risks_582_to_586() {
    let raw = read_raw(STATE);
    for n in 582..=586 {
        assert_risk_exists(n);
    }
    let want: [(u32, &[&str]); 5] = [
        (
            582,
            &[
                "A cancel notice is delivered at least once, is retried for 24 hours and is then given up",
                "no notice id",
                "`external_id` and `status`",
                "more than 24 hours",
                "`409`",
                "`expired`",
                "up to about 150 times",
                "10 per sweep tick",
            ],
        ),
        (
            583,
            &[
                "A disabled user's task is still notified",
                "claim-free and audience-bound",
                "an erased user's rows are skipped",
            ],
        ),
        (
            584,
            &[
                "Without a keyring no guard hook runs and no cancel notice is sent, silently",
                "`KUBECLAW_KEYRING_PATH`",
                "no startup refusal",
            ],
        ),
        (
            585,
            &[
                "A `granted` guard does not judge runs on channels whose ceiling lacks its grant",
                "API channel",
                "`scope: \"all\"`",
                "`admin:roles`",
            ],
        ),
        (
            586,
            &[
                "Nested `/mcp` results are guarded with limits in user, task and service mode",
                "`apply_to_nested: true`",
                "default false",
                "risk 499",
                "risk 613",
                "native loop",
            ],
        ),
    ];
    for (n, needles) in want {
        let line = risk_line(&raw, n);
        assert!(
            line.contains("(guard coverage)"),
            "risk {n} names the feature: {line}"
        );
        for needle in needles {
            assert!(line.contains(needle), "risk {n} lacks {needle:?}: {line}");
        }
    }
    assert!(
        highest_risk(&raw) >= 586,
        "the highest accepted risk is at least 586"
    );
    assert_table_row(
        STATE,
        &raw,
        "| **Guard coverage for agent engines and durable cancel notices (guard coverage)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            SPEC,
            "highest migration `0129`",
            "no new environment variable",
            "one new metric family (`kubeclaw_capability_cancel_notices_total{outcome}`)",
            "highest accepted risk 586 (next is 587",
            "`## Guarding an agent engine`",
        ],
    );
}

#[test]
fn the_changelog_and_doc_tests_list_the_work() {
    assert_changelog_mentions(&[
        "end_reason",
        "actor",
        "kubeclaw_capability_cancel_notices_total",
        "Guarding an agent engine",
        "dispatch_source_scan",
        "0129",
        "24 hours",
        "at least once",
        "expired",
        "KUBECLAW_KEYRING_PATH",
    ]);
    let doc_tests = read_norm("docs/DOC-TESTS.md");
    assert_mentions(
        "docs/DOC-TESTS.md",
        &doc_tests,
        &[
            "`docs_guard_coverage.rs`",
            "risks 582-586",
            "the coverage matrix",
        ],
    );
    let gate = read_raw("e2e/gate/no-cluster.txt");
    assert!(
        gate.lines().any(|l| l.trim() == "docs_guard_coverage"),
        "docs_guard_coverage is a no-cluster file"
    );
}

#[test]
fn the_new_section_avoids_the_words_public_docs_avoid() {
    let section = guide_section();
    let lower = section.to_lowercase().replace('-', " ");
    for word in [joined(&["por", "ter"]), joined(&["third", " ", "party"])] {
        assert!(
            !lower.contains(&word),
            "the new section must not contain {word:?}"
        );
    }
    // Whole words only: "background" and "lifecycle" are different words.
    let banned_words = [
        joined(&["pro", "gramme"]),
        joined(&["cy", "cle"]),
        joined(&["cy", "cles"]),
        joined(&["ro", "und"]),
        joined(&["ro", "unds"]),
    ];
    let tokens: Vec<&str> = section
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|t| !t.is_empty())
        .collect();
    for token in &tokens {
        let t = token.to_lowercase();
        assert!(
            !banned_words.contains(&t),
            "the new section must not contain the word {t:?}"
        );
        // A letter-digit identifier of a review or finding (a capital F, H or M and one digit).
        let b: Vec<char> = token.chars().collect();
        assert!(
            !(b.len() == 2 && matches!(b[0], 'F' | 'H' | 'M') && b[1].is_ascii_digit()),
            "the new section must not contain the identifier {token:?}"
        );
    }
    for needle in [
        joined(&["/ho", "me/"]),
        joined(&[".super", "powers"]),
        joined(&["/t", "mp/"]),
    ] {
        assert!(
            !section.contains(needle.as_str()),
            "the new section must not contain a local path: {needle:?}"
        );
    }
    // The whole new text of this change (the section, and the changelog and risk lines) says "at least once", never an exact-once promise.
    assert!(
        !section.to_lowercase().contains("exactly once"),
        "no promise of exactly once delivery"
    );
}

#[test]
fn the_section_names_the_progress_and_activity_deferral() {
    let section = guide_section();
    let part = between(&section, "### Progress and activity today", "\n### ");
    let norm = support_docs::normalise(part);
    assert_mentions(
        "progress and activity",
        &norm,
        &[
            "The progress note is shown to operators",
            "`GET /admin/tasks/<id>/tree`",
            "Activity is kept in memory per coordinator process",
            "activity that survives a restart is separate work and is not built",
            "`end_reason` and `actor` are a different surface from `cancelled_by` and `cancel_reason`",
            "No capability sees `cancelled_by` or `cancel_reason`",
        ],
    );
}

#[test]
fn the_notice_members_match_the_source() {
    let src = read_raw("crates/coordinator/src/task/cap_notice.rs");
    let from = src.find("impl EndReason").expect("impl EndReason");
    let to = src.find("fn prefix(").expect("fn prefix");
    let values: Vec<&str> = src[from..to]
        .lines()
        .filter(|l| l.contains("=> \""))
        .filter_map(|l| l.split("=> \"").nth(1))
        .filter_map(|r| r.split('"').next())
        .collect();
    assert_eq!(
        values.len(),
        11,
        "seven end reasons and four actors: {values:?}"
    );
    let guide = read_raw(GUIDE);
    let cancellation = between(&guide, "### Cancellation and timeouts\n", "\n### Limits");
    for v in &values {
        assert!(
            cancellation.contains(&format!("`{v}`")),
            "the guide's cancellation text lacks `{v}`, which the coordinator can send"
        );
    }
    // The texts the docs state, against the source.
    let mcp = read_raw("crates/coordinator/src/capability/mcp.rs");
    for needle in [
        "end_reason",
        "actor",
        "notifications/cancelled",
        "kubeclaw/task",
    ] {
        assert!(mcp.contains(needle), "capability/mcp.rs lost {needle:?}");
    }
    let metric = src.contains("kubeclaw_capability_cancel_notices_total");
    assert!(metric, "the metric family name");
    let store = read_raw("crates/store/src/task.rs");
    assert!(
        store.contains("pub const CAP_NOTIFY_WINDOW_HOURS: i64 = 24;"),
        "the window the docs state is 24 hours"
    );
    assert!(
        store.contains("pub const CAP_NOTIFY_MAX_DELAY_SECS: i64 = 600;")
            && store.contains("(5i64 << attempts_before.clamp(0, 30))"),
        "the first pause is 5 seconds, doubling, capped at 10 minutes"
    );
    let sweep = read_raw("crates/coordinator/src/task/sweep.rs");
    assert!(
        sweep.contains("EXPIRE_BATCH: i64 = 500"),
        "the expiry batch the docs state is 500"
    );
}
