//! Docs gate for the governance, docs and tests remediation R2 (docs/specs/2026-12-02-v2-governance-docs-tests.md sections 7 and 13):
//! risks 445-448, the R2 status row, the scenario statuses and a CHANGELOG keyword are pinned structurally; four statements an
//! operator could be harmed by if they went missing keep an exact pin. No cluster: string presence in the shipped docs.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_risk_exists, assert_scenario_status,
    assert_table_row, highest_risk, read_norm, read_raw,
};

#[test]
fn project_state_has_risks_445_to_448_and_the_r2_status_row() {
    for n in 445..=448 {
        assert_risk_exists(n);
    }
    // 481-512: the RBAC review and the API open items (scopes, conditional writes, transcript, CLI verbs, discovery gaps) the foreground Job cleanup risk, the run-scope risk, the gateway permit pools risk, the structured results risk, the nested approvals risk the service-mode guards risk, the open gateway review findings risk, the egress events risk the flow reader risk the coordinator HA residual risks (503 to 512) the capability background run risks (513 to 519) and the capability run approval risks (520 to 530); 550 to 562 are the task target scope risks and 563 to 569 the security fix risks (docs_security_fixes.rs); 570 to 575 are the token binding risks (docs_token_binding.rs); 576 to 581 are the task budget risks (docs_task_budgets.rs); 582 to 586 are the guard coverage risks (docs_guard_coverage.rs); 587 to 591 are the task state and visibility risks (docs_task_state_visibility.rs). 592 is the secret channel gate risk (docs_secret_channel_gate.rs); 593 is the speaker labels and summaries risk (docs_speaker_labels_summaries.rs); 594 to 597 are the broker resilience risks (docs_broker_resilience.rs); 598 is the guard rewrites risk (docs_guard_rewrite_rejudge.rs); 599 is the scoped egress bound risk (docs_scoped_egress_bound.rs); 600 to 602 are the schedule controls risks (docs_schedule_controls.rs); 603 and 604 are the task listing risks (docs_task_listing.rs); 605 to 608 are the capability notices risks (docs_capability_notices.rs); 609 and 610 are the capability self-cancel risks (docs_self_cancel.rs); 611 and 612 are the task cancel events risks (docs_cancel_events.rs); 613 is the nested result guards risk (docs_nested_result_guards.rs); 614 is the hook scope own_runs risk (docs_hook_scope_own_runs.rs); 615 and 616 are the tool result ids and round-trip limit risks (docs_tool_result_ids_round_trip.rs); 617 is the tool result filtered flag risk (docs_tool_result_filtered_flag.rs); 618 to 628 are the run file export risks (docs_run_file_export.rs); 629 to 631 are the egress profile reload risks (docs_egress_profiles.rs); 632 is the service-token escalation guard risk (risk_632_and_the_bind_before_mint_rule_are_documented below); 633 to 637 are the task-bound direct tool call risks (docs_task_bound_tool_calls.rs).
    for n in 481..=637 {
        assert_risk_exists(n);
    }
    let raw = read_raw("docs/PROJECT-STATE.md");
    assert_eq!(
        highest_risk(&raw),
        637,
        "a new accepted risk changes the highest number: update this pin and docs_runtime_safety.rs"
    );
    assert_table_row(
        "docs/PROJECT-STATE.md",
        &raw,
        "| **Governance, docs and tests (goal-review remediation R2)** |",
    );
}

#[test]
fn scenario_statuses_and_the_changelog_record_r2() {
    assert_scenario_status("Data governance", "present");
    assert_scenario_status("External run-agent API", "present");
    assert_changelog_mentions(&[
        "Governance, docs and tests (remediation R2",
        "rationale_scrubbed",
        "KUBECLAW_RETENTION_TICK_SECS",
        "`packaging`",
        "from_lookup",
    ]);
}

// Exact trust pins, one each (docs/DOC-TESTS.md: only safety and trust statements keep an exact pin).
#[test]
fn the_trust_statements_of_r2_stay_worded_as_they_are() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            // Exposing the admin listener wholesale would expose `/v1/session` (login) and `/admin/*` to the network.
            "Never expose 9002 wholesale: it also serves `/v1/session` (login) and `/admin/*`.",
            // An operator with the rationale on needs to know the only bound for the rows no erase reaches.
            "set `KUBECLAW_RETENTION_AUDIT_DAYS` (`7..=3650`) to bound how long a rationale that no erase reached is kept",
            // The `/forget-me` prompt: the text the user is shown (also pinned against the code constant by the coordinator test).
            "This keeps: messages you sent in group or shared conversations, audit records, the link between your channel identity and the disabled account, and your username as a disabled account.",
        ],
    );
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            // The limit of the rationale scrub (risk 445).
            "Ordinary chat-turn policy audit rows carry neither a run id nor a turn id and keep their rationale until a principal erase or `KUBECLAW_RETENTION_AUDIT_DAYS`",
        ],
    );
}

#[test]
fn project_state_records_risk_449_and_the_r3a_status_row_and_the_changelog_entry() {
    // The R3a (structure) risk: the EXEMPT ceiling of the function-length ratchet. The highest-risk pin above moved to 449 with it.
    assert_risk_exists(449);
    let raw = read_raw("docs/PROJECT-STATE.md");
    assert_table_row(
        "docs/PROJECT-STATE.md",
        &raw,
        "| **Structure (goal-review remediation R3a)** |",
    );
    assert_table_row("docs/PROJECT-STATE.md", &raw, "| **God-module split** |");
    assert_changelog_mentions(&[
        "Structure (remediation R3a",
        "PutInstanceConflict",
        "ratchet",
    ]);
}

#[test]
fn the_task_scoped_workspace_risks_531_and_542_name_the_feature() {
    let raw = read_raw("docs/PROJECT-STATE.md");
    for n in [531u32, 542] {
        let line = raw
            .lines()
            .find(|l| l.starts_with(&format!("{n}. **")))
            .unwrap_or_else(|| panic!("docs/PROJECT-STATE.md has no risk {n}"));
        assert!(
            line.contains("task-scoped workspaces"),
            "risk {n} must name the task-scoped workspaces feature: {line}"
        );
    }
}

#[test]
fn risk_632_and_the_bind_before_mint_rule_are_documented() {
    let state = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &state,
        &["632. **Grants bound to a service principal after a token exists reach that token (service-token escalation guard).**"],
    );
    let install = read_norm("docs/INSTALL.md");
    assert_mentions(
        "docs/INSTALL.md",
        &install,
        &["Bind the capability's grants before minting its token; after widening its grants, rotate the token as an operator who holds them."],
    );
    assert_changelog_mentions(&["PROJECT-STATE risk 632"]);
}
