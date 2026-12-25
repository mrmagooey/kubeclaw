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
use kubeclaw_store::approval_event;
use kubeclaw_store::approval_request::{self, ApprovalRow, Check, DecideOutcome, Decider, LiveOutcome, ParkedDecision};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::error::AdminError;
use super::approval_stream::{self, Principals, TableSource};
use super::sse::{self, Feed, Out, Sequenced, Start, Timing};
use super::strict::{AdminPath, NoParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::{Access, AdminRoutes, Authed};
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::turn::approval::{
    ApprovalEvent, ApprovalState, ApprovalView, Decision, Resolution, Surface,
};

/// Retained admin-state setting; decisions no longer wait for the gate (they answer 200 once the row commits).
pub const ACK_WAIT: Duration = Duration::from_secs(5);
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

/// One keyset page of PENDING, unexpired approvals (live and parked) read from the stored rows, newest first: the same rows on every
/// replica. `owners` limits them to those principals (`None` is every owner; the caller has already authorised the set).
pub(crate) async fn pending_rows_page(
    state: &AdminState,
    owners: Option<&[Uuid]>,
    after: Option<(chrono::DateTime<chrono::Utc>, Uuid)>,
    limit: i64,
) -> Result<Page<ApprovalView>, AdminError> {
    let rows = approval_request::pending_page_in(&state.pool, owners, after, limit + 1).await.map_err(internal)?;
    let page = Page::from_probe(rows, limit, |r| ts_id_key(r.created_at, r.id));
    Ok(page.map(|r| ApprovalView::from(&r)))
}

/// Every pending, unexpired approval of `owners` (a stream's snapshot), read in pages of [`SNAPSHOT_PAGE`], newest first.
pub(crate) async fn all_pending_views(state: &AdminState, owners: Option<&[Uuid]>) -> Result<Vec<ApprovalView>, AdminError> {
    let mut out: Vec<ApprovalView> = Vec::new();
    let mut after = None;
    loop {
        let rows = approval_request::pending_page_in(&state.pool, owners, after, SNAPSHOT_PAGE).await.map_err(internal)?;
        let last = rows.last().map(|r| (r.created_at, r.id));
        let full = rows.len() as i64 == SNAPSHOT_PAGE;
        out.extend(rows.iter().map(ApprovalView::from));
        match last {
            Some(l) if full => after = Some(l),
            _ => return Ok(out),
        }
    }
}

/// The page size of [`all_pending_views`].
const SNAPSHOT_PAGE: i64 = 200;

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
    credential: &Credential,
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
    owner_interactive_only_row(&prior, &surface, credential)?;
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

/// Reason kinds of approvals that only their owner may decide, in their own session (an interactive surface).
const OWNER_INTERACTIVE_KINDS: [&str; 1] = ["link_device"];

/// The text of the refusal of [`owner_interactive_only`].
pub(crate) const OWNER_INTERACTIVE_ONLY_MESSAGE: &str = "this approval can only be decided by its owner in their own session";

static DECISIONS_REFUSED: kubeclaw_metrics::CounterVec = kubeclaw_metrics::CounterVec::new(
    "kubeclaw_approval_decisions_refused_total",
    "Approval decisions refused before any change, by reason (owner_interactive_only).",
    &["reason"],
);

/// Renders the decision refusal counter.
pub fn render_decisions_refused(out: &mut String) {
    DECISIONS_REFUSED.render(out);
}

/// Refusals counted so far for `reason` (tests).
pub fn decisions_refused_count(reason: &str) -> u64 {
    DECISIONS_REFUSED.with(&[reason]).get()
}

/// Whether an approval whose stored reasons have these kinds may be decided from this surface with this credential. Approvals of a
/// kind in [`OWNER_INTERACTIVE_KINDS`] only by their owner in their own session: from their own channel session, or through the
/// approval UI's session on the API. An API key (whatever its flags), an operator and a delegate are refused with `403
/// approval_owner_interactive_only`. Other approvals are not restricted here. That the decider IS the owner is checked by the
/// decision's own conditional write.
pub(crate) fn owner_interactive_only(reason_kinds: &[&str], surface: &Surface, credential: &Credential) -> Result<(), AdminError> {
    if !reason_kinds.iter().any(|k| OWNER_INTERACTIVE_KINDS.contains(k)) {
        return Ok(());
    }
    let allowed = match surface {
        Surface::Channel => true,
        Surface::Api => matches!(credential, Credential::Session),
        Surface::Admin(_) | Surface::Delegate(_) => false,
    };
    if allowed {
        return Ok(());
    }
    DECISIONS_REFUSED.inc(&["owner_interactive_only"]);
    Err(AdminError::forbidden_because("approval_owner_interactive_only", OWNER_INTERACTIVE_ONLY_MESSAGE))
}

/// [`owner_interactive_only`] for a stored row. Fails closed: the row is restricted when its tool is `kubeclaw/link_device`, when any
/// reason is a restricted kind, and when its reasons cannot be read (not an array, or an entry without a string `kind`).
pub(crate) fn owner_interactive_only_row(row: &ApprovalRow, surface: &Surface, credential: &Credential) -> Result<(), AdminError> {
    let mut kinds: Vec<&str> = Vec::new();
    match row.reasons.as_array() {
        Some(list) => {
            for r in list {
                match r["kind"].as_str() {
                    Some(k) => kinds.push(k),
                    None => kinds.push(OWNER_INTERACTIVE_KINDS[0]),
                }
            }
        }
        None => kinds.push(OWNER_INTERACTIVE_KINDS[0]),
    }
    if row.tool == crate::identity_link::LINK_DEVICE_TOOL {
        kinds.push(OWNER_INTERACTIVE_KINDS[0]);
    }
    owner_interactive_only(&kinds, surface, credential)
}

/// The stored row as an approval object. It never writes: a `pending` row past its deadline (`expires_at <= now`) reads as `expired`,
/// the answer every decision route gives for it, and the recovery pass (`cancel_pending_for_dead_owners`, its stale clause) closes the
/// row itself later.
pub(crate) fn row_view(row: &ApprovalRow, now: chrono::DateTime<chrono::Utc>) -> ApprovalView {
    let mut view = ApprovalView::from(row);
    if view.state == ApprovalState::Pending && row.expires_at <= now {
        view.state = ApprovalState::Expired;
    }
    view
}

const STATES: [&str; 5] = ["pending", "approved", "denied", "expired", "cancelled"];
const ADMIN_STATES: [&str; 6] = ["pending", "approved", "denied", "expired", "cancelled", "refused"];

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

/// [`check_status`] for the operator surface: the sixth value, `refused`, is a valid filter there only.
pub(crate) fn check_status_admin(status: Option<&str>) -> Result<(), AdminError> {
    match status {
        Some(s) if !ADMIN_STATES.contains(&s) => Err(AdminError::bad_request(
            "invalid_status",
            "status must be one of pending, approved, denied, expired, cancelled, refused",
        )
        .with_field("status")),
        _ => Ok(()),
    }
}

/// The answer for an id no decision applies to (no live row, and no parked one this decider may decide): the stored row's state for the
/// caller who owns it (`owner`; any caller for an admin, `None`), else `404`. A `pending` row past its deadline reads as `expired`.
pub(crate) async fn undecided(state: &AdminState, id: Uuid, owner: Option<Uuid>) -> AdminError {
    let row = match approval_request::get(&state.pool, id).await {
        Ok(row) => row,
        Err(e) => return internal(e),
    };
    match row {
        Some(row) if owner.is_none_or(|o| row.principal == o) => {
            let mut s = ApprovalView::from(&row).state;
            // A refused request is the operator's to see (`owner` is `None`); to its owner it does not exist.
            if s == ApprovalState::Refused && owner.is_some() {
                return not_found();
            }
            // Still `pending` past its deadline: the gate takes it as expired.
            if s == ApprovalState::Pending && row.expires_at <= chrono::Utc::now() {
                s = ApprovalState::Expired;
            }
            not_pending(s)
        }
        _ => not_found(),
    }
}

/// The error of a decision that changed nothing, from the row's state as `decide_live` read it.
pub(crate) fn not_pending_as(state: &str) -> AdminError {
    not_pending(ApprovalState::parse(state).unwrap_or(ApprovalState::Cancelled))
}

/// [`not_pending_as`] for a decision of an owner or a delegate: a `refused` row does not exist to them (`404`, as an unknown id).
pub(crate) fn not_pending_as_owner(state: &str) -> AdminError {
    if ApprovalState::parse(state) == Some(ApprovalState::Refused) {
        return not_found();
    }
    not_pending_as(state)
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
        let page = pending_rows_page(&state, Some(&[principal.0]), after, page.limit).await?;
        return Ok(Json(page.map(|v| to_json(&v))));
    }
    let rows = approval_request::list_page(&state.pool, Some(principal.0), q.status.as_deref(), after, page.limit + 1, false)
        .await
        .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let now = chrono::Utc::now();
    let mut items = Vec::with_capacity(page.items.len());
    for r in &page.items {
        items.push(to_json(&row_view(r, now)));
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
        Some(row) if row.principal == principal.0 && row.state != "refused" => {
            let mut v = to_json(&row_view(&row, chrono::Utc::now()));
            // P8: a pending, unexpired PARKED request shows its call's arguments to its owner, exactly as a registry entry does.
            if row.parked && row.state == "pending" && row.expires_at > chrono::Utc::now() {
                if let Some(args) = approval_request::parked_arguments(&state.pool, id, principal.0).await.map_err(internal)? {
                    v["arguments"] = arguments_value(args);
                }
            }
            // HA R10: a pending, unexpired LIVE request this replica's registry does not hold is held by the replica that runs its turn
            // (single mode has no live peer: nothing is asked).
            if !row.parked && row.state == "pending" && row.expires_at > chrono::Utc::now() {
                if let Some(entry) = super::live_peer::fetch_one(state, id).await.filter(|e| super::live_peer::matches_digest(e, &row.arguments_sha256)) {
                    v["arguments"] = arguments_value(entry.canonical);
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
    let (status, view) =
        decide_and_answer(&state, id, principal, decision, &body.arguments_sha256, decider, Caller { surface: Surface::Api, credential: &credential }).await?;
    Ok((status, Json(to_json(&view))).into_response())
}

/// Where a decision comes from and what authenticated it (the credential only matters on the API surface).
pub(crate) struct Caller<'a> {
    pub(crate) surface: Surface,
    pub(crate) credential: &'a Credential,
}

/// The shared tail of the owner's and the delegate's decision routes: ONE conditional write of the approval row (`decide_live`, `Check::Api`
/// as the stored `owner`: owned, unexpired, digest), which any replica may run; the owner's gate learns of it from the row. A decision
/// answers `200` with the committed object, never before it committed, and a database error is a `500` that leaves the approval pending.
/// A row the live write does not know falls back to the parked path (P8; `decider` and `surface` say who decided).
#[allow(clippy::result_large_err)]
pub(crate) async fn decide_and_answer(
    state: &AdminState,
    id: Uuid,
    owner: PrincipalId,
    decision: Decision,
    digest: &str,
    decider: Decider,
    caller: Caller<'_>,
) -> Result<(StatusCode, ApprovalView), AdminError> {
    let Caller { surface, credential } = caller;
    // Before any state change: some approvals may only be decided by their owner in their own session.
    if let Some(row) = approval_request::get(&state.pool, id).await.map_err(internal)? {
        owner_interactive_only_row(&row, &surface, credential)?;
    }
    let fields = crate::turn::approval_decide::Fields::of(decision, &surface, "");
    let live = fields.live(id, decider, Check::Api { principal: owner.0 }, Some(digest));
    match approval_request::decide_live(&state.pool, &live).await.map_err(internal)? {
        LiveOutcome::Decided(row) => {
            crate::turn::approval_wait::decided_here(&state.turns, &state.pool, &row);
            Ok((StatusCode::OK, ApprovalView::from(&*row)))
        }
        LiveOutcome::Mismatch => Err(AdminError::conflict(
            "arguments_mismatch",
            "arguments_sha256 does not match the approval's arguments",
        )
        .with_field("arguments_sha256")),
        LiveOutcome::NotPending { state } => Err(not_pending_as_owner(&state)),
        // P8: not a live row; a parked request is decided in the store instead (200, 404 or 409 from that transaction).
        LiveOutcome::NotFound => match decide_parked_route(state, id, decision, decider, digest, surface, credential).await? {
            Some(view) => Ok((StatusCode::OK, view)),
            None => Err(undecided(state, id, Some(owner.0)).await),
        },
    }
}

/// What a stream's snapshot already showed: the pending approvals in it and the event id it reflects. Shared by the owner and the
/// delegated approval feeds.
#[derive(Default)]
pub(crate) struct Reflected {
    pub(crate) in_snapshot: HashSet<Uuid>,
    /// Events at or below this id were replayed or are reflected in the snapshot.
    pub(crate) high_water: u64,
}

impl Reflected {
    /// A `created` event of an approval the snapshot lists (it was created between the head read and the row read).
    pub(crate) fn snapshot_shows(&self, ev: &Sequenced<ApprovalEvent>) -> bool {
        matches!(&ev.item, ApprovalEvent::Created(v) if self.in_snapshot.contains(&v.id))
    }

    /// A live event the snapshot or the replay already covers.
    pub(crate) fn covers(&self, ev: &Sequenced<ApprovalEvent>) -> bool {
        ev.seq <= self.high_water || self.snapshot_shows(ev)
    }
}

/// The state of one owner stream: who reads, and what the snapshot showed.
struct OwnerFeed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    principal: PrincipalId,
    shown: Reflected,
}

type Item = Arc<Sequenced<ApprovalEvent>>;

impl OwnerFeed {
    /// The `snapshot` frame: the stored pending rows, read now. The id is the event head read BEFORE the rows, so every event at or below it
    /// is reflected in the snapshot and every later event has a higher id.
    async fn snapshot(&mut self) -> Result<Event, AdminError> {
        let head = approval_event::head(&self.state.pool).await.map_err(internal)?;
        let views = all_pending_views(&self.state, Some(&[self.principal.0])).await?;
        self.shown.in_snapshot = views.iter().map(|v| v.id).collect();
        self.shown.high_water = head as u64;
        let items: Vec<Value> = views.iter().map(to_json).collect();
        Ok(sse::snapshot(&sse::numeric_event_id(head), &json!({ "items": items })))
    }

    fn frame(&self, ev: &Sequenced<ApprovalEvent>) -> Option<Event> {
        let (name, v) = match &ev.item {
            ApprovalEvent::Created(v) => ("approval.created", v),
            ApprovalEvent::Resolved(v) => ("approval.resolved", v),
        };
        (v.principal == self.principal).then(|| sse::data(&sse::numeric_event_id(ev.seq as i64), name, &to_json(v)))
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

    /// The table source is read by id and never lags; a snapshot would still be a correct answer.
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
/// then `approval.created` and `approval.resolved`, none carrying arguments. The ids are the decimal ids of the `approval_event` table, the
/// same on every replica; replay is bounded by the retention of the table, not by a process.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Authed { principal, credential }: Authed,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    let principal = approver_for(principal, credential)?;
    let permit = state.approval_streams.acquire(principal).ok_or_else(|| sse::too_many_streams("approval"))?;
    let mut feed = OwnerFeed { state: state.clone(), headers: headers.clone(), principal, shown: Reflected::default() };
    // `start` reads the head BEFORE the snapshot below reads its rows.
    let (first, after) = match approval_stream::start(&state.pool, &headers).await.map_err(internal)? {
        Start::Replay((), after) => {
            feed.shown.high_water = after;
            (Vec::new(), after as i64)
        }
        Start::Reset(reason) => {
            let snapshot = feed.snapshot().await?;
            (vec![sse::reset(reason), snapshot], feed.shown.high_water as i64)
        }
        Start::Fresh => {
            let snapshot = feed.snapshot().await?;
            (vec![snapshot], feed.shown.high_water as i64)
        }
    };
    let source = TableSource::open(state.pool.clone(), &state.signal_bus, state.signal_poll, after, Principals::One(principal.0));
    Ok(Sse::new(sse::drive(source, feed, first, permit, Timing::keepalive(state.approval_keepalive))).into_response())
}

/// The declarations of these routes (the approvals of the caller's own user).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const KEY: &[&str] = &["approvals_key_required"];
    vec![
        doc("GET", "/v1/approvals", "The caller's approvals, newest first (a session or an approvals key).", "approvals")
            .query("status", enum_of(&super::openapi::enums::user_approval_statuses()), "Only approvals in this state.")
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
            .errors(&["approvals_key_required", "approval_owner_interactive_only", "invalid_decision", "arguments_mismatch", "not_pending"]),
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

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};

    #[test]
    fn the_row_check_fails_closed() {
        let admin = Surface::Admin(PrincipalId(Uuid::new_v4()));
        let refused = |tool: &str, reasons: Value| {
            let mut r = row("pending", Duration::minutes(1));
            r.tool = tool.into();
            r.reasons = reasons;
            owner_interactive_only_row(&r, &admin, &Credential::Session).is_err()
        };
        assert!(refused("kubeclaw/link_device", json!([])), "the tool name alone restricts");
        assert!(refused("mail__send", json!([{"kind": "link_device", "identity": "x"}])));
        assert!(refused("mail__send", json!({"kind": "approval_tools"})), "reasons not an array");
        assert!(refused("mail__send", json!(null)));
        assert!(refused("mail__send", json!([{"kind": "approval_tools"}, {"nokind": 1}])), "an entry without a kind");
        assert!(refused("mail__send", json!([{"kind": 7}])), "a non-string kind");
        assert!(!refused("mail__send", json!([{"kind": "approval_tools"}])));
        assert!(!refused("mail__send", json!([])));
    }

    #[test]
    fn owner_interactive_only_table() {
        use crate::turn::approval::DelegateRef;
        let key = |approvals| Credential::ApiKey { approvals, key_id: Uuid::new_v4(), scope_of: None };
        let delegate = Surface::Delegate(DelegateRef { id: PrincipalId(Uuid::new_v4()), username: "b".into(), integration: false, grant_id: Uuid::new_v4() });
        let admin = Surface::Admin(PrincipalId(Uuid::new_v4()));
        let link = ["link_device"];
        let before = decisions_refused_count("owner_interactive_only");
        // Allowed: the owner's channel session, and the approval UI session on the API.
        assert!(owner_interactive_only(&link, &Surface::Channel, &Credential::Session).is_ok());
        assert!(owner_interactive_only(&link, &Surface::Api, &Credential::Session).is_ok());
        // Refused: any key, an operator, a delegate.
        let refusals = [
            (Surface::Api, key(true)),
            (Surface::Api, key(false)),
            (admin.clone(), Credential::Session),
            (delegate.clone(), Credential::Session),
            (Surface::Api, key(true)),
        ];
        for (surface, credential) in &refusals {
            let e = owner_interactive_only(&link, surface, credential).unwrap_err();
            assert_eq!((e.status, e.code.as_str(), e.message.as_str()), (StatusCode::FORBIDDEN, "approval_owner_interactive_only", OWNER_INTERACTIVE_ONLY_MESSAGE));
        }
        // The counter is process-wide and unit tests run side by side: at least these refusals.
        assert!(decisions_refused_count("owner_interactive_only") >= before + refusals.len() as u64);
        // Any other reason kind is not restricted, whoever decides; a mixed list is restricted by its link_device member.
        for kinds in [&["approval_tools"][..], &["guard_ask", "sandbox_approval"], &[]] {
            for (surface, credential) in [(Surface::Api, key(true)), (admin.clone(), Credential::Session), (delegate.clone(), Credential::Session)] {
                assert!(owner_interactive_only(kinds, &surface, &credential).is_ok());
            }
        }
        assert!(owner_interactive_only(&["approval_tools", "link_device"], &admin, &Credential::Session).is_err());
    }

    #[test]
    fn not_pending_as_owner_hides_refused_and_reports_denied() {
        assert_eq!(not_pending_as_owner("refused").status, http::StatusCode::NOT_FOUND);
        assert_eq!(not_pending_as_owner("denied").status, http::StatusCode::CONFLICT);
    }

    fn row(state: &str, expires_in: Duration) -> ApprovalRow {
        let now = Utc::now();
        ApprovalRow {
            id: Uuid::new_v4(),
            principal: Uuid::new_v4(),
            username: Some("alice".into()),
            turn_id: "t".into(),
            channel_instance: "chan".into(),
            conversation_ref: "c".into(),
            tool: "mail__send".into(),
            source: json!({"kind": "registry"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "0".repeat(64),
            state: state.into(),
            resolution: None,
            created_at: now,
            expires_at: now + expires_in,
            decided_at: None,
            rationale: None,
            agent_run_id: None,
            agent_profile: None,
            agent_mode: None,
            agent_api_key_id: None,
            agent_api_key_name: None,
            parked: false,
            announced: false,
            decided_by_delegate: None,
            decided_by_username: None,
            decided_by_integration: None,
            required_resources: None,
            started_via: None,
            parent_task_id: None,
            parent_task_external_id: None,
        }
    }

    #[test]
    fn a_pending_row_past_its_deadline_reads_as_expired_without_a_write() {
        let now = Utc::now();
        let late = row("pending", Duration::seconds(-1));
        assert_eq!(row_view(&late, now).state, ApprovalState::Expired);
        let at_deadline = row("pending", Duration::zero());
        assert_eq!(row_view(&at_deadline, at_deadline.expires_at).state, ApprovalState::Expired, "expires_at <= now is expired");
        assert_eq!(row_view(&row("pending", Duration::minutes(5)), now).state, ApprovalState::Pending);
    }

    #[test]
    fn a_decided_row_keeps_its_stored_state_whatever_its_deadline() {
        let now = Utc::now();
        assert_eq!(row_view(&row("approved", Duration::seconds(-60)), now).state, ApprovalState::Approved);
        assert_eq!(row_view(&row("cancelled", Duration::seconds(-60)), now).state, ApprovalState::Cancelled);
    }
}
