//! Docs gate for long-running tools (docs/specs/2026-12-24-v2-long-running-tools.md sections 9, 10 and 12): per-tool call timeouts,
//! progress, in-line background tools and the iteration ceiling. No cluster: string presence in the shipped docs, whitespace-normalised,
//! plus the constants the docs state compared with the source.
mod support_docs;
use support_docs::{
    assert_absent, assert_changelog_mentions, assert_mentions, assert_risk_exists,
    assert_table_row, highest_risk, read_norm, read_raw,
};

const GUIDE: &str = "docs/capability-author-guide.md";
const TOOL_GUIDE: &str = "docs/tool-author-guide.md";
const INSTALL: &str = "docs/INSTALL.md";
const ADMIN: &str = "docs/ADMIN-API.md";
const STATE: &str = "docs/PROJECT-STATE.md";

/// The text between the heading line starting `start` and the next heading line starting `end_marker`.
fn between<'a>(doc: &'a str, start: &str, end_marker: &str) -> &'a str {
    let from = doc
        .find(start)
        .unwrap_or_else(|| panic!("no section {start:?}"));
    let rest = &doc[from + start.len()..];
    &rest[..rest.find(end_marker).unwrap_or(rest.len())]
}

#[test]
fn the_author_guide_states_the_timeout_cancel_and_progress_rules() {
    let guide = read_norm(GUIDE);
    let five_i = between(&guide, "## 5i. What the coordinator sends you", " ## 5j. ");
    assert_mentions(
        "guide 5i",
        five_i,
        &[
            "`tool_timeouts`",
            "`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`",
            "unless you declare more for a tool",
            "sends nothing for 60 s",
            "`DYNAMIC_READ_TIMEOUT`",
            "`PROXY_TIMEOUT_SECS`",
            "`tool call timed out`",
            "timeout after <T> s; the call may or may not have completed. Check before repeating it.",
        ],
    );
    assert_absent(
        "guide 5i",
        five_i,
        &[
            "no per-capability setting",
            "There is no per-capability setting",
        ],
    );
    assert_absent(
        "guide 5i",
        five_i,
        &["is sent only when the turn is cancelled"],
    );

    assert_mentions(
        GUIDE,
        &guide,
        &[
            "`notifications/cancelled`",
            "`tool call timed out`",
            "`params._meta.progressToken`",
            "`notifications/progress`",
            "at most once every 10 s per call",
            "cut to 200 characters",
            "`kubeclaw/tool_use_id`",
            "idempotency key",
            "never extends a timeout",
            // 5a: the gateway text.
            "`min(the tool's timeout, time left - 1 s)`",
            "wait at least the tool's timeout plus 13 s",
            "nested callee's own delegation",
        ],
    );
}

#[test]
fn the_guide_states_the_run_rules_and_the_run_view_member() {
    let guide = read_norm(GUIDE);
    assert_absent(
        GUIDE,
        &guide,
        &[
            "every background registry tool. Statically",
            "`max_iterations` (1 to 25, default 10;",
            "(default 10, 1 to 25) model calls",
        ],
    );
    assert_mentions(
        GUIDE,
        &guide,
        &[
            "**Background registry tools inside a run.**",
            "runs it in-line",
            "`This tool needs more run time than is left; it was not started.`",
            "not counted against `KUBECLAW_BACKGROUND_JOBS_MAX`",
            "`KUBECLAW_TURN_TOOL_CONCURRENCY`",
            "only appears in a model-started background run's own task scope is not offered in-line",
            "(default 10, 1 to 25 by default, up to `KUBECLAW_AGENT_MAX_ITERATIONS`, at most 100)",
        ],
    );
    // 5q: the run view names `progress`, in the example and in the text.
    let five_q = between(&guide, "## 5q. Starting subagent runs", " ## 5r. ");
    assert_mentions(
        "guide 5q",
        five_q,
        &[
            "\"progress\": null",
            "`progress` is `null` or `{\"note\": \"<tool>: <message>\", \"at\": \"<rfc3339>\"}`",
            "at most 200 characters",
            "The run's own model never sees it",
        ],
    );
    let tool_guide = read_norm(TOOL_GUIDE);
    assert_mentions(
        TOOL_GUIDE,
        &tool_guide,
        &[
            "a foreground run is offered no background tools",
            "a background run runs one in-line",
            "less than 10 s",
            "`background.reporting`",
        ],
    );
}

#[test]
fn install_and_admin_api_document_the_variables_the_upgrade_and_the_limits() {
    let install = read_norm(INSTALL);
    assert_mentions(
        INSTALL,
        &install,
        &[
            "| `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS` | `120` |",
            "| `KUBECLAW_AGENT_MAX_ITERATIONS` | `25` |",
            "### Long-running tools",
            "### Upgrading to per-tool call timeouts (migration 0124)",
            "`0124_capability_tool_timeouts.sql`",
            "`kubeclaw_capability_call_timeouts_total{capability,extended}`",
            "`kubeclaw_capability_progress_total{outcome}`",
            "`effective_max_iterations`",
            "up to `KUBECLAW_AGENT_MAX_ITERATIONS` iterations each",
        ],
    );
    let long_running = between(&install, "### Long-running tools", " ### ");
    assert_mentions(
        "INSTALL Long-running tools",
        long_running,
        &[
            "`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`",
            "`KUBECLAW_AGENT_MAX_ITERATIONS`",
            "holds the run's inner-call permit (`KUBECLAW_TURN_TOOL_CONCURRENCY`",
            "the tool's timeout plus 13 s",
            "the broker cuts an upstream that sends no data for 60 s",
            "`PROXY_TIMEOUT_SECS` (default 120)",
            "client waits 120 s for a request",
            "graceful drain",
            "failover",
            "background runs only",
        ],
    );
    let upgrade = between(
        &install,
        "### Upgrading to per-tool call timeouts (migration 0124)",
        " ### ",
    );
    assert_mentions(
        "INSTALL upgrade 0124",
        upgrade,
        &[
            "full stop in active (HA) mode",
            "cuts every call at 120 s",
            "refuses a manifest that carries it",
            "until every replica runs this release",
            "`params._meta.progressToken`",
        ],
    );
    let admin = read_norm(ADMIN);
    assert_mentions(
        ADMIN,
        &admin,
        &[
            "| `tool_timeouts` | object |",
            "`tool_timeouts names <name>, which tools.allow does not list`",
            "`tool_timeouts.<name> is <value> s, above the operator ceiling <ceiling> s; calls are limited to <ceiling> s`",
            "`tool_timeouts.<name> names a tool the last listing does not contain`",
            "`tool_timeouts on an upstream capability: the broker cuts a call that sends no data for 60 s; send progress notifications at least that often`",
            "`admin registry tool timeouts changed`",
            "`effective_max_iterations`",
            "`max_iterations must be an integer from 1 to <max>`",
        ],
    );
}

#[test]
fn the_stated_constants_match_the_source() {
    let mcp = read_raw("crates/coordinator/src/capability/mcp.rs");
    assert!(
        mcp.contains("const CANCEL_REASON_TIMEOUT: &str = \"tool call timed out\";"),
        "cancel reason moved: update the docs"
    );
    assert!(
        mcp.contains("params[\"_meta\"][\"progressToken\"]"),
        "the progress token moved: update the docs"
    );
    let progress = read_raw("crates/coordinator/src/capability/progress.rs");
    assert!(
        progress.contains("pub(crate) const WINDOW: Duration = Duration::from_secs(10);"),
        "the progress window is no longer 10 s: update the docs"
    );
    let task = read_raw("crates/store/src/task.rs");
    assert!(
        task.contains("MAX_DESCRIPTION_CHARS: usize = 200"),
        "the note cap is no longer 200: update the docs"
    );
    let agent = read_raw("crates/coordinator/src/turn/agent/mod.rs");
    assert!(
        agent.contains(
            "INLINE_MIN_RUN_TIME: std::time::Duration = std::time::Duration::from_secs(10);"
        ),
        "the in-line floor moved: update the docs"
    );
    assert!(
        agent.contains("\"This tool needs more run time than is left; it was not started.\""),
        "the in-line refusal text changed: update the docs"
    );
    let turn = read_raw("crates/coordinator/src/turn/mod.rs");
    assert!(
        turn.contains("capability tool {tool} failed: timeout after {} s; the call may or may not have completed. Check before repeating it."),
        "the extended timeout text changed: update the docs"
    );
    let config = read_raw("crates/coordinator/src/config.rs");
    for var in [
        "KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS",
        "KUBECLAW_AGENT_MAX_ITERATIONS",
    ] {
        assert!(
            config.contains(var),
            "{var} is no longer read: update the docs"
        );
    }
    let migration = read_raw("crates/store/migrations/0124_capability_tool_timeouts.sql");
    assert!(
        migration.contains("BETWEEN 1 AND 100") && migration.contains("tool_timeouts JSONB"),
        "migration 0124 changed: update the docs"
    );
}

#[test]
fn project_state_changelog_and_specs_record_the_feature() {
    let raw = read_raw(STATE);
    // The seven residual risks are the last numbers of the file at the time of writing; the next feature moves the highest.
    let highest = highest_risk(&raw);
    assert!(
        highest >= 549,
        "PROJECT-STATE lost a risk: the highest is {highest}"
    );
    for n in 543..=549 {
        assert_risk_exists(n);
        let line = raw
            .lines()
            .find(|l| l.starts_with(&format!("{n}. **")))
            .unwrap_or_else(|| panic!("no risk {n}"));
        assert!(
            line.contains("(long-running tools)"),
            "risk {n} must name the feature: {line}"
        );
    }
    assert_table_row(STATE, &raw, "| **Long-running tools (per-tool call timeouts, progress, in-line background tools, iteration ceiling)** |");
    let state = read_norm(STATE);
    assert_mentions(
        STATE,
        &state,
        &[
            "`0124_capability_tool_timeouts.sql`",
            "highest migration `0124`",
            "`KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`",
            "`KUBECLAW_AGENT_MAX_ITERATIONS`",
            "highest accepted risk 549",
            "Built; not merged to `main` yet.",
            "the cluster e2e file and the full gate have not been run yet",
        ],
    );
    assert_changelog_mentions(&[
        "`tool_timeouts`",
        "`0124_capability_tool_timeouts.sql`",
        "`params._meta.progressToken`",
        "`effective_max_iterations`",
    ]);
    let changelog = read_norm("CHANGELOG.md");
    let unreleased = between(&changelog, "## [Unreleased]", " ## [");
    assert_mentions(
        "CHANGELOG [Unreleased]",
        unreleased,
        &[
            "### Added",
            "### Changed",
            "Per-tool capability call timeouts",
            "Capability progress:",
            "Operator change: `KUBECLAW_CAPABILITY_TOOL_TIMEOUT_MAX_SECONDS`",
            "Operator change: the migration `0124_capability_tool_timeouts.sql`",
            "now sends `notifications/cancelled`",
        ],
    );
    let amended = [
        (
            "docs/specs/2026-11-12-v2-capability-call-timeout-120s.md",
            "2026-12-24-v2-long-running-tools.md",
        ),
        (
            "docs/specs/2026-11-21-v2-subagents.md",
            "2026-12-24-v2-long-running-tools.md",
        ),
    ];
    for (spec, needle) in amended {
        assert_mentions(spec, &read_norm(spec), &[needle, "Amended by"]);
    }
}
