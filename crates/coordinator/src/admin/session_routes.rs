//! The caller's own session and account (API programme cycle C; docs/specs/2026-12-06-v2-api-consistency.md O9, O11, O12):
//!
//! - `POST /v1/session` logs in (`201 {token, session}`), `DELETE /v1/session` logs out (`204`), `GET /v1/session` describes the caller;
//! - `POST /v1/password` changes the caller's own password (session only);
//! - `GET /v1/audit` lists the caller's own `authz_audit` rows.
//!
//! None of these needs an `admin:*` grant: they serve the caller's own data (convention 1).

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::{PermissionSet, PolicyEngine};
use kubeclaw_store::api_key::ApiKeyRow;
use kubeclaw_store::{audit, rbac, PrincipalId};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::audit_routes::AuditRowResponse;
use super::delegated_audit::{check_verdict, instant};
use super::error::AdminError;
use super::escalation::verb_str;
use super::openapi;
use super::pagination::{exactly, invalid_cursor, Page};
use super::strict::{strict_page, NoBody, NoParams, StrictJson, StrictPage, StrictQuery};
use super::{bearer_token, timefmt, AdminState, Credential, AUTHED};
use crate::auth::{Credentials, Principal};
use crate::delegation::Session;

/// `POST /v1/password`: the handler requires a login session (an API key is `403 session_required`).
const SESSION_ONLY: Access = Access::Authenticated {
    handler_enforced: Some(
        "login session only (an API key is session_required); the current password is verified",
    ),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .post("/v1/session", login_route, Access::Public)
        .delete("/v1/session", logout_route, AUTHED)
        .get("/v1/session", describe_route, AUTHED)
        .post("/v1/password", password_route, SESSION_ONLY)
        .get("/v1/audit", own_audit_route, AUTHED)
}

/// The declarations of these routes (the worked example of `admin/openapi`: one `doc(...)` per route, next to its registration).
pub(crate) fn api() -> Vec<openapi::RouteDoc> {
    use openapi::schema::*;
    let login_body = one_of(vec![
        obj(vec![
            ("type", constant("local")),
            ("username", string()),
            ("password", string()),
        ]),
        obj(vec![("type", constant("oidc")), ("id_token", string())]),
    ]);
    vec![
        openapi::doc(
            "POST",
            "/v1/session",
            "Log in; the response carries the bearer token and the session object.",
            "session",
        )
        .body(login_body)
        .ok(
            201,
            obj(vec![
                ("token", string()),
                ("session", nullable(r("Session"))),
            ]),
        )
        .errors(&["login_throttled", "admin_oidc_disabled"]),
        openapi::doc(
            "DELETE",
            "/v1/session",
            "Log out: revoke the bearer session token.",
            "session",
        )
        .no_content(204)
        .errors(&["session_required"]),
        openapi::doc(
            "GET",
            "/v1/session",
            "Describe the caller: user, credential, expiry, permissions, features, version.",
            "session",
        )
        .ok(200, r("Session")),
        openapi::doc(
            "POST",
            "/v1/password",
            "Change the caller's own password; every session of the user ends.",
            "session",
        )
        .body(obj(vec![
            ("current_password", string()),
            ("new_password", string()),
        ]))
        .no_content(204)
        .errors(&[
            "session_required",
            "no_local_password",
            "invalid_password",
            "wrong_password",
            "login_throttled",
            "password_unchanged",
            "password_changed",
        ]),
        openapi::doc(
            "GET",
            "/v1/audit",
            "The caller's own authorization audit rows, newest first.",
            "audit",
        )
        .query(
            "verdict",
            enum_of(&["allow", "deny"]),
            "Only rows with this verdict.",
        )
        .query("resource", string(), "Only rows for this resource.")
        .query("since", ts(), "Rows at or after this instant (inclusive).")
        .query("until", ts(), "Rows before this instant (exclusive).")
        .paged()
        .ok(200, page(r("AuditRow"))),
    ]
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The caller's effective permissions (reused by cycle F for operators asking about another user)

/// One grant of the caller, as the wire has it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct PermissionView {
    pub resource: String,
    pub verb: &'static str,
}

/// The grants of `set` as views: sorted by resource, then verb name, each once.
pub(crate) fn permission_views(set: &PermissionSet) -> Vec<PermissionView> {
    let mut v: Vec<PermissionView> = set
        .0
        .iter()
        .map(|g| PermissionView {
            resource: g.resource.0.clone(),
            verb: verb_str(g.verb),
        })
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Does the caller hold any grant on an `admin:*` resource (read or admin)?
pub(crate) fn is_operator(views: &[PermissionView]) -> bool {
    views.iter().any(|p| p.resource.starts_with("admin:"))
}

/// The EFFECTIVE grants of `principal` as the policy engine computes them for the admin listener: the user's own and their groups', with
/// no channel ceiling (an admin call has no channel). A read for display: it writes no audit row.
pub(crate) async fn effective_permissions(
    policy: &dyn PolicyEngine,
    principal: PrincipalId,
) -> Result<Vec<PermissionView>, AdminError> {
    let set = policy.effective_grants(principal).await.map_err(|e| {
        tracing::error!(error = %e, "computing the caller's effective grants failed");
        AdminError::internal()
    })?;
    Ok(permission_views(&set))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// `GET /v1/session`

/// What authenticated the request, with what the description needs of it.
enum Described {
    Session {
        issued_at: chrono::DateTime<chrono::Utc>,
        expires_at: chrono::DateTime<chrono::Utc>,
    },
    Key(Box<ApiKeyRow>),
}

/// The optional subsystems a client would otherwise probe for by getting a 404 or a 403.
fn features(state: &AdminState) -> Value {
    json!({
        "agent_run_api": state.agent_run_api_enabled,
        "tool_call_api": true,
        "run_events": true,
        "activity": state.turns.activity().enabled(),
        "delegated_access": true,
        "local_login": true,
        "oidc_login": state.authenticator.supports_oidc(),
    })
}

fn credential_view(d: &Described) -> (Value, Value) {
    match d {
        Described::Session {
            issued_at,
            expires_at,
        } => (
            json!({
                "kind": "session",
                "id": null,
                "name": null,
                "approvals": null,
                "tools": null,
                "created_at": timefmt::rfc3339(*issued_at),
            }),
            json!(timefmt::rfc3339(*expires_at)),
        ),
        Described::Key(k) => (
            json!({
                "kind": "api_key",
                "id": k.id,
                "name": k.name,
                "approvals": k.approvals,
                "tools": k.tool_scope,
                "created_at": timefmt::rfc3339(k.created_at),
            }),
            timefmt::value(k.expires_at),
        ),
    }
}

/// The session object of `GET /v1/session` (and of the login response). A tool-scoped key gets a restricted view (convention 8): the
/// keys `permissions` and `is_operator` are omitted, since such a key reaches nothing those would describe.
async fn session_view(
    state: &AdminState,
    principal: PrincipalId,
    d: &Described,
) -> Result<Value, AdminError> {
    let user = user_reference(state, principal).await?;
    let (credential, expires_at) = credential_view(d);
    let mut view = json!({
        "user": user,
        "credential": credential,
        "expires_at": expires_at,
        "features": features(state),
        "version": env!("CARGO_PKG_VERSION"),
    });
    if matches!(d, Described::Key(k) if k.tool_scope.is_some()) {
        return Ok(view);
    }
    let permissions = effective_permissions(state.policy.as_ref(), principal).await?;
    view["is_operator"] = json!(is_operator(&permissions));
    view["permissions"] = json!(permissions);
    Ok(view)
}

/// `{id, username, integration}` of `principal`; a credential whose user is gone is `401`.
pub(crate) async fn user_reference(
    state: &AdminState,
    principal: PrincipalId,
) -> Result<Value, AdminError> {
    let row = rbac::username_and_integration(&state.pool, principal.0)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "looking up the caller's user row failed");
            AdminError::internal()
        })?;
    let (username, integration) = row.ok_or_else(AdminError::unauthorized)?;
    Ok(json!({"id": principal.0, "username": username, "integration": integration}))
}

/// `GET /v1/session`: who the caller is, by what credential, until when, what they may do and what this server supports. A session or
/// any API key (a tool-call key too: it is the one other route such a key reaches).
async fn describe_route(
    State(state): State<Arc<AdminState>>,
    Authed {
        principal,
        credential,
    }: Authed,
    headers: HeaderMap,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let described = match credential {
        Credential::Session => {
            let token = bearer_token(&headers).ok_or_else(AdminError::unauthorized)?;
            let (issued_at, expires_at) = state
                .sessions
                .times(&state.pool, token)
                .await
                .map_err(|_| AdminError::internal())?
                .ok_or_else(AdminError::unauthorized)?;
            Described::Session {
                issued_at,
                expires_at,
            }
        }
        Credential::ApiKey { key_id, .. } => {
            let row = kubeclaw_store::api_key::get(&state.pool, principal.0, key_id)
                .await
                .map_err(|_| AdminError::internal())?
                .ok_or_else(AdminError::unauthorized)?;
            Described::Key(Box::new(row))
        }
    };
    Ok(Json(session_view(&state, principal, &described).await?))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Login and logout

#[derive(Serialize)]
struct LoginResponse {
    token: String,
    /// `null` when the description could not be built (see [`login_route`]); `GET /v1/session` then answers for itself.
    session: Option<Value>,
}

fn throttled_response(refused: &super::login_limiter::Refused) -> Response {
    if refused.fail_closed {
        return AdminError::internal().into_response();
    }
    let mut resp = AdminError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "login_throttled",
        "too many failed login attempts; retry later",
    )
    .into_response();
    // Whole seconds, rounded up.
    let secs = refused.wait.as_millis().div_ceil(1000).max(1);
    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
        resp.headers_mut()
            .insert(axum::http::header::RETRY_AFTER, v);
    }
    resp
}

fn peer_ip(peer: Option<ConnectInfo<std::net::SocketAddr>>) -> String {
    peer.map(|ConnectInfo(a)| a.ip().to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Best effort: an audit-store outage must not turn a 401/429 into a 500 (the refusal itself is already decided), but is logged.
async fn audit_login_failure(state: &AdminState, class: &str, username: &str, ip: &str) {
    if let Err(e) = audit::insert_login_failure_audit(&state.pool, class, username, ip).await {
        tracing::warn!(error = %e, class, "writing the login-failure audit row failed");
    }
}

/// `POST /v1/session`: no auth required (this IS the login). On failure, returns a bare 401 with no body at all -- not even a generic
/// error string -- so there is nothing in the response for "unknown username" and "wrong password" to differ on, and no
/// `anyhow::Error`'s `Display` ever reaches the wire. The one pinned exception to the error envelope (`envelope.rs`).
///
/// Throttled (`login_limiter`): while the attempted username or the TCP peer IP is backed off, the request is refused with 429 +
/// `Retry-After` BEFORE the authenticator runs. `X-Forwarded-For` is deliberately not consulted: it is client-controlled. Every refusal
/// and every failure writes an audit row (never the password). Success is `201 {token, session}`; `session` is `null` if the caller's
/// effective grants or user row could not be read after the credentials were verified (logged at `error`).
async fn login_route(
    State(state): State<Arc<AdminState>>,
    peer: Option<ConnectInfo<std::net::SocketAddr>>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(creds): StrictJson<Credentials>,
) -> Response {
    let ip = peer_ip(peer);
    let username = match &creds {
        Credentials::Local { username, .. } => username.as_str(),
        Credentials::Oidc { .. } => "",
    };
    // #89: decided before the limiter, so a feature that is off is neither counted as a failed login nor audited as one.
    if matches!(creds, Credentials::Oidc { .. }) && !state.authenticator.supports_oidc() {
        return AdminError::new(
            StatusCode::NOT_IMPLEMENTED,
            "admin_oidc_disabled",
            "admin OIDC login is not enabled on this coordinator (KUBECLAW_ADMIN_OIDC_AUDIENCE is not set)",
        )
        .into_response();
    }
    let reservation = match state.login_limiter.reserve(username, &ip).await {
        Ok(r) => r,
        Err(refused) => {
            // One audit row per key per backoff window, not one per request.
            if refused.audit {
                audit_login_failure(&state, "throttled", username, &ip).await;
            }
            return throttled_response(&refused);
        }
    };
    let Ok(Principal::User(id)) = state.authenticator.authenticate(&creds).await else {
        reservation.failure().await;
        audit_login_failure(&state, "bad_credentials", username, &ip).await;
        return StatusCode::UNAUTHORIZED.into_response();
    };
    reservation.success().await;
    // (fix round 3) Fails closed: a DB error here means no session is created at all, never a session with an unverifiable `issued_at`.
    let Ok(issued) = state.sessions.issue(&state.pool, id).await else {
        return AdminError::internal().into_response();
    };
    let described = Described::Session {
        issued_at: issued.issued_at,
        expires_at: issued.expires_at,
    };
    // The login does not depend on the description: an operator must still be able to log in to repair a broken grant row. `null` here,
    // and `GET /v1/session` answers `500` itself while the cause lasts.
    let session = match session_view(&state, id, &described).await {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::error!(status = %e.status, "login succeeded but the session object could not be built; answering session: null");
            None
        }
    };
    (
        StatusCode::CREATED,
        Json(LoginResponse {
            token: issued.token,
            session,
        }),
    )
        .into_response()
}

/// `DELETE /v1/session`: revokes the bearer session token (204). A missing, unknown or already-revoked token is `401`, like every
/// authenticated route, so a second logout with the same token is `401`, not `204` (the stated exception to convention 3: the credential
/// that would authenticate the repeat is gone). An API key is not a session: `403 session_required` (convention 11).
async fn logout_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    headers: HeaderMap,
    _: NoBody,
) -> Result<StatusCode, AdminError> {
    let token = bearer_token(&headers).ok_or_else(AdminError::unauthorized)?;
    if token.starts_with(kubeclaw_store::api_key::KEY_PREFIX) {
        return Err(AdminError::forbidden_because(
            "session_required",
            "an API key is not a session; revoke it with DELETE /v1/api-keys/:id",
        ));
    }
    revoke_session(&state, token).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the caller's session row; a database error answers `500` (fail closed: the caller must not believe it logged out).
async fn revoke_session(state: &AdminState, token: &str) -> Result<(), AdminError> {
    state
        .sessions
        .revoke(&state.pool, token)
        .await
        .map(|_| ())
        .map_err(|_| AdminError::internal())
}

// ---------------------------------------------------------------------------------------------------------------------------------
// `POST /v1/password`

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePassword {
    current_password: String,
    new_password: String,
}

/// The caller's `(username, stored password hash)`: an OIDC-only user, a service principal and the anonymous principal have none. The
/// hash is what the change is later compared and swapped against.
async fn local_password_state(
    state: &AdminState,
    id: PrincipalId,
) -> Result<(String, String), AdminError> {
    let username = rbac::username_by_id(&state.pool, id.0)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::unauthorized)?;
    let row = rbac::user_login_row_by_username(&state.pool, &username)
        .await
        .map_err(|_| AdminError::internal())?;
    match row {
        Some((_, Some(hash), _, kind))
            if kind == "human" && id.0 != kubeclaw_store::ANONYMOUS_PRINCIPAL =>
        {
            Ok((username, hash))
        }
        _ => Err(AdminError::conflict(
            "no_local_password",
            "this account has no local password to change (it signs in another way)",
        )),
    }
}

/// Verifies the current password under the login throttle: a wrong one counts as a failed login for this user and address (so this route
/// cannot be used to guess the password), a throttled attempt is `429` before any password check.
async fn verify_current(
    state: &AdminState,
    me: PrincipalId,
    username: &str,
    ip: &str,
    current: &str,
) -> Result<(), Response> {
    let reservation = match state.login_limiter.reserve(username, ip).await {
        Ok(r) => r,
        Err(refused) => {
            if refused.audit {
                audit_login_failure(state, "throttled", username, ip).await;
            }
            return Err(throttled_response(&refused));
        }
    };
    let creds = Credentials::Local {
        username: username.to_string(),
        password: current.to_string(),
    };
    match state.authenticator.authenticate(&creds).await {
        Ok(Principal::User(id)) if id == me => {
            reservation.success().await;
            Ok(())
        }
        _ => {
            reservation.failure().await;
            if let Err(e) = audit::insert_admin_refusal(
                &state.pool,
                me.0,
                &format!("user:{username}"),
                "wrong current password",
            )
            .await
            {
                tracing::warn!(error = %e, "writing the wrong-current-password audit row failed");
            }
            Err(AdminError::forbidden_because(
                "wrong_password",
                "the current password is not correct",
            )
            .into_response())
        }
    }
}

/// `400 invalid_password` for a password over the cap, naming `field` (before any hashing or throttle bookkeeping).
fn check_length(value: &str, field: &'static str) -> Result<(), AdminError> {
    if value.len() > rbac::MAX_PASSWORD_BYTES {
        return Err(AdminError::bad_request(
            "invalid_password",
            format!(
                "the password must be at most {} bytes",
                rbac::MAX_PASSWORD_BYTES
            ),
        )
        .with_field(field));
    }
    Ok(())
}

/// `POST /v1/password {current_password, new_password}`: the caller changes their own password. Session only (`403 session_required`).
/// Order: session, strict query and body, `409 no_local_password`, the length caps (`400 invalid_password`, the field named), the current
/// password under the login throttle (`403 wrong_password`, `429 login_throttled`), `400 password_unchanged` for an equal new one, the
/// operator's password rules (`400 invalid_password`, field `new_password`), then the change, which is a compare-and-swap on the hash
/// the current password was read as (`409 password_changed` when it moved meanwhile). `204`: EVERY session of the user ends, the caller's
/// too (`"user".password_changed_at` stamps it: a token issued before it is refused), so the client logs in again with the new password.
/// API keys are kept (O2).
async fn password_route(
    State(state): State<Arc<AdminState>>,
    Session(me): Session,
    peer: Option<ConnectInfo<std::net::SocketAddr>>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<ChangePassword>,
) -> Response {
    let (username, stored_hash) = match local_password_state(&state, me).await {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    for (v, field) in [
        (&body.current_password, "current_password"),
        (&body.new_password, "new_password"),
    ] {
        if let Err(e) = check_length(v, field) {
            return e.into_response();
        }
    }
    if let Err(resp) = verify_current(
        &state,
        me,
        &username,
        &peer_ip(peer),
        &body.current_password,
    )
    .await
    {
        return resp;
    }
    if body.new_password == body.current_password {
        return AdminError::bad_request(
            "password_unchanged",
            "the new password is the same as the current one",
        )
        .with_field("new_password")
        .into_response();
    }
    let changed = rbac::change_own_password(
        &state.pool,
        &username,
        &body.new_password,
        me.0,
        &stored_hash,
    )
    .await;
    match changed {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => AdminError::conflict(
            "password_changed",
            "the password was changed while this request was being checked; log in again and retry",
        )
        .into_response(),
        Err(e) if e.downcast_ref::<rbac::InvalidUserInput>().is_some() => {
            super::user_routes::invalid_user_input(&e)
                .with_field("new_password")
                .into_response()
        }
        Err(e) => {
            tracing::error!(error = %e, "changing an own password failed");
            AdminError::internal().into_response()
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// `GET /v1/audit`

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnAuditQuery {
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(OwnAuditQuery);

/// `GET /v1/audit[?verdict=&resource=&since=&until=&limit=&cursor=]`: the `authz_audit` rows whose principal is the caller, newest first,
/// in the delegated audit's row shape (`user` the caller's own reference), with its filters and keyset paging on the row id. The set is
/// the caller, never a request value, so another user's rows and rows with no principal cannot appear, whatever the cursor. Session or
/// API key (a tool-call key is refused by the access middleware). Reading one's own audit writes no row.
async fn own_audit_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(q): StrictQuery<OwnAuditQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    check_verdict(q.verdict.as_deref())?;
    let page = q.page().resolve()?;
    let before_id = exactly::<1>(&page.after)?
        .map(|[id]| id.parse::<i64>().map_err(|_| invalid_cursor()))
        .transpose()?;
    let since = instant("since", q.since.as_deref())?;
    let until = instant("until", q.until.as_deref())?;
    let user = user_reference(&state, principal).await?;
    let rows = audit::list_authz_audit_for(
        &state.pool,
        &[principal.0],
        q.verdict.as_deref(),
        q.resource.as_deref(),
        since,
        until,
        before_id,
        page.limit + 1,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "own audit lookup failed");
        AdminError::internal()
    })?;
    let page = Page::from_probe(rows, page.limit, |r| vec![r.id.to_string()]);
    Ok(Json(page.map(|row| {
        let mut v = AuditRowResponse::from(row).with_user_label(user.clone());
        timefmt::instants(&mut v, &["created_at"]);
        v
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_policy::{Grant, ResourceRef, Verb};

    fn g(verb: Verb, resource: &str) -> Grant {
        Grant {
            verb,
            resource: ResourceRef(resource.to_string()),
        }
    }

    #[test]
    fn permissions_are_sorted_and_deduplicated() {
        let set = PermissionSet(vec![
            g(Verb::Read, "tool:b"),
            g(Verb::Invoke, "tool:a"),
            g(Verb::Read, "tool:b"),
            g(Verb::Admin, "tool:a"),
        ]);
        let v: Vec<(String, &str)> = permission_views(&set)
            .into_iter()
            .map(|p| (p.resource, p.verb))
            .collect();
        assert_eq!(
            v,
            vec![
                ("tool:a".to_string(), "admin"),
                ("tool:a".to_string(), "invoke"),
                ("tool:b".to_string(), "read"),
            ]
        );
    }

    #[test]
    fn an_operator_holds_any_admin_resource() {
        let none = permission_views(&PermissionSet(vec![
            g(Verb::Invoke, "tool:*"),
            g(Verb::Read, "capability:rag"),
        ]));
        assert!(!is_operator(&none));
        for r in ["admin:*", "admin:users"] {
            for verb in [Verb::Read, Verb::Admin] {
                assert!(
                    is_operator(&permission_views(&PermissionSet(vec![g(verb, r)]))),
                    "{r}"
                );
            }
        }
    }
}
