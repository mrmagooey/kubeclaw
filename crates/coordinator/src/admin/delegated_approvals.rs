//! Delegated reads of approvals (docs/specs/2026-12-05-v2-delegated-access.md D4, D6, D13): `GET /v1/delegated/approvals`,
//! `GET /v1/delegated/approvals/:id` and the `GET /v1/delegated/approvals/events` stream, scope `approvals_read` (a grant with
//! `approvals_decide` covers it).
//!
//! - Login session only; every answer comes through `crate::delegation`. An id whose STORED owner is not a target the caller can see for
//!   the scope answers the same 404 as a missing id; `?user=` unknown or not visible is `delegation::user_not_found`.
//! - The object is the operator's approval view (tool, reasons, rationale, conversation ref, turn id, agent run with its API key) with
//!   `arguments_sha256` removed and never any `arguments`, plus `user` (`{id, username, integration}`) and `can_decide: false` (cycle 3
//!   computes it). Foreground (registry) and parked (stored) approvals both appear, as on the owner route.
//! - The stream delivers `approval.created` and `approval.resolved` of visible owners. The grant is re-read before EACH event and at each
//!   keepalive (the keepalive also re-checks the session and reloads the candidate owners); an owner that is no longer visible gets
//!   nothing. A grant created while the stream is open starts delivering at the next keepalive.

#![allow(clippy::result_large_err)]

use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::approval_request::{self, ParkedApproval};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

use super::access::{AdminRoutes, Authed};
use super::approval_api::{
    check_state, internal, merged, not_found, parse_id, pending_page, row_view, to_json,
    StreamPermit,
};
use super::delegated_api::DELEGATED;
use super::delegated_stream::{session_check, sse_event, too_many_streams, Candidates};
use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, AdminQuery, Page, PageQuery};
use super::AdminState;
use crate::delegation::{self, require_session, Target};
use crate::turn::approval::{ApprovalEvent, ApprovalView};

const SCOPE: Scope = Scope::ApprovalsRead;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/delegated/approvals", list_route, DELEGATED)
        .get("/v1/delegated/approvals/:id", get_route, DELEGATED)
}

/// The event stream route, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/delegated/approvals/events", events_route, DELEGATED)
}

/// The delegated object: the operator view without `arguments_sha256`, with the owner's label and `can_decide`.
pub(crate) fn delegated_json(view: &ApprovalView, label: &Value) -> Value {
    let mut v = to_json(view);
    if let Some(o) = v.as_object_mut() {
        o.remove("arguments_sha256");
    }
    v["user"] = label.clone();
    v["can_decide"] = json!(false);
    v
}

/// The label of `owner` among `labels`, `null` when it is not a target.
fn label_of(labels: &HashMap<Uuid, Value>, owner: Uuid) -> &Value {
    labels.get(&owner).unwrap_or(&Value::Null)
}

#[derive(Deserialize)]
struct ListQuery {
    user: Option<String>,
    state: Option<String>,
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

/// `GET /v1/delegated/approvals[?user=&state=&limit=&cursor=]`: newest first, of one visible target or of all of them.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminQuery(q): AdminQuery<ListQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let caller = require_session(&authed)?;
    check_state(q.state.as_deref())?;
    let page = page.resolve()?;
    let after = parse_ts_id(&page.after)?;
    let targets = delegation::resolve_user(&state.pool, caller, SCOPE, q.user.as_deref())
        .await?
        .into_targets();
    let labels = delegation::labels(&targets);
    let principals: Vec<Uuid> = targets.iter().map(|t| t.id).collect();
    if principals.is_empty() {
        return Ok(Json(Page {
            items: Vec::new(),
            next_cursor: None,
        }));
    }
    if q.state.as_deref() == Some("pending") {
        let views = pending_views(&state, &principals).await?;
        let page = pending_page(views, after, page.limit);
        return Ok(Json(
            page.map(|v| delegated_json(&v, label_of(&labels, v.principal.0))),
        ));
    }
    let rows = approval_request::list_page_for(
        &state.pool,
        &principals,
        q.state.as_deref(),
        after,
        page.limit + 1,
    )
    .await
    .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let mut items = Vec::with_capacity(page.items.len());
    for r in &page.items {
        items.push(delegated_json(
            &row_view(&state, r).await,
            label_of(&labels, r.principal),
        ));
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
) -> Result<Target, AdminError> {
    match delegation::can(&state.pool, caller, SCOPE, owner)
        .await
        .map_err(internal)?
    {
        Some(g) => Ok(Target::from_grant(&g)),
        None => Err(not_found()),
    }
}

/// `GET /v1/delegated/approvals/:id`: the object when its stored owner is visible, never its arguments.
async fn get_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    Path(id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let caller = require_session(&authed)?;
    let id = parse_id(&id)?;
    if let Some((view, _canonical)) = state.turns.approvals().get(id) {
        let target = visible_owner(&state, caller, view.principal.0).await?;
        return Ok(Json(delegated_json(&view, &target.label())));
    }
    let row = approval_request::get(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)?;
    let target = visible_owner(&state, caller, row.principal).await?;
    Ok(Json(delegated_json(
        &row_view(&state, &row).await,
        &target.label(),
    )))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/delegated/approvals/events

/// The state of one open stream: who is reading, which owners are worth a grant check, and what the snapshot already showed.
struct Feed {
    state: Arc<AdminState>,
    caller: PrincipalId,
    candidates: Candidates,
    in_snapshot: HashSet<Uuid>,
}

impl Feed {
    /// The frame for `ev` when its owner is still visible (the grant is read now), else nothing.
    async fn on_event(&mut self, ev: ApprovalEvent) -> Option<Event> {
        let (name, view) = match ev {
            ApprovalEvent::Created(v) => ("approval.created", v),
            ApprovalEvent::Resolved(v) => ("approval.resolved", v),
        };
        let owner = view.principal.0;
        if !self.candidates.knows(owner) {
            return None;
        }
        if name == "approval.created" && self.in_snapshot.contains(&view.id) {
            return None;
        }
        // A failed lookup delivers nothing (fail closed).
        let grant = delegation::can(&self.state.pool, self.caller, SCOPE, owner)
            .await
            .ok()
            .flatten();
        let Some(grant) = grant else {
            self.candidates.labels.remove(&owner);
            return None;
        };
        Some(sse_event(
            name,
            &delegated_json(&view, &Target::from_grant(&grant).label()),
        ))
    }

    /// Re-checks the session and reloads the candidates; `false` ends the stream. Fails closed: when the session check errors
    /// transiently or the reload fails, the stream stays open with NO candidates until a reload succeeds.
    async fn on_keepalive(&mut self, headers: &HeaderMap) -> bool {
        match session_check(&self.state, headers).await {
            Ok(_) => {}
            Err(e) if matches!(e.status.as_u16(), 401 | 403) => return false,
            Err(_) => {
                self.candidates = Candidates::default();
                return true;
            }
        }
        self.candidates = match delegation::targets(&self.state.pool, self.caller).await {
            Ok(targets) => Candidates::of(&targets),
            Err(_) => Candidates::default(),
        };
        true
    }
}

/// `GET /v1/delegated/approvals/events`: a `snapshot` of the visible pending approvals, then `approval.created` and `approval.resolved`
/// of visible owners, none with arguments. Ends when the session fails, and on broadcast lag after a `reset`.
async fn events_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    authed: Authed,
) -> Result<Response, AdminError> {
    let caller = require_session(&authed)?;
    let permit = state
        .approval_streams
        .acquire(caller)
        .ok_or_else(|| too_many_streams("approval"))?;
    // Subscribe before reading the snapshot, so nothing created in between is missed.
    let events = state.turns.approvals().subscribe();
    let all = delegation::targets(&state.pool, caller)
        .await
        .map_err(internal)?;
    let visible = delegation::visible(&state.pool, caller, SCOPE)
        .await
        .map_err(internal)?;
    let principals: Vec<Uuid> = visible.iter().map(|t| t.id).collect();
    let snapshot = if principals.is_empty() {
        Vec::new()
    } else {
        pending_views(&state, &principals).await?
    };
    let labels = delegation::labels(&visible);
    let items: Vec<Value> = snapshot
        .iter()
        .map(|v| delegated_json(v, label_of(&labels, v.principal.0)))
        .collect();
    let feed = Feed {
        in_snapshot: snapshot.iter().map(|v| v.id).collect(),
        // Every grant's target is a candidate; the per-event `can(SCOPE)` narrows to the scope.
        candidates: Candidates::of(&all),
        state: state.clone(),
        caller,
    };
    Ok(Sse::new(stream(feed, events, items, headers, permit)).into_response())
}

fn stream(
    mut feed: Feed,
    mut events: tokio::sync::broadcast::Receiver<ApprovalEvent>,
    items: Vec<Value>,
    headers: HeaderMap,
    permit: StreamPermit,
) -> impl futures::Stream<Item = Result<Event, Infallible>> {
    let keepalive = feed.state.approval_keepalive;
    async_stream::stream! {
        let _permit = permit;
        yield Ok(sse_event("snapshot", &json!({ "items": items })));
        let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + keepalive, keepalive);
        loop {
            tokio::select! {
                ev = events.recv() => match ev {
                    Ok(ev) => if let Some(frame) = feed.on_event(ev).await { yield Ok(frame) },
                    Err(RecvError::Lagged(_)) => {
                        yield Ok(sse_event("reset", &json!({})));
                        break;
                    }
                    Err(RecvError::Closed) => break,
                },
                _ = tick.tick() => {
                    if !feed.on_keepalive(&headers).await { break; }
                    yield Ok(Event::default().comment("keepalive"));
                }
            }
        }
    }
}
