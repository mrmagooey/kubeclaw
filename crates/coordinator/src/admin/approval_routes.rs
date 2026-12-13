//! `GET /admin/approvals`, `GET /admin/approvals/:id` and `POST /admin/approvals/:id/deny`
//! (docs/specs/2026-11-20-v2-structured-approvals.md section 4.6). Grant kind `admin:approvals`; the bootstrap admin's
//! `admin:*` covers it through the generic matcher. The views are the user API's approval objects plus `user`, never with
//! `arguments`, and not owner-filtered. There is no admin approve: an operator can only refuse a call.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::approval_request::{self, Check, Decider, LiveOutcome};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::approval_api::{not_pending_as, check_status, decide_parked_route, internal, merged, not_found, pending_page, row_view, to_json, undecided};
use super::error::AdminError;
use super::userref::UserRefs;
use super::strict::{NoBody, AdminPath, NoParams, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{AdminState};
use crate::turn::approval::{ApprovalView, Decision, Surface};


#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListApprovalsQuery {
    user: Option<String>,
    status: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListApprovalsQuery);

/// The object with its owner as a user reference (`{id, username: null, integration: false}` once the user row is gone).
fn admin_json(view: &ApprovalView, users: &UserRefs) -> Value {
    let mut v = to_json(view);
    v["user"] = users.get(view.principal.0);
    v
}

/// The owners of `views`, in one query.
async fn users_of(state: &AdminState, views: &[ApprovalView]) -> Result<UserRefs, AdminError> {
    UserRefs::load(&state.pool, views.iter().map(|v| v.principal.0).collect()).await
}

/// `GET /admin/approvals[?user=&status=&limit=&cursor=]`: newest first. `status=pending` reads the registry; anything else
/// reads the table, with the stale-row rule of the user API.
pub async fn list_approvals_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListApprovalsQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    check_status(q.status.as_deref())?;
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let owner = match &q.user {
        Some(username) => {
            let id: Option<Uuid> = kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                .await
                .map_err(internal)?;
            Some(PrincipalId(id.ok_or_else(|| {
                AdminError::not_found("no such user").with_field("user")
            })?))
        }
        None => None,
    };
    if q.status.as_deref() == Some("pending") {
        let mut views = state.turns.approvals().pending_all();
        if let Some(o) = owner {
            views.retain(|v| v.principal == o);
        }
        // P8: the stored parked requests too (an operator may deny them); never their arguments.
        let parked = approval_request::list_parked_pending_any(&state.pool, owner.map(|o| o.0)).await.map_err(internal)?;
        let views = merged(views, parked.iter().map(|p| ApprovalView::from(&p.row)).collect());
        let page = pending_page(views, after, page.limit);
        let users = users_of(&state, &page.items).await?;
        return Ok(Json(page.map(|v| admin_json(&v, &users))));
    }
    let rows = approval_request::list_page(&state.pool, owner.map(|o| o.0), q.status.as_deref(), after, page.limit + 1)
        .await
        .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let users = UserRefs::load(&state.pool, page.items.iter().map(|r| r.principal).collect()).await?;
    let mut items = Vec::with_capacity(page.items.len());
    for r in &page.items {
        items.push(admin_json(&row_view(&state, r).await, &users));
    }
    Ok(Json(Page { items, next_cursor: page.next_cursor }))
}

/// `GET /admin/approvals/:id`: the object, never its arguments.
pub async fn get_approval_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    if let Some((view, _arguments)) = state.turns.approvals().get(id) {
        let users = users_of(&state, std::slice::from_ref(&view)).await?;
        return Ok(Json(admin_json(&view, &users)));
    }
    let row = approval_request::get(&state.pool, id).await.map_err(internal)?.ok_or_else(not_found)?;
    let users = UserRefs::load(&state.pool, vec![row.principal]).await?;
    Ok(Json(admin_json(&row_view(&state, &row).await, &users)))
}

/// `POST /admin/approvals/:id/deny`: refuses a pending approval as an operator. `200` with the recorded object, `202` when
/// the gate has not acknowledged within the ack wait, `409 not_pending`, `404`.
pub async fn deny_approval_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<(StatusCode, Json<Value>), AdminError> {
    let result = operator_deny(&state, id, principal).await;
    let outcome = match &result {
        Ok((StatusCode::ACCEPTED, _)) => "accepted",
        Ok(_) => "denied",
        Err(_) => "refused",
    };
    tracing::info!(
        admin = %principal.0, kind = "approval", name = %id, action = "deny",
        outcome = outcome, "admin approval deny"
    );
    let (status, view) = result?;
    // The deny is already delivered and recorded, so a failed lookup only leaves the user unresolved.
    let users = users_of(&state, std::slice::from_ref(&view)).await;
    Ok((status, Json(deny_body(&view, users))))
}

/// An operator's deny of `id`: live rows by the row's conditional write (an operator may only deny, by id: the digest is the stored one, as
/// the operator is never shown the arguments), parked rows in the store. `200` with the committed object, `409 not_pending`, `404`.
async fn operator_deny(state: &AdminState, id: Uuid, operator: PrincipalId) -> Result<(StatusCode, ApprovalView), AdminError> {
    let Some(row) = approval_request::get(&state.pool, id).await.map_err(internal)? else {
        return Err(not_found());
    };
    let surface = Surface::Admin(operator);
    let fields = crate::turn::approval_decide::Fields::of(Decision::Deny, &surface, "");
    let live = fields.live(id, Decider::Operator, Check::Admin, Some(&row.arguments_sha256));
    match approval_request::decide_live(&state.pool, &live).await.map_err(internal)? {
        LiveOutcome::Decided(row) => {
            crate::turn::approval_wait::decided_here(&state.turns, &state.pool, &row);
            Ok((StatusCode::OK, ApprovalView::from(&*row)))
        }
        LiveOutcome::NotPending { state } => Err(not_pending_as(&state)),
        LiveOutcome::NotFound | LiveOutcome::Mismatch => match parked_deny(state, id, operator).await? {
            Some(view) => Ok((StatusCode::OK, view)),
            None => Err(undecided(state, id, None).await),
        },
    }
}

/// Denies the parked request `id` as an operator; `Ok(None)` when there is none to deny.
async fn parked_deny(state: &AdminState, id: Uuid, operator: PrincipalId) -> Result<Option<ApprovalView>, AdminError> {
    let Some(row) = approval_request::get(&state.pool, id).await.map_err(internal)? else {
        return Ok(None);
    };
    decide_parked_route(state, id, Decision::Deny, Decider::Operator, &row.arguments_sha256, Surface::Admin(operator)).await
}

/// The deny response object; a failed user lookup leaves `user` unresolved instead of failing a decided approval.
fn deny_body(view: &ApprovalView, users: Result<UserRefs, AdminError>) -> Value {
    let users = users.unwrap_or_else(|e| {
        tracing::warn!(approval_id = %view.id, error = ?e, "user lookup after an approval deny failed");
        UserRefs::default()
    });
    admin_json(view, &users)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let status = enum_of(&super::openapi::enums::approval_statuses());
    vec![
        doc("GET", "/admin/approvals", "List every user's approvals, newest first (never with arguments).", "approvals")
            .paged()
            .query("user", string(), "Only approvals of this user (username).")
            .query("status", status, "Only approvals in this status.")
            .ok(200, page(r("AdminApproval"))),
        doc("GET", "/admin/approvals/:id", "One approval (never with arguments).", "approvals").ok(200, r("AdminApproval")),
        doc("POST", "/admin/approvals/:id/deny", "Refuse a pending approval as an operator (200 recorded, 202 when the gate has not acknowledged yet).", "approvals")
            .ok(200, r("AdminApproval"))
            .ok(202, r("AdminApproval"))
            .errors(&["not_pending", "arguments_mismatch"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turn::approval::ApprovalState;

    fn view(principal: Uuid) -> ApprovalView {
        let now = chrono::Utc::now();
        ApprovalView {
            announced: false,
            decided_by: None,
            id: Uuid::new_v4(),
            principal: PrincipalId(principal),
            state: ApprovalState::Denied,
            resolution: None,
            tool: "mail__send".into(),
            source: serde_json::json!({"kind": "registry"}),
            reasons: serde_json::json!([]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            turn_id: "t".into(),
            channel_instance: "chan".into(),
            conversation_ref: "c".into(),
            created_at: now,
            expires_at: now,
            decided_at: Some(now),
            rationale: None,
            agent_run: None,
            parked: false,
        }
    }

    #[test]
    fn deny_body_renders_an_unresolved_user_as_the_id_with_a_null_username() {
        let p = Uuid::new_v4();
        let users = UserRefs::default();
        let body = deny_body(&view(p), Ok(users));
        assert_eq!(body["user"], serde_json::json!({"id": p, "username": null, "integration": false}));
    }

    #[test]
    fn deny_body_survives_a_failed_username_lookup_with_a_null_user() {
        let v = view(Uuid::new_v4());
        let body = deny_body(&v, Err(AdminError::internal()));
        assert_eq!(body["user"]["username"], serde_json::Value::Null);
        assert_eq!(body["id"], v.id.to_string());
    }
}
