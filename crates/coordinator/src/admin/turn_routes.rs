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

/// The turn object of a row another replica owns (HA R6): every field of [`turn_json`] is on the `turn` row; `status` is the row's state.
fn row_json(t: &kubeclaw_store::turn::TurnRow, users: &UserRefs) -> serde_json::Value {
    serde_json::json!({
        "id": t.id.to_string(),
        "channel_instance": t.channel_instance_id,
        "conversation_ref": t.conversation_ref,
        "user": users.get(t.principal_id),
        "status": t.state.as_str(),
        "created_at": timefmt::rfc3339(t.created_at),
        "started_at": timefmt::value(t.started_at),
        "cancelling": true,
    })
}

/// The bound on the row write that follows a local cancel.
const FLAG_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Records the cancel on the turn's row and notifies `kc_cancel` (HA R6), so the owning replica cancels it whether or not it is this one.
/// `Ok(None)` when no unfinished row exists.
async fn flag_row(
    state: &AdminState,
    turn_id: uuid::Uuid,
    admin: kubeclaw_store::PrincipalId,
) -> Result<Option<(StatusCode, kubeclaw_store::turn::TurnRow)>, AdminError> {
    use kubeclaw_store::turn::{request_cancel, CancelRequest};
    match request_cancel(&state.pool, turn_id, admin.0).await {
        Ok(CancelRequest::Requested(row)) => Ok(Some((StatusCode::ACCEPTED, row))),
        Ok(CancelRequest::AlreadyRequested(row)) => Ok(Some((StatusCode::OK, row))),
        Ok(CancelRequest::NotLive) => Ok(None),
        Err(e) => {
            tracing::error!(error = %e, turn = %turn_id, "recording an admin turn cancel failed");
            Err(AdminError::internal())
        }
    }
}

/// A cancel for a turn that is not live on this replica: the row decides (`202` flagged now, `200` already flagged, `404` no such turn).
async fn cancel_remote(
    state: &AdminState,
    turn_id: uuid::Uuid,
    admin: kubeclaw_store::PrincipalId,
) -> Result<(StatusCode, Json<serde_json::Value>), AdminError> {
    let (status, row) = flag_row(state, turn_id, admin)
        .await?
        .ok_or_else(|| AdminError::not_found("no such turn"))?;
    tracing::info!(
        admin = %admin.0, kind = "turn", name = %turn_id, action = "cancel",
        outcome = "remote", "admin turn cancel"
    );
    let users = UserRefs::load_after_effect(&state.pool, vec![row.principal_id]).await;
    Ok((status, Json(row_json(&row, &users))))
}

/// `POST /admin/turns/:turn_id/cancel`: cancels a running turn (its token fires; `run_turn`'s cleanup ends it `turn_cancelled` and
/// writes the audit row naming this operator) or removes a queued one (its waiting task does the same). `202` and the turn object
/// (`cancelling: true`): the turn ends within moments; `200` and the object when a cancellation is already under way. A turn that
/// is not live on this replica is cancelled through its row: the cancel is recorded there and the replica that owns it applies it
/// (`202`, or `200` when one was already recorded). A turn that is unknown or already ended is `404`.
pub async fn cancel_turn_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(turn_id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<(StatusCode, Json<serde_json::Value>), AdminError> {
    // The coordinator mints turn ids as UUIDs; anything else is a client error and is never looked up.
    let id = turn_id;
    let turn_id = turn_id.to_string();
    let local = state.turns.snapshot().into_iter().find(|t| t.turn_id == turn_id);
    let Some(mut turn) = local else {
        return cancel_remote(&state, id, principal).await;
    };
    let (was, status) = match state
        .turns
        .cancel_turn(&turn_id, Canceller::Admin(principal))
    {
        TurnCancel::Running => ("running", StatusCode::ACCEPTED),
        TurnCancel::AlreadyCancelling => ("running", StatusCode::OK),
        TurnCancel::Queued => ("queued", StatusCode::ACCEPTED),
        TurnCancel::NotFound => return cancel_remote(&state, id, principal).await,
    };
    // The local cancel stands whatever this write does; the row flag makes the cancel durable. A failure was logged by `flag_row`;
    // the write is bounded so a saturated pool cannot hold the reply.
    if tokio::time::timeout(FLAG_TIMEOUT, flag_row(&state, id, principal)).await.is_err() {
        tracing::warn!(turn = %id, "recording an admin turn cancel timed out; the local cancel stands");
    }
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
        doc("GET", "/admin/turns", "List the live turns (running and queued) of this coordinator, oldest first.", "turns")
            .paged()
            .query("user", string(), "Only turns of this user (username).")
            .ok(200, page(r("Turn"))),
        doc("GET", "/admin/turns/:turn_id", "One live turn.", "turns").ok(200, r("Turn")),
        doc("POST", "/admin/turns/:turn_id/cancel", "Cancel a turn. A turn running here is cancelled at once; any other unfinished turn is cancelled through its row (202; 200 if already requested; 404 when unknown or ended) and stops within about 2 s.", "turns")
            .ok(202, r("Turn"))
            .ok(200, r("Turn")),
    ]
}
