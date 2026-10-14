//! `POST|GET /admin/bindings`, `GET|DELETE /admin/bindings/:role/:subject_kind/:subject` (spec A7/A9/A12/A13/A14). Both `POST`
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

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_policy::{channel_trust, first_uncovered, Grant, PermissionSet, ResourceRef};
use kubeclaw_store::rbac::{
    self, AdminLockout, AnonymousBindingRefused, Binding, CreateBindingOutcome,
    GroupSuperuserRefused, InvalidSubjectKind, Permission, ProtectedRole, UnknownRole,
    UnknownSubject,
};
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::escalation::{self, NotDominated};
use super::pagination::{AdminQuery, Page, PageQuery};
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:roles";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

/// Builds the `check` closure both routes pass to `rbac::create_binding`/
/// `rbac::delete_binding`: given the role's permissions (loaded under the
/// store's own lock), does `actor_grants` dominate them? `actor_grants` is
/// moved into the closure, computed by the caller BEFORE the store call.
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

/// U5: the response body `POST /admin/bindings` returns on success: the binding itself plus the advisory fields.
/// `warnings` is omitted entirely when empty, so an existing caller that
/// only checked the status code sees no change at all for the common case.
#[derive(Serialize)]
pub(crate) struct CreateBindingResponse {
    #[serde(flatten)]
    binding: BindingResponse,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// The trust-cap role the warnings were computed against (`unverified-ceiling` / `attested-ceiling`); omitted with no warnings.
    #[serde(skip_serializing_if = "Option::is_none")]
    ceiling: Option<String>,
}

/// U5: informational only -- U2's authorize()-time cap is the actual
/// guarantee, this exists so an operator sees the narrowing at the
/// moment they bind, not only later via `kubeclaw-admin audit authz`.
/// Non-empty only when `subject_kind == "channel_instance"`, the target
/// instance's channel type is capped (unverified or attested; same fail-closed rule as
/// `sql.rs`'s `authorize()`, and literally the SAME classification --
/// `kubeclaw_policy::channel_trust` -- so the two can never drift apart),
/// and the just-bound role grants at least one permission its cap role (`unverified-ceiling`
/// or `attested-ceiling`) does not FULLY cover. "Fully cover" is `first_uncovered`'s
/// existing subsumption check (`resource::matches_pattern`), not mere
/// non-empty overlap: a role granting `tool:*` against a cap that
/// only grants `tool:a` must warn (the ceiling still narrows it down to
/// exactly `tool:a` at bind time) even though the two sets DO intersect --
/// `PermissionSet::effective(...).is_empty()` would miss this case
/// entirely (quality-review follow-up). Each such permission is named
/// `"{verb} {resource}"`, the exact wire vocabulary `escalation::
/// verb_str`/`NotDominated` already use elsewhere in this crate. Any
/// failure here is swallowed by the caller (this is a best-effort
/// informational read, never allowed to fail the write it rides along
/// with) but is traced via `tracing::warn!` first, so a failed read is
/// never wire-indistinguishable from "nothing to warn about."
pub(crate) async fn ceiling_cap_warnings(
    pool: &sqlx::PgPool,
    role_name: &str,
    subject_kind: &str,
    subject: &str,
) -> anyhow::Result<(Vec<String>, Option<String>)> {
    if subject_kind != "channel_instance" {
        return Ok((Vec::new(), None));
    }
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT cm.verification, ci.ceiling_role FROM channel_instance ci \
         JOIN channel_manifest cm ON cm.type = ci.type WHERE ci.id = $1",
    )
    .bind(subject)
    .fetch_optional(pool)
    .await?;
    let (verification, override_role) = match row {
        Some((v, o)) => (Some(v), o),
        None => (None, None),
    };
    let Some(install_wide) = channel_trust(verification.as_deref()).ceiling_role() else {
        return Ok((Vec::new(), None)); // Verified: no cap, no warnings
    };
    // Forgejo #5: the instance's own override, when set, is the cap.
    let cap_role = override_role.unwrap_or_else(|| install_wide.to_string());
    let Some(role) = rbac::get_role(pool, role_name).await? else {
        return Ok((Vec::new(), None));
    };
    let restricted_set = match rbac::get_role(pool, &cap_role).await? {
        Some(restricted) => escalation::to_permission_set(&restricted.permissions),
        None => PermissionSet(Vec::new()),
    };
    let warnings: Vec<String> = role
        .permissions
        .iter()
        .filter(|p| {
            let single = PermissionSet(vec![Grant {
                verb: escalation::parse_verb(&p.verb),
                resource: ResourceRef(p.resource.clone()),
            }]);
            first_uncovered(&restricted_set, &single).is_some()
        })
        .map(|p| format!("{} {}", p.verb, p.resource))
        .collect();
    let ceiling = if warnings.is_empty() {
        None
    } else {
        Some(cap_role)
    };
    Ok((warnings, ceiling))
}

/// The UUID of a `user` binding's subject, for the POST response (best effort: the write already succeeded).
async fn user_id_of(pool: &sqlx::PgPool, subject_kind: &str, subject: &str) -> Option<String> {
    if subject_kind != "user" {
        return None;
    }
    sqlx::query_scalar::<_, uuid::Uuid>(r#"SELECT id FROM "user" WHERE username = $1"#)
        .bind(subject)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .map(|id| id.to_string())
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
    AdminJson(body): AdminJson<BindingRequest>,
) -> Result<(StatusCode, Json<CreateBindingResponse>), AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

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
            // (fu-e1, review follow-up) `subject` is `?` (Debug), not `%`:
            // for `subject_kind == "group"` it is never charset-validated
            // (`rbac::create_binding`'s group arm is a bare
            // `INSERT ... ON CONFLICT` on the caller's raw text, no
            // pattern check at all), so even on this success path a
            // newline or control character can still reach here.
            tracing::info!(
                admin = %principal.0, kind = "binding", role = %body.role,
                subject_kind = %body.subject_kind, subject = ?body.subject, action = "create",
                "admin rbac binding create"
            );
            let (warnings, ceiling) = ceiling_cap_warnings(
                &state.pool,
                &body.role,
                &body.subject_kind,
                &body.subject,
            )
            .await
            .unwrap_or_else(|e| {
                // (quality-review follow-up) a failed advisory read must
                // not be wire-indistinguishable from "nothing to warn
                // about" -- the binding write above already succeeded and
                // is NOT rolled back for this, but the failure itself must
                // leave a trace somewhere. `?` (Debug) on both the error
                // and the identifying fields, matching `escalation::
                // log_refusal`'s pattern elsewhere in this crate; none of
                // role/subject_kind/subject/the error is a secret.
                tracing::warn!(
                    role = ?body.role, subject_kind = ?body.subject_kind,
                    subject = ?body.subject, error = ?e,
                    "admin rbac binding create: ceiling warning check failed, proceeding with no warnings"
                );
                (Vec::new(), None)
            });
            Ok((
                StatusCode::CREATED,
                Json(CreateBindingResponse {
                    binding: BindingResponse {
                        role: body.role.clone(),
                        subject_kind: body.subject_kind.clone(),
                        subject: body.subject.clone(),
                        user_id: user_id_of(&state.pool, &body.subject_kind, &body.subject).await,
                    },
                    warnings,
                    ceiling,
                }),
            ))
        }
        Ok(CreateBindingOutcome::AlreadyExists) => Err(AdminError::conflict(
            "binding_exists",
            "binding already exists",
        )),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            let target = format!("{}/{}/{}", body.role, body.subject_kind, body.subject);
            escalation::log_refusal(principal, "binding", &target, "create", err);
            Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ))
        }
        Err(e) if e.downcast_ref::<UnknownRole>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<UnknownSubject>().is_some() => {
            Err((StatusCode::NOT_FOUND, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<InvalidSubjectKind>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<AnonymousBindingRefused>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<GroupSuperuserRefused>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

/// `DELETE /admin/bindings/:role/:subject_kind/:subject` (no body; a binding has no id of its own, its key is the triple, with
/// each segment percent-encoded). Controller ruling: carries the
/// SAME escalation guard as `POST` -- deleting a binding only ever narrows
/// access from the SUBJECT's point of view, but an actor who does not
/// dominate the role could otherwise strip a rival admin's own binding to a
/// role that outranks them, which is itself a privilege action worth
/// gating. A14's lockout guard is a separate check, independent of
/// dominance, applied inside `rbac::delete_binding` itself.
pub async fn delete_binding_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((role, subject_kind, subject)): Path<(String, String, String)>,
) -> Result<StatusCode, AdminError> {
    let body = BindingRequest {
        role,
        subject_kind,
        subject,
    };
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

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
            // (fu-e1) same reasoning as `create_binding_route`'s log line:
            // `subject` is `?` (Debug) because a `group` subject is never
            // charset-validated.
            tracing::info!(
                admin = %principal.0, kind = "binding", role = %body.role,
                subject_kind = %body.subject_kind, subject = ?body.subject, action = "delete",
                "admin rbac binding delete"
            );
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(AdminError::not_found("no such binding")),
        Err(e) if e.downcast_ref::<NotDominated>().is_some() => {
            let err = e.downcast_ref::<NotDominated>().unwrap();
            let target = format!("{}/{}/{}", body.role, body.subject_kind, body.subject);
            escalation::log_refusal(principal, "binding", &target, "delete", err);
            Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ))
        }
        Err(e) if e.downcast_ref::<AdminLockout>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<ProtectedRole>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<InvalidSubjectKind>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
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
    /// The key as the write routes take it: a username for `user` bindings (never the UUID), a group name or channel instance id otherwise.
    subject: String,
    /// The bound user's UUID; present only for `subject_kind == "user"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    user_id: Option<String>,
}

/// Renders store bindings in the write routes' vocabulary: `user` bindings are stored by UUID, so their `subject` is resolved to the
/// username (the UUID moves to `user_id`). A user row that no longer resolves keeps the raw id as its subject.
async fn render_bindings(
    pool: &sqlx::PgPool,
    bindings: Vec<Binding>,
) -> Result<Vec<BindingResponse>, AdminError> {
    let ids: Vec<uuid::Uuid> = bindings
        .iter()
        .filter(|b| b.subject_kind == "user")
        .filter_map(|b| b.subject_id.parse().ok())
        .collect();
    let names: std::collections::HashMap<uuid::Uuid, String> =
        sqlx::query_as::<_, (uuid::Uuid, String)>(
            r#"SELECT id, username FROM "user" WHERE id = ANY($1)"#,
        )
        .bind(&ids)
        .fetch_all(pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .collect();
    Ok(bindings
        .into_iter()
        .map(|b| {
            let name = (b.subject_kind == "user")
                .then(|| b.subject_id.parse::<uuid::Uuid>().ok())
                .flatten()
                .and_then(|id| names.get(&id).cloned());
            match name {
                Some(username) => BindingResponse {
                    role: b.role,
                    subject_kind: b.subject_kind,
                    subject: username,
                    user_id: Some(b.subject_id),
                },
                None => BindingResponse {
                    role: b.role,
                    subject_kind: b.subject_kind,
                    subject: b.subject_id,
                    user_id: None,
                },
            }
        })
        .collect())
}

/// `GET /admin/bindings[?role=&subject=]` (A7). No dominance guard -- a
/// read carries no escalation risk, same reasoning as `list_roles_route`.
pub async fn list_bindings_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(q): AdminQuery<ListBindingsQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<BindingResponse>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    // The `subject` filter is in the write routes' vocabulary (a username for `user` bindings), so it applies after rendering.
    let bindings = rbac::list_bindings(&state.pool, q.role.as_deref(), None)
        .await
        .map_err(|_| AdminError::internal())?;
    let bindings: Vec<BindingResponse> = render_bindings(&state.pool, bindings)
        .await?
        .into_iter()
        .filter(|b| q.subject.as_deref().is_none_or(|s| b.subject == s))
        .collect();
    Ok(Json(Page::from_all(bindings, &page, |b| {
        vec![b.role.clone(), b.subject_kind.clone(), b.subject.clone()]
    })))
}

/// `GET /admin/bindings/:role/:subject_kind/:subject`: one binding. 404 when the triple is not bound.
pub async fn get_binding_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((role, subject_kind, subject)): Path<(String, String, String)>,
) -> Result<Json<BindingResponse>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    let bindings = rbac::list_bindings(&state.pool, Some(&role), None)
        .await
        .map_err(|_| AdminError::internal())?;
    render_bindings(&state.pool, bindings)
        .await?
        .into_iter()
        .find(|b| b.subject_kind == subject_kind && b.subject == subject)
        .map(Json)
        .ok_or_else(|| AdminError::not_found("no such binding"))
}
