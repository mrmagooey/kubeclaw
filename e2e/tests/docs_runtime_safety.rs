//! Docs gate for the runtime-safety remediation R1 (docs/specs/2026-12-02-v2-runtime-safety.md sections 9 and 11): the singleton lock, the
//! queued message on SIGTERM, the drain-window End, loop liveness, the LLM-credential bypass, the blob sweep, risks 441-444 and the
//! narrowed 417. No cluster: string presence in the shipped docs, whitespace-normalised. (The INSTALL loop lists against the code's
//! `LOOP_NAMES` / `CONDITIONAL_LOOP_NAMES` are derived in `crates/coordinator/tests/docs_derived.rs`.)
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_mentions, assert_risk_exists,
    assert_scenario_status, assert_table_row, highest_risk, read_norm, read_raw,
};

const SPEC: &str = "docs/specs/2026-12-02-v2-runtime-safety.md";

#[test]
fn install_documents_the_singleton_lock_and_what_a_second_pod_does() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            // A reader scaling the coordinator must learn what happens: these are safety statements.
            "a Postgres lock now enforces it",
            "`another coordinator holds the singleton lock; waiting`",
            "starts no listener, so it is never Ready",
            "the startupProbe restarts it after about 300 s",
            "A SIGTERM while it waits ends it at once with exit code 0",
            "exits with code 70 at once, without draining",
            "needs a SESSION-mode connection to Postgres",
            "behind a transaction pooler",
            "counts as one more slot against the Postgres `max_connections`",
            "`kubeclaw_coordinator_singleton_held`",
            "kubeclaw_coordinator_singleton_held == 0",
            "about 25 s",
            "within about 8 s of the loss",
            "at most about 8 s",
            "A change between single and active mode is a full stop",
        ],
    );
}

#[test]
fn install_documents_the_queued_message_the_drain_end_and_loop_liveness() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "A queued message survives a crash, and normally a restart.",
            "above 120 s and the message's age is at most that maximum minus 120 s",
            "more than about 120 s after SIGTERM",
            "\"normally survives a rollout\", never \"always\"",
            "**The drain-window End.**",
            "within `KUBECLAW_TURN_RESUME_MAX_AGE_SECS` minus 120 s",
            "`503 {\"status\":\"loop_ended\",\"loops\":[...]}`",
            "the kubelet's liveness probe restarts the pod",
            "The 9003 (gateway) `/healthz` is its own handler and stays a constant `ok`.",
            "`turn_lease` and `turn_recovery` (the durable-turn loops",
            "`singleton_lock` (the singleton lock's 3 s liveness ping",
        ],
    );
    assert_absent(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "a loop that ends is logged as an error and is not restarted automatically",
            "queued ones end `turn_error` (their dedupe key is released",
        ],
    );
}

#[test]
fn install_documents_the_credential_bypass_and_the_batched_blob_sweep() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "of every model call made by the coordinator or through the workload gateway",
            "can call that provider through the broker with the operator's key",
            "credential anthropic is the coordinator's model credential",
            "(risk 441)",
            "an upload never sweeps",
            "(an upload deletes nothing)",
        ],
    );
    assert_mentions(
        "docs/ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`{\"status\":\"loop_ended\",\"loops\":[\"retention\"]}`",
            "stays a constant `200 ok`",
        ],
    );
}

#[test]
fn project_state_records_risks_441_to_444_and_the_narrowed_417() {
    for n in 441..=444 {
        assert_risk_exists(n);
    }
    let raw = read_raw("docs/PROJECT-STATE.md");
    // The highest accepted risk moves with every new risk: risk 614 (an unreadable stored scope withholds every call and result of its guard phase, and an `own_runs` guard sees only its own runs; hook scope own_runs) is the last (docs_governance.rs pins it exactly; this file only requires that 612 is still there).
    assert!(
        highest_risk(&raw) >= 612,
        "no accepted risk is removed: docs_governance.rs pins the exact highest number"
    );
    assert_table_row(
        "docs/PROJECT-STATE.md",
        &raw,
        "| **Runtime safety (goal-review remediation R1)** |",
    );
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            // Risk 417's residual is a safety statement about a frozen owner.
            "Narrowed by the singleton lock (remediation R1)",
            "at most about 8 s",
            "Remediation R1 (the drain-window End)",
            "Note (singleton lock, remediation R1)",
            SPEC,
        ],
    );
}

#[test]
fn changelog_and_scenario_gaps_record_the_remediation() {
    assert_changelog_mentions(&[
        "Runtime safety (remediation R1;",
        "singleton lock",
        "`kubeclaw_coordinator_singleton_held`",
        "loop_ended",
        "risk 441",
    ]);
    // What a second pod and a graceful SIGTERM do: safety statements.
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "a second coordinator pod now WAITS",
            "exits 70 without draining",
            "a graceful SIGTERM leaves the queued message for the successor only when the maximum is above 120 s",
        ],
    );
    assert_mentions(
        "docs/scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &["singleton lock", "risk 441, remediation R1"],
    );
    assert_scenario_status("Long-running autonomy across restarts", "present");
}
