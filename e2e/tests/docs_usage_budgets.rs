//! Docs gate for usage accounting and budgets (risks 405-410, scenario-gaps row, changelog). No cluster: string presence in the
//! shipped docs, whitespace-normalised.
mod support_docs;
use support_docs::{assert_mentions, read_norm};

#[test]
fn project_state_has_risks_405_to_410() {
    let doc = read_norm("docs/PROJECT-STATE.md");
    let plain = doc.replace("**", "");
    for (n, title) in [
        (
            405,
            "A usage budget can be overshot by the calls in flight.",
        ),
        (
            406,
            "A budget read error fails open; a ledger write error undercounts.",
        ),
        (
            407,
            "Unpriced models and unmeasured calls are invisible to cost budgets.",
        ),
        (408, "Group totals and channel scope move."),
        (
            409,
            "No self-service usage view, static prices, UTC periods.",
        ),
        (
            410,
            "Usage writes spawned during runtime shutdown can be lost uncounted.",
        ),
    ] {
        assert!(
            plain.contains(&format!("{n}. {title}")),
            "docs/PROJECT-STATE.md lacks risk {n}: {title}"
        );
    }
}

#[test]
fn scenario_gaps_marks_accounting_present() {
    let doc = read_norm("docs/scenario-gaps.md");
    assert_mentions(
        "docs/scenario-gaps.md",
        &doc,
        &[
            "| Team token and cost accounting, budgets | present |",
            "usage budget reached",
            "`admin:usage`",
            "KUBECLAW_MODEL_PRICES",
            "token and cost budgets now exist",
        ],
    );
}

#[test]
fn changelog_has_the_usage_budgets_entry() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &[
            "Usage accounting and budgets",
            "`0092`",
            "KUBECLAW_MODEL_PRICES",
            "KUBECLAW_RETENTION_USAGE_DAYS",
            "KUBECLAW_RETENTION_USAGE_DAILY_DAYS",
            "usage budget reached",
        ],
    );
}
