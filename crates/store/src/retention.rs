//! Retention batches (docs/specs/2026-11-29-v2-retention.md T2-T8). Each function does ONE bounded batch and reports what it did;
//! the coordinator's retention pass loops them. Cutoffs are computed in SQL from `now()`.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// What one audit batch did: rows examined (the oldest by id) and rows deleted among them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchOutcome {
    pub taken: u64,
    pub deleted: u64,
}

/// Takes the oldest `limit` `authz_audit` rows BY PRIMARY KEY and deletes those among them older than `older_than`.
///
/// The caller stops when `deleted < taken`. Ids are assigned in insertion order, so `created_at` follows id closely, but a row can
/// be out of order (a transaction that took its id early and committed late). The rule never deletes a too-new row: a row is
/// deleted only when its OWN `created_at` is older than the cutoff. A too-new row among the oldest ids makes `deleted < taken`,
/// which ends the pass; an old row behind newer ones is left for a later pass. No index is needed beyond the primary key.
pub async fn prune_audit_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<BatchOutcome> {
    let (taken, deleted): (i64, i64) = sqlx::query_as(
        "WITH oldest AS (SELECT id, created_at FROM authz_audit ORDER BY id LIMIT $1), \
              del AS (DELETE FROM authz_audit a USING oldest o \
                      WHERE a.id = o.id AND o.created_at < now() - $2 RETURNING a.id) \
         SELECT (SELECT count(*) FROM oldest), (SELECT count(*) FROM del)",
    )
    .bind(limit)
    .bind(older_than)
    .fetch_one(pool)
    .await?;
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

async fn prune_finished_outbox(pool: &PgPool, table: &'static str, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let r = sqlx::query(&format!(
        "DELETE FROM {table} WHERE id IN ( \
             SELECT id FROM {table} \
             WHERE (delivered_at IS NOT NULL OR gave_up_at IS NOT NULL) \
               AND COALESCE(delivered_at, gave_up_at) < now() - $1 \
             ORDER BY COALESCE(delivered_at, gave_up_at) LIMIT $2)"
    ))
    .bind(older_than)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// Clears `result_content` of up to `limit` tasks whose delivery ended `undeliverable` or `refused` more than `older_than` ago
/// and sets `result_pruned_at`. Nothing else changes and the row stays. `result_preview` is kept on purpose: `task_result_shape`
/// (migration 0029) requires it for completed and failed tasks, and it is small. Served by `task_result_retention_idx`.
pub async fn prune_task_results_batch(pool: &PgPool, older_than: Duration, limit: i64) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "UPDATE task SET result_content = NULL, result_pruned_at = now() WHERE id IN ( \
             SELECT id FROM task \
             WHERE result_content IS NOT NULL AND delivery_status IN ('undeliverable', 'refused') \
               AND ended_at < now() - $1 \
             ORDER BY ended_at LIMIT $2)",
    )
    .bind(older_than)
    .bind(limit)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// A keyset position in `agent_run`: `(created_at, id)` of the last row examined.
pub type RunCursor = (DateTime<Utc>, Uuid);

/// Examines the next `limit` `agent_run` rows after `cursor` (oldest `created_at` first, over `agent_run_created_idx`) and deletes
/// those in a terminal status with `ended_at` older than `older_than`. Returns the number deleted and the cursor of the last
/// row examined; `None` when fewer than `limit` rows were examined (the end of the table). Live rows are examined and skipped, so
/// they never stall the scan. The cursor is meant to live for one pass only.
pub async fn prune_agent_runs_batch(
    pool: &PgPool,
    older_than: Duration,
    limit: i64,
    cursor: Option<RunCursor>,
) -> anyhow::Result<(u64, Option<RunCursor>)> {
    let (after_at, after_id) = match cursor {
        Some((t, id)) => (Some(t), Some(id)),
        None => (None, None),
    };
    let terminal: Vec<String> = crate::agent_run::TERMINAL_STATUSES.iter().map(|s| s.to_string()).collect();
    let (taken, deleted, last_at, last_id): (i64, i64, Option<DateTime<Utc>>, Option<Uuid>) = sqlx::query_as(
        "WITH win AS (SELECT id, created_at, status, ended_at FROM agent_run \
                      WHERE $1::timestamptz IS NULL OR (created_at, id) > ($1::timestamptz, $2::uuid) \
                      ORDER BY created_at, id LIMIT $3), \
              del AS (DELETE FROM agent_run r USING win w \
                      WHERE r.id = w.id AND w.status = ANY($4) AND w.ended_at < now() - $5 RETURNING r.id), \
              last AS (SELECT created_at, id FROM win ORDER BY created_at DESC, id DESC LIMIT 1) \
         SELECT (SELECT count(*) FROM win), (SELECT count(*) FROM del), \
                (SELECT created_at FROM last), (SELECT id FROM last)",
    )
    .bind(after_at)
    .bind(after_id)
    .bind(limit)
    .bind(&terminal)
    .bind(older_than)
    .fetch_one(pool)
    .await?;
    let next = if taken < limit { None } else { last_at.zip(last_id) };
    Ok((deleted as u64, next))
}
