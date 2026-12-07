//! Delegated audit history (docs/specs/2026-12-05-v2-delegated-access.md D4, D6): `GET /v1/delegated/audit`, scope `audit_read`.
//!
//! - Login session only. The rows are the `authz_audit` rows whose `principal` is a visible target (`principal = ANY(targets)` in
//!   SQL, never a caller filter), newest first, in the operator route's row shape (`GET /admin/audit/authz`) with the target's `user`
//!   label in place of `user_id`/`username`. Paging, `limit` and filters are the operator route's: `cursor` (keyset on the row id),
//!   `limit`, `verdict`, `resource` (exact match), `since`, `until`; `?user=<username>` narrows to one target.
//! - Principal match only: a row that merely MENTIONS the target (an operator's grant row, whose principal is the operator) is not
//!   returned. Rows written about the target by delegates (decision rows with `via` `delegate:<uuid>`, argument-read rows on
//!   `approval:<id>`) carry the target as principal and ARE returned, so an auditor sees who decided or read.
//! - `authz_audit` holds no tool arguments or results; `rationale` is model text and `resource` names a tool, capability, sandbox or
//!   approval, never an argument body.
//! - `?user=` unknown or not visible is `delegation::user_not_found`; an empty visible set is an empty page.
//! - Strict query (`unknown_parameter`); parameter errors have their own codes with `field`: `invalid_verdict`, `invalid_since`,
//!   `invalid_until`, `invalid_limit`, `invalid_cursor`. `since` is inclusive and `until` exclusive; `created_at` is the one timestamp
//!   format.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::audit;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::access::AdminRoutes;
use super::audit_routes::AuditRowResponse;
use super::delegated_api::DELEGATED;
use super::error::AdminError;
use super::pagination::{exactly, invalid_cursor, Page};
use super::strict::{strict_page, StrictPage, StrictQuery};
use super::timefmt;
use super::AdminState;
use crate::delegation::{self, ReadSurface, Session};

const SCOPE: Scope = Scope::AuditRead;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/audit", list_route, DELEGATED)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    user: Option<String>,
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

/// `verdict` is `allow` or `deny`.
pub(super) fn check_verdict(verdict: Option<&str>) -> Result<(), AdminError> {
    match verdict {
        None | Some("allow") | Some("deny") => Ok(()),
        Some(_) => Err(AdminError::bad_request(
            "invalid_verdict",
            "verdict must be \"allow\" or \"deny\"",
        )
        .with_field("verdict")),
    }
}

/// An RFC 3339 instant of `since` or `until`; `invalid_<name>` naming it.
pub(super) fn instant(
    name: &str,
    raw: Option<&str>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AdminError> {
    super::timefmt::instant_param(name, raw)
}

/// `GET /v1/delegated/audit[?user=&verdict=&resource=&since=&until=&limit=&cursor=]`.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    check_verdict(q.verdict.as_deref())?;
    let page = q.page().resolve()?;
    let before_id = exactly::<1>(&page.after)?
        .map(|[id]| id.parse::<i64>().map_err(|_| invalid_cursor()))
        .transpose()?;
    let since = instant("since", q.since.as_deref())?;
    let until = instant("until", q.until.as_deref())?;
    let targets = delegation::resolve_user(&state.pool, caller, SCOPE, q.user.as_deref())
        .await?
        .into_targets();
    let principals: Vec<Uuid> = targets.iter().map(|t| t.id).collect();
    if principals.is_empty() {
        return Ok(Json(Page {
            items: Vec::new(),
            next_cursor: None,
        }));
    }
    // O6: the row is written FIRST, so the query below already contains it (it sorts first on page 1 and never moves later pages: the
    // cursor is a keyset on the id, and newer rows have larger ids). An auditor's reads of a target appear in that target's audit.
    delegation::audit_read(&state.pool, caller, ReadSurface::Audit, &targets).await?;
    let rows = audit::list_authz_audit_for(
        &state.pool,
        &principals,
        q.verdict.as_deref(),
        q.resource.as_deref(),
        since,
        until,
        before_id,
        page.limit + 1,
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "delegated audit lookup failed");
        AdminError::internal()
    })?;
    let labels = delegation::labels(&targets);
    let page = Page::from_probe(rows, page.limit, |r| vec![r.id.to_string()]);
    Ok(Json(page.map(|row| {
        let label = row
            .principal
            .and_then(|p| labels.get(&p).cloned())
            .unwrap_or(Value::Null);
        let mut v = AuditRowResponse::from(row).with_user_label(label);
        timefmt::instants(&mut v, &["created_at"]);
        v
    })))
}

/// The declarations of this route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/v1/delegated/audit",
        "A granted user's authorization audit rows (`audit_read`).",
        "delegated",
    )
    .query("user", string(), "Only this granted user.")
    .query(
        "verdict",
        enum_of(&["allow", "deny"]),
        "Only rows with this verdict.",
    )
    .query("resource", string(), "Only rows for this resource.")
    .query("since", ts(), "Rows at or after this instant (inclusive).")
    .query("until", ts(), "Rows before this instant (exclusive).")
    .paged()
    .ok(200, page(r("AuditRow")))
    .errors(&["session_required"])]
}
