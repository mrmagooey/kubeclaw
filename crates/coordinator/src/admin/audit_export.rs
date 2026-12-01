//! `GET /admin/audit/authz/export` (docs/specs/2026-12-01-v2-data-governance.md section 7): the audit rows as NDJSON, oldest first, in
//! keyset batches. Each batch is its own pool query (no connection is held while a slow client reads), the batch cutoff keeps rows
//! younger than five seconds out so a puller that resumes with `after_id = last id received` skips nothing, and the grant is re-checked
//! before each batch. The route is merged outside the request timeout and counted by [`AuditExportStreams`] (8 in total, 2 per
//! principal).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use kubeclaw_policy::Verb;
use kubeclaw_store::audit::{self, ExportFilters};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::audit_routes::{parse_ts, resolve_user, AuditRowResponse};
use super::error::AdminError;
use super::pagination::AdminQuery;
use super::{validation, AdminState};

/// Exports open at once in this process.
pub const MAX_EXPORTS: usize = 8;
/// Exports open at once for one principal.
pub const MAX_EXPORTS_PER_PRINCIPAL: usize = 2;
/// Rows per batch.
const BATCH: i64 = 1000;
/// The grant a caller needs, checked at the start and before every batch.
const RESOURCE: &str = "admin:audit";

/// The export route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get(
        "/admin/audit/authz/export",
        export_route,
        Access::read(RESOURCE),
    )
}

/// Counts open exports, in total and per principal.
#[derive(Clone)]
pub struct AuditExportStreams {
    inner: Arc<Inner>,
}

struct Inner {
    global_cap: usize,
    per_principal_cap: usize,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for AuditExportStreams {
    fn default() -> Self {
        Self::with_caps(MAX_EXPORTS, MAX_EXPORTS_PER_PRINCIPAL)
    }
}

impl AuditExportStreams {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                global_cap: global,
                per_principal_cap: per_principal,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// A permit for one more export, or `None` at either cap.
    fn acquire(&self, principal: PrincipalId) -> Option<ExportPermit> {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.1.get(&principal.0).copied().unwrap_or(0);
        if open.0 >= self.inner.global_cap || mine >= self.inner.per_principal_cap {
            return None;
        }
        open.0 += 1;
        open.1.insert(principal.0, mine + 1);
        Some(ExportPermit {
            inner: self.inner.clone(),
            principal: principal.0,
        })
    }
}

/// Held by an export for its whole life; dropping it frees the slot.
struct ExportPermit {
    inner: Arc<Inner>,
    principal: Uuid,
}

impl Drop for ExportPermit {
    fn drop(&mut self) {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        open.0 = open.0.saturating_sub(1);
        if let Some(n) = open.1.get_mut(&self.principal) {
            *n -= 1;
            if *n == 0 {
                open.1.remove(&self.principal);
            }
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct ExportQuery {
    user: Option<String>,
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
    after_id: Option<String>,
}

fn dash(v: Option<&str>) -> &str {
    v.unwrap_or("-")
}

/// Order: auth and grant (the access table), query shape (400), `user` (404), the cap (429 `export_limit`), the start audit row, then
/// the body.
#[allow(clippy::result_large_err)]
async fn export_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminQuery(q): AdminQuery<ExportQuery>,
) -> Result<Response, AdminError> {
    if let Some(msg) = validation::audit_verdict_error(q.verdict.as_deref()) {
        return Err((StatusCode::BAD_REQUEST, msg.to_string()).into());
    }
    let since = parse_ts("since", q.since.as_deref())?;
    let until = parse_ts("until", q.until.as_deref())?;
    let after_id = match q.after_id.as_deref() {
        None => 0,
        Some(raw) => raw.parse::<i64>().ok().filter(|n| *n > 0).ok_or_else(|| {
            AdminError::bad_request("invalid_after_id", "after_id must be a positive integer")
                .with_field("after_id")
        })?,
    };
    let user = resolve_user(&state, q.user.as_deref()).await?;
    let permit = state
        .audit_export_streams
        .acquire(principal)
        .ok_or_else(|| {
            AdminError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "export_limit",
                "too many audit exports are open",
            )
        })?;
    let reason = format!(
        "audit export started: since={} until={} after_id={} user={} verdict={} resource={}",
        dash(q.since.as_deref()),
        dash(q.until.as_deref()),
        dash(q.after_id.as_deref()),
        dash(q.user.as_deref()),
        dash(q.verdict.as_deref()),
        dash(q.resource.as_deref()),
    );
    audit::insert_audit(
        &state.pool,
        principal.0,
        "read",
        "audit:export",
        "allow",
        &reason,
        Some("admin"),
    )
    .await
    .map_err(|e| {
        tracing::error!(error = %e, "writing the audit export start row failed");
        AdminError::internal()
    })?;
    let filters = ExportFilters {
        principal: user,
        verdict: q.verdict,
        resource: q.resource,
        since,
        until,
    };
    let stream = async_stream::stream! {
        let _permit = permit;
        let mut cursor = after_id;
        loop {
            match state.policy.effective_grants(principal).await {
                Ok(g) if g.allows(Verb::Read, RESOURCE) => {}
                Ok(_) => {
                    tracing::warn!(admin = %principal.0, "audit export ended: the grant was revoked");
                    yield Err(std::io::Error::other("the admin:audit grant was revoked"));
                    return;
                }
                Err(e) => {
                    tracing::error!(error = %e, "audit export grant lookup failed");
                    yield Err(std::io::Error::other("grant lookup failed"));
                    return;
                }
            }
            let rows = match audit::export_batch(&state.pool, &filters, cursor, BATCH).await {
                Ok(rows) => rows,
                Err(e) => {
                    tracing::error!(error = %e, "audit export batch failed; the body is aborted");
                    yield Err(std::io::Error::other("export batch failed"));
                    return;
                }
            };
            let Some(last) = rows.last().map(|r| r.id) else { return };
            let mut buf = Vec::with_capacity(rows.len() * 256);
            for row in rows {
                if serde_json::to_writer(&mut buf, &AuditRowResponse::from(row)).is_err() {
                    yield Err(std::io::Error::other("encoding failed"));
                    return;
                }
                buf.push(b'\n');
            }
            cursor = last;
            yield Ok::<_, std::io::Error>(bytes::Bytes::from(buf));
        }
    };
    let mut resp = Response::new(Body::from_stream(stream));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    Ok(resp)
}
