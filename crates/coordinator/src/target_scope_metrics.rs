//! Metrics of the target scope start (docs/specs/2026-12-24-v2-task-target-scope.md TS30): one counter, one increment per start that
//! was decided (an idempotent replay records nothing).

use kubeclaw_metrics::CounterVec;

static STARTS: CounterVec = CounterVec::new(
    "kubeclaw_target_scope_starts_total",
    "Background run starts by target scope outcome: set, inherited, unscoped, invalid, required, conflict or too_late.",
    &["outcome"],
);

static REFUSED: CounterVec = CounterVec::new(
    "kubeclaw_scoped_calls_refused_total",
    "Tool calls of a task with a target scope refused before they started, by reason.",
    &["reason"],
);

/// Why a scoped task's call was refused before it started (Part 1 records the first four).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopedRefusal {
    /// The task's scope could not be read.
    LookupFailed,
    /// A sandbox or tool that needs a profile pod.
    ProfilePod,
    /// A sandbox shared with other work.
    ConversationPod,
    /// The call's token would exceed the scoped token ceiling.
    MintOversize,
    /// The per-task network policy could not be ensured.
    PolicyFailed,
    /// The per-task network policy refused the target.
    TargetDenied,
}

const REFUSALS: [ScopedRefusal; 6] = [
    ScopedRefusal::LookupFailed,
    ScopedRefusal::ProfilePod,
    ScopedRefusal::ConversationPod,
    ScopedRefusal::MintOversize,
    ScopedRefusal::PolicyFailed,
    ScopedRefusal::TargetDenied,
];

impl ScopedRefusal {
    fn label(self) -> &'static str {
        match self {
            Self::LookupFailed => "lookup_failed",
            Self::ProfilePod => "profile_pod",
            Self::ConversationPod => "conversation_pod",
            Self::MintOversize => "mint_oversize",
            Self::PolicyFailed => "policy_failed",
            Self::TargetDenied => "target_denied",
        }
    }
}

/// Counts one scoped call refused before it started.
pub fn record_scoped_refusal(reason: ScopedRefusal) {
    REFUSED.add(&[reason.label()], 1);
}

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
    for reason in REFUSALS {
        REFUSED.with(&[reason.label()]);
    }
    REFUSED.render(out);
}

/// The refusal counters are process-wide: every test that asserts on them, or that makes a scoped refusal the counters would see,
/// holds this for its whole body.
#[cfg(test)]
pub(crate) static COUNTERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The current count of a refusal reason, read back from the rendered family.
#[cfg(test)]
pub(crate) fn refused_count(reason: ScopedRefusal) -> u64 {
    let mut out = String::new();
    render(&mut out);
    let prefix = format!(
        "kubeclaw_scoped_calls_refused_total{{reason=\"{}\"}} ",
        reason.label()
    );
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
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

    #[test]
    fn refused_metric_family_renders_all_six_reasons() {
        record_scoped_refusal(ScopedRefusal::MintOversize);
        let mut out = String::new();
        render(&mut out);
        for r in REFUSALS {
            let line = format!(
                "kubeclaw_scoped_calls_refused_total{{reason=\"{}\"}} ",
                r.label()
            );
            assert!(out.contains(&line), "{line}: {out}");
        }
    }
}
