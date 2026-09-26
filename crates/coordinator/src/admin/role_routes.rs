//! `PUT|GET|DELETE /admin/roles/:name`, `GET /admin/roles` (spec A5/A6/A9).
//! `PUT`'s escalation guard is the property this file exists to enforce:
//! creating or replacing a role's permission set requires the actor to
//! already, effectively, hold every permission the role would grant --
//! otherwise any `admin:roles` holder could mint `admin:*` for themselves.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_policy::{first_uncovered, Grant, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::rbac::{
    self, GroupSuperuserRefused, InvalidPermission, InvalidRoleName, Permission, ProtectedRole,
    Role, RolePutOutcome,
};
use serde::{Deserialize, Serialize};

use super::{authenticated_principal, require_admin_grant, AdminState};

const GRANT: &str = "admin:roles";

fn no_body(status: StatusCode) -> (StatusCode, String) {
    (status, String::new())
}

/// `role_permission.verb`'s CHECK constraint allows exactly these three
/// strings (0002_rbac.sql); `rbac::valid_verb` already confirmed `verb` is
/// one of them before this is ever called, so the wildcard arm is
/// genuinely unreachable, not a silent default.
fn parse_verb(verb: &str) -> Verb {
    match verb {
        "invoke" => Verb::Invoke,
        "read" => Verb::Read,
        "admin" => Verb::Admin,
        other => unreachable!("valid_verb already rejected {other:?}"),
    }
}

/// Inverse of `parse_verb`, for rendering a `Grant` named by
/// `kubeclaw_policy::first_uncovered` back into the wire vocabulary (A9's
/// 403 body names the missing permission as `"{verb} {resource}"`, e.g.
/// `"invoke tool:y"` -- the same strings the request body itself uses).
fn verb_str(verb: Verb) -> &'static str {
    match verb {
        Verb::Invoke => "invoke",
        Verb::Read => "read",
        Verb::Admin => "admin",
    }
}

fn to_permission_set(permissions: &[Permission]) -> PermissionSet {
    PermissionSet(
        permissions
            .iter()
            .map(|p| Grant {
                verb: parse_verb(&p.verb),
                resource: ResourceRef(p.resource.clone()),
            })
            .collect(),
    )
}

#[derive(Deserialize)]
pub(crate) struct PutRoleRequest {
    permissions: Vec<PermissionWire>,
}

#[derive(Deserialize, Serialize)]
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
/// grant, not what it grants today, since a PUT can both widen and narrow
/// in the same call. The guard runs (and can refuse with 403) before
/// `rbac::put_role` is ever called, so a refused PUT never touches the row.
pub async fn put_role_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(body): Json<PutRoleRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    if rbac::is_protected_role_name(&name) {
        return Err((StatusCode::CONFLICT, format!("role {name:?} is protected")));
    }
    let permissions: Vec<Permission> = body
        .permissions
        .into_iter()
        .map(|p| Permission {
            verb: p.verb,
            resource: p.resource,
        })
        .collect();
    for p in &permissions {
        if !rbac::valid_verb(&p.verb) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{:?} is not a valid verb", p.verb),
            ));
        }
        if !rbac::valid_resource_string(&p.resource) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("{:?} is not a valid resource string", p.resource),
            ));
        }
    }

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let target = to_permission_set(&permissions);
    if let Some(missing) = first_uncovered(&actor_grants, &target) {
        return Err((
            StatusCode::FORBIDDEN,
            format!(
                "actor does not hold {} {}",
                verb_str(missing.verb),
                missing.resource.0
            ),
        ));
    }

    match rbac::put_role(&state.pool, &name, &permissions).await {
        Ok(outcome) => {
            let status = match outcome {
                RolePutOutcome::Created => StatusCode::CREATED,
                RolePutOutcome::Updated { .. } => StatusCode::OK,
            };
            log_role_put(&principal, &name, &outcome, &permissions);
            Ok(status)
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, format!("role {name:?} is protected")))
        }
        Err(e) if e.downcast_ref::<InvalidPermission>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()))
        }
        Err(e) if e.downcast_ref::<InvalidRoleName>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()))
        }
        Err(e) if e.downcast_ref::<GroupSuperuserRefused>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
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
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<RoleResponse>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    rbac::get_role(&state.pool, &name)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(|r| Json(r.into()))
        .ok_or(StatusCode::NOT_FOUND)
}

pub async fn list_roles_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
) -> Result<Json<Vec<RoleResponse>>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    Ok(Json(
        rbac::list_roles(&state.pool)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .into_iter()
            .map(RoleResponse::from)
            .collect(),
    ))
}

/// `delete_role_route`'s closure-based dominance check (A9 fix round 3):
/// carries the exact "actor does not hold {verb} {resource}" message, the
/// same body `put_role_route`'s inline check produces, so the route can
/// map it straight to a 403 with that message. Distinct from
/// `rbac::ProtectedRole`/an `Ok(false)` missing-role result, which the
/// route maps to 409/404 respectively.
#[derive(Debug)]
struct NotDominated(String);

impl std::fmt::Display for NotDominated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for NotDominated {}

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
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    if rbac::is_protected_role_name(&name) {
        return Err((StatusCode::CONFLICT, format!("role {name:?} is protected")));
    }

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;

    let result = rbac::delete_role(&state.pool, &name, move |permissions| {
        let target = to_permission_set(permissions);
        if let Some(missing) = first_uncovered(&actor_grants, &target) {
            return Err(NotDominated(format!(
                "actor does not hold {} {}",
                verb_str(missing.verb),
                missing.resource.0
            ))
            .into());
        }
        Ok(())
    })
    .await;

    match result {
        Ok(true) => {
            tracing::info!(admin = %principal.0, kind = "role", name = %name, action = "delete", "admin rbac delete");
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(no_body(StatusCode::NOT_FOUND)),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            Err((StatusCode::FORBIDDEN, e.to_string()))
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, format!("role {name:?} is protected")))
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}
