//! #155: the durable queue of `OutboundEnd` frames for channel instances whose adapter declared `Features.acks`
//! (migration 0049). The coordinator stores an end here before sending it and the adapter's `Ack` removes it. Every ack/fail
//! is scoped to the instance of the session that sent it and is a no-op unless the row is still `pending`.

use chrono::{DateTime, Utc};
use crate::Backlog;
use sqlx::{PgExecutor, PgPool};

/// Column caps for a recorded failure. The coordinator sanitises first; these are a defensive floor.
pub const MAX_FAILURE_CODE_CHARS: usize = 64;
pub const MAX_FAILURE_MESSAGE_CHARS: usize = 512;

/// One pending row. `end_frame` is the proto-encoded `OutboundEnd`.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OutboundRow {
    pub id: i64,
    pub channel_instance_id: String,
    pub turn_id: String,
    pub conversation_ref: String,
    pub end_frame: Vec<u8>,
    pub attempts: i32,
    pub enqueued_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnqueueOutcome {
    /// The end is durable (newly inserted, or already present for this `(instance, turn_id)`).
    Stored,
    /// The conversation `(instance, conversation_ref)` does not exist (never created, or erased): nothing was written.
    NoConversation,
}

const ROW_COLS: &str =
    "id, channel_instance_id, turn_id, conversation_ref, end_frame, attempts, enqueued_at";

/// Drops control characters (Postgres rejects NUL in text) and keeps at most `max` characters.
fn clean(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Stores `end_frame` iff the conversation still exists. Idempotent on `(instance, turn_id)`: a repeat is `Stored` and keeps
/// the first frame. The existence check and the insert are one statement, so an erase cannot slip between them.
pub async fn enqueue(
    db: impl PgExecutor<'_>,
    instance: &str,
    turn_id: &str,
    conversation_ref: &str,
    end_frame: &[u8],
) -> anyhow::Result<EnqueueOutcome> {
    let (exists,): (bool,) = sqlx::query_as(
        "WITH c AS (SELECT 1 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $3 FOR SHARE), \
              ins AS (INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame) \
                      SELECT $1, $2, $3, $4 FROM c \
                      ON CONFLICT (channel_instance_id, turn_id) DO NOTHING RETURNING 1) \
         SELECT EXISTS (SELECT 1 FROM c)",
    )
    .bind(instance)
    .bind(turn_id)
    .bind(conversation_ref)
    .bind(end_frame)
    .fetch_one(db)
    .await?;
    Ok(if exists {
        EnqueueOutcome::Stored
    } else {
        EnqueueOutcome::NoConversation
    })
}

/// Whether `(instance, turn_id)` has a `channel_outbound` row in any state: the turn's End was stored (an acked End is deleted, so a
/// `false` does not prove it was never sent).
pub async fn exists_for_turn(
    db: impl PgExecutor<'_>,
    instance: &str,
    turn_id: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2)",
    )
    .bind(instance)
    .bind(turn_id)
    .fetch_one(db)
    .await?)
}

/// The instance's pending rows in `id` order.
pub async fn pending_for_instance(
    db: impl PgExecutor<'_>,
    instance: &str,
    limit: i64,
) -> anyhow::Result<Vec<OutboundRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ROW_COLS} FROM channel_outbound \
         WHERE channel_instance_id = $1 AND state = 'pending' ORDER BY id LIMIT $2"
    ))
    .bind(instance)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Records a send: `attempts + 1` and `next_resend_at = now + min(30 s << min(attempts, 7), 1 h)` (attempts before this
/// send). `true` iff the row was pending.
pub async fn mark_sent(db: impl PgExecutor<'_>, id: i64) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE channel_outbound SET attempts = attempts + 1, \
             next_resend_at = now() + LEAST(30 * (1 << LEAST(attempts, 7)), 3600) * interval '1 second' \
         WHERE id = $1 AND state = 'pending'",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// `mark_sent` addressed by `(instance, turn_id)`, for a live send that has no row id. `true` iff THIS instance's row was
/// still pending (a racing ack that already deleted it makes this a no-op).
pub async fn mark_sent_by_turn(
    db: impl PgExecutor<'_>,
    instance: &str,
    turn_id: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE channel_outbound SET attempts = attempts + 1, \
             next_resend_at = now() + LEAST(30 * (1 << LEAST(attempts, 7)), 3600) * interval '1 second' \
         WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending'",
    )
    .bind(instance)
    .bind(turn_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The adapter rendered the end: delete the row (no reply text is kept). `true` iff THIS instance's pending row existed.
pub async fn ack(db: impl PgExecutor<'_>, instance: &str, turn_id: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "DELETE FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending'",
    )
    .bind(instance)
    .bind(turn_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The adapter reported a terminal rendering failure: `state = 'failed'`, frame nulled, code and message recorded
/// (truncated to 64 / 512 characters). `true` iff THIS instance's pending row existed.
pub async fn fail(
    db: impl PgExecutor<'_>,
    instance: &str,
    turn_id: &str,
    code: &str,
    message: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE channel_outbound SET state = 'failed', end_frame = NULL, done_at = now(), \
             failure_code = $3, failure_message = $4 \
         WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending'",
    )
    .bind(instance)
    .bind(turn_id)
    .bind(clean(code, MAX_FAILURE_CODE_CHARS))
    .bind(clean(message, MAX_FAILURE_MESSAGE_CHARS))
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Marks all of the instance's pending rows `expired` (frame nulled); returns how many.
pub async fn expire_instance(db: impl PgExecutor<'_>, instance: &str) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "UPDATE channel_outbound SET state = 'expired', end_frame = NULL, done_at = now() \
         WHERE channel_instance_id = $1 AND state = 'pending'",
    )
    .bind(instance)
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}

/// Expires pending rows enqueued more than `age` ago; returns `(instance, turn_id)` of each for logging.
pub async fn expire_older_than(
    db: impl PgExecutor<'_>,
    age: chrono::Duration,
) -> anyhow::Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(
        "UPDATE channel_outbound SET state = 'expired', end_frame = NULL, done_at = now() \
         WHERE state = 'pending' AND enqueued_at < now() - ($1::bigint * interval '1 second') \
         RETURNING channel_instance_id, turn_id",
    )
    .bind(age.num_seconds())
    .fetch_all(db)
    .await?)
}

/// Deletes `failed`/`expired` rows finished more than `age` ago; returns how many.
pub async fn prune_done_older_than(
    db: impl PgExecutor<'_>,
    age: chrono::Duration,
) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM channel_outbound \
         WHERE state <> 'pending' AND done_at < now() - ($1::bigint * interval '1 second')",
    )
    .bind(age.num_seconds())
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}

/// Pending rows whose `next_resend_at <= now`, ordered by instance then `id`. A never-sent row is due at once (the column
/// defaults to the insert time).
pub async fn due_resends(
    db: impl PgExecutor<'_>,
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<OutboundRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ROW_COLS} FROM channel_outbound \
         WHERE state = 'pending' AND next_resend_at <= $1 ORDER BY channel_instance_id, id LIMIT $2"
    ))
    .bind(now)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// `due_resends` limited to `instances` (the ones with a live `acks` session), so an offline instance's rows can never
/// fill the batch and starve the others. Ordered by instance then `id`.
pub async fn due_resends_for(
    db: impl PgExecutor<'_>,
    instances: &[String],
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<OutboundRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {ROW_COLS} FROM channel_outbound \
         WHERE state = 'pending' AND next_resend_at <= $1 AND channel_instance_id = ANY($2) \
         ORDER BY channel_instance_id, id LIMIT $3"
    ))
    .bind(now)
    .bind(instances)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Backlog gauges' read: pending = `state = 'pending'` (awaiting the adapter's ack; the ack deletes the row), oldest age from
/// `enqueued_at`, and gave_up = the retained `failed`/`expired` rows (pruned by `prune_done_older_than`, so bounded). One
/// statement; the pending subset is served by `channel_outbound_pending_idx`, the rest by `channel_outbound_done_idx`.
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest, gave_up): (i64, Option<f64>, i64) = sqlx::query_as(
        "SELECT p.n, p.oldest, (SELECT count(*) FROM channel_outbound WHERE state <> 'pending') \
         FROM (SELECT count(*) AS n, EXTRACT(EPOCH FROM now() - min(enqueued_at))::float8 AS oldest \
               FROM channel_outbound WHERE state = 'pending') p",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: Some(gave_up) })
}
