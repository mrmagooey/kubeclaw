//! G7 operator tools for `needs_relink` identities: `GET /admin/identities?needs_relink=true[&instance=<id>]` and
//! `POST /admin/identities/clear-relink`. Both need `admin:users`, exactly like linking and unlinking.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use kubeclaw_store::audit::insert_identity_audit;
use kubeclaw_store::identity::{self, RelinkEntry};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};

use super::escalation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

const GRANT: &str = "admin:users";

#[derive(Deserialize)]
pub(crate) struct ListIdentitiesQuery {
    needs_relink: Option<bool>,
    instance: Option<String>,
}

/// 400 unless `needs_relink=true`: this listing exists only for the re-link workflow.
pub async fn list_identities_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Query(q): Query<ListIdentitiesQuery>,
) -> Result<Json<Vec<RelinkEntry>>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    if q.needs_relink != Some(true) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let provider = q.instance.map(|i| format!("channel:{i}"));
    identity::list_needs_relink(&state.pool, provider.as_deref())
        .await
        .map(Json)
        .map_err(|e| {
            tracing::error!(error = %e, "listing needs_relink identities failed");
            StatusCode::INTERNAL_SERVER_ERROR
        })
}

#[derive(Deserialize)]
pub(crate) struct ClearRelinkRequest {
    instance: String,
    native_identity: Option<String>,
}

/// Clears `needs_relink` for one identity or a whole instance (fingerprints are kept) and writes ONE audit row.
pub async fn clear_relink_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminJson(req): AdminJson<ClearRelinkRequest>,
) -> Result<Json<Value>, StatusCode> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, GRANT).await?;
    let provider = format!("channel:{}", req.instance);
    // A10: re-trusting a device identity is at least as sensitive as unlinking it. The actor must dominate every
    // affected owner (unfiltered lookup: the rows are flagged). Bulk: one non-dominated owner refuses the whole call.
    let owners: Vec<uuid::Uuid> = match req.native_identity.as_deref() {
        Some(subject) => identity::get_row(&state.pool, &provider, subject)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map(|r| r.user_id)
            .into_iter()
            .collect(),
        None => identity::needs_relink_owners(&state.pool, &provider)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    };
    if !owners.is_empty() {
        let actor_grants = state
            .policy
            .effective_grants(principal)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        for &owner in &owners {
            let target_grants = state
                .policy
                .effective_grants(PrincipalId(owner))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            if let Some(err) = escalation::not_dominated(&actor_grants, &target_grants) {
                escalation::log_refusal(
                    principal,
                    "user",
                    &owner.to_string(),
                    "clear_relink",
                    &err,
                );
                return Err(StatusCode::FORBIDDEN);
            }
        }
    }
    let cleared = identity::clear_relink(
        &state.pool,
        &provider,
        req.native_identity.as_deref(),
        &owners,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "clearing needs_relink failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    let via = if req.native_identity.is_some() {
        "admin_one"
    } else {
        "admin_bulk"
    };
    let reason = format!(
        "needs_relink_cleared;via={via};instance={};count={cleared}",
        req.instance
    );
    insert_identity_audit(
        &state.pool,
        Some(principal.0),
        "identity:key",
        "allow",
        &reason,
        None,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "auditing a needs_relink clear failed");
        StatusCode::INTERNAL_SERVER_ERROR
    })?;
    tracing::info!(admin = %principal.0, action = "clear_relink", instance = ?req.instance, count = cleared, "admin cleared needs_relink");
    Ok(Json(json!({ "cleared": cleared })))
}
