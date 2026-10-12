//! Pending approve/reject notices for dynamic services (secret backends spec 5.6). The worker lives in the coordinator
//! (`secrets::notice`); this module is the table.
use chrono::{DateTime, Utc};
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

/// Oldest first. A row with an unreadable outcome is an error, never silently skipped or defaulted.
pub async fn due(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<PendingNotice>> {
    let rows: Vec<(Uuid, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT service_id, outcome, created_at FROM service_notice ORDER BY created_at LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(service_id, outcome, created_at)| {
            Ok(PendingNotice {
                service_id,
                outcome: NoticeOutcome::parse(&outcome)?,
                created_at,
            })
        })
        .collect()
}

/// Removes the notice; `true` only for the caller that actually removed it (at-most-once sending).
pub async fn claim(pool: &PgPool, service_id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM service_notice WHERE service_id = $1")
        .bind(service_id)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() == 1)
}
