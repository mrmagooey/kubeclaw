//! Docs gate for parked approval notices (docs/specs/2026-11-25-v2-parked-approval-notices.md section 4). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm, repo_root};

const SPEC: &str = "docs/specs/2026-11-25-v2-parked-approval-notices.md";

#[test]
fn install_documents_the_notices_the_three_env_vars_and_the_commands() {
    assert_mentions(
        "docs/INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "| `KUBECLAW_PARKED_APPROVAL_NOTICES` | `true` |",
            "| `KUBECLAW_APPROVAL_NOTICE_ARGUMENTS` | `false` |",
            "| `KUBECLAW_APPROVAL_UI_URL` | unset |",
            "**Parked approval notices.**",
            "migration `0080`",
            "`/deny CODE`",
            "`/approve CODE`",
            "\"Approve this request in the approval UI.\"",
            "\"No pending approval matches that code.\"",
            "`<KUBECLAW_APPROVAL_UI_URL>#approval=<id>`",
            "Expires at YYYY-MM-DD HH:MM UTC.",
            "live adapter session",
            "at-least-once",
            "10 failed codes in 10 minutes",
            "`KUBECLAW_PARKED_APPROVAL_NOTICES=false`",
        ],
    );
}

#[test]
fn project_state_records_the_notice_risks_338_to_343() {
    let raw = std::fs::read_to_string(repo_root().join("docs/PROJECT-STATE.md")).expect("PROJECT-STATE.md");
    for n in 338..=343 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
    let doc = read_norm("docs/PROJECT-STATE.md");
    assert_mentions("docs/PROJECT-STATE.md", &doc, &[SPEC, "residual risks 338-343", "The code stays in the channel history.", "A 6-character code over a long lifetime."]);
    assert!(!doc.contains("A channel notice is a follow-up."), "risk 327 still calls the channel notice a follow-up");
}

#[test]
fn changelog_and_specs_record_the_feature() {
    assert_mentions("CHANGELOG.md", &read_norm("CHANGELOG.md"), &["Parked approval notices", "migration `0080`", "`feat/parked-notices`", "`KUBECLAW_APPROVAL_UI_URL`"]);
    assert_mentions("the cycle 7 spec", &read_norm("docs/specs/2026-11-24-v2-agent-run-approvals.md"), &["2026-11-25-v2-parked-approval-notices.md"]);
    assert_mentions("the notices spec", &read_norm(SPEC), &["Expires at YYYY-MM-DD HH:MM UTC.", "release_turn", "UI only"]);
}
