//! Retention batches (docs/specs/2026-11-29-v2-retention.md T2-T8). Each function does ONE bounded batch and reports what it did;
//! the coordinator's retention pass loops them. Cutoffs are computed in SQL from `now()`.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;
use uuid::Uuid;

/// Longest a batch waits for a row lock before failing (the class then ends for this pass).
const LOCK_TIMEOUT: &str = "2s";
/// Longest one batch statement may run: generous for 5000 rows with cascades, far below a stuck lock held forever.
const STATEMENT_TIMEOUT: &str = "60s";

/// Starts the transaction one batch runs in, with `lock_timeout` and `statement_timeout` (same pattern as the agent-run completion).
/// A timeout is an `Err` for that class in the pass; the pass's per-class isolation handles it.
pub(crate) async fn begin_batch(pool: &PgPool) -> anyhow::Result<Transaction<'static, Postgres>> {
    let mut tx = pool.begin().await?;
    sqlx::query(&format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'")).execute(&mut *tx).await?;
    sqlx::query(&format!("SET LOCAL statement_timeout = '{STATEMENT_TIMEOUT}'")).execute(&mut *tx).await?;
    Ok(tx)
}

/// What one audit batch did: rows examined (the oldest by id) and rows deleted among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchOutcome {
    pub taken: u64,
    pub deleted: u64,
}

/// Takes the oldest `limit` `authz_audit` rows BY PRIMARY KEY and deletes those among them older than `older_than`.
///
/// The caller stops when `deleted < taken` (a too-new row among them) or `taken < limit` (the end of the table: an empty or
/// drained table is one statement, not the whole batch cap). Ids are assigned in insertion order, so `created_at` follows id
/// closely, but a row can be out of order (a transaction that took its id early and committed late). The rule never deletes a
/// too-new row: a row is deleted only when its OWN `created_at` is older than the cutoff (the DELETE repeats that predicate). A
/// too-new row among the oldest ids makes `deleted < taken`, which ends the pass; an old row behind newer ones is left for a later
/// pass. No index is needed beyond the primary key. No `FOR UPDATE SKIP LOCKED`: audit rows are immutable (never updated, only
/// inserted and pruned), so nothing else holds a row lock on them to wait for; the lock timeout still bounds any wait.
pub async fn prune_audit_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<BatchOutcome> {
    let mut tx = begin_batch(pool).await?;
    let (taken, deleted): (i64, i64) = sqlx::query_as(
        "WITH oldest AS (SELECT id, created_at FROM authz_audit ORDER BY id LIMIT $1), \
              del AS (DELETE FROM authz_audit a USING oldest o \
                      WHERE a.id = o.id AND o.created_at < now() - $2 AND a.created_at < now() - $2 RETURNING a.id) \
         SELECT (SELECT count(*) FROM oldest), (SELECT count(*) FROM del)",
    )
    .bind(limit)
    .bind(older_than)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(BatchOutcome { taken: taken as u64, deleted: deleted as u64 })
}

/// Deletes up to `limit` finished `principal_lifecycle_outbox` rows (delivered or given up) finished more than `older_than` ago,
/// oldest first. The inner WHERE repeats the predicate of `principal_lifecycle_outbox_finished` (migration 0090) so the planner can
/// use it. A pending row is never deleted and never in the window.
pub async fn prune_lifecycle_outbox_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    prune_finished_outbox(pool, "principal_lifecycle_outbox", older_than, limit).await
}

/// The same for `task_event_outbox` (index `task_event_outbox_finished`).
pub async fn prune_task_event_outbox_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    prune_finished_outbox(pool, "task_event_outbox", older_than, limit).await
}

/// Candidates are locked with `FOR UPDATE SKIP LOCKED` (a row another transaction holds is left for the next pass) in index order
/// (`COALESCE(delivered_at, gave_up_at), id`), and the outer DELETE repeats the "finished and old" predicate so a row that changed
/// between the subquery and the delete is not removed.
async fn prune_finished_outbox(pool: &PgPool, table: &'static str, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let r = sqlx::query(&format!(
        "DELETE FROM {table} WHERE id IN ( \
             SELECT id FROM {table} \
             WHERE (delivered_at IS NOT NULL OR gave_up_at IS NOT NULL) \
               AND COALESCE(delivered_at, gave_up_at) < now() - $1 \
             ORDER BY COALESCE(delivered_at, gave_up_at), id LIMIT $2 FOR UPDATE SKIP LOCKED) \
           AND (delivered_at IS NOT NULL OR gave_up_at IS NOT NULL) \
           AND COALESCE(delivered_at, gave_up_at) < now() - $1"
    ))
    .bind(older_than)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(r.rows_affected())
}

/// Clears `result_content` of up to `limit` tasks whose delivery ended `undeliverable` or `refused` more than `older_than` ago
/// and sets `result_pruned_at`. Nothing else changes and the row stays. `result_preview` is kept on purpose: `task_result_shape`
/// (migration 0029) requires it for completed and failed tasks, and it is small. Served by `task_result_retention_idx`.
///
/// Candidates are locked `FOR UPDATE SKIP LOCKED` and the outer UPDATE repeats `result_content IS NOT NULL AND delivery_status IN
/// (...)`: a row a user or conversation erase nulled concurrently never gets `result_pruned_at` (that column means "pruned by
/// retention"), and a row an erase holds is skipped.
pub async fn prune_task_results_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let r = sqlx::query(
        "UPDATE task SET result_content = NULL, result_pruned_at = now() WHERE id IN ( \
             SELECT id FROM task \
             WHERE result_content IS NOT NULL AND delivery_status IN ('undeliverable', 'refused') \
               AND ended_at < now() - $1 \
             ORDER BY ended_at, id LIMIT $2 FOR UPDATE SKIP LOCKED) \
           AND result_content IS NOT NULL AND delivery_status IN ('undeliverable', 'refused')",
    )
    .bind(older_than)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(r.rows_affected())
}

/// A keyset position in `agent_run`: `(created_at, id)` of the last row examined.
pub type RunCursor = (DateTime<Utc>, Uuid);

/// `(examined, deleted, last created_at, last id, conversations of deleted API runs)` of one batch statement.
type RunBatchRow = (i64, i64, Option<DateTime<Utc>>, Option<Uuid>, Option<Vec<Uuid>>, Option<Vec<Uuid>>);

/// What one agent-run batch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunBatch {
    /// Rows in the window (older than the cutoff by `created_at`, after the cursor).
    pub examined: u64,
    pub deleted: u64,
    /// `run:<id>` conversations of the deleted runs that were started through the API (`started_by = 'api'`) and went with them.
    pub conversations_deleted: u64,
    /// Warm sandbox and managed volume rows of those conversations moved to `stopping` / `erasing` (the sweeps delete the pods and PVCs).
    pub warm_stopped: u64,
    pub volumes_erasing: u64,
    /// Run export rows (anchored to the deleted runs, or in the removed API conversations) moved to `erasing`.
    pub exports_erasing: u64,
    /// The cursor of the last row examined; `None` when fewer than `limit` rows were examined (the end of the scan).
    pub next: Option<RunCursor>,
}

/// Examines the next `limit` `agent_run` rows after `cursor` (oldest `created_at` first, over `agent_run_created_idx`) and deletes
/// those in a terminal status with `ended_at` older than `older_than`. The window is bounded by `created_at < now() - older_than`:
/// a deletable run has `created_at <= ended_at < cutoff`, so rows newer than the cutoff are never read and the scan ends at the
/// cutoff instead of re-reading every retained row each pass. Live rows older than the cutoff are examined and skipped, so they
/// never stall the scan. The delete candidates are locked `FOR UPDATE OF r SKIP LOCKED` in a separate CTE (the window itself is
/// not locked, so a skipped row does not shorten it and the cursor still advances) and the DELETE repeats the terminal-status and
/// `ended_at` predicate. The cursor is meant to live for one pass only. The `run:<id>` conversation of a deleted run with
/// `started_by = 'api'` would otherwise stay for good (nothing references it, and the owner's `DELETE` is then a 404), so it is removed in the same
/// transaction (as `conversation::delete_orphan`, which leaves a conversation another run or a running task still uses) with its warm
/// sandbox and managed volume rows marked for the sweeps. Lock order here is run then conversation, the reverse of the conversation erase: a
/// deadlock with a concurrent erase of the same run aborts one side (the erase retries; the pass retries next hour).
pub async fn prune_agent_runs_batch(
    pool: &PgPool,
    older_than: Duration,
    limit: i64,
    cursor: Option<RunCursor>,
) -> anyhow::Result<RunBatch> {
    let (after_at, after_id) = match cursor {
        Some((t, id)) => (Some(t), Some(id)),
        None => (None, None),
    };
    let terminal: Vec<String> = crate::agent_run::TERMINAL_STATUSES.iter().map(|s| s.to_string()).collect();
    let mut tx = begin_batch(pool).await?;
    let (taken, deleted, last_at, last_id, api_conversations, deleted_runs): RunBatchRow = sqlx::query_as(
        "WITH win AS (SELECT id, created_at FROM agent_run \
                      WHERE created_at < now() - $5 \
                        AND ($1::timestamptz IS NULL OR (created_at, id) > ($1::timestamptz, $2::uuid)) \
                      ORDER BY created_at, id LIMIT $3), \
              cand AS (SELECT r.id FROM agent_run r JOIN win w ON w.id = r.id \
                       WHERE r.status = ANY($4) AND r.ended_at < now() - $5 \
                       ORDER BY r.created_at, r.id FOR UPDATE OF r SKIP LOCKED), \
              del AS (DELETE FROM agent_run r USING cand c \
                      WHERE r.id = c.id AND r.status = ANY($4) AND r.ended_at < now() - $5 RETURNING r.id, r.conversation_id, r.started_by), \
              last AS (SELECT created_at, id FROM win ORDER BY created_at DESC, id DESC LIMIT 1) \
         SELECT (SELECT count(*) FROM win), (SELECT count(*) FROM del), \
                (SELECT created_at FROM last), (SELECT id FROM last), \
                (SELECT array_agg(conversation_id) FROM del WHERE started_by = 'api'), \
                (SELECT array_agg(id) FROM del)",
    )
    .bind(after_at)
    .bind(after_id)
    .bind(limit)
    .bind(&terminal)
    .bind(older_than)
    .fetch_one(&mut *tx)
    .await?;
    // The orphaned `run:<id>` conversations go in the SAME transaction as their runs, so a failure strands neither. As `delete_orphan`
    // (a conversation another run or a running task still uses stays), plus what the real conversation erase does for a conversation's
    // warm sandboxes and managed volumes (both are keyed by `conversation_id` without a foreign key, so an API run's exec tools can own
    // them): the rows are moved to `stopping` / `erasing` and the existing sweeps delete the pods and PVCs.
    let (mut conversations_deleted, mut warm_stopped, mut volumes_erasing) = (0, 0, 0);
    let api_conversations = api_conversations.unwrap_or_default();
    for &conversation in &api_conversations {
        let gone = sqlx::query(
            "DELETE FROM conversation c WHERE c.id = $1 AND NOT EXISTS (SELECT 1 FROM agent_run r WHERE r.conversation_id = c.id) \
             AND NOT EXISTS (SELECT 1 FROM task t WHERE t.conversation_id = c.id AND t.status = 'running')",
        )
        .bind(conversation)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if gone == 1 {
            conversations_deleted += 1;
            warm_stopped += crate::warm_sandbox::erase_conversation(&mut tx, conversation).await?.len() as u64;
            volumes_erasing += crate::volume::erase_conversation(&mut tx, conversation).await?.len() as u64;
        }
    }
    // Exports go with their run row and with the API conversations removed above (all that were returned, whether or not another run
    // kept the conversation: an export keyed to a deleted run is the only thing that names it).
    let exports_erasing = crate::run_export::erase_runs(&mut tx, &deleted_runs.unwrap_or_default(), &api_conversations).await?;
    tx.commit().await?;
    let next = if taken < limit { None } else { last_at.zip(last_id) };
    Ok(RunBatch { examined: taken as u64, deleted: deleted as u64, conversations_deleted, warm_stopped, volumes_erasing, exports_erasing, next })
}

/// Deletes up to `limit` `turn` rows that ended more than `older_than` ago (docs/specs/2026-11-30-v2-durable-turns.md T12), oldest
/// first, served by `turn_ended_retention`. An unfinished row is never deleted. Candidates are locked `FOR UPDATE SKIP LOCKED` and
/// the DELETE repeats the predicate. The picked set is a MATERIALIZED CTE so the planner cannot re-run the `LIMIT` per row.
pub async fn prune_turns_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let r = sqlx::query(
        "WITH picked AS MATERIALIZED ( \
             SELECT id FROM turn WHERE state = 'ended' AND ended_at < now() - $1 \
             ORDER BY ended_at, id LIMIT $2 FOR UPDATE SKIP LOCKED) \
         DELETE FROM turn t USING picked p WHERE t.id = p.id AND t.state = 'ended' AND t.ended_at < now() - $1",
    )
    .bind(older_than)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(r.rows_affected())
}

/// Deletes up to `limit` `llm_usage` ledger rows created more than `older_than` ago, oldest first (docs/specs/2026-12-01-v2-usage-budgets.md
/// D23'). Served by `llm_usage_created`.
pub async fn prune_usage_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let n = crate::usage::delete_ledger_batch(&mut tx, older_than, limit).await?;
    tx.commit().await?;
    Ok(n)
}

/// Deletes up to `limit` `llm_usage_daily` rollup rows whose UTC day is before the UTC date of `now() - older_than`, oldest day
/// first (the primary key is day-first). The coordinator keeps `older_than` at least 32 days, so a month's budget is never cut.
pub async fn prune_usage_daily_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let n = crate::usage::delete_daily_batch(&mut tx, older_than, limit).await?;
    tx.commit().await?;
    Ok(n)
}

/// Deletes up to `limit` `egress_event` rows whose `last_seen` is more than `older_than` ago, oldest first (docs/specs/2026-12-09-v2-egress-visibility.md V7).
/// Candidates are locked `FOR UPDATE SKIP LOCKED` and the DELETE repeats the predicate.
pub async fn prune_egress_events_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let r = sqlx::query(
        "WITH picked AS MATERIALIZED ( \
             SELECT id FROM egress_event WHERE last_seen < now() - $1 ORDER BY last_seen, id LIMIT $2 FOR UPDATE SKIP LOCKED) \
         DELETE FROM egress_event e USING picked p WHERE e.id = p.id AND e.last_seen < now() - $1",
    )
    .bind(older_than)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(r.rows_affected())
}

/// Deletes up to `limit` `egress_workload` rows that ended more than `older_than` plus 604,860 s (a token's lifetime and a minute) ago AND that no `egress_event` row still names (by
/// `job_id`, or by `workload` for rows stored before the registration), oldest first. A live row (not ended) is never pruned. The workload row outlives the events it attributes
/// An event is swept on its own `last_seen`, which can be much later than the row's end for a job that keeps
/// retrying, and only then does the row go.
pub async fn prune_egress_workloads_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let mut tx = begin_batch(pool).await?;
    let r = sqlx::query(
        "WITH picked AS MATERIALIZED ( \
             SELECT w.job_id FROM egress_workload w WHERE w.ended_at IS NOT NULL AND w.ended_at < now() - ($1 + interval '604860 seconds') \
               AND NOT EXISTS (SELECT 1 FROM egress_event e WHERE e.job_id = w.job_id OR e.workload = w.job_id::text) \
             ORDER BY w.created_at, w.job_id LIMIT $2 FOR UPDATE OF w SKIP LOCKED) \
         DELETE FROM egress_workload w USING picked p WHERE w.job_id = p.job_id AND w.ended_at IS NOT NULL AND w.ended_at < now() - ($1 + interval '604860 seconds')",
    )
    .bind(older_than)
    .bind(limit)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(r.rows_affected())
}
