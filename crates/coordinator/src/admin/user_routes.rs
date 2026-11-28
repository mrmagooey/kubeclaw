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

/// The user resource: `user_id` (UUID) + `username` (the item key) + `status` + timestamps.
#[derive(Serialize)]
pub(crate) struct UserSummary {
    pub(crate) user_id: String,
    pub(crate) username: String,
    pub(crate) status: String,
    /// `null` for users that pre-date migration 0056 (unknown); the sign-in time for OIDC-provisioned users.
    pub(crate) created_at: Option<chrono::DateTime<chrono::Utc>>,
    pub(crate) status_changed_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(crate) type UserRow = (
    uuid::Uuid,
    String,
    String,
    Option<chrono::DateTime<chrono::Utc>>,
    chrono::DateTime<chrono::Utc>,
);

impl UserSummary {
    pub(crate) fn from_row((id, username, status, created_at, changed): UserRow) -> Self {
        Self {
            user_id: id.to_string(),
            username,
            status,
            created_at,
            status_changed_at: Some(changed),
        }
    }
}

async fn load_user(state: &AdminState, username: &str) -> Result<UserSummary, AdminError> {
    let row: Option<UserRow> = sqlx::query_as(
        r#"SELECT id, username, status, created_at, status_changed_at FROM "user" WHERE username = $1"#,
    )
    .bind(username)
    .fetch_optional(&state.pool)
    .await
    .map_err(|_| AdminError::internal())?;
    row.map(UserSummary::from_row).ok_or_else(|| {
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

/// (R12) `Approve` is the only `pending` -> `active` path; `Enable` on a pending user is `409 user_pending`, and
/// `Disable` on a pending user is the reject.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusAction {
    Disable,
    Enable,
    Approve,
}

impl StatusAction {
    fn name(self) -> &'static str {
        match self {
            StatusAction::Disable => "disable",
            StatusAction::Enable => "enable",
            StatusAction::Approve => "approve",
        }
    }
}

/// `POST /admin/users/:username/disable`, `/enable` and `/approve` (S3-T4, A16/A22; R12).
/// All three share this one handler, parameterized on `StatusAction` -- they are the same guarded write with the
/// target status changed, and splitting them into near-identical functions
/// would just give the same three guards places to drift apart.
///
/// Order (fail-closed throughout, same discipline as `set_password_route`):
/// auth, grant, resolve target (404), (a) refuse acting on yourself, (b) the
/// A10 dominance guard against the target's effective grants, (c) inside
/// `rbac::set_user_status_as` / `rbac::approve_user`: the structural last-active-admin lockout guard
/// (disable of a non-pending user only; a reject of a pending user skips it) and the actual write, which also audits
/// the change with the acting admin. `approve` is `pending` -> `active` only (`409 user_not_pending` otherwise);
/// `enable` of a pending user is `409 user_pending`; `disable` of a pending user is the reject. Idempotent: a target already at the
/// requested status is the same 200 as a real flip -- disable/enable are
/// desired-state verbs, not edge-triggered events (S3-T4 brief). Returns the user resource (200).
/// (#99) Enabling an erased user is `409 user_erased`.
async fn set_user_status_route(
    state: Arc<AdminState>,
    headers: HeaderMap,
    username: String,
    action: StatusAction,
) -> Result<Json<UserSummary>, AdminError> {
    let action_name = action.name();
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
        return Err(AdminError::conflict(
            format!("cannot_{action_name}_self"),
            format!("cannot {action_name} your own account"),
        ));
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
        escalation::log_refusal(principal, "user", &username, action_name, &err);
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }

    let result: anyhow::Result<Option<&'static str>> = match action {
        StatusAction::Approve => {
            match rbac::approve_user(&state.pool, &username, Some(principal.0)).await {
                Ok(Some(rbac::ApproveOutcome::Approved)) => Ok(Some("changed")),
                Ok(Some(rbac::ApproveOutcome::NotPending(_))) => {
                    return Err(AdminError::conflict(
                        "user_not_pending",
                        "only a pending user can be approved",
                    )
                    .with_field("username"))
                }
                Ok(None) => Ok(None),
                Err(e) => Err(e),
            }
        }
        _ => match rbac::set_user_status_as(
            &state.pool,
            &username,
            action == StatusAction::Enable,
            Some(principal.0),
        )
        .await
        {
            Ok(Some(rbac::SetUserStatusOutcome::Erased)) => {
                return Err(AdminError::conflict(
                    "user_erased",
                    "an erased user cannot be re-enabled",
                )
                .with_field("username"))
            }
            Ok(Some(rbac::SetUserStatusOutcome::Pending)) => {
                return Err(AdminError::conflict(
                    "user_pending",
                    "the user is pending; approve it (POST /admin/users/:username/approve) or reject it (POST /admin/users/:username/disable)",
                )
                .with_field("username"))
            }
            Ok(Some(rbac::SetUserStatusOutcome::Changed)) => Ok(Some("changed")),
            Ok(Some(rbac::SetUserStatusOutcome::Rejected)) => Ok(Some("rejected")),
            Ok(Some(rbac::SetUserStatusOutcome::Unchanged)) => Ok(Some("unchanged")),
            Ok(None) => Ok(None),
            Err(e) => Err(e),
        },
    };
    match result {
        Ok(Some(outcome_str)) => {
            // (fu-e1-style) `name` is `?` (Debug), not `%`: see
            // `set_password_route`'s identical reasoning -- an
            // OIDC-provisioned username is not charset-restricted.
            tracing::info!(admin = %principal.0, kind = "user", name = ?username, action = %action_name, outcome = outcome_str, "admin rbac set-status");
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
    set_user_status_route(state, headers, username, StatusAction::Disable).await
}

pub async fn enable_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, headers, username, StatusAction::Enable).await
}

pub async fn approve_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, headers, username, StatusAction::Approve).await
}

fn erase_internal(e: impl std::fmt::Debug) -> AdminError {
    tracing::error!(error = ?e, "admin user erase failed");
    no_body(StatusCode::INTERNAL_SERVER_ERROR)
}

/// `POST /admin/users/:username/erase` (#52, D17-D21): erases the data held for a DISABLED human user and keeps the
/// disabled tombstone (so a re-login resolves to it and is refused, never re-provisioned).
///
/// Order: guards (auth, grant, 404, self 409, anonymous/service 422, A10 dominance 403, disabled 409), then cancel the
/// user's turns and running tasks, erase each owned conversation behind its turn slot (the #50 path), per-user services
/// and secret values through the secret lifecycle (backend first), then the transactional rest
/// (`erase_principal_rows`). Resumable and idempotent: every step finds nothing on a re-run. The route owns the audit
/// row: the store writes one when it erased something; when every store count is zero the route writes the one row, so
/// each accepted request leaves exactly one.
pub async fn erase_user_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Result<Json<serde_json::Value>, AdminError> {
    use crate::turn::control::{Canceller, SlotKey};
    use kubeclaw_store::principal_erase::{erase_principal_rows, PrincipalEraseError};

    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT, Verb::Admin).await?;
    let row: Option<(uuid::Uuid, String, String)> =
        sqlx::query_as(r#"SELECT id, status, kind FROM "user" WHERE username = $1"#)
            .bind(&username)
            .fetch_optional(&state.pool)
            .await
            .map_err(erase_internal)?;
    let Some((target, status, kind)) = row else {
        return Err(
            AdminError::not_found(format!("no user named `{username}`")).with_field("username")
        );
    };
    if target == principal.0 {
        return Err(AdminError::conflict(
            "cannot_erase_self",
            "cannot erase your own account",
        ));
    }
    let not_allowed = || {
        AdminError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "erase_not_allowed",
            "the anonymous principal and service principals cannot be erased",
        )
        .with_field("username")
    };
    if target == kubeclaw_store::ANONYMOUS_PRINCIPAL || kind != "human" {
        return Err(not_allowed());
    }
    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    let target_grants = state
        .policy
        .effective_grants(PrincipalId(target))
        .await
        .map_err(|_| no_body(StatusCode::INTERNAL_SERVER_ERROR))?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(principal, "user", &username, "erase", &err);
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }
    if status != "disabled" {
        return Err(AdminError::conflict(
            "user_not_disabled",
            "disable the user first (POST /admin/users/:username/disable; for a pending user this is the reject action), then erase",
        )
        .with_field("username"));
    }
    let target_id = PrincipalId(target);

    // Stop in-flight work: running and queued turns on every slot; running tasks through the admin task-cancel path
    // (the row flip; the background-Job reaper then deletes the Kubernetes Job of every cancelled job row).
    let by = Canceller::Admin(principal);
    state.turns.cancel_principal(target_id, by.clone());
    let running: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM task WHERE principal = $1 AND status = 'running'")
            .bind(target)
            .fetch_all(&state.pool)
            .await
            .map_err(erase_internal)?;
    for id in running {
        let id = kubeclaw_store::task::TaskId(id);
        let outcome = kubeclaw_store::task::admin_cancel_task(&state.pool, id, principal)
            .await
            .map_err(erase_internal)?;
        if matches!(outcome, kubeclaw_store::task::CancelTaskOutcome::Cancelled) {
            if let Ok(Some(task_row)) = kubeclaw_store::task::get_task(&state.pool, id).await {
                crate::task::audit_task(
                    &state.pool,
                    &task_row,
                    "allow",
                    &format!("task cancelled by admin {} (principal erase)", principal.0),
                )
                .await;
            }
        }
    }

    // Owned conversations: the #50 erase, one transaction each, behind the slot-acquire loop.
    let mut conversations_erased = 0u64;
    for id in kubeclaw_store::conversation::owned_conversation_ids(&state.pool, target)
        .await
        .map_err(erase_internal)?
    {
        let Some((instance, conv_ref)) =
            kubeclaw_store::conversation::conversation_slot(&state.pool, id)
                .await
                .map_err(erase_internal)?
        else {
            continue;
        };
        let key = SlotKey::new(&instance, &conv_ref);
        let Some(_slot) = crate::channel::delete::acquire_slot(
            &state.turns,
            &key,
            by.clone(),
            state.conversation_busy_wait,
            crate::channel::delete::BUSY_POLL,
        )
        .await
        else {
            return Err(AdminError::conflict(
                "conversation_busy",
                "an owned conversation is busy; re-run the erase",
            )
            .with_field("username"));
        };
        if let Some(c) = kubeclaw_store::conversation::erase_by_id(&state.pool, id, principal)
            .await
            .map_err(erase_internal)?
        {
            crate::turn::approval_row::announce_erased_approvals(&state.pool, &state.turns, &c.cancelled_approvals).await;
            if let Some(jobs) = &state.jobs {
                crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
                crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
            }
            conversations_erased += 1;
        }
    }

    // Per-user services and secret values (no FK): through the lifecycle, backend value first, then the rows.
    let deps = crate::secrets::lifecycle::LifecycleDeps {
        pool: state.pool.clone(),
        writer: state.secret_writer.clone(),
    };
    let services: Vec<uuid::Uuid> =
        sqlx::query_scalar("SELECT id FROM service WHERE owner_user_id = $1")
            .bind(target)
            .fetch_all(&state.pool)
            .await
            .map_err(erase_internal)?;
    let mut services_removed = 0u64;
    for sid in services {
        match crate::secrets::lifecycle::delete_service(&deps, sid).await {
            Ok(()) => services_removed += 1,
            Err(crate::secrets::lifecycle::LifecycleError::NotFound) => {}
            Err(e) => return Err(erase_internal(e)),
        }
    }
    // Any remaining per-user key (a template's per-user value, an orphan): backend value first, metadata after, so a
    // backend failure keeps the metadata row and a re-run finds the key again.
    let strays: Vec<String> =
        sqlx::query_scalar("SELECT key FROM secret_meta WHERE owner_user_id = $1")
            .bind(target)
            .fetch_all(&state.pool)
            .await
            .map_err(erase_internal)?;
    let mut secrets_removed = 0u64;
    for key in strays {
        match state.secret_writer.delete(Some(target), &key).await {
            Ok(()) | Err(crate::secrets::writer::SecretWriteError::ReadOnlyBackend) => {}
            Err(e) => return Err(erase_internal(e)),
        }
        kubeclaw_store::secret_meta::delete_secret_meta(&state.pool, Some(target), &key)
            .await
            .map_err(erase_internal)?;
        secrets_removed += 1;
    }

    // The transactional rest (tasks, schedules, keys, quota, memberships, bindings, labels).
    let c = match erase_principal_rows(&state.pool, target, principal).await {
        Ok(c) => c,
        Err(PrincipalEraseError::NotDisabled) => {
            return Err(AdminError::conflict(
                "user_not_disabled",
                "the user was re-enabled during the erase",
            )
            .with_field("username"))
        }
        Err(PrincipalEraseError::NotFound) => {
            return Err(
                AdminError::not_found(format!("no user named `{username}`")).with_field("username")
            )
        }
        Err(PrincipalEraseError::Protected) => return Err(not_allowed()),
        Err(PrincipalEraseError::Db(e)) => return Err(erase_internal(e)),
    };
    crate::turn::approval_row::announce_erased_approvals(&state.pool, &state.turns, &c.cancelled_approvals).await;
    if let Some(jobs) = &state.jobs {
        crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
        crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
    }
    // One audit row per accepted request: the store reports `audited` when it wrote one.
    if !c.audited {
        kubeclaw_store::audit::insert_audit(
            &state.pool,
            principal.0,
            "admin",
            &format!("user:{target}"),
            "allow",
            &format!(
                "principal erase requested: nothing left in the store (conversations_erased={conversations_erased} \
                 services_removed={services_removed} secrets_removed={secrets_removed})"
            ),
            Some("admin"),
        )
        .await
        .map_err(erase_internal)?;
    }
    tracing::info!(
        admin = %principal.0, kind = "user", action = "erase", target = %target,
        conversations_erased, services_removed, secrets_removed,
        native_identity_scrubbed = c.native_identity_scrubbed, schedules_removed = c.schedules_removed,
        tasks_scrubbed = c.tasks_scrubbed, role_bindings_removed = c.role_bindings_removed,
        task_groups_removed = c.task_groups_removed, conversation_members_removed = c.conversation_members_removed,
        "admin user erase"
    );
    Ok(Json(serde_json::json!({
        "conversations_erased": conversations_erased,
        "native_identity_scrubbed": c.native_identity_scrubbed,
        "schedules_removed": c.schedules_removed,
        "tasks_scrubbed": c.tasks_scrubbed,
        "services_removed": services_removed,
        "secrets_removed": secrets_removed,
        "role_bindings_removed": c.role_bindings_removed,
        "conversation_members_removed": c.conversation_members_removed,
        // Managed volumes (V10): rows marked `erasing`, whose PVCs the sweep confirms gone; never counted as "erased something".
        "volumes_pending": c.volumes_pending.len(),
    })))
}
