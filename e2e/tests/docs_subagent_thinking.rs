//! Docs gate for subagent thinking (docs/specs/2026-11-27-v2-subagent-thinking.md). No cluster: string presence in the shipped docs,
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
fn install_documents_subagent_thinking() {
    assert_mentions(
        "INSTALL.md",
        &read_norm("docs/INSTALL.md"),
        &[
            "**Subagent runs inherit the budget by default.**",
            "**setting the deployment budget silently turns thinking on for every subagent profile that does not say `0`**",
            "**Set `thinking_budget_tokens: 0` on every profile whose `model` does not support thinking BEFORE enabling the deployment budget; otherwise every run of that profile fails at its first model call**",
            "**Replay cost grows with the run's iterations**",
            "up to `max_iterations` x the budget",
            "re-resolves its budget from its profile snapshot",
            "contains a NUL character is dropped",
            "`thinking_budget_tokens` `null` (inherit `KUBECLAW_THINKING_BUDGET_TOKENS`",
        ],
    );
}

#[test]
fn admin_api_documents_the_profile_field_and_warning() {
    assert_mentions(
        "ADMIN-API.md",
        &read_norm("docs/ADMIN-API.md"),
        &[
            "`thinking_budget_tokens` (`null` or absent = inherit `KUBECLAW_THINKING_BUDGET_TOKENS`, `0` = off, or an integer from 1024 to below the profile's effective max output tokens",
            "this profile inherits a thinking budget that does not fit its max_output_tokens; its runs will not think",
        ],
    );
}

#[test]
fn project_state_records_the_subagent_thinking_risks() {
    assert_mentions(
        "PROJECT-STATE.md",
        &read_norm("docs/PROJECT-STATE.md"),
        &[
            "Inheriting profiles turn subagent thinking on silently.",
            "A model without thinking support fails every run of an inheriting profile.",
            "Subagent thinking replay cost grows with the run's iterations.",
            "A thinking block containing NUL is dropped.",
            "subagent run loops think per their profile, risks 386-389",
        ],
    );
    let raw = std::fs::read_to_string(root().join("docs/PROJECT-STATE.md")).unwrap();
    for n in 386..=389 {
        assert!(raw.lines().any(|l| l.starts_with(&format!("{n}. **"))), "docs/PROJECT-STATE.md has no accepted-risk entry numbered {n}");
    }
}

#[test]
fn changelog_records_subagent_thinking() {
    assert_mentions(
        "CHANGELOG.md",
        &read_norm("CHANGELOG.md"),
        &["Subagent thinking (`docs/specs/2026-11-27-v2-subagent-thinking.md`", "`thinking_budget_tokens`", "PROJECT-STATE risks 386-389"],
    );
}
