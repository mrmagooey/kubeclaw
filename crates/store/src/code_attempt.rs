//! The failed-code limiter of the parked approval fallback as rows (HA-D19). A SLIDING WINDOW, as the former in-memory limiter was:
//! `MAX_FAILURES` failed lookups within `WINDOW_SECS` block the key for `WINDOW_SECS`; failures older than the window do not count.
//! Per (instance, conversation_ref, principal). Time is the database's unless a test passes one.

use chrono::{DateTime, Duration, Utc};
use sqlx::PgPool;
use uuid::Uuid;

pub const MAX_FAILURES: usize = 10;
pub const WINDOW_SECS: i64 = 600;

fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\u{1f}', "\\x")
        .replace('\0', "\\0")
}

/// `code:<instance>\x1f<conversation_ref>\x1f<principal>`. Fields are escaped so none can contain the separator and forge another key.
pub fn code_key(instance: &str, conversation_ref: &str, principal: Uuid) -> String {
    format!(
        "code:{}\u{1f}{}\u{1f}{principal}",
        escape(instance),
        escape(conversation_ref)
    )
}

/// The window arithmetic: drop failures older than the window, append `now`, and on the tenth clear the list and block for the window.
/// Returns the new failures and block.
pub fn code_step(
    failures: &[DateTime<Utc>],
    blocked_until: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> (Vec<DateTime<Utc>>, Option<DateTime<Utc>>) {
    let window = Duration::seconds(WINDOW_SECS);
    let mut kept: Vec<DateTime<Utc>> = failures
        .iter()
        .copied()
        .filter(|t| now - *t < window)
        .collect();
    kept.push(now);
    if kept.len() >= MAX_FAILURES {
        return (Vec::new(), Some(now + window));
    }
    (kept, blocked_until)
}

async fn resolve_now(pool: &PgPool, now: Option<DateTime<Utc>>) -> sqlx::Result<DateTime<Utc>> {
    match now {
        Some(n) => Ok(n),
        None => sqlx::query_scalar("SELECT now()").fetch_one(pool).await,
    }
}

/// Whether lookups of this key are currently refused. An expired block deletes the row.
pub async fn blocked_at(
    pool: &PgPool,
    now: Option<DateTime<Utc>>,
    key: &str,
) -> sqlx::Result<bool> {
    let now = resolve_now(pool, now).await?;
    let until: Option<Option<DateTime<Utc>>> =
        sqlx::query_scalar("SELECT blocked_until FROM code_attempt WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await?;
    match until.flatten() {
        Some(u) if u > now => Ok(true),
        Some(_) => {
            sqlx::query(
                "DELETE FROM code_attempt WHERE key = $1 AND blocked_until IS NOT NULL AND blocked_until <= $2",
            )
            .bind(key)
            .bind(now)
            .execute(pool)
            .await?;
            Ok(false)
        }
        None => Ok(false),
    }
}

/// Records one failed parked lookup in one transaction; the tenth within the window starts the block.
pub async fn record_failure_at(
    pool: &PgPool,
    now: Option<DateTime<Utc>>,
    key: &str,
) -> sqlx::Result<()> {
    let now = resolve_now(pool, now).await?;
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO code_attempt (key, updated_at) VALUES ($1, $2) ON CONFLICT (key) DO NOTHING",
    )
    .bind(key)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    let (failures, blocked): (Vec<DateTime<Utc>>, Option<DateTime<Utc>>) = sqlx::query_as(
        "SELECT failures, blocked_until FROM code_attempt WHERE key = $1 FOR UPDATE",
    )
    .bind(key)
    .fetch_one(&mut *tx)
    .await?;
    let (failures, blocked) = code_step(&failures, blocked, now);
    sqlx::query(
        "UPDATE code_attempt SET failures = $2, blocked_until = $3, updated_at = $4 WHERE key = $1",
    )
    .bind(key)
    .bind(failures)
    .bind(blocked)
    .bind(now)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Deletes rows with no failure in the window and no live block; returns how many.
pub async fn prune_idle(pool: &PgPool) -> sqlx::Result<u64> {
    let r = sqlx::query(
        "DELETE FROM code_attempt WHERE updated_at < now() - make_interval(secs => $1::double precision) \
         AND (blocked_until IS NULL OR blocked_until <= now())",
    )
    .bind(WINDOW_SECS as f64)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}
