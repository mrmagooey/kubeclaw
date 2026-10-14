//! `GET /admin/turns` and `DELETE /admin/turns/:turn_id` (G5a,
//! docs/specs/2026-10-05-v2-turn-control.md §9). Grant kind `admin:turns`; the bootstrap
//! admin's `admin:*` covers it through the same generic matcher every `admin:<kind>` grant
//! uses -- no seed code. No escalation guard: a cancel grants nothing (same reasoning as
//! `schedule_routes.rs`). The list exposes other principals' conversation activity, so it has
//! its own grant (the `audit_routes.rs` reasoning).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;

use super::error::AdminError;
use super::pagination::{AdminQuery, Page, PageQuery};
use super::{authenticated_principal, require_admin_grant, AdminState};
use crate::turn::control::{Canceller, TurnCancel, TurnState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:turns";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

/// Order, as every admin route: auth, grant, input validation, work.
pub async fn list_turns_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let page = page.resolve()?;

    let turns = state.turns.snapshot();
    let ids: Vec<uuid::Uuid> = turns.iter().map(|t| t.principal.0).collect();
    let names: HashMap<uuid::Uuid, String> = sqlx::query_as::<_, (uuid::Uuid, String)>(
        r#"SELECT id, username FROM "user" WHERE id = ANY($1)"#,
    )
    .bind(&ids)
    .fetch_all(&state.pool)
    .await
    .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?
    .into_iter()
    .collect();
    let rows: Vec<(Vec<String>, serde_json::Value)> = turns
        .iter()
        .map(|t| {
            let json = serde_json::json!({
                "turn_id": t.turn_id,
                "channel_instance": t.key.channel_instance,
                "conversation_ref": t.key.conversation_ref,
                "principal": t.principal.0.to_string(),
                "username": names.get(&t.principal.0),
                "state": match t.state {
                    TurnState::Running => "running",
                    TurnState::Queued => "queued",
                },
                "enqueued_at": t.enqueued_at.to_rfc3339(),
                "started_at": t.started_at.map(|s| s.to_rfc3339()),
                "cancelling": t.cancelling,
            });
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

/// Cancels a running turn (its token fires; `run_turn`'s cleanup ends it `turn_cancelled` and
/// writes the audit row naming this operator) or removes a queued one (its waiting task does
/// the same). 404 for an unknown or already-ending turn.
pub async fn cancel_turn_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(turn_id): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    // The coordinator mints turn ids as UUIDs; anything else is a client error and is never
    // looked up.
    if uuid::Uuid::parse_str(&turn_id).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            "turn id must be a UUID".to_string(),
        )
            .into());
    }
    let (was, already_cancelling) = match state
        .turns
        .cancel_turn(&turn_id, Canceller::Admin(principal))
    {
        TurnCancel::Running => ("running", false),
        TurnCancel::AlreadyCancelling => ("running", true),
        TurnCancel::Queued => ("queued", false),
        TurnCancel::NotFound => {
            return Err(AdminError::not_found(format!(
                "no turn with id `{turn_id}`"
            )))
        }
    };
    tracing::info!(
        admin = %principal.0, kind = "turn", name = %turn_id, action = "cancel",
        outcome = was, "admin turn cancel"
    );
    Ok(Json(serde_json::json!({
        "turn_id": turn_id,
        "was": was,
        "already_cancelling": already_cancelling,
    })))
}
