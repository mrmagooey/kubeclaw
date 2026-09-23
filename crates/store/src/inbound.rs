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

/// Undoes a `mark_inbound_seen(pool, channel_instance_id, dedupe_key)` that
/// turned out to gate nothing observable: a failure between the gate and
/// the turn starting (e.g. `load_or_create_conversation` erroring) has no
/// side effect for a legitimate redelivery to collide with, so the key
/// must not stay burned (fix round 1, M2d spec §4 step 2's binding rule
/// extended: a delivery this process never actually acted on must not
/// look, to a future delivery of the same key, like one it did).
///
/// The coordinator (`crates/coordinator/src/channel/mod.rs`) must never
/// call this once a turn has started (`sink.bind_turn`/`run_turn`) -- by
/// then tools may have executed and/or the caller already received a
/// reply, so releasing the key would let an automatic redelivery
/// double-execute those side effects. That window is instead an accepted
/// risk (see the coordinator's own comment at the call site).
///
/// A plain `DELETE`, not gated on any prior state: releasing a key that
/// was never marked (or was already released) removes zero rows and is
/// not an error -- the caller always calls this unconditionally whenever
/// it computed a dedupe key at all, regardless of exactly how far
/// `mark_inbound_seen` got.
pub async fn release_inbound_seen(
    pool: &PgPool,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> anyhow::Result<()> {
    sqlx::query("DELETE FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2")
        .bind(channel_instance_id)
        .bind(dedupe_key)
        .execute(pool)
        .await?;
    Ok(())
}
