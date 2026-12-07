//! `GET /admin/turns`, `GET /admin/turns/:turn_id` and `POST /admin/turns/:turn_id/cancel` (G5a,
//! docs/specs/2026-10-05-v2-turn-control.md §9). Grant kind `admin:turns`; the bootstrap
//! admin's `admin:*` covers it through the same generic matcher every `admin:<kind>` grant
//! uses -- no seed code. No escalation guard: a cancel grants nothing (same reasoning as
//! `schedule_routes.rs`). The list exposes other principals' conversation activity, so it has
//! its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;

use super::error::AdminError;
use super::timefmt;
use super::userref::UserRefs;
use super::strict::{AdminPath, NoBody, NoParams, StrictPage, StrictQuery, strict_page};
use super::pagination::{Page};
use super::access::Authed;
use super::{AdminState};
use crate::turn::control::{Canceller, TurnCancel, TurnInfo, TurnState};


/// The turn object: `id` is the turn id, `status` is `running` or `queued`, `created_at` is when the turn was enqueued.
fn turn_json(t: &TurnInfo, users: &UserRefs) -> serde_json::Value {
    serde_json::json!({
        "id": t.turn_id,
        "channel_instance": t.key.channel_instance,
        "conversation_ref": t.key.conversation_ref,
        "user": users.get(t.principal.0),
        "status": match t.state {
            TurnState::Running => "running",
            TurnState::Queued => "queued",
        },
        "created_at": timefmt::rfc3339(t.enqueued_at),
        "started_at": timefmt::value(t.started_at),
        "cancelling": t.cancelling,
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListTurnsQuery {
    user: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListTurnsQuery);

/// Order, as every admin route: auth, grant, input validation, work.
pub async fn list_turns_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListTurnsQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;

    let mut turns = state.turns.snapshot();
    if let Some(username) = &q.user {
        let id: Option<uuid::Uuid> =
            kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                .await
                .map_err(|_| AdminError::internal())?;
        let id = id.ok_or_else(|| {
            AdminError::not_found("no such user").with_field("user")
        })?;
        turns.retain(|t| t.principal.0 == id);
    }
    let users = UserRefs::load(&state.pool, turns.iter().map(|t| t.principal.0).collect()).await?;
    let rows: Vec<(Vec<String>, serde_json::Value)> = turns
        .iter()
        .map(|t| {
            let json = turn_json(t, &users);
            // Oldest first; the zero-padded timestamp sorts lexically, the (unique) turn id breaks ties.
            let key = vec![
                format!("{:020}", t.enqueued_at.timestamp_micros()),
                t.turn_id.clone(),
            ];
            (key, json)
        })
        .collect();
    // The turn table lives in memory (a snapshot), so the keyset is applied to the snapshot.
    let page = Page::from_all(rows, &page, |(k, _)| k.clone());
    Ok(Json(Page {
        items: page.items.into_iter().map(|(_, v)| v).collect(),
        next_cursor: page.next_cursor,
    }))
}

/// `GET /admin/turns/:turn_id`: one live turn (same shape as a list row). 400 for a non-UUID, 404 unknown or already ended.
pub async fn get_turn_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(turn_id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let turn_id = turn_id.to_string();
    let turn = state
        .turns
        .snapshot()
        .into_iter()
        .find(|t| t.turn_id == turn_id)
        .ok_or_else(|| AdminError::not_found("no such turn"))?;
    let users = UserRefs::load(&state.pool, vec![turn.principal.0]).await?;
    Ok(Json(turn_json(&turn, &users)))
}

/// `POST /admin/turns/:turn_id/cancel`: cancels a running turn (its token fires; `run_turn`'s cleanup ends it `turn_cancelled` and
/// writes the audit row naming this operator) or removes a queued one (its waiting task does the same). `202` and the turn object
/// (`cancelling: true`): the turn ends within moments; `200` and the object when a cancellation is already under way. A turn that
/// is unknown or already ending is `404`: turns are live objects, an ended turn is no longer readable.
pub async fn cancel_turn_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(turn_id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<(StatusCode, Json<serde_json::Value>), AdminError> {
    // The coordinator mints turn ids as UUIDs; anything else is a client error and is never
    // looked up.
    let turn_id = turn_id.to_string();
    let mut turn = state
        .turns
        .snapshot()
        .into_iter()
        .find(|t| t.turn_id == turn_id)
        .ok_or_else(|| AdminError::not_found("no such turn"))?;
    let (was, status) = match state
        .turns
        .cancel_turn(&turn_id, Canceller::Admin(principal))
    {
        TurnCancel::Running => ("running", StatusCode::ACCEPTED),
        TurnCancel::AlreadyCancelling => ("running", StatusCode::OK),
        TurnCancel::Queued => ("queued", StatusCode::ACCEPTED),
        TurnCancel::NotFound => {
            return Err(AdminError::not_found("no such turn"))
        }
    };
    tracing::info!(
        admin = %principal.0, kind = "turn", name = %turn_id, action = "cancel",
        outcome = was, "admin turn cancel"
    );
    turn.cancelling = true;
    let users = UserRefs::load_after_effect(&state.pool, vec![turn.principal.0]).await;
    Ok((status, Json(turn_json(&turn, &users))))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/admin/turns", "List the live turns (running and queued) of this replica, oldest first.", "turns")
            .paged()
            .query("user", string(), "Only turns of this user (username).")
            .ok(200, page(r("Turn"))),
        doc("GET", "/admin/turns/:turn_id", "One live turn.", "turns").ok(200, r("Turn")),
        doc("POST", "/admin/turns/:turn_id/cancel", "Cancel a live turn (202 requested, 200 when it is already cancelling).", "turns")
            .ok(202, r("Turn"))
            .ok(200, r("Turn")),
    ]
}
