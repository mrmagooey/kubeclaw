//! `GET /admin/audit/authz` (S3-T3, gap-closure audit finding N3): the
//! coordinator writes one `authz_audit` row per `authorize()` decision --
//! `crates/policy/src/sql.rs`'s own doc comment -- but until this task
//! nothing read them back, undercutting architecture spec §4.3's framing
//! (the audit answers "why couldn't Bob use the browser tool?"). Grant kind
//! `admin:audit`; the bootstrap admin's `admin:*` already covers it via the
//! same generic `kind:*` matcher every other `admin:<kind>` grant goes
//! through (`kubeclaw_policy::resource::matches_pattern`) -- no new
//! matcher-side code, verified by this file's own integration tests.
//!
//! Read-only: no escalation guard is needed the way `role_routes.rs`/
//! `group_routes.rs` need one -- a read grants nothing to dominate. But
//! unlike `list_roles_route`/`list_quota_route` (which only expose
//! configuration state), this route exposes OTHER principals' activity, so
//! it still MUST be gated behind its own grant, same as every other
//! `admin:*` route -- there is no unauthenticated or ungated path here.

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::audit;
use serde::{Deserialize, Serialize};

use super::error::AdminError;
use super::strict::{StrictPage, StrictQuery, strict_page};
use super::pagination::{exactly, invalid_cursor, Page};
use super::validation;
use super::access::Authed;
use super::{AdminState};


#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListAuditQuery {
    user: Option<String>,
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListAuditQuery);

#[derive(Serialize)]
pub(crate) struct AuditRowResponse {
    id: i64,
    /// The principal as a user reference; `null` for a row with no principal.
    user: serde_json::Value,
    resource: String,
    verb: String,
    verdict: String,
    reason: String,
    turn_id: Option<String>,
    via: Option<String>,
    /// The model's stated reason for a tool call (untrusted text; null when none was given).
    rationale: Option<String>,
    /// The subagent run the row was written inside (null for every other row).
    agent_run_id: Option<String>,
    created_at: String,
}

impl From<audit::AuditRow> for AuditRowResponse {
    fn from(row: audit::AuditRow) -> Self {
        AuditRowResponse {
            id: row.id,
            user: super::userref::joined(row.principal, row.principal_username.as_deref(), row.principal_integration),
            resource: row.resource,
            verb: row.verb,
            verdict: row.verdict,
            reason: row.reason,
            turn_id: row.turn_id,
            via: row.via,
            rationale: row.rationale,
            agent_run_id: row.agent_run_id.map(|r| r.to_string()),
            created_at: super::timefmt::rfc3339(row.created_at),
        }
    }
}

impl AuditRowResponse {
    /// The delegated view of the row: the same fields, with the target's `user` label.
    pub(super) fn with_user_label(self, label: serde_json::Value) -> serde_json::Value {
        let mut v = serde_json::to_value(self).expect("a plain struct serializes");
        if let Some(m) = v.as_object_mut() {
            m.insert("user".to_string(), label);
        }
        v
    }
}

/// An RFC3339 query parameter, or a 400 naming it.
#[allow(clippy::result_large_err)]
pub(super) fn parse_ts(
    name: &str,
    raw: Option<&str>,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, AdminError> {
    super::timefmt::instant_param(name, raw)
}

/// The `user` filter: a username resolved to its id (404 naming `user` when unknown).
#[allow(clippy::result_large_err)]
pub(super) async fn resolve_user(
    state: &AdminState,
    username: Option<&str>,
) -> Result<Option<uuid::Uuid>, AdminError> {
    let Some(username) = username else { return Ok(None) };
    let id = kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
        .await
        .map_err(|_| AdminError::internal())?;
    id.map(Some).ok_or_else(|| {
        AdminError::not_found("no such user").with_field("user")
    })
}

/// `GET /admin/audit/authz[?user=&verdict=&resource=&since=&limit=&
/// cursor=]` (S3-T3). Order: auth, grant, request-shape validation
/// (`verdict` enum, `limit`/`cursor`, `since` parses as RFC3339 -- all 400 on
/// failure, before any DB round trip beyond the grant check itself), `user`
/// resolution (404 if unknown, same pattern as `quota_routes::
/// resolve_subject`), then the query itself. Results newest-first
/// (`ORDER BY id DESC`), keyset-paginated: the cursor holds the last id -- no offset.
pub async fn list_authz_audit_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListAuditQuery>,
) -> Result<Json<Page<AuditRowResponse>>, AdminError> {
    if let Some(msg) = validation::audit_verdict_error(q.verdict.as_deref()) {
        return Err(AdminError::bad_request("invalid_verdict", msg).with_field("verdict"));
    }
    let page = q.page().resolve()?;
    let before_id = exactly::<1>(&page.after)?
        .map(|[id]| id.parse::<i64>().map_err(|_| invalid_cursor()))
        .transpose()?;
    let since = parse_ts("since", q.since.as_deref())?;
    let until = parse_ts("until", q.until.as_deref())?;
    let user_id = resolve_user(&state, q.user.as_deref()).await?;

    let rows = audit::list_authz_audit(
        &state.pool,
        user_id,
        q.verdict.as_deref(),
        q.resource.as_deref(),
        since,
        until,
        before_id,
        page.limit + 1,
    )
    .await
    .map_err(|_| AdminError::internal())?;

    let rows: Vec<AuditRowResponse> = rows.into_iter().map(AuditRowResponse::from).collect();
    Ok(Json(Page::from_probe(rows, page.limit, |r| {
        vec![r.id.to_string()]
    })))
}

/// The declaration of the audit list route.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc("GET", "/admin/audit/authz", "List authorization audit rows, newest first.", "audit")
        .paged()
        .query("user", string(), "Only rows of this user (username).")
        .query("verdict", enum_of(&["allow", "deny"]), "Only rows with this verdict.")
        .query("resource", string(), "Only rows of exactly this resource.")
        .query("since", r("Timestamp"), "At or after this instant (RFC 3339).")
        .query("until", r("Timestamp"), "Before this instant (RFC 3339).")
        .ok(200, page(r("AuditRow")))
        .errors(&["invalid_verdict"])]
}
