//! `POST /admin/users`, `POST /admin/users/:username/password` (spec A16).
//! User CREATE needs no dominance guard (A10: a brand-new user has zero
//! grants, so there is nothing to dominate); set-password DOES, matching
//! the guard this task also adds to `/admin/identities` link/unlink in
//! `admin::mod` -- resetting a user's password is exactly as much an
//! impersonation path as linking your own channel identity to them.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::rbac::{self, CreateUserOutcome, InvalidUserInput};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::escalation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};
use kubeclaw_policy::Verb;

const GRANT: &str = "admin:users";

fn no_body(status: StatusCode) -> AdminError {
    AdminError::from(status)
}

/// The user resource: `user_id` (UUID) + `username` (the item key) + `status`.
#[derive(Serialize)]
pub(crate) struct UserSummary {
    pub(crate) user_id: String,
    pub(crate) username: String,
    pub(crate) status: String,
}

async fn load_user(state: &AdminState, username: &str) -> Result<UserSummary, AdminError> {
    let row: Option<(uuid::Uuid, String, String)> =
        sqlx::query_as(r#"SELECT id, username, status FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AdminError::internal())?;
    row.map(|(id, username, status)| UserSummary {
        user_id: id.to_string(),
        username,
        status,
    })
    .ok_or_else(|| {
        AdminError::not_found(format!("no user named `{username}`")).with_field("username")
    })
}

/// `GET /admin/users/:username`: one user. 404 unknown.
pub async fn get_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<UserSummary>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Read).await?;
    Ok(Json(load_user(&state, &username).await?))
}

#[derive(Deserialize)]
pub(crate) struct CreateUserRequest {
    username: String,
    password: Option<String>,
}

/// A10: needs no dominance guard -- a brand-new user starts with zero
/// grants, so there is nothing for `first_uncovered` to find uncovered.
pub async fn create_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(body): AdminJson<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserSummary>), AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    match rbac::create_user(&state.pool, &body.username, body.password.as_deref()).await {
        Ok(CreateUserOutcome::Created(_)) => {
            tracing::info!(admin = %principal.0, kind = "user", name = %body.username, action = "create", "admin rbac create");
            Ok((
                StatusCode::CREATED,
                Json(load_user(&state, &body.username).await?),
            ))
        }
        Ok(CreateUserOutcome::UsernameTaken) => Err((
            StatusCode::CONFLICT,
            format!("username {:?} is taken", body.username),
        )
            .into()),
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

#[derive(Deserialize)]
pub(crate) struct SetPasswordRequest {
    password: String,
}

/// A10: the target-user escalation guard. Resolves `username` to a
/// principal (404 if none -- checked before any grant is computed, so a
/// nonexistent target reveals nothing else), loads its effective grants,
/// and requires the ACTOR to dominate them before the password is ever
/// touched -- otherwise `admin:users` is transitively `admin:*`: reset the
/// bootstrap admin's password, then log in as them.
///
/// Order (fail-closed throughout): auth, grant, resolve target (404),
/// actor's own effective grants (500 on error, computed first), target's
/// effective grants (500 on error), `first_uncovered` (403 naming the
/// missing grant), only then `rbac::set_password`.
pub async fn set_password_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    AdminJson(body): AdminJson<SetPasswordRequest>,
) -> Result<Json<UserSummary>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    let target_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(&username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let Some(target_id) = target_id else {
        return Err(AdminError::not_found(format!("no user named `{username}`"))
            .with_field("username")
            .into());
    };

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let target_grants = state
        .policy
        .effective_grants(PrincipalId(target_id))
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(principal, "user", &username, "set_password", &err);
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }

    match rbac::set_password(&state.pool, &username, &body.password).await {
        Ok(true) => {
            // The credential value itself is never logged, only that the
            // action happened and to whom. (fu-e1, review follow-up) `name`
            // is `?` (Debug), not `%`: an existing username is not
            // guaranteed charset-safe -- an OIDC-provisioned one can embed
            // an unrestricted verified-claim subject (see
            // `resolve_or_provision_oidc`'s doc comment).
            tracing::info!(admin = %principal.0, kind = "user", name = ?username, action = "set_password", "admin rbac set-password");
            Ok(Json(load_user(&state, &username).await?))
        }
        Ok(false) => Err(AdminError::not_found(format!("no user named `{username}`"))
            .with_field("username")
            .into()),
        Err(e)
            if e.downcast_ref::<rbac::AnonymousPrincipalProtected>()
                .is_some() =>
        {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(e) if e.downcast_ref::<rbac::ServicePrincipalRefused>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

/// `POST /admin/users/:username/disable` and `/enable` (S3-T4, A16/A22).
/// Both share this one handler, parameterized on `to_active` -- disable and
/// enable are the same guarded write with the target status flipped, and
/// splitting them into two near-identical functions would just be two
/// places the same three guards could drift apart.
///
/// Order (fail-closed throughout, same discipline as `set_password_route`):
/// auth, grant, resolve target (404), (a) refuse acting on yourself, (b) the
/// A10 dominance guard against the target's effective grants, (c) inside
/// `rbac::set_user_status`: the structural last-active-admin lockout guard
/// (disable only) and the actual write. Idempotent: a target already at the
/// requested status is the same 200 as a real flip -- disable/enable are
/// desired-state verbs, not edge-triggered events (S3-T4 brief). Returns the user resource (200).
async fn set_user_status_route(
    state: Arc<AdminState>,
    headers: HeaderMap,
    username: String,
    to_active: bool,
    action: &'static str,
) -> Result<Json<UserSummary>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;

    let target_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(&username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let Some(target_id) = target_id else {
        return Err(AdminError::not_found(format!("no user named `{username}`"))
            .with_field("username")
            .into());
    };

    // (a) An actor can never act on their own account through this route --
    // matching `set_password_route`'s narrower A10 guard in spirit, but
    // unconditional rather than dominance-based: an actor trivially
    // dominates themselves, so the dominance guard below could never catch
    // this on its own, and self-disable would otherwise let an admin lock
    // themselves out with no one else needing to be involved at all. 409,
    // the same convention `AnonymousPrincipalProtected` and `AdminLockout`
    // already use for "this write is structurally refused", not a 400 (the
    // request itself is well-formed).
    if target_id == principal.0 {
        return Err((
            StatusCode::CONFLICT,
            format!("cannot {action} your own account"),
        )
            .into());
    }

    // (b) A10: the target-user escalation guard, identical in shape to
    // `set_password_route`'s -- a narrow admin must not be able to disable
    // (or, symmetrically, re-enable) a user whose grants they do not
    // dominate. `effective_grants` reports the target's NOMINAL grants,
    // never zeroed for a disabled principal (`SqlPolicyEngine::
    // effective_grants`'s own doc comment) -- load-bearing for `enable`
    // specifically: the target IS disabled at the moment this runs, and a
    // guard computed against a zeroed grant set would trivially pass for
    // every actor, which is exactly the escalation this guard exists to
    // stop.
    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let target_grants = state
        .policy
        .effective_grants(PrincipalId(target_id))
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(principal, "user", &username, action, &err);
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }

    match rbac::set_user_status(&state.pool, &username, to_active).await {
        Ok(Some(outcome)) => {
            let outcome_str = match outcome {
                rbac::SetUserStatusOutcome::Changed => "changed",
                rbac::SetUserStatusOutcome::Unchanged => "unchanged",
            };
            // (fu-e1-style) `name` is `?` (Debug), not `%`: see
            // `set_password_route`'s identical reasoning -- an
            // OIDC-provisioned username is not charset-restricted.
            tracing::info!(admin = %principal.0, kind = "user", name = ?username, action = %action, outcome = outcome_str, "admin rbac set-status");
            Ok(Json(load_user(&state, &username).await?))
        }
        Ok(None) => Err(AdminError::not_found(format!("no user named `{username}`"))
            .with_field("username")
            .into()),
        Err(e) if e.downcast_ref::<rbac::LastActiveAdminLockout>().is_some() => {
            Err((StatusCode::CONFLICT, e.to_string()).into())
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}

pub async fn disable_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, headers, username, false, "disable").await
}

pub async fn enable_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, headers, username, true, "enable").await
}
