//! Process-wide counters of the tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md 9.3). There is no metrics registry
//! (see `turn::agent::run_metrics`); `crate::metrics::render_all` calls [`render`]. Rule NAMES are never a label here: `/metrics` is
//! served by the unauthenticated opt-in listener, so `kubeclaw_tool_output_rule_hits_total` carries the action only. Per-rule hit
//! counts live in the `OutputRules` handle and reach operators through the authenticated admin API.

use std::sync::atomic::{AtomicU64, Ordering};

static HITS_REDACT: AtomicU64 = AtomicU64::new(0);
static HITS_WITHHOLD: AtomicU64 = AtomicU64::new(0);
static OVERRUNS: AtomicU64 = AtomicU64::new(0);
static BUILD_ERRORS: AtomicU64 = AtomicU64::new(0);
static REFRESH_FAILURES: AtomicU64 = AtomicU64::new(0);

/// One hit rule in one filter pass. `action` is `redact` or `withhold`.
pub(crate) fn record_hit(withhold: bool) {
    let counter = if withhold { &HITS_WITHHOLD } else { &HITS_REDACT };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// One scan overrun, panic, semaphore wait past the budget or growth-bound withhold.
pub(crate) fn record_overrun() {
    OVERRUNS.fetch_add(1, Ordering::Relaxed);
}

/// One stored rule that could not be compiled into a snapshot (it became a synthetic withhold).
pub(crate) fn record_build_error() {
    BUILD_ERRORS.fetch_add(1, Ordering::Relaxed);
}

/// One refresh of the stored rules that failed (the fingerprint or the rows could not be read, or the reload failed).
pub(crate) fn record_refresh_failure() {
    REFRESH_FAILURES.fetch_add(1, Ordering::Relaxed);
}

/// `kubeclaw_tool_output_rule_refresh_failures_total`.
pub fn refresh_failures_total() -> u64 {
    REFRESH_FAILURES.load(Ordering::Relaxed)
}

/// `kubeclaw_tool_output_rule_hits_total` for one action (`redact` or `withhold`).
pub fn hits_total(action: &str) -> u64 {
    match action {
        "redact" => HITS_REDACT.load(Ordering::Relaxed),
        "withhold" => HITS_WITHHOLD.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// `kubeclaw_tool_output_scan_overruns_total`.
pub fn overruns_total() -> u64 {
    OVERRUNS.load(Ordering::Relaxed)
}

/// `kubeclaw_tool_output_rule_build_errors_total`.
pub fn build_errors_total() -> u64 {
    BUILD_ERRORS.load(Ordering::Relaxed)
}

/// The Prometheus text of the four families; `# HELP` and `# TYPE` are always present.
pub fn render() -> String {
    let mut out = String::new();
    out.push_str("# HELP kubeclaw_tool_output_rule_hits_total Output rules that hit a tool result, one per rule per filter pass, by the rule's action.\n");
    out.push_str("# TYPE kubeclaw_tool_output_rule_hits_total counter\n");
    for action in ["redact", "withhold"] {
        out.push_str(&format!("kubeclaw_tool_output_rule_hits_total{{action=\"{action}\"}} {}\n", hits_total(action)));
    }
    out.push_str("# HELP kubeclaw_tool_output_scan_overruns_total Tool results withheld because the output-rule scan overran its budget or its growth bound.\n");
    out.push_str("# TYPE kubeclaw_tool_output_scan_overruns_total counter\n");
    out.push_str(&format!("kubeclaw_tool_output_scan_overruns_total {}\n", overruns_total()));
    out.push_str("# HELP kubeclaw_tool_output_rule_build_errors_total Stored output rules that could not be compiled and withhold their tools instead.\n");
    out.push_str("# TYPE kubeclaw_tool_output_rule_build_errors_total counter\n");
    out.push_str(&format!("kubeclaw_tool_output_rule_build_errors_total {}\n", build_errors_total()));
    out.push_str("# HELP kubeclaw_tool_output_rule_refresh_failures_total Refreshes of the stored output rules that failed; the replica keeps its last good rules.\n");
    out.push_str("# TYPE kubeclaw_tool_output_rule_refresh_failures_total counter\n");
    out.push_str(&format!("kubeclaw_tool_output_rule_refresh_failures_total {}\n", refresh_failures_total()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_has_help_type_and_no_rule_label() {
        record_hit(false);
        record_hit(true);
        let text = render();
        for name in [
            "kubeclaw_tool_output_rule_hits_total",
            "kubeclaw_tool_output_scan_overruns_total",
            "kubeclaw_tool_output_rule_build_errors_total",
            "kubeclaw_tool_output_rule_refresh_failures_total",
        ] {
            assert!(text.contains(&format!("# HELP {name} ")), "{text}");
            assert!(text.contains(&format!("# TYPE {name} counter\n")), "{text}");
        }
        assert!(text.contains("kubeclaw_tool_output_rule_hits_total{action=\"redact\"} "), "{text}");
        assert!(text.contains("kubeclaw_tool_output_rule_hits_total{action=\"withhold\"} "), "{text}");
        assert!(!text.contains("rule=\""), "rule names are never labels: {text}");
    }
}
