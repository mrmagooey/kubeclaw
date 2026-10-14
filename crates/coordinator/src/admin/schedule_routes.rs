//! `GET /admin/schedules`, `GET /admin/schedules/:id` and `DELETE /admin/schedules/:id` (G2,
//! docs/specs/2026-10-05-v2-schedule-lifecycle.md §5.2). Grant kind
//! `admin:schedules`; the bootstrap admin's `admin:*` covers it via the same
//! generic matcher every other `admin:<kind>` grant uses -- no seed code.
//!
//! No escalation guard: a cancel grants nothing (same reasoning as
//! `quota_routes.rs`). The list exposes OTHER principals' payloads, so it is
//! gated by its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::schedule::{self, CancelOutcome, ScheduleId, ScheduleSummary, Trigger};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, AdminQuery, Page, PageQuery};
use super::{authenticated_principal, require_admin_grant, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:schedules";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

#[derive(Deserialize)]
pub(crate) struct ListSchedulesQuery {
    user: Option<String>,
    include_cancelled: Option<bool>,
}

fn schedule_json(row: &ScheduleSummary) -> serde_json::Value {
    let trigger = match &row.trigger {
        Trigger::Cron(expr) => serde_json::json!({ "cron": expr }),
        Trigger::OneShot(at) => serde_json::json!({ "at": at.to_rfc3339() }),
    };
    serde_json::json!({
        "id": row.id.0.to_string(),
        "user_id": row.principal.0.to_string(),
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

/// Order: auth, grant, page validation (400), `user` resolution (404 if
/// the username is unknown, `quota_routes::resolve_subject`'s pattern), then
/// the keyset query (`limit + 1` rows, the extra one decides `next_cursor`).
pub async fn list_schedules_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(q): AdminQuery<ListSchedulesQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;

    let page = page.resolve()?;
    let after = parse_ts_id(&page.after)?;

    let filter = match &q.user {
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

    let rows = schedule::list_schedules_admin(
        &state.pool,
        filter,
        q.include_cancelled.unwrap_or(false),
        page.limit + 1,
        after,
    )
    .await
    .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id.0));
    Ok(Json(page.map(|r| schedule_json(&r))))
}

/// `GET /admin/schedules/:id`: one schedule (same shape as a list row, cancelled included). 400 for a non-UUID, 404 unknown.
pub async fn get_schedule_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let id = uuid::Uuid::parse_str(&id).map(ScheduleId).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "schedule id must be a UUID".to_string(),
        )
    })?;
    let row = schedule::get_schedule_admin(&state.pool, id)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?
        .ok_or_else(|| AdminError::not_found(format!("no schedule with id `{}`", id.0)))?;
    Ok(Json(schedule_json(&row)))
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
