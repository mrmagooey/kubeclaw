//! Forgejo #99: the durable outbox of principal-lifecycle events (`disabled`, `enabled`, `erased`).
//! Writers call `enqueue_in_tx` inside THEIR transaction (never a pool), so an event exists iff the transition committed. The
//! coordinator's worker leases due rows with `lease_due` and records the outcome with the lease-conditional `mark_*`.

use chrono::{DateTime, Utc};
use crate::Backlog;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The event strings of the outbox `event` column, in `LifecycleEvent` order. The coordinator pins its enum to this list.
pub const EVENTS: [&str; 3] = ["disabled", "enabled", "erased"];

/// Both reserved spellings (dotted first) a capability may declare to receive `event`; `None` for an unknown event.
pub fn hook_names(event: &str) -> Option<[&'static str; 2]> {
    crate::hook_names::HookKind::for_lifecycle_event(event).map(|k| k.spellings())
}

/// One leased outbox row. `leased_until` is the lease stamp this lease wrote: every `mark_*` must present it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboxRow {
    pub id: i64,
    pub event_id: Uuid,
    pub principal: Uuid,
    pub event: String,
    pub capability: String,
    pub occurred_at: DateTime<Utc>,
    pub attempts: i32,
    pub leased_until: DateTime<Utc>,
}

/// Writes one row per `capability_manifest` row declaring the event's hook in either spelling, all sharing one fresh `event_id`, and returns the
/// row count. `occurred_at` is the transition instant the caller stamped (`status_changed_at` / `erased_at`). Runs on the caller's
/// connection so it commits or rolls back with the state change.
pub async fn enqueue_in_tx(
    conn: &mut PgConnection,
    principal: Uuid,
    event: &str,
    occurred_at: DateTime<Utc>,
) -> anyhow::Result<u64> {
    let hooks =
        hook_names(event).ok_or_else(|| anyhow::anyhow!("unknown lifecycle event {event:?}"))?;
    let res = sqlx::query(
        "INSERT INTO principal_lifecycle_outbox (event_id, principal, event, capability, occurred_at) \
         SELECT $1, $2, $3, name, $4 FROM capability_manifest WHERE upstream IS NULL AND hooks && $5::text[]",
    )
    .bind(Uuid::new_v4())
    .bind(principal)
    .bind(event)
    .bind(occurred_at)
    .bind(&hooks[..])
    .execute(conn)
    .await?;
    Ok(res.rows_affected())
}

/// Leases up to `batch` due rows for `lease_secs` seconds and returns them in `id` order. A row is due when it is neither
/// delivered nor given up, `next_attempt_at <= now()`, its lease is absent or expired, and no EARLIER undelivered,
/// un-given-up row exists for the same (principal, capability): that keeps `enabled` behind the `disabled` it follows, even
/// while that one is retrying. `FOR UPDATE SKIP LOCKED` makes several coordinator replicas safe.
pub async fn lease_due(
    pool: &PgPool,
    batch: i64,
    lease_secs: i64,
) -> anyhow::Result<Vec<OutboxRow>> {
    let mut rows: Vec<OutboxRow> = sqlx::query_as(
        "UPDATE principal_lifecycle_outbox AS t \
         SET leased_until = now() + ($2::bigint * interval '1 second') \
         WHERE t.id IN ( \
             SELECT o.id FROM principal_lifecycle_outbox o \
             WHERE o.delivered_at IS NULL AND o.gave_up_at IS NULL \
               AND o.next_attempt_at <= now() \
               AND (o.leased_until IS NULL OR o.leased_until < now()) \
               AND NOT EXISTS ( \
                   SELECT 1 FROM principal_lifecycle_outbox p \
                   WHERE p.principal = o.principal AND p.capability = o.capability AND p.id < o.id \
                     AND p.delivered_at IS NULL AND p.gave_up_at IS NULL) \
             ORDER BY o.id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         RETURNING t.id, t.event_id, t.principal, t.event, t.capability, t.occurred_at, t.attempts, t.leased_until",
    )
    .bind(batch)
    .bind(lease_secs)
    .fetch_all(pool)
    .await?;
    rows.sort_by_key(|r| r.id);
    Ok(rows)
}

/// `true` iff THIS call changed the row: the row still carries `lease` and is not already terminal. A worker whose lease
/// expired (so the row was leased again, or finished, by someone else) gets `false` and must drop its result.
pub async fn mark_delivered(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE principal_lifecycle_outbox SET delivered_at = now(), leased_until = NULL, last_error = NULL \
         WHERE id = $1 AND leased_until = $2 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(id)
    .bind(lease)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Records a failed attempt: `attempts`, the next due time and a short fixed-shape `error`, and releases the lease.
pub async fn mark_retry(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
    attempts: i32,
    next_attempt_at: DateTime<Utc>,
    error: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE principal_lifecycle_outbox SET attempts = $3, next_attempt_at = $4, last_error = $5, leased_until = NULL \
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

/// Terminal: the row is never leased again. `reason` is stored in `last_error`.
pub async fn mark_gave_up(
    pool: impl sqlx::PgExecutor<'_>,
    id: i64,
    lease: DateTime<Utc>,
    reason: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE principal_lifecycle_outbox SET gave_up_at = now(), last_error = $3, leased_until = NULL \
         WHERE id = $1 AND leased_until = $2 AND delivered_at IS NULL AND gave_up_at IS NULL",
    )
    .bind(id)
    .bind(lease)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Backlog gauges' read: pending = neither delivered nor given up (a leased row still counts), the oldest pending age from `occurred_at`,
/// and the given-up count. One statement; the pending subset is served by the `principal_lifecycle_outbox_pending` partial index. The given-up count is served by the
/// `principal_lifecycle_outbox_gave_up` partial index (migration 0089; delivered and given-up rows are never pruned).
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest, gave_up): (i64, Option<f64>, i64) = sqlx::query_as(
        "SELECT p.n, p.oldest, (SELECT count(*) FROM principal_lifecycle_outbox WHERE gave_up_at IS NOT NULL) \
         FROM (SELECT count(*) AS n, EXTRACT(EPOCH FROM now() - min(occurred_at))::float8 AS oldest \
               FROM principal_lifecycle_outbox WHERE delivered_at IS NULL AND gave_up_at IS NULL) p",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: Some(gave_up) })
}
