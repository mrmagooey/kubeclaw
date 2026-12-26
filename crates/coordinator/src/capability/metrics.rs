//! Metrics of the capability client: calls cut by their timeout, and progress a capability streamed during a call.

use kubeclaw_metrics::CounterVec;

static CALL_TIMEOUTS: CounterVec = CounterVec::new(
    "kubeclaw_capability_call_timeouts_total",
    "Capability tools/call requests cut by their timeout, by capability and whether the call had a declared (extended) timeout.",
    &["capability", "extended"],
);

static PROGRESS: CounterVec = CounterVec::new(
    "kubeclaw_capability_progress_total",
    "Progress notifications a capability streamed during a call: recorded as a run's task note, debounced, or dropped.",
    &["outcome"],
);

/// What became of one progress notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressOutcome {
    Recorded,
    Debounced,
    Dropped,
}

impl ProgressOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Recorded => "recorded",
            Self::Debounced => "debounced",
            Self::Dropped => "dropped",
        }
    }
}

/// One `tools/call` of `capability` hit its timeout; `extended` is whether the call ran under a declared timeout.
pub fn record_call_timeout(capability: &str, extended: bool) {
    CALL_TIMEOUTS.add(&[capability, if extended { "true" } else { "false" }], 1);
}

pub fn record_progress(outcome: ProgressOutcome) {
    PROGRESS.add(&[outcome.label()], 1);
}

pub fn render(out: &mut String) {
    for o in [
        ProgressOutcome::Recorded,
        ProgressOutcome::Debounced,
        ProgressOutcome::Dropped,
    ] {
        PROGRESS.with(&[o.label()]);
    }
    CALL_TIMEOUTS.render(out);
    PROGRESS.render(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_lists_both_families_with_labels() {
        record_call_timeout("echo", true);
        record_progress(ProgressOutcome::Recorded);
        let mut out = String::new();
        render(&mut out);
        assert!(
            out.contains(
                "kubeclaw_capability_call_timeouts_total{capability=\"echo\",extended=\"true\"} 1"
            ),
            "{out}"
        );
        // The counters are process-wide and other tests in this binary record progress too: the families and labels are asserted, not the totals.
        for outcome in ["recorded", "debounced", "dropped"] {
            assert!(
                out.contains(&format!(
                    "kubeclaw_capability_progress_total{{outcome=\"{outcome}\"}} "
                )),
                "{outcome}: {out}"
            );
        }
    }
}
