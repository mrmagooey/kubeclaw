//! `kubeclaw/list_schedules` and `kubeclaw/cancel_schedule` (G2,
//! docs/specs/2026-10-05-v2-schedule-lifecycle.md §5.1).
//!
//! Like `schedule_turn`, `principal`, `channel_instance` and
//! `conversation_ref` come ONLY from the calling turn's pinned `TurnContext`;
//! neither arguments struct has a field for them, so a model- or
//! injection-supplied value is dropped by serde before the body runs.
//! Authorization is not reimplemented here: `visible_tool_list` and
//! `run_one_tool_call` already gate every `BuiltinTool` through
//! `authorize_tool` (grants ∩ channel ceiling ∩ unverified-ceiling).

use kubeclaw_store::schedule::{
    self, CancelOutcome, ScheduleId, ScheduleStatus, ScheduleSummary, Trigger,
};
use serde::Deserialize;

use crate::turn::tools::{BuiltinTool, CallMeta};
use crate::turn::TurnContext;
use crate::turn::tools::{user_bail, user_err};

pub const LIST_SCHEDULES_TOOL: &str = "kubeclaw/list_schedules";
pub const CANCEL_SCHEDULE_TOOL: &str = "kubeclaw/cancel_schedule";

/// ONE text for an unknown id and for an id that exists but belongs to
/// another conversation -- never distinguished (spec D3d), so a model (or
/// injected text) probing ids learns nothing about other conversations.
pub const NO_SUCH_SCHEDULE: &str = "no such schedule in this conversation";

pub const MODEL_LIST_MAX: usize = 50;
pub const MODEL_TEXT_MAX_CHARS: usize = 500;

const LIST_SCHEDULES_DESCRIPTION: &str = "List the scheduled turns created in THIS conversation \
(at most 50; live schedules first, then cancelled ones, newest first within each): both cron schedules and one-shot `at` schedules, including ones that \
have failed or been cancelled. Each entry has `id`, `trigger` ({\"cron\": ...} or {\"at\": ...}), \
`next_fire_at` (null for a one-shot that has already run), `payload`, `status` (\"active\", \
\"failed\" with a `failed_reason`, or \"cancelled\") and `created_at`. If more than 50 exist, \
`truncated` is true. Use an `id` with kubeclaw/cancel_schedule to stop a schedule.";

const CANCEL_SCHEDULE_DESCRIPTION: &str =
    "Cancel a scheduled turn created in THIS conversation so \
it never fires again. Provide `schedule_id` (from kubeclaw/list_schedules or from \
kubeclaw/schedule_turn). Cancelling an already-cancelled schedule succeeds. A turn that has \
already started still finishes. There is no update: to change a schedule, FIRST create the new \
one with kubeclaw/schedule_turn, THEN cancel the old one — the two steps are not atomic, so if \
the second fails both schedules stay active.";

/// First 499 characters plus `…` when `text` is longer than 500 characters
/// (so the result is at most 500 characters). Counts characters, never bytes.
pub(crate) fn clip(text: &str) -> String {
    if text.chars().count() <= MODEL_TEXT_MAX_CHARS {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(MODEL_TEXT_MAX_CHARS - 1).collect();
    clipped.push('…');
    clipped
}

pub(crate) fn render_schedule(row: &ScheduleSummary) -> serde_json::Value {
    let trigger = match &row.trigger {
        Trigger::Cron(expr) => serde_json::json!({ "cron": expr }),
        Trigger::OneShot(at) => serde_json::json!({ "at": at.to_rfc3339() }),
    };
    let status = row.status();
    let mut v = serde_json::json!({
        "id": row.id.0.to_string(),
        "trigger": trigger,
        "next_fire_at": row.next_fire_at.map(|t| t.to_rfc3339()),
        "payload": clip(&row.payload),
        "status": status.as_str(),
        "created_at": row.created_at.to_rfc3339(),
    });
    // `Failed` is derived from `failed_reason.is_some()`, so this always
    // attaches for a failed row; there is no empty-string default.
    if let Some(reason) = row
        .failed_reason
        .as_deref()
        .filter(|_| status == ScheduleStatus::Failed)
    {
        v["failed_reason"] = serde_json::Value::String(clip(reason));
    }
    v
}

/// `rows` is the `MODEL_LIST_MAX + 1`-row fetch: a 51st row only signals
/// truncation and is never rendered.
pub(crate) fn render_list(rows: Vec<ScheduleSummary>) -> serde_json::Value {
    let truncated = rows.len() > MODEL_LIST_MAX;
    let schedules: Vec<serde_json::Value> = rows
        .iter()
        .take(MODEL_LIST_MAX)
        .map(render_schedule)
        .collect();
    serde_json::json!({ "schedules": schedules, "truncated": truncated })
}

pub struct ListSchedulesBuiltin {
    pool: sqlx::PgPool,
}

impl ListSchedulesBuiltin {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl BuiltinTool for ListSchedulesBuiltin {
    fn name(&self) -> &'static str {
        LIST_SCHEDULES_TOOL
    }
    fn description(&self) -> &'static str {
        LIST_SCHEDULES_DESCRIPTION
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        _arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let rows = schedule::list_conversation_schedules(
            &self.pool,
            ctx.principal,
            &ctx.channel_instance,
            &ctx.conversation_ref,
            (MODEL_LIST_MAX + 1) as i64,
        )
        .await?;
        Ok(render_list(rows))
    }
}

/// No `principal` / `channel_instance` / `conversation_ref` field: see the
/// module doc.
#[derive(Debug, Deserialize)]
struct CancelArgs {
    schedule_id: String,
}

pub struct CancelScheduleBuiltin {
    pool: sqlx::PgPool,
}

impl CancelScheduleBuiltin {
    pub fn new(pool: sqlx::PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl BuiltinTool for CancelScheduleBuiltin {
    fn name(&self) -> &'static str {
        CANCEL_SCHEDULE_TOOL
    }
    fn description(&self) -> &'static str {
        CANCEL_SCHEDULE_DESCRIPTION
    }
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "schedule_id": { "type": "string", "description": "The schedule's id (a UUID)." }
            },
            "required": ["schedule_id"]
        })
    }
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        _meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value> {
        let args: CancelArgs = serde_json::from_value(arguments)
            .map_err(|e| user_err!("{CANCEL_SCHEDULE_TOOL}: invalid arguments: {e}"))?;
        let id = ScheduleId(uuid::Uuid::parse_str(&args.schedule_id).map_err(|_| {
            user_err!("{CANCEL_SCHEDULE_TOOL}: invalid arguments: schedule_id must be a UUID")
        })?);
        let outcome = schedule::cancel_owned_schedule(
            &self.pool,
            ctx.principal,
            &ctx.channel_instance,
            &ctx.conversation_ref,
            id,
        )
        .await?;
        let already_cancelled = match outcome {
            CancelOutcome::Cancelled => {
                tracing::info!(
                    principal = %ctx.principal.0, schedule_id = %id.0,
                    "schedule cancelled by model tool"
                );
                false
            }
            CancelOutcome::AlreadyCancelled => true,
            CancelOutcome::NotFound => user_bail!(NO_SUCH_SCHEDULE),
        };
        Ok(serde_json::json!({
            "schedule_id": id.0.to_string(),
            "status": "cancelled",
            "already_cancelled": already_cancelled,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use kubeclaw_store::PrincipalId;

    fn summary(payload: &str, trigger: Trigger) -> ScheduleSummary {
        ScheduleSummary {
            id: ScheduleId(uuid::Uuid::nil()),
            principal: PrincipalId(uuid::Uuid::nil()),
            username: "alice".into(),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            payload: payload.into(),
            trigger,
            next_fire_at: Some(Utc.with_ymd_and_hms(2026, 10, 5, 13, 0, 0).unwrap()),
            pending_delivery: false,
            failed_reason: None,
            created_at: Utc.with_ymd_and_hms(2026, 10, 5, 12, 0, 0).unwrap(),
            cancelled_at: None,
            cancelled_by: None,
        }
    }

    #[test]
    fn trigger_shapes_are_cron_or_at() {
        let cron = render_schedule(&summary("p", Trigger::Cron("0 0 * * * *".into())));
        assert_eq!(
            cron["trigger"],
            serde_json::json!({ "cron": "0 0 * * * *" })
        );
        let at = Utc.with_ymd_and_hms(2026, 10, 4, 9, 0, 0).unwrap();
        let one = render_schedule(&summary("p", Trigger::OneShot(at)));
        assert_eq!(
            one["trigger"],
            serde_json::json!({ "at": "2026-10-04T09:00:00+00:00" })
        );
        assert_eq!(cron["status"], "active");
        assert_eq!(cron["next_fire_at"], "2026-10-05T13:00:00+00:00");
        assert!(cron.get("failed_reason").is_none());
    }

    #[test]
    fn a_retired_one_shot_renders_a_null_next_fire_at_and_stays_active() {
        let mut row = summary("p", Trigger::OneShot(Utc::now()));
        row.next_fire_at = None;
        let v = render_schedule(&row);
        assert!(v["next_fire_at"].is_null());
        assert_eq!(v["status"], "active");
    }

    #[test]
    fn failed_reason_appears_only_for_failed_and_cancelled_wins() {
        let mut row = summary("p", Trigger::Cron("0 0 * * * *".into()));
        row.failed_reason = Some("grant revoked".into());
        let failed = render_schedule(&row);
        assert_eq!(failed["status"], "failed");
        assert_eq!(failed["failed_reason"], "grant revoked");

        row.cancelled_at = Some(Utc::now());
        row.cancelled_by = Some("tool:x".into());
        let cancelled = render_schedule(&row);
        assert_eq!(cancelled["status"], "cancelled");
        assert!(
            cancelled.get("failed_reason").is_none(),
            "cancelled hides the stale failure"
        );
    }

    #[test]
    fn payload_and_reason_are_clipped_to_500_characters() {
        let exactly = "a".repeat(500);
        assert_eq!(
            render_schedule(&summary(&exactly, Trigger::Cron("x".into())))["payload"],
            exactly.as_str()
        );
        let over = "a".repeat(501);
        let clipped = render_schedule(&summary(&over, Trigger::Cron("x".into())))["payload"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(clipped.chars().count(), 500);
        assert!(clipped.ends_with('…'));
        assert_eq!(clipped.chars().filter(|c| *c == 'a').count(), 499);
        // Characters, not bytes: 501 two-byte characters.
        let multi = "é".repeat(501);
        let clipped = render_schedule(&summary(&multi, Trigger::Cron("x".into())))["payload"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(clipped.chars().count(), 500);
        // The failed reason is clipped the same way.
        let mut row = summary("p", Trigger::Cron("x".into()));
        row.failed_reason = Some("r".repeat(600));
        assert_eq!(
            render_schedule(&row)["failed_reason"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            500
        );
    }

    #[test]
    fn the_list_truncates_at_50_and_says_so() {
        let rows = |n: usize| {
            (0..n)
                .map(|_| summary("p", Trigger::Cron("x".into())))
                .collect::<Vec<_>>()
        };
        let fifty = render_list(rows(50));
        assert_eq!(fifty["schedules"].as_array().unwrap().len(), 50);
        assert_eq!(fifty["truncated"], false);
        let fetched_51 = render_list(rows(51));
        assert_eq!(fetched_51["schedules"].as_array().unwrap().len(), 50);
        assert_eq!(fetched_51["truncated"], true);
        let none = render_list(rows(0));
        assert_eq!(
            none,
            serde_json::json!({ "schedules": [], "truncated": false })
        );
    }

    // `connect_lazy` spawns pool maintenance and needs a Tokio runtime.
    #[tokio::test]
    async fn tool_definitions_match_the_spec() {
        // `new` needs a pool; the metadata methods do not touch it.
        let pool = sqlx::PgPool::connect_lazy("postgres://u@localhost/none").unwrap();
        let list = ListSchedulesBuiltin::new(pool.clone());
        let cancel = CancelScheduleBuiltin::new(pool);
        assert_eq!(list.name(), "kubeclaw/list_schedules");
        assert_eq!(cancel.name(), "kubeclaw/cancel_schedule");
        assert_eq!(
            list.input_schema(),
            serde_json::json!({ "type": "object", "properties": {} })
        );
        assert_eq!(
            cancel.input_schema()["required"],
            serde_json::json!(["schedule_id"])
        );
        assert!(cancel.description().contains("FIRST create the new one"));
        assert!(cancel.description().contains("not atomic"));
        assert!(list.description().contains("at most 50"));
        assert_eq!(NO_SUCH_SCHEDULE, "no such schedule in this conversation");
    }
}
