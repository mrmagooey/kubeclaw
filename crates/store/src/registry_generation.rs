//! The registry generation (HA-D8, HA-D20): one counter every registry write bumps in its own transaction, so any replica can tell
//! by one cheap read that a manifest, capability, channel or instance changed and drop its caches. `bump` also sends `NOTIFY kc_registry`
//! with the new value; the notification is delivered on commit, so a listener never hears of a write that rolled back.

use sqlx::{PgConnection, PgExecutor};

/// The `NOTIFY` channel carrying the new generation as text.
pub const CHANNEL: &str = crate::signal::Channel::Registry.name();

/// Increment the generation and notify. Call it on the writer's own transaction connection, last before commit.
pub async fn bump(conn: &mut PgConnection) -> sqlx::Result<i64> {
    let value: i64 = sqlx::query_scalar(
        "UPDATE registry_generation SET value = value + 1 WHERE id = 1 RETURNING value",
    )
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query("SELECT pg_notify($1, $2::text)")
        .bind(CHANNEL)
        .bind(value.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(value)
}

/// The committed generation.
pub async fn current(db: impl PgExecutor<'_>) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT value FROM registry_generation WHERE id = 1")
        .fetch_one(db)
        .await
}
