//! Connection-level statements with no table: the readiness ping and the database clock.

use sqlx::PgExecutor;

/// `SELECT 1`: succeeds iff the executor can run a statement. Returns the raw `sqlx::Error` so a caller can report it
/// as the driver phrased it.
pub async fn ping(executor: impl PgExecutor<'_>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(executor).await?;
    Ok(())
}

/// Postgres's own `now()` (the transaction start time).
pub async fn now(executor: impl PgExecutor<'_>) -> anyhow::Result<chrono::DateTime<chrono::Utc>> {
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT now()")
        .fetch_one(executor)
        .await?;
    Ok(now)
}
