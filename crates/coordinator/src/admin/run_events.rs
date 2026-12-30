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
//! The approval view (O10), by credential:
//! - the owner's SESSION, an API key with the `approvals` flag, and the API key that STARTED the run (`agent_run.api_key_id`, plain,
//!   approvals-capable or tool-scoped): `GET /v1/approvals/:id`'s object WITH `arguments` and `arguments_sha256`. Arguments delivered to a key
//!   are audited once per (key, approval) first (`insert_key_argument_read`); if the row cannot be written, or the credential cannot be
//!   re-validated right then, no approval frame is built at all (it is retried at the next poll): arguments never go to a credential that
//!   was not checked just before.
//! - any other key of the user: `404` on the routes and NO approval frame on the stream (only `snapshot` and `run.updated`, whose run object
//!   shows `status: waiting` and `pending_approval_id` as the plain `GET` does).
//!
//! A key without the `approvals` flag never decides: the decision routes are not touched here (D17 of the structured-approvals spec).
//!
//! How a run is observed: a run's status exists only in the database (no in-process notification path exists for it; the long-poll re-reads
//! the row too), so the stream task re-reads the row every [`POLL`], and at once when an approval signal arrives on the bus (any replica's decision). It reports observed states, not every transition: a run that parks and resumes within one interval shows neither.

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
use super::approval_stream::ApprovalWake;
use super::error::AdminError;
use super::sse::{self, Feed, Out, Timing};
use super::strict::{AdminPath, NoParams, StrictQuery};
use super::{authenticated_principal_with_kind, AdminState, Credential};

/// Run stream ids are `run-<process epoch>-<n>`: a distinct namespace, so an id of a run stream is no position on `/v1/approval-events`.
const EPOCH_PREFIX: &str = "run-";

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

/// Whether `credential` may read the approval of `run` (with arguments): the session, a key with the `approvals` flag, and the key that
/// started the run. Any other key reads none (O10).
fn reads_approval(credential: &Credential, run: &ApiRun) -> bool {
    match credential {
        Credential::Session => true,
        Credential::ApiKey {
            approvals: true, ..
        } => true,
        Credential::ApiKey { key_id, .. } => run.row.api_key_id == Some(*key_id),
    }
}

fn no_pending_approval() -> AdminError {
    AdminError::not_found("the run is not waiting on an approval")
}

/// The approval object of `approval` for a caller that `reads_approval`: with arguments, after the key's argument-delivery audit row when the
/// credential is a key (`Err` when that row cannot be written: no arguments are then delivered). `None` when the approval is not the owner's.
#[allow(clippy::result_large_err)]
async fn approval_for(
    state: &AdminState,
    owner: PrincipalId,
    credential: &Credential,
    approval: Uuid,
) -> Result<Option<Value>, AdminError> {
    let Some(object) = owner_object(state, owner, approval).await? else {
        return Ok(None);
    };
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
    Ok(Some(object))
}

/// An approval object without its arguments.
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
    if !reads_approval(&authed.credential, &run) {
        return Err(no_pending_approval());
    }
    let pending = agent_run::pending_approval_id(&state.pool, run.row.id)
        .await
        .map_err(runs::internal)?;
    let object = match pending {
        Some(approval_id) => {
            approval_for(state, principal, &authed.credential, approval_id).await?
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

/// What the credential check found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cred {
    Valid,
    /// 401/403, or another principal: the credential ended.
    Ended,
    /// The check itself failed (a transient error): nothing is known.
    Unsure,
}

/// The outcome of building an `approval.created` frame.
enum Built {
    Frame(Event),
    /// Not built now (the credential could not be checked, the audit row could not be written, the approval is not readable): the caller
    /// tries again at the next poll. Fail closed: no arguments leave without a fresh check and a written audit row.
    Later,
    /// The credential ended: `session_expired`.
    Ended,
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
    /// The status and pending approval the last `snapshot` / `run.updated` showed.
    status: String,
    pending: Option<Uuid>,
    /// The approval whose `approval.created` was sent (it is announced after the `run.updated` that shows it, and retried until built).
    announced: Option<Uuid>,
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

    #[allow(clippy::result_large_err)]
    async fn load(&self) -> Result<ApiRun, AdminError> {
        runs::load(&self.state, self.run_id, self.principal, self.kind).await
    }

    #[allow(clippy::result_large_err)]
    async fn view(&self, run: &ApiRun) -> Result<Value, AdminError> {
        let user = runs::owner_ref(&self.state, self.principal).await;
        runs::view_of(&self.state, run, self.kind, &user).await
    }

    /// The same check the keepalive makes: is this still the credential, for the same principal.
    async fn credential(&self) -> Cred {
        match authenticated_principal_with_kind(&self.state, &self.headers).await {
            Err(e) if matches!(e.status.as_u16(), 401 | 403) => Cred::Ended,
            Ok((principal, _)) if principal != self.principal => Cred::Ended,
            Ok(_) => Cred::Valid,
            Err(_) => Cred::Unsure,
        }
    }

    /// The `approval.created` frame of the approval the run waits on, for a caller that `reads_approval`. The credential is re-validated first.
    async fn created_frame(&mut self, approval: Uuid) -> Built {
        match self.credential().await {
            Cred::Ended => return Built::Ended,
            Cred::Unsure => return Built::Later,
            Cred::Valid => {}
        }
        match approval_for(&self.state, self.principal, &self.credential, approval).await {
            // No arguments: the approval is no longer the pending, unexpired parked call of a waiting run (the run moved on after this
            // look read it, or the approval expired). It is not announced: an `approval.created` without the arguments the API
            // documents for this caller would be a stale, incomplete frame (and, once marked announced, never sent again). The next look
            // reports what changed.
            Ok(Some(object)) if object.get("arguments").is_none() => Built::Later,
            Ok(Some(object)) => Built::Frame(self.frame("approval.created", &object)),
            Ok(None) => Built::Later,
            Err(e) => {
                tracing::warn!(code = %e.code, "run event stream could not build its approval frame; trying again");
                Built::Later
            }
        }
    }

    /// Announces the approval the run waits on when it has not been, and the caller may read it. True when the stream must end.
    async fn announce(&mut self, run: &ApiRun, frames: &mut Vec<Event>) -> bool {
        let Some(approval) = self.pending.filter(|p| Some(*p) != self.announced) else {
            return false;
        };
        if !reads_approval(&self.credential, run) {
            return false;
        }
        match self.created_frame(approval).await {
            Built::Frame(f) => {
                frames.push(f);
                self.announced = Some(approval);
            }
            Built::Later => {}
            Built::Ended => {
                frames.push(sse::session_expired());
                return true;
            }
        }
        false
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
        let mut object = to_json(&row_view(&row, chrono::Utc::now()));
        redact(&mut object);
        Some(self.frame("approval.resolved", &object))
    }

    /// The frames that open the stream: the snapshot, the approval the run waits on (when the caller may read it), and for a finished run the
    /// final `run.updated`.
    #[allow(clippy::result_large_err)]
    async fn opening(&mut self) -> Result<Out, AdminError> {
        let run = self.load().await?;
        let view = self.view(&run).await?;
        self.status = run.row.status.clone();
        self.pending = self.pending_of(&run).await.map_err(runs::internal)?;
        let mut frames = vec![{
            let id = self.id();
            sse::snapshot(&id, &view)
        }];
        let mut end = self.announce(&run, &mut frames).await;
        self.done = runs::is_terminal(&run.row);
        if self.done {
            frames.push(self.frame("run.updated", &view));
            end = true;
        }
        Ok(Out { frames, end })
    }

    /// The approval the run waits on. An error is an error, not "none": a stream that took a failed read for "no approval" would announce a
    /// resolution that did not happen.
    async fn pending_of(&self, run: &ApiRun) -> anyhow::Result<Option<Uuid>> {
        if run.row.status() != Some(kubeclaw_store::agent_run::RunStatus::Waiting) {
            return Ok(None);
        }
        agent_run::pending_approval_id(&self.state.pool, run.row.id).await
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
        let Ok(pending) = self.pending_of(&run).await else {
            tracing::warn!("run event stream could not read its pending approval; trying again");
            return Out::default();
        };
        let mut frames = Vec::new();
        if run.row.status != self.status || pending != self.pending {
            // Rendered before anything is recorded, so a failed read is retried at the next look and reports the whole change.
            let Ok(view) = self.view(&run).await else {
                tracing::warn!("run event stream could not render its run; trying again");
                return Out::default();
            };
            if let Some(gone) = self.announced.filter(|a| Some(*a) != pending) {
                self.announced = None;
                frames.extend(self.resolved_frame(gone).await);
            }
            self.status = run.row.status.clone();
            self.pending = pending;
            frames.push(self.frame("run.updated", &view));
            self.done = runs::is_terminal(&run.row);
        }
        let end = self.announce(&run, &mut frames).await;
        Out {
            frames,
            end: end || self.done,
        }
    }
}

#[async_trait]
impl Feed<()> for RunFeed {
    /// An approval signal (any replica's decision, or a resync): look at the row now instead of waiting for the next poll.
    async fn on_item(&mut self, _wake: ()) -> Out {
        self.observe().await
    }

    /// The wake source never lags; look at the row now (it is the state that matters, and a run stream keeps no history to replay).
    async fn on_lag(&mut self) -> Out {
        self.observe().await
    }

    async fn on_keepalive(&mut self) -> Option<Out> {
        (self.credential().await != Cred::Ended).then(Out::default)
    }

    async fn on_poll(&mut self) -> Out {
        self.observe().await
    }
}

/// How a run stream starts: `Last-Event-ID` is always a `reset` (nothing is kept for replay); the reason says what the id was.
fn start_of(headers: &HeaderMap, epoch: &str) -> Option<sse::ResetReason> {
    use sse::{LastId, ResetReason};
    match sse::last_event_id(headers) {
        LastId::Absent => None,
        LastId::Malformed => Some(ResetReason::UnknownId),
        // An id of this process's run streams: it names a frame of a connection that is gone.
        LastId::At { epoch: e, .. } if e == epoch => Some(ResetReason::Expired),
        // An id of another process's run streams.
        LastId::At { epoch: e, .. } if e.starts_with(EPOCH_PREFIX) => Some(ResetReason::Restart),
        // Not a run stream id at all (an approvals or activity stream's, say).
        LastId::At { .. } => Some(ResetReason::UnknownId),
    }
}

/// Opens the stream: 401/404 as for the run's `GET`, then the cap (`429`), then `snapshot`. A `Last-Event-ID` is always a `reset`: ids of a
/// run stream count the frames of one connection and nothing is kept for replay.
#[allow(clippy::result_large_err)]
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
    let wake = ApprovalWake::open(&state.signal_bus, state.signal_poll);
    runs::load(state, run_id, principal, kind).await?;
    let permit = state
        .run_streams
        .acquire(principal)
        .ok_or_else(|| sse::too_many_streams("run"))?;
    let epoch = format!("{EPOCH_PREFIX}{}", state.run_epoch);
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
        announced: None,
        done: false,
    };
    let mut first = Vec::new();
    if let Some(reason) = start_of(headers, &epoch) {
        first.push(sse::reset(reason));
    }
    let opened = feed.opening().await?;
    first.extend(opened.frames);
    let timing = Timing {
        poll: Some(state.run_event_poll),
        ..Timing::keepalive(state.approval_keepalive)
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
    Ok(Sse::new(sse::drive(wake, feed, first, permit, timing)).into_response())
}

/// The declarations of the run-approval and run-event routes of both kinds.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    // The approval frame of a run stream: with `arguments` and the digest for the credential that may read them, else redacted (no digest).
    let approval_frame = || one_of(vec![r("ApprovalDetail"), r("ApprovalRedacted")]);
    let approval = |path: &'static str, what: &'static str| {
        doc("GET", path, what, "runs").ok(200, r("ApprovalDetail"))
    };
    let events = |path: &'static str, what: &'static str, run: &str| {
        doc("GET", path, what, "runs")
            .header("Last-Event-ID", string(), "Resume after this event id.")
            .sse(
                r(run),
                vec![
                    ("run.updated", r(run)),
                    ("run.deleted", obj(vec![("id", uuid())])),
                    ("approval.created", approval_frame()),
                    ("approval.resolved", approval_frame()),
                ],
            )
            .errors(&["too_many_streams"])
    };
    vec![
        approval("/v1/agent-runs/:id/approval", "The approval a parked agent run waits on (with its arguments, for a credential allowed to read them)."),
        approval("/v1/tool-calls/:id/approval", "The approval a parked tool call waits on (with its arguments, for a credential allowed to read them)."),
        events("/v1/agent-runs/:id/events", "Server-sent events of one agent run.", "AgentRun"),
        events("/v1/tool-calls/:id/events", "Server-sent events of one tool call.", "ToolCall"),
    ]
}
