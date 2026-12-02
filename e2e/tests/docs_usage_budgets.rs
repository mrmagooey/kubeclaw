//! Docs gate for usage accounting and budgets (risks 405-410, scenario-gaps row, changelog). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_mentions, assert_risk_exists, assert_scenario_status,
    read_norm,
};

#[test]
fn project_state_has_risks_405_to_410() {
    for n in 405..=410 {
        assert_risk_exists(n);
    }
}

#[test]
fn scenario_gaps_marks_accounting_present() {
    assert_scenario_status("Team token and cost accounting, budgets", "present");
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            // The refusal text a user sees on the wire.
            "usage budget reached",
            "`admin:usage`",
            "KUBECLAW_MODEL_PRICES",
        ],
    );
}

#[test]
fn changelog_has_the_usage_budgets_entry() {
    assert_changelog_mentions(&[
        "Usage accounting and budgets",
        "`0092`",
        "KUBECLAW_MODEL_PRICES",
        "KUBECLAW_RETENTION_USAGE_DAYS",
        "KUBECLAW_RETENTION_USAGE_DAILY_DAYS",
    ]);
    // The wire refusal text: operators and adapters match on it.
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["usage budget reached"],
    );
}
