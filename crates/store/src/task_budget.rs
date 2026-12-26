//! Task budgets: the spend ceiling on the root of a capability task tree and the counter the usage recorder adds to
//! (docs/specs/2026-12-26-v2-task-budgets.md).

use sqlx::PgPool;
use uuid::Uuid;

/// The largest value either budget column accepts (the table CHECKs pin the same number).
pub const MAX_BUDGET_VALUE: i64 = 1_000_000_000_000;

/// The ceilings of one task; `None` on a measure means no ceiling on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskBudgetValues {
    pub tokens: Option<i64>,
    pub cost_microusd: Option<i64>,
}

/// A root row's ceilings and what the tree has spent so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendRow {
    pub budget_tokens: Option<i64>,
    pub budget_cost_microusd: Option<i64>,
    pub spent_tokens: i64,
    pub spent_cost_microusd: i64,
}

/// One primary-key read; `None` when the row is gone.
pub async fn read_spend(pool: &PgPool, root: Uuid) -> anyhow::Result<Option<SpendRow>> {
    let row: Option<(Option<i64>, Option<i64>, i64, i64)> = sqlx::query_as(
        "SELECT budget_tokens, budget_cost_microusd, spent_tokens, spent_cost_microusd FROM task WHERE id = $1",
    )
    .bind(root)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(budget_tokens, budget_cost_microusd, spent_tokens, spent_cost_microusd)| SpendRow {
            budget_tokens,
            budget_cost_microusd,
            spent_tokens,
            spent_cost_microusd,
        },
    ))
}

/// Adds to the root's counters in one atomic statement. Any `i64` is accepted and a negative one subtracts; the only guard is the
/// column CHECKs, so the caller (the usage recorder) never passes a negative value. Returns the rows affected (0 when the row is gone, which is not an error).
pub async fn add_spend(
    pool: &PgPool,
    root: Uuid,
    tokens: i64,
    cost_microusd: i64,
) -> anyhow::Result<u64> {
    let done = sqlx::query(
        "UPDATE task SET spent_tokens = spent_tokens + $2, spent_cost_microusd = spent_cost_microusd + $3 WHERE id = $1",
    )
    .bind(root)
    .bind(tokens)
    .bind(cost_microusd)
    .execute(pool)
    .await?;
    Ok(done.rows_affected())
}

/// `Some(task)` exactly when that row carries a ceiling (either budget column set); `None` for an unbudgeted or missing row.
pub async fn budget_root_of(pool: &PgPool, task: Uuid) -> anyhow::Result<Option<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM task WHERE id = $1 AND (budget_tokens IS NOT NULL OR budget_cost_microusd IS NOT NULL)",
    )
    .bind(task)
    .fetch_optional(pool)
    .await?)
}

/// One read for a run's task: `(scope task, budget root)`. The scope task is the task's parent, else the task itself; the root is that
/// scope task exactly when it carries a ceiling. `None` when the task is gone.
pub async fn scope_and_budget_root_of(
    pool: &PgPool,
    task: Uuid,
) -> anyhow::Result<Option<(Uuid, Option<Uuid>)>> {
    let row: Option<(Uuid, bool)> = sqlx::query_as(
        "SELECT s.id, (s.budget_tokens IS NOT NULL OR s.budget_cost_microusd IS NOT NULL) \
         FROM task t JOIN task s ON s.id = COALESCE(t.parent_task_id, t.id) WHERE t.id = $1",
    )
    .bind(task)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(scope, budgeted)| (scope, budgeted.then_some(scope))))
}
