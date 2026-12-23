//! Subagent run metrics (docs/specs/2026-11-21-v2-subagents.md Q18). There is no metrics registry (see the precedent of
//! `OUTPUT_LIMIT_TRUNCATIONS`); `crate::metrics::render_all` is the single exposition point, and these are process-global counters with their reserved exposition names, plus `render`, served by `crate::metrics`:
//!
//! - `kubeclaw_agent_runs_total{profile,mode,status,started_by}` (`started_by` is `model`, `capability` or `api`)
//! - `kubeclaw_agent_run_seconds` (a `_sum` and a `_count`)
//! - `kubeclaw_agent_tokens_total{direction}` (`input` and `output`)
//! - `kubeclaw_agent_run_resumes_total{profile}` (a recovered background run requeued, not a run end)
//! - `kubeclaw_agent_run_compactions_total{profile,mode}` (a run transcript compaction that happened, in memory ones included)
//! - `kubeclaw_agent_run_approvals_total{profile,mode,outcome}` (an approval request raised inside a run, by how it ended: `approved`,
//!   `denied`, `expired`, `cancelled`, `refused`, which also covers backlog and repeat refusals of capability runs; a turn's own approvals are not counted)
//! - `kubeclaw_agent_api_runs_total{outcome}` (one per external API start attempt that passed authentication and the gate, see `API_OUTCOMES`)

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// `(profile, mode, status, started_by)`.
type RunKey = (String, &'static str, &'static str, &'static str);
static RUNS: Mutex<BTreeMap<RunKey, u64>> = Mutex::new(BTreeMap::new());
static RESUMES: Mutex<BTreeMap<String, u64>> = Mutex::new(BTreeMap::new());
static COMPACTIONS: Mutex<BTreeMap<(String, &'static str), u64>> = Mutex::new(BTreeMap::new());
static APPROVALS: Mutex<BTreeMap<(String, &'static str, &'static str), u64>> = Mutex::new(BTreeMap::new());
/// The outcomes of `kubeclaw_agent_api_runs_total` (docs/specs/2026-12-02-v2-agent-run-api.md section 12); every series exists at 0.
pub const API_OUTCOMES: [&str; 9] = ["started", "replayed", "invalid", "denied", "capped", "quota", "conflict", "unavailable", "error"];
static API_RUNS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
static SECONDS_MILLIS: AtomicU64 = AtomicU64::new(0);
static SECONDS_COUNT: AtomicU64 = AtomicU64::new(0);
static TOKENS_INPUT: AtomicU64 = AtomicU64::new(0);
static TOKENS_OUTPUT: AtomicU64 = AtomicU64::new(0);

/// One finished run. `profile` is operator-defined (at most 20 profiles, capability-name charset), so the label set stays small.
#[doc(hidden)]
pub fn record_run(profile: &str, mode: &'static str, status: &'static str, started_by: &'static str, millis: u64, input_tokens: i64, output_tokens: i64) {
    *RUNS.lock().unwrap_or_else(|p| p.into_inner()).entry((profile.to_string(), mode, status, started_by)).or_insert(0) += 1;
    SECONDS_MILLIS.fetch_add(millis, Ordering::Relaxed);
    SECONDS_COUNT.fetch_add(1, Ordering::Relaxed);
    TOKENS_INPUT.fetch_add(u64::try_from(input_tokens).unwrap_or(0), Ordering::Relaxed);
    TOKENS_OUTPUT.fetch_add(u64::try_from(output_tokens).unwrap_or(0), Ordering::Relaxed);
}

/// One start attempt of the external agent-run API, by outcome (one of `API_OUTCOMES`; any other value is ignored).
pub fn record_api(outcome: &str) {
    if let Some(i) = API_OUTCOMES.iter().position(|o| *o == outcome) {
        API_RUNS[i].fetch_add(1, Ordering::Relaxed);
    }
}

/// `kubeclaw_agent_api_runs_total` for one outcome.
pub fn api_runs_total(outcome: &str) -> u64 {
    API_OUTCOMES.iter().position(|o| *o == outcome).map_or(0, |i| API_RUNS[i].load(Ordering::Relaxed))
}

/// One recovered background run put back to `pending` (T6). Not a run end: no `kubeclaw_agent_runs_total` line.
pub fn record_resume(profile: &str) {
    *RESUMES.lock().unwrap_or_else(|p| p.into_inner()).entry(profile.to_string()).or_insert(0) += 1;
}

/// One run transcript compaction that happened (T11), whether or not it was stored.
pub fn record_compaction(profile: &str, mode: &'static str) {
    *COMPACTIONS.lock().unwrap_or_else(|p| p.into_inner()).entry((profile.to_string(), mode)).or_insert(0) += 1;
}

/// One approval request raised inside a run, with how it ended (P13). `outcome` is one of `approved`, `denied`, `expired`, `cancelled`
/// (the run or turn was cancelled or hit its deadline while waiting, or the decision could not be recorded) and `refused` (no request was
/// made: no user, arguments too large, delivery failed, a repeated decline).
pub fn record_approval(profile: &str, mode: &'static str, outcome: &'static str) {
    *APPROVALS.lock().unwrap_or_else(|p| p.into_inner()).entry((profile.to_string(), mode, outcome)).or_insert(0) += 1;
}

/// `kubeclaw_agent_run_approvals_total` for one label set.
pub fn approvals_total(profile: &str, mode: &str, outcome: &str) -> u64 {
    APPROVALS
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((p, m, o), _)| p == profile && *m == mode && *o == outcome)
        .map(|(_, n)| *n)
        .sum()
}

/// `kubeclaw_agent_run_compactions_total` for one label set.
pub fn compactions_total(profile: &str, mode: &str) -> u64 {
    COMPACTIONS.lock().unwrap_or_else(|p| p.into_inner()).iter().filter(|((p, m), _)| p == profile && *m == mode).map(|(_, n)| *n).sum()
}

/// `kubeclaw_agent_run_resumes_total` for one profile.
pub fn resumes_total(profile: &str) -> u64 {
    RESUMES.lock().unwrap_or_else(|p| p.into_inner()).get(profile).copied().unwrap_or(0)
}

/// `kubeclaw_agent_runs_total` for one `profile`, `mode`, `status`, summed over `started_by`.
pub fn runs_total(profile: &str, mode: &str, status: &str) -> u64 {
    RUNS.lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((p, m, s, _), _)| p == profile && *m == mode && *s == status)
        .map(|(_, n)| *n)
        .sum()
}

/// `kubeclaw_agent_runs_total` for one full label set.
pub fn runs_total_by(profile: &str, mode: &str, status: &str, started_by: &str) -> u64 {
    RUNS.lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .filter(|((p, m, s, b), _)| p == profile && *m == mode && *s == status && *b == started_by)
        .map(|(_, n)| *n)
        .sum()
}

/// `kubeclaw_agent_tokens_total{direction="input"|"output"}`.
pub fn tokens_total(direction: &str) -> u64 {
    match direction {
        "input" => TOKENS_INPUT.load(Ordering::Relaxed),
        "output" => TOKENS_OUTPUT.load(Ordering::Relaxed),
        _ => 0,
    }
}

/// Escapes a label value for the Prometheus text exposition format: `\` -> `\\`, `"` -> `\"`, newline -> `\n`.
pub(crate) fn escape_label_value(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    for c in v.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

/// The Prometheus text exposition of the three metrics.
pub fn render() -> String {
    // The Relaxed atomic reads below are not a consistent snapshot (a run may land between the sum and the count); that is
    // acceptable for monotonic counters, which a scraper reads with rate()/increase().
    let mut out = String::from(
        "# HELP kubeclaw_agent_runs_total Finished subagent runs, by who started them (model, capability or api).\n# TYPE kubeclaw_agent_runs_total counter\n",
    );
    for ((profile, mode, status, by), n) in RUNS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        let (profile, mode, status, by) = (escape_label_value(profile), escape_label_value(mode), escape_label_value(status), escape_label_value(by));
        out.push_str(&format!("kubeclaw_agent_runs_total{{profile=\"{profile}\",mode=\"{mode}\",status=\"{status}\",started_by=\"{by}\"}} {n}\n"));
    }
    out.push_str("# HELP kubeclaw_agent_run_seconds Wall-clock seconds of the last execution of finished subagent runs (a resumed run counts only its final execution; tokens are cumulative).\n# TYPE kubeclaw_agent_run_seconds summary\n");
    out.push_str(&format!("kubeclaw_agent_run_seconds_sum {}\n", SECONDS_MILLIS.load(Ordering::Relaxed) as f64 / 1000.0));
    out.push_str(&format!("kubeclaw_agent_run_seconds_count {}\n", SECONDS_COUNT.load(Ordering::Relaxed)));
    out.push_str("# HELP kubeclaw_agent_tokens_total Tokens used by subagent runs, by direction.\n# TYPE kubeclaw_agent_tokens_total counter\n");
    out.push_str(&format!("kubeclaw_agent_tokens_total{{direction=\"input\"}} {}\n", TOKENS_INPUT.load(Ordering::Relaxed)));
    out.push_str(&format!("kubeclaw_agent_tokens_total{{direction=\"output\"}} {}\n", TOKENS_OUTPUT.load(Ordering::Relaxed)));
    out.push_str("# HELP kubeclaw_agent_run_resumes_total Background subagent runs requeued after their owner stopped.\n# TYPE kubeclaw_agent_run_resumes_total counter\n");
    for (profile, n) in RESUMES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!("kubeclaw_agent_run_resumes_total{{profile=\"{}\"}} {n}\n", escape_label_value(profile)));
    }
    out.push_str("# HELP kubeclaw_agent_run_compactions_total Subagent run transcripts compacted.\n# TYPE kubeclaw_agent_run_compactions_total counter\n");
    for ((profile, mode), n) in COMPACTIONS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!("kubeclaw_agent_run_compactions_total{{profile=\"{}\",mode=\"{}\"}} {n}\n", escape_label_value(profile), escape_label_value(mode)));
    }
    out.push_str("# HELP kubeclaw_agent_run_approvals_total Approval requests raised inside subagent runs, by outcome (refused also covers backlog and repeat refusals of capability runs).\n# TYPE kubeclaw_agent_run_approvals_total counter\n");
    for ((profile, mode, outcome), n) in APPROVALS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        out.push_str(&format!(
            "kubeclaw_agent_run_approvals_total{{profile=\"{}\",mode=\"{}\",outcome=\"{}\"}} {n}\n",
            escape_label_value(profile),
            escape_label_value(mode),
            escape_label_value(outcome)
        ));
    }
    out.push_str("# HELP kubeclaw_agent_api_runs_total Start attempts of the external agent-run API that passed authentication and the gate, by outcome.\n# TYPE kubeclaw_agent_api_runs_total counter\n");
    for (i, outcome) in API_OUTCOMES.iter().enumerate() {
        out.push_str(&format!("kubeclaw_agent_api_runs_total{{outcome=\"{outcome}\"}} {}\n", API_RUNS[i].load(Ordering::Relaxed)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_recorded_run_shows_up_in_the_exposition() {
        record_run("metrics_unit", "foreground", "completed", "model", 1500, 10, 4);
        record_run("metrics_unit", "foreground", "completed", "model", 500, 1, 1);
        assert_eq!(runs_total("metrics_unit", "foreground", "completed"), 2);
        assert_eq!(runs_total("metrics_unit", "foreground", "failed"), 0);
        let text = render();
        assert!(text.contains("kubeclaw_agent_runs_total{profile=\"metrics_unit\",mode=\"foreground\",status=\"completed\",started_by=\"model\"} 2"), "{text}");
        assert!(text.contains("kubeclaw_agent_run_seconds_sum"), "{text}");
        assert!(text.contains("kubeclaw_agent_tokens_total{direction=\"input\"}"), "{text}");
        assert!(tokens_total("input") >= 11 && tokens_total("output") >= 5);
    }

    #[test]
    fn runs_total_by_splits_started_by_and_sum_keeps_old_callers() {
        record_run("metrics_split", "background", "completed", "capability", 1, 0, 0);
        record_run("metrics_split", "background", "completed", "capability", 1, 0, 0);
        record_run("metrics_split", "background", "completed", "model", 1, 0, 0);
        assert_eq!(runs_total_by("metrics_split", "background", "completed", "capability"), 2);
        assert_eq!(runs_total_by("metrics_split", "background", "completed", "model"), 1);
        assert_eq!(runs_total_by("metrics_split", "background", "completed", "api"), 0);
        assert_eq!(runs_total("metrics_split", "background", "completed"), 3);
    }

    #[test]
    fn exposition_has_started_by_label() {
        record_run("metrics_label", "background", "failed", "capability", 1, 0, 0);
        let text = render();
        assert!(text.contains("kubeclaw_agent_runs_total{profile=\"metrics_label\",mode=\"background\",status=\"failed\",started_by=\"capability\"} 1"), "{text}");
    }

    #[test]
    fn the_api_metric_has_every_series_at_zero_and_counts() {
        let text = render();
        for outcome in API_OUTCOMES {
            assert!(text.contains(&format!("kubeclaw_agent_api_runs_total{{outcome=\"{outcome}\"}} ")), "{outcome}: {text}");
        }
        let before = api_runs_total("replayed");
        record_api("replayed");
        record_api("no_such_outcome");
        assert_eq!(api_runs_total("replayed"), before + 1);
        assert_eq!(api_runs_total("no_such_outcome"), 0);
    }

    #[test]
    fn render_escapes_label_values() {
        assert_eq!(escape_label_value("a\\b\"c\nd"), "a\\\\b\\\"c\\nd");
        record_run("esc\\p\"q\nr", "foreground", "completed", "model", 1, 0, 0);
        let text = render();
        assert!(text.contains("profile=\"esc\\\\p\\\"q\\nr\""), "{text}");
        assert!(text.lines().all(|l| !l.is_empty()), "an unescaped newline would split a sample: {text}");
    }

    #[test]
    fn a_resume_is_exposed_with_escaped_labels() {
        record_resume("resume\\p\"q\nr");
        record_resume("resume\\p\"q\nr");
        assert_eq!(resumes_total("resume\\p\"q\nr"), 2);
        let text = render();
        assert!(text.contains("# TYPE kubeclaw_agent_run_resumes_total counter"), "{text}");
        assert!(text.contains("kubeclaw_agent_run_resumes_total{profile=\"resume\\\\p\\\"q\\nr\"} 2"), "{text}");
    }

    #[test]
    fn a_compaction_is_exposed_with_escaped_labels() {
        record_compaction("comp\\p\"q\nr", "background");
        assert_eq!(compactions_total("comp\\p\"q\nr", "background"), 1);
        assert_eq!(compactions_total("comp\\p\"q\nr", "foreground"), 0);
        let text = render();
        assert!(text.contains("# TYPE kubeclaw_agent_run_compactions_total counter"), "{text}");
        assert!(text.contains("kubeclaw_agent_run_compactions_total{profile=\"comp\\\\p\\\"q\\nr\",mode=\"background\"} 1"), "{text}");
    }

    #[test]
    fn an_in_run_approval_is_exposed_with_escaped_labels() {
        record_approval("appr\\p\"q\nr", "foreground", "approved");
        record_approval("appr\\p\"q\nr", "foreground", "approved");
        record_approval("appr\\p\"q\nr", "foreground", "refused");
        assert_eq!(approvals_total("appr\\p\"q\nr", "foreground", "approved"), 2);
        assert_eq!(approvals_total("appr\\p\"q\nr", "background", "approved"), 0);
        let text = render();
        assert!(text.contains("# HELP kubeclaw_agent_run_approvals_total"), "{text}");
        assert!(text.contains("# TYPE kubeclaw_agent_run_approvals_total counter"), "{text}");
        assert!(
            text.contains("kubeclaw_agent_run_approvals_total{profile=\"appr\\\\p\\\"q\\nr\",mode=\"foreground\",outcome=\"approved\"} 2"),
            "{text}"
        );
    }
}
