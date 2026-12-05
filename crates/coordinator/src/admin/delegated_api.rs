//! The user-facing side of delegated access on the admin listener (docs/specs/2026-12-05-v2-delegated-access.md D4, D5, D14, D15):
//!
//! - `GET /v1/access-grants/mine` (session or API key): who can see me (D14).
//! - `GET /v1/usage` (session or API key): the caller's own usage rollup (D15).
//! - `GET /v1/delegated/users` and `GET /v1/delegated/usage?user=` (login session only, D5): the targets the caller holds an active
//!   grant on, and the `usage_read` view of one of them.
//!
//! Every `/v1/delegated/*` handler starts with [`crate::delegation::require_session`] and asks [`crate::delegation`] what the caller
//! may see; none reads `access_grant`. A tool-call key (key scope) never reaches these routes: the access middleware refuses it
//! outside `/v1/tool-calls`. Usage is the daily rollup by model and by day, no per-call ledger.

#![allow(clippy::result_large_err)]

use std::collections::HashSet;
use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::access_grant::{self, ListFilter, Scope};
use kubeclaw_store::usage::{self as store, GroupBy, ReportFilters};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::pagination::{AdminQuery, Page};
use super::usage_routes::{report_range, rows_response, ReportRowResponse};
use super::AdminState;
use crate::delegation::{self, require_session, Selection};

/// A session or an API key; the answer is about the caller only.
const OWN: Access = Access::Authenticated {
    handler_enforced: Some("own data only"),
};

/// A login session only; the answer is scoped by the caller's active grants (`crate::delegation`).
const DELEGATED: Access = Access::Authenticated {
    handler_enforced: Some("session only; targets of the caller's active grants"),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/access-grants/mine", mine_route, OWN)
        .get("/v1/usage", own_usage_route, OWN)
        .get("/v1/delegated/users", users_route, DELEGATED)
        .get("/v1/delegated/usage", delegated_usage_route, DELEGATED)
}

fn internal(what: &str, e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "delegated access {what} failed");
    AdminError::internal()
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/access-grants/mine

/// `GET /v1/access-grants/mine`: every grant (active and past, newest first, at most 500) in which the caller is the target.
async fn mine_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
) -> Result<Json<Page<Value>>, AdminError> {
    let rows = access_grant::list_for_target(&state.pool, principal.0)
        .await
        .map_err(|e| internal("mine", e))?;
    let filter = ListFilter {
        target: Some(principal.0),
        active_only: true,
        ..Default::default()
    };
    let active: HashSet<Uuid> = access_grant::list(&state.pool, filter)
        .await
        .map_err(|e| internal("mine", e))?
        .into_iter()
        .map(|g| g.id)
        .collect();
    let items = rows
        .iter()
        .map(|g| {
            json!({
                "id": g.id,
                "delegate": {"username": g.delegate_username, "integration": g.delegate_integration},
                "scopes": g.scopes,
                "reason": g.reason,
                "granted_at": g.created_at,
                "expires_at": g.expires_at,
                "revoked_at": g.revoked_at,
                "active": active.contains(&g.id),
            })
        })
        .collect();
    Ok(Json(Page {
        items,
        next_cursor: None,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/delegated/users

/// `GET /v1/delegated/users`: the users the caller may act for: one item per active grant, with its scopes and expiry.
async fn users_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
) -> Result<Json<Page<Value>>, AdminError> {
    let caller = require_session(&authed)?;
    let all = access_grant::active_for_delegate(&state.pool, caller.0)
        .await
        .map_err(|e| internal("users", e))?;
    let items = all
        .iter()
        .map(|g| delegation::Target::from_grant(g).view())
        .collect();
    Ok(Json(Page {
        items,
        next_cursor: None,
    }))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/usage and GET /v1/delegated/usage

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnUsageQuery {
    from: Option<String>,
    to: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DelegatedUsageQuery {
    user: Option<String>,
    from: Option<String>,
    to: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct UsageResponse {
    /// The label of the user the rollup is about (delegated reads only).
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<Value>,
    from: String,
    to: String,
    by_model: Vec<ReportRowResponse>,
    by_day: Vec<ReportRowResponse>,
}

/// The rollup of one principal over the inclusive UTC date range, by model and by day.
async fn usage_of(
    state: &AdminState,
    principal: Uuid,
    range: (chrono::NaiveDate, chrono::NaiveDate),
    user: Option<Value>,
) -> Result<Json<UsageResponse>, AdminError> {
    let filters = ReportFilters {
        principal: Some(principal),
        ..Default::default()
    };
    let (from, to) = range;
    let by_model = store::report(&state.pool, from, to, GroupBy::Model, &filters)
        .await
        .map_err(|e| internal("usage", e))?;
    let by_day = store::report(&state.pool, from, to, GroupBy::Day, &filters)
        .await
        .map_err(|e| internal("usage", e))?;
    Ok(Json(UsageResponse {
        user,
        from: from.to_string(),
        to: to.to_string(),
        by_model: rows_response(by_model),
        by_day: rows_response(by_day),
    }))
}

/// `GET /v1/usage[?from=&to=]`: the caller's own usage (dates as the operator report: UTC `YYYY-MM-DD`, default this month).
async fn own_usage_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminQuery(q): AdminQuery<OwnUsageQuery>,
) -> Result<Json<UsageResponse>, AdminError> {
    let range = report_range(q.from.as_deref(), q.to.as_deref())?;
    usage_of(&state, principal.0, range, None).await
}

/// `GET /v1/delegated/usage?user=<username>[&from=&to=]` (`usage_read`): the usage of one user the caller holds an active grant on.
/// `user` is required; an unknown name and a name outside the caller's visible set are the same 404.
async fn delegated_usage_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminQuery(q): AdminQuery<DelegatedUsageQuery>,
) -> Result<Json<UsageResponse>, AdminError> {
    let caller = require_session(&authed)?;
    let Some(user) = q.user.as_deref() else {
        return Err(
            AdminError::bad_request("user_required", "`user` (a username) is required")
                .with_field("user"),
        );
    };
    let Selection::One(target) =
        delegation::resolve_user(&state.pool, caller, Scope::UsageRead, Some(user)).await?
    else {
        return Err(delegation::user_not_found());
    };
    let range = report_range(q.from.as_deref(), q.to.as_deref())?;
    usage_of(&state, target.id, range, Some(target.label())).await
}
