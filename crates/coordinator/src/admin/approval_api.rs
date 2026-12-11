//! The user approvals API on the admin listener (docs/specs/2026-11-20-v2-structured-approvals.md sections 4.5 and 4.7):
//! `GET /v1/approvals`, `GET /v1/approvals/:id`, `POST /v1/approvals/:id/decision` and the `GET /v1/approval-events`
//! stream (the one SSE protocol of `admin::sse`). Owner-only by principal; the credential is a session token or a `kcak_` key created with `approvals: true`.
//! Arguments appear only in `GET /v1/approvals/:id` while the approval is pending.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use async_trait::async_trait;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::approval_request::{self, ApprovalRow, DecideOutcome, Decider, ParkedApproval, ParkedDecision};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::error::AdminError;
use super::sse::{self, Feed, Out, Sequenced, Start, Timing};
use super::strict::{AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::{Access, AdminRoutes, Authed};
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::turn::approval::{
    ApprovalEvent, ApprovalState, ApprovalView, DecideError, Decision, IdCheck, Recorded, Resolution, Surface,
};

/// How long a decision waits for the gate's acknowledgement before answering 202.
pub const ACK_WAIT: Duration = Duration::from_secs(5);
/// A stored `pending` row with no registry entry is stale only once its `expires_at` is this far past ([`approval_request::STALE_PENDING_AFTER`],
/// which recovery also uses). The gate resolves an approval within seconds of its deadline (and a decision's row write follows its
/// entry's removal within moments), so no replica can still be about to resolve a row that old.
const STALE_AFTER_EXPIRY: Duration = approval_request::STALE_PENDING_AFTER;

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
    AdminRoutes::new().get("/v1/approval-events", events_route, APPROVALS)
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

/// The owner's object of approval `id`, with `arguments` while it is pending (a registry entry, or an unexpired PARKED row of a waiting run);
/// `None` for an id that is another user's or does not exist (the same work is done for both: a stored-row lookup).
pub(crate) async fn owner_object(state: &AdminState, principal: PrincipalId, id: Uuid) -> Result<Option<Value>, AdminError> {
    if let Some((view, canonical)) = state.turns.approvals().get(id) {
        if view.principal == principal {
            let mut v = to_json(&view);
            v["arguments"] = arguments_value(canonical);
            return Ok(Some(v));
        }
    }
    match approval_request::get(&state.pool, id).await.map_err(internal)? {
        Some(row) if row.principal == principal.0 => {
            let mut v = to_json(&row_view(state, &row).await);
            // P8: a pending, unexpired PARKED request shows its call's arguments to its owner, exactly as a registry entry does.
            if row.parked && row.state == "pending" && row.expires_at > chrono::Utc::now() {
                if let Some(args) = approval_request::parked_arguments(&state.pool, id, principal.0).await.map_err(internal)? {
                    v["arguments"] = arguments_value(args);
                }
            }
            Ok(Some(v))
        }
        _ => Ok(None),
    }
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
    owner_object(&state, principal, id).await?.map(Json).ok_or_else(not_found)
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

/// What a stream's snapshot already showed: the pending approvals in it and the journal position it reflects. Shared by the owner and the
/// delegated approval feeds.
#[derive(Default)]
pub(crate) struct Reflected {
    pub(crate) in_snapshot: HashSet<Uuid>,
    /// Events at or below this seq were replayed or are reflected in the snapshot.
    pub(crate) high_water: u64,
}

impl Reflected {
    /// A `created` event of an approval the snapshot lists (it was created between the subscription and the read).
    pub(crate) fn snapshot_shows(&self, ev: &Sequenced<ApprovalEvent>) -> bool {
        matches!(&ev.item, ApprovalEvent::Created(v) if self.in_snapshot.contains(&v.id))
    }

    /// A live event the snapshot or the replay already covers.
    pub(crate) fn covers(&self, ev: &Sequenced<ApprovalEvent>) -> bool {
        ev.seq <= self.high_water || self.snapshot_shows(ev)
    }
}

/// The state of one owner stream: who reads, what the snapshot showed, and the journal position it reflects.
struct OwnerFeed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    principal: PrincipalId,
    epoch: String,
    shown: Reflected,
}

type Item = Arc<Sequenced<ApprovalEvent>>;

impl OwnerFeed {
    /// The `snapshot` frame: the registry's entries plus the stored parked rows, read now. The id is the journal head read BEFORE the read,
    /// so every event at or below it is reflected in the snapshot.
    async fn snapshot(&mut self) -> Result<Event, AdminError> {
        let head = self.state.turns.approvals().journal().head();
        let views = merged(self.state.turns.approvals().pending_for(self.principal), parked_views(&self.state, self.principal).await?);
        self.shown.in_snapshot = views.iter().map(|v| v.id).collect();
        self.shown.high_water = head;
        let items: Vec<Value> = views.iter().map(to_json).collect();
        Ok(sse::snapshot(&sse::event_id(&self.epoch, head), &json!({ "items": items })))
    }

    fn frame(&self, ev: &Sequenced<ApprovalEvent>) -> Option<Event> {
        let (name, v) = match &ev.item {
            ApprovalEvent::Created(v) => ("approval.created", v),
            ApprovalEvent::Resolved(v) => ("approval.resolved", v),
        };
        (v.principal == self.principal).then(|| sse::data(&sse::event_id(&self.epoch, ev.seq), name, &to_json(v)))
    }
}

#[async_trait]
impl Feed<Item> for OwnerFeed {
    async fn on_item(&mut self, ev: Item) -> Out {
        if self.shown.covers(&ev) {
            return Out::default();
        }
        Out::frames(self.frame(&ev).into_iter().collect())
    }

    async fn on_lag(&mut self) -> Out {
        sse::lagged(self.snapshot().await.into_iter().collect())
    }

    async fn on_keepalive(&mut self) -> Option<Out> {
        match approver(&self.state, &self.headers).await {
            Err(e) if matches!(e.status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => None,
            _ => Some(Out::default()),
        }
    }
}

/// `GET /v1/approval-events`: a snapshot of the caller's pending approvals (or, with a usable `Last-Event-ID`, the approval events missed),
/// then `approval.created` and `approval.resolved`, none carrying arguments. The ids are the process's approval journal: `<epoch>-<seq>`,
/// replay bounded by the journal's ring (`sse::JOURNAL_CAP` events).
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Authed { principal, credential }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    let principal = approver_for(principal, credential)?;
    let permit = state.approval_streams.acquire(principal).ok_or_else(|| sse::too_many_streams("approval"))?;
    // Subscribe before reading anything, so nothing emitted in between is missed.
    let (rx, head) = state.turns.approvals().journal().subscribe();
    let epoch = state.turns.approvals().journal().epoch().to_string();
    let mut feed = OwnerFeed { state: state.clone(), headers: headers.clone(), principal, epoch: epoch.clone(), shown: Reflected { in_snapshot: HashSet::new(), high_water: head } };
    let start = sse::decide(&headers, &epoch, |after| state.turns.approvals().journal().replay_after(after));
    let first = match start {
        Start::Replay(events, after) => {
            feed.shown.high_water = events.last().map_or(after, |e| e.seq);
            events.iter().filter_map(|e| feed.frame(e)).collect()
        }
        Start::Reset(reason) => vec![sse::reset(reason), feed.snapshot().await?],
        Start::Fresh => vec![feed.snapshot().await?],
    };
    Ok(Sse::new(sse::drive(rx, feed, first, permit, Timing::keepalive(state.approval_keepalive))).into_response())
}

/// The declarations of these routes (the approvals of the caller's own user).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const KEY: &[&str] = &["approvals_key_required"];
    vec![
        doc("GET", "/v1/approvals", "The caller's approvals, newest first (a session or an approvals key).", "approvals")
            .query("status", enum_of(&super::openapi::enums::approval_statuses()), "Only approvals in this state.")
            .paged()
            .ok(200, page(r("Approval")))
            .errors(KEY),
        doc("GET", "/v1/approvals/:id", "One approval; a pending one shows its arguments to its owner.", "approvals")
            .ok(200, r("ApprovalDetail"))
            .errors(KEY),
        doc("POST", "/v1/approvals/:id/decision", "Approve or deny a pending approval (the digest of its arguments must match).", "approvals")
            .body(obj(vec![("decision", enum_of(&["approve", "deny"])), ("arguments_sha256", string())]))
            .ok(200, r("Approval"))
            .ok(202, r("Approval"))
            .errors(&["approvals_key_required", "invalid_decision", "arguments_mismatch", "not_pending"]),
    ]
}

/// The stream of the caller's approvals (`GET /v1/approval-events`).
pub(crate) fn stream_api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc("GET", "/v1/approval-events", "Server-sent events of the caller's approvals.", "approvals")
        .header("Last-Event-ID", string(), "Resume after this event id.")
        .sse(
            obj(vec![("items", array(r("Approval")))]),
            vec![("approval.created", r("Approval")), ("approval.resolved", r("Approval"))],
        )
        .errors(&["approvals_key_required", "too_many_streams"])]
}
