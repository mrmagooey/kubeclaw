//! `GET /admin/tasks`, `GET /admin/tasks/:id` and `DELETE /admin/tasks/:id` (G5b,
//! docs/specs/2026-10-06-v2-background-tasks.md §11.2). Grant kind `admin:tasks`; the bootstrap admin's
//! `admin:*` covers it through the same generic matcher every `admin:<kind>` grant uses -- no seed code.
//! No escalation guard: a cancel grants nothing. The list exposes OTHER principals' task descriptions and
//! result previews, so it has its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::task::{self, CancelTaskOutcome, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminState};

const GRANT: &str = "admin:tasks";

fn no_body(status: StatusCode) -> (StatusCode, String) {
    (status, String::new())
}

/// A store failure becomes a bodiless 500; the cause is logged, never sent to the client.
fn internal(e: impl std::fmt::Display) -> (StatusCode, String) {
    tracing::error!(error = %e, "admin task route failed");
    no_body(StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Deserialize)]
pub(crate) struct ListTasksQuery {
    principal: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// One entry of the admin views. The list never carries `result_content`; `GET :id` adds it while retained.
fn task_json(row: &TaskRow) -> serde_json::Value {
    serde_json::json!({
        "id": row.id.0.to_string(),
        "source": row.source,
        "capability": row.capability,
        "external_id": row.external_id,
        "principal": row.principal.0.to_string(),
        "username": row.username,
        "channel_instance": row.channel_instance,
        "conversation_ref": row.conversation_ref,
        "origin_turn_id": row.origin_turn_id,
        "description": row.description,
        "status": row.status.as_str(),
        "delivery": row.delivery.as_str(),
        "delivery_attempts": row.delivery_attempts,
        "delivery_reason": row.delivery_reason,
        "created_at": row.created_at.to_rfc3339(),
        "deadline_at": row.deadline_at.to_rfc3339(),
        "ended_at": row.ended_at.map(|t| t.to_rfc3339()),
        "delivered_at": row.delivered_at.map(|t| t.to_rfc3339()),
        "cancelled_by": row.cancelled_by,
        "result_is_error": row.result_is_error,
        "result_preview": row.result_preview,
        "nested_calls": row.nested_calls,
    })
}

fn parse_id(id: &str) -> Result<TaskId, (StatusCode, String)> {
    uuid::Uuid::parse_str(id).map(TaskId).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "task id must be a UUID".to_string(),
        )
    })
}

/// Order, as every admin route: auth, grant, input validation (400), `principal` resolution (404 for an
/// unknown username), then the query. Fetches `limit + 1` to compute `has_more`.
pub async fn list_tasks_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Query(q): Query<ListTasksQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    let (limit, offset) = validation::schedule_page(q.limit, q.offset)
        .map_err(|msg| (StatusCode::BAD_REQUEST, msg.to_string()))?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(
            TaskStatus::parse(s)
                .ok_or_else(|| (StatusCode::BAD_REQUEST, "unknown status".to_string()))?,
        ),
    };
    let filter = match &q.principal {
        Some(username) => {
            let id: Option<uuid::Uuid> =
                sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                    .bind(username)
                    .fetch_optional(&state.pool)
                    .await
                    .map_err(internal)?;
            Some(PrincipalId(
                id.ok_or_else(|| no_body(StatusCode::NOT_FOUND))?,
            ))
        }
        None => None,
    };
    let mut rows = task::list_tasks_admin(&state.pool, filter, status, limit + 1, offset)
        .await
        .map_err(internal)?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok(Json(serde_json::json!({
        "tasks": rows.iter().map(task_json).collect::<Vec<_>>(),
        "limit": limit,
        "offset": offset,
        "has_more": has_more,
    })))
}

pub async fn get_task_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;
    let id = parse_id(&id)?;
    let row = task::get_task(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| no_body(StatusCode::NOT_FOUND))?;
    let username: Option<String> =
        sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
            .bind(row.principal.0)
            .fetch_optional(&state.pool)
            .await
            .map_err(internal)?;
    let mut v = task_json(&TaskRow {
        username,
        ..row.clone()
    });
    v["result_content"] = row
        .result_content
        .clone()
        .unwrap_or(serde_json::Value::Null);
    Ok(Json(v))
}

/// Cancel, idempotent: a running task becomes `cancelled`; any other status is reported as it is and left
/// alone (a pending delivery included). The audit trail is the `info` line naming the operator, the
/// `authz_audit` row under `task:<id>` and the durable `cancelled_by = 'admin:<operator>'`.
pub async fn cancel_task_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;
    let id = parse_id(&id)?;
    let outcome = task::admin_cancel_task(&state.pool, id, principal)
        .await
        .map_err(internal)?;
    let (status, already_finished) = match outcome {
        CancelTaskOutcome::Cancelled => {
            if let Ok(Some(row)) = task::get_task(&state.pool, id).await {
                crate::task::audit_task(
                    &state.pool,
                    row.principal,
                    row.id,
                    &row.capability,
                    "allow",
                    &format!("task cancelled by admin {}", principal.0),
                )
                .await;
            }
            ("cancelled", false)
        }
        CancelTaskOutcome::AlreadyFinished(s) => (s.as_str(), true),
        CancelTaskOutcome::NotFound => return Err(no_body(StatusCode::NOT_FOUND)),
    };
    tracing::info!(
        admin = %principal.0, kind = "task", name = %id.0, action = "cancel",
        outcome = status, "admin task cancel"
    );
    Ok(Json(serde_json::json!({
        "id": id.0.to_string(), "status": status, "already_finished": already_finished,
    })))
}
