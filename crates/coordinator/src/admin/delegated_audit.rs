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

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::audit::{self, AuditRow};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{AdminRoutes, Authed};
use super::audit_routes::parse_ts;
use super::delegated_api::DELEGATED;
use super::error::AdminError;
use super::pagination::{exactly, invalid_cursor, AdminQuery, Page, PageQuery};
use super::validation;
use super::AdminState;
use crate::delegation::{self, require_session};

const SCOPE: Scope = Scope::AuditRead;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/audit", list_route, DELEGATED)
}

#[derive(Deserialize)]
struct ListQuery {
    user: Option<String>,
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
}

/// The operator row view with the target's `user` label.
fn view(row: AuditRow, label: Value) -> Value {
    json!({
        "id": row.id,
        "user": label,
        "resource": row.resource,
        "verb": row.verb,
        "verdict": row.verdict,
        "reason": row.reason,
        "turn_id": row.turn_id,
        "via": row.via,
        "rationale": row.rationale,
        "agent_run_id": row.agent_run_id.map(|r| r.to_string()),
        "created_at": row.created_at.to_rfc3339(),
    })
}

/// `GET /v1/delegated/audit[?user=&verdict=&resource=&since=&until=&limit=&cursor=]`.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminQuery(q): AdminQuery<ListQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let caller = require_session(&authed)?;
    if let Some(msg) = validation::audit_verdict_error(q.verdict.as_deref()) {
        return Err((axum::http::StatusCode::BAD_REQUEST, msg.to_string()).into());
    }
    let page = page.resolve()?;
    let before_id = exactly::<1>(&page.after)?
        .map(|[id]| id.parse::<i64>().map_err(|_| invalid_cursor()))
        .transpose()?;
    let since = parse_ts("since", q.since.as_deref())?;
    let until = parse_ts("until", q.until.as_deref())?;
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
        view(row, label)
    })))
}
