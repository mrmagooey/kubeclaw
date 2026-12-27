use crate::text::scrub_nul_str;
use crate::PrincipalId;
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScheduleId(pub uuid::Uuid);

/// Cron and one-shot only (M2a spec §6.1). Cron expressions use the
/// 6-field format (seconds first) the `cron` crate parses, e.g.
/// "0 0 * * * *" for hourly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    Cron(String),
    OneShot(DateTime<Utc>),
}

#[derive(Debug)]
pub struct ScheduleRow {
    pub id: ScheduleId,
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub payload: String,
    pub trigger: Trigger,
    pub next_fire_at: DateTime<Utc>,
    pub pending_delivery: bool,
    pub failed_reason: Option<String>,
}

#[derive(sqlx::FromRow)]
struct ScheduleRowRaw {
    id: uuid::Uuid,
    principal: uuid::Uuid,
    channel_instance_id: String,
    conversation_ref: String,
    payload: String,
    trigger_kind: String,
    cron_expr: Option<String>,
    run_at: Option<DateTime<Utc>>,
    next_fire_at: DateTime<Utc>,
    pending_delivery: bool,
    failed_reason: Option<String>,
}

fn trigger_from_parts(
    trigger_kind: &str,
    cron_expr: Option<String>,
    run_at: Option<DateTime<Utc>>,
) -> anyhow::Result<Trigger> {
    match trigger_kind {
        "cron" => Ok(Trigger::Cron(cron_expr.ok_or_else(|| {
            anyhow::anyhow!("cron schedule row missing cron_expr")
        })?)),
        "one_shot" => Ok(Trigger::OneShot(run_at.ok_or_else(|| {
            anyhow::anyhow!("one_shot schedule row missing run_at")
        })?)),
        other => anyhow::bail!("unknown trigger_kind {other:?} in schedule row"),
    }
}

impl TryFrom<ScheduleRowRaw> for ScheduleRow {
    type Error = anyhow::Error;
    fn try_from(row: ScheduleRowRaw) -> anyhow::Result<ScheduleRow> {
        let trigger = trigger_from_parts(&row.trigger_kind, row.cron_expr, row.run_at)?;
        Ok(ScheduleRow {
            id: ScheduleId(row.id),
            principal: PrincipalId(row.principal),
            channel_instance: row.channel_instance_id,
            conversation_ref: row.conversation_ref,
            payload: row.payload,
            trigger,
            next_fire_at: row.next_fire_at,
            pending_delivery: row.pending_delivery,
            failed_reason: row.failed_reason,
        })
    }
}

/// The next occurrence of `expr` strictly after `after`. Shared by
/// `initial_next_fire_at` (a schedule's first `next_fire_at`, computed
/// relative to creation time) and `advance_next_fire_at` (every occurrence
/// after that, computed relative to fire time) so the two never drift into
/// two different notions of "next".
fn next_cron_occurrence(expr: &str, after: DateTime<Utc>) -> anyhow::Result<DateTime<Utc>> {
    let schedule = cron::Schedule::from_str(expr)
        .map_err(|e| anyhow::anyhow!("invalid cron expression {expr:?}: {e}"))?;
    schedule
        .after(&after)
        .next()
        .ok_or_else(|| anyhow::anyhow!("cron expression {expr:?} has no future occurrence"))
}

/// Computes the trigger's first `next_fire_at`: the instant itself for a
/// one-shot, or the next occurrence strictly after now for a cron
/// expression.
fn initial_next_fire_at(trigger: &Trigger) -> anyhow::Result<DateTime<Utc>> {
    match trigger {
        Trigger::OneShot(at) => Ok(*at),
        Trigger::Cron(expr) => next_cron_occurrence(expr, Utc::now()),
    }
}

/// Checks that `trigger` can produce a first `next_fire_at` -- the same check `create_schedule`
/// makes (one notion of validity). The error text is meant for the model (an invalid or
/// never-firing cron expression); a one-shot instant is always accepted.
pub fn validate_trigger(trigger: &Trigger) -> anyhow::Result<()> {
    initial_next_fire_at(trigger).map(|_| ())
}

/// Creates a schedule row. `principal`, `channel_instance` and
/// `conversation_ref` are direct parameters, pinned from the creating
/// turn's own resolved context -- never parsed out of `payload`, which is
/// model-supplied and therefore injectable (M2a spec §6.1's security
/// crux). `next_fire_at` is computed here, not accepted as an argument, so
/// a caller cannot desynchronize it from `trigger`.
///
/// Fix round 1 (TOCTOU): runs inside a transaction that takes the SAME
/// `channel_instance:<id>` advisory lock `kubeclaw_store::registry`'s
/// `put_channel_instance`/`rotate_channel_instance_credential`/
/// `delete_channel_instance` all take, using the identical key derivation
/// (`format!("channel_instance:{id}")` -> `hashtextextended`), BEFORE the
/// INSERT. `schedule.channel_instance_id` carries no FK (migration 0008
/// dropped it), so without this lock a schedule could be inserted in the
/// window between `delete_channel_instance`'s own EXISTS-schedule check
/// and its commit, observing "not in use" and then immediately becoming
/// the schedule that IS in use against an instance already gone (or about
/// to be). Taking the same lock here serializes this insert against any
/// concurrent delete/rotate/put of the same instance: either this
/// transaction commits first and the delete's EXISTS check (also taken
/// under the same lock, in its own transaction) sees the new row and
/// refuses, or the delete commits first and this insert simply targets an
/// id that's already gone (existing behavior for scheduling against an
/// unknown/deleted channel -- unrelated to this fix).
///
/// Uncapped: fixtures and tests only. Production code calls `create_schedule_capped`.
pub async fn create_schedule(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    payload: &str,
    trigger: Trigger,
) -> anyhow::Result<ScheduleId> {
    match insert_schedule(
        pool,
        principal,
        channel_instance,
        conversation_ref,
        payload,
        trigger,
        false,
    )
    .await?
    {
        CreateOutcome::Created { id, .. } => Ok(id),
        CreateOutcome::CapReached => unreachable!("an uncapped insert never reports the cap"),
    }
}

/// The most active schedules one principal may hold (the anonymous principal: per channel instance).
pub const MAX_ACTIVE_SCHEDULES: i64 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreateOutcome {
    Created { id: ScheduleId, active: i64 },
    CapReached,
}

/// What a cap count is scoped to and whether the per-principal lock is taken: a named principal is counted across all
/// its channel instances under `schedule_principal:<id>`; the anonymous principal is shared by every sender of an
/// instance, so it is counted per instance and takes the instance lock alone.
fn cap_scope(principal: PrincipalId) -> (bool, bool) {
    let anonymous = principal.0 == crate::ANONYMOUS_PRINCIPAL;
    (anonymous, !anonymous)
}

/// Creates a schedule row like `create_schedule`, refusing the 33rd active one. Lock order inside the transaction:
/// `channel_instance:<id>`, then (named principal only) `schedule_principal:<id>`; then the count, then the insert.
/// A cancelled, failed or retired one-shot schedule is not active. `CapReached` writes nothing.
pub async fn create_schedule_capped(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    payload: &str,
    trigger: Trigger,
) -> anyhow::Result<CreateOutcome> {
    insert_schedule(
        pool,
        principal,
        channel_instance,
        conversation_ref,
        payload,
        trigger,
        true,
    )
    .await
}

async fn insert_schedule(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    payload: &str,
    trigger: Trigger,
    capped: bool,
) -> anyhow::Result<CreateOutcome> {
    let next_fire_at = initial_next_fire_at(&trigger)?;
    let (trigger_kind, cron_expr, run_at): (&str, Option<String>, Option<DateTime<Utc>>) =
        match trigger {
            Trigger::Cron(expr) => ("cron", Some(expr), None),
            Trigger::OneShot(at) => ("one_shot", None, Some(at)),
        };
    // `payload` is model-supplied (see `create_schedule`'s doc comment) and binds to a TEXT column -- PostgreSQL
    // rejects a raw NUL byte outright at INSERT time (`crate::text`'s module doc).
    let payload = scrub_nul_str(payload);

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{channel_instance}"))
        .execute(&mut *tx)
        .await?;

    let mut before = 0;
    if capped {
        let (per_instance, principal_lock) = cap_scope(principal);
        if principal_lock {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(format!("schedule_principal:{}", principal.0))
                .execute(&mut *tx)
                .await?;
        }
        before = sqlx::query_scalar(
            "SELECT count(*) FROM schedule WHERE principal = $1 \
             AND ($2::text IS NULL OR channel_instance_id = $2) \
             AND cancelled_at IS NULL AND failed_reason IS NULL AND next_fire_at < 'infinity'::timestamptz",
        )
        .bind(principal.0)
        .bind(per_instance.then_some(channel_instance))
        .fetch_one(&mut *tx)
        .await?;
        if before >= MAX_ACTIVE_SCHEDULES {
            return Ok(CreateOutcome::CapReached);
        }
    }

    let id: uuid::Uuid = sqlx::query_scalar(
        r#"
        INSERT INTO schedule
            (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
        RETURNING id
        "#,
    )
    .bind(principal.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(payload.as_ref())
    .bind(trigger_kind)
    .bind(cron_expr)
    .bind(run_at)
    .bind(next_fire_at)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(CreateOutcome::Created {
        id: ScheduleId(id),
        active: before + 1,
    })
}

/// Grants the creating principal, and its channel's ceiling, `invoke` on
/// the schedule's own resource (`schedule:<id>`) — the exact resource
/// `fire_one`'s fire-time `authorize()` call checks (crates/coordinator/
/// src/schedule/mod.rs). `schedule:<id>` cannot exist as a grantable
/// resource before this row does, so nothing can pre-authorize it; without
/// this call, every schedule ever created through the real
/// `kubeclaw/schedule_turn` path would be denied the instant it fires,
/// `SqlPolicyEngine::authorize` requiring the intersection of the
/// principal's own grants and the channel's ceiling grants, and neither
/// exists yet for a brand-new resource name. Mirrors the identical
/// two-binding pattern `kubeclaw-coordinator seed-e2e-fixture`'s own
/// `grant_resource` and this crate's test suites already use for every
/// other resource kind — a role bound to both subjects at once, since a
/// grant on only one of the two is invisible to `authorize()`.
pub async fn grant_schedule_invoke(
    pool: &PgPool,
    schedule_id: ScheduleId,
    principal: PrincipalId,
    channel_instance: &str,
) -> anyhow::Result<()> {
    let resource = format!("schedule:{}", schedule_id.0);
    let mut tx = pool.begin().await?;
    for (subject_kind, subject_id) in [
        ("user", principal.0.to_string()),
        ("channel_instance", channel_instance.to_string()),
    ] {
        let role_id: uuid::Uuid =
            sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
                .bind(format!("schedule-invoke-{}-{subject_kind}", schedule_id.0))
                .fetch_one(&mut *tx)
                .await?;
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role_id)
        .bind(&resource)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
        )
        .bind(role_id)
        .bind(subject_kind)
        .bind(&subject_id)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Schedules due to fire: `next_fire_at <= now`, excluding any schedule
/// already marked failed (M2a spec §6.2 -- a fire-time deny is permanent
/// for that schedule; it never becomes due again) and any cancelled schedule
/// (G2 D3a).
pub async fn due_schedules(pool: &PgPool, now: DateTime<Utc>) -> anyhow::Result<Vec<ScheduleRow>> {
    let raw: Vec<ScheduleRowRaw> = sqlx::query_as(
        r#"
        SELECT id, principal, channel_instance_id, conversation_ref, payload, trigger_kind,
               cron_expr, run_at, next_fire_at, pending_delivery, failed_reason
        FROM schedule
        WHERE next_fire_at <= $1 AND failed_reason IS NULL AND cancelled_at IS NULL
        ORDER BY next_fire_at ASC
        "#,
    )
    .bind(now)
    .fetch_all(pool)
    .await?;

    raw.into_iter().map(ScheduleRow::try_from).collect()
}

/// What a write that must lose to a cancel actually did (spec D3a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum ScheduleWrite {
    Applied,
    /// The row is cancelled; the write was a SQL no-op.
    SkippedCancelled,
    /// No such row.
    Missing,
}

/// Classifies an UPDATE that matched 0 rows. `Some(false)` (exists, not
/// cancelled) cannot happen -- nothing un-cancels -- and is an error, never a
/// silent success.
async fn classify_unwritten(
    pool: impl sqlx::PgExecutor<'_>,
    id: ScheduleId,
) -> anyhow::Result<ScheduleWrite> {
    let cancelled: Option<bool> =
        sqlx::query_scalar("SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?;
    match cancelled {
        Some(true) => Ok(ScheduleWrite::SkippedCancelled),
        None => Ok(ScheduleWrite::Missing),
        Some(false) => anyhow::bail!(
            "schedule {} update matched no row although it exists and is not cancelled",
            id.0
        ),
    }
}

/// Marks the schedule failed with a reason -- M2a spec §6.2's "never a
/// silent drop" deny outcome. `failed_reason IS NULL` is this module's only
/// notion of "active"; setting it here permanently removes the schedule
/// from `due_schedules`, and also clears `pending_delivery` since a failed
/// schedule has nothing left to deliver. Cancelled wins: a cancelled
/// schedule is left untouched and `SkippedCancelled` is returned (G2 D3a).
pub async fn mark_schedule_failed(
    pool: &PgPool,
    id: ScheduleId,
    reason: &str,
) -> anyhow::Result<ScheduleWrite> {
    let mut conn = pool.acquire().await?;
    mark_schedule_failed_tx(&mut conn, id, reason).await
}

/// [`mark_schedule_failed`] on the caller's connection: while a claim's `FOR UPDATE` lock on the row is held, a write on any other
/// connection would wait for it forever (HA-D7), so the deny paths of a claimed fire write here.
pub async fn mark_schedule_failed_tx(
    conn: &mut sqlx::PgConnection,
    id: ScheduleId,
    reason: &str,
) -> anyhow::Result<ScheduleWrite> {
    let done = sqlx::query(
        "UPDATE schedule SET failed_reason = $2, pending_delivery = false \
         WHERE id = $1 AND cancelled_at IS NULL",
    )
    .bind(id.0)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() == 1 {
        return Ok(ScheduleWrite::Applied);
    }
    classify_unwritten(&mut *conn, id).await
}

/// What [`claim_due`] found.
#[derive(Debug)]
pub enum DueClaim {
    /// The row is locked by the caller's transaction, still at the snapshot's `next_fire_at` and not failed. Its columns are current.
    Claimed(ScheduleRow),
    /// The row is locked and cancelled: nothing may be written for it.
    Cancelled,
    /// Another transaction holds the row, it advanced past the snapshot, it failed, or it is gone: leave it to whoever did.
    Elsewhere,
}

/// Locks one due schedule for firing (HA-D7): `FOR UPDATE SKIP LOCKED` on the row at the snapshot's `next_fire_at`, so exactly one
/// replica fires an occurrence. The lock lasts until the caller's transaction ends; every write for this fire must use that
/// transaction's connection.
pub async fn claim_due(
    conn: &mut sqlx::PgConnection,
    id: ScheduleId,
    seen_next_fire_at: DateTime<Utc>,
) -> anyhow::Result<DueClaim> {
    use sqlx::Row;
    let Some(r) = sqlx::query(
        "SELECT id, principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, run_at, next_fire_at, \
                pending_delivery, failed_reason, cancelled_at IS NOT NULL AS cancelled \
         FROM schedule WHERE id = $1 AND next_fire_at = $2 AND failed_reason IS NULL FOR UPDATE SKIP LOCKED",
    )
    .bind(id.0)
    .bind(seen_next_fire_at)
    .fetch_optional(&mut *conn)
    .await?
    else {
        return Ok(DueClaim::Elsewhere);
    };
    if r.try_get::<bool, _>("cancelled")? {
        return Ok(DueClaim::Cancelled);
    }
    let raw = ScheduleRowRaw {
        id: r.try_get("id")?,
        principal: r.try_get("principal")?,
        channel_instance_id: r.try_get("channel_instance_id")?,
        conversation_ref: r.try_get("conversation_ref")?,
        payload: r.try_get("payload")?,
        trigger_kind: r.try_get("trigger_kind")?,
        cron_expr: r.try_get("cron_expr")?,
        run_at: r.try_get("run_at")?,
        next_fire_at: r.try_get("next_fire_at")?,
        pending_delivery: r.try_get("pending_delivery")?,
        failed_reason: r.try_get("failed_reason")?,
    };
    Ok(DueClaim::Claimed(ScheduleRow::try_from(raw)?))
}

/// Sets `pending_delivery`. M2a spec §6.3: "at most one undelivered result
/// per schedule" -- the firing path sets this `true` the moment a result is
/// waiting, and the delivery path sets it back to `false` once the channel
/// has actually received it. Suppressing a firing while this is already
/// `true` is the scheduler task's job; this function only ever records the
/// flag it's told.
pub async fn set_pending_delivery(
    pool: &PgPool,
    id: ScheduleId,
    pending: bool,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE schedule SET pending_delivery = $2 WHERE id = $1")
        .bind(id.0)
        .bind(pending)
        .execute(pool)
        .await?;
    Ok(())
}

/// [`set_pending_delivery`] on the caller's connection (and transaction): the scheduled firing's single write transaction
/// (docs/specs/2026-11-30-v2-durable-turns.md T10).
pub async fn set_pending_delivery_tx(
    conn: &mut sqlx::PgConnection,
    id: ScheduleId,
    pending: bool,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE schedule SET pending_delivery = $2 WHERE id = $1")
        .bind(id.0)
        .bind(pending)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records which turn a schedule's most recent firing produced. Written by
/// `fire_one` (crates/coordinator/src/schedule/mod.rs) the moment it binds
/// the turn -- this is the turn_id -> schedule mapping
/// `clear_pending_delivery_by_last_turn_id` below reads back from the
/// other direction, so that a redelivery `ConnectionRegistry::attach`
/// observes (which only ever carries a bare `turn_id`, never a schedule
/// id) can be traced back to the schedule that must have its
/// `pending_delivery` cleared (Fix A, final review round).
pub async fn set_last_turn_id(pool: &PgPool, id: ScheduleId, turn_id: &str) -> anyhow::Result<()> {
    sqlx::query("UPDATE schedule SET last_turn_id = $2 WHERE id = $1")
        .bind(id.0)
        .bind(turn_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// [`set_last_turn_id`] on the caller's connection (and transaction): see [`set_pending_delivery_tx`].
pub async fn set_last_turn_id_tx(
    conn: &mut sqlx::PgConnection,
    id: ScheduleId,
    turn_id: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE schedule SET last_turn_id = $2 WHERE id = $1")
        .bind(id.0)
        .bind(turn_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// Fix A (final review round): `ConnectionRegistry::attach`'s redelivery of
/// a buffered terminal (`OutboundEnd`) message is purely in-memory and
/// never otherwise reaches this table -- without this call, a schedule
/// that fired while its channel was disconnected stays
/// `pending_delivery = true` forever even after the user genuinely
/// receives the message on reconnect, silently suppressing every later
/// occurrence with `failed_reason` still NULL so the row looks healthy and
/// due. Looked up by `last_turn_id` (set by `set_last_turn_id` above), the
/// only mapping from a bare `turn_id` back to its owning schedule. A no-op
/// if no schedule's `last_turn_id` matches, or it is already `false` --
/// this is a hook fired on every redelivered `OutboundEnd`, not just the
/// ones that happen to be schedule-originated turns.
pub async fn clear_pending_delivery_by_last_turn_id(
    pool: &PgPool,
    turn_id: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE schedule SET pending_delivery = false WHERE last_turn_id = $1 AND pending_delivery = true",
    )
    .bind(turn_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Moves `next_fire_at` past `now` once a schedule has actually fired
/// (Task 10's second defect: nothing anywhere ever did this, so
/// `due_schedules` kept finding the same row due on every single poll,
/// forever, cron or one-shot alike -- a fired schedule never stopped being
/// "due").
///
/// - `Trigger::Cron`: recomputed to the next occurrence strictly after
///   `now`, via the same `next_cron_occurrence` helper `create_schedule`
///   uses for a schedule's very first `next_fire_at`.
/// - `Trigger::OneShot`: retired outright by setting `next_fire_at` to
///   Postgres's `infinity` -- structurally never `<= now()` again, so
///   `due_schedules` excludes it permanently. ponytail: reusing the
///   existing `NOT NULL next_fire_at` column this way is the smallest fix
///   that stays unambiguous to `due_schedules` and doesn't collide with
///   `failed_reason` (which means something different: a fire-time deny,
///   not "ran to completion" -- retiring a one-shot must NOT set it, or a
///   schedule that succeeded would look denied). A dedicated
///   `completed_at` column is the upgrade path if something other than
///   `due_schedules` ever needs to ask "did this one-shot already run"
///   directly.
pub async fn advance_next_fire_at(
    pool: &PgPool,
    id: ScheduleId,
    trigger: &Trigger,
    now: DateTime<Utc>,
) -> anyhow::Result<ScheduleWrite> {
    let mut conn = pool.acquire().await?;
    advance_next_fire_at_tx(&mut conn, id, trigger, now).await
}

/// [`advance_next_fire_at`] on the caller's connection (and transaction): the scheduled firing merges the advance with the turn row
/// (docs/specs/2026-11-30-v2-durable-turns.md T10). On `SkippedCancelled` / `Missing` nothing was written, so the caller may roll back.
pub async fn advance_next_fire_at_tx(
    conn: &mut sqlx::PgConnection,
    id: ScheduleId,
    trigger: &Trigger,
    now: DateTime<Utc>,
) -> anyhow::Result<ScheduleWrite> {
    let done = match trigger {
        Trigger::Cron(expr) => {
            let next = next_cron_occurrence(expr, now)?;
            sqlx::query(
                "UPDATE schedule SET next_fire_at = $2 WHERE id = $1 AND cancelled_at IS NULL",
            )
            .bind(id.0)
            .bind(next)
            .execute(&mut *conn)
            .await?
        }
        Trigger::OneShot(_) => {
            sqlx::query(
                "UPDATE schedule SET next_fire_at = 'infinity'::timestamptz \
                 WHERE id = $1 AND cancelled_at IS NULL",
            )
            .bind(id.0)
            .execute(&mut *conn)
            .await?
        }
    };
    if done.rows_affected() == 1 {
        return Ok(ScheduleWrite::Applied);
    }
    classify_unwritten(&mut *conn, id).await
}

// ---------------------------------------------------------------------
// G2 schedule lifecycle (docs/specs/2026-10-05-v2-schedule-lifecycle.md)
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleStatus {
    Active,
    Failed,
    Cancelled,
}

impl ScheduleStatus {
    /// Cancelled is checked FIRST: a schedule that is both cancelled and
    /// failed (a cancel that raced a fire-time deny) is `Cancelled`.
    pub fn derive(cancelled_at: Option<DateTime<Utc>>, failed_reason: Option<&str>) -> Self {
        if cancelled_at.is_some() {
            ScheduleStatus::Cancelled
        } else if failed_reason.is_some() {
            ScheduleStatus::Failed
        } else {
            ScheduleStatus::Active
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ScheduleStatus::Active => "active",
            ScheduleStatus::Failed => "failed",
            ScheduleStatus::Cancelled => "cancelled",
        }
    }
}

/// A schedule as shown in a list view (model or admin).
pub struct ScheduleSummary {
    pub id: ScheduleId,
    pub principal: PrincipalId,
    pub username: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    /// Full, untruncated; the model view clips it.
    pub payload: String,
    pub trigger: Trigger,
    /// `None` = a retired one-shot (`next_fire_at = 'infinity'`, see
    /// `advance_next_fire_at`).
    pub next_fire_at: Option<DateTime<Utc>>,
    pub pending_delivery: bool,
    pub failed_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
}

impl ScheduleSummary {
    pub fn status(&self) -> ScheduleStatus {
        ScheduleStatus::derive(self.cancelled_at, self.failed_reason.as_deref())
    }
}

#[derive(sqlx::FromRow)]
struct ScheduleSummaryRaw {
    id: uuid::Uuid,
    principal: uuid::Uuid,
    username: String,
    channel_instance_id: String,
    conversation_ref: String,
    payload: String,
    trigger_kind: String,
    cron_expr: Option<String>,
    run_at: Option<DateTime<Utc>>,
    next_fire_at: Option<DateTime<Utc>>,
    pending_delivery: bool,
    failed_reason: Option<String>,
    created_at: DateTime<Utc>,
    cancelled_at: Option<DateTime<Utc>>,
    cancelled_by: Option<String>,
}

impl TryFrom<ScheduleSummaryRaw> for ScheduleSummary {
    type Error = anyhow::Error;
    fn try_from(r: ScheduleSummaryRaw) -> anyhow::Result<ScheduleSummary> {
        Ok(ScheduleSummary {
            id: ScheduleId(r.id),
            principal: PrincipalId(r.principal),
            username: r.username,
            channel_instance: r.channel_instance_id,
            conversation_ref: r.conversation_ref,
            payload: r.payload,
            trigger: trigger_from_parts(&r.trigger_kind, r.cron_expr, r.run_at)?,
            next_fire_at: r.next_fire_at,
            pending_delivery: r.pending_delivery,
            failed_reason: r.failed_reason,
            created_at: r.created_at,
            cancelled_at: r.cancelled_at,
            cancelled_by: r.cancelled_by,
        })
    }
}

/// `next_fire_at` is `'infinity'` for a retired one-shot, which sqlx cannot
/// decode into a `DateTime<Utc>`; it is mapped to NULL here.
const SUMMARY_SELECT: &str = r#"
    SELECT s.id, s.principal, u.username, s.channel_instance_id, s.conversation_ref,
           s.payload, s.trigger_kind, s.cron_expr, s.run_at,
           CASE WHEN s.next_fire_at = 'infinity'::timestamptz THEN NULL ELSE s.next_fire_at END
               AS next_fire_at,
           s.pending_delivery, s.failed_reason, s.created_at, s.cancelled_at, s.cancelled_by
    FROM schedule s JOIN "user" u ON u.id = s.principal
"#;

/// The schedules of ONE conversation: non-cancelled (active and failed) first, then
/// cancelled, newest first within each group, so cancelled rows can never crowd
/// live ones out of a capped list (spec §12 C1).
/// Every ownership field is
/// a required parameter (an empty string is an equality predicate, not a
/// wildcard). Cancelled rows are included (status `cancelled`).
pub async fn list_conversation_schedules(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    limit: i64,
) -> anyhow::Result<Vec<ScheduleSummary>> {
    let raw: Vec<ScheduleSummaryRaw> = sqlx::query_as(&format!(
        "{SUMMARY_SELECT}
         WHERE s.principal = $1 AND s.channel_instance_id = $2 AND s.conversation_ref = $3
         ORDER BY (s.cancelled_at IS NOT NULL), s.created_at DESC, s.id DESC LIMIT $4"
    ))
    .bind(principal.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    raw.into_iter().map(ScheduleSummary::try_from).collect()
}

/// What a resumed scheduled turn re-checks (docs/specs/2026-12-01-v2-turn-resume.md 8.3, 9.2, 10.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeView {
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    /// The CURRENT prompt (a `pre_input` resume re-reads it).
    pub payload: String,
    pub cancelled_at: Option<DateTime<Utc>>,
    pub failed_reason: Option<String>,
    pub last_turn_id: Option<String>,
}

/// The schedule row a resume needs, cancelled or failed rows included; `None` when the schedule does not exist.
pub async fn resume_view(pool: &PgPool, id: ScheduleId) -> anyhow::Result<Option<ResumeView>> {
    #[derive(sqlx::FromRow)]
    struct Raw {
        principal: uuid::Uuid,
        channel_instance_id: String,
        conversation_ref: String,
        payload: String,
        cancelled_at: Option<DateTime<Utc>>,
        failed_reason: Option<String>,
        last_turn_id: Option<String>,
    }
    let r: Option<Raw> = sqlx::query_as(
        "SELECT principal, channel_instance_id, conversation_ref, payload, cancelled_at, failed_reason, last_turn_id \
         FROM schedule WHERE id = $1",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(r.map(|r| ResumeView {
        principal: PrincipalId(r.principal),
        channel_instance: r.channel_instance_id,
        conversation_ref: r.conversation_ref,
        payload: r.payload,
        cancelled_at: r.cancelled_at,
        failed_reason: r.failed_reason,
        last_turn_id: r.last_turn_id,
    }))
}

/// Operator view of one schedule by id (cancelled rows included); `None` when unknown.
pub async fn get_schedule_admin(
    pool: &PgPool,
    id: ScheduleId,
) -> anyhow::Result<Option<ScheduleSummary>> {
    let raw: Option<ScheduleSummaryRaw> =
        sqlx::query_as(&format!("{SUMMARY_SELECT} WHERE s.id = $1"))
            .bind(id.0)
            .fetch_optional(pool)
            .await?;
    raw.map(ScheduleSummary::try_from).transpose()
}

/// Operator view: optionally filtered to one principal, cancelled rows only
/// when `include_cancelled`, keyset-paginated (`after` = `(created_at, id)` of the previous page's last row),
/// newest first.
pub async fn list_schedules_admin(
    pool: &PgPool,
    principal: Option<PrincipalId>,
    include_cancelled: bool,
    limit: i64,
    after: Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>,
) -> anyhow::Result<Vec<ScheduleSummary>> {
    let raw: Vec<ScheduleSummaryRaw> = sqlx::query_as(&format!(
        "{SUMMARY_SELECT}
         WHERE ($1::uuid IS NULL OR s.principal = $1)
           AND ($2 OR s.cancelled_at IS NULL)
           AND ($3::timestamptz IS NULL OR (s.created_at, s.id) < ($3, $4::uuid))
         ORDER BY s.created_at DESC, s.id DESC LIMIT $5"
    ))
    .bind(principal.map(|p| p.0))
    .bind(include_cancelled)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    raw.into_iter().map(ScheduleSummary::try_from).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled,
    AlreadyCancelled,
    /// For the scoped function this ALSO means "exists but not owned by this
    /// (principal, channel_instance, conversation_ref)": the two are
    /// deliberately indistinguishable.
    NotFound,
}

/// The ONE place cancel's writes live; both public entry points reach it only
/// after their own row-locking SELECT. Deletes the two `schedule-invoke-*`
/// roles even when already cancelled (delete-if-exists, so a half-applied
/// earlier cancel converges); `role_permission`/`role_binding` cascade.
async fn finish_cancel(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    id: ScheduleId,
    already_cancelled: bool,
    cancelled_by: &str,
) -> anyhow::Result<CancelOutcome> {
    let roles = vec![
        format!("schedule-invoke-{}-user", id.0),
        format!("schedule-invoke-{}-channel_instance", id.0),
    ];
    sqlx::query("DELETE FROM role WHERE name = ANY($1)")
        .bind(&roles)
        .execute(&mut *tx)
        .await?;
    if already_cancelled {
        tx.commit().await?;
        return Ok(CancelOutcome::AlreadyCancelled);
    }
    sqlx::query("UPDATE schedule SET cancelled_at = now(), cancelled_by = $2 WHERE id = $1")
        .bind(id.0)
        .bind(cancelled_by)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(CancelOutcome::Cancelled)
}

/// Model-tool cancel: the full ownership tuple is ALWAYS part of the
/// predicate. There is deliberately no variant of this function without it
/// (spec D5a); the unscoped operator path is `admin_cancel_schedule`.
pub async fn cancel_owned_schedule(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    id: ScheduleId,
) -> anyhow::Result<CancelOutcome> {
    let mut tx = pool.begin().await?;
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT cancelled_at IS NOT NULL FROM schedule \
         WHERE id = $1 AND principal = $2 AND channel_instance_id = $3 AND conversation_ref = $4 \
         FOR UPDATE",
    )
    .bind(id.0)
    .bind(principal.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(already_cancelled) = row else {
        return Ok(CancelOutcome::NotFound); // tx dropped: rolled back
    };
    finish_cancel(tx, id, already_cancelled, &format!("tool:{}", principal.0)).await
}

/// Operator cancel: unscoped by design, audited by the caller (admin route)
/// and durably through `cancelled_by = 'admin:<actor>'`.
pub async fn admin_cancel_schedule(
    pool: &PgPool,
    id: ScheduleId,
    actor: PrincipalId,
) -> anyhow::Result<CancelOutcome> {
    let mut tx = pool.begin().await?;
    let row: Option<bool> = sqlx::query_scalar(
        "SELECT cancelled_at IS NOT NULL FROM schedule WHERE id = $1 FOR UPDATE",
    )
    .bind(id.0)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(already_cancelled) = row else {
        return Ok(CancelOutcome::NotFound);
    };
    finish_cancel(tx, id, already_cancelled, &format!("admin:{}", actor.0)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spec §3.2: cancelled is checked FIRST. Table over every combination.
    #[test]
    fn status_derivation_checks_cancelled_first() {
        let now = Utc::now();
        // Positive controls: the other two statuses are reachable.
        assert_eq!(ScheduleStatus::derive(None, None), ScheduleStatus::Active);
        assert_eq!(
            ScheduleStatus::derive(None, Some("grant revoked")),
            ScheduleStatus::Failed
        );
        // The property under test.
        assert_eq!(
            ScheduleStatus::derive(Some(now), None),
            ScheduleStatus::Cancelled
        );
        assert_eq!(
            ScheduleStatus::derive(Some(now), Some("grant revoked")),
            ScheduleStatus::Cancelled,
            "a schedule that is both cancelled and failed reads as cancelled"
        );
        assert_eq!(ScheduleStatus::Active.as_str(), "active");
        assert_eq!(ScheduleStatus::Failed.as_str(), "failed");
        assert_eq!(ScheduleStatus::Cancelled.as_str(), "cancelled");
    }

    #[test]
    fn the_cap_is_32() {
        assert_eq!(MAX_ACTIVE_SCHEDULES, 32);
    }

    #[test]
    fn cap_scope_is_the_principal_for_a_named_user_and_the_instance_for_the_anonymous_principal() {
        // (counted per instance, takes the principal lock)
        assert_eq!(
            cap_scope(PrincipalId(crate::ANONYMOUS_PRINCIPAL)),
            (true, false)
        );
        assert_eq!(cap_scope(PrincipalId(uuid::Uuid::new_v4())), (false, true));
    }
}
