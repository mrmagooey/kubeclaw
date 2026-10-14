//! `GET /admin/schedules` and `DELETE /admin/schedules/:id` (G2,
//! docs/specs/2026-10-05-v2-schedule-lifecycle.md §5.2). Grant kind
//! `admin:schedules`; the bootstrap admin's `admin:*` covers it via the same
//! generic matcher every other `admin:<kind>` grant uses -- no seed code.
//!
//! No escalation guard: a cancel grants nothing (same reasoning as
//! `quota_routes.rs`). The list exposes OTHER principals' payloads, so it is
//! gated by its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::schedule::{self, CancelOutcome, ScheduleId, ScheduleSummary, Trigger};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::error::AdminError;
use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:schedules";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

#[derive(Deserialize)]
pub(crate) struct ListSchedulesQuery {
    principal: Option<String>,
    include_cancelled: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

fn schedule_json(row: &ScheduleSummary) -> serde_json::Value {
    let trigger = match &row.trigger {
        Trigger::Cron(expr) => serde_json::json!({ "cron": expr }),
        Trigger::OneShot(at) => serde_json::json!({ "at": at.to_rfc3339() }),
    };
    serde_json::json!({
        "id": row.id.0.to_string(),
        "principal": row.principal.0.to_string(),
        "username": row.username,
        "channel_instance": row.channel_instance,
        "conversation_ref": row.conversation_ref,
        "trigger": trigger,
        "next_fire_at": row.next_fire_at.map(|t| t.to_rfc3339()),
        "payload": row.payload,
        "status": row.status().as_str(),
        "failed_reason": row.failed_reason,
        "pending_delivery": row.pending_delivery,
        "created_at": row.created_at.to_rfc3339(),
        "cancelled_at": row.cancelled_at.map(|t| t.to_rfc3339()),
        "cancelled_by": row.cancelled_by,
    })
}

/// Order: auth, grant, page validation (400), `principal` resolution (404 if
/// the username is unknown, `quota_routes::resolve_subject`'s pattern), then
/// the query. Fetches `limit + 1` to compute `has_more`.
pub async fn list_schedules_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Query(q): Query<ListSchedulesQuery>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;

    let (limit, offset) = validation::schedule_page(q.limit, q.offset)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg.to_string()))?;

    let filter = match &q.principal {
        Some(username) => {
            let id: Option<uuid::Uuid> =
                sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                    .bind(username)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
            Some(PrincipalId(id.ok_or_else(|| {
                AdminError::not_found(format!("no user named `{username}`")).with_field("user")
            })?))
        }
        None => None,
    };

    let mut rows = schedule::list_schedules_admin(
        &state.pool,
        filter,
        q.include_cancelled.unwrap_or(false),
        limit + 1,
        offset,
    )
    .await
    .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);

    Ok(Json(serde_json::json!({
        "schedules": rows.iter().map(schedule_json).collect::<Vec<_>>(),
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

/// Soft cancel, idempotent. The audit trail is one `info` line naming the
/// operator (the existing admin-mutation mechanism), the `authz_audit` row
/// `require_admin_grant` writes, and the durable `cancelled_by =
/// 'admin:<operator>'` the store records.
pub async fn cancel_schedule_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    let id = uuid::Uuid::parse_str(&id).map(ScheduleId).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "schedule id must be a UUID".to_string(),
        )
    })?;

    let outcome = schedule::admin_cancel_schedule(&state.pool, id, principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let (already_cancelled, outcome_str) = match outcome {
        CancelOutcome::Cancelled => (false, "cancelled"),
        CancelOutcome::AlreadyCancelled => (true, "already_cancelled"),
        CancelOutcome::NotFound => {
            return Err(AdminError::not_found(format!(
                "no schedule with id `{}`",
                id.0
            )))
        }
    };
    tracing::info!(
        admin = %principal.0, kind = "schedule", name = %id.0, action = "cancel",
        outcome = outcome_str, "admin schedule cancel"
    );
    Ok(Json(serde_json::json!({
        "id": id.0.to_string(),
        "status": "cancelled",
        "already_cancelled": already_cancelled,
    })))
}
