//! `POST/GET /admin/users/:username/api-keys`, `GET/DELETE .../api-keys/:id` (forgejo #1).
//!
//! An admin API key is a long-lived, revocable credential (`Authorization: Bearer kcak_...`) that authenticates as its
//! owning user with exactly that user's grants. Managed by the user themself (session or key) or an `admin:users`
//! holder. The plaintext is returned once, by create; nothing else ever returns or logs it.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_store::api_key::{self, ApiKeyRow, CreateOutcome};
use kubeclaw_policy::Verb;
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::escalation;
use super::{authenticated_principal, json_error, require_admin_grant, AdminJson, AdminState};

const GRANT: &str = "admin:users";
const MIN_EXPIRES_IN_SECS: u64 = 60;
/// Ten years.
const MAX_EXPIRES_IN_SECS: u64 = 10 * 365 * 24 * 3600;
const MAX_NAME_CHARS: usize = 64;

fn unauthorized() -> Response {
    // Bare, like every other 401 on the admin surface.
    StatusCode::UNAUTHORIZED.into_response()
}

fn forbidden() -> Response {
    json_error(
        StatusCode::FORBIDDEN,
        "forbidden",
        "not permitted to manage this user's API keys",
    )
}

fn internal() -> Response {
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

struct Target {
    caller: PrincipalId,
    user_id: Uuid,
    is_self: bool,
}

/// Authenticates the caller and authorizes them for `username`'s keys: the user themself, or an `admin:users`
/// holder. The caller's right is decided BEFORE the target's existence is revealed (403 vs 404).
#[allow(clippy::result_large_err)]
async fn authorize(
    state: &AdminState,
    headers: &HeaderMap,
    username: &str,
) -> Result<Target, Response> {
    let caller = match authenticated_principal(state, headers).await {
        Ok(p) => p,
        Err(e) => return Err(e.into_response()),
    };
    let target: Option<(Uuid, String)> =
        sqlx::query_as(r#"SELECT id, kind FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| internal())?;
    let is_self = target.as_ref().is_some_and(|(id, _)| *id == caller.0);
    if !is_self {
        match require_admin_grant(state.policy.as_ref(), caller, GRANT, Verb::Admin).await {
            Ok(()) => {}
            Err(e) if e.status == StatusCode::FORBIDDEN => return Err(forbidden()),
            Err(e) => return Err(e.into_response()),
        }
    }
    match target {
        Some((user_id, kind))
            if kind == "human" && user_id != kubeclaw_store::ANONYMOUS_PRINCIPAL =>
        {
            Ok(Target {
                caller,
                user_id,
                is_self,
            })
        }
        Some(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "api_key_unsupported_user",
            "API keys can only be issued to human users",
        )),
        None => Err(json_error(
            StatusCode::NOT_FOUND,
            "user_not_found",
            "no such user",
        )),
    }
}

/// One audit row per mutation (`verb = 'admin'`); never the key.
async fn audit(state: &AdminState, admin: PrincipalId, reason: &str) {
    if let Err(e) = kubeclaw_store::audit::insert_audit(
        &state.pool,
        admin.0,
        "admin",
        "admin:api_keys",
        "allow",
        reason,
        Some("admin"),
    )
    .await
    {
        tracing::error!(error = %e, "writing an admin api-key audit row failed");
    }
}

#[derive(Serialize)]
struct KeyView {
    id: Uuid,
    name: String,
    prefix: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

impl From<ApiKeyRow> for KeyView {
    fn from(r: ApiKeyRow) -> Self {
        KeyView {
            id: r.id,
            name: r.name,
            prefix: r.prefix,
            created_at: r.created_at,
            expires_at: r.expires_at,
            last_used_at: r.last_used_at,
            revoked_at: r.revoked_at,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateRequest {
    name: String,
    expires_in_secs: Option<u64>,
}

#[derive(Serialize)]
struct CreateResponse {
    id: Uuid,
    name: String,
    prefix: String,
    /// Shown exactly once.
    key: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
}

pub async fn create_api_key_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
    AdminJson(body): AdminJson<CreateRequest>,
) -> Response {
    let t = match authorize(&state, &headers, &username).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    // A leaked key must not be able to make itself persistent by minting successors.
    if super::bearer_token(&headers).is_some_and(|t| t.starts_with(api_key::KEY_PREFIX)) {
        return json_error(
            StatusCode::FORBIDDEN,
            "api_key_cannot_mint",
            "API keys cannot create API keys; authenticate with a session",
        );
    }
    let name = body.name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(|c| c.is_control())
    {
        return json_error(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "name must be 1-64 characters with no control characters",
        );
    }
    if let Some(s) = body.expires_in_secs {
        if !(MIN_EXPIRES_IN_SECS..=MAX_EXPIRES_IN_SECS).contains(&s) {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_expiry",
                "expires_in_secs must be between 60 and 315360000 (10 years)",
            );
        }
    }
    // Issuing a key FOR someone else is an impersonation path like set-password: the actor must already dominate the
    // target's grants.
    if !t.is_self {
        let grants = async {
            let actor = state.policy.effective_grants(t.caller).await?;
            let target = state
                .policy
                .effective_grants(PrincipalId(t.user_id))
                .await?;
            anyhow::Ok((actor, target))
        }
        .await;
        let Ok((actor, target)) = grants else {
            return internal();
        };
        if let Some(err) = escalation::not_dominated(&actor, &target) {
            escalation::log_refusal(t.caller, "user", &username, "create_api_key", &err);
            return json_error(
                StatusCode::FORBIDDEN,
                "escalation_refused",
                &err.to_string(),
            );
        }
    }
    match api_key::create(&state.pool, t.user_id, name, body.expires_in_secs).await {
        Ok(CreateOutcome::Created { row, plaintext }) => {
            audit(
                &state,
                t.caller,
                &format!(
                    "create api key id={} user={:?} name={:?}",
                    row.id, username, row.name
                ),
            )
            .await;
            (
                StatusCode::CREATED,
                Json(CreateResponse {
                    id: row.id,
                    name: row.name,
                    prefix: row.prefix,
                    key: plaintext,
                    created_at: row.created_at,
                    expires_at: row.expires_at,
                }),
            )
                .into_response()
        }
        Ok(CreateOutcome::NameTaken) => json_error(
            StatusCode::CONFLICT,
            "api_key_name_taken",
            "this user already has an API key with that name",
        ),
        Err(_) => internal(),
    }
}

pub async fn list_api_keys_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(username): Path<String>,
) -> Response {
    let t = match authorize(&state, &headers, &username).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match api_key::list(&state.pool, t.user_id).await {
        Ok(rows) => {
            let items: Vec<KeyView> = rows.into_iter().map(Into::into).collect();
            Json(serde_json::json!({ "items": items, "next_cursor": null })).into_response()
        }
        Err(_) => internal(),
    }
}

fn key_not_found() -> Response {
    json_error(
        StatusCode::NOT_FOUND,
        "api_key_not_found",
        "no such API key",
    )
}

pub async fn get_api_key_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((username, id)): Path<(String, Uuid)>,
) -> Response {
    let t = match authorize(&state, &headers, &username).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match api_key::get(&state.pool, t.user_id, id).await {
        Ok(Some(row)) => Json(KeyView::from(row)).into_response(),
        Ok(None) => key_not_found(),
        Err(_) => internal(),
    }
}

/// DELETE = revoke (sets `revoked_at`; the row stays for audit). Idempotent.
pub async fn revoke_api_key_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path((username, id)): Path<(String, Uuid)>,
) -> Response {
    let t = match authorize(&state, &headers, &username).await {
        Ok(t) => t,
        Err(r) => return r,
    };
    match api_key::revoke(&state.pool, t.user_id, id).await {
        Ok(true) => {
            audit(
                &state,
                t.caller,
                &format!("revoke api key id={id} user={username:?}"),
            )
            .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => key_not_found(),
        Err(_) => internal(),
    }
}
