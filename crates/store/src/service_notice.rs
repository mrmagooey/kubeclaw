//! Pending approve/reject notices for dynamic services (secret backends spec 5.6). The worker lives in the coordinator
//! (`secrets::notice`); this module is the table.
use chrono::{DateTime, Utc};
use crate::Backlog;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoticeOutcome {
    Approved,
    Rejected,
}

impl NoticeOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            NoticeOutcome::Approved => "approved",
            NoticeOutcome::Rejected => "rejected",
        }
    }
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "approved" => Ok(NoticeOutcome::Approved),
            "rejected" => Ok(NoticeOutcome::Rejected),
            other => anyhow::bail!("unknown service notice outcome {other:?}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct PendingNotice {
    pub service_id: Uuid,
    pub outcome: NoticeOutcome,
    pub created_at: DateTime<Utc>,
    /// `now() - created_at` by the DATABASE clock (whole seconds), so the 24 h give-up does not depend on a coordinator's clock.
    pub age_secs: i64,
}

/// Queues (or replaces) the notice for a service: the latest decision wins and the age restarts.
pub async fn enqueue(
    pool: &PgPool,
    service_id: Uuid,
    outcome: NoticeOutcome,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO service_notice (service_id, outcome) VALUES ($1, $2) \
         ON CONFLICT (service_id) DO UPDATE SET outcome = EXCLUDED.outcome, created_at = now()",
    )
    .bind(service_id)
    .bind(outcome.as_str())
    .execute(pool)
    .await?;
    Ok(())
}

const DUE_COLS: &str =
    "n.service_id, n.outcome, n.created_at, EXTRACT(EPOCH FROM (now() - n.created_at))::bigint";

type DueRow = (Uuid, String, DateTime<Utc>, i64);

fn pending(rows: Vec<DueRow>) -> anyhow::Result<Vec<PendingNotice>> {
    rows.into_iter()
        .map(|(service_id, outcome, created_at, age_secs)| {
            Ok(PendingNotice {
                service_id,
                outcome: NoticeOutcome::parse(&outcome)?,
                created_at,
                age_secs,
            })
        })
        .collect()
}

/// Oldest first. A row with an unreadable outcome is an error, never silently skipped or defaulted.
pub async fn due(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<PendingNotice>> {
    let rows: Vec<DueRow> = sqlx::query_as(&format!(
        "SELECT {DUE_COLS} FROM service_notice n ORDER BY n.created_at LIMIT $1"
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    pending(rows)
}

/// The adapters that have a queued notice (the services' origin instances), so the worker can ask which have a live session.
pub async fn origin_instances(pool: &PgPool) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT s.origin_instance FROM service_notice n JOIN service s ON s.id = n.service_id \
         WHERE s.origin_instance IS NOT NULL",
    )
    .fetch_all(pool)
    .await?)
}

/// Oldest first, but only notices the worker can act on: those whose origin instance is in `live`, plus those it must DROP whatever
/// the adapter does (no origin recorded, or older than `max_age_secs`). Notices stuck behind an offline adapter are therefore never
/// selected, so any number of them cannot crowd a healthy adapter's notices out of the batch.
pub async fn due_live(
    pool: &PgPool,
    live: &[String],
    max_age_secs: i64,
    limit: i64,
) -> anyhow::Result<Vec<PendingNotice>> {
    let rows: Vec<DueRow> = sqlx::query_as(&format!(
        "SELECT {DUE_COLS} FROM service_notice n JOIN service s ON s.id = n.service_id \
         WHERE s.origin_instance IS NULL OR s.origin_conversation IS NULL OR s.origin_instance = ANY($1) \
            OR now() - n.created_at > make_interval(secs => $2) \
         ORDER BY n.created_at LIMIT $3"
    ))
    .bind(live)
    .bind(max_age_secs as f64)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    pending(rows)
}

/// Removes the notice; `true` only for the caller that actually removed it (at-most-once sending).
pub async fn claim(pool: &PgPool, service_id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM service_notice WHERE service_id = $1")
        .bind(service_id)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Backlog gauges' read. A delivered notice is DELETED by `claim`, so every row present is undelivered; oldest age from
/// `created_at`. No give-up state (`gave_up` is `None`). The table holds at most one row per pending dynamic service, so the
/// unindexed scan is tiny.
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT count(*), EXTRACT(EPOCH FROM now() - min(created_at))::float8 FROM service_notice",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: None })
}
