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

/// Computes the trigger's first `next_fire_at`: the instant itself for a
/// one-shot, or the next occurrence strictly after now for a cron
/// expression.
fn initial_next_fire_at(trigger: &Trigger) -> anyhow::Result<DateTime<Utc>> {
    match trigger {
        Trigger::OneShot(at) => Ok(*at),
        Trigger::Cron(expr) => {
            let schedule = cron::Schedule::from_str(expr)
                .map_err(|e| anyhow::anyhow!("invalid cron expression {expr:?}: {e}"))?;
            schedule
                .after(&Utc::now())
                .next()
                .ok_or_else(|| anyhow::anyhow!("cron expression {expr:?} has no future occurrence"))
        }
    }
}

/// Creates a schedule row. `principal`, `channel_instance` and
/// `conversation_ref` are direct parameters, pinned from the creating
/// turn's own resolved context -- never parsed out of `payload`, which is
/// model-supplied and therefore injectable (M2a spec §6.1's security
/// crux). `next_fire_at` is computed here, not accepted as an argument, so
/// a caller cannot desynchronize it from `trigger`.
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
    .bind(payload)
    .bind(trigger_kind)
    .bind(cron_expr)
    .bind(run_at)
    .bind(next_fire_at)
    .fetch_one(pool)
    .await?;

    Ok(ScheduleId(id))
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
