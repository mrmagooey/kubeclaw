//! The task spend check and the counter write (docs/specs/2026-12-26-v2-task-budgets.md TQ16 to TQ19, TQ34): one primary-key read of
//! the root task row before a model call, and one atomic add to that row after it. All SQL is in `kubeclaw_store::task_budget`.
//!
//! Only a call that carries a tree is ever checked, so a call with no tree never reads the budget columns and never fails closed.

use crate::usage::Measured;
use kubeclaw_metrics::{Counter, CounterVec};
use kubeclaw_store::task_budget::{self as store, SpendRow};
use sqlx::PgPool;
use std::fmt;
use uuid::Uuid;

/// Counter-write failures: the call went on and its spend is not counted against the ceiling.
pub static RECORD_FAILURES: Counter = Counter::new(
    "kubeclaw_task_budget_record_failures_total",
    "Task budget counter writes that failed (the call went on; its spend is not counted against the ceiling).",
);
/// Model calls refused by a task budget, by reason (`exceeded` or `unavailable`).
pub static REFUSALS: CounterVec = CounterVec::new(
    "kubeclaw_task_budget_refusals_total",
    "Model calls refused because of a task budget, by reason.",
    &["reason"],
);

const REASONS: [&str; 2] = ["exceeded", "unavailable"];

/// Appends the task budget families to a `/metrics` body; the closed-label series exist at 0.
pub fn render(out: &mut String) {
    for r in REASONS {
        REFUSALS.with(&[r]);
    }
    RECORD_FAILURES.render(out);
    REFUSALS.render(out);
}

/// The `budget` and `spent` members of the admin task object and the delegation response: both `null` when neither ceiling is set.
pub fn views(
    budget: store::TaskBudgetValues,
    spent_tokens: i64,
    spent_cost_microusd: i64,
) -> (serde_json::Value, serde_json::Value) {
    if budget.tokens.is_none() && budget.cost_microusd.is_none() {
        return (serde_json::Value::Null, serde_json::Value::Null);
    }
    (
        serde_json::json!({"tokens": budget.tokens, "cost_microusd": budget.cost_microusd}),
        serde_json::json!({"tokens": spent_tokens, "cost_microusd": spent_cost_microusd}),
    )
}

/// Which measure of the ceiling a tree has reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Tokens,
    Cost,
}

/// Why a model call in a budgeted tree may not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Exceeded(Metric),
    /// The root row could not be read, or is gone.
    Unavailable,
}

impl Refusal {
    /// The `reason` label of `kubeclaw_task_budget_refusals_total`.
    pub fn reason(&self) -> &'static str {
        match self {
            Refusal::Exceeded(_) => "exceeded",
            Refusal::Unavailable => "unavailable",
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Exceeded(Metric::Tokens) => {
                f.write_str("task budget reached (tokens); the task can make no more model calls")
            }
            Refusal::Exceeded(Metric::Cost) => {
                f.write_str("task budget reached (cost); the task can make no more model calls")
            }
            Refusal::Unavailable => f.write_str("task budget could not be checked; try again"),
        }
    }
}

/// Counts a refusal; every caller that refuses a model call on a [`Refusal`] calls this once.
pub fn count_refusal(r: &Refusal) {
    REFUSALS.inc(&[r.reason()]);
}

/// The verdict on one read of the root row: an error or a missing row is `Unavailable`; tokens are compared before cost; a NULL
/// member is no ceiling on that measure; spending exactly the ceiling is refused.
fn verdict(read: anyhow::Result<Option<SpendRow>>) -> Result<(), Refusal> {
    let row = match read {
        Ok(Some(row)) => row,
        Ok(None) => return Err(Refusal::Unavailable),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "task budget read failed; the call is refused");
            return Err(Refusal::Unavailable);
        }
    };
    if row.budget_tokens.is_some_and(|b| row.spent_tokens >= b) {
        return Err(Refusal::Exceeded(Metric::Tokens));
    }
    if row
        .budget_cost_microusd
        .is_some_and(|b| row.spent_cost_microusd >= b)
    {
        return Err(Refusal::Exceeded(Metric::Cost));
    }
    Ok(())
}

/// Whether a model call of the tree rooted at `root` may start. One primary-key read; does not count the refusal.
pub async fn check(pool: &PgPool, root: Uuid) -> Result<(), Refusal> {
    verdict(store::read_spend(pool, root).await)
}

/// One call's spend as `(tokens, cost_microusd)`: all four token classes at full weight; an unpriced call adds 0 cost. Never negative.
pub fn spend_of(m: &Measured, cost_microusd: Option<i64>) -> (i64, i64) {
    let s = &m.split;
    let tokens = i64::from(s.uncached_input)
        .saturating_add(i64::from(s.cache_creation))
        .saturating_add(i64::from(s.cache_read))
        .saturating_add(i64::from(s.output));
    (tokens.max(0), cost_microusd.unwrap_or(0).max(0))
}

/// Adds one call's spend to the root row. Never fails the call: an error is logged and counted; a row that is gone is not an error.
pub async fn record_spend(pool: &PgPool, root: Uuid, tokens: i64, cost_microusd: i64) {
    record_spend_with(root, tokens, cost_microusd, |root, tokens, cost| {
        store::add_spend(pool, root, tokens, cost)
    })
    .await
}

/// `record_spend` over a seam for the write.
pub(crate) async fn record_spend_with<F, Fut>(root: Uuid, tokens: i64, cost_microusd: i64, write: F)
where
    F: FnOnce(Uuid, i64, i64) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<u64>>,
{
    if let Err(e) = write(root, tokens.max(0), cost_microusd.max(0)).await {
        RECORD_FAILURES.inc();
        tracing::error!(error = %format!("{e:#}"), %root, "task budget counter write failed; the call's spend is not counted");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Split;

    fn row(bt: Option<i64>, bc: Option<i64>, st: i64, sc: i64) -> anyhow::Result<Option<SpendRow>> {
        Ok(Some(SpendRow {
            budget_tokens: bt,
            budget_cost_microusd: bc,
            spent_tokens: st,
            spent_cost_microusd: sc,
        }))
    }

    #[test]
    fn check_table() {
        use Metric::*;
        use Refusal::Exceeded;
        let cases = [
            (row(None, None, 999, 999), Ok(())),
            (row(Some(100), None, 99, 0), Ok(())),
            (row(Some(100), None, 100, 0), Err(Exceeded(Tokens))),
            (row(Some(100), None, 101, 0), Err(Exceeded(Tokens))),
            (row(None, Some(50), 0, 49), Ok(())),
            (row(None, Some(50), 0, 50), Err(Exceeded(Cost))),
            (row(None, Some(50), 0, 51), Err(Exceeded(Cost))),
            (row(Some(100), Some(50), 100, 50), Err(Exceeded(Tokens))),
            (row(Some(100), Some(50), 10, 50), Err(Exceeded(Cost))),
            (row(Some(100), None, 10, 9_999), Ok(())),
            (row(None, Some(50), 9_999, 10), Ok(())),
        ];
        for (i, (read, want)) in cases.into_iter().enumerate() {
            assert_eq!(verdict(read), want, "case {i}");
        }
    }

    #[test]
    fn texts_are_exact() {
        assert_eq!(
            Refusal::Exceeded(Metric::Tokens).to_string(),
            "task budget reached (tokens); the task can make no more model calls"
        );
        assert_eq!(
            Refusal::Exceeded(Metric::Cost).to_string(),
            "task budget reached (cost); the task can make no more model calls"
        );
        assert_eq!(
            Refusal::Unavailable.to_string(),
            "task budget could not be checked; try again"
        );
    }

    #[test]
    fn a_missing_root_row_is_unavailable() {
        assert_eq!(verdict(Ok(None)), Err(Refusal::Unavailable));
        assert_eq!(
            verdict(Err(anyhow::anyhow!("down"))),
            Err(Refusal::Unavailable)
        );
    }

    #[test]
    fn spend_of_counts_all_four_token_classes_and_zero_for_unpriced() {
        let m = Measured {
            model: "m".into(),
            split: Split {
                uncached_input: 1,
                cache_creation: 20,
                cache_read: 300,
                output: 4000,
            },
        };
        assert_eq!(spend_of(&m, Some(77)), (4321, 77));
        assert_eq!(spend_of(&m, None), (4321, 0));
        assert_eq!(spend_of(&m, Some(-5)), (4321, 0), "never negative");
    }

    #[test]
    fn the_refusal_reasons_are_the_closed_labels() {
        assert_eq!(Refusal::Exceeded(Metric::Cost).reason(), "exceeded");
        assert_eq!(Refusal::Unavailable.reason(), "unavailable");
        let mut out = String::new();
        render(&mut out);
        assert!(
            out.contains("kubeclaw_task_budget_refusals_total{reason=\"exceeded\"} "),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_task_budget_refusals_total{reason=\"unavailable\"} "),
            "{out}"
        );
        assert!(
            out.contains("# TYPE kubeclaw_task_budget_record_failures_total counter"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_failed_counter_write_is_counted_and_a_negative_add_is_clamped() {
        let before = RECORD_FAILURES.get();
        record_spend_with(Uuid::nil(), -3, -4, |_, t, c| async move {
            assert_eq!((t, c), (0, 0));
            Err(anyhow::anyhow!("boom"))
        })
        .await;
        assert_eq!(RECORD_FAILURES.get(), before + 1);
        record_spend_with(Uuid::nil(), 1, 1, |_, _, _| async { Ok(0) }).await;
        assert_eq!(RECORD_FAILURES.get(), before + 1, "no row is not an error");
    }
}
