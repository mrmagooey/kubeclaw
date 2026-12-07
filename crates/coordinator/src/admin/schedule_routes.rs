//! `GET /admin/schedules`, `GET /admin/schedules/:id` and `POST /admin/schedules/:id/cancel` (G2,
//! docs/specs/2026-10-05-v2-schedule-lifecycle.md §5.2). Grant kind
//! `admin:schedules`; the bootstrap admin's `admin:*` covers it via the same
//! generic matcher every other `admin:<kind>` grant uses -- no seed code.
//!
//! No escalation guard: a cancel grants nothing (same reasoning as
//! `quota_routes.rs`). The list exposes OTHER principals' payloads, so it is
//! gated by its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::schedule::{self, CancelOutcome, ScheduleId, ScheduleSummary, Trigger};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::error::AdminError;
use super::timefmt;
use super::userref::UserRefs;
use super::strict::{AdminPath, NoBody, NoParams, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{AdminState};


#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListSchedulesQuery {
    user: Option<String>,
    include_cancelled: Option<bool>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListSchedulesQuery);

fn schedule_json(row: &ScheduleSummary, users: &UserRefs) -> serde_json::Value {
    let trigger = match &row.trigger {
        Trigger::Cron(expr) => serde_json::json!({ "cron": expr }),
        Trigger::OneShot(at) => serde_json::json!({ "at": timefmt::rfc3339(*at) }),
    };
    serde_json::json!({
        "id": row.id.0.to_string(),
        "user": users.get(row.principal.0),
        "channel_instance": row.channel_instance,
        "conversation_ref": row.conversation_ref,
        "trigger": trigger,
        "next_fire_at": timefmt::value(row.next_fire_at),
        "payload": row.payload,
        "status": row.status().as_str(),
        "failed_reason": row.failed_reason,
        "pending_delivery": row.pending_delivery,
        "created_at": timefmt::rfc3339(row.created_at),
        "cancelled_at": timefmt::value(row.cancelled_at),
        "cancelled_by": users.actor(row.cancelled_by.as_deref()),
    })
}

/// Order: auth, grant, page validation (400), `user` resolution (404 if
/// the username is unknown, `quota_routes::resolve_subject`'s pattern), then
/// the keyset query (`limit + 1` rows, the extra one decides `next_cursor`).
pub async fn list_schedules_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListSchedulesQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;

    let filter = match &q.user {
        Some(username) => {
            let id: Option<uuid::Uuid> =
                kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                    .await
                    .map_err(|_| AdminError::internal())?;
            Some(PrincipalId(id.ok_or_else(|| {
                AdminError::not_found("no such user").with_field("user")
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
    .map_err(|_| AdminError::internal())?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id.0));
    let users = users_of(&state, &page.items).await?;
    Ok(Json(page.map(|r| schedule_json(&r, &users))))
}

/// `GET /admin/schedules/:id`: one schedule (same shape as a list row, cancelled included). 400 for a non-UUID, 404 unknown.
pub async fn get_schedule_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let row = load_schedule(&state, ScheduleId(id)).await?;
    let users = users_of(&state, std::slice::from_ref(&row)).await?;
    Ok(Json(schedule_json(&row, &users)))
}

/// The schedule row of `id` (the loader of the read and of the cancel's answer): 404 when unknown.
async fn load_schedule(state: &AdminState, id: ScheduleId) -> Result<ScheduleSummary, AdminError> {
    schedule::get_schedule_admin(&state.pool, id)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found(format!("no schedule with id `{}`", id.0)))
}

/// The owners and cancelling users of `rows`, in one lookup.
async fn users_of(state: &AdminState, rows: &[ScheduleSummary]) -> Result<UserRefs, AdminError> {
    let mut ids = Vec::new();
    for r in rows {
        ids.push(r.principal.0);
        ids.extend(r.cancelled_by.as_deref().and_then(super::userref::actor_user));
    }
    UserRefs::load(&state.pool, ids).await
}

/// `POST /admin/schedules/:id/cancel`: soft cancel, idempotent: `200` and the schedule object (unchanged when it was already cancelled),
/// `404` unknown. The product has no hard delete of a schedule, so there is no `DELETE`. The audit trail is one `info` line naming the
/// operator (the existing admin-mutation mechanism), the `authz_audit` row the access middleware's grant check writes, and the durable
/// `cancelled_by = 'admin:<operator>'` the store records.
pub async fn cancel_schedule_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = ScheduleId(id);

    let outcome = schedule::admin_cancel_schedule(&state.pool, id, principal)
        .await
        .map_err(|_| AdminError::internal())?;
    let outcome_str = match outcome {
        CancelOutcome::Cancelled => "cancelled",
        CancelOutcome::AlreadyCancelled => "already_cancelled",
        CancelOutcome::NotFound => {
            return Err(AdminError::not_found("no such schedule"))
        }
    };
    tracing::info!(
        admin = %principal.0, kind = "schedule", name = %id.0, action = "cancel",
        outcome = outcome_str, "admin schedule cancel"
    );
    // The cancel has taken effect: a failed user lookup falls back to unresolved references instead of an error answer.
    let row = load_schedule(&state, id).await?;
    let ids = std::iter::once(row.principal.0)
        .chain(row.cancelled_by.as_deref().and_then(super::userref::actor_user))
        .collect();
    let users = UserRefs::load_after_effect(&state.pool, ids).await;
    Ok(Json(schedule_json(&row, &users)))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/admin/schedules", "List every user's schedules, newest first.", "schedules")
            .paged()
            .query("user", string(), "Only schedules of this user (username).")
            .query("include_cancelled", boolean(), "Also cancelled schedules.")
            .ok(200, page(r("Schedule"))),
        doc("GET", "/admin/schedules/:id", "One schedule.", "schedules").ok(200, r("Schedule")),
        doc("POST", "/admin/schedules/:id/cancel", "Cancel a schedule (repeatable).", "schedules").ok(200, r("Schedule")),
    ]
}
