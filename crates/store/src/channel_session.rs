//! `channel_session`: which adapter sessions are attached, on which replica (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D15; migration
//! 0117). The CURRENT session of a channel instance is the row of an alive replica with the highest `attach_seq`; an older session stays
//! attached and receives nothing from the outbox. Every liveness test uses the database clock and `coordinator_instance::ALIVE_SQL`.

use crate::coordinator_instance::{ALIVE_SQL, ALIVE_WINDOW_SECS};
use crate::signal::{notify, Channel};
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// The row an attaching replica writes.
#[derive(Debug, Clone)]
pub struct NewSession<'a> {
    pub session_id: Uuid,
    pub channel_instance_id: &'a str,
    pub instance: Uuid,
    pub features: serde_json::Value,
    pub credential_hash: &'a str,
}

/// A stored row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SessionRow {
    pub session_id: Uuid,
    pub channel_instance_id: String,
    pub instance: Uuid,
    pub attach_seq: i64,
    pub features: serde_json::Value,
    pub credential_hash: String,
    pub attached_at: DateTime<Utc>,
}

/// The sessions of alive replicas, joined to their replica row (the liveness columns are unambiguous).
const ALIVE_SESSIONS: &str =
    "channel_session cs JOIN coordinator_instance ci ON ci.id = cs.instance";

/// A scalar subquery of the EFFECTIVE target session of a frame of channel instance `instance` whose origin session is `origin` (SQL
/// expressions, either may be a placeholder): the origin session when its row exists and its replica is alive, else the alive session
/// with the highest `attach_seq`; `select` is what to read from the chosen row (`cs.session_id`, `cs.features`...). NULL with no alive
/// session. One definition for the enqueue's feature test and for the drain's read, so they cannot disagree.
///
/// Liveness is read per statement, so the answer can change between two statements. Two windows follow, both accepted: an `acks` End
/// whose first send is unacknowledged is resent on whatever session is effective at the resend, so while the origin flaps (alive, dead,
/// alive) the same End may be sent on two sessions (at-least-once; the adapter dedupes by turn id); and a turn's Start and End may land
/// on different sessions when its origin goes dead (or comes back) between the two enqueues, the End then falling back to the current
/// session (the ruled fallback: a dead origin must not strand the End).
pub(crate) fn effective_sql(select: &str, instance: &str, origin: &str) -> String {
    format!(
        "(SELECT {select} FROM {ALIVE_SESSIONS} WHERE cs.channel_instance_id = {instance} AND {ALIVE_SQL} \
         ORDER BY (cs.session_id IS NOT DISTINCT FROM {origin}) DESC, cs.attach_seq DESC LIMIT 1)"
    )
}

/// Inserts the session and notifies `kc_session` (`"<attach_seq>:<channel_instance_id>"`) in one transaction; returns the `attach_seq`.
pub async fn register(pool: &PgPool, s: &NewSession<'_>) -> anyhow::Result<i64> {
    let mut tx = pool.begin().await?;
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO channel_session (session_id, channel_instance_id, instance, features, credential_hash) \
         VALUES ($1, $2, $3, $4, $5) RETURNING attach_seq",
    )
    .bind(s.session_id)
    .bind(s.channel_instance_id)
    .bind(s.instance)
    .bind(&s.features)
    .bind(s.credential_hash)
    .fetch_one(&mut *tx)
    .await?;
    notify(
        &mut tx,
        Channel::Session,
        &format!("{seq}:{}", s.channel_instance_id),
    )
    .await?;
    tx.commit().await?;
    Ok(seq)
}

/// Removes the session row and notifies `kc_session` (`"<attach_seq>:<channel_instance_id>"`, as `register` does) so peers recompute
/// the current session at once; `true` iff it existed.
pub async fn unregister(pool: &PgPool, session_id: Uuid) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let gone: Option<(i64, String)> = sqlx::query_as(
        "DELETE FROM channel_session WHERE session_id = $1 RETURNING attach_seq, channel_instance_id",
    )
    .bind(session_id)
    .fetch_optional(&mut *tx)
    .await?;
    let existed = gone.is_some();
    if let Some((seq, instance_id)) = gone {
        notify(&mut tx, Channel::Session, &format!("{seq}:{instance_id}")).await?;
    }
    tx.commit().await?;
    Ok(existed)
}

/// Deletes this replica's own rows whose `session_id` is not in `live` (rows whose delete at session end failed), notifying `kc_session`
/// (`"<attach_seq>:<channel_instance_id>"`) for each in the same transaction; returns what was deleted as `(attach_seq, instance_id)`.
pub async fn delete_own_except(
    pool: &PgPool,
    instance: Uuid,
    live: &[Uuid],
) -> anyhow::Result<Vec<(i64, String)>> {
    let mut tx = pool.begin().await?;
    let gone: Vec<(i64, String)> = sqlx::query_as(
        "DELETE FROM channel_session WHERE instance = $1 AND NOT (session_id = ANY($2)) \
         RETURNING attach_seq, channel_instance_id",
    )
    .bind(instance)
    .bind(live)
    .fetch_all(&mut *tx)
    .await?;
    for (seq, instance_id) in &gone {
        notify(&mut tx, Channel::Session, &format!("{seq}:{instance_id}")).await?;
    }
    tx.commit().await?;
    Ok(gone)
}

/// Whether the session's row still exists (a replica whose row is gone closes its own stream).
pub async fn exists(pool: &PgPool, session_id: Uuid) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM channel_session WHERE session_id = $1)")
            .bind(session_id)
            .fetch_one(pool)
            .await?,
    )
}

/// The current session of the instance: the highest `attach_seq` among sessions of alive replicas.
pub async fn current(pool: &PgPool, instance_id: &str) -> anyhow::Result<Option<SessionRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT cs.session_id, cs.channel_instance_id, cs.instance, cs.attach_seq, cs.features, cs.credential_hash, cs.attached_at \
         FROM {ALIVE_SESSIONS} WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL} \
         ORDER BY cs.attach_seq DESC LIMIT 1"
    ))
    .bind(instance_id)
    .fetch_optional(pool)
    .await?)
}

/// The effective target session of a frame whose origin session is `origin` ([`effective_sql`]): the origin session when it is alive,
/// else the instance's current session. `None` with no alive session.
pub async fn effective(
    pool: &PgPool,
    instance_id: &str,
    origin: Option<Uuid>,
) -> anyhow::Result<Option<SessionRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT cs.session_id, cs.channel_instance_id, cs.instance, cs.attach_seq, cs.features, cs.credential_hash, cs.attached_at \
         FROM {ALIVE_SESSIONS} WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL} \
         ORDER BY (cs.session_id IS NOT DISTINCT FROM $2::uuid) DESC, cs.attach_seq DESC LIMIT 1"
    ))
    .bind(instance_id)
    .bind(origin)
    .fetch_optional(pool)
    .await?)
}

/// The `session_id`s of the instance's sessions whose replica is alive, in `attach_seq` order.
pub async fn alive_ids(pool: &PgPool, instance_id: &str) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT cs.session_id FROM {ALIVE_SESSIONS} WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL} ORDER BY cs.attach_seq"
    ))
    .bind(instance_id)
    .fetch_all(pool)
    .await?)
}

/// The channel instances whose current session is on replica `me`, sorted.
pub async fn current_here(pool: &PgPool, me: Uuid) -> anyhow::Result<Vec<String>> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT channel_instance_id FROM ( \
             SELECT DISTINCT ON (cs.channel_instance_id) cs.channel_instance_id, cs.instance \
             FROM {ALIVE_SESSIONS} WHERE {ALIVE_SQL} \
             ORDER BY cs.channel_instance_id, cs.attach_seq DESC) cur \
         WHERE instance = $1 ORDER BY channel_instance_id"
    ))
    .bind(me)
    .fetch_all(pool)
    .await?)
}

/// Whether any alive replica holds a session of the instance.
pub async fn any_alive(pool: &PgPool, instance_id: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM {ALIVE_SESSIONS} WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL})"
    ))
    .bind(instance_id)
    .fetch_one(pool)
    .await?)
}

/// Whether a session newer than `attach_seq` is held by an alive replica other than `me`.
pub async fn newer_alive_elsewhere(
    pool: &PgPool,
    instance_id: &str,
    attach_seq: i64,
    me: Uuid,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM {ALIVE_SESSIONS} \
         WHERE cs.channel_instance_id = $1 AND cs.attach_seq > $2 AND cs.instance <> $3 AND {ALIVE_SQL})"
    ))
    .bind(instance_id)
    .bind(attach_seq)
    .bind(me)
    .fetch_one(pool)
    .await?)
}

/// The firing rule (HA-D17), one statement on the database clock: the current session is on `me`, or no alive session exists and
/// `due_since` is at least `delay_secs` ago.
pub async fn may_fire(
    pool: &PgPool,
    instance_id: &str,
    me: Uuid,
    due_since: DateTime<Utc>,
    delay_secs: i64,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(&format!(
        "WITH cur AS (SELECT cs.instance FROM {ALIVE_SESSIONS} \
                      WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL} ORDER BY cs.attach_seq DESC LIMIT 1) \
         SELECT CASE WHEN EXISTS (SELECT 1 FROM cur) THEN (SELECT instance FROM cur) = $2 \
                     ELSE $3 <= now() - ($4::bigint * interval '1 second') END"
    ))
    .bind(instance_id)
    .bind(me)
    .bind(due_since)
    .bind(delay_secs)
    .fetch_one(pool)
    .await?)
}

/// Deletes the sessions of replicas that stopped more than `grace_secs` ago or whose heartbeat is older than the alive window plus
/// `grace_secs`; returns how many. Idempotent, safe on every replica.
pub async fn prune_dead(pool: &PgPool, grace_secs: i64) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM channel_session cs USING coordinator_instance ci WHERE ci.id = cs.instance AND ( \
             (ci.stopped_at IS NOT NULL AND ci.stopped_at < now() - ($1::bigint * interval '1 second')) \
             OR ci.last_seen_at < now() - (($1::bigint + $2::bigint) * interval '1 second'))",
    )
    .bind(grace_secs)
    .bind(ALIVE_WINDOW_SECS)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
