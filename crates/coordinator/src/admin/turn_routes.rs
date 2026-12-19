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

/// One live turn before it is rendered: a `turn` row (with its `cancelling`) or an in-memory turn.
enum Live {
    Row(Box<kubeclaw_store::turn::TurnRow>, bool),
    Local(TurnInfo),
}

impl Live {
    fn principal(&self) -> uuid::Uuid {
        match self {
            Live::Row(r, _) => r.principal_id,
            Live::Local(t) => t.principal.0,
        }
    }

    fn render(&self, users: &UserRefs) -> serde_json::Value {
        match self {
            Live::Row(r, cancelling) => row_json(r, users, *cancelling),
            Live::Local(t) => turn_json(t, users),
        }
    }
}

/// One list entry: its keyset key and the turn.
type Entry = (Vec<String>, Live);

/// Single mode: the zero-padded enqueue time, then the unique turn id (oldest first).
fn entry_key(at: chrono::DateTime<chrono::Utc>, id: &str) -> Vec<String> {
    vec![format!("{:020}", at.timestamp_micros()), id.to_string()]
}

/// Active mode: the zero-padded `queue_seq` (admission order, and the queue order within a conversation), then the turn id. A local
/// turn with no row yet sorts last: its row will take the next `queue_seq`.
fn seq_key(seq: Option<i64>, id: &str) -> Vec<String> {
    let seq = seq.map_or_else(|| "9".repeat(20), |s| format!("{s:020}"));
    vec![seq, id.to_string()]
}

/// Single mode: the live turns of this coordinator's in-memory table (unchanged).
fn local_entries(state: &AdminState, principal: Option<uuid::Uuid>) -> Vec<Entry> {
    let mut turns = state.turns.snapshot();
    if let Some(id) = principal {
        turns.retain(|t| t.principal.0 == id);
    }
    turns.into_iter().map(|t| (entry_key(t.enqueued_at, &t.turn_id), Live::Local(t))).collect()
}

/// Active mode (HA R11): every replica's live turns, read from the unfinished `turn` rows, so a turn queued in its row (R7: it enters a
/// replica's memory only when promoted) or running on another replica is listed on every replica, as the activity list is. A row is
/// `cancelling` when its cancel flag is set or this replica is cancelling it in memory. A local turn with no row yet (the moment between
/// taking the in-memory slot and inserting the row) is listed from memory.
async fn cluster_entries(state: &AdminState, principal: Option<uuid::Uuid>) -> Result<Vec<Entry>, AdminError> {
    let rows = kubeclaw_store::turn::live_rows(&state.pool, principal, kubeclaw_store::turn::LIVE_ROWS_MAX)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "listing the live turn rows failed");
            AdminError::internal()
        })?;
    if rows.len() as i64 >= kubeclaw_store::turn::LIVE_ROWS_MAX {
        tracing::warn!(limit = kubeclaw_store::turn::LIVE_ROWS_MAX, "the live turn list is truncated at its row limit");
    }
    let mut local: std::collections::HashMap<String, TurnInfo> = state
        .turns
        .snapshot()
        .into_iter()
        .filter(|t| principal.is_none_or(|id| t.principal.0 == id))
        .map(|t| (t.turn_id.clone(), t))
        .collect();
    let mut out: Vec<Entry> = rows
        .into_iter()
        .map(|r| {
            let id = r.id.to_string();
            let cancelling = r.cancel_requested_at.is_some() || local.remove(&id).is_some_and(|t| t.cancelling);
            (seq_key(Some(r.queue_seq), &id), Live::Row(Box::new(r), cancelling))
        })
        .collect();
    out.extend(local.into_values().map(|t| (seq_key(None, &t.turn_id), Live::Local(t))));
    Ok(out)
}

/// Order, as every admin route: auth, grant, input validation, work.
pub async fn list_turns_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListTurnsQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;

    let principal = match &q.user {
        Some(username) => {
            let id: Option<uuid::Uuid> =
                kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                    .await
                    .map_err(|_| AdminError::internal())?;
            Some(id.ok_or_else(|| {
                AdminError::not_found("no such user").with_field("user")
            })?)
        }
        None => None,
    };
    let rows = if state.turns.db_slots().is_some() {
        cluster_entries(&state, principal).await?
    } else {
        local_entries(&state, principal)
    };
    // The list is computed whole (memory, or the bounded row read), so the keyset is applied to it; only the page is rendered.
    let page = Page::from_all(rows, &page, |(k, _)| k.clone());
    let users = UserRefs::load(&state.pool, page.items.iter().map(|(_, t)| t.principal()).collect()).await?;
    Ok(Json(Page {
        items: page.items.iter().map(|(_, t)| t.render(&users)).collect(),
        next_cursor: page.next_cursor,
    }))
}

/// `GET /admin/turns/:turn_id`: one live turn (same shape as a list row). 400 for a non-UUID, 404 unknown or already ended. Active mode
/// also answers a turn of another replica or one queued in its row, from the row.
pub async fn get_turn_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(turn_id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = turn_id;
    let turn_id = turn_id.to_string();
    let local = state.turns.snapshot().into_iter().find(|t| t.turn_id == turn_id);
    // Active mode reads the row first, as the list does; single mode never reads rows.
    let row = match state.turns.db_slots() {
        Some(_) => kubeclaw_store::turn::get(&state.pool, id)
            .await
            .map_err(|e| {
                tracing::error!(error = %e, turn = %id, "reading a turn row failed");
                AdminError::internal()
            })?
            .filter(|r| r.state != kubeclaw_store::turn::TurnState::Ended),
        None => None,
    };
    if let Some(row) = row {
        let cancelling = row.cancel_requested_at.is_some() || local.is_some_and(|t| t.cancelling);
        let users = UserRefs::load(&state.pool, vec![row.principal_id]).await?;
        return Ok(Json(row_json(&row, &users, cancelling)));
    }
    let turn = local.ok_or_else(|| AdminError::not_found("no such turn"))?;
    let users = UserRefs::load(&state.pool, vec![turn.principal.0]).await?;
    Ok(Json(turn_json(&turn, &users)))
}

/// The turn object of a `turn` row (HA R6, R11): every field of [`turn_json`] is on the row; `status` is the row's state and `created_at` its
/// admission time.
fn row_json(t: &kubeclaw_store::turn::TurnRow, users: &UserRefs, cancelling: bool) -> serde_json::Value {
    serde_json::json!({
        "id": t.id.to_string(),
        "channel_instance": t.channel_instance_id,
        "conversation_ref": t.conversation_ref,
        "user": users.get(t.principal_id),
        "status": t.state.as_str(),
        "created_at": timefmt::rfc3339(t.created_at),
        "started_at": timefmt::value(t.started_at),
        "cancelling": cancelling,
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
    Ok((status, Json(row_json(&row, &users, true))))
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
        doc("GET", "/admin/turns", "List the live turns (running and queued), oldest first: those of this coordinator in single mode, those of every coordinator in active mode.", "turns")
            .paged()
            .query("user", string(), "Only turns of this user (username).")
            .ok(200, page(r("Turn"))),
        doc("GET", "/admin/turns/:turn_id", "One live turn (in active mode, of any coordinator).", "turns").ok(200, r("Turn")),
        doc("POST", "/admin/turns/:turn_id/cancel", "Cancel a turn. A turn running here is cancelled at once; any other unfinished turn is cancelled through its row (202; 200 if already requested; 404 when unknown or ended) and stops within about 2 s.", "turns")
            .ok(202, r("Turn"))
            .ok(200, r("Turn")),
    ]
}
