//! `GET /v1/tasks/:external_id` (a capability reads the state of its own task) and `POST /v1/tasks/:external_id/extend`
//! (it moves the deadline of its own running task later).
//!
//! The handler reuses the pipeline pieces of [`super::tasks`], so an unknown id, another capability's id and an erased
//! row all leave through the one shared empty 404. The answer carries the EFFECTIVE status (a running row past its
//! deadline reads `timed_out` before the sweep writes it) and a closed end vocabulary; it never carries the cancel
//! cause, the actor identity, the description, the result or the progress note.

use super::error::Reason;
use super::permits::Pool;
use super::tasks::{admit_caller, check_id, check_kind_and_via, not_found, Refusal};
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{authenticate, internal, GatewayState};
use crate::task::cap_notice;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::task::{
    self, ExtendOutcome, OwnTaskView, TaskRow, TaskStatus, MAX_DEADLINE_SECONDS,
};
use kubeclaw_store::ChannelInstanceId;
use serde_json::{json, Value};
use std::sync::Arc;

/// Every `end_reason` the read can answer (the notice's seven reasons plus `completed` and `failed`).
pub(crate) const READ_END_REASONS: &[&str] = &[
    "deadline",
    "completed",
    "failed",
    "cancelled",
    "capability_removed",
    "tasks_undeclared",
    "conversation_deleted",
    "refused",
    "other",
];

/// Every non-null `actor` the read can answer.
pub(crate) const READ_ACTORS: &[&str] = &["user", "operator", "system"];

/// The effective state of one task as the read presents it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskState {
    pub status: &'static str,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<&'static str>,
    pub actor: Option<&'static str>,
}

/// The pure mapping of a stored row to its read. `None` for an erased row (the handler answers the shared 404).
pub(crate) fn state_view(v: &OwnTaskView) -> Option<TaskState> {
    if cap_notice::erased_markers(v.cancelled_by.as_deref(), &v.conversation_ref) {
        return None;
    }
    let deadline = |ended_at| TaskState {
        status: "timed_out",
        ended_at,
        end_reason: Some("deadline"),
        actor: Some("system"),
    };
    Some(match v.status {
        TaskStatus::Running if v.overdue => deadline(None),
        TaskStatus::Running => TaskState {
            status: "running",
            ended_at: None,
            end_reason: None,
            actor: None,
        },
        // The sweep has written the row: its `ended_at` is real. The overdue-running arm above stays null until then.
        TaskStatus::TimedOut => deadline(v.ended_at),
        TaskStatus::Completed => TaskState {
            status: "completed",
            ended_at: v.ended_at,
            end_reason: Some("completed"),
            actor: None,
        },
        TaskStatus::Failed => TaskState {
            status: "failed",
            ended_at: v.ended_at,
            end_reason: Some("failed"),
            actor: None,
        },
        TaskStatus::Cancelled => {
            let (reason, actor) = cap_notice::end_reason_and_actor(
                "cancelled",
                v.cancel_reason.as_deref(),
                v.cancelled_by.as_deref(),
            );
            TaskState {
                status: "cancelled",
                ended_at: v.ended_at,
                end_reason: Some(reason.as_str()),
                actor: Some(actor.as_str()),
            }
        }
    })
}

fn rfc3339(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| Value::String(t.to_rfc3339()))
}

pub(crate) async fn get_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match get_run(&state, &external_id, &headers).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn get_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: &HeaderMap,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task read refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims).await?;
    let caller = admit_caller(state, &claims, identity).await?;
    let view = task::own_view(&state.pool, &caller.capability, external_id)
        .await
        .map_err(internal("gateway task read failed"))?;
    let Some(view) = view else {
        return Err(not_found(state, &claims, &caller).await);
    };
    let Some(s) = state_view(&view) else {
        return Err(not_found(state, &claims, &caller).await);
    };
    // The vocabulary is closed in release builds too: a value outside it reads as `other` / `system`, never as stored.
    let end_reason = s.end_reason.map(|r| {
        if READ_END_REASONS.contains(&r) {
            r
        } else {
            "other"
        }
    });
    let actor = s.actor.map(|a| {
        if READ_ACTORS.contains(&a) {
            a
        } else {
            "system"
        }
    });
    let body = json!({
        "external_id": view.external_id,
        "status": s.status,
        "deadline_at": view.deadline_at.to_rfc3339(),
        "ended_at": rfc3339(s.ended_at),
        "end_reason": end_reason,
        "actor": actor,
    });
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// Body cap of `extend`: one small member.
pub(crate) const EXTEND_BODY_CAP_BYTES: usize = 1024;

const DEADLINE_RANGE: &str =
    "invalid_deadline: deadline_seconds must be an integer from 1 to 604800";
const DEADLINE_EARLIER: &str =
    "invalid_deadline: the new deadline cannot be earlier than the current one";

/// The shape of the extend body, in memory, before any database access: a JSON object with no repeated top-level key and a
/// `deadline_seconds` member, returned untyped (its value is judged by [`check_deadline`] only after the task is found and
/// known to be running). Order: not JSON, not an object, duplicate key, missing member.
pub(crate) fn parse_extend_body(body: &[u8]) -> Result<Value, Reason> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    obj.get("deadline_seconds")
        .cloned()
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: deadline_seconds is required",
        ))
}

/// The requested number of seconds since creation: a JSON integer in `1..=MAX_DEADLINE_SECONDS` whose deadline
/// (`created_at + n`) is not earlier than the current one.
pub(crate) fn check_deadline(
    created_at: DateTime<Utc>,
    current: DateTime<Utc>,
    member: &Value,
) -> Result<u64, Reason> {
    let n = member
        .as_u64()
        .filter(|n| (1..=MAX_DEADLINE_SECONDS).contains(n))
        .ok_or(Reason::InvalidRequest(DEADLINE_RANGE))?;
    let secs = i64::try_from(n).map_err(|_| Reason::InvalidRequest(DEADLINE_RANGE))?;
    if created_at + chrono::Duration::seconds(secs) < current {
        return Err(Reason::InvalidRequest(DEADLINE_EARLIER));
    }
    Ok(n)
}

/// The answer to the guarded write: the extended row, or the refusal for a task that ended (409) or whose deadline a
/// concurrent extension moved past this value (400).
pub(crate) fn extend_response(outcome: ExtendOutcome) -> Result<TaskRow, Reason> {
    match outcome {
        ExtendOutcome::Extended(row) => Ok(row),
        ExtendOutcome::NotLive => Err(Reason::TaskNotRunning),
        ExtendOutcome::Earlier => Err(Reason::InvalidRequest(DEADLINE_EARLIER)),
    }
}

/// The task's user must still be active and still hold `invoke capability:<task capability>` (the grant a task-mode call
/// needs), judged by the policy engine's dry run (no audit row per call). Otherwise `409 task_not_running`.
async fn ensure_user_may_still_run(state: &GatewayState, view: &OwnTaskView) -> Result<(), Reason> {
    let live = task::running_task(&state.pool, view.id)
        .await
        .map_err(internal("gateway task extend failed"))?
        .ok_or(Reason::TaskNotRunning)?;
    let eval = state
        .policy
        .evaluate(&AuthzRequest {
            principal: live.principal,
            verb: Verb::Invoke,
            resource: ResourceRef(format!("capability:{}", live.capability)),
            channel: Some(ChannelInstanceId(live.channel_instance.clone())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .map_err(internal("gateway task extend failed"))?;
    if eval.principal_active && matches!(eval.decision, Decision::Allow) {
        Ok(())
    } else {
        Err(Reason::TaskNotRunning)
    }
}

pub(crate) async fn extend_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match extend_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

/// Refusal order: the body shape (400, no row read), unknown or foreign or erased (404), not running (409), the value (400).
async fn extend_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task extend refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims).await?;
    let bytes = read_capped_body_with(state, &headers, body, EXTEND_BODY_CAP_BYTES).await?;
    let member = parse_extend_body(&bytes)?;
    let caller = admit_caller(state, &claims, identity).await?;
    let view = task::own_view(&state.pool, &caller.capability, external_id)
        .await
        .map_err(internal("gateway task extend failed"))?;
    let Some(view) = view.filter(|v| state_view(v).is_some()) else {
        return Err(not_found(state, &claims, &caller).await);
    };
    if view.status != TaskStatus::Running || view.overdue {
        return Err(Reason::TaskNotRunning.into());
    }
    ensure_user_may_still_run(state, &view).await?;
    let seconds = check_deadline(view.created_at, view.deadline_at, &member)?;
    let outcome = task::extend_deadline(&state.pool, view.id, seconds)
        .await
        .map_err(internal("gateway task extend failed"))?;
    let row = extend_response(outcome)?;
    // One extension audit row per task per minute: the extension itself always applies.
    if row.deadline_at != view.deadline_at
        && state
            .extend_audit_limiter
            .try_take(&view.id.0.to_string(), std::time::Instant::now())
    {
        crate::task::audit_task(
            &state.pool,
            &row,
            "allow",
            &format!("task deadline extended by capability {}", row.capability),
        )
        .await;
    }
    let body = json!({"deadline_at": row.deadline_at.to_rfc3339()});
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use kubeclaw_store::task::TaskId;

    fn view(
        status: TaskStatus,
        overdue: bool,
        reason: Option<&str>,
        by: Option<&str>,
        conv: &str,
    ) -> OwnTaskView {
        let now = Utc::now();
        OwnTaskView {
            id: TaskId(uuid::Uuid::nil()),
            external_id: "t".into(),
            status,
            overdue,
            created_at: now - Duration::hours(1),
            deadline_at: now,
            ended_at: (status != TaskStatus::Running).then_some(now),
            cancel_reason: reason.map(str::to_string),
            cancelled_by: by.map(str::to_string),
            conversation_ref: conv.into(),
        }
    }

    #[test]
    fn state_view_table() {
        let v = view(TaskStatus::Running, false, None, None, "c");
        assert_eq!(
            state_view(&v).unwrap(),
            TaskState {
                status: "running",
                ended_at: None,
                end_reason: None,
                actor: None
            }
        );
        let v = view(TaskStatus::Running, true, None, None, "c");
        assert_eq!(
            state_view(&v).unwrap(),
            TaskState {
                status: "timed_out",
                ended_at: None,
                end_reason: Some("deadline"),
                actor: Some("system")
            }
        );
        let v = view(TaskStatus::TimedOut, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("timed_out", v.ended_at, Some("deadline"), Some("system"))
        );
        let v = view(TaskStatus::Completed, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("completed", v.ended_at, Some("completed"), None)
        );
        let v = view(TaskStatus::Failed, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("failed", v.ended_at, Some("failed"), None)
        );
        // Every cancel cause goes through the notice's mapping and its result is copied.
        let causes: Vec<(Option<&str>, Option<&str>)> = vec![
            (Some("cancelled"), Some("tool:u")),
            (Some("cancelled"), Some("api:u")),
            (Some("cancelled"), Some("admin:u")),
            (Some("cancelled"), Some("capability:x")),
            (
                Some("capability_removed"),
                Some("system:capability_removed"),
            ),
            (Some("tasks_undeclared"), Some("system:tasks_undeclared")),
            (
                Some("conversation_deleted"),
                Some("system:conversation_deleted"),
            ),
            (Some("quota"), Some("system:quota")),
            (Some("anonymous"), Some("system:anonymous")),
            (Some("task_limit"), Some("system:task_limit")),
            (Some("parent_ended"), Some("system:parent_ended")),
            (None, None),
        ];
        for (reason, by) in causes {
            let v = view(TaskStatus::Cancelled, false, reason, by, "c");
            let (r, a) = cap_notice::end_reason_and_actor("cancelled", reason, by);
            let s = state_view(&v).unwrap();
            assert_eq!(s.status, "cancelled");
            assert_eq!(s.ended_at, v.ended_at);
            assert_eq!(s.end_reason, Some(r.as_str()), "{reason:?} {by:?}");
            assert_eq!(s.actor, Some(a.as_str()), "{reason:?} {by:?}");
        }
    }

    #[test]
    fn an_erased_row_has_no_view() {
        for (by, conv) in [
            (Some("system:principal_erased"), "c"),
            (Some("self:u"), "c"),
            (Some("admin:u"), "erased:principal"),
        ] {
            let v = view(TaskStatus::Cancelled, false, Some("cancelled"), by, conv);
            assert!(state_view(&v).is_none(), "{by:?} {conv}");
        }
        for by in ["admin:u", "tool:u"] {
            let v = view(
                TaskStatus::Cancelled,
                false,
                Some("cancelled"),
                Some(by),
                "c",
            );
            assert!(state_view(&v).is_some(), "{by}");
        }
    }

    #[test]
    fn the_read_vocabulary_is_closed() {
        let mut reasons = std::collections::BTreeSet::new();
        let mut actors = std::collections::BTreeSet::new();
        for status in TaskStatus::ALL {
            for overdue in [false, true] {
                for reason in [
                    None,
                    Some("cancelled"),
                    Some("capability_removed"),
                    Some("tasks_undeclared"),
                    Some("conversation_deleted"),
                    Some("quota"),
                    Some("anonymous"),
                    Some("task_limit"),
                    Some("parent_ended"),
                    Some("zzz"),
                ] {
                    for by in [
                        None,
                        Some("tool:u"),
                        Some("api:u"),
                        Some("admin:u"),
                        Some("system:x"),
                        Some("capability:x"),
                    ] {
                        let v = view(*status, overdue, reason, by, "c");
                        let s = state_view(&v).unwrap();
                        if let Some(r) = s.end_reason {
                            reasons.insert(r);
                        }
                        if let Some(a) = s.actor {
                            actors.insert(a);
                        }
                    }
                }
            }
        }
        for r in &reasons {
            assert!(READ_END_REASONS.contains(r), "{r}");
        }
        for a in &actors {
            assert!(READ_ACTORS.contains(a), "{a}");
        }
        // The notice's reasons are a subset of the read's.
        for r in [
            cap_notice::EndReason::Deadline,
            cap_notice::EndReason::Cancelled,
            cap_notice::EndReason::CapabilityRemoved,
            cap_notice::EndReason::TasksUndeclared,
            cap_notice::EndReason::ConversationDeleted,
            cap_notice::EndReason::Refused,
            cap_notice::EndReason::Other,
        ] {
            assert!(READ_END_REASONS.contains(&r.as_str()), "{}", r.as_str());
        }
        assert!(!READ_ACTORS.contains(&"capability"));
    }

    #[test]
    fn parse_extend_body_table() {
        let refused_body = |b: &str| {
            assert!(
                matches!(
                    parse_extend_body(b.as_bytes()),
                    Err(Reason::InvalidRequest(_))
                ),
                "{b}"
            )
        };
        refused_body("nope");
        refused_body("[1]");
        refused_body(r#"{"deadline_seconds": 1, "deadline_seconds": 2}"#);
        refused_body("{}");
        refused_body(r#"{"other": 1}"#);
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": 3600}"#).unwrap(),
            json!(3600)
        );
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": 3600, "extra": true}"#).unwrap(),
            json!(3600)
        );
        // The member stays untyped here.
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": "x"}"#).unwrap(),
            json!("x")
        );
    }

    #[test]
    fn check_deadline_table() {
        let created = Utc::now() - Duration::hours(2);
        let current = created + Duration::seconds(3600);
        for n in [3600, 3601, 604_800] {
            assert_eq!(check_deadline(created, current, &json!(n)), Ok(n as u64));
        }
        let range = Err(Reason::InvalidRequest(DEADLINE_RANGE));
        for v in [
            json!(0),
            json!(604_801),
            json!(3600.0),
            json!("3600"),
            json!(null),
            json!(-1),
            json!(true),
        ] {
            assert_eq!(check_deadline(created, current, &v), range, "{v}");
        }
        assert_eq!(
            check_deadline(created, current, &json!(3599)),
            Err(Reason::InvalidRequest(DEADLINE_EARLIER))
        );
        // 1 and the maximum are accepted when not earlier than the current deadline.
        assert_eq!(
            check_deadline(created, created + Duration::seconds(1), &json!(1)),
            Ok(1)
        );
    }

    #[test]
    fn the_two_deadline_refusals_have_the_code_invalid_deadline() {
        assert_eq!(
            Reason::InvalidRequest(DEADLINE_RANGE).code(),
            "invalid_deadline"
        );
        assert_eq!(
            Reason::InvalidRequest(DEADLINE_EARLIER).code(),
            "invalid_deadline"
        );
    }

    #[test]
    fn extend_response_returns_the_extended_row() {
        let now = Utc::now();
        let row = TaskRow {
            id: TaskId(uuid::Uuid::nil()),
            source: "capability".into(),
            capability: "echo".into(),
            external_id: "x".into(),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::nil()),
            channel_instance: "c".into(),
            conversation_ref: "r".into(),
            conversation_id: None,
            origin_turn_id: "t".into(),
            description: "d".into(),
            status: TaskStatus::Running,
            delivery: kubeclaw_store::task::DeliveryStatus::None,
            delivery_attempts: 0,
            delivery_reason: None,
            next_attempt_at: None,
            created_at: now,
            deadline_at: now,
            ended_at: None,
            delivered_at: None,
            cancelled_by: None,
            cancel_reason: None,
            result_is_error: None,
            result_preview: None,
            result_content: None,
            result_filtered: kubeclaw_store::task::ResultFiltered::None,
            nested_calls: 0,
            cap_notified_at: None,
            cap_notify_attempts: 0,
            cap_notify_next_at: None,
            notice_sent_at: None,
            progress_note: None,
            progress_at: None,
            origin_tool: None,
            group_id: None,
            result_pruned_at: None,
            parent_task_id: None,
            budget_tokens: None,
            budget_cost_microusd: None,
            spent_tokens: 0,
            spent_cost_microusd: 0,
            username: None,
        };
        let got = extend_response(ExtendOutcome::Extended(row.clone())).unwrap();
        assert_eq!(got.id, row.id);
        assert_eq!(got.deadline_at, row.deadline_at);
    }

    #[test]
    fn extend_response_maps_every_outcome() {
        assert_eq!(
            extend_response(ExtendOutcome::NotLive).unwrap_err(),
            Reason::TaskNotRunning
        );
        assert_eq!(
            extend_response(ExtendOutcome::Earlier).unwrap_err(),
            Reason::InvalidRequest(DEADLINE_EARLIER)
        );
    }
}
