//! The durable outbox of `kubeclaw.on_task_complete` events (docs/specs/2026-10-28-v2-task-complete-hook.md section 3; a cancelled
//! task too, docs/specs/2026-12-29-v2-task-cancel-events.md).
//! Writers call `enqueue_in_tx` inside THEIR transaction (never a pool), so an event exists iff the transition committed. The
//! coordinator's worker (`task::events`) leases due rows with `lease_due` and records the outcome with the lease-conditional `mark_*`.
//! Same shape as `lifecycle_outbox`, minus the per-(principal, capability) ordering guard (T12).

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::hook_names::HookKind;
use crate::Backlog;

/// Most characters of a result the outbox snapshots (`MODEL_RESULT_MAX_CHARS` in the coordinator is the same number).
pub const RESULT_MAX_CHARS: usize = 16_000;

/// Both reserved spellings (dotted first) a capability may declare to receive a task event.
pub fn hook_names() -> [&'static str; 2] {
    HookKind::OnTaskComplete.spellings()
}

/// The text blocks of an MCP `content` array joined with `\n`, stopping after `max_chars` CHARACTERS; `true` when something was cut.
/// Walks block by block and stops at the limit, so a 16 MiB result is never joined in full. An image, a block without text and an
/// empty text block contribute nothing; the separator counts as one character.
pub fn result_text_of(content: &Value, max_chars: usize) -> (String, bool) {
    let mut out = String::new();
    let Some(blocks) = content.as_array() else {
        return (out, false);
    };
    let mut n = 0usize;
    let mut first = true;
    for b in blocks {
        if b.get("type").and_then(Value::as_str) != Some("text") {
            continue;
        }
        let Some(t) = b.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) else {
            continue;
        };
        if !first {
            if n == max_chars {
                return (out, true);
            }
            out.push('\n');
            n += 1;
        }
        first = false;
        for c in t.chars() {
            if n == max_chars {
                return (out, true);
            }
            out.push(c);
            n += 1;
        }
    }
    (out, false)
}

/// One leased row. `leased_until` is the lease stamp this lease wrote: every `mark_*` must present it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboxRow {
    pub id: i64,
    pub event_id: Uuid,
    pub task_id: Uuid,
    pub principal: Uuid,
    pub capability: String,
    /// Audit only (T6): the payload status is read from the live task row.
    pub status: String,
    pub occurred_at: DateTime<Utc>,
    pub attempts: i32,
    pub leased_until: DateTime<Utc>,
    pub result_text: Option<String>,
    pub result_truncated: Option<bool>,
}

/// Writes one row per `capability_manifest` row declaring either spelling of the hook, all sharing one fresh `event_id`, and returns
/// the row count. `result` is `(text, truncated)` already computed by the caller (`result_text_of`); it is stored only for a row
/// whose capability has `hook_config.<spelling>.include_result` exactly JSON `true` (compared as jsonb, never cast: a seeded
/// `"yes"` must not read as true and a seeded `"soon"` must not abort the caller's transaction). The task must be terminal
/// (`completed`, `failed`, `timed_out` or, since migration 0132, `cancelled`): the `status` CHECK rejects anything else and the error
/// rolls the caller's transaction back. A cancel passes `None`: a cancelled task has no result.
///
/// `event_id` is fresh per call, so `UNIQUE (event_id, capability)` does NOT dedupe repeated calls: callers must call this only from
/// inside the guarded terminal transition of the task (the one that moves the row from non-terminal to terminal exactly once).
/// There is deliberately no `UNIQUE (task_id, capability)`: a duplicate would abort the completion transaction. Contract edges: an
/// unknown `task_id`, or no subscribing capability, is `Ok(0)` with nothing written; the terminal-status check applies only when
/// there is at least one row to insert (a non-terminal task with no subscribers is also `Ok(0)`).
pub async fn enqueue_in_tx(
    conn: &mut PgConnection,
    task_id: Uuid,
    result: Option<(&str, bool)>,
) -> anyhow::Result<u64> {
    let hooks = hook_names();
    let (text, truncated) = match result {
        Some((t, tr)) => (Some(t), Some(tr)),
        None => (None, None),
    };
    let res = sqlx::query(
        "INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at, result_text, result_truncated) \
         SELECT $2, t.id, t.principal, m.name, t.status, t.ended_at, \
                CASE WHEN inc.v THEN $3::text END, CASE WHEN inc.v THEN $4::boolean END \
         FROM task t \
         JOIN capability_manifest m ON m.upstream IS NULL AND m.hooks && $5::text[] \
         CROSS JOIN LATERAL (SELECT \
             COALESCE((m.hook_config -> 'kubeclaw.on_task_complete' -> 'include_result') = 'true'::jsonb, false) \
             OR COALESCE((m.hook_config -> 'kubeclaw/on_task_complete' -> 'include_result') = 'true'::jsonb, false) AS v) inc \
         WHERE t.id = $1 AND t.parent_task_id IS NULL",
    )
    .bind(task_id)
    .bind(Uuid::new_v4())
    .bind(text)
    .bind(truncated)
    .bind(&hooks[..])
    .execute(conn)
    .await?;
    Ok(res.rows_affected())
}

/// Leases up to `batch` due rows for `lease_secs` seconds and returns them in `id` order. A row is due when it is neither
/// delivered nor given up, `next_attempt_at <= now()` and its lease is absent or expired. `FOR UPDATE SKIP LOCKED` makes several
/// coordinator replicas safe. There is NO ordering guard: a stuck row never holds back another task's event (T12).
pub async fn lease_due(pool: &PgPool, batch: i64, lease_secs: i64) -> anyhow::Result<Vec<OutboxRow>> {
    let mut rows: Vec<OutboxRow> = sqlx::query_as(
        "UPDATE task_event_outbox AS t \
         SET leased_until = now() + ($2::bigint * interval '1 second') \
         WHERE t.id IN ( \
             SELECT o.id FROM task_event_outbox o \
             WHERE o.delivered_at IS NULL AND o.gave_up_at IS NULL \
               AND o.next_attempt_at <= now() \
               AND (o.leased_until IS NULL OR o.leased_until < now()) \
             ORDER BY o.id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         RETURNING t.id, t.event_id, t.task_id, t.principal, t.capability, t.status, t.occurred_at, t.attempts, \
                   t.leased_until, t.result_text, t.result_truncated",
    )
    .bind(batch)
    .bind(lease_secs)
    .fetch_all(pool)
    .await?;
    rows.sort_by_key(|r| r.id);
    Ok(rows)
}

/// `true` iff THIS call changed the row: it still carries `lease` and is not already terminal. Nulls the result snapshot.
pub async fn mark_delivered(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE task_event_outbox SET delivered_at = now(), leased_until = NULL, last_error = NULL, \
                result_text = NULL, result_truncated = NULL \
         WHERE id = $1 AND leased_until = $2 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(id)
    .bind(lease)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Records a failed or deferred attempt: `attempts`, the next due time and a short fixed-shape `error`, and releases the lease. The
/// snapshot is kept for the next attempt.
pub async fn mark_retry(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
    attempts: i32,
    next_attempt_at: DateTime<Utc>,
    error: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE task_event_outbox SET attempts = $3, next_attempt_at = $4, last_error = $5, leased_until = NULL \
         WHERE id = $1 AND leased_until = $2 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(id)
    .bind(lease)
    .bind(attempts)
    .bind(next_attempt_at)
    .bind(error)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Terminal: the row is never leased again. `reason` is stored in `last_error`; the snapshot is nulled.
pub async fn mark_gave_up(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE task_event_outbox SET gave_up_at = now(), last_error = $3, leased_until = NULL, \
                result_text = NULL, result_truncated = NULL \
         WHERE id = $1 AND leased_until = $2 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(id)
    .bind(lease)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Deletes the principal's undelivered, un-given-up rows (T11): called inside the principal-erase transaction. Delivered and
/// given-up rows stay (they hold no result text and no user content).
pub async fn delete_undelivered_for_principal(
    conn: &mut PgConnection,
    principal: Uuid,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM task_event_outbox WHERE principal = $1 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(principal)
    .execute(conn)
    .await?;
    Ok(res.rows_affected())
}

/// `true` when the principal's `erased_at` is set, or when there is no such user (nothing to notify about).
pub async fn principal_erased(pool: &PgPool, principal: Uuid) -> anyhow::Result<bool> {
    let erased: Option<bool> =
        sqlx::query_scalar(r#"SELECT erased_at IS NOT NULL FROM "user" WHERE id = $1"#)
            .bind(principal)
            .fetch_optional(pool)
            .await?;
    Ok(erased.unwrap_or(true))
}

/// Backlog gauges' read: pending = neither delivered nor given up (a leased row still counts), the oldest pending age from `occurred_at`,
/// and the given-up count. One statement; the pending subset is served by the `task_event_outbox_pending` partial index. The given-up count is served by the
/// `task_event_outbox_gave_up` partial index (migration 0089; delivered and given-up rows are never pruned).
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest, gave_up): (i64, Option<f64>, i64) = sqlx::query_as(
        "SELECT p.n, p.oldest, (SELECT count(*) FROM task_event_outbox WHERE gave_up_at IS NOT NULL) \
         FROM (SELECT count(*) AS n, EXTRACT(EPOCH FROM now() - min(occurred_at))::float8 AS oldest \
               FROM task_event_outbox WHERE delivered_at IS NULL AND gave_up_at IS NULL) p",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: Some(gave_up) })
}
