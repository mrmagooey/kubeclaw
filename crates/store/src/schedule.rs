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

impl TryFrom<ScheduleRowRaw> for ScheduleRow {
    type Error = anyhow::Error;
    fn try_from(row: ScheduleRowRaw) -> anyhow::Result<ScheduleRow> {
        let trigger = match row.trigger_kind.as_str() {
            "cron" => Trigger::Cron(
                row.cron_expr
                    .ok_or_else(|| anyhow::anyhow!("cron schedule row missing cron_expr"))?,
            ),
            "one_shot" => Trigger::OneShot(
                row.run_at
                    .ok_or_else(|| anyhow::anyhow!("one_shot schedule row missing run_at"))?,
            ),
            other => anyhow::bail!("unknown trigger_kind {other:?} in schedule row"),
        };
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
pub async fn create_schedule(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    payload: &str,
    trigger: Trigger,
) -> anyhow::Result<ScheduleId> {
    let next_fire_at = initial_next_fire_at(&trigger)?;
    let (trigger_kind, cron_expr, run_at): (&str, Option<String>, Option<DateTime<Utc>>) =
        match trigger {
            Trigger::Cron(expr) => ("cron", Some(expr), None),
            Trigger::OneShot(at) => ("one_shot", None, Some(at)),
        };
    // `payload` is model-supplied (see this function's own doc comment
    // above) and binds to a TEXT column -- PostgreSQL rejects a raw NUL
    // byte outright at INSERT time (`crate::text`'s module doc), which
    // would otherwise mean this scheduled turn silently fails to be
    // created at all.
    let payload = scrub_nul_str(payload);

    let mut tx = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("channel_instance:{channel_instance}"))
        .execute(&mut *tx)
        .await?;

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
    Ok(ScheduleId(id))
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
/// for that schedule; it never becomes due again).
pub async fn due_schedules(pool: &PgPool, now: DateTime<Utc>) -> anyhow::Result<Vec<ScheduleRow>> {
    let raw: Vec<ScheduleRowRaw> = sqlx::query_as(
        r#"
        SELECT id, principal, channel_instance_id, conversation_ref, payload, trigger_kind,
               cron_expr, run_at, next_fire_at, pending_delivery, failed_reason
        FROM schedule
        WHERE next_fire_at <= $1 AND failed_reason IS NULL
        ORDER BY next_fire_at ASC
        "#,
    )
    .bind(now)
    .fetch_all(pool)
    .await?;

    raw.into_iter().map(ScheduleRow::try_from).collect()
}

/// Marks the schedule failed with a reason -- M2a spec §6.2's "never a
/// silent drop" deny outcome. `failed_reason IS NULL` is this module's only
/// notion of "active"; setting it here permanently removes the schedule
/// from `due_schedules`, and also clears `pending_delivery` since a failed
/// schedule has nothing left to deliver.
pub async fn mark_schedule_failed(
    pool: &PgPool,
    id: ScheduleId,
    reason: &str,
) -> anyhow::Result<()> {
    sqlx::query("UPDATE schedule SET failed_reason = $2, pending_delivery = false WHERE id = $1")
        .bind(id.0)
        .bind(reason)
        .execute(pool)
        .await?;
    Ok(())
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
) -> anyhow::Result<()> {
    match trigger {
        Trigger::Cron(expr) => {
            let next = next_cron_occurrence(expr, now)?;
            sqlx::query("UPDATE schedule SET next_fire_at = $2 WHERE id = $1")
                .bind(id.0)
                .bind(next)
                .execute(pool)
                .await?;
        }
        Trigger::OneShot(_) => {
            sqlx::query("UPDATE schedule SET next_fire_at = 'infinity'::timestamptz WHERE id = $1")
                .bind(id.0)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}
