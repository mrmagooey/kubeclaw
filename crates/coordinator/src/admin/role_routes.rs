//! `PUT|GET|DELETE /admin/roles/:name`, `GET /admin/roles` (spec A5/A6/A9).
//! `PUT`'s escalation guard is the property this file exists to enforce:
//! creating or replacing a role's permission set requires the actor to
//! already, effectively, hold every permission the role would grant --
//! otherwise any `admin:roles` holder could mint `admin:*` for themselves.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::rbac::{
    self, GroupSuperuserRefused, InvalidPermission, InvalidRoleName, Permission, ProtectedRole,
    Role, RolePutOutcome,
};
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::escalation::{self, NotDominated};
use super::pagination::{Page};
use super::access::Authed;
use super::{AdminState};


#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutRoleRequest {
    permissions: Vec<PermissionWire>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PermissionWire {
    verb: String,
    resource: String,
}

fn log_role_put(
    admin: &kubeclaw_store::PrincipalId,
    name: &str,
    outcome: &RolePutOutcome,
    new: &[Permission],
) {
    let outcome_str = match outcome {
        RolePutOutcome::Created => "created",
        RolePutOutcome::Updated { .. } => "updated",
    };
    tracing::info!(admin = %admin.0, kind = "role", name = %name, action = "put", outcome = outcome_str, "admin rbac put");
    if let RolePutOutcome::Updated { old_permissions } = outcome {
        if old_permissions != new {
            tracing::info!(
                admin = %admin.0, kind = "role", name = %name,
                old_permissions = ?old_permissions, new_permissions = ?new,
                "admin rbac permission diff"
            );
        }
    }
}

/// A9: the escalation guard. `permissions` is the DESIRED (post-write)
/// permission set -- `dominates` is checked against what the role WOULD
/// grant. The guard runs (and can refuse with 403) before
/// `rbac::put_role_as` is ever called, so a refused PUT never touches the row.
/// F5: the role's CURRENT set must be dominated as well, checked inside
/// `rbac::put_role_as` under the role lock before any write.
pub async fn put_role_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<PutRoleRequest>,
) -> Result<(StatusCode, Json<RoleResponse>), AdminError> {
    if rbac::is_protected_role_name(&name) {
        return Err(AdminError::conflict(
            "protected_role",
            "the role is protected",
        ));
    }
    // C3 (review follow-up): validate the role name itself here, BEFORE
    // computing effective grants and running the dominance check --
    // previously `valid_role_name` only ran inside `rbac::put_role`, AFTER
    // the escalation guard below, so a malformed name paid for a full
    // `effective_grants` round-trip (and, for a refused actor, an
    // escalation-guard warn log naming a role that was never going to be
    // writable anyway) before ever being rejected. `rbac::put_role`'s own
    // check stays as defence in depth -- this is a fast-path, not a
    // replacement for it.
    if !rbac::valid_role_name(&name) {
        return Err(AdminError::bad_request(
            "invalid_role_name",
            "the role name must be 1-64 characters, lowercase alphanumeric, '_' or '-' only",
        )
        .with_field("name"));
    }
    let permissions: Vec<Permission> = body
        .permissions
        .into_iter()
        .map(|p| Permission {
            verb: p.verb,
            resource: p.resource,
        })
        .collect();
    for (i, p) in permissions.iter().enumerate() {
        if !rbac::valid_verb(&p.verb) {
            return Err(AdminError::bad_request(
                "invalid_verb",
                "the verb is not valid (expected invoke, read or admin)",
            )
            .with_field(format!("permissions[{i}].verb")));
        }
        if !rbac::valid_resource_string(&p.resource) {
            return Err(AdminError::bad_request(
                "invalid_resource",
                "the resource is not a valid resource string",
            )
            .with_field(format!("permissions[{i}].resource")));
        }
        if matches!(p.verb.as_str(), "admin" | "read") {
            if let Err(message) = super::grants::check_admin_resource(&p.resource) {
                return Err(AdminError::bad_request("unknown_admin_resource", message)
                    .with_field(format!("permissions[{i}].resource")));
            }
        }
    }

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| AdminError::internal())?;
    let target = escalation::to_permission_set(&permissions);
    if let Some(err) = escalation::not_dominated(&actor_grants, &target) {
        escalation::log_refusal(&state.pool, principal, "role", &name, "put", &err).await;
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }

    // F5 (docs/reviews/2026-12-06-rbac-review-triage.md): the CURRENT set must be dominated too (checked by the store under the role
    // lock), or a narrow roles admin could empty a role that outranks them.
    let check_old = move |old: &[Permission]| match escalation::not_dominated(&actor_grants, &escalation::to_permission_set(old)) {
        Some(err) => Err(err.into()),
        None => Ok(()),
    };
    match rbac::put_role_as(&state.pool, &name, &permissions, check_old, Some(principal.0)).await {
        Ok(outcome) => {
            let status = match outcome {
                RolePutOutcome::Created => StatusCode::CREATED,
                RolePutOutcome::Updated { .. } => StatusCode::OK,
            };
            log_role_put(&principal, &name, &outcome, &permissions);
            let stored = rbac::get_role(&state.pool, &name)
                .await
                .map_err(|_| AdminError::internal())?
                .ok_or_else(AdminError::internal)?;
            Ok((status, Json(stored.into())))
        }
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            escalation::log_refusal(&state.pool, principal, "role", &name, "put", err).await;
            Err(AdminError::forbidden_because("escalation_refused", err.to_string()))
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => Err(AdminError::conflict(
            "protected_role",
            "the role is protected",
        )),
        Err(e) if e.downcast_ref::<InvalidPermission>().is_some() => {
            Err(AdminError::bad_request("invalid_permission", "a permission of the role does not validate").with_field("permissions"))
        }
        Err(e) if e.downcast_ref::<InvalidRoleName>().is_some() => {
            Err(AdminError::bad_request("invalid_role_name", "the role name does not match the naming rules").with_field("name"))
        }
        Err(e) if e.downcast_ref::<GroupSuperuserRefused>().is_some() => {
            Err(AdminError::conflict("group_superuser_refused", e.to_string()))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

#[derive(Serialize)]
pub(crate) struct RoleResponse {
    name: String,
    permissions: Vec<PermissionWire>,
}

impl From<Role> for RoleResponse {
    fn from(r: Role) -> Self {
        RoleResponse {
            name: r.name,
            permissions: r
                .permissions
                .into_iter()
                .map(|p| PermissionWire {
                    verb: p.verb,
                    resource: p.resource,
                })
                .collect(),
        }
    }
}

pub async fn get_role_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<RoleResponse>, AdminError> {
    rbac::get_role(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .map(|r| Json(r.into()))
        .ok_or_else(|| AdminError::not_found("no such role"))
}

pub async fn list_roles_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<RoleResponse>>, AdminError> {
    let page = q.page().resolve()?;
    let roles = rbac::list_roles(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(RoleResponse::from)
        .collect();
    Ok(Json(Page::from_all(roles, &page, |r| vec![r.name.clone()])))
}

/// A9 fix round 2 (controller ruling): DELETE is guarded by the same
/// escalation check as PUT -- an actor may only create, change, OR DELETE
/// a role they dominate. Without this, an `admin:roles`-only holder could
/// delete privileged roles (and every binding cascading from them) out
/// from under principals who outrank them.
///
/// A9 fix round 3 (TOCTOU fix): the dominance check against the role's
/// CURRENT permissions is no longer done by this route reading the role
/// separately (via `get_role`, unlocked) before calling
/// `rbac::delete_role` -- a concurrent `put_role` widening the same role
/// (e.g. adding the literal `(admin, admin:*)` grant) could commit in the
/// gap between that read and `delete_role`'s own lock acquisition,
/// deleting a role the actor never actually dominated. Instead, the check
/// is passed to `rbac::delete_role` as a closure that only runs AFTER that
/// function has taken the `role:<name>` lock and loaded the permissions
/// under it, so it always sees the latest committed set. Only the actor's
/// OWN effective grants are computed here, before the store call -- that
/// part is fail-closed exactly as before (a `Err` from `effective_grants`
/// refuses with 500, never proceeds as if the actor held everything).
/// Order: auth, grant, protected-name refusal, compute actor grants
/// (fail-closed), then `rbac::delete_role` (404 if missing, 403 naming the
/// uncovered grant via `first_uncovered` if not dominated, else delete).
pub async fn delete_role_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    if rbac::is_bind_or_delete_protected_role_name(&name) {
        return Err(AdminError::conflict(
            "protected_role",
            "the role is protected",
        ));
    }

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| AdminError::internal())?;

    let check = move |permissions: &[Permission]| {
        let target = escalation::to_permission_set(permissions);
        if let Some(err) = escalation::not_dominated(&actor_grants, &target) {
            return Err(err.into());
        }
        Ok(())
    };
    let result = rbac::delete_role_as(&state.pool, &name, check, Some(principal.0)).await;

    match result {
        Ok(true) => {
            tracing::info!(admin = %principal.0, kind = "role", name = %name, action = "delete", "admin rbac delete");
            Ok(StatusCode::NO_CONTENT)
        }
        // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
        Ok(false) => {
            super::strict::log_absent_delete("DELETE /admin/roles/:name", &name);
            Ok(StatusCode::NO_CONTENT)
        }
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            escalation::log_refusal(&state.pool, principal, "role", &name, "delete", err).await;
            Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ))
        }
        Err(e)
            if e.downcast_ref::<kubeclaw_store::rbac::RoleInUse>()
                .is_some() =>
        {
            Err(AdminError::conflict("role_in_use", e.to_string()))
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => Err(AdminError::conflict(
            "protected_role",
            "the role is protected",
        )),
        Err(_) => Err(AdminError::internal()),
    }
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const PUT: &[&str] = &[
        "escalation_refused",
        "protected_role",
        "invalid_permission",
        "invalid_role_name",
        "group_superuser_refused",
        "unknown_admin_resource",
        "invalid_verb",
        "invalid_resource",
    ];
    vec![
        doc("GET", "/admin/roles", "List roles, ordered by name.", "roles").paged().ok(200, page(r("Role"))),
        doc("PUT", "/admin/roles/:name", "Create or replace a role (201 created, 200 replaced).", "roles")
            .body(obj(vec![("permissions", array(r("Permission")))]))
            .ok(201, r("Role"))
            .ok(200, r("Role"))
            .errors(PUT),
        doc("GET", "/admin/roles/:name", "One role.", "roles").ok(200, r("Role")),
        doc("DELETE", "/admin/roles/:name", "Delete a role (repeatable).", "roles")
            .no_content(204)
            .errors(&["escalation_refused", "role_in_use", "protected_role"]),
    ]
}
