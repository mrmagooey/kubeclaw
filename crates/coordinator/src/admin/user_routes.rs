//! `POST /admin/users`, `POST /admin/users/:username/password` (spec A16).
//! User CREATE needs no dominance guard (A10: a brand-new user has zero
//! grants, so there is nothing to dominate); set-password DOES, matching
//! the guard this task also adds to `/admin/identities` link/unlink in
//! `admin::mod` -- resetting a user's password is exactly as much an
//! impersonation path as linking your own channel identity to them.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use kubeclaw_store::rbac::{self, CreateUserOutcome, InvalidUserInput};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::escalation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

const GRANT: &str = "admin:users";

fn no_body(status: StatusCode) -> (StatusCode, String) {
    (status, String::new())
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
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    match rbac::create_user(&state.pool, &body.username, body.password.as_deref()).await {
        Ok(CreateUserOutcome::Created(_)) => {
            tracing::info!(admin = %principal.0, kind = "user", name = %body.username, action = "create", "admin rbac create");
            Ok(StatusCode::CREATED)
        }
        Ok(CreateUserOutcome::UsernameTaken) => Err((
            StatusCode::CONFLICT,
            format!("username {:?} is taken", body.username),
        )),
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()))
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
) -> Result<StatusCode, (StatusCode, String)> {
    let principal = authenticated_principal(&state, &headers)
        .await
        .map_err(no_body)?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT)
        .await
        .map_err(no_body)?;

    let target_id: Option<uuid::Uuid> =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
            .bind(&username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let Some(target_id) = target_id else {
        return Err((StatusCode::NOT_FOUND, String::new()));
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
        return Err((StatusCode::FORBIDDEN, err.to_string()));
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
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err((StatusCode::NOT_FOUND, String::new())),
        Err(e)
            if e.downcast_ref::<rbac::AnonymousPrincipalProtected>()
                .is_some() =>
        {
            Err((StatusCode::CONFLICT, e.to_string()))
        }
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => {
            Err((StatusCode::BAD_REQUEST, e.to_string()))
        }
        Err(_) => Err(no_body(StatusCode::INTERNAL_SERVER_ERROR)),
    }
}
