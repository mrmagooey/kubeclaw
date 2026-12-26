//! Docs gate for task budgets and the configurable running-task limit (docs/specs/2026-12-26-v2-task-budgets.md sections 7, 8 and
//! 9.4): the INSTALL variable row, the "Task budgets" subsection and the upgrade note, the two metric rows, the ADMIN-API task
//! object members, the capability author guide (manifest member, metadata row, the 5q subsection, the distinct error codes, the
//! running-task limit sentences and `## Orchestration recipes`), risks 576 to 581, the status row and "Current numbers", the
//! changelog, and the codes and texts the docs state compared with the source. No cluster: string presence in the shipped docs,
//! whitespace-normalised.
mod support_docs;
use support_docs::{
    assert_changelog_mentions, assert_heading, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, read_norm, read_raw,
};

const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const GUIDE: &str = "docs/capability-author-guide.md";
const STATE: &str = "docs/PROJECT-STATE.md";
const SPEC: &str = "docs/specs/2026-12-26-v2-task-budgets.md";

fn between<'a>(doc: &'a str, start: &str, end_marker: &str) -> &'a str {
    let from = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section {start:?}"));
    let rest = &doc[from + start.len()..];
    &rest[..rest.find(end_marker).unwrap_or(rest.len())]
}

fn risk_line(raw: &str, n: u32) -> String {
    let prefix = format!("{n}. **");
    raw.lines()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no risk {n}"))
        .to_string()
}

#[test]
fn install_has_the_variable_row_the_metrics_and_the_subsection() {
    let raw = read_raw(INSTALL);
    assert_table_row(
        INSTALL,
        &raw,
        "| `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` | `20` |",
    );
    assert_table_row(
        INSTALL,
        &raw,
        "| `kubeclaw_task_budget_refusals_total{reason}` |",
    );
    assert_table_row(
        INSTALL,
        &raw,
        "| `kubeclaw_task_budget_record_failures_total` |",
    );
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "running tasks one user may have, all sources together (capability tasks, background tool Jobs, subagent runs), `1..=500`, digits only",
            "set the same value on every replica",
            "`exceeded`",
            "`unavailable`",
        ],
    );
    let section = between(
        &install,
        "### Task budgets",
        "### Upgrading to capability background runs",
    );
    assert_mentions(
        "INSTALL task budgets",
        section,
        &[
            "`uses.task_budget`",
            "`budget` in the `kubeclaw/task` metadata",
            "never raise the operator's value",
            "Cache reads count at full weight",
            "**without a price**",
            "adds 0 to the cost counter",
            "**without a usage block** adds nothing",
            "overshot by the calls in flight across ALL coordinator replicas",
            "one nested-call count and one `llm_call` quota unit, because admission runs first",
            "`429 task_spend_exceeded`",
            "no `Retry-After`",
            "`503 task_spend_unavailable` with `Retry-After: 1`",
            "distinct from `429 task_budget_exceeded`",
            "Fail closed, for budgeted trees only",
            "`the subagent could not be run`",
            "`kubeclaw_task_budget_record_failures_total`",
            "guards against a capability's own loop bugs, not against a capability that chooses to escape it",
            "starts its own, independent budget",
            "`budget` and `spent`",
            "give every replica the SAME value",
            "refuse the same user inconsistently",
        ],
    );
    // The stored-run load error keeps its existing text; the per-call check text is not promised for it.
    assert!(
        !section.contains("scope-and-budget read fails at its start ends `failed` with `task budget could not be checked"),
        "the stored run load error must not promise the per-call text"
    );
}

#[test]
fn install_has_the_upgrade_note_and_the_corrected_limit_sentences() {
    let install = read_norm(INSTALL);
    let note = between(
        &install,
        "### Upgrading to task budgets (migration 0128)",
        "### Upgrading to data governance",
    );
    assert_mentions(
        "INSTALL upgrade",
        note,
        &[
            "`0128_task_budgets.sql`",
            "additive",
            "Upgrade EVERY coordinator replica first",
            "Only then register a manifest with `uses.task_budget`",
            "same value on every replica",
            "carry no tree",
            "pre-upgrade dump",
        ],
    );
    assert_mentions(
        INSTALL,
        &install,
        &[
            "20 running background tasks per user over every task source (the default of `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`)",
            "20 running tasks per user (the default of `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`)",
            "the user's running-task limit (20 by default, `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`;",
        ],
    );
}

#[test]
fn admin_api_shows_budget_and_spent() {
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "`budget` (`null`, or `{\"tokens\": <n or null>, \"cost_microusd\": <n or null>}`",
            "`spent` (`null` for a task without a budget, else `{\"tokens\": <n>, \"cost_microusd\": <n>}`",
            "the user's running-task limit, 20 by default",
        ],
    );
}

#[test]
fn the_author_guide_documents_the_manifest_the_metadata_and_the_subsection() {
    let guide = read_norm(GUIDE);
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "- `task_budget`: capabilities only (a tool manifest cannot): `{\"tokens\": <n>, \"cost_microusd\": <n>}`",
            "`task_budget` (capabilities only: `{tokens, cost_microusd}`",
            "| `budget` | optional: `{\"tokens\": <n>, \"cost_microusd\": <n>}`",
            "It only NARROWS the operator's `uses.task_budget`",
            "the one warning line names the rule `budget`",
            "\"budget\": null, \"spent\": null",
            "`budget` and `spent` are `null` for a task with no model-spend ceiling",
            "running-task limit (20 by default, set by the operator with `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`",
            "20 by default (the operator sets `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`, `1..=500`)",
            "the user's running-task limit (20 by default, `KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`) or the global `KUBECLAW_AGENT_MAX_BACKGROUND`",
            "| 429 | `task_spend_exceeded` | model calls |",
            "| 503 | `task_spend_unavailable` | model calls |",
            "| 429 `task_spend_exceeded` / 503 `task_spend_unavailable` |",
        ],
    );
    let raw = read_raw(GUIDE);
    assert_heading(GUIDE, &raw, "### Task budgets");
    let sub = between(
        &guide,
        "### Task budgets",
        "### Lifecycle: cascade and the unread result",
    );
    assert_mentions(
        "guide task budgets",
        sub,
        &[
            "cache reads count at full weight",
            "a model without a price counts 0",
            "adds nothing",
            "`429 task_spend_exceeded`",
            "and no `Retry-After`",
            "`503 task_spend_unavailable`, `Retry-After: 1`",
            "DISTINCT from `429 task_budget_exceeded`",
            "has already used one nested-call count and one `llm_call` quota unit, because admission runs first",
            "Nothing is cancelled",
            "overshot by the calls in flight across all coordinator replicas",
            "not against a capability that chooses to escape it",
            "not a security boundary",
            "starts its own, independent budget",
            "Fail-closed applies to budgeted trees only",
            "`the subagent could not be run`",
        ],
    );
    // The run's per-call check error is not promised for a stored run whose load fails.
    assert!(
        !sub.contains("task budget could not be checked"),
        "the guide must not promise the per-call check text anywhere in the subsection"
    );
}

#[test]
fn the_recipes_section_has_its_place_and_its_nine_headings() {
    let raw = read_raw(GUIDE);
    let recipes = raw
        .find("\n## Orchestration recipes\n")
        .expect("## Orchestration recipes");
    let porting = raw
        .find("\n## Porting an agent framework\n")
        .expect("## Porting an agent framework");
    let reach = raw
        .find("### Reach: an operator decision")
        .expect("end of 5q");
    assert!(
        reach < recipes && recipes < porting,
        "recipes sit between 5q and the porting section"
    );
    for h in [
        "### 1. What the platform gives you, and what it does not do",
        "### 2. Fan-out and fan-in",
        "### 3. A worker pool inside the caps",
        "### 4. Waking up",
        "### 5. Shared context",
        "### 6. Retries",
        "### 7. A coverage loop bounded by a task budget",
        "### 8. An evaluator",
        "### 9. A failure checklist",
    ] {
        assert_heading(GUIDE, &raw, h);
    }
    let section = &raw[recipes..porting];
    let norm = support_docs::normalise(section);
    assert_mentions(
        "recipes",
        &norm,
        &[
            "STABLE `Idempotency-Key`",
            "`GET /v1/agent-runs/<id>?wait=25`",
            "Read EVERY result before you complete the parent",
            "`KUBECLAW_AGENT_MAX_PER_TASK`",
            "`429 too_many_runs`",
            "`429 capacity_reached`",
            "There is no platform timer",
            "The platform holds no shared state between your runs for you",
            "A failed run is not started again by the platform",
            "a NEW key",
            "Treat `task_spend_exceeded` as final for the task",
            "`budget` and `spent`",
            "not against a capability that chooses to escape it",
            "the decision is yours",
        ],
    );
    // No mechanism the platform does not have: no turn started on its own, no nested runs, no platform-held state, no platform retry.
    let lower = norm.to_lowercase();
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
            "the recipes must not mention {forbidden:?}"
        );
    }
}

#[test]
fn risks_576_to_581_name_the_feature() {
    for n in 576..=581 {
        assert_risk_exists(n);
    }
    let raw = read_raw(STATE);
    for n in 576..=581 {
        let line = risk_line(&raw, n);
        assert!(
            line.contains("(task budgets)"),
            "risk {n} names the feature: {line}"
        );
    }
    let r576 = risk_line(&raw, 576);
    assert!(
        r576.contains("overshot by the calls in flight")
            && r576.contains("all coordinator replicas")
            && r576.contains("compaction and final report"),
        "{r576}"
    );
    let r577 = risk_line(&raw, 577);
    assert!(
        r577.contains("Cache reads count at full weight")
            && r577.contains("unpriced model adds 0")
            && r577.contains("no usage block adds nothing")
            && r577.contains("`kubeclaw_task_budget_record_failures_total`"),
        "{r577}"
    );
    let r578 = risk_line(&raw, 578);
    assert!(
        r578.contains("only calls made with tokens of the tree")
            && r578.contains("not against the capability"),
        "{r578}"
    );
    let r579 = risk_line(&raw, 579);
    assert!(r579.contains("independent ceiling"), "{r579}");
    let r580 = risk_line(&raw, 580);
    assert!(
        r580.contains("fail closed")
            && r580.contains("`503 task_spend_unavailable`")
            && r580.contains("`the subagent could not be run`"),
        "{r580}"
    );
    let r581 = risk_line(&raw, 581);
    assert!(
        r581.contains("`KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL` up to 500")
            && r581.contains("different values refuse the same user inconsistently"),
        "{r581}"
    );
    assert!(
        highest_risk(&raw) >= 581,
        "the highest accepted risk is at least 581 (a later feature adds more)"
    );
}

#[test]
fn the_status_row_the_numbers_and_the_changelog_record_the_feature() {
    let raw = read_raw(STATE);
    assert_table_row(
        STATE,
        &raw,
        "| **Task budgets and a configurable running-task cap (task budgets)** |",
    );
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "highest migration `0128`",
            "highest accepted risk 581 (next is 582",
            "`KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL`",
            "delegation claim (`tree`)",
            "`kubeclaw_task_budget_refusals_total{reason}`",
            "`kubeclaw_task_budget_record_failures_total`",
            "`task_spend_exceeded`",
            "`task_spend_unavailable`",
            "replicas before manifests",
            SPEC,
        ],
    );
    assert_changelog_mentions(&[
        "uses.task_budget",
        "task_spend_exceeded",
        "KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL",
        "0128",
        "Orchestration recipes",
        "budget",
        "kubeclaw_task_budget_refusals_total",
    ]);
}

#[test]
fn the_codes_and_texts_the_docs_state_match_the_source() {
    let budget = read_raw("crates/coordinator/src/task_budget.rs");
    for needle in [
        "task budget reached (tokens); the task can make no more model calls",
        "task budget reached (cost); the task can make no more model calls",
        "task budget could not be checked; try again",
        "kubeclaw_task_budget_refusals_total",
        "kubeclaw_task_budget_record_failures_total",
        "\"exceeded\", \"unavailable\"",
    ] {
        assert!(budget.contains(needle), "task_budget.rs lost {needle:?}");
    }
    let err = read_raw("crates/coordinator/src/gateway/error.rs");
    for needle in [
        "task_spend_exceeded: task budget reached (tokens); the task can make no more model calls",
        "task_spend_unavailable: the task budget could not be checked; try again",
        "task_budget_exceeded: this task's nested call budget is used up",
    ] {
        assert!(err.contains(needle), "error.rs lost {needle:?}");
    }
    let cfg = read_raw("crates/coordinator/src/config.rs");
    assert!(
        cfg.contains("KUBECLAW_TASK_MAX_RUNNING_PER_PRINCIPAL"),
        "the variable is read by the coordinator config"
    );
}
