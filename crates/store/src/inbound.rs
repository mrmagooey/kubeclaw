//! Inbound dedupe (M2d spec §3/§4, M7, migration
//! `0015_inbound_seen.sql`). An at-least-once channel (Matrix's `/sync`,
//! which can redeliver an event after a reconnect resumes from a stale
//! `since` token) must not start the same turn twice. The gate is one
//! atomic statement, called by the coordinator
//! (`crates/coordinator/src/channel/mod.rs`) after verification succeeds
//! and immediately before a turn starts -- never before, so a
//! rejected/forged delivery can never burn a real key.

use sqlx::PgPool;

/// One atomic gate: `true` = first sighting (proceed); `false` = duplicate
/// (ack and drop). Never call it before verification succeeds (spec §4).
///
/// Implemented as a single `INSERT ... ON CONFLICT DO NOTHING RETURNING`:
/// the primary key `(channel_instance_id, dedupe_key)` does the atomicity
/// work, so there is no check-then-insert window for two concurrent
/// deliveries of the same key to both see "not seen yet".
pub async fn mark_inbound_seen(
    pool: &PgPool,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> anyhow::Result<bool> {
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO inbound_seen (channel_instance_id, dedupe_key) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING RETURNING dedupe_key",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .fetch_optional(pool)
    .await?;
    Ok(inserted.is_some())
}
