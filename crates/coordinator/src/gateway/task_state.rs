//! `GET /v1/tasks/:external_id`: a capability reads the state of its own task.
//!
//! The handler reuses the pipeline pieces of [`super::tasks`], so an unknown id, another capability's id and an erased
//! row all leave through the one shared empty 404. The answer carries the EFFECTIVE status (a running row past its
//! deadline reads `timed_out` before the sweep writes it) and a closed end vocabulary; it never carries the cancel
//! cause, the actor identity, the description, the result or the progress note.

use super::permits::Pool;
use super::tasks::{admit_caller, check_id, check_kind_and_via, not_found, Refusal};
use super::{authenticate, internal, GatewayState};
use crate::task::cap_notice;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_store::task::{self, OwnTaskView, TaskStatus};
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
    debug_assert!(s.end_reason.is_none_or(|r| READ_END_REASONS.contains(&r)));
    debug_assert!(s.actor.is_none_or(|a| READ_ACTORS.contains(&a)));
    let body = json!({
        "external_id": view.external_id,
        "status": s.status,
        "deadline_at": view.deadline_at.to_rfc3339(),
        "ended_at": rfc3339(s.ended_at),
        "end_reason": s.end_reason,
        "actor": s.actor,
    });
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
}
