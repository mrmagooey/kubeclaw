//! The user-facing side of delegated access on the admin listener (docs/specs/2026-12-05-v2-delegated-access.md D4, D5, D14, D15):
//!
//! - `GET /v1/access-grants` (session or API key): the grants in which the caller is the target, who can see me (D14).
//! - `GET /v1/usage` (session or API key): the caller's own usage rollup (D15).
//! - `GET /v1/delegated/users` and `GET /v1/delegated/usage?user=` (login session only, D5): the targets the caller holds an active
//!   grant on, and the `usage_read` view of one of them.
//!
//! Every `/v1/delegated/*` handler takes [`crate::delegation::Session`] (the session guard, first among the extractors) and asks [`crate::delegation`] what the caller
//! may see; none reads `access_grant`. A tool-call key (key scope) never reaches these routes: the access middleware refuses it
//! outside `/v1/tool-calls`. Usage is the daily rollup by model and by day, no per-call ledger. Converted to the API conventions
//! (docs/specs/2026-12-06-v2-api-consistency.md section 3): strict query, `{items, next_cursor}` lists with keyset paging, the usage
//! reports are reports (`by_model`, `by_day`, `from_date`, `to_date`; no `items`), one timestamp format.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::usage::{self as store, GroupBy, ReportFilters};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::access_grant_routes::own_view;
use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::strict::{strict_page, StrictPage, StrictQuery};
use super::usage_routes::{report_range_named, rows_response, ReportRowResponse};
use super::AdminState;
use crate::delegation::{self, ReadSurface, Session};

/// A session or an API key; the answer is about the caller only.
const OWN: Access = Access::Authenticated {
    handler_enforced: Some("own data only"),
};

/// A login session only; the answer is scoped by the caller's active grants (`crate::delegation`).
pub(crate) const DELEGATED: Access = Access::Authenticated {
    handler_enforced: Some("session only; targets of the caller's active grants"),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/access-grants", mine_route, OWN)
        .get("/v1/usage", own_usage_route, OWN)
        .get("/v1/delegated/users", users_route, DELEGATED)
        .get("/v1/delegated/usage", delegated_usage_route, DELEGATED)
}

fn internal(what: &str, e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "delegated access {what} failed");
    AdminError::internal()
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/access-grants

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PageParams {
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(PageParams);

/// `GET /v1/access-grants[?limit=&cursor=]`: every grant (active and past, newest first) in which the caller is the target: the
/// operator's grant object without `target`, `granted_by` and `grantor_qualifies`.
async fn mine_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let rows = delegation::watchers(&state.pool, principal, after, page.limit + 1)
        .await
        .map_err(|e| internal("grants", e))?;
    let page = Page::from_probe(rows, page.limit, |g| ts_id_key(g.created_at, g.id));
    Ok(Json(page.map(|g| own_view(&g))))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/delegated/users

/// `GET /v1/delegated/users[?limit=&cursor=]`: the users the caller may act for: one item per active grant, with its scopes and expiry,
/// ordered by username (keyset on username and grant id).
async fn users_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let all = delegation::targets(&state.pool, caller)
        .await
        .map_err(|e| internal("users", e))?;
    let page = Page::from_all(all, &page, |t| {
        vec![t.username.clone(), t.grant_id.to_string()]
    });
    delegation::audit_read(&state.pool, caller, ReadSurface::Users, &page.items).await?;
    Ok(Json(page.map(|t| t.view())))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/usage and GET /v1/delegated/usage

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnUsageQuery {
    from_date: Option<String>,
    to_date: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DelegatedUsageQuery {
    user: String,
    from_date: Option<String>,
    to_date: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct UsageResponse {
    /// The reference `{id, username, integration}` of the user the rollup is about: the caller's own on `/v1/usage`.
    user: Value,
    from_date: String,
    to_date: String,
    by_model: Vec<ReportRowResponse>,
    by_day: Vec<ReportRowResponse>,
}

/// The rollup of one principal over the inclusive UTC date range, by model and by day.
async fn usage_of(
    state: &AdminState,
    principal: Uuid,
    range: (chrono::NaiveDate, chrono::NaiveDate),
    user: Value,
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
        from_date: from.to_string(),
        to_date: to.to_string(),
        by_model: rows_response(by_model),
        by_day: rows_response(by_day),
    }))
}

/// `GET /v1/usage[?from_date=&to_date=]`: the caller's own usage (UTC `YYYY-MM-DD`, both inclusive, default this month). A report, not a
/// collection: `{user, from_date, to_date, by_model, by_day}`, `user` being the caller's own reference (as in the delegated report).
async fn own_usage_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(q): StrictQuery<OwnUsageQuery>,
) -> Result<Json<UsageResponse>, AdminError> {
    let range = usage_range(&q.from_date, &q.to_date)?;
    let (username, integration) =
        kubeclaw_store::rbac::username_and_integration(&state.pool, principal.0)
            .await
            .map_err(|e| internal("user lookup", e))?
            .ok_or_else(AdminError::unauthorized)?;
    usage_of(
        &state,
        principal.0,
        range,
        delegation::user_label(principal.0, &username, integration),
    )
    .await
}

/// `GET /v1/delegated/usage?user=<username>[&from_date=&to_date=]` (`usage_read`): the usage of one user the caller holds an active grant
/// on, with that user's reference under `user`. `user` is required; an unknown name and a name outside the caller's visible set are the
/// same 404.
async fn delegated_usage_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<DelegatedUsageQuery>,
) -> Result<Json<UsageResponse>, AdminError> {
    let target = delegation::resolve_one(&state.pool, caller, Scope::UsageRead, &q.user).await?;
    let range = usage_range(&q.from_date, &q.to_date)?;
    delegation::audit_read(
        &state.pool,
        caller,
        ReadSurface::Usage,
        std::slice::from_ref(&target),
    )
    .await?;
    usage_of(&state, target.id, range, target.label()).await
}

fn usage_range(
    from: &Option<String>,
    to: &Option<String>,
) -> Result<(chrono::NaiveDate, chrono::NaiveDate), AdminError> {
    report_range_named(from.as_deref(), to.as_deref(), ("from_date", "to_date"))
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const RANGE: &[&str] = &["invalid_date", "invalid_range", "range_too_long"];
    let from = (
        "from_date",
        string(),
        "First UTC day, `YYYY-MM-DD` (default: the first of this month).",
    );
    let to = (
        "to_date",
        string(),
        "Last UTC day, inclusive (default: today).",
    );
    let target = obj(vec![
        ("user", r("UserRef")),
        ("grant_id", uuid()),
        ("scopes", array(r("Scope"))),
        ("expires_at", ts_or_null()),
    ]);
    vec![
        doc(
            "GET",
            "/v1/access-grants",
            "The grants under which others may see the caller's data (the caller is the target).",
            "delegated",
        )
        .paged()
        .ok(200, page(r("AccessGrantTargetView"))),
        doc(
            "GET",
            "/v1/usage",
            "The caller's own usage, by model and by day.",
            "usage",
        )
        .query(from.0, from.1.clone(), from.2)
        .query(to.0, to.1.clone(), to.2)
        .ok(200, r("UsageReport"))
        .errors(RANGE),
        doc(
            "GET",
            "/v1/delegated/users",
            "The users the caller holds an active access grant on.",
            "delegated",
        )
        .paged()
        .ok(200, page(target))
        .errors(&["session_required"]),
        doc(
            "GET",
            "/v1/delegated/usage",
            "A granted user's usage (`usage_read`).",
            "delegated",
        )
        .query_required("user", string(), "The username of the target.")
        .query(from.0, from.1, from.2)
        .query(to.0, to.1, to.2)
        .ok(200, r("UsageReport"))
        .errors(&[
            "session_required",
            "invalid_date",
            "invalid_range",
            "range_too_long",
        ]),
    ]
}
