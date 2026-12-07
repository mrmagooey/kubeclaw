//! `GET /admin/audit/authz/export` (docs/specs/2026-12-01-v2-data-governance.md section 7): the audit rows as NDJSON, oldest first, in
//! keyset batches. Each batch is its own pool query (no connection is held while a slow client reads), the batch cutoff keeps rows
//! younger than five seconds out so a puller that resumes with `after_id = last id received` skips nothing (best effort: the cutoff is
//! on the row's transaction-start `created_at`, so a transaction that inserted an audit row and commits more than five seconds
//! later can be skipped by an incremental pull; errata E6), and the grant and the principal's active status are re-checked before
//! each batch. Batches are produced by a task into a bounded channel with a send timeout, so a client that stops reading cannot hold
//! a permit forever (errata E7). The route is merged outside the request timeout and counted by [`AuditExportStreams`] (8 in total,
//! 2 per principal).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
use super::strict::StrictQuery;
use super::{validation, AdminState};

/// Exports open at once in this process.
pub const MAX_EXPORTS: usize = 8;
/// Exports open at once for one principal.
pub const MAX_EXPORTS_PER_PRINCIPAL: usize = 2;
/// Rows per batch.
const BATCH: i64 = 1000;
/// How long a produced batch may wait for a client that is not reading before the export is aborted.
pub const SEND_TIMEOUT: Duration = Duration::from_secs(60);
/// Longest filter text copied into the start audit row, per filter.
const MAX_FILTER_CHARS: usize = 200;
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
    send_timeout: Duration,
    /// Test hook: the producer panics before this batch index (0 = before the first).
    panic_after_batches: Option<usize>,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for AuditExportStreams {
    fn default() -> Self {
        Self::with_caps(MAX_EXPORTS, MAX_EXPORTS_PER_PRINCIPAL)
    }
}

impl AuditExportStreams {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self::with_limits(global, per_principal, SEND_TIMEOUT)
    }

    /// [`Self::with_caps`] and the send timeout (tests shorten it; production: [`SEND_TIMEOUT`]).
    pub fn with_limits(global: usize, per_principal: usize, send_timeout: Duration) -> Self {
        Self {
            inner: Arc::new(Inner {
                global_cap: global,
                per_principal_cap: per_principal,
                send_timeout,
                panic_after_batches: None,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// Test hook: a copy whose producer panics before batch `n` (0 = before the first).
    #[doc(hidden)]
    pub fn with_panic_before_batch(&self, n: usize) -> Self {
        let i = &self.inner;
        Self {
            inner: Arc::new(Inner {
                global_cap: i.global_cap,
                per_principal_cap: i.per_principal_cap,
                send_timeout: i.send_timeout,
                panic_after_batches: Some(n),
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
#[serde(deny_unknown_fields)]
pub(crate) struct ExportQuery {
    user: Option<String>,
    verdict: Option<String>,
    resource: Option<String>,
    since: Option<String>,
    until: Option<String>,
    after_id: Option<String>,
}

/// A filter as written in the start audit row: control characters replaced, at most [`MAX_FILTER_CHARS`] characters, `-` when absent.
fn dash(v: Option<&str>) -> String {
    v.map_or_else(
        || "-".to_string(),
        |s| audit::scrub_audit_text(s, MAX_FILTER_CHARS),
    )
}

/// Order: auth and grant (the access table), query shape (400), `user` (404), the cap (429 `export_limit`), the start audit row, then
/// the body.
#[allow(clippy::result_large_err)]
async fn export_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    StrictQuery(q): StrictQuery<ExportQuery>,
) -> Result<Response, AdminError> {
    if let Some(msg) = validation::audit_verdict_error(q.verdict.as_deref()) {
        return Err(AdminError::bad_request("invalid_verdict", msg).with_field("verdict"));
    }
    let since = parse_ts("since", q.since.as_deref())?;
    let until = parse_ts("until", q.until.as_deref())?;
    let after_id = match q.after_id.as_deref() {
        None => 0,
        // 0 means "from the start" (errata E8); negative and non-numeric values are refused.
        Some(raw) => raw.parse::<i64>().ok().filter(|n| *n >= 0).ok_or_else(|| {
            AdminError::bad_request(
                "invalid_after_id",
                "after_id must be a non-negative integer",
            )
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
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(1);
    let aborted = Arc::new(AtomicBool::new(false));
    let send_timeout = state.audit_export_streams.inner.send_timeout;
    tokio::spawn(produce(
        state.clone(),
        principal,
        filters,
        after_id,
        permit,
        tx,
        aborted.clone(),
        send_timeout,
    ));
    // The body: the channel's items; a channel that closed because the producer gave up on a stalled client ends with an error, never
    // a clean end (a truncated export must not look complete).
    let stream = async_stream::stream! {
        loop {
            match rx.recv().await {
                Some(item) => yield item,
                None => {
                    if aborted.load(Ordering::SeqCst) {
                        yield Err(std::io::Error::other("export aborted: the client stopped reading"));
                    }
                    return;
                }
            }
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

/// Sends one item; `false` when the export must stop (the client went away, or did not read for `timeout`: then `aborted` is set).
async fn send(
    tx: &tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    item: Result<bytes::Bytes, std::io::Error>,
    timeout: Duration,
    aborted: &AtomicBool,
    admin: Uuid,
) -> bool {
    use tokio::sync::mpsc::error::SendTimeoutError;
    match tx.send_timeout(item, timeout).await {
        Ok(()) => true,
        Err(SendTimeoutError::Timeout(_)) => {
            tracing::warn!(admin = %admin, "audit export aborted: the client did not read for {timeout:?}");
            aborted.store(true, Ordering::SeqCst);
            false
        }
        Err(SendTimeoutError::Closed(_)) => false,
    }
}

/// Sets the abort flag when dropped during a panic, so the body ends with an error rather than a clean (truncated) end (errata E15).
struct PanicGuard(Arc<AtomicBool>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, Ordering::SeqCst);
        }
    }
}

/// The export's producer: one batch at a time, each its own pool query, the grant and the active status re-checked before each. Holds
/// the permit until it returns (done, error, client gone or stalled).
#[allow(clippy::too_many_arguments)]
async fn produce(
    state: Arc<AdminState>,
    principal: PrincipalId,
    filters: ExportFilters,
    after_id: i64,
    permit: ExportPermit,
    tx: tokio::sync::mpsc::Sender<Result<bytes::Bytes, std::io::Error>>,
    aborted: Arc<AtomicBool>,
    send_timeout: Duration,
) {
    let _permit = permit;
    // A panic in this task drops the channel sender like a clean end would; the guard marks it aborted so the body ends with an error.
    let _panic_guard = PanicGuard(aborted.clone());
    let admin = principal.0;
    let mut cursor = after_id;
    let mut batches = 0usize;
    loop {
        if state.audit_export_streams.inner.panic_after_batches == Some(batches) {
            panic!("audit export test hook: producer panic");
        }
        batches += 1;
        match state.policy.effective_grants(principal).await {
            Ok(g) if g.allows(Verb::Read, RESOURCE) => {}
            Ok(_) => {
                tracing::warn!(admin = %admin, "audit export ended: the grant was revoked");
                send(
                    &tx,
                    Err(std::io::Error::other("the admin:audit grant was revoked")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, "audit export grant lookup failed");
                send(
                    &tx,
                    Err(std::io::Error::other("grant lookup failed")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
        }
        match kubeclaw_store::rbac::user_active_status(&state.pool, &admin.to_string()).await {
            Ok(Some(true)) => {}
            Ok(_) => {
                tracing::warn!(admin = %admin, "audit export ended: the principal is no longer active");
                send(
                    &tx,
                    Err(std::io::Error::other("the principal is no longer active")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
            Err(e) => {
                tracing::error!(error = %e, "audit export status lookup failed");
                send(
                    &tx,
                    Err(std::io::Error::other("status lookup failed")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
        }
        let rows = match audit::export_batch(&state.pool, &filters, cursor, BATCH).await {
            Ok(rows) => rows,
            Err(e) => {
                tracing::error!(error = %e, "audit export batch failed; the body is aborted");
                send(
                    &tx,
                    Err(std::io::Error::other("export batch failed")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
        };
        let Some(last) = rows.last().map(|r| r.id) else {
            return;
        };
        let mut buf = Vec::with_capacity(rows.len() * 256);
        for row in rows {
            if serde_json::to_writer(&mut buf, &AuditRowResponse::from(row)).is_err() {
                send(
                    &tx,
                    Err(std::io::Error::other("encoding failed")),
                    send_timeout,
                    &aborted,
                    admin,
                )
                .await;
                return;
            }
            buf.push(b'\n');
        }
        cursor = last;
        if !send(
            &tx,
            Ok(bytes::Bytes::from(buf)),
            send_timeout,
            &aborted,
            admin,
        )
        .await
        {
            return;
        }
    }
}

/// The declaration of the NDJSON export: every line is one `AuditRow`, oldest first.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/admin/audit/authz/export",
        "Export authorization audit rows as NDJSON, oldest first (resume with `after_id`).",
        "audit",
    )
    .query("user", string(), "Only rows of this user (username).")
    .query(
        "verdict",
        enum_of(&["allow", "deny"]),
        "Only rows with this verdict.",
    )
    .query("resource", string(), "Only rows of exactly this resource.")
    .query(
        "since",
        r("Timestamp"),
        "At or after this instant (RFC 3339).",
    )
    .query("until", r("Timestamp"), "Before this instant (RFC 3339).")
    .query(
        "after_id",
        integer(),
        "Only rows with a greater id (resume with the last id received).",
    )
    .ok_ndjson(200, r("AuditRow"))
    .errors(&["invalid_verdict", "invalid_after_id", "export_limit"])]
}
