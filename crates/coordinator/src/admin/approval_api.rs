//! The user approvals API on the admin listener (docs/specs/2026-11-20-v2-structured-approvals.md sections 4.5 and 4.7):
//! `GET /v1/approvals`, `GET /v1/approvals/:id`, `POST /v1/approvals/:id/decision` and the `GET /v1/approvals/events`
//! stream. Owner-only by principal; the credential is a session token or a `kcak_` key created with `approvals: true`.
//! Arguments appear only in `GET /v1/approvals/:id` while the approval is pending.

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::approval_request::{self, ApprovalRow, DecideOutcome, Decider, ParkedApproval, ParkedDecision};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::error::AdminError;
use super::strict::{AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::{Access, AdminRoutes, Authed};
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::turn::approval::{
    ApprovalEvent, ApprovalState, ApprovalView, DecideError, Decision, IdCheck, Recorded, Resolution, Surface,
};

/// How long a decision waits for the gate's acknowledgement before answering 202.
pub const ACK_WAIT: Duration = Duration::from_secs(5);
/// The keepalive comment interval, which is also how often a stream re-checks its credential.
pub const KEEPALIVE: Duration = Duration::from_secs(15);
/// Event streams open at once in this process.
pub const MAX_STREAMS: usize = 64;
/// Event streams open at once for one principal.
pub const MAX_STREAMS_PER_PRINCIPAL: usize = 4;
/// A stored `pending` row with no registry entry is stale only once its `expires_at` is this far past. The gate resolves an
/// approval within seconds of its deadline (and a decision's row write follows its entry's removal within moments), and the
/// coordinator is a single replica, so nothing else can still be about to resolve a row that old.
const STALE_AFTER_EXPIRY: Duration = Duration::from_secs(30);

/// Session or approvals key; own approvals only (the handlers enforce both).
const APPROVALS: Access = Access::Authenticated {
    handler_enforced: Some("session or approvals key; own approvals only"),
};

/// The list, get and decision routes (inside the listener's request timeout).
pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/approvals", list_route, APPROVALS)
        .get("/v1/approvals/:id", get_route, APPROVALS)
        .post("/v1/approvals/:id/decision", decision_route, APPROVALS)
}

/// The event stream route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/approvals/events", events_route, APPROVALS)
}

/// Counts open event streams, in total and per principal.
#[derive(Clone)]
pub struct ApprovalStreams {
    inner: Arc<StreamsInner>,
}

struct StreamsInner {
    global_cap: usize,
    per_principal_cap: usize,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for ApprovalStreams {
    fn default() -> Self {
        Self::with_caps(MAX_STREAMS, MAX_STREAMS_PER_PRINCIPAL)
    }
}

impl ApprovalStreams {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(StreamsInner {
                global_cap: global,
                per_principal_cap: per_principal,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// A permit for one more stream, or `None` at either cap.
    pub(crate) fn acquire(&self, principal: PrincipalId) -> Option<StreamPermit> {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.1.get(&principal.0).copied().unwrap_or(0);
        if open.0 >= self.inner.global_cap || mine >= self.inner.per_principal_cap {
            return None;
        }
        open.0 += 1;
        open.1.insert(principal.0, mine + 1);
        Some(StreamPermit {
            inner: self.inner.clone(),
            principal: principal.0,
        })
    }
}

/// Held by a stream for its whole life; dropping it frees the slot.
pub(crate) struct StreamPermit {
    inner: Arc<StreamsInner>,
    principal: Uuid,
}

impl Drop for StreamPermit {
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

/// Authenticates the caller for the approvals API: a session, or a key carrying the `approvals` flag. Approvals owned by
/// the anonymous principal are never served, so that principal is refused outright.
async fn approver(state: &AdminState, headers: &HeaderMap) -> Result<PrincipalId, AdminError> {
    let (principal, credential) = authenticated_principal_with_kind(state, headers).await?;
    approver_for(principal, credential)
}

/// The key-kind and anonymous-principal rules of [`approver`], for a caller the access middleware already authenticated.
fn approver_for(principal: PrincipalId, credential: Credential) -> Result<PrincipalId, AdminError> {
    if matches!(credential, Credential::ApiKey { approvals: false, .. }) {
        return Err(AdminError::forbidden_because(
            "approvals_key_required",
            "this API key cannot use the approvals API; create one with \"approvals\": true",
        ));
    }
    if principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    Ok(principal)
}

/// The one answer for a foreign id and a missing id.
pub(crate) fn not_found() -> AdminError {
    AdminError::not_found("no such approval")
}

pub(crate) fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "approvals API store call failed");
    AdminError::internal()
}

pub(crate) fn parse_id(id: &str) -> Result<Uuid, AdminError> {
    Uuid::parse_str(id).map_err(|_| not_found())
}

pub(crate) fn to_json(view: &ApprovalView) -> Value {
    serde_json::to_value(view).unwrap_or(Value::Null)
}

/// The `arguments` of an approval object: the canonical string is the digested JSON text; a value that somehow is not JSON is returned
/// as the string. The owner's view and a deciding delegate's view share it.
pub(crate) fn arguments_value(canonical: String) -> Value {
    serde_json::from_str(&canonical).unwrap_or(Value::String(canonical))
}

/// P8: the caller's stored pending parked requests (unexpired), as approval objects, beside the registry's.
pub(crate) async fn parked_views(state: &AdminState, principal: PrincipalId) -> Result<Vec<ApprovalView>, AdminError> {
    let rows = approval_request::list_parked_pending(&state.pool, principal.0).await.map_err(internal)?;
    Ok(rows.iter().map(|p: &ParkedApproval| ApprovalView::from(&p.row)).collect())
}

/// Registry entries and parked rows as one list (a request is in one of them; the id guard is belt and braces), newest first.
pub(crate) fn merged(mut registry: Vec<ApprovalView>, parked: Vec<ApprovalView>) -> Vec<ApprovalView> {
    let seen: HashSet<Uuid> = registry.iter().map(|v| v.id).collect();
    registry.extend(parked.into_iter().filter(|v| !seen.contains(&v.id)));
    registry
}

/// P8: decides a PARKED request after the registry did not know the id: ONE `decide_parked` transaction (request, audit and run), then SSE
/// `Resolved` and the run-approvals metric, both from the stored row. `Ok(None)` when no such decidable request exists for this decider
/// (the caller then answers as for any id the registry does not hold: the stored row's state for an owner, else 404); a wrong digest is
/// `409 arguments_mismatch`. The anonymous principal never reaches here (`approver` refuses it).
pub(crate) async fn decide_parked_route(
    state: &AdminState,
    id: Uuid,
    decision: Decision,
    decider: Decider,
    digest: &str,
    surface: Surface,
) -> Result<Option<ApprovalView>, AdminError> {
    // The audit `via` is the main path's (`Surface::via`: `api`, or `admin:<operator uuid>`); the channel instance is only for a channel.
    let (via, resolution) = (surface.via(""), surface.resolution().as_str());
    let (parked_decision, outcome) = match decision {
        Decision::Approve => (ParkedDecision::Approve, "approved"),
        Decision::Deny => (ParkedDecision::Deny, "denied"),
    };
    // Read BEFORE the decision, so a failed read-back after the commit still has a view to announce and answer with.
    let Some(prior) = approval_request::get(&state.pool, id).await.map_err(internal)? else {
        return Ok(None);
    };
    match approval_request::decide_parked(&state.pool, id, parked_decision, decider, digest, resolution, &via).await.map_err(internal)? {
        DecideOutcome::Decided { .. } => {
            let mut fallback = ApprovalView::from(&prior);
            fallback.state = if outcome == "approved" { ApprovalState::Approved } else { ApprovalState::Denied };
            fallback.resolution = Resolution::parse(resolution);
            fallback.decided_at = Some(chrono::Utc::now());
            // The decision is committed; a failed read-back only costs the stored body, never the decision (200 with the view in hand).
            let view = crate::turn::approval_row::announce_parked_resolution_or(&state.pool, &state.turns, id, outcome, Some(fallback)).await;
            Ok(view)
        }
        DecideOutcome::NotFound => Ok(None),
        DecideOutcome::Mismatch => Err(AdminError::conflict(
            "arguments_mismatch",
            "arguments_sha256 does not match the approval's arguments",
        )
        .with_field("arguments_sha256")),
    }
}

/// The stored row as an approval object. A `pending` row that is neither registered nor within `STALE_AFTER_EXPIRY` of its
/// deadline is stale (the write that would have moved it failed): it is closed with one conditional update and reads as
/// `cancelled` / `record_failed`. Any other row reads exactly as stored. A PARKED row is never stale-closed (P8): it has no registry
/// entry by design and is resolved only by its decision, the expiry sweep or its task's end.
pub(crate) async fn row_view(state: &AdminState, row: &ApprovalRow) -> ApprovalView {
    let mut view = ApprovalView::from(row);
    let stale_since = chrono::Utc::now() - chrono::Duration::from_std(STALE_AFTER_EXPIRY).unwrap_or_default();
    if view.state == ApprovalState::Pending && !row.parked && row.expires_at < stale_since && !state.turns.approvals().registered(row.id) {
        if let Err(e) = approval_request::resolve_stale(&state.pool, row.id, STALE_AFTER_EXPIRY).await {
            tracing::warn!(approval_id = %row.id, error = %e, "closing a stale approval row failed");
        }
        view.state = ApprovalState::Cancelled;
        view.resolution = Some(Resolution::RecordFailed);
        view.decided_at = Some(chrono::Utc::now());
    }
    view
}

const STATES: [&str; 5] = ["pending", "approved", "denied", "expired", "cancelled"];

/// Refuses a `status` filter that is not one of the five lifecycle values.
pub(crate) fn check_status(status: Option<&str>) -> Result<(), AdminError> {
    match status {
        Some(s) if !STATES.contains(&s) => Err(AdminError::bad_request(
            "invalid_status",
            "status must be one of pending, approved, denied, expired, cancelled",
        )
        .with_field("status")),
        _ => Ok(()),
    }
}

/// One keyset page of registry entries, newest first. The registry holds the live entries; a stored `pending` row without
/// one is not live.
pub(crate) fn pending_page(
    mut views: Vec<ApprovalView>,
    after: Option<(chrono::DateTime<chrono::Utc>, Uuid)>,
    limit: i64,
) -> Page<ApprovalView> {
    let key = |v: &ApprovalView| (v.created_at.timestamp_micros(), v.id);
    views.sort_by_key(|v| std::cmp::Reverse(key(v)));
    if let Some((ts, id)) = after {
        let after = (ts.timestamp_micros(), id);
        views.retain(|v| key(v) < after);
    }
    Page::from_probe(views, limit, |v| ts_id_key(v.created_at, v.id))
}

/// Turns the registry's answer to a decision, and the gate's acknowledgement, into the status and the approval object to
/// answer with. `owner` limits whose stored row may reveal a state when the registry no longer holds the entry (the caller's
/// own for the user API, any for admin); otherwise the answer is `404`.
pub(crate) async fn await_decision(
    state: &AdminState,
    id: Uuid,
    owner: Option<Uuid>,
    decided: Result<(), DecideError>,
    acked: tokio::sync::oneshot::Receiver<Recorded>,
) -> Result<(StatusCode, ApprovalView), AdminError> {
    match decided {
        Ok(()) => {}
        Err(DecideError::ArgumentsMismatch) => {
            return Err(AdminError::conflict(
                "arguments_mismatch",
                "arguments_sha256 does not match the approval's arguments",
            )
            .with_field("arguments_sha256"))
        }
        Err(DecideError::NotPending(s)) => return Err(not_pending(s)),
        Err(DecideError::NotFound) => {
            // The registry no longer holds it (the gate took it at the deadline, or it never was published). The stored row
            // says what became of it (a decision still being written reads `pending`); anything else is indistinguishable
            // from a missing id.
            let row = approval_request::get(&state.pool, id).await.map_err(internal)?;
            return Err(match row {
                Some(row) if owner.is_none_or(|o| row.principal == o) => {
                    let mut s = row_view(state, &row).await.state;
                    // Still `pending` past its deadline: the gate already took it as expired.
                    if s == ApprovalState::Pending && row.expires_at <= chrono::Utc::now() {
                        s = ApprovalState::Expired;
                    }
                    not_pending(s)
                }
                _ => not_found(),
            });
        }
    }
    match tokio::time::timeout(state.approval_ack_wait, acked).await {
        Ok(Ok(Recorded::Resolved(view))) => Ok((StatusCode::OK, view)),
        Ok(Ok(Recorded::NotPending(s))) => Err(not_pending(s)),
        // The acknowledgement sender was dropped unanswered: the turn was cancelled or the row task panicked. Either way the
        // call will not run.
        Ok(Err(_)) => Err(not_pending(ApprovalState::Cancelled)),
        Err(_) => {
            // No acknowledgement yet: the decision is delivered and being recorded. Report the stored object as it is.
            let row = approval_request::get(&state.pool, id)
                .await
                .map_err(internal)?
                .ok_or_else(not_found)?;
            let view = ApprovalView::from(&row);
            let status = if view.state == ApprovalState::Pending {
                StatusCode::ACCEPTED
            } else {
                StatusCode::OK
            };
            Ok((status, view))
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    status: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

/// `GET /v1/approvals[?status=&limit=&cursor=]`: the caller's approvals, newest first.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = approver_for(principal, credential)?;
    check_status(q.status.as_deref())?;
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    if q.status.as_deref() == Some("pending") {
        let views = merged(state.turns.approvals().pending_for(principal), parked_views(&state, principal).await?);
        let page = pending_page(views, after, page.limit);
        return Ok(Json(page.map(|v| to_json(&v))));
    }
    let rows = approval_request::list_page(&state.pool, Some(principal.0), q.status.as_deref(), after, page.limit + 1)
        .await
        .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let mut items = Vec::with_capacity(page.items.len());
    for r in &page.items {
        items.push(to_json(&row_view(&state, r).await));
    }
    Ok(Json(Page { items, next_cursor: page.next_cursor }))
}

/// `GET /v1/approvals/:id`: the object, with `arguments` while pending.
async fn get_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let principal = approver_for(principal, credential)?;
    let id = parse_id(&id)?;
    if let Some((view, canonical)) = state.turns.approvals().get(id) {
        if view.principal == principal {
            let mut v = to_json(&view);
            v["arguments"] = arguments_value(canonical);
            return Ok(Json(v));
        }
    }
    // Foreign and missing ids do the same work (a stored-row lookup) before the same 404.
    match approval_request::get(&state.pool, id).await.map_err(internal)? {
        Some(row) if row.principal == principal.0 => {
            let mut v = to_json(&row_view(&state, &row).await);
            // P8: a pending, unexpired PARKED request shows its call's arguments to its owner, exactly as a registry entry does.
            if row.parked && row.state == "pending" && row.expires_at > chrono::Utc::now() {
                if let Some(args) = approval_request::parked_arguments(&state.pool, id, principal.0).await.map_err(internal)? {
                    v["arguments"] = arguments_value(args);
                }
            }
            Ok(Json(v))
        }
        _ => Err(not_found()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionBody {
    pub(crate) decision: String,
    pub(crate) arguments_sha256: String,
}

pub(crate) fn not_pending(state: ApprovalState) -> AdminError {
    AdminError::conflict("not_pending", "the approval is no longer pending").with_state(state.as_str())
}

/// The `decision` of a decision body: `approve` or `deny`, else `400 invalid_decision`.
#[allow(clippy::result_large_err)]
pub(crate) fn parse_decision(decision: &str) -> Result<Decision, AdminError> {
    match decision {
        "approve" => Ok(Decision::Approve),
        "deny" => Ok(Decision::Deny),
        _ => Err(AdminError::bad_request("invalid_decision", "decision must be \"approve\" or \"deny\"").with_field("decision")),
    }
}

/// `POST /v1/approvals/:id/decision`: approve or deny a pending approval, bound to its arguments digest.
async fn decision_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, credential }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<DecisionBody>,
) -> Result<Response, AdminError> {
    let principal = approver_for(principal, credential)?;
    let id = parse_id(&id)?;
    let decision = parse_decision(&body.decision)?;
    let decider = Decider::Owner(principal.0);
    let (status, view) = decide_and_await(&state, id, principal, decision, &body.arguments_sha256, decider, Surface::Api).await?;
    Ok((status, Json(to_json(&view))).into_response())
}

/// The shared tail of the owner's and the delegate's decision routes: hands the decision to the registry (`IdCheck::Api` as the stored
/// `owner`: published, owned, digest), falls back to the parked path when the registry does not know the id (P8; `decider` and `surface`
/// say who decided), and awaits the gate's acknowledgement. The first thing it does is `decide_by_id` (no await before it), so a check
/// made just before calling it is the last thing before the in-memory hand-off.
#[allow(clippy::result_large_err)]
pub(crate) async fn decide_and_await(
    state: &AdminState,
    id: Uuid,
    owner: PrincipalId,
    decision: Decision,
    digest: &str,
    decider: Decider,
    surface: Surface,
) -> Result<(StatusCode, ApprovalView), AdminError> {
    let (ack, acked) = tokio::sync::oneshot::channel();
    let decided = state.turns.approvals().decide_by_id(
        id,
        IdCheck::Api { principal: owner, arguments_sha256: digest },
        decision,
        false,
        surface.clone(),
        Some(ack),
    );
    // P8: the registry did not know the id; a parked request is decided in the store instead (200, 404 or 409 from that transaction).
    if matches!(decided, Err(DecideError::NotFound)) {
        if let Some(view) = decide_parked_route(state, id, decision, decider, digest, surface).await? {
            return Ok((StatusCode::OK, view));
        }
    }
    await_decision(state, id, Some(owner.0), decided, acked).await
}

fn sse_event(name: &str, data: &Value) -> Event {
    Event::default().event(name).data(data.to_string())
}

/// `GET /v1/approvals/events`: a snapshot of the caller's pending approvals, then `approval.created` and
/// `approval.resolved`, none carrying arguments. The credential is re-checked at every keepalive; the stream ends when it
/// fails, and on broadcast lag after a `reset` event.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Authed { principal, credential }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    let principal = approver_for(principal, credential)?;
    let permit = state.approval_streams.acquire(principal).ok_or_else(|| super::delegated_stream::too_many_streams("approval"))?;
    // Subscribe before reading the snapshot, so nothing created in between is missed.
    let mut events = state.turns.approvals().subscribe();
    // P8: the snapshot is the registry's entries plus the stored parked rows (the source of truth after a restart).
    let snapshot = merged(state.turns.approvals().pending_for(principal), parked_views(&state, principal).await?);
    let in_snapshot: HashSet<Uuid> = snapshot.iter().map(|v| v.id).collect();
    let keepalive = state.approval_keepalive;
    let stream = async_stream::stream! {
        let _permit = permit;
        let items: Vec<Value> = snapshot.iter().map(to_json).collect();
        yield Ok::<_, Infallible>(sse_event("snapshot", &serde_json::json!({ "items": items })));
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(ApprovalEvent::Created(v)) if v.principal == principal => {
                        // Already in the snapshot: it was created between the subscription and the read.
                        if !in_snapshot.contains(&v.id) {
                            yield Ok(sse_event("approval.created", &to_json(&v)));
                        }
                    }
                    Ok(ApprovalEvent::Resolved(v)) if v.principal == principal => {
                        yield Ok(sse_event("approval.resolved", &to_json(&v)));
                    }
                    Ok(_) => {}
                    Err(RecvError::Lagged(_)) => {
                        yield Ok(sse_event("reset", &serde_json::json!({})));
                        break;
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = tick.tick() => {
                    if approver(&state, &headers).await.is_err() {
                        break;
                    }
                    yield Ok(Event::default().comment("keepalive"));
                }
            }
        }
    };
    Ok(Sse::new(stream).into_response())
}
