//! `POST|DELETE|GET /admin/bindings` (spec A7/A9/A12/A13/A14). Both `POST`
//! and `DELETE` are escalation-guarded (A9): the actor's effective grants
//! must dominate the TARGET role's permission set, for every subject kind
//! uniformly -- a channel instance has no grants of its own to union
//! against, it is a ceiling, never a grantor, so binding a role to one is
//! exactly as escalation-sensitive as binding it to a user or a group.
//!
//! Controller ruling (Task 14): `DELETE` carries the SAME dominance guard as
//! `POST`, not just `POST` -- deleting a binding to a role the actor does
//! not dominate is refused with 403 too. This is also what makes "only a
//! superuser can unbind `admin`" fall out of the one shared check: role
//! `admin`'s own permission set literally IS the `SUPERUSER` grant
//! (`kubeclaw_policy::SUPERUSER`), so `first_uncovered` against it returns
//! `None` only for an actor who also holds `SUPERUSER` (A11).
//!
//! Controller ruling (TOCTOU): the dominance check does NOT run against a
//! `get_role` read taken by this route before calling the store. It runs
//! INSIDE `rbac::create_binding`/`rbac::delete_binding`, as a `check`
//! closure invoked AFTER those functions have taken the `role:<name>`
//! advisory lock and loaded the role's CURRENT permissions under it -- the
//! same TOCTOU fix `role_routes.rs`'s `delete_role_route` already applies.
//! A route-side `get_role` read taken beforehand would leave a gap: a
//! concurrent `PUT /admin/roles/:name` widening the role could commit
//! between that read and the store function's own lock acquisition, letting
//! a bind/unbind through for a role the actor never actually dominated. Only
//! the ACTOR's own effective grants are computed here, before the store
//! call -- fail-closed: an `Err` from `effective_grants` refuses with 500,
//! never proceeds as if the actor held everything.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_policy::{first_uncovered, Grant, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::rbac::{
    self, AdminLockout, AnonymousBindingRefused, Binding, CreateBindingOutcome,
    GroupSuperuserRefused, InvalidSubjectKind, Permission, ProtectedRole, UnknownRole,
    UnknownSubject,
};
use serde::{Deserialize, Serialize};

use super::{authenticated_principal, require_admin_grant, AdminState};

const GRANT: &str = "admin:roles";

fn no_body(status: StatusCode) -> (StatusCode, String) {
    (status, String::new())
}

/// Duplicated from `role_routes.rs` (private per-module, no `pub(crate)`
/// boundary worth introducing for three small pure functions used by only
/// one other file) -- see that file's own doc comment for why the wildcard
/// arm is unreachable.
fn parse_verb(verb: &str) -> Verb {
    match verb {
        "invoke" => Verb::Invoke,
        "read" => Verb::Read,
        "admin" => Verb::Admin,
        other => unreachable!("role_permission.verb CHECK already rejected {other:?}"),
    }
}

/// Inverse of `parse_verb`, for naming the missing grant in a 403 body the
/// same way `role_routes.rs` does (e.g. `"invoke tool:y"`).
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

/// The escalation guard's own 403, carrying the exact "actor does not hold
/// {verb} {resource}" message -- same shape as `role_routes.rs`'s
/// `NotDominated`, duplicated here for the same reason as the helpers
/// above. Distinct from every `rbac::` error type so the route's `match`
/// can tell "the store refused this" apart from "the guard closure refused
/// this".
#[derive(Debug)]
struct NotDominated(String);

impl std::fmt::Display for NotDominated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for NotDominated {}

/// Builds the `check` closure both routes pass to `rbac::create_binding`/
/// `rbac::delete_binding`: given the role's permissions (loaded under the
/// store's own lock), does `actor_grants` dominate them? `actor_grants` is
/// moved into the closure, computed by the caller BEFORE the store call.
fn dominance_check(
    actor_grants: PermissionSet,
) -> impl FnOnce(&[Permission]) -> anyhow::Result<()> {
    move |permissions| {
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
    }
}

#[derive(Deserialize)]
pub(crate) struct BindingRequest {
    role: String,
    subject_kind: String,
    subject: String,
}

/// A9's escalation guard, uniform across every `subject_kind` (including
/// `channel_instance` -- binding is the only way a channel's ceiling
/// widens). See this file's own doc comment for the TOCTOU-safety of where
/// the dominance check actually runs.
pub async fn create_binding_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(body): Json<BindingRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;

    let result = rbac::create_binding(
        &state.pool,
        &body.role,
        &body.subject_kind,
        &body.subject,
        dominance_check(actor_grants),
    )
    .await;

    match result {
        Ok(CreateBindingOutcome::Created) => {
            tracing::info!(
                admin = %principal.0, kind = "binding", role = %body.role,
                subject_kind = %body.subject_kind, subject = %body.subject, action = "create",
                "admin rbac binding create"
            );
            Ok(StatusCode::CREATED)
        }
        Ok(CreateBindingOutcome::AlreadyExists) => {
            Err((StatusCode::CONFLICT, "binding already exists".to_string()))
        }
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            Err((StatusCode::FORBIDDEN, e.to_string()))
        }
        Err(e) if e.downcast_ref::<UnknownRole>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()))
        }
        Err(e) if e.downcast_ref::<UnknownSubject>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()))
        }
        Err(e) if e.downcast_ref::<InvalidSubjectKind>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()))
        }
        Err(e) if e.downcast_ref::<AnonymousBindingRefused>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(e) if e.downcast_ref::<GroupSuperuserRefused>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

/// `DELETE /admin/bindings` (a JSON body on DELETE, matching
/// `/admin/identities`' existing precedent). Controller ruling: carries the
/// SAME escalation guard as `POST` -- deleting a binding only ever narrows
/// access from the SUBJECT's point of view, but an actor who does not
/// dominate the role could otherwise strip a rival admin's own binding to a
/// role that outranks them, which is itself a privilege action worth
/// gating. A14's lockout guard is a separate check, independent of
/// dominance, applied inside `rbac::delete_binding` itself.
pub async fn delete_binding_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Json(body): Json<BindingRequest>,
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;

    let result = rbac::delete_binding(
        &state.pool,
        &body.role,
        &body.subject_kind,
        &body.subject,
        dominance_check(actor_grants),
    )
    .await;

    match result {
        Ok(true) => {
            tracing::info!(
                admin = %principal.0, kind = "binding", role = %body.role,
                subject_kind = %body.subject_kind, subject = %body.subject, action = "delete",
                "admin rbac binding delete"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(no_body(StatusCode::NOT_FOUND)),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            Err((StatusCode::FORBIDDEN, e.to_string()))
        }
        Err(e) if e.downcast_ref::<AdminLockout>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

#[derive(Deserialize)]
pub struct ListBindingsQuery {
    role: Option<String>,
    subject: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct BindingResponse {
    role: String,
    subject_kind: String,
    subject: String,
}

impl From<Binding> for BindingResponse {
    fn from(b: Binding) -> Self {
        BindingResponse {
            role: b.role,
            subject_kind: b.subject_kind,
            subject: b.subject_id,
        }
    }
}

/// `GET /admin/bindings[?role=&subject=]` (A7). No dominance guard -- a
/// read carries no escalation risk, same reasoning as `list_roles_route`.
pub async fn list_bindings_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Query(q): Query<ListBindingsQuery>,
) -> Result<Json<Vec<BindingResponse>>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    Ok(Json(
        rbac::list_bindings(&state.pool, q.role.as_deref(), q.subject.as_deref())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .into_iter()
            .map(BindingResponse::from)
            .collect(),
    ))
}
