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

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::access_grant::{self, GrantRow, Scope};
use kubeclaw_store::approval_request::{self, ParkedApproval};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::AdminRoutes;
use super::approval_api::{
    arguments_value, internal, merged, not_found, parse_id, pending_page, row_view, Reflected,
};
use super::delegated_api::DELEGATED;
use super::delegated_decision;
use super::delegated_stream::{session_check, Candidates};
use super::error::AdminError;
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
        "user": label, "can_decide": false,
    });
    timefmt::instants(&mut v, timefmt::APPROVAL_INSTANTS);
    v
}

/// The call's canonical arguments of a pending approval: the registry entry's, or the parked run's stored call.
pub(crate) async fn canonical_arguments(state: &AdminState, view: &ApprovalView) -> Option<String> {
    if let Some((_, canonical)) = state.turns.approvals().get(view.id) {
        return Some(canonical);
    }
    if !view.parked {
        return None;
    }
    approval_request::parked_arguments(&state.pool, view.id, view.principal.0)
        .await
        .ok()
        .flatten()
}

/// The `invoke` resources the gate recorded for approval `id` (O3): the registry entry's, else the stored row's. `None` when none were
/// recorded or the lookup failed (not decidable by a delegate: fail closed).
pub(crate) async fn required_resources(state: &AdminState, id: Uuid) -> Option<Vec<String>> {
    if let Some(r) = state.turns.approvals().required_of(id) {
        return Some(r);
    }
    approval_request::required_resources(&state.pool, id)
        .await
        .ok()
        .flatten()
}

/// The recorded resources of every pending view of a list, in one store query for those the registry does not hold (a failed lookup
/// records nothing: those approvals are not decidable, fail closed).
async fn required_for(state: &AdminState, views: &[&ApprovalView]) -> HashMap<Uuid, Vec<String>> {
    let mut known = HashMap::new();
    let mut stored = Vec::new();
    for v in views.iter().filter(|v| v.state == ApprovalState::Pending) {
        match state.turns.approvals().required_of(v.id) {
            Some(r) => {
                known.insert(v.id, r);
            }
            None => stored.push(v.id),
        }
    }
    if !stored.is_empty() {
        if let Ok(more) = approval_request::required_resources_many(&state.pool, &stored).await {
            known.extend(more);
        }
    }
    known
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
    required: Option<&HashMap<Uuid, Vec<String>>>,
) -> Value {
    let mut v = delegated_json(view, label, who.id);
    if view.state != ApprovalState::Pending {
        return v;
    }
    let Some(canonical) = canonical_arguments(state, view).await else {
        return v;
    };
    let required = match required {
        Some(map) => map.get(&view.id).cloned(),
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

/// The pending approvals of `principals`: registry entries and stored parked rows, as the owner list reads them.
async fn pending_views(
    state: &AdminState,
    principals: &[Uuid],
) -> Result<Vec<ApprovalView>, AdminError> {
    let set: HashSet<Uuid> = principals.iter().copied().collect();
    let mut live = state.turns.approvals().pending_all();
    live.retain(|v| set.contains(&v.principal.0));
    let parked = approval_request::list_parked_pending_for(&state.pool, principals)
        .await
        .map_err(internal)?;
    Ok(merged(
        live,
        parked
            .iter()
            .map(|p: &ParkedApproval| ApprovalView::from(&p.row))
            .collect(),
    ))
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
        let views = pending_views(&state, &principals).await?;
        let page = pending_page(views, after, page.limit);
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
    )
    .await
    .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let mut views = Vec::with_capacity(page.items.len());
    for r in &page.items {
        views.push(row_view(&state, r).await);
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
            .ok_or_else(not_found)?;
        let grant = visible_owner(&state, caller, row.principal).await?;
        (grant, row_view(&state, &row).await)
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
    epoch: String,
    candidates: Candidates,
    shown: Reflected,
}

type Item = Arc<Sequenced<ApprovalEvent>>;

impl Feed {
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
        sse::data(&sse::event_id(&self.epoch, seq), name, &body)
    }

    /// More events to examine than a reconnect may cost: the client gets `reset` (`expired`) and a snapshot instead.
    fn too_much_to_replay(&self, events: &[Arc<Sequenced<ApprovalEvent>>]) -> bool {
        events
            .iter()
            .filter(|e| self.worth_checking(e).is_some())
            .count()
            > REPLAY_MAX
    }

    /// The frames of a replay batch. Replay applies the grants as they are NOW (D13): they are read ONCE for the whole batch (one query for
    /// the caller's active grants, one `Delegate` for the effective grants) instead of per event, so a reconnect costs a constant number of
    /// reads before the first byte. One check per batch still satisfies "current visibility": the batch is judged at one moment, which is the
    /// moment of the reconnect, and every event after it goes through the per-event live check of `on_event`. A failed read delivers nothing.
    async fn replay(&mut self, events: &[Arc<Sequenced<ApprovalEvent>>]) -> Vec<Event> {
        let Ok(grants) = active_grants(&self.state, self.caller).await else {
            return Vec::new();
        };
        let who = Delegate::new(self.state.policy.as_ref(), self.caller);
        let mut frames = Vec::new();
        for ev in events {
            let Some((name, view)) = self.worth_checking(ev) else {
                continue;
            };
            match grants.get(&view.principal.0).filter(|g| g.covers(SCOPE)) {
                Some(grant) => frames.push(self.frame_for(ev.seq, name, view, grant, &who).await),
                None => {
                    self.candidates.labels.remove(&view.principal.0);
                }
            }
        }
        frames
    }

    /// The `snapshot` of the visible pending approvals, read now. The id is the journal head read BEFORE the reads. Reloads the
    /// candidates (every grant's target) and the visible targets; writes no audit row (O6 is one row at open).
    async fn snapshot(&mut self) -> Result<Event, AdminError> {
        let head = self.state.turns.approvals().journal().head();
        let all = delegation::targets(&self.state.pool, self.caller)
            .await
            .map_err(internal)?;
        let visible = delegation::visible(&self.state.pool, self.caller, SCOPE)
            .await
            .map_err(internal)?;
        let items = self.items(&visible).await?;
        self.candidates = Candidates::of(&all);
        self.shown.high_water = head;
        Ok(sse::snapshot(
            &sse::event_id(&self.epoch, head),
            &json!({ "items": items }),
        ))
    }

    /// The opening snapshot over the targets already loaded for the open (the head was read at the subscription).
    async fn snapshot_for(&mut self, visible: &[Target]) -> Result<Event, AdminError> {
        let items = self.items(visible).await?;
        Ok(sse::snapshot(
            &sse::event_id(&self.epoch, self.shown.high_water),
            &json!({ "items": items }),
        ))
    }

    /// The snapshot items of `visible`, and the ids they hold (so a `created` event of the same approval is not sent twice).
    async fn items(&mut self, visible: &[Target]) -> Result<Vec<Value>, AdminError> {
        let principals: Vec<Uuid> = visible.iter().map(|t| t.id).collect();
        let pending = if principals.is_empty() {
            Vec::new()
        } else {
            pending_views(&self.state, &principals).await?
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
                self.shown.in_snapshot.clear();
                self.shown.high_water = self.state.turns.approvals().journal().head();
                vec![sse::snapshot(
                    &sse::event_id(&self.epoch, self.shown.high_water),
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
                return Some(Out::default());
            }
        }
        self.candidates = match delegation::targets(&self.state.pool, self.caller).await {
            Ok(targets) => Candidates::of(&targets),
            Err(_) => Candidates::default(),
        };
        Some(Out::default())
    }
}

/// `GET /v1/delegated/approval-events`: a `snapshot` of the visible pending approvals (or, with a usable `Last-Event-ID`, the approval events
/// missed that the caller may see NOW), then `approval.created` and `approval.resolved` of visible owners, with arguments only where
/// `project` allows them (`can_decide`). Ids are the approval journal's (`admin::sse`).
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
    // Subscribe before reading anything, so nothing emitted in between is missed.
    let (rx, head) = state.turns.approvals().journal().subscribe();
    let epoch = state.turns.approvals().journal().epoch().to_string();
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
        epoch: epoch.clone(),
        candidates: Candidates::of(&all),
        shown: Reflected {
            in_snapshot: HashSet::new(),
            high_water: head,
        },
    };
    let start = sse::decide(&headers, &epoch, |after| {
        state.turns.approvals().journal().replay_after(after)
    });
    let first = match start {
        Start::Replay(events, _) if feed.too_much_to_replay(&events) => {
            vec![
                sse::reset(sse::ResetReason::Expired),
                feed.snapshot_for(&visible).await?,
            ]
        }
        Start::Replay(events, after) => {
            feed.shown.high_water = events.last().map_or(after, |e| e.seq);
            feed.replay(&events).await
        }
        Start::Reset(reason) => vec![sse::reset(reason), feed.snapshot_for(&visible).await?],
        Start::Fresh => vec![feed.snapshot_for(&visible).await?],
    };
    Ok(Sse::new(sse::drive(
        rx,
        feed,
        first,
        permit,
        Timing::keepalive(state.approval_keepalive),
    ))
    .into_response())
}

/// The declarations of these routes (the delegate's view of an approval).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::components::APPROVAL_STATUSES;
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/v1/delegated/approvals", "The granted users' approvals (`approvals_read`); a delegate who may decide sees the arguments of a pending one.", "delegated")
            .query("user", string(), "Only this granted user.")
            .query("status", enum_of(APPROVAL_STATUSES), "Only approvals in this state.")
            .paged()
            .ok(200, page(r("DelegatedApproval")))
            .errors(&["session_required"]),
        doc("GET", "/v1/delegated/approvals/:id", "One granted approval.", "delegated").ok(200, r("DelegatedApproval")).errors(&["session_required"]),
        doc("POST", "/v1/delegated/approvals/:id/decision", "Decide a granted user's pending approval (`approvals_decide`).", "delegated")
            .body(obj(vec![("decision", enum_of(&["approve", "deny"])), ("arguments_sha256", string())]))
            .ok(200, r("DelegatedApproval"))
            .ok(202, r("DelegatedApproval"))
            .errors(&["session_required", "tool_grant_required", "invalid_decision", "arguments_mismatch", "not_pending"]),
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
                "parked",
                "rationale",
                "reasons",
                "resolution",
                "rewritten_by",
                "source",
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
}
