//! Docs gate for the runtime-safety remediation R1 (docs/specs/2026-12-02-v2-runtime-safety.md sections 9 and 11): the singleton lock, the
//! queued message on SIGTERM, the drain-window End, loop liveness, the LLM-credential bypass, the blob sweep, risks 441-444 and the
//! narrowed 417. No cluster: string presence in the shipped docs, whitespace-normalised. (The INSTALL loop lists against the code's
//! `LOOP_NAMES` / `CONDITIONAL_LOOP_NAMES` are derived in `crates/coordinator/tests/docs_derived.rs`.)
mod support_docs;
use support_docs::{assert_absent, assert_mentions, read_norm, repo_root};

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
            "`singleton_lock` (the singleton lock's 10 s liveness ping",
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
            "one batch of at most 100",
            "up to 100 per blob upload",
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
    let raw = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md"))
        .expect("PROJECT-STATE.md");
    for (n, title) in [
        (
            441,
            "Broker access to the LLM credential bypasses the ledger and budgets.",
        ),
        (442, "Liveness-driven restarts can crash-loop."),
        (
            443,
            "The singleton lock is released only after the keepalive on node loss",
        ),
        (444, "The drain-window End has residuals."),
    ] {
        assert!(
            raw.lines()
                .any(|l| l.starts_with(&format!("{n}. **{title}"))),
            "docs/PROJECT-STATE.md has no accepted-risk entry {n}: {title}"
        );
    }
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "docs/PROJECT-STATE.md",
        &doc,
        &[
            "Narrowed by the singleton lock (remediation R1)",
            "at most about 15 s",
            "Remediation R1 (the drain-window End)",
            "Note (singleton lock, remediation R1)",
            "highest accepted risk 444 (next is 445)",
            "**Runtime safety (goal-review remediation R1)**",
            "**Built on `fix/runtime-safety` (goal-review R1), not merged to `main`**",
            SPEC,
        ],
    );
}

#[test]
fn changelog_and_scenario_gaps_record_the_remediation() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Runtime safety (remediation R1;",
            "a second coordinator pod now WAITS",
            "exits 70 without draining",
            "`kubeclaw_coordinator_singleton_held`",
            "`503 {\"status\":\"loop_ended\",\"loops\":[...]}`",
            "a graceful SIGTERM leaves the queued message for the successor only when the maximum is above 120 s",
            "risk 441",
        ],
    );
    assert_mentions(
        "docs/scenario-gaps.md",
        &read_norm("docs/scenario-gaps.md"),
        &[
            "enforced by a Postgres singleton lock",
            "risk 441, remediation R1",
            "The unreferenced-blob sweep is batched",
            "`/healthz` fails with a 503 once a registered loop ended unexpectedly",
        ],
    );
}
