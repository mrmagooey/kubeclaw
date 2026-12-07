//! `POST /admin/users`, `POST /admin/users/:username/password` (spec A16).
//! User CREATE needs no dominance guard (A10: a brand-new user has zero
//! grants, so there is nothing to dominate); set-password DOES, matching
//! the guard this task also adds to `/admin/identities` link/unlink in
//! `admin::mod` -- resetting a user's password is exactly as much an
//! impersonation path as linking your own channel identity to them.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::rbac::{self, CreateUserOutcome, InvalidUserInput};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::escalation;
use super::access::Authed;
use super::strict::{NoBody, AdminPath, NoParams, StrictJson, StrictQuery};
use super::{AdminState};

/// The user resource: `id` (UUID) + `username` (the item key) + `status` + timestamps.
#[derive(Serialize)]
pub(crate) struct UserSummary {
    pub(crate) id: String,
    pub(crate) username: String,
    pub(crate) status: String,
    /// `null` for users that pre-date migration 0056 (unknown); the sign-in time for OIDC-provisioned users.
    #[serde(serialize_with = "super::timefmt::ser::opt")]
    pub(crate) created_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(serialize_with = "super::timefmt::ser::opt")]
    pub(crate) status_changed_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Integration users are labelled in delegated views and can never be delegates (delegated-access D11).
    pub(crate) integration: bool,
}

pub(crate) type UserRow = kubeclaw_store::rbac::UserRow;

impl UserSummary {
    pub(crate) fn from_row((id, username, status, created_at, changed, integration): UserRow) -> Self {
        Self {
            id: id.to_string(),
            username,
            status,
            created_at,
            status_changed_at: Some(changed),
            integration,
        }
    }
}

async fn load_user(state: &AdminState, username: &str) -> Result<UserSummary, AdminError> {
    let row: Option<UserRow> = kubeclaw_store::rbac::user_row_by_username(&state.pool, username)
    .await
    .map_err(|_| AdminError::internal())?;
    row.map(UserSummary::from_row).ok_or_else(|| {
        AdminError::not_found("no such user").with_field("username")
    })
}

/// `GET /admin/users/:username`: one user. 404 unknown.
pub async fn get_user_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<UserSummary>, AdminError> {
    Ok(Json(load_user(&state, &username).await?))
}

/// The 400 for a username or password the store refused: the typed error names which one. Fixed text, never the value.
pub(super) fn invalid_user_input(e: &anyhow::Error) -> AdminError {
    match e.downcast_ref::<InvalidUserInput>().map(|i| i.field) {
        Some("password") => AdminError::bad_request(
            "invalid_password",
            "the password must be at least 12 characters and at most 1024 bytes",
        )
        .with_field("password"),
        _ => AdminError::bad_request(
            "invalid_username",
            "the username must be non-empty, lowercase alphanumeric, '_', '-' or '.' only",
        )
        .with_field("username"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateUserRequest {
    username: String,
    password: Option<String>,
}

/// A10: needs no dominance guard -- a brand-new user starts with zero
/// grants, so there is nothing for `first_uncovered` to find uncovered.
pub async fn create_user_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserSummary>), AdminError> {
    match rbac::create_user_as(&state.pool, &body.username, body.password.as_deref(), Some(principal.0)).await {
        Ok(CreateUserOutcome::Created(_)) => {
            tracing::info!(admin = %principal.0, kind = "user", name = %body.username, action = "create", "admin rbac create");
            Ok((
                StatusCode::CREATED,
                Json(load_user(&state, &body.username).await?),
            ))
        }
        Ok(CreateUserOutcome::UsernameTaken) => Err(AdminError::conflict(
            "username_taken",
            "that username is taken",
        )
        .with_field("username")),
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => Err(invalid_user_input(&e)),
        Err(_) => Err(AdminError::internal()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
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
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<SetPasswordRequest>,
) -> Result<Json<UserSummary>, AdminError> {
    let target_id: Option<uuid::Uuid> =
        kubeclaw_store::rbac::user_id_by_username(&state.pool, &username)
            .await
            .map_err(|_| AdminError::internal())?;
    let Some(target_id) = target_id else {
        return Err(AdminError::not_found("no such user")
            .with_field("username")
            .into());
    };

    let actor_grants = state
        .policy
        .effective_grants(principal)
        .await
        .map_err(|_| AdminError::internal())?;
    let target_grants = escalation::user_reach(&state, PrincipalId(target_id))
        .await
        .map_err(|_| AdminError::internal())?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(&state.pool, principal, "user", &username, "set_password", &err).await;
        return Err(AdminError::forbidden_because(
            "escalation_refused",
            err.to_string(),
        ));
    }

    match rbac::set_password_as(&state.pool, &username, &body.password, Some(principal.0)).await {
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
        Ok(false) => Err(AdminError::not_found("no such user")
            .with_field("username")
            .into()),
        Err(e)
            if e.downcast_ref::<rbac::AnonymousPrincipalProtected>()
                .is_some() =>
        {
            Err(AdminError::conflict("anonymous_principal_protected", e.to_string()).with_field("username"))
        }
        Err(e) if e.downcast_ref::<InvalidUserInput>().is_some() => Err(invalid_user_input(&e)),
        Err(e) if e.downcast_ref::<rbac::ServicePrincipalRefused>().is_some() => {
            Err(AdminError::bad_request("service_principal_refused", e.to_string()).with_field("username"))
        }
        Err(_) => Err(AdminError::internal()),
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
    principal: PrincipalId,
    username: String,
    action: StatusAction,
) -> Result<Json<UserSummary>, AdminError> {
    let action_name = action.name();

    let target_id: Option<uuid::Uuid> =
        kubeclaw_store::rbac::user_id_by_username(&state.pool, &username)
            .await
            .map_err(|_| AdminError::internal())?;
    let Some(target_id) = target_id else {
        return Err(AdminError::not_found("no such user")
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
        .map_err(|_| AdminError::internal())?;
    let target_grants = escalation::user_reach(&state, PrincipalId(target_id))
        .await
        .map_err(|_| AdminError::internal())?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(&state.pool, principal, "user", &username, action_name, &err).await;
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
        Ok(None) => Err(AdminError::not_found("no such user")
            .with_field("username")
            .into()),
        Err(e) if e.downcast_ref::<rbac::LastActiveAdminLockout>().is_some() => {
            Err(AdminError::conflict("last_admin_lockout", e.to_string()).with_field("username"))
        }
        Err(_) => Err(AdminError::internal()),
    }
}

pub async fn disable_user_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, principal, username, StatusAction::Disable).await
}

pub async fn enable_user_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, principal, username, StatusAction::Enable).await
}

pub async fn approve_user_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<UserSummary>, AdminError> {
    set_user_status_route(state, principal, username, StatusAction::Approve).await
}

fn erase_internal(e: impl std::fmt::Debug) -> AdminError {
    tracing::error!(error = ?e, "admin user erase failed");
    AdminError::internal()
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
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<serde_json::Value>, AdminError> {
    let row: Option<(uuid::Uuid, String, String)> =
        kubeclaw_store::rbac::user_id_status_kind_by_username(&state.pool, &username)
            .await
            .map_err(erase_internal)?;
    let Some((target, status, kind)) = row else {
        return Err(
            AdminError::not_found("no such user").with_field("username")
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
        .map_err(|_| AdminError::internal())?;
    let target_grants = escalation::user_reach(&state, PrincipalId(target))
        .await
        .map_err(|_| AdminError::internal())?;
    if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
        escalation::log_refusal(&state.pool, principal, "user", &username, "erase", &err).await;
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
    let deps = crate::principal_erase::EraseDeps {
        pool: state.pool.clone(),
        turns: state.turns.clone(),
        jobs: state.jobs.clone(),
        secret_writer: state.secret_writer.clone(),
        busy_wait: state.conversation_busy_wait,
        request_conversation: None,
    };
    // The shared erase (spec 2026-12-01 data governance 8.5): everything after the guards above.
    let report = match crate::principal_erase::erase_principal(
        &deps,
        PrincipalId(target),
        crate::principal_erase::EraseActor::Admin(principal),
    )
    .await
    {
        Ok(r) => r,
        Err(crate::principal_erase::EraseError::ConversationBusy) => {
            return Err(AdminError::conflict(
                "conversation_busy",
                "an owned conversation is busy; re-run the erase",
            )
            .with_field("username"))
        }
        Err(crate::principal_erase::EraseError::NotDisabled) => {
            return Err(AdminError::conflict(
                "user_not_disabled",
                "the user was re-enabled during the erase",
            )
            .with_field("username"))
        }
        Err(crate::principal_erase::EraseError::NotFound) => {
            return Err(
                AdminError::not_found("no such user").with_field("username")
            )
        }
        Err(crate::principal_erase::EraseError::Protected) => return Err(not_allowed()),
        Err(crate::principal_erase::EraseError::Internal(e)) => return Err(erase_internal(e)),
    };
    let crate::principal_erase::EraseReport { conversations_erased, services_removed, secrets_removed, counts: c } = report;
    tracing::info!(
        admin = %principal.0, kind = "user", action = "erase", target = %target,
        conversations_erased, services_removed, secrets_removed,
        native_identity_scrubbed = c.native_identity_scrubbed, schedules_removed = c.schedules_removed,
        tasks_scrubbed = c.tasks_scrubbed, role_bindings_removed = c.role_bindings_removed,
        task_groups_removed = c.task_groups_removed, conversation_members_removed = c.conversation_members_removed,
        rationale_scrubbed = c.rationale_scrubbed, access_grants_removed = c.access_grants_removed,
        delegate_decisions_cleared = c.delegate_decisions_cleared,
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
        "rationale_scrubbed": c.rationale_scrubbed,
        "access_grants_removed": c.access_grants_removed,
        "delegate_decisions_cleared": c.delegate_decisions_cleared,
        // Managed volumes (V10): rows marked `erasing`, whose PVCs the sweep confirms gone; never counted as "erased something".
        "volumes_pending": c.volumes_pending.len(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IntegrationRequest {
    integration: bool,
}

/// `PUT /admin/users/:username/integration` `{integration: bool}` (delegated-access D11): a field update of the user, shaped as a named
/// sub-resource, answering `200` with the user resource; strict query and body. Flags or unflags an integration user. A flagged
/// user can never be a delegate and its existing grants as a delegate stop being active at once; who may be a target is unchanged.
/// 404 for an unknown or erased user. F7 (docs/reviews/2026-12-06-rbac-review-triage.md): the user-target escalation guard applies
/// (`escalation::user_reach`), clearing the flag of a user who holds in-force grants as delegate (it revives them) also needs
/// `admin admin:access_grants`, and the detail audit row is written in the transaction of the change.
#[allow(clippy::result_large_err)] // `AdminError` is the admin surface's one error type
pub async fn set_integration_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<IntegrationRequest>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let user = load_user(&state, &username).await?;
    let id = uuid::Uuid::parse_str(&user.id).map_err(|_| AdminError::internal())?;
    integration_guard(&state, principal, id, &username, body.integration).await?;
    let updated =
        kubeclaw_store::access_grant::set_integration_as(&state.pool, id, body.integration, Some((principal.0, &username)))
            .await
            .map_err(|_| AdminError::internal())?;
    if !updated {
        // Erased since the lookup, or erased: nothing was written.
        return Err(AdminError::not_found("no such user").with_field("username"));
    }
    // The user resource, its instants in the one timestamp format (the other user routes follow in a later cycle).
    let mut v = serde_json::to_value(load_user(&state, &username).await?).map_err(|_| AdminError::internal())?;
    super::timefmt::instants(&mut v, super::timefmt::USER_INSTANTS);
    Ok(Json(v))
}

/// F7: the actor must dominate the user's reach, and clearing the flag of a user with in-force grants as delegate needs
/// `admin admin:access_grants` (the grants become active again).
#[allow(clippy::result_large_err)] // `AdminError` is the admin surface's one error type
async fn integration_guard(
    state: &AdminState,
    principal: PrincipalId,
    target: uuid::Uuid,
    username: &str,
    integration: bool,
) -> Result<(), AdminError> {
    let internal = |_| AdminError::internal();
    let actor_grants = state.policy.effective_grants(principal).await.map_err(internal)?;
    let target_grants = escalation::user_reach(state, PrincipalId(target)).await.map_err(internal)?;
    let mut refusal = escalation::not_dominated(&actor_grants, &target_grants);
    if refusal.is_none() && !integration && !actor_grants.allows(kubeclaw_policy::Verb::Admin, "admin:access_grants") {
        let dormant = kubeclaw_store::access_grant::in_force_scopes_as_delegate(&state.pool, target)
            .await
            .map_err(internal)?;
        if !dormant.is_empty() {
            refusal = Some(escalation::NotDominated { missing_grant: "admin admin:access_grants".to_string() });
        }
    }
    match refusal {
        None => Ok(()),
        Some(err) => {
            escalation::log_refusal(&state.pool, principal, "user", username, "set_integration", &err).await;
            Err(AdminError::forbidden_because("escalation_refused", err.to_string()))
        }
    }
}

/// The declarations of the user routes (`GET /admin/users` is registered in `mod.rs`).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const CHANGE: &[&str] = &["escalation_refused", "last_admin_lockout"];
    const SELF_STATUS: &[&str] = &[
        "escalation_refused",
        "last_admin_lockout",
        "cannot_disable_self",
        "cannot_enable_self",
        "cannot_approve_self",
        "user_erased",
        "user_pending",
        "user_not_pending",
    ];
    let user = || r("User");
    vec![
        doc("GET", "/admin/users", "List users, ordered by username.", "users")
            .paged()
            .query("status", enum_of(&["active", "disabled", "pending"]), "Only users in this status.")
            .query("since", r("Timestamp"), "Created at or after this instant (RFC 3339).")
            .query("until", r("Timestamp"), "Created before this instant (RFC 3339).")
            .ok(200, page(user())),
        doc("POST", "/admin/users", "Create a user (a password is optional: without one the user cannot log in locally).", "users")
            .body(obj_opt(vec![("username", string())], vec![("password", nullable(string()))]))
            .ok(201, user())
            .errors(&["username_taken", "invalid_password", "invalid_username"]),
        doc("GET", "/admin/users/:username", "One user.", "users").ok(200, user()),
        doc("POST", "/admin/users/:username/password", "Set a user's password; ends the user's login sessions.", "users")
            .body(obj(vec![("password", string())]))
            .ok(200, user())
            .errors(&["escalation_refused", "invalid_password", "anonymous_principal_protected", "service_principal_refused"]),
        doc("POST", "/admin/users/:username/disable", "Disable a user (the reject action on a pending user).", "users")
            .ok(200, user())
            .errors(SELF_STATUS),
        doc("POST", "/admin/users/:username/enable", "Re-enable a user.", "users").ok(200, user()).errors(SELF_STATUS),
        doc("POST", "/admin/users/:username/approve", "Approve a pending user.", "users").ok(200, user()).errors(SELF_STATUS),
        doc("POST", "/admin/users/:username/erase", "Erase the data held for a disabled user; answers the counts.", "users")
            .ok(200, r("UserEraseReport"))
            .errors(&["cannot_erase_self", "erase_not_allowed", "escalation_refused", "user_not_disabled", "conversation_busy"]),
        doc("PUT", "/admin/users/:username/integration", "Flag or unflag an integration user.", "users")
            .body(obj(vec![("integration", boolean())]))
            .ok(200, user())
            .errors(CHANGE),
    ]
}
