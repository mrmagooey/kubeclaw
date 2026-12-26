//! Delegated reads of approvals (docs/specs/2026-12-05-v2-delegated-access.md D4, D6, D13): `GET /v1/delegated/approvals`,
//! `GET /v1/delegated/approvals/:id` and the `GET /v1/delegated/approval-events` stream, scope `approvals_read` (a grant with
//! `approvals_decide` covers it).
//!
//! - Login session only; every answer comes through `crate::delegation`. An id whose STORED owner is not a target the caller can see for
//!   the scope answers the same 404 as a missing id; `?user=` unknown or not visible is `delegation::user_not_found`.
//! - Converted to the API conventions (docs/specs/2026-12-06-v2-api-consistency.md section 3): strict query (`unknown_parameter`), the
//!   lifecycle filter and the object's own key are `status`, as on the owner route, timestamps in
//!   the one format, `decided_by` as the user reference `{id, username, integration}`.
//! - The object is the operator's approval view (tool, reasons, rationale, conversation ref, turn id, agent run with its API key) built
//!   field by field (an allow-list, `delegated_json`) without `arguments_sha256` and `arguments`, plus `user` (`{id, username, integration}`) and `can_decide`. Foreground (registry)
//!   and parked (stored) approvals both appear, as on the owner route. `decided_by` (the delegate that decided) is shown only to that
//!   delegate themself, `null` to every other delegate; the owner and operator views keep it.
//! - `can_decide` (D9) is true only for a PENDING approval whose owner the caller holds `approvals_decide` on AND whose tool resource the
//!   caller's own grants cover (`delegation::decidable`, the rule the decision route uses too); then, and only then, the object also
//!   carries `arguments` and `arguments_sha256` exactly as the owner's `/v1/approvals/:id` shows them, after the first-delivery audit
//!   row of that (delegate, approval) pair is written (D10; if it cannot be written nothing is delivered and `can_decide` stays false).
//!   The rule is evaluated per delivery, so a frame after a revoke carries neither. A list, a snapshot and a single read load the
//!   caller's active grants once and read the caller's effective grants at most once (`delegation::Delegate`); a stream EVENT
//!   re-reads the grant and the effective grants afresh.
//! - The stream delivers `approval.created` and `approval.resolved` of visible owners. The grant is re-read before EACH event and at each
//!   keepalive (the keepalive also re-checks the session and reloads the candidate owners); an owner that is no longer visible gets
//!   nothing. A grant created while the stream is open starts delivering at the next keepalive.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::access_grant::{self, GrantRow, Scope};
use kubeclaw_store::approval_event;
use kubeclaw_store::approval_request;
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::AdminRoutes;
use super::approval_api::{
    all_pending_views, arguments_value, internal, not_found, parse_id, pending_rows_page, row_view,
    Reflected,
};
use super::approval_stream::{self, Principals, TableSource};
use super::delegated_api::DELEGATED;
use super::delegated_decision;
use super::delegated_stream::{session_check, Candidates};
use super::error::AdminError;
use super::live_peer;
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::sse::{self, Out, Sequenced, Start, Timing};
use super::strict::{strict_page, AdminPath, NoParams, StrictPage, StrictQuery};
use super::timefmt;
use super::AdminState;
use crate::delegation::{self, Delegate, ReadSurface, Session, Subject, Target};
use crate::turn::approval::{ApprovalEvent, ApprovalState, ApprovalView};

const SCOPE: Scope = Scope::ApprovalsRead;

/// The most events of visible-candidate owners a reconnect replays; more gets `reset` and a snapshot.
const REPLAY_MAX: usize = 256;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/delegated/approvals", list_route, DELEGATED)
        .get("/v1/delegated/approvals/:id", get_route, DELEGATED)
        .post(
            "/v1/delegated/approvals/:id/decision",
            delegated_decision::decision_route,
            DELEGATED,
        )
}

/// The event stream route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/approval-events", events_route, DELEGATED)
}

/// The delegated object: the operator view's fields named one by one (an allow-list, F12 docs/reviews/2026-12-06-rbac-review-triage.md),
/// without `arguments_sha256`, with the owner's label and `can_decide: false`. `decided_by` is kept only when it is `caller` themself
/// (one delegate never learns who else decided). The destructure is exhaustive on purpose: a field added to `ApprovalView` does not
/// compile here until it is classified as shown to an `approvals_read` delegate or withheld.
pub(crate) fn delegated_json(view: &ApprovalView, label: &Value, caller: PrincipalId) -> Value {
    let ApprovalView {
        id,
        principal: _,
        state,
        resolution,
        tool,
        source,
        reasons,
        rewritten_by,
        arguments_sha256: _, // only for a delegate who can decide (`project`)
        turn_id,
        channel_instance,
        conversation_ref,
        created_at,
        expires_at,
        decided_at,
        rationale,
        agent_run,
        parked,
        announced,
        decided_by,
        started_via,
        parent_task,
    } = view;
    // The only decider shown is the caller, who holds an active grant as a delegate and so is not an integration user (the active rule).
    let decided_by = decided_by
        .as_ref()
        .filter(|d| d.id == caller.0)
        .map(|d| delegation::user_label(d.id, &d.username, false));
    let mut v = json!({
        "id": id, "status": state, "resolution": resolution, "tool": tool, "source": source, "reasons": reasons,
        "rewritten_by": rewritten_by, "turn_id": turn_id, "channel_instance": channel_instance,
        "conversation_ref": conversation_ref, "created_at": created_at, "expires_at": expires_at, "decided_at": decided_at,
        "rationale": rationale, "agent_run": agent_run, "parked": parked, "announced": announced, "decided_by": decided_by,
        "started_via": started_via, "parent_task": parent_task, "user": label, "can_decide": false,
    });
    timefmt::instants(&mut v, timefmt::APPROVAL_INSTANTS);
    v
}

/// The call's canonical arguments of a pending approval: the registry entry's, or the parked run's stored call.
///
/// A live approval this replica's registry does not hold is asked of the replica that owns its turn (HA R10; nothing in single mode, and a
/// failed fetch is `None`: fail closed).
pub(crate) async fn canonical_arguments(
    state: &AdminState,
    view: &ApprovalView,
    prefetched: Option<&Prefetched>,
) -> Option<String> {
    if let Some((_, canonical)) = state.turns.approvals().get(view.id) {
        return Some(canonical);
    }
    if !view.parked {
        // A list or snapshot already asked the owners for the whole page: what they did not answer stays unanswered.
        let entry = match prefetched {
            Some(p) => p.live.get(&view.id).cloned(),
            None => live_peer::fetch_one(state, view.id).await,
        };
        return entry
            .filter(|e| live_peer::matches_digest(e, &view.arguments_sha256))
            .map(|e| e.canonical);
    }
    approval_request::parked_arguments(&state.pool, view.id, view.principal.0)
        .await
        .ok()
        .flatten()
}

/// The `invoke` resources the gate recorded for approval `id` (O3): the local registry entry's, else the stored row's. Never a peer's
/// answer: the row holds the same list and nothing ties a peer's copy to it. `None` when none were recorded or the lookup failed (not
/// decidable by a delegate: fail closed).
pub(crate) async fn required_resources(state: &AdminState, id: Uuid) -> Option<Vec<String>> {
    if let Some(r) = state.turns.approvals().required_of(id) {
        return Some(r);
    }
    approval_request::required_resources(&state.pool, id)
        .await
        .ok()
        .flatten()
}

/// What a list or snapshot read once for all its items: the recorded resources of every pending view and the live entries other replicas
/// answered for them (an owner's "not here" is an absence here, not a reason to ask again per item).
#[derive(Default)]
pub(crate) struct Prefetched {
    required: HashMap<Uuid, Vec<String>>,
    live: HashMap<Uuid, live_peer::LiveEntry>,
}

/// The recorded resources of every pending view of a list, in one store query for those the registry does not hold (a failed lookup
/// records nothing: those approvals are not decidable, fail closed), and one fetch per owner for the live ones another replica holds.
/// An entry whose arguments do not match the view's digest is dropped (fail closed).
async fn required_for(state: &AdminState, views: &[&ApprovalView]) -> Prefetched {
    let mut known = HashMap::new();
    let mut stored = Vec::new();
    let mut live = Vec::new();
    let mut digests = HashMap::new();
    for v in views.iter().filter(|v| v.state == ApprovalState::Pending) {
        match state.turns.approvals().required_of(v.id) {
            Some(r) => {
                known.insert(v.id, r);
            }
            None => {
                stored.push(v.id);
                // A live approval may be held by another replica (HA R10); a parked one never is.
                if !v.parked {
                    live.push(v.id);
                    digests.insert(v.id, v.arguments_sha256.as_str());
                }
            }
        }
    }
    let mut fetched = live_peer::fetch_missing(state, &live).await;
    fetched.retain(|id, e| {
        digests
            .get(id)
            .is_some_and(|d| live_peer::matches_digest(e, d))
    });
    // A peer's `required` list is never read: the stored row holds the gate's own list (every non-registry pending id is in `stored`).
    if !stored.is_empty() {
        if let Ok(more) = approval_request::required_resources_many(&state.pool, &stored).await {
            known.extend(more);
        }
    }
    Prefetched {
        required: known,
        live: fetched,
    }
}

/// The object a delegate is served for `view` (D6, D9, D10): [`delegated_json`], plus `can_decide: true`, `arguments` and
/// `arguments_sha256` when `delegation::decidable_with` allows it. `grant` is the caller's active grant on the view's owner, as the
/// caller looked it up (once per request for lists, afresh for a stream event); `required` is the recorded resources of every approval of
/// the list, read in one query (`None`: read this one's own). Every failure on the way (a lookup, the audit row) serves
/// the read-only object: arguments are delivered only when everything that licenses them is in hand.
pub(crate) async fn project(
    state: &AdminState,
    who: &Delegate<'_>,
    grant: Option<&GrantRow>,
    view: &ApprovalView,
    label: &Value,
    required: Option<&Prefetched>,
) -> Value {
    let mut v = delegated_json(view, label, who.id);
    if view.state != ApprovalState::Pending {
        return v;
    }
    let Some(canonical) = canonical_arguments(state, view, required).await else {
        return v;
    };
    let required = match required {
        Some(map) => map.required.get(&view.id).cloned(),
        None => required_resources(state, view.id).await,
    };
    let subject = Subject {
        owner: view.principal.0,
        required: required.as_deref(),
    };
    let grant = match delegation::decidable_with(who, grant.cloned(), true, &subject).await {
        Ok(Some(g)) => g,
        Ok(None) => return v,
        Err(e) => {
            tracing::error!(error = %e, approval = %view.id, "deciding what a delegate may do with an approval failed");
            return v;
        }
    };
    if let Err(e) = delegation::record_argument_delivery(
        &state.pool,
        view.principal.0,
        who.id,
        view.id,
        grant.id,
    )
    .await
    {
        tracing::error!(error = %e, approval = %view.id, "writing the argument delivery audit row failed; the arguments are not delivered");
        return v;
    }
    v["can_decide"] = json!(true);
    v["arguments"] = arguments_value(canonical);
    v["arguments_sha256"] = json!(view.arguments_sha256);
    v
}

/// The caller's active grants by target, loaded once for a list or a snapshot.
async fn active_grants(
    state: &AdminState,
    caller: PrincipalId,
) -> Result<HashMap<Uuid, GrantRow>, AdminError> {
    let grants = access_grant::active_for_delegate(&state.pool, caller.0)
        .await
        .map_err(internal)?;
    Ok(grants.into_iter().map(|g| (g.target_id, g)).collect())
}

/// The label of `owner` among `labels`, `null` when it is not a target.
fn label_of(labels: &HashMap<Uuid, Value>, owner: Uuid) -> &Value {
    labels.get(&owner).unwrap_or(&Value::Null)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    user: Option<String>,
    status: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

const STATUSES: [&str; 5] = ["pending", "approved", "denied", "expired", "cancelled"];

/// Refuses a `status` filter that is not one of the five lifecycle values.
fn check_status(status: Option<&str>) -> Result<(), AdminError> {
    match status {
        Some(s) if !STATUSES.contains(&s) => Err(AdminError::bad_request(
            "invalid_status",
            "status must be one of pending, approved, denied, expired, cancelled",
        )
        .with_field("status")),
        _ => Ok(()),
    }
}

/// `GET /v1/delegated/approvals[?user=&status=&limit=&cursor=]`: newest first, of one visible target or of all of them.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    check_status(q.status.as_deref())?;
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let targets = delegation::resolve_user(&state.pool, caller, SCOPE, q.user.as_deref())
        .await?
        .into_targets();
    delegation::audit_read(&state.pool, caller, ReadSurface::Approvals, &targets).await?;
    let labels = delegation::labels(&targets);
    let principals: Vec<Uuid> = targets.iter().map(|t| t.id).collect();
    if principals.is_empty() {
        return Ok(Json(Page {
            items: Vec::new(),
            next_cursor: None,
        }));
    }
    let who = Delegate::new(state.policy.as_ref(), caller);
    let grants = active_grants(&state, caller).await?;
    if q.status.as_deref() == Some("pending") {
        let page = pending_rows_page(&state, Some(&principals), after, page.limit).await?;
        let required = required_for(&state, &page.items.iter().collect::<Vec<_>>()).await;
        let mut items = Vec::with_capacity(page.items.len());
        for v in &page.items {
            items.push(
                project(
                    &state,
                    &who,
                    grants.get(&v.principal.0),
                    v,
                    label_of(&labels, v.principal.0),
                    Some(&required),
                )
                .await,
            );
        }
        return Ok(Json(Page {
            items,
            next_cursor: page.next_cursor,
        }));
    }
    let rows = approval_request::list_page_for(
        &state.pool,
        &principals,
        q.status.as_deref(),
        after,
        page.limit + 1,
        false,
    )
    .await
    .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let now = chrono::Utc::now();
    let mut views = Vec::with_capacity(page.items.len());
    for r in &page.items {
        views.push(row_view(r, now));
    }
    let required = required_for(&state, &views.iter().collect::<Vec<_>>()).await;
    let mut items = Vec::with_capacity(views.len());
    for (r, view) in page.items.iter().zip(&views) {
        items.push(
            project(
                &state,
                &who,
                grants.get(&r.principal),
                view,
                label_of(&labels, r.principal),
                Some(&required),
            )
            .await,
        );
    }
    Ok(Json(Page {
        items,
        next_cursor: page.next_cursor,
    }))
}

/// The grant behind `owner` for the scope, or the one 404.
async fn visible_owner(
    state: &AdminState,
    caller: PrincipalId,
    owner: Uuid,
) -> Result<GrantRow, AdminError> {
    delegation::can(&state.pool, caller, SCOPE, owner)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)
}

/// `GET /v1/delegated/approvals/:id`: the object when its stored owner is visible; its arguments only when `project` allows (D9).
async fn get_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let id = parse_id(&id)?;
    let who = Delegate::new(state.policy.as_ref(), caller);
    let (grant, view) = if let Some((view, _canonical)) = state.turns.approvals().get(id) {
        (visible_owner(&state, caller, view.principal.0).await?, view)
    } else {
        let row = approval_request::get(&state.pool, id)
            .await
            .map_err(internal)?
            .filter(|row| row.state != "refused")
            .ok_or_else(not_found)?;
        let grant = visible_owner(&state, caller, row.principal).await?;
        (grant, row_view(&row, chrono::Utc::now()))
    };
    let target = Target::from_grant(&grant);
    delegation::audit_read(
        &state.pool,
        caller,
        ReadSurface::Approvals,
        std::slice::from_ref(&target),
    )
    .await?;
    Ok(Json(
        project(&state, &who, Some(&grant), &view, &target.label(), None).await,
    ))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/delegated/approval-events

/// The state of one open stream: who is reading, which owners are worth a grant check, and what the snapshot already showed.
struct Feed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    caller: PrincipalId,
    candidates: Candidates,
    /// The owners of `candidates`, shared with the table source so it loads no rows for anyone else.
    wanted: approval_stream::Wanted,
    shown: Reflected,
}

type Item = Arc<Sequenced<ApprovalEvent>>;

impl Feed {
    /// Publishes the current candidate owners to the table source.
    fn sync_wanted(&self) {
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) = self.candidates.owners();
    }

    /// The owner and event name of `ev`, when it is worth a grant check at all (a candidate owner; a `created` the snapshot already showed
    /// is not).
    fn worth_checking<'e>(
        &self,
        ev: &'e Sequenced<ApprovalEvent>,
    ) -> Option<(&'static str, &'e ApprovalView)> {
        let (name, view) = match &ev.item {
            ApprovalEvent::Created(v) => ("approval.created", v),
            ApprovalEvent::Resolved(v) => ("approval.resolved", v),
        };
        if !self.candidates.knows(view.principal.0) {
            return None;
        }
        if self.shown.snapshot_shows(ev) {
            return None;
        }
        Some((name, view))
    }

    /// The frame for a live `ev` when its owner is still visible (the grant is read now), else nothing. Fresh per event: the grant and the
    /// caller's effective grants (a new `Delegate`) are read now, not at snapshot time. A failed lookup delivers nothing (fail closed).
    async fn on_event(&mut self, ev: &Sequenced<ApprovalEvent>) -> Option<Event> {
        let (name, view) = self.worth_checking(ev)?;
        let owner = view.principal.0;
        let grant = delegation::can(&self.state.pool, self.caller, SCOPE, owner)
            .await
            .ok()
            .flatten();
        let Some(grant) = grant else {
            self.candidates.labels.remove(&owner);
            self.sync_wanted();
            return None;
        };
        let who = Delegate::new(self.state.policy.as_ref(), self.caller);
        Some(self.frame_for(ev.seq, name, view, &grant, &who).await)
    }

    async fn frame_for(
        &self,
        seq: u64,
        name: &str,
        view: &ApprovalView,
        grant: &GrantRow,
        who: &Delegate<'_>,
    ) -> Event {
        let body = project(
            &self.state,
            who,
            Some(grant),
            view,
            &Target::from_grant(grant).label(),
            None,
        )
        .await;
        sse::data(&sse::numeric_event_id(seq as i64), name, &body)
    }

    /// More events of the granted owners to examine than a reconnect may cost: the client gets `reset` (`expired`) and a snapshot instead.
    async fn too_much_to_replay(&self, after: u64) -> Result<bool, AdminError> {
        let owners: Vec<Uuid> = self.candidates.labels.keys().copied().collect();
        let events = approval_event::read_after(
            &self.state.pool,
            after as i64,
            Some(&owners),
            REPLAY_MAX as i64 + 1,
        )
        .await
        .map_err(internal)?;
        Ok(events.len() > REPLAY_MAX)
    }

    /// The `snapshot` of the visible pending approvals, read now. The id is the event head read BEFORE the reads. Reloads the
    /// candidates (every grant's target) and the visible targets; writes no audit row (O6 is one row at open).
    async fn snapshot(&mut self) -> Result<Event, AdminError> {
        let head = approval_event::head(&self.state.pool)
            .await
            .map_err(internal)?;
        let all = delegation::targets(&self.state.pool, self.caller)
            .await
            .map_err(internal)?;
        let visible = delegation::visible(&self.state.pool, self.caller, SCOPE)
            .await
            .map_err(internal)?;
        let items = self.items(&visible).await?;
        self.candidates = Candidates::of(&all);
        self.sync_wanted();
        self.shown.high_water = head as u64;
        Ok(sse::snapshot(
            &sse::numeric_event_id(head),
            &json!({ "items": items }),
        ))
    }

    /// The opening snapshot over the targets already loaded for the open. The head is read here, BEFORE the rows.
    async fn snapshot_for(&mut self, visible: &[Target]) -> Result<Event, AdminError> {
        let head = approval_event::head(&self.state.pool)
            .await
            .map_err(internal)?;
        self.shown.high_water = head as u64;
        let items = self.items(visible).await?;
        Ok(sse::snapshot(
            &sse::numeric_event_id(head),
            &json!({ "items": items }),
        ))
    }

    /// The snapshot items of `visible`, and the ids they hold (so a `created` event of the same approval is not sent twice).
    async fn items(&mut self, visible: &[Target]) -> Result<Vec<Value>, AdminError> {
        let principals: Vec<Uuid> = visible.iter().map(|t| t.id).collect();
        let pending = if principals.is_empty() {
            Vec::new()
        } else {
            all_pending_views(&self.state, Some(&principals)).await?
        };
        let labels = delegation::labels(visible);
        let who = Delegate::new(self.state.policy.as_ref(), self.caller);
        let grants = active_grants(&self.state, self.caller).await?;
        let required = required_for(&self.state, &pending.iter().collect::<Vec<_>>()).await;
        let mut items: Vec<Value> = Vec::with_capacity(pending.len());
        for v in &pending {
            let label = label_of(&labels, v.principal.0);
            items.push(
                project(
                    &self.state,
                    &who,
                    grants.get(&v.principal.0),
                    v,
                    label,
                    Some(&required),
                )
                .await,
            );
        }
        self.shown.in_snapshot = pending.iter().map(|v| v.id).collect();
        Ok(items)
    }
}

#[async_trait]
impl sse::Feed<Item> for Feed {
    async fn on_item(&mut self, ev: Item) -> Out {
        if self.shown.covers(&ev) {
            return Out::default();
        }
        Out::frames(self.on_event(&ev).await.into_iter().collect())
    }

    /// After a broadcast lag: a snapshot rebuilt from the database NOW (the in-memory candidates may hold a revoked grant). Fails closed:
    /// when the rebuild fails the stream keeps no candidates until a keepalive reload succeeds, and sends an empty snapshot.
    async fn on_lag(&mut self) -> Out {
        let frames = match self.snapshot().await {
            Ok(frame) => vec![frame],
            Err(_) => {
                self.candidates = Candidates::default();
                self.sync_wanted();
                self.shown.in_snapshot.clear();
                let head = approval_event::head(&self.state.pool)
                    .await
                    .unwrap_or(self.shown.high_water as i64);
                self.shown.high_water = head as u64;
                vec![sse::snapshot(
                    &sse::numeric_event_id(head),
                    &json!({ "items": [] }),
                )]
            }
        };
        sse::lagged(frames)
    }

    /// Re-checks the session and reloads the candidates; `None` ends the stream. Fails closed: when the session check errors
    /// transiently or the reload fails, the stream stays open with NO candidates until a reload succeeds.
    async fn on_keepalive(&mut self) -> Option<Out> {
        match session_check(&self.state, &self.headers).await {
            Ok(_) => {}
            Err(e) if matches!(e.status.as_u16(), 401 | 403) => return None,
            Err(_) => {
                self.candidates = Candidates::default();
                self.sync_wanted();
                return Some(Out::default());
            }
        }
        self.candidates = match delegation::targets(&self.state.pool, self.caller).await {
            Ok(targets) => Candidates::of(&targets),
            Err(_) => Candidates::default(),
        };
        self.sync_wanted();
        Some(Out::default())
    }
}

/// `GET /v1/delegated/approval-events`: a `snapshot` of the visible pending approvals (or, with a usable `Last-Event-ID`, the approval events
/// missed that the caller may see NOW), then `approval.created` and `approval.resolved` of visible owners, with arguments only where
/// `project` allows them (`can_decide`). Ids are the decimal ids of the `approval_event` table.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Session(caller): Session,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    let permit = state
        .approval_streams
        .acquire(caller)
        .ok_or_else(|| sse::too_many_streams("approval"))?;
    let all = delegation::targets(&state.pool, caller)
        .await
        .map_err(internal)?;
    let visible = delegation::visible(&state.pool, caller, SCOPE)
        .await
        .map_err(internal)?;
    // O6: opening the stream is one read; no row per event, keepalive or re-sent snapshot.
    delegation::audit_read(&state.pool, caller, ReadSurface::Approvals, &visible).await?;
    // Every grant's target is a candidate; the per-event `can(SCOPE)` narrows to the scope.
    let mut feed = Feed {
        state: state.clone(),
        headers: headers.clone(),
        caller,
        candidates: Candidates::of(&all),
        wanted: Default::default(),
        shown: Reflected::default(),
    };
    // `start` reads the event head BEFORE any snapshot below reads its rows.
    let (first, after) = match approval_stream::start(&state.pool, &headers)
        .await
        .map_err(internal)?
    {
        Start::Replay((), after) if feed.too_much_to_replay(after).await? => {
            let snapshot = feed.snapshot_for(&visible).await?;
            (
                vec![sse::reset(sse::ResetReason::Expired), snapshot],
                feed.shown.high_water,
            )
        }
        // The table source replays from `after`; each event goes through the live grant check.
        Start::Replay((), after) => {
            feed.shown.high_water = after;
            (Vec::new(), after)
        }
        Start::Reset(reason) => {
            let snapshot = feed.snapshot_for(&visible).await?;
            (vec![sse::reset(reason), snapshot], feed.shown.high_water)
        }
        Start::Fresh => (
            vec![feed.snapshot_for(&visible).await?],
            feed.shown.high_water,
        ),
    };
    feed.sync_wanted();
    let wanted = feed.wanted.clone();
    // Every owner, not only today's grantors: a grant created while the stream is open starts delivering at the next keepalive.
    let source = TableSource::open(
        state.pool.clone(),
        &state.signal_bus,
        state.signal_poll,
        after as i64,
        Principals::Any,
    )
    .wanting(wanted);
    Ok(Sse::new(sse::drive(
        source,
        feed,
        first,
        permit,
        Timing::keepalive(state.approval_keepalive),
    ))
    .into_response())
}

/// The declarations of these routes (the delegate's view of an approval).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/v1/delegated/approvals", "The granted users' approvals (`approvals_read`); a delegate who may decide sees the arguments of a pending one.", "delegated")
            .query("user", string(), "Only this granted user.")
            .query("status", enum_of(&super::openapi::enums::user_approval_statuses()), "Only approvals in this state.")
            .paged()
            .ok(200, page(r("DelegatedApproval")))
            .errors(&["session_required"]),
        doc("GET", "/v1/delegated/approvals/:id", "One granted approval.", "delegated").ok(200, r("DelegatedApproval")).errors(&["session_required"]),
        doc("POST", "/v1/delegated/approvals/:id/decision", "Decide a granted user's pending approval (`approvals_decide`).", "delegated")
            .body(obj(vec![("decision", enum_of(&["approve", "deny"])), ("arguments_sha256", string())]))
            .ok(200, r("DelegatedApproval"))
            .ok(202, r("DelegatedApproval"))
            .errors(&["session_required", "tool_grant_required", "approval_owner_interactive_only", "invalid_decision", "arguments_mismatch", "not_pending"]),
    ]
}

/// `GET /v1/delegated/approval-events`.
pub(crate) fn stream_api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![doc(
        "GET",
        "/v1/delegated/approval-events",
        "Server-sent events of the granted users' approvals.",
        "delegated",
    )
    .header("Last-Event-ID", string(), "Resume after this event id.")
    .sse(
        obj(vec![("items", array(r("DelegatedApproval")))]),
        vec![
            ("approval.created", r("DelegatedApproval")),
            ("approval.resolved", r("DelegatedApproval")),
        ],
    )
    .errors(&["session_required", "too_many_streams"])]
}

#[cfg(test)]
mod tests {
    use super::super::approval_api::to_json;
    use super::*;
    use crate::turn::approval::{DeciderLabel, Resolution};

    fn view(decided_by: Uuid) -> ApprovalView {
        let now = chrono::Utc::now();
        ApprovalView {
            id: Uuid::new_v4(),
            principal: PrincipalId(Uuid::new_v4()),
            state: ApprovalState::Approved,
            resolution: Some(Resolution::Delegate),
            tool: "mail__send".into(),
            source: json!({"kind": "registry"}),
            reasons: json!([]),
            rewritten_by: None,
            arguments_sha256: "ab".repeat(32),
            turn_id: "t".into(),
            channel_instance: "chan".into(),
            conversation_ref: "c".into(),
            created_at: now,
            expires_at: now,
            decided_at: Some(now),
            rationale: None,
            agent_run: None,
            parked: false,
            announced: false,
            decided_by: Some(DeciderLabel {
                id: decided_by,
                username: "dee".into(),
                integration: false,
            }),
            started_via: Some("capability:echo".into()),
            parent_task: Some(crate::turn::approval::ParentTaskLabel {
                id: Uuid::nil(),
                external_id: "ext-1".into(),
            }),
        }
    }

    /// F12: the delegated object carries exactly these keys; a new one must be added here deliberately.
    #[test]
    fn the_delegated_object_is_an_allow_list_without_the_digest() {
        let caller = PrincipalId(Uuid::new_v4());
        let v = delegated_json(&view(Uuid::new_v4()), &json!({"id": 1}), caller);
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "agent_run",
                "announced",
                "can_decide",
                "channel_instance",
                "conversation_ref",
                "created_at",
                "decided_at",
                "decided_by",
                "expires_at",
                "id",
                "parent_task",
                "parked",
                "rationale",
                "reasons",
                "resolution",
                "rewritten_by",
                "source",
                "started_via",
                "status",
                "tool",
                "turn_id",
                "user",
            ]
        );
        assert!(
            v["decided_by"].is_null(),
            "another delegate's name is hidden"
        );
        assert!(!v.to_string().contains(&"ab".repeat(32)), "no digest");
        let own = delegated_json(&view(caller.0), &json!({"id": 1}), caller);
        assert_eq!(
            own["decided_by"]["username"], "dee",
            "the caller's own decision is named"
        );
        // Every key the operator view has, except the digest, is in the delegated object too (nothing silently dropped).
        let operator = to_json(&view(caller.0));
        for k in operator
            .as_object()
            .unwrap()
            .keys()
            .filter(|k| *k != "arguments_sha256")
        {
            assert!(own.get(k).is_some(), "{k}");
        }
    }

    #[test]
    fn delegated_json_allow_lists_both_keys() {
        let caller = PrincipalId(Uuid::new_v4());
        let v = delegated_json(&view(Uuid::new_v4()), &json!({"id": 1}), caller);
        assert_eq!(v["started_via"], "capability:echo");
        assert_eq!(
            v["parent_task"],
            json!({"id": Uuid::nil(), "external_id": "ext-1"})
        );
        let mut plain = view(Uuid::new_v4());
        plain.started_via = None;
        plain.parent_task = None;
        let v = delegated_json(&plain, &json!({"id": 1}), caller);
        assert!(v.get("started_via").is_some_and(Value::is_null));
        assert!(v.get("parent_task").is_some_and(Value::is_null));
    }
}
