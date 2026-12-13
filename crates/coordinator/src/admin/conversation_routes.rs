//! `GET /admin/conversations`, `DELETE /admin/conversations/:id`, `PUT /admin/conversations/:id/owner`
//! (docs/specs/2026-10-15-v2-deferred-adapter-issues.md S1, D16, D20). Grant resource `admin:conversations`.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::conversation::{self, OwnerFilter, SetHold, SetOwner};
use serde::Deserialize;

use super::error::AdminError;
use super::strict::{AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{AdminState};
use crate::channel::delete::{acquire_slot, BUSY_POLL};
use crate::turn::control::{Canceller, SlotKey};

fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %format!("{e:#}"), "admin conversation route failed");
    AdminError::internal()
}

fn parse_id(id: &str) -> Result<uuid::Uuid, AdminError> {
    uuid::Uuid::parse_str(id).map_err(|_| {
        AdminError::bad_request("invalid_id", "conversation id must be a UUID").with_field("id")
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    channel_instance: Option<String>,
    user: Option<String>,
    unowned: Option<bool>,
    #[serde(rename = "ref")]
    conversation_ref: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

pub async fn list_conversations_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let owner = match (q.user.as_deref(), q.unowned) {
        (Some(_), Some(true)) => {
            return Err(AdminError::bad_request(
                "conflicting_parameters",
                "`user` and `unowned=true` cannot be combined",
            )
            .with_field("unowned"))
        }
        (Some(name), _) => match kubeclaw_store::rbac::user_id_by_username(&state.pool, name)
            .await
            .map_err(internal)?
        {
            Some(u) => OwnerFilter::User(u),
            None => return Err(AdminError::not_found("no such user").with_field("user")),
        },
        (None, Some(true)) => OwnerFilter::None,
        (None, _) => OwnerFilter::Any,
    };
    let rows = conversation::list_conversations(
        &state.pool,
        q.channel_instance.as_deref(),
        &owner,
        q.conversation_ref.as_deref(),
        after,
        page.limit + 1,
    )
    .await
    .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    Ok(Json(page.map(|r| conversation_json(&r))))
}

pub async fn get_conversation_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = parse_id(&id)?;
    let row = conversation::get_conversation_admin(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AdminError::not_found("no such conversation").with_field("id"))?;
    Ok(Json(conversation_json(&row)))
}

/// The conversation as it is now (the answer of the two `PUT`s that change one of its fields).
async fn current(state: &AdminState, id: uuid::Uuid) -> Result<Json<serde_json::Value>, AdminError> {
    let row = conversation::get_conversation_admin(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AdminError::not_found("no such conversation").with_field("id"))?;
    Ok(Json(conversation_json(&row)))
}

fn conversation_json(r: &conversation::ConversationAdminRow) -> serde_json::Value {
    serde_json::json!({
        "id": r.id.to_string(),
        "channel_instance": r.instance,
        "ref": r.conversation_ref,
        "user": super::userref::joined(r.owner_principal, r.owner_username.as_deref(), r.owner_integration),
        "created_at": super::timefmt::rfc3339(r.created_at),
        "retention_hold": r.retention_hold,
    })
}

pub async fn delete_conversation_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let id = parse_id(&id)?;
    // Repeating a delete (the conversation is gone) or deleting an id that never existed: `204`.
    let Some((instance, conv_ref)) = conversation::conversation_slot(&state.pool, id)
        .await
        .map_err(internal)?
    else {
        super::strict::log_absent_delete("DELETE /admin/conversations/:id", &id.to_string());
        return Ok(StatusCode::NO_CONTENT);
    };
    let key = SlotKey::new(&instance, &conv_ref);
    let Some(_slot) = acquire_slot(
        &state.turns,
        &state.pool,
        &key,
        Canceller::Admin(principal),
        "delete",
        state.conversation_busy_wait,
        BUSY_POLL,
    )
    .await
    else {
        return Err(AdminError::conflict(
            "conversation_busy",
            "the conversation's turn slot could not be taken; retry",
        )
        .with_field("id"));
    };
    match conversation::erase_by_id(&state.pool, id, principal)
        .await
        .map_err(internal)?
    {
        Some(c) => {
            crate::turn::approval_row::announce_erased_approvals(&state.pool, &state.turns, &c.cancelled_approvals).await;
            if let Some(jobs) = &state.jobs {
                crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
                crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
            }
            // The erased conversation's roster members lose their activity access now, not at the next keepalive.
            state.turns.activity().notify_roster_changed(c.conversation_id);
            tracing::info!(admin = %principal.0, conversation_id = %c.conversation_id, messages = c.messages, blobs = c.blobs, conversation_members_removed = c.conversation_members_removed, rationale_scrubbed = c.rationale_scrubbed, "admin conversation erase");
            Ok(StatusCode::NO_CONTENT)
        }
        None => Ok(StatusCode::NO_CONTENT),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetHoldBody {
    hold: bool,
}

/// `PUT /admin/conversations/:id/hold` `{"hold": bool}` (docs/specs/2026-12-01-v2-data-governance.md 6.4): sets the retention hold.
/// Idempotent; one audit row per change (written by the store in the same transaction).
#[allow(clippy::result_large_err)]
pub async fn set_conversation_hold_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<SetHoldBody>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = parse_id(&id)?;
    match conversation::set_hold(&state.pool, id, body.hold, principal).await.map_err(internal)? {
        SetHold::NotFound => Err(AdminError::not_found("no such conversation").with_field("id")),
        outcome => {
            if outcome == SetHold::Changed {
                tracing::info!(admin = %principal.0, conversation_id = %id, hold = body.hold, "admin conversation retention hold changed");
            }
            current(&state, id).await
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetOwnerBody {
    username: String,
}

pub async fn set_conversation_owner_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<SetOwnerBody>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = parse_id(&id)?;
    let target: Option<(uuid::Uuid, String, String)> =
        kubeclaw_store::rbac::user_id_kind_status_by_username(&state.pool, &body.username)
            .await
            .map_err(internal)?;
    let Some((owner, kind, status)) = target else {
        return Err(
            AdminError::not_found(format!("no user named `{}`", body.username))
                .with_field("username"),
        );
    };
    if owner == kubeclaw_store::ANONYMOUS_PRINCIPAL || kind != "human" || status != "active" {
        return Err(AdminError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "owner_not_allowed",
            "the anonymous principal, service principals and disabled users cannot own a conversation",
        )
        .with_field("username"));
    }
    match conversation::set_owner(&state.pool, id, owner, principal.0)
        .await
        .map_err(internal)?
    {
        SetOwner::Set => current(&state, id).await,
        SetOwner::AlreadyOwned => Err(AdminError::conflict(
            "conversation_already_owned",
            "the conversation already has an owner",
        )
        .with_field("id")),
        SetOwner::NotFound => {
            Err(AdminError::not_found("no such conversation").with_field("id"))
        }
        SetOwner::NotOidc => Err(AdminError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "owner_not_allowed",
            "ownership binds only on oidc_jwt channel instances; setting an owner elsewhere would lock out every sender",
        )
        .with_field("id")),
        SetOwner::OwnerInactive => Err(AdminError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "owner_not_allowed",
            "the anonymous principal, service principals and disabled users cannot own a conversation",
        )
        .with_field("username")),
    }
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/admin/conversations", "List conversations, newest first.", "conversations")
            .paged()
            .query("channel_instance", string(), "Only conversations of this channel instance.")
            .query("user", string(), "Only conversations owned by this user (username); excludes `unowned`.")
            .query("unowned", boolean(), "Only conversations without an owner; excludes `user`.")
            .query("ref", string(), "Only the conversation with this external reference.")
            .ok(200, page(r("Conversation")))
            .errors(&["conflicting_parameters", "invalid_id"]),
        doc("GET", "/admin/conversations/:id", "One conversation.", "conversations").ok(200, r("Conversation")),
        doc("DELETE", "/admin/conversations/:id", "Erase a conversation and its messages (repeatable).", "conversations")
            .no_content(204)
            .errors(&["conversation_busy"]),
        doc("PUT", "/admin/conversations/:id/owner", "Set the owner of an unowned conversation on an oidc_jwt channel instance.", "conversations")
            .body(obj(vec![("username", string())]))
            .ok(200, r("Conversation"))
            .errors(&["conversation_already_owned", "owner_not_allowed"]),
        doc("PUT", "/admin/conversations/:id/hold", "Set or clear the retention hold of a conversation.", "conversations")
            .body(obj(vec![("hold", boolean())]))
            .ok(200, r("Conversation")),
    ]
}
