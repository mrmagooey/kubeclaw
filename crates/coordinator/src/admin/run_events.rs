//! Following a run, and the pending approval of a run the caller started (docs/specs/2026-12-06-v2-api-consistency.md O10, finding F-04):
//!
//! - `GET /v1/agent-runs/:id/events` and `GET /v1/tool-calls/:id/events`: an SSE stream of one run on the protocol of `admin::sse`.
//!   `snapshot` (the run object, as `GET` shows it), then `run.updated` (the run object) whenever the observed status or pending approval
//!   changes, `approval.created` / `approval.resolved` when the run parks on or leaves an approval, and a final `run.updated` whose
//!   `terminal` is true followed by a normal close (a run that is already terminal at open gets `snapshot` and that final `run.updated`).
//!   A run that disappears (its conversation was erased) sends `run.deleted {"id"}` and closes.
//! - `GET /v1/agent-runs/:id/approval` and `GET /v1/tool-calls/:id/approval`: the approval a parked run waits on.
//!
//! Visibility is that of `GET /v1/agent-runs/:id`: the owner's session and the owner's API keys, a tool-scoped key only for tool calls; another
//! user's run id is the same `404` as a missing one. No new permission.
//!
//! The approval projection (O10), by credential:
//! - the owner's SESSION, an API key with the `approvals` flag, and the API key that STARTED the run (`agent_run.api_key_id`, plain,
//!   approvals-capable or tool-scoped): the owner projection, `GET /v1/approvals/:id`'s object WITH `arguments` and `arguments_sha256`. Arguments
//!   delivered to a key are audited once per (key, approval) first (`insert_key_argument_read`); if the row cannot be written they are not
//!   delivered.
//! - any other key of the user: `404` on the routes, and on the stream the object WITHOUT `arguments` and `arguments_sha256` (the operator
//!   projection: tool, reasons, state, times).
//!
//! A key without the `approvals` flag never decides: the decision routes are not touched here (D17 of the structured-approvals spec).
//!
//! How a run is observed: a run's status exists only in the database (no in-process notification path exists for it; the long-poll re-reads
//! the row too), so the stream task re-reads the row every [`POLL`], and at once when the approvals journal announces an approval of this
//! run. It reports observed states, not every transition: a run that parks and resumes within one interval shows neither.

#![allow(clippy::result_large_err)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::agent_run::{self, ApiRun};
use kubeclaw_store::approval_request;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::agent_run_api::{self as runs, Kind};
use super::approval_api::{owner_object, row_view, to_json};
use super::error::AdminError;
use super::sse::{self, Feed, Out, Sequenced, Start, Timing};
use super::strict::{AdminPath, NoParams, StrictQuery};
use super::{authenticated_principal_with_kind, AdminState, Credential};
use crate::turn::approval::ApprovalEvent;

/// How often a run event stream re-reads its run.
pub(crate) const POLL: Duration = Duration::from_millis(500);

const RUNS: Access = Access::Authenticated {
    handler_enforced: Some("session or API key; own API runs only"),
};

const TOOL_CALLS: Access = Access::Authenticated {
    handler_enforced: Some("session or API key (a tool-scoped key too); own tool calls only"),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/agent-runs/:id/approval", run_approval_route, RUNS)
        .get(
            "/v1/tool-calls/:id/approval",
            call_approval_route,
            TOOL_CALLS,
        )
}

/// The event stream routes, merged outside the request timeout.
pub(crate) fn stream_routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/agent-runs/:id/events", run_events_route, RUNS)
        .get("/v1/tool-calls/:id/events", call_events_route, TOOL_CALLS)
}

/// What the credential may see of the run's approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Projection {
    /// The owner projection, with `arguments` and `arguments_sha256`.
    Owner,
    /// The operator projection: no `arguments`, no `arguments_sha256`.
    Redacted,
}

/// The projection of `run`'s approval for `credential` (see the module docs).
fn projection(credential: &Credential, run: &ApiRun) -> Projection {
    match credential {
        Credential::Session => Projection::Owner,
        Credential::ApiKey {
            approvals: true, ..
        } => Projection::Owner,
        Credential::ApiKey { key_id, .. } if run.row.api_key_id == Some(*key_id) => {
            Projection::Owner
        }
        Credential::ApiKey { .. } => Projection::Redacted,
    }
}

fn no_pending_approval() -> AdminError {
    AdminError::not_found("the run is not waiting on an approval")
}

/// The approval object of `approval` for the caller: the owner projection (after the key's argument-delivery audit row, when the credential is
/// a key; `Err` when that row cannot be written), or the redacted one. `None` when the approval is not readable as the owner.
async fn approval_for(
    state: &AdminState,
    owner: PrincipalId,
    credential: &Credential,
    run: &ApiRun,
    approval: Uuid,
) -> Result<Option<Value>, AdminError> {
    let Some(mut object) = owner_object(state, owner, approval).await? else {
        return Ok(None);
    };
    if projection(credential, run) == Projection::Owner {
        if let Credential::ApiKey { key_id, .. } = credential {
            if object.get("arguments").is_some() {
                kubeclaw_store::audit::insert_key_argument_read(
                    &state.pool,
                    owner.0,
                    *key_id,
                    approval,
                )
                .await
                .map_err(runs::internal)?;
            }
        }
        return Ok(Some(object));
    }
    redact(&mut object);
    Ok(Some(object))
}

/// The operator projection of an approval object.
fn redact(object: &mut Value) {
    if let Some(map) = object.as_object_mut() {
        map.remove("arguments");
        map.remove("arguments_sha256");
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/{agent-runs,tool-calls}/:id/approval

async fn run_approval_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    _: StrictQuery<NoParams>,
) -> Response {
    runs::finish(approval(&state, &authed, &id, Kind::Run).await)
}

async fn call_approval_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    _: StrictQuery<NoParams>,
) -> Response {
    runs::finish(approval(&state, &authed, &id, Kind::ToolCall).await)
}

/// The approval a parked run waits on, as the caller may see it: `404` for a run of another user, a run that is not parked, and (O10) a
/// key that neither started the run nor carries the `approvals` flag.
async fn approval(
    state: &AdminState,
    authed: &Authed,
    id: &str,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = runs::caller(state, authed)?;
    let id = runs::parse_id(id, kind)?;
    let run = runs::load(state, id, principal, kind).await?;
    if projection(&authed.credential, &run) != Projection::Owner {
        return Err(no_pending_approval());
    }
    let pending = agent_run::pending_approval_id(&state.pool, run.row.id)
        .await
        .map_err(runs::internal)?;
    let object = match pending {
        Some(approval_id) => {
            approval_for(state, principal, &authed.credential, &run, approval_id).await?
        }
        None => None,
    };
    Ok(Json(object.ok_or_else(no_pending_approval)?).into_response())
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/{agent-runs,tool-calls}/:id/events

async fn run_events_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    headers: HeaderMap,
    AdminPath(id): AdminPath<String>,
    _: StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    events(&state, &authed, &headers, &id, Kind::Run).await
}

async fn call_events_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    headers: HeaderMap,
    AdminPath(id): AdminPath<String>,
    _: StrictQuery<NoParams>,
) -> Result<Response, AdminError> {
    events(&state, &authed, &headers, &id, Kind::ToolCall).await
}

/// One open run stream.
struct RunFeed {
    state: Arc<AdminState>,
    headers: HeaderMap,
    principal: PrincipalId,
    credential: Credential,
    kind: Kind,
    run_id: Uuid,
    epoch: String,
    /// Frames sent so far: the `n` of the next id `<epoch>-<n>`.
    sent: u64,
    status: String,
    /// The approval the run waits on, as last sent as `approval.created`.
    pending: Option<Uuid>,
    /// The run has ended and its final `run.updated` was sent (or is in the frames of this very look).
    done: bool,
}

impl RunFeed {
    fn id(&mut self) -> String {
        self.sent += 1;
        sse::event_id(&self.epoch, self.sent)
    }

    fn frame(&mut self, name: &str, body: &Value) -> Event {
        let id = self.id();
        sse::data(&id, name, body)
    }

    async fn load(&self) -> Result<ApiRun, AdminError> {
        runs::load(&self.state, self.run_id, self.principal, self.kind).await
    }

    async fn view(&self, run: &ApiRun) -> Result<Value, AdminError> {
        let user = runs::owner_ref(&self.state, self.principal).await;
        runs::view_of(&self.state, run, self.kind, &user).await
    }

    /// The `approval.created` frame of the approval the run waits on, as this caller may see it (the arguments only after their audit row).
    async fn created_frame(&mut self, run: &ApiRun, approval: Uuid) -> Option<Event> {
        let object = match approval_for(
            &self.state,
            self.principal,
            &self.credential,
            run,
            approval,
        )
        .await
        {
            Ok(o) => o?,
            // The audit row could not be written: deliver the approval without its arguments.
            Err(_) => {
                let mut o = owner_object(&self.state, self.principal, approval)
                    .await
                    .ok()
                    .flatten()?;
                redact(&mut o);
                o
            }
        };
        Some(self.frame("approval.created", &object))
    }

    /// The `approval.resolved` frame of an approval the run no longer waits on: its stored object, never with arguments.
    async fn resolved_frame(&mut self, approval: Uuid) -> Option<Event> {
        let row = approval_request::get(&self.state.pool, approval)
            .await
            .ok()
            .flatten()?;
        if row.principal != self.principal.0 {
            return None;
        }
        let mut object = to_json(&row_view(&self.state, &row).await);
        redact(&mut object);
        Some(self.frame("approval.resolved", &object))
    }

    /// The frames that open (or, after a lag, re-open) the stream: the snapshot, the approval the run waits on, and for a finished run the
    /// final `run.updated`.
    async fn opening(&mut self) -> Result<Out, AdminError> {
        let run = self.load().await?;
        let view = self.view(&run).await?;
        self.status = run.row.status.clone();
        self.pending = self.pending_of(&run).await;
        let mut frames = vec![{
            let id = self.id();
            sse::snapshot(&id, &view)
        }];
        if let Some(approval) = self.pending {
            frames.extend(self.created_frame(&run, approval).await);
        }
        self.done = runs::is_terminal(&run.row);
        if self.done {
            frames.push(self.frame("run.updated", &view));
        }
        Ok(Out {
            frames,
            end: self.done,
        })
    }

    async fn pending_of(&self, run: &ApiRun) -> Option<Uuid> {
        if run.row.status() != Some(kubeclaw_store::agent_run::RunStatus::Waiting) {
            return None;
        }
        agent_run::pending_approval_id(&self.state.pool, run.row.id)
            .await
            .ok()
            .flatten()
    }

    /// Reads the run and says what changed since the last look.
    async fn observe(&mut self) -> Out {
        if self.done {
            return Out::ended(Vec::new());
        }
        let run = match self.load().await {
            Ok(run) => run,
            Err(e) if e.status == axum::http::StatusCode::NOT_FOUND => {
                return Out::ended(vec![
                    self.frame("run.deleted", &json!({ "id": self.run_id }))
                ]);
            }
            Err(e) => {
                tracing::warn!(code = %e.code, "run event stream could not read its run; trying again");
                return Out::default();
            }
        };
        let pending = self.pending_of(&run).await;
        if run.row.status == self.status && pending == self.pending {
            return Out::default();
        }
        // Rendered before anything is recorded, so a failed read is retried at the next look and reports the whole change.
        let Ok(view) = self.view(&run).await else {
            tracing::warn!("run event stream could not render its run; trying again");
            return Out::default();
        };
        let prior = std::mem::replace(&mut self.pending, pending);
        self.status = run.row.status.clone();
        let mut frames = Vec::new();
        if let Some(gone) = prior.filter(|p| Some(*p) != pending) {
            frames.extend(self.resolved_frame(gone).await);
        }
        frames.push(self.frame("run.updated", &view));
        if let Some(approval) = pending.filter(|p| Some(*p) != prior) {
            frames.extend(self.created_frame(&run, approval).await);
        }
        self.done = runs::is_terminal(&run.row);
        Out {
            frames,
            end: self.done,
        }
    }
}

type Item = Arc<Sequenced<ApprovalEvent>>;

#[async_trait]
impl Feed<Item> for RunFeed {
    /// An approval event of this run: look at the row now instead of waiting for the next poll.
    async fn on_item(&mut self, ev: Item) -> Out {
        let (ApprovalEvent::Created(v) | ApprovalEvent::Resolved(v)) = &ev.item;
        if v.agent_run.as_ref().is_some_and(|r| r.id == self.run_id) {
            return self.observe().await;
        }
        Out::default()
    }

    /// After a lag: the snapshot of the run as it is now (a run stream keeps no history to replay).
    async fn resync(&mut self) -> Vec<Event> {
        match self.opening().await {
            Ok(out) => out.frames,
            Err(_) => Vec::new(),
        }
    }

    async fn on_keepalive(&mut self) -> Option<Out> {
        match authenticated_principal_with_kind(&self.state, &self.headers).await {
            Err(e) if matches!(e.status.as_u16(), 401 | 403) => None,
            Ok((principal, _)) if principal != self.principal => None,
            _ => Some(Out::default()),
        }
    }

    async fn on_poll(&mut self) -> Out {
        self.observe().await
    }
}

/// Opens the stream: 401/404 as for the run's `GET`, then the cap (`429`), then `snapshot`. A `Last-Event-ID` is always a `reset`: ids of a
/// run stream count the frames of one connection and nothing is kept for replay.
async fn events(
    state: &Arc<AdminState>,
    authed: &Authed,
    headers: &HeaderMap,
    id: &str,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = runs::caller(state, authed)?;
    let run_id = runs::parse_id(id, kind)?;
    // Subscribe before reading the run, so an approval announced in between is not missed (it would only be seen at the next poll).
    let (rx, _) = state.turns.approvals().journal().subscribe();
    runs::load(state, run_id, principal, kind).await?;
    let permit = state
        .run_streams
        .acquire(principal)
        .ok_or_else(|| sse::too_many_streams("run"))?;
    let epoch = state.turns.approvals().journal().epoch().to_string();
    let mut feed = RunFeed {
        state: state.clone(),
        headers: headers.clone(),
        principal,
        credential: authed.credential,
        kind,
        run_id,
        epoch: epoch.clone(),
        sent: 0,
        status: String::new(),
        pending: None,
        done: false,
    };
    let start = sse::decide(headers, &epoch, |_| Err::<(), _>(sse::ReplayErr::TooOld));
    let mut first = Vec::new();
    if let Start::Reset(reason) = start {
        first.push(sse::reset(reason));
    }
    let opened = feed.opening().await?;
    first.extend(opened.frames);
    let timing = Timing {
        keepalive: state.approval_keepalive,
        poll: Some(state.run_event_poll),
    };
    if opened.end {
        // Already terminal: the frames, then a normal close.
        let frames: Vec<_> = first
            .into_iter()
            .map(Ok::<_, std::convert::Infallible>)
            .collect();
        drop(permit);
        return Ok(Sse::new(futures::stream::iter(frames)).into_response());
    }
    Ok(Sse::new(sse::drive(rx, feed, first, permit, timing)).into_response())
}
