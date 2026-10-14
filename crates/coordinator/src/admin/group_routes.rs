//! `POST|GET /admin/groups`, `GET|DELETE /admin/groups/:name`, `GET /admin/
//! groups/:name/members`, `PUT|DELETE /admin/groups/:name/members/
//! :username` (S3-T2, docs/PROJECT-STATE.md A22 "local group membership
//! management"). Grant kind `admin:groups`, same per-kind-grant mechanism
//! as every other admin route (`admin:*` from the bootstrap admin already
//! covers it).
//!
//! Both `PUT` and `DELETE .../members/:username` are escalation-guarded
//! (A9's group analogue, security-critical -- see `kubeclaw_store::
//! identity::add_member`/`remove_member`'s own doc comments for the guard
//! and its TOCTOU-safety). Controller ruling: an earlier draft of this
//! task's brief said `DELETE` needed no dominance check ("revocation"),
//! citing `binding_routes.rs`'s "unbinding" as precedent -- but that
//! precedent (`rbac::delete_binding`) IS dominance-guarded, for exactly
//! the reason that also applies here (an `admin:groups`-only actor could
//! otherwise strip a rival admin's access by removing them from a group
//! bound to a role that outranks the actor), so `DELETE` carries the same
//! guard as `PUT`, not a carve-out.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_policy::PermissionSet;
use kubeclaw_store::identity::{self, AddMemberOutcome, CreateGroupOutcome};
use kubeclaw_store::rbac::Permission;
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::escalation::{self, NotDominated};
use super::pagination::{AdminQuery, Page, PageQuery};
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:groups";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

/// Builds the `check` closure `add_group_member_route` passes to
/// `identity::add_member`: given the UNION of every role bound to the
/// target group (loaded fresh, under lock, by `add_member` itself), does
/// `actor_grants` dominate them? Mirrors `binding_routes.rs`'s own
/// `dominance_check` exactly -- same shared `escalation::not_dominated`
/// underneath, just a different target permission set.
fn dominance_check(
    actor_grants: PermissionSet,
) -> impl FnOnce(&[Permission]) -> anyhow::Result<()> {
    move |permissions| {
        let target = escalation::to_permission_set(permissions);
        if let Some(err) = escalation::not_dominated(&actor_grants, &target) {
            return Err(err.into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateGroupRequest {
    name: String,
}

/// `POST /admin/groups`: create a local group. No escalation guard -- a
/// brand-new, unbound group grants nothing (see `identity::create_group`'s
/// own doc comment).
pub async fn create_group_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<CreateGroupRequest>,
) -> Result<(StatusCode, Json<GroupResponse>), AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    match identity::create_group(&state.pool, &body.name).await {
        Ok(CreateGroupOutcome::Created(_)) => {
            // `body.name` just passed `validate_group_name` (the same
            // charset `valid_username` enforces), so `%` (Display) is safe
            // here -- unlike a username, a group name can never carry an
            // OIDC-provisioned, unrestricted value.
            tracing::info!(admin = %principal.0, kind = "group", name = %body.name, action = "create", "admin group create");
            Ok((
                StatusCode::CREATED,
                Json(load_group(&state, &body.name).await?),
            ))
        }
        Ok(CreateGroupOutcome::NameTaken) => Err((
            StatusCode::CONFLICT,
            format!("group {:?} already exists", body.name),
        )
            .into()),
        Err(e) if e.downcast_ref::<identity::InvalidGroupName>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

#[derive(Serialize)]
pub(crate) struct GroupResponse {
    name: String,
    local_members: i64,
    idp_members: i64,
}

impl From<identity::GroupSummary> for GroupResponse {
    fn from(g: identity::GroupSummary) -> Self {
        GroupResponse {
            name: g.name,
            local_members: g.local_members,
            idp_members: g.idp_members,
        }
    }
}

async fn load_group(state: &AdminState, name: &str) -> Result<GroupResponse, AdminError> {
    identity::list_groups(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .find(|g| g.name == name)
        .map(GroupResponse::from)
        .ok_or_else(|| AdminError::not_found(format!("no group named `{name}`")))
}

/// `GET /admin/groups/:name`: one group with its member counts. 404 unknown.
pub async fn get_group_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<GroupResponse>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    Ok(Json(load_group(&state, &name).await?))
}

/// `GET /admin/groups`: every group, with local/IdP member counts. No
/// escalation guard -- a read carries no escalation risk, same reasoning
/// as `list_roles_route`/`list_quota_route`.
pub async fn list_groups_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<GroupResponse>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    let groups = identity::list_groups(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(GroupResponse::from)
        .collect();
    Ok(Json(Page::from_all(groups, &page, |g| {
        vec![g.name.clone()]
    })))
}

/// `DELETE /admin/groups/:name`: 204, 404 unknown, 409 while any role is
/// still bound to it (naming every such role).
pub async fn delete_group_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    match identity::delete_group(&state.pool, &name).await {
        Ok(true) => {
            tracing::info!(admin = %principal.0, kind = "group", name = ?name, action = "delete", "admin group delete");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(AdminError::not_found(format!("no group named `{name}`"))),
        Err(e) if e.downcast_ref::<identity::GroupBoundByRoles>().is_some() => {
            let err = e.downcast_ref::<identity::GroupBoundByRoles>().unwrap();
            Err((StatusCode::CONFLICT, err.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

#[derive(Serialize)]
pub(crate) struct GroupMemberResponse {
    username: String,
    source: String,
}

impl From<identity::GroupMemberRow> for GroupMemberResponse {
    fn from(m: identity::GroupMemberRow) -> Self {
        GroupMemberResponse {
            username: m.username,
            source: m.source,
        }
    }
}

/// `GET /admin/groups/:name/members`: a page of `{username, source}`. 404 unknown
/// group. No escalation guard -- a read.
pub async fn list_group_members_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<GroupMemberResponse>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    identity::get_group_members(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(|members| {
            let members = members.into_iter().map(GroupMemberResponse::from).collect();
            // (username, source): a username can appear once per source.
            Json(Page::from_all(members, &page, |m| {
                vec![m.username.clone(), m.source.clone()]
            }))
        })
        .ok_or_else(|| AdminError::not_found(format!("no group named `{name}`")))
}

/// `PUT /admin/groups/:name/members/:username` (S3-T2, security-critical):
/// adds `username` to group `name` with `source = 'local'`, idempotent.
/// Escalation-guarded -- see this module's own doc comment and
/// `identity::add_member`'s for the guard's construction and TOCTOU-safety.
/// Order: auth, grant, actor's own effective grants (fail-closed: a 500 on
/// `Err`, never proceeds as if the actor held everything), then
/// `identity::add_member` with a `check` closure built from those grants.
pub async fn add_group_member_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((name, username)): Path<(String, String)>,
) -> Result<(StatusCode, Json<GroupMemberResponse>), AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;

    let member = GroupMemberResponse {
        username: username.clone(),
        source: "local".to_string(),
    };
    let result =
        identity::add_member(&state.pool, &name, &username, dominance_check(actor_grants)).await;

    match result {
        Ok(AddMemberOutcome::Added) => {
            // `username` is `?` (Debug), not `%`: an existing username is
            // not guaranteed charset-safe (an OIDC-provisioned one embeds an
            // unrestricted verified-claim subject) -- same reasoning
            // `set_password_route`'s own log line documents. `name` (the
            // group) is likewise `?` here since this route never itself
            // validated it (only `create_group_route` does).
            tracing::info!(
                admin = %principal.0, kind = "group_member", group = ?name,
                username = ?username, action = "add", outcome = "added",
                "admin group member add"
            );
            Ok((StatusCode::CREATED, Json(member)))
        }
        Ok(AddMemberOutcome::AlreadyMember) => Ok((StatusCode::OK, Json(member))),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            let target = format!("{name}/{username}");
            escalation::log_refusal(principal, "group_member", &target, "add", err);
            Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ))
        }
        Err(e) if e.downcast_ref::<identity::UnknownGroup>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<identity::UnknownUsername>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()).into())
        }
        Err(e)
            if e.downcast_ref::<kubeclaw_store::rbac::ServicePrincipalRefused>()
                .is_some() =>
        {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

/// `DELETE /admin/groups/:name/members/:username` (S3-T2): removes
/// `username`'s LOCAL membership. **Escalation-guarded**, symmetric with
/// `PUT` -- see this module's own doc comment and `identity::
/// remove_member`'s for the controller ruling that corrected this task's
/// original brief (removal is exactly as dominance-sensitive as addition:
/// an actor could otherwise strip a rival admin's access via a group
/// membership they hold no grant to touch). Order: auth, grant, actor's
/// own effective grants (fail-closed: a 500 on `Err`, never proceeds as
/// if the actor held everything), then `identity::remove_member` with a
/// `check` closure built from those grants -- same `dominance_check`
/// helper `add_group_member_route` uses. 404 if not a member (or the
/// group/user is unknown -- indistinguishable from "not a member" by
/// design, same "missing row, not an error" convention `identity::
/// remove_member` itself follows). 409 if the only membership row is
/// IdP-sourced, naming the issuer.
pub async fn remove_group_member_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((name, username)): Path<(String, String)>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;

    let result =
        identity::remove_member(&state.pool, &name, &username, dominance_check(actor_grants)).await;

    match result {
        Ok(true) => {
            tracing::info!(
                admin = %principal.0, kind = "group_member", group = ?name,
                username = ?username, action = "remove", "admin group member remove"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(AdminError::not_found(format!(
            "`{username}` is not a member of group `{name}`"
        ))),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            let target = format!("{name}/{username}");
            escalation::log_refusal(principal, "group_member", &target, "remove", err);
            Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ))
        }
        Err(e)
            if e.downcast_ref::<identity::GroupMemberManagedByIdp>()
                .is_some() =>
        {
            let err = e
                .downcast_ref::<identity::GroupMemberManagedByIdp>()
                .unwrap();
            Err((StatusCode::CONFLICT, err.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}
