//! Metrics of the target scope start (docs/specs/2026-12-24-v2-task-target-scope.md TS30): one counter, one increment per start that
//! was decided (an idempotent replay records nothing).

use kubeclaw_metrics::CounterVec;

static STARTS: CounterVec = CounterVec::new(
    "kubeclaw_target_scope_starts_total",
    "Background run starts by target scope outcome: set, inherited, unscoped, invalid, required, conflict or too_late.",
    &["outcome"],
);

/// How a start decided its task's target scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartOutcome {
    /// The body's scope was set on a task that had none.
    Set,
    /// The run took the scope the task already had (none sent, or an equal one).
    Inherited,
    /// No scope anywhere.
    Unscoped,
    /// The body's scope did not validate.
    Invalid,
    /// The entry needs a scope and the task had none.
    Required,
    /// The body's scope differs from the task's.
    Conflict,
    /// A scope arrived after an unscoped run had started.
    TooLate,
}

const ALL: [StartOutcome; 7] = [
    StartOutcome::Set,
    StartOutcome::Inherited,
    StartOutcome::Unscoped,
    StartOutcome::Invalid,
    StartOutcome::Required,
    StartOutcome::Conflict,
    StartOutcome::TooLate,
];

impl StartOutcome {
    fn label(self) -> &'static str {
        match self {
            Self::Set => "set",
            Self::Inherited => "inherited",
            Self::Unscoped => "unscoped",
            Self::Invalid => "invalid",
            Self::Required => "required",
            Self::Conflict => "conflict",
            Self::TooLate => "too_late",
        }
    }
}

/// Counts one decided start.
pub fn record_start(outcome: StartOutcome) {
    STARTS.add(&[outcome.label()], 1);
}

/// Renders the family with every outcome present.
pub fn render(out: &mut String) {
    for outcome in ALL {
        STARTS.with(&[outcome.label()]);
    }
    STARTS.render(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_metric_family_renders_all_seven_outcomes() {
        record_start(StartOutcome::Set);
        let mut out = String::new();
        render(&mut out);
        for o in ALL {
            let line = format!(
                "kubeclaw_target_scope_starts_total{{outcome=\"{}\"}} ",
                o.label()
            );
            assert!(out.contains(&line), "{line}: {out}");
        }
        assert_eq!(ALL.len(), 7);
    }
}
