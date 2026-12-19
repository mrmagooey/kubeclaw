//! The ordered approval event log (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D13, migration 0116). Rows are written only by the
//! deferred constraint triggers on `approval_request`; this module reads and prunes them. Ids are taken at COMMIT under one advisory lock,
//! so id order equals commit order: a reader that saw id N+1 has seen every committed id below it.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// Rows removed per `DELETE` in [`prune_older_than`].
const PRUNE_BATCH_SIZE: i64 = 5000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// The request row was inserted (`pending`).
    Created,
    /// The request row left `pending`.
    Resolved,
}

/// One event: the transition and the three payload fields, never row content (the stream renders the current row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    pub id: i64,
    pub approval_id: Uuid,
    pub kind: EventKind,
    pub principal: Uuid,
    pub state: String,
    pub resolution: Option<String>,
    pub decided_at: Option<DateTime<Utc>>,
}

/// Events with `id > after` in ascending id order, at most `limit`; `principals` limits them to those principals (`None` reads all).
pub async fn read_after(
    pool: &PgPool,
    after: i64,
    principals: Option<&[Uuid]>,
    limit: i64,
) -> anyhow::Result<Vec<EventRow>> {
    let rows = sqlx::query(
        "SELECT id, approval_id, kind, principal, payload->>'state' AS state, payload->>'resolution' AS resolution, \
                (payload->>'decided_at')::timestamptz AS decided_at \
         FROM approval_event WHERE id > $1 AND ($2::uuid[] IS NULL OR principal = ANY($2)) ORDER BY id LIMIT $3",
    )
    .bind(after)
    .bind(principals)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|r| {
            let kind: String = r.try_get("kind")?;
            Ok(EventRow {
                id: r.try_get("id")?,
                approval_id: r.try_get("approval_id")?,
                kind: match kind.as_str() {
                    "created" => EventKind::Created,
                    "resolved" => EventKind::Resolved,
                    other => anyhow::bail!("unknown approval_event kind {other:?}"),
                },
                principal: r.try_get("principal")?,
                state: r.try_get::<Option<String>, _>("state")?.unwrap_or_default(),
                resolution: r.try_get("resolution")?,
                decided_at: r.try_get("decided_at")?,
            })
        })
        .collect()
}

/// The last id the sequence assigned (`0` when it was never called), so it survives a prune that empties the table.
///
/// Read inside a short transaction that first takes the global event lock: a committer that has called `nextval` holds that lock until
/// its commit, so the id returned here is always visible. Callers must read `head` BEFORE their row snapshot, so any event after the
/// snapshot has an id above it.
pub async fn head(pool: &PgPool) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('approval_event', 0))")
        .execute(&mut *tx)
        .await?;
    let id = sqlx::query_scalar(
        "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM approval_event_id_seq",
    )
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

/// The oldest id held WITHIN `age` and the newest id held (`None` when no event is that recent).
///
/// The pruner keeps the events of a request still `pending` however old, so the plain minimum can be an old kept event with newer ones
/// pruned after it; a resume from before the prune must not pass the bounds check, so the low bound counts only events of the last `age`
/// (the ones the pruner never removes).
pub async fn bounds(pool: &PgPool, age: Duration) -> anyhow::Result<Option<(i64, i64)>> {
    // Two statements: one aggregate with a FILTER scans the whole table, while `max(id)` alone is a descent of the primary key and
    // the `WHERE` on `created_at` lets the planner use `approval_event_created_idx` (migration 0116) for the low bound.
    let lo: Option<i64> =
        sqlx::query_scalar("SELECT min(id) FROM approval_event WHERE created_at >= now() - $1")
            .bind(age)
            .fetch_one(pool)
            .await?;
    let hi: Option<i64> = sqlx::query_scalar("SELECT max(id) FROM approval_event")
        .fetch_one(pool)
        .await?;
    Ok(lo.zip(hi))
}

/// Deletes events older than `age` in batches, keeping those of a request still `pending`. Returns how many.
pub async fn prune_older_than(pool: &PgPool, age: Duration) -> anyhow::Result<u64> {
    let mut total: u64 = 0;
    loop {
        let deleted = sqlx::query(
            "DELETE FROM approval_event WHERE id IN ( \
                 SELECT e.id FROM approval_event e WHERE e.created_at < now() - $1 \
                   AND NOT EXISTS (SELECT 1 FROM approval_request a WHERE a.id = e.approval_id AND a.state = 'pending') \
                 ORDER BY e.id LIMIT $2)",
        )
        .bind(age)
        .bind(PRUNE_BATCH_SIZE)
        .execute(pool)
        .await?
        .rows_affected();
        total += deleted;
        if deleted < PRUNE_BATCH_SIZE as u64 {
            break;
        }
    }
    Ok(total)
}
