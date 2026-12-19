//! The instance's outbox (migration 0117 widened it to every frame kind; the acks functions below serve `end` rows only).
//! #155: the durable queue of `OutboundEnd` frames for channel instances whose adapter declared `Features.acks`
//! (migration 0049). The coordinator stores an end here before sending it and the adapter's `Ack` removes it. Every ack/fail
//! is scoped to the instance of the session that sent it and is a no-op unless the row is still `pending`.

use chrono::{DateTime, Utc};
use crate::Backlog;
use crate::channel_session::effective_sql;
use crate::coordinator_instance::ALIVE_SQL;
use crate::signal::{notify, Channel};
use sqlx::{PgConnection, PgExecutor, PgPool};
use uuid::Uuid;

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
                      ON CONFLICT (channel_instance_id, turn_id, kind, seq) DO NOTHING RETURNING 1) \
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
        "SELECT EXISTS (SELECT 1 FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2 AND kind = 'end')",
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
         WHERE channel_instance_id = $1 AND state = 'pending' AND kind = 'end' AND redeliver ORDER BY id LIMIT $2"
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
        "UPDATE channel_outbound SET attempts = attempts + 1, sent_at = COALESCE(sent_at, now()), \
             next_resend_at = now() + LEAST(30 * (1 << LEAST(attempts, 7)), 3600) * interval '1 second' \
         WHERE id = $1 AND state = 'pending' AND kind = 'end'",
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
        "UPDATE channel_outbound SET attempts = attempts + 1, sent_at = COALESCE(sent_at, now()), \
             next_resend_at = now() + LEAST(30 * (1 << LEAST(attempts, 7)), 3600) * interval '1 second' \
         WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending' AND kind = 'end'",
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
        "DELETE FROM channel_outbound WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending' AND kind = 'end'",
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
         WHERE channel_instance_id = $1 AND turn_id = $2 AND state = 'pending' AND kind = 'end'",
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
         WHERE channel_instance_id = $1 AND state = 'pending' AND kind = 'end'",
    )
    .bind(instance)
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}

/// Expires pending rows of every kind enqueued more than `age` ago; returns `(instance, turn_id, kind)` of each for logging and counting
/// (an expired Start or approval frame is not an expired End).
pub async fn expire_older_than(
    db: impl PgExecutor<'_>,
    age: chrono::Duration,
) -> anyhow::Result<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "UPDATE channel_outbound SET state = 'expired', end_frame = NULL, done_at = now() \
         WHERE state = 'pending' AND enqueued_at < now() - ($1::bigint * interval '1 second') \
         RETURNING channel_instance_id, turn_id, kind",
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
         WHERE state = 'pending' AND kind = 'end' AND redeliver AND next_resend_at <= $1 \
         ORDER BY channel_instance_id, id LIMIT $2"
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
         WHERE state = 'pending' AND kind = 'end' AND redeliver AND next_resend_at <= $1 AND channel_instance_id = ANY($2) \
         ORDER BY channel_instance_id, id LIMIT $3"
    ))
    .bind(now)
    .bind(instances)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// One sent-and-unacked End due for a resend, with the session it is to be resent on.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ResendRow {
    pub id: i64,
    pub channel_instance_id: String,
    pub turn_id: String,
    pub end_frame: Vec<u8>,
    /// The row's effective target session ([`crate::channel_session::effective_sql`]).
    pub target: Uuid,
}

/// The resend pass of an active replica: `redeliver` End rows that WERE sent (`sent_at IS NOT NULL`), are still pending (unacked) and
/// are due at `now`, whose effective target session is one of `sessions` (the sessions this replica holds), ordered by instance then
/// `id`. A never-sent row is the drain's, never this pass's, so the two can not send one row twice; the drain's `mark_sent` pushes
/// `next_resend_at` out, which keeps a just-sent row off this list.
pub async fn due_sent_resends_to(
    db: impl PgExecutor<'_>,
    sessions: &[Uuid],
    now: DateTime<Utc>,
    limit: i64,
) -> anyhow::Result<Vec<ResendRow>> {
    let target = effective_sql("cs.session_id", "o.channel_instance_id", "o.origin_session");
    Ok(sqlx::query_as(&format!(
        "SELECT r.id, r.channel_instance_id, r.turn_id, r.end_frame, r.target FROM ( \
             SELECT o.id, o.channel_instance_id, o.turn_id, o.end_frame, {target} AS target FROM channel_outbound o \
             WHERE o.state = 'pending' AND o.kind = 'end' AND o.redeliver AND o.sent_at IS NOT NULL AND o.next_resend_at <= $1) r \
         WHERE r.target = ANY($2) ORDER BY r.channel_instance_id, r.id LIMIT $3"
    ))
    .bind(now)
    .bind(sessions)
    .bind(limit)
    .fetch_all(db)
    .await?)
}

/// Backlog gauges' read: pending = `state = 'pending'` (awaiting the adapter's ack; the ack deletes the row), oldest age from
/// `enqueued_at`, and gave_up = the retained `failed`/`expired` rows (pruned by `prune_done_older_than`, so bounded). One
/// statement; the pending subset is served by `channel_outbound_pending_idx`, the rest by `channel_outbound_done_idx`.
pub async fn backlog(pool: &PgPool) -> anyhow::Result<Backlog> {
    let (pending, oldest, gave_up): (i64, Option<f64>, i64) = sqlx::query_as(
        "SELECT p.n, p.oldest, (SELECT count(*) FROM channel_outbound WHERE state IN ('failed', 'expired') AND kind = 'end') \
         FROM (SELECT count(*) AS n, EXTRACT(EPOCH FROM now() - min(enqueued_at))::float8 AS oldest \
               FROM channel_outbound WHERE state = 'pending' AND kind = 'end') p",
    )
    .fetch_one(pool)
    .await?;
    Ok(Backlog { pending, oldest_age_secs: oldest, gave_up: Some(gave_up) })
}

/// The pending frames of one non-`end` kind that were never sent (the backlog gauges only see `end` rows).
#[derive(Debug, Clone, PartialEq)]
pub struct WaitingKind {
    pub kind: String,
    pub waiting: i64,
    pub oldest_age_secs: Option<f64>,
}

/// Count and oldest age of the pending, never-sent frames per kind other than `end` (starts, approval requests and resolutions,
/// redactions): kinds with no waiting row are absent. One statement.
pub async fn waiting_frames(pool: &PgPool) -> anyhow::Result<Vec<WaitingKind>> {
    let rows: Vec<(String, i64, Option<f64>)> = sqlx::query_as(
        "SELECT kind, count(*), EXTRACT(EPOCH FROM now() - min(enqueued_at))::float8 FROM channel_outbound \
         WHERE state = 'pending' AND sent_at IS NULL AND kind <> 'end' GROUP BY kind ORDER BY kind",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(kind, waiting, oldest_age_secs)| WaitingKind {
            kind,
            waiting,
            oldest_age_secs,
        })
        .collect())
}

/// The most unsent `redeliver = false` rows an instance may have waiting; an insert past it expires the oldest.
pub const MAX_WAITING_PER_INSTANCE: i64 = 256;

/// The kind of an outbox row (migration 0117). Only `End` rows are `redeliver` (at-least-once, kept until acked).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Start,
    End,
    ApprovalRequest,
    ApprovalResolved,
    Redact,
}

impl FrameKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FrameKind::Start => "start",
            FrameKind::End => "end",
            FrameKind::ApprovalRequest => "approval_request",
            FrameKind::ApprovalResolved => "approval_resolved",
            FrameKind::Redact => "redact",
        }
    }

    pub fn parse(s: &str) -> Option<FrameKind> {
        [
            FrameKind::Start,
            FrameKind::End,
            FrameKind::ApprovalRequest,
            FrameKind::ApprovalResolved,
            FrameKind::Redact,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }

    /// The approval kinds repeat within a turn, so they take `max(seq) + 1`; the others are `seq 0` and idempotent.
    fn numbered(self) -> bool {
        matches!(self, FrameKind::ApprovalRequest | FrameKind::ApprovalResolved)
    }
}

/// A frame to store. `frame` is the proto-encoded frame of `kind`.
#[derive(Debug, Clone)]
pub struct NewFrame<'a> {
    pub instance: &'a str,
    pub turn_id: &'a str,
    pub kind: FrameKind,
    pub conversation_ref: &'a str,
    pub frame: &'a [u8],
    pub redeliver: bool,
    /// Store nothing unless a session of an alive replica exists (decided in the insert statement).
    pub require_session: bool,
    /// Store nothing unless the frame's EFFECTIVE target session (the origin session while alive, else the highest `attach_seq`) declared
    /// `approvals` (a stored feature, decision 12); the answer is `NoSession`. Decided in the same statement as the insert, so no later
    /// switch of the target can slip in.
    pub require_approvals: bool,
    /// The `channel_session.session_id` the frame's turn arrived on (migration 0118), `None` for unsolicited work and for an unpinned turn.
    /// The frame is delivered on that session while its replica is alive, else on the instance's current session.
    pub origin_session: Option<Uuid>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueued {
    Stored { id: i64 },
    /// A row for `(instance, turn_id, kind, 0)` already exists (also after its ack: the tombstone stays).
    Existing,
    NoConversation,
    NoSession,
}

/// Stores a frame in the instance's one ordered outbox. Takes the per-instance advisory lock first, so row ids equal commit order, then
/// checks the conversation (and the session when `require_session`) and inserts in ONE statement. A non-`redeliver` insert expires the
/// oldest unsent non-`redeliver` rows past [`MAX_WAITING_PER_INSTANCE`]. Notifies `kc_outbox` with the instance id (delivered on commit).
/// The caller owns the transaction.
///
/// A Start or End needs no conversation row when a non-`maintenance` `turn` row with the frame's turn id exists: the first message of a
/// brand-new conversation sends its Start before the conversation row is created. The turn row is read `FOR SHARE` in the same
/// statement (only when the conversation row is missing), so an erase that deletes the turn serialises with the insert; with neither row
/// the answer stays `NoConversation`.
///
/// `require_approvals` is tested inside the insert statement against the sessions committed before that statement's snapshot, so it is
/// race-free only against those: a session that attaches or ends while the statement runs is not seen. The drain's claim-and-drop of a
/// frame whose effective target lacks the feature at send time is the backstop.
pub async fn enqueue_frame(
    conn: &mut PgConnection,
    f: &NewFrame<'_>,
) -> anyhow::Result<Enqueued> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_outbound:{}", f.instance))
        .execute(&mut *conn)
        .await?;
    let approvals = effective_sql(
        "cs.features->>'approvals' = 'true'",
        "$1",
        "$10::uuid",
    );
    let (exists, turn_ok, session_ok, id): (bool, bool, bool, Option<i64>) = sqlx::query_as(&format!(
        "WITH c AS (SELECT 1 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $3 FOR SHARE), \
              t AS (SELECT 1 FROM turn WHERE id = $11::uuid AND kind <> 'maintenance' AND $5 IN ('start', 'end') \
                    AND NOT EXISTS (SELECT 1 FROM c) FOR SHARE), \
              s AS (SELECT (NOT $6 OR EXISTS (SELECT 1 FROM channel_session cs JOIN coordinator_instance ci ON ci.id = cs.instance \
                                              WHERE cs.channel_instance_id = $1 AND {ALIVE_SQL})) \
                          AND (NOT $9 OR COALESCE({approvals}, false)) AS ok), \
              ins AS (INSERT INTO channel_outbound (channel_instance_id, turn_id, conversation_ref, end_frame, kind, seq, redeliver, origin_session) \
                      SELECT $1, $2, $3, $4, $5, \
                             CASE WHEN $7 THEN COALESCE((SELECT max(o.seq) FROM channel_outbound o \
                                  WHERE o.channel_instance_id = $1 AND o.turn_id = $2 AND o.kind = $5), 0) + 1 ELSE 0 END, \
                             $8, $10::uuid \
                      FROM s WHERE s.ok AND ($5 = 'redact' OR EXISTS (SELECT 1 FROM c) OR EXISTS (SELECT 1 FROM t)) \
                      ON CONFLICT (channel_instance_id, turn_id, kind, seq) DO NOTHING RETURNING id) \
         SELECT EXISTS (SELECT 1 FROM c), EXISTS (SELECT 1 FROM t), (SELECT ok FROM s), (SELECT id FROM ins)"
    ))
    .bind(f.instance)
    .bind(f.turn_id)
    .bind(f.conversation_ref)
    .bind(f.frame)
    .bind(f.kind.as_str())
    .bind(f.require_session)
    .bind(f.kind.numbered())
    .bind(f.redeliver)
    .bind(f.require_approvals)
    .bind(f.origin_session)
    .bind(Uuid::parse_str(f.turn_id).ok())
    .fetch_one(&mut *conn)
    .await?;
    // A redact needs no conversation row (the `/secret` of a conversation's first message is redacted before the row exists).
    if !exists && !turn_ok && f.kind != FrameKind::Redact {
        return Ok(Enqueued::NoConversation);
    }
    if !session_ok {
        return Ok(Enqueued::NoSession);
    }
    let Some(id) = id else {
        return Ok(Enqueued::Existing);
    };
    if !f.redeliver {
        expire_waiting_overflow(&mut *conn, f.instance).await?;
    }
    notify(conn, Channel::Outbox, f.instance).await?;
    Ok(Enqueued::Stored { id })
}

/// Expires the oldest unsent non-`redeliver` rows beyond [`MAX_WAITING_PER_INSTANCE`].
async fn expire_waiting_overflow(conn: &mut PgConnection, instance: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE channel_outbound SET state = 'expired', end_frame = NULL, done_at = now() WHERE id IN ( \
             SELECT id FROM channel_outbound WHERE channel_instance_id = $1 AND state = 'pending' AND sent_at IS NULL AND NOT redeliver \
             ORDER BY id DESC OFFSET $2)",
    )
    .bind(instance)
    .bind(MAX_WAITING_PER_INSTANCE)
    .execute(conn)
    .await?;
    Ok(())
}

/// An unsent row for the drain.
#[derive(Debug, Clone)]
pub struct FrameRow {
    pub id: i64,
    pub turn_id: String,
    pub conversation_ref: String,
    pub kind: FrameKind,
    pub frame: Vec<u8>,
    pub redeliver: bool,
    pub attempts: i32,
    /// The row's effective target session (migration 0118): its origin session while that row exists and its replica is alive, else the
    /// instance's current session; `None` when no alive session exists.
    pub target: Option<Uuid>,
}

/// The instance's pending rows that were never sent, in `id` order, each with its effective target session. Includes the never-sent
/// `redeliver` End rows (they are sent by the drain, which records the send with [`mark_sent`] and keeps them pending until the adapter
/// acks), not only the non-`redeliver` ones. Rows of every target are returned; the drain uses [`unsent_for_sessions`].
pub async fn unsent_for_instance(
    db: impl PgExecutor<'_>,
    instance: &str,
    limit: i64,
) -> anyhow::Result<Vec<FrameRow>> {
    unsent(db, instance, None, limit).await
}

/// [`unsent_for_instance`] restricted to the rows whose effective target session is one of `sessions` (the drain of a replica passes the
/// sessions it holds and has not stopped at). The restriction and the limit apply in the statement, so rows for other targets never
/// fill the batch.
pub async fn unsent_for_sessions(
    db: impl PgExecutor<'_>,
    instance: &str,
    sessions: &[Uuid],
    limit: i64,
) -> anyhow::Result<Vec<FrameRow>> {
    unsent(db, instance, Some(sessions), limit).await
}

async fn unsent(
    db: impl PgExecutor<'_>,
    instance: &str,
    sessions: Option<&[Uuid]>,
    limit: i64,
) -> anyhow::Result<Vec<FrameRow>> {
    let target = effective_sql("cs.session_id", "o.channel_instance_id", "o.origin_session");
    let rows: Vec<RawFrameRow> = sqlx::query_as(&format!(
        "SELECT r.id, r.turn_id, r.conversation_ref, r.kind, r.frame, r.redeliver, r.attempts, r.target FROM ( \
             SELECT o.id, o.turn_id, o.conversation_ref, o.kind, o.end_frame AS frame, o.redeliver, o.attempts, {target} AS target \
             FROM channel_outbound o \
             WHERE o.channel_instance_id = $1 AND o.state = 'pending' AND o.sent_at IS NULL) r \
         WHERE $2::uuid[] IS NULL OR r.target = ANY($2) ORDER BY r.id LIMIT $3"
    ))
    .bind(instance)
    .bind(sessions)
    .bind(limit)
    .fetch_all(db)
    .await?;
    rows.into_iter()
        .map(|r| {
            let kind = FrameKind::parse(&r.kind).ok_or_else(|| {
                anyhow::anyhow!("channel_outbound row {} has unknown kind {}", r.id, r.kind)
            })?;
            Ok(FrameRow {
                id: r.id,
                turn_id: r.turn_id,
                conversation_ref: r.conversation_ref,
                kind,
                frame: r.frame,
                redeliver: r.redeliver,
                attempts: r.attempts,
                target: r.target,
            })
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct RawFrameRow {
    id: i64,
    turn_id: String,
    conversation_ref: String,
    kind: String,
    frame: Vec<u8>,
    redeliver: bool,
    attempts: i32,
    target: Option<Uuid>,
}

/// Claims an unsent pending row before its send: state `sent`, frame nulled, `claimed_by = me`. Returns the frame to exactly one
/// caller; `None` when the row is gone, sent or claimed. A crash after the claim loses the frame (at-most-once).
pub async fn claim(db: impl PgExecutor<'_>, id: i64, me: uuid::Uuid) -> anyhow::Result<Option<Vec<u8>>> {
    let frame: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "WITH old AS (SELECT id, end_frame FROM channel_outbound WHERE id = $1 AND state = 'pending' AND sent_at IS NULL FOR UPDATE) \
         UPDATE channel_outbound o SET state = 'sent', sent_at = now(), done_at = now(), claimed_by = $2, end_frame = NULL \
         FROM old WHERE o.id = old.id RETURNING old.end_frame",
    )
    .bind(id)
    .bind(me)
    .fetch_optional(db)
    .await?;
    Ok(frame.flatten())
}

/// [`claim`] fenced on the target session: claims the row only while `session` is still a row of `me` in `channel_session`. A draining
/// replica deletes its session rows before closing the streams (HA-D22), so a drain pass that read the row earlier claims nothing and
/// the row stays pending for a peer. `None` when the row is gone, sent, claimed, or the session is no longer open on `me`.
pub async fn claim_on_session(
    db: impl PgExecutor<'_>,
    id: i64,
    me: uuid::Uuid,
    session: uuid::Uuid,
) -> anyhow::Result<Option<Vec<u8>>> {
    let frame: Option<Option<Vec<u8>>> = sqlx::query_scalar(
        "WITH old AS (SELECT o.id, o.end_frame FROM channel_outbound o WHERE o.id = $1 AND o.state = 'pending' AND o.sent_at IS NULL \
                      AND EXISTS (SELECT 1 FROM channel_session cs WHERE cs.session_id = $3 AND cs.instance = $2) FOR UPDATE OF o) \
         UPDATE channel_outbound o SET state = 'sent', sent_at = now(), done_at = now(), claimed_by = $2, end_frame = NULL \
         FROM old WHERE o.id = old.id RETURNING old.end_frame",
    )
    .bind(id)
    .bind(me)
    .bind(session)
    .fetch_optional(db)
    .await?;
    Ok(frame.flatten())
}

/// The adapter acked the End: keep a tombstone (state `sent`, frame nulled) so the unique key still dedupes a second End. `true` iff
/// THIS instance's pending End row existed.
pub async fn ack_keep(
    db: impl PgExecutor<'_>,
    instance: &str,
    turn_id: &str,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE channel_outbound SET state = 'sent', sent_at = COALESCE(sent_at, now()), done_at = now(), end_frame = NULL \
         WHERE channel_instance_id = $1 AND turn_id = $2 AND kind = 'end' AND state = 'pending'",
    )
    .bind(instance)
    .bind(turn_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() == 1)
}
