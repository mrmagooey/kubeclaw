//! Docs gate for the v2 test-speed cycle (docs/specs/2026-10-27-v2-test-speed.md section 10). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
use std::path::PathBuf;

fn read_norm(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).parent().expect("e2e crate has a parent").to_path_buf();
    std::fs::read_to_string(root.join(rel))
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
fn project_state_documents_the_gate_its_tiers_status_words_and_the_marker() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions(
        "PROJECT-STATE.md",
        &doc,
        &[
            "e2e/gate.sh --tier full",
            "e2e/gate.sh --tier smoke",
            "e2e/gate.sh --tier affected",
            "e2e/gate.sh --tier files",
            "--resume",
            "--dry-run",
            "e2e/gate/no-cluster.txt",
            "e2e/gate/smoke.txt",
            "e2e/gate/affected.map",
            "e2e/gate/baseline-durations.txt",
            "REAL_FAIL",
            "OUTAGE",
            "NOT_READY",
            "NO_RESULT",
            "FLAKY_LOAD",
            "GATE_MAX_LOAD",
            "kubeclaw.io/e2e-keyring-generation",
            "kubeclaw.io/e2e-probe-pod",
            "zz_restore_default_cluster",
            "BACKEND_OWNER_BINARIES",
            "KUBECLAW_OIDC_CLOCK_SKEW_SECS",
            "docs/specs/2026-10-27-v2-test-speed.md",
            "Test speed, measured",
            "FLAKY_LOAD files of the run",
        ],
    );
    assert!(!doc.contains("TASK 9 FILLS"), "PROJECT-STATE.md still carries the Task 9 placeholder");
}

#[test]
fn the_changelog_and_install_document_the_clock_skew_knob() {
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["`KUBECLAW_OIDC_CLOCK_SKEW_SECS`"]);
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &["`KUBECLAW_OIDC_CLOCK_SKEW_SECS` | `60`", "`0..=300`"],
    );
}

#[test]
fn the_gate_script_documents_every_tier_and_status_word() {
    let sh = read_norm("e2e/gate.sh");
    assert_mentions("gate.sh", &sh, &["--tier full", "--tier smoke", "--tier affected", "--tier files", "FLAKY_LOAD", "OUTAGE", "NOT_READY", "REAL_FAIL", "NO_RESULT", "GATE_MAX_LOAD"]);
}
