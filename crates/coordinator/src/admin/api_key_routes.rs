//! `POST/GET /admin/users/:username/api-keys`, `GET/DELETE .../api-keys/:id` (forgejo #1).
//!
//! An admin API key is a long-lived, revocable credential (`Authorization: Bearer kcak_...`) that authenticates as its
//! owning user with exactly that user's grants. Managed by the user themself (session or key) or an `admin:users`
//! holder. The plaintext is returned once, by create; nothing else ever returns or logs it.

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_policy::Verb;
use kubeclaw_store::api_key::{self, ApiKeyRow, CreateOutcome};
use kubeclaw_store::PrincipalId;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::error::AdminError;
use super::escalation;
use super::pagination::{parse_ts_id, ts_id_key, AdminQuery, Page, PageQuery};
use super::access::Authed;
use super::{require_admin_grant, AdminJson, AdminState};

const GRANT: &str = "admin:users";
const MIN_EXPIRES_IN_SECS: u64 = 60;
/// Ten years.
const MAX_EXPIRES_IN_SECS: u64 = 10 * 365 * 24 * 3600;
const MAX_NAME_CHARS: usize = 64;

struct Target {
    caller: PrincipalId,
    user_id: Uuid,
    is_self: bool,
}

/// Authorizes the (already authenticated, by the access middleware) caller for `username`'s keys: the user themself, or an `admin:users`
/// holder with `verb` (`Verb::Read` for the GET routes, `Verb::Admin` for create/revoke). The caller's right is
/// decided BEFORE the target's existence is revealed (403 vs 404).
async fn authorize(
    state: &AdminState,
    caller: PrincipalId,
    username: &str,
    verb: Verb,
) -> Result<Target, AdminError> {
    let target: Option<(Uuid, String)> =
        sqlx::query_as(r#"SELECT id, kind FROM "user" WHERE username = $1"#)
            .bind(username)
            .fetch_optional(&state.pool)
            .await
            .map_err(|_| AdminError::internal())?;
    let is_self = target.as_ref().is_some_and(|(id, _)| *id == caller.0);
    if !is_self {
        require_admin_grant(state.policy.as_ref(), caller, GRANT, verb).await?;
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
        Some(_) => Err(AdminError::bad_request(
            "api_key_unsupported_user",
            "API keys can only be issued to human users",
        )),
        None => Err(AdminError::new(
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
pub(crate) struct KeyView {
    id: Uuid,
    name: String,
    prefix: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    last_used_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
    approvals: bool,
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
            approvals: r.approvals,
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct CreateRequest {
    name: String,
    expires_in_secs: Option<u64>,
    /// Lets the key read and decide the user's approvals (`/v1/approvals*`); only the key's own user may set it.
    #[serde(default)]
    approvals: bool,
}

#[derive(Serialize)]
pub(crate) struct CreateResponse {
    id: Uuid,
    name: String,
    prefix: String,
    /// Shown exactly once.
    key: String,
    created_at: DateTime<Utc>,
    expires_at: Option<DateTime<Utc>>,
    approvals: bool,
}

pub async fn create_api_key_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Authed { principal: caller, .. }: Authed,
    Path(username): Path<String>,
    AdminJson(body): AdminJson<CreateRequest>,
) -> Result<(StatusCode, Json<CreateResponse>), AdminError> {
    let t = authorize(&state, caller, &username, Verb::Admin).await?;
    // A leaked key must not be able to make itself persistent by minting successors.
    if super::bearer_token(&headers).is_some_and(|t| t.starts_with(api_key::KEY_PREFIX)) {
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
    let status: Option<String> = sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1"#)
        .bind(t.user_id)
        .fetch_optional(&state.pool)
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
            return Err(AdminError::internal());
        };
        if let Some(err) = escalation::not_dominated(&actor, &target) {
            escalation::log_refusal(t.caller, "user", &username, "create_api_key", &err);
            return Err(AdminError::forbidden_because(
                "escalation_refused",
                err.to_string(),
            ));
        }
    }
    match api_key::create_with_approvals(&state.pool, t.user_id, name, body.expires_in_secs, body.approvals).await {
        Ok(CreateOutcome::Created { row, plaintext }) => {
            audit(
                &state,
                t.caller,
                &format!(
                    "create api key id={} user={:?} name={:?}{}",
                    row.id,
                    username,
                    row.name,
                    if row.approvals { " approvals=true" } else { "" }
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
                    created_at: row.created_at,
                    expires_at: row.expires_at,
                    approvals: row.approvals,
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
    Path(username): Path<String>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<KeyView>>, AdminError> {
    let t = authorize(&state, caller, &username, Verb::Read).await?;
    let page = page.resolve()?;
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
    Path((username, id)): Path<(String, Uuid)>,
) -> Result<Json<KeyView>, AdminError> {
    let t = authorize(&state, caller, &username, Verb::Read).await?;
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
    Path((username, id)): Path<(String, Uuid)>,
) -> Result<StatusCode, AdminError> {
    let t = authorize(&state, caller, &username, Verb::Admin).await?;
    match api_key::revoke(&state.pool, t.user_id, id).await {
        Ok(true) => {
            audit(
                &state,
                t.caller,
                &format!("revoke api key id={id} user={username:?}"),
            )
            .await;
            Ok(StatusCode::NO_CONTENT)
        }
        Ok(false) => Err(key_not_found()),
        Err(_) => Err(AdminError::internal()),
    }
}
