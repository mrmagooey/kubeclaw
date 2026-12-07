//! A user's own keys, `GET/POST /v1/api-keys` and `GET/DELETE /v1/api-keys/:id`, and the operator routes for ANOTHER user's keys,
//! `POST/GET /admin/users/:username/api-keys`, `GET/DELETE .../api-keys/:id` and `DELETE .../api-keys` (forgejo #1; API cycle C, C-01).
//!
//! An admin API key is a long-lived, revocable credential (`Authorization: Bearer kcak_...`) that authenticates as its
//! owning user with exactly that user's grants. The caller manages their own through `/v1/api-keys`; an `admin:users` holder manages
//! any user's (themself included) through `/admin/users/...`, and a caller without that grant is `403` there. The plaintext is
//! returned once, by create; nothing else ever returns or logs it.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use kubeclaw_store::api_key::{self, ApiKeyRow, CreateOutcome};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::error::AdminError;
use super::timefmt;
use super::escalation;
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::{Access, AdminRoutes, Authed};
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::{AdminState, Credential};

const MIN_EXPIRES_IN_SECS: u64 = 60;
/// Ten years.
const MAX_EXPIRES_IN_SECS: u64 = 10 * 365 * 24 * 3600;
const MAX_NAME_CHARS: usize = 64;

struct Target {
    caller: PrincipalId,
    user_id: Uuid,
    is_self: bool,
}

/// Resolves `username` to the user whose keys a route acts on. The caller's right is already decided: the access middleware requires
/// `admin:users` with the route's verb for every `/admin/users/:username/api-keys*` route (an operator acting on themselves included), so
/// this runs after the grant and reveals no existence to a caller without it (403 before 404).
async fn target_by_username(state: &AdminState, caller: PrincipalId, username: &str) -> Result<Target, AdminError> {
    let target: Option<(Uuid, String)> = kubeclaw_store::rbac::user_id_kind_by_username(&state.pool, username)
        .await
        .map_err(|_| AdminError::internal())?;
    match target {
        Some((user_id, kind)) if kind == "human" && user_id != kubeclaw_store::ANONYMOUS_PRINCIPAL => {
            Ok(Target { caller, user_id, is_self: user_id == caller.0 })
        }
        Some(_) => Err(AdminError::bad_request(
            "api_key_unsupported_user",
            "API keys can only be issued to human users",
        )
        .with_field("username")),
        None => Err(AdminError::new(StatusCode::NOT_FOUND, "user_not_found", "no such user")),
    }
}

/// The caller as the target of their own `/v1/api-keys` routes, with their username (for the audit rows).
async fn own_target(state: &AdminState, caller: PrincipalId) -> Result<(Target, String), AdminError> {
    let username = kubeclaw_store::rbac::username_by_id(&state.pool, caller.0)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(AdminError::unauthorized)?;
    let t = target_by_username(state, caller, &username).await?;
    Ok((t, username))
}

/// One audit row per mutation (`verb = 'admin'`); never the key. Resource `admin:users`, the canonical resource behind these routes
/// (N1, docs/reviews/2026-12-06-rbac-review-triage.md; it was the non-canonical label `admin:api_keys`).
async fn audit(state: &AdminState, admin: PrincipalId, reason: &str) {
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "admin",
        "admin:users",
        "allow",
        reason,
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, "writing an admin api-key audit row failed");
    }
}

/// The escalation guard of every route that acts on another user's keys: the actor must dominate the user's grants and delegated reach
/// (`escalation::user_reach`); a refusal is logged and audited as `action`.
async fn escalation_guard(
    state: &AdminState,
    actor: PrincipalId,
    user_id: Uuid,
    username: &str,
    action: &str,
) -> Result<(), AdminError> {
    let grants = async {
        let held = state.policy.effective_grants(actor).await?;
        let reach = escalation::user_reach(state, PrincipalId(user_id)).await?;
        anyhow::Ok((held, reach))
    }
    .await;
    let Ok((held, reach)) = grants else {
        return Err(AdminError::internal());
    };
    if let Some(err) = escalation::not_dominated(&held, &reach) {
        escalation::log_refusal(&state.pool, actor, "user", username, action, &err).await;
        return Err(AdminError::forbidden_because("escalation_refused", err.to_string()));
    }
    Ok(())
}

#[derive(Serialize)]
pub(crate) struct KeyView {
    id: Uuid,
    name: String,
    prefix: String,
    /// The instants are rendered by `timefmt` (convention 9).
    created_at: String,
    expires_at: Option<String>,
    last_used_at: Option<String>,
    revoked_at: Option<String>,
    approvals: bool,
    /// The tool scope of a tool-call key (`null` for an ordinary key).
    tools: Option<Vec<String>>,
}

impl From<ApiKeyRow> for KeyView {
    fn from(r: ApiKeyRow) -> Self {
        KeyView {
            id: r.id,
            name: r.name,
            prefix: r.prefix,
            created_at: timefmt::rfc3339(r.created_at),
            expires_at: r.expires_at.map(timefmt::rfc3339),
            last_used_at: r.last_used_at.map(timefmt::rfc3339),
            revoked_at: r.revoked_at.map(timefmt::rfc3339),
            approvals: r.approvals,
            tools: r.tool_scope,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateRequest {
    name: String,
    expires_in_secs: Option<u64>,
    /// Lets the key read and decide the user's approvals (`/v1/approvals*`); only the key's own user may set it.
    #[serde(default)]
    approvals: bool,
    /// Makes the key a tool-call key (docs/specs/2026-12-05-v2-tool-call-api.md section 5): it authenticates only `/v1/tool-calls`,
    /// and only starts for these tools (1 to 64 names). Never with `approvals`.
    tools: Option<Vec<String>>,
}

/// The tool scope of a create request, validated: 1 to 64 distinct names of 1 to 128 characters with no control character. `Err` is the
/// text of the `400 invalid_tools`.
fn validated_scope(tools: &[String]) -> Result<Vec<String>, &'static str> {
    if tools.is_empty() || tools.len() > api_key::MAX_TOOL_SCOPE {
        return Err("tools must name 1 to 64 tools");
    }
    let mut out: Vec<String> = Vec::with_capacity(tools.len());
    for t in tools {
        if t.is_empty() || t.chars().count() > 128 || t.chars().any(char::is_control) {
            return Err("each tool must be a name of 1 to 128 characters");
        }
        if out.contains(t) {
            return Err("tools must not name a tool twice");
        }
        out.push(t.clone());
    }
    Ok(out)
}

#[derive(Serialize)]
pub(crate) struct CreateResponse {
    id: Uuid,
    name: String,
    prefix: String,
    /// Shown exactly once.
    key: String,
    created_at: String,
    expires_at: Option<String>,
    approvals: bool,
    tools: Option<Vec<String>>,
}

pub(crate) fn own_routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/api-keys", list_own_route, KEYS)
        .post("/v1/api-keys", create_own_route, KEYS)
        .get("/v1/api-keys/:id", get_own_route, KEYS)
        .delete("/v1/api-keys/:id", revoke_own_route, KEYS)
}

/// The caller's own keys: any session or non-scoped key; the handler adds the creation rules (a key cannot mint a key).
const KEYS: Access = Access::Authenticated {
    handler_enforced: Some("the caller's own keys only; creating needs a session"),
};

/// `POST /admin/users/:username/api-keys` (operators: `admin admin:users`; the grant is the route's access class).
pub async fn create_api_key_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, credential }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CreateRequest>,
) -> Result<(StatusCode, Json<CreateResponse>), AdminError> {
    let t = target_by_username(&state, caller, &username).await?;
    create_for(&state, credential, t, &username, body).await
}

/// `POST /v1/api-keys`: a key for the caller. The same rules as the operator route, with the caller as the key's user.
pub(crate) async fn create_own_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, credential }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<CreateRequest>,
) -> Result<(StatusCode, Json<CreateResponse>), AdminError> {
    let (t, username) = own_target(&state, caller).await?;
    create_for(&state, credential, t, &username, body).await
}

/// The creation rules, shared by both routes: a session creates (a key never mints a key), an approvals key is its own user's act and
/// never carries a tool scope, a name and expiry in range, a pending user gets none, and a key for ANOTHER user passes the escalation guard.
async fn create_for(
    state: &AdminState,
    credential: Credential,
    t: Target,
    username: &str,
    body: CreateRequest,
) -> Result<(StatusCode, Json<CreateResponse>), AdminError> {
    // A leaked key must not be able to make itself persistent by minting successors.
    if matches!(credential, Credential::ApiKey { .. }) {
        return Err(AdminError::forbidden_because(
            "api_key_cannot_mint",
            "API keys cannot create API keys; authenticate with a session",
        ));
    }
    // A decision-capable key is the user's own act: an `admin:users` holder cannot issue one on their behalf
    // (docs/specs/2026-11-20-v2-structured-approvals.md section 4.7).
    if body.approvals && !t.is_self {
        return Err(AdminError::forbidden_because(
            "approvals_key_self_only",
            "an approvals key can only be created by its own user",
        ));
    }
    // A key that could call a gated tool and also approve the call would defeat the approval.
    if body.approvals && body.tools.is_some() {
        return Err(AdminError::bad_request(
            "invalid_tools",
            "a key cannot carry both approvals and tools",
        )
        .with_field("tools"));
    }
    let scope = body
        .tools
        .as_deref()
        .map(validated_scope)
        .transpose()
        .map_err(|text| AdminError::bad_request("invalid_tools", text).with_field("tools"))?;
    let status: Option<String> = kubeclaw_store::rbac::user_status_by_id(&state.pool, t.user_id)
        .await
        .map_err(|_| AdminError::internal())?;
    if status.as_deref() == Some("pending") {
        return Err(AdminError::conflict(
            "user_pending",
            "the user is pending approval; approve it before issuing an API key",
        )
        .with_field("username"));
    }
    let name = body.name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(|c| c.is_control())
    {
        return Err(AdminError::bad_request(
            "invalid_name",
            "name must be 1-64 characters with no control characters",
        )
        .with_field("name"));
    }
    if let Some(s) = body.expires_in_secs {
        if !(MIN_EXPIRES_IN_SECS..=MAX_EXPIRES_IN_SECS).contains(&s) {
            return Err(AdminError::bad_request(
                "invalid_expiry",
                "expires_in_secs must be between 60 and 315360000 (10 years)",
            )
            .with_field("expires_in_secs"));
        }
    }
    // Issuing a key FOR someone else is an impersonation path like set-password: the actor must already dominate the
    // target's grants.
    if !t.is_self {
        escalation_guard(state, t.caller, t.user_id, username, "create_api_key").await?;
    }
    let created = match &scope {
        Some(scope) => api_key::create_scoped(&state.pool, t.user_id, name, body.expires_in_secs, scope).await,
        None => api_key::create_with_approvals(&state.pool, t.user_id, name, body.expires_in_secs, body.approvals).await,
    };
    match created {
        Ok(CreateOutcome::Created { row, plaintext }) => {
            audit(
                state,
                t.caller,
                &format!(
                    "create api key id={} user={:?} name={:?}{}",
                    row.id,
                    username,
                    row.name,
                    if row.approvals {
                        " approvals=true".to_string()
                    } else if let Some(scope) = &row.tool_scope {
                        format!(" tools={scope:?}")
                    } else {
                        String::new()
                    }
                ),
            )
            .await;
            Ok((
                StatusCode::CREATED,
                Json(CreateResponse {
                    id: row.id,
                    name: row.name,
                    prefix: row.prefix,
                    key: plaintext,
                    created_at: timefmt::rfc3339(row.created_at),
                    expires_at: row.expires_at.map(timefmt::rfc3339),
                    approvals: row.approvals,
                    tools: row.tool_scope,
                }),
            ))
        }
        Ok(CreateOutcome::NameTaken) => Err(AdminError::conflict(
            "api_key_name_taken",
            "this user already has an API key with that name",
        )),
        Err(_) => Err(AdminError::internal()),
    }
}

/// `GET /admin/users/:username/api-keys[?limit=&cursor=]`: keyset-paginated on `(created_at, id)`.
pub async fn list_api_keys_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<KeyView>>, AdminError> {
    let t = target_by_username(&state, caller, &username).await?;
    list_for(&state, t, q).await
}

/// `GET /v1/api-keys[?limit=&cursor=]`: the caller's own keys, the same page and key objects as the operator route.
pub(crate) async fn list_own_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<KeyView>>, AdminError> {
    let (t, _) = own_target(&state, caller).await?;
    list_for(&state, t, q).await
}

async fn list_for(state: &AdminState, t: Target, q: PageParams) -> Result<Json<Page<KeyView>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let rows = api_key::list_page(&state.pool, t.user_id, after, page.limit + 1)
        .await
        .map_err(|_| AdminError::internal())?;
    Ok(Json(
        Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id)).map(KeyView::from),
    ))
}

fn key_not_found() -> AdminError {
    AdminError::new(
        StatusCode::NOT_FOUND,
        "api_key_not_found",
        "no such API key",
    )
}

pub async fn get_api_key_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath((username, id)): AdminPath<(String, Uuid)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<KeyView>, AdminError> {
    let t = target_by_username(&state, caller, &username).await?;
    match api_key::get(&state.pool, t.user_id, id).await {
        Ok(Some(row)) => Ok(Json(KeyView::from(row))),
        Ok(None) => Err(key_not_found()),
        Err(_) => Err(AdminError::internal()),
    }
}

/// `GET /v1/api-keys/:id`: one of the caller's own keys (a key of another user is `404 api_key_not_found`).
pub(crate) async fn get_own_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<KeyView>, AdminError> {
    let (t, _) = own_target(&state, caller).await?;
    match api_key::get(&state.pool, t.user_id, id).await {
        Ok(Some(row)) => Ok(Json(KeyView::from(row))),
        Ok(None) => Err(key_not_found()),
        Err(_) => Err(AdminError::internal()),
    }
}

/// DELETE = revoke (sets `revoked_at`; the row stays for audit). Idempotent.
pub async fn revoke_api_key_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath((username, id)): AdminPath<(String, Uuid)>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let t = target_by_username(&state, caller, &username).await?;
    revoke_for(&state, t, &username, id).await
}

/// `DELETE /v1/api-keys/:id`: revokes one of the caller's own keys (a key of another user is `404 api_key_not_found`).
pub(crate) async fn revoke_own_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath(id): AdminPath<Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let (t, username) = own_target(&state, caller).await?;
    revoke_for(&state, t, &username, id).await
}

async fn revoke_for(state: &AdminState, t: Target, username: &str, id: Uuid) -> Result<StatusCode, AdminError> {
    match api_key::revoke(&state.pool, t.user_id, id).await {
        Ok(true) => {
            audit(state, t.caller, &format!("revoke api key id={id} user={username:?}")).await;
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(key_not_found()),
        Err(_) => Err(AdminError::internal()),
    }
}

/// `DELETE /admin/users/:username/api-keys` (O2): revokes every unrevoked key of the user in one transaction. `admin admin:users` (the
/// route's access class) and, for another user, the same escalation guard as creating a key for them. `204`, also when there was
/// nothing to revoke. One detail audit row (user and count) in the same transaction.
pub async fn revoke_all_api_keys_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal: caller, .. }: Authed,
    AdminPath(username): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let target = kubeclaw_store::rbac::user_id_kind_by_username(&state.pool, &username)
        .await
        .map_err(|_| AdminError::internal())?;
    let Some((user_id, _)) = target else {
        return Err(AdminError::not_found("no such user").with_field("username"));
    };
    if user_id != caller.0 {
        escalation_guard(&state, caller, user_id, &username, "revoke_all_api_keys").await?;
    }
    api_key::revoke_all_as(&state.pool, user_id, &username, caller.0)
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "revoking a user's API keys failed");
            AdminError::internal()
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of the caller's own key routes (`/v1/api-keys*`); the operator routes are declared with `/admin`.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::schema::*;
    use super::openapi::doc;
    const CREATE: &[&str] = &["api_key_cannot_mint", "approvals_key_self_only", "invalid_tools", "user_pending", "invalid_name", "invalid_expiry", "api_key_name_taken", "api_key_unsupported_user"];
    const ONE: &[&str] = &["api_key_not_found", "api_key_unsupported_user"];
    let create = obj_opt(
        vec![("name", string())],
        vec![("expires_in_secs", int_range(60, 315_360_000)), ("approvals", boolean()), ("tools", array(string()))],
    );
    vec![
        doc("GET", "/v1/api-keys", "List the caller's own API keys.", "api-keys").paged().ok(200, page(r("ApiKey"))).errors(ONE),
        doc("POST", "/v1/api-keys", "Create an API key for the caller (a session only; the key is shown once).", "api-keys")
            .body(create)
            .ok(201, r("ApiKeyCreated"))
            .errors(CREATE),
        doc("GET", "/v1/api-keys/:id", "One of the caller's API keys.", "api-keys").ok(200, r("ApiKey")).errors(ONE),
        doc("DELETE", "/v1/api-keys/:id", "Revoke one of the caller's API keys.", "api-keys").no_content(204).errors(ONE),
    ]
}

/// The declarations of the operator routes for another user's keys.
pub(crate) fn operator_api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::schema::*;
    use super::openapi::doc;
    const CREATE: &[&str] = &["api_key_cannot_mint", "approvals_key_self_only", "invalid_tools", "user_pending", "invalid_name", "invalid_expiry", "api_key_name_taken", "api_key_unsupported_user", "escalation_refused", "user_not_found"];
    const ONE: &[&str] = &["api_key_not_found", "api_key_unsupported_user", "user_not_found"];
    let create = obj_opt(
        vec![("name", string())],
        vec![("expires_in_secs", int_range(60, 315_360_000)), ("approvals", boolean()), ("tools", array(string()))],
    );
    vec![
        doc("GET", "/admin/users/:username/api-keys", "List a user's API keys.", "api-keys").paged().ok(200, page(r("ApiKey"))).errors(ONE),
        doc("POST", "/admin/users/:username/api-keys", "Create an API key for a user (the key is shown once).", "api-keys")
            .body(create)
            .ok(201, r("ApiKeyCreated"))
            .errors(CREATE),
        doc("DELETE", "/admin/users/:username/api-keys", "Revoke every API key of a user (repeatable).", "api-keys")
            .no_content(204)
            .errors(&["escalation_refused"]),
        doc("GET", "/admin/users/:username/api-keys/:id", "One API key of a user.", "api-keys").ok(200, r("ApiKey")).errors(ONE),
        doc("DELETE", "/admin/users/:username/api-keys/:id", "Revoke one API key of a user.", "api-keys")
            .no_content(204)
            .errors(&["api_key_not_found", "api_key_unsupported_user", "user_not_found", "escalation_refused"]),
    ]
}
