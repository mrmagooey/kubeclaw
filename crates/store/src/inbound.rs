//! Inbound dedupe (M2d spec §3/§4, M7, migration
//! `0015_inbound_seen.sql`). An at-least-once channel (Matrix's `/sync`,
//! which can redeliver an event after a reconnect resumes from a stale
//! `since` token) must not start the same turn twice. The gate is one
//! atomic statement, called by the coordinator
//! (`crates/coordinator/src/channel/mod.rs`) after verification succeeds
//! and immediately before a turn starts -- never before, so a
//! rejected/forged delivery can never burn a real key.

use sqlx::{PgExecutor, PgPool};
use std::time::Duration;

/// One atomic gate: `true` = first sighting (proceed); `false` = duplicate
/// (ack and drop). Never call it before verification succeeds (spec §4).
///
/// Implemented as a single `INSERT ... ON CONFLICT DO NOTHING RETURNING`:
/// the primary key `(channel_instance_id, dedupe_key)` does the atomicity
/// work, so there is no check-then-insert window for two concurrent
/// deliveries of the same key to both see "not seen yet".
pub async fn mark_inbound_seen(
    exec: impl PgExecutor<'_>,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> anyhow::Result<bool> {
    Ok(try_mark_inbound_seen(exec, channel_instance_id, dedupe_key).await?)
}

/// [`mark_inbound_seen`] with the raw `sqlx::Error`, for store modules that run it inside their own transaction
/// (`crate::turn::admit_inbound_turn`). The same single statement.
pub(crate) async fn try_mark_inbound_seen(
    exec: impl PgExecutor<'_>,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> Result<bool, sqlx::Error> {
    let inserted: Option<String> = sqlx::query_scalar(
        "INSERT INTO inbound_seen (channel_instance_id, dedupe_key) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING RETURNING dedupe_key",
    )
    .bind(channel_instance_id)
    .bind(dedupe_key)
    .fetch_optional(exec)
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
    exec: impl PgExecutor<'_>,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> anyhow::Result<()> {
    Ok(try_release_inbound_seen(exec, channel_instance_id, dedupe_key).await?)
}

/// [`release_inbound_seen`] with the raw `sqlx::Error` (see [`try_mark_inbound_seen`]).
pub(crate) async fn try_release_inbound_seen(
    exec: impl PgExecutor<'_>,
    channel_instance_id: &str,
    dedupe_key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2")
        .bind(channel_instance_id)
        .bind(dedupe_key)
        .execute(exec)
        .await?;
    Ok(())
}

/// Ceiling on how many rows a single `DELETE` in `prune_inbound_seen`'s
/// batch loop removes at once (fix round 1, quality review). An unbounded
/// `DELETE ... WHERE seen_at < ...` over a potentially huge backlog -- the
/// pruner having been down for a while, or the first prune tick after this
/// feature ships against a table that already has weeks of unpruned rows --
/// would hold one long-running transaction (and a correspondingly long lock
/// and WAL burst) against a table `mark_inbound_seen`/`release_inbound_seen`
/// are on the hot path of every inbound delivery. Not a config knob, for the
/// same reason `coordinator::channel::INBOUND_SEEN_RETENTION` isn't: there's
/// no per-deployment reason to tune it.
const PRUNE_BATCH_SIZE: i64 = 5000;

/// Deletes every `inbound_seen` row older than `older_than`, returning how
/// many rows were removed in total. `inbound_seen` grows without bound
/// otherwise -- this table only needs to remember a dedupe key for as long
/// as a redelivery of it is plausible (see `crate::inbound::mark_inbound_seen`'s
/// doc comment and `coordinator::channel::INBOUND_SEEN_RETENTION`'s, which
/// names the actual retention window and why it's fixed rather than
/// configurable).
///
/// Runs as a loop of `PRUNE_BATCH_SIZE`-row `DELETE`s (fix round 1, quality
/// review) rather than one unbounded statement, so a large backlog is
/// removed as a series of small, short transactions instead of one huge one
/// -- each batch picks its victims via `ctid IN (SELECT ctid ... LIMIT
/// $2)`, the standard Postgres pattern for a bounded `DELETE` (there is no
/// `DELETE ... LIMIT` directly). The loop stops once a batch deletes fewer
/// than `PRUNE_BATCH_SIZE` rows -- that batch necessarily emptied the
/// matching set, so a following query would find nothing left to do.
/// `crates/store/migrations/0016_inbound_seen_seen_at_idx.sql` adds the
/// `seen_at` index this comparison (in both the outer `WHERE` and the
/// `LIMIT` subquery) needs; without it every batch would be a full table
/// scan. `std::time::Duration` binds directly to a Postgres `INTERVAL`
/// (`sqlx::postgres`'s `Type<Postgres> for std::time::Duration`), so
/// `now() - $1` is computed by Postgres itself against its own clock, not
/// the caller's.
pub async fn prune_inbound_seen(pool: &PgPool, older_than: Duration) -> anyhow::Result<u64> {
    let mut total: u64 = 0;
    loop {
        let result = sqlx::query(
            "DELETE FROM inbound_seen WHERE ctid IN (
                 SELECT ctid FROM inbound_seen WHERE seen_at < now() - $1 LIMIT $2
             )",
        )
        .bind(older_than)
        .bind(PRUNE_BATCH_SIZE)
        .execute(pool)
        .await?;
        let deleted = result.rows_affected();
        total += deleted;
        if deleted < PRUNE_BATCH_SIZE as u64 {
            break;
        }
    }
    Ok(total)
}
