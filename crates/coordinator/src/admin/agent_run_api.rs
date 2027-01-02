//! The external agent-run API on the admin listener (docs/specs/2026-12-02-v2-agent-run-api.md section 9): an authenticated user starts a
//! background subagent run, lists, reads (with a bounded long-poll), cancels and deletes their OWN runs.
//!
//! - `POST /v1/agent-runs`, `GET /v1/agent-runs`, `GET /v1/agent-runs/:id[?wait=0..25]`, `POST /v1/agent-runs/:id/cancel`,
//!   `DELETE /v1/agent-runs/:id`.
//! - Access is `Authenticated` with the rules enforced here: the anonymous principal is refused (401), a disabled API (`KUBECLAW_AGENT_RUN_API=false`)
//!   answers a START with `404 agent_run_api_disabled` AFTER authentication while get, list, cancel and delete keep working (owners must be
//!   able to stop runs the switch stranded), and every read, cancel and delete is filtered to `kubeclaw-api` runs of the caller
//!   (a foreign id, a chat-started run and a run of another channel are one 404). Only a start needs a grant (`invoke api:agent_runs`), and
//!   that check lives in the starter (`turn::agent::api`).
//! - Every response carries `Cache-Control: no-store`.
//! - The order of checks is the spec's: 401, the gate, the `Idempotency-Key` header, the body, then the starter (503 when no live starter).

// `AdminError` is the admin surface's one error type (as in every other admin route file).
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::agent_run::{self, ApiRun, RunStatus};
use kubeclaw_store::conversation::{self, EraseBy};
use kubeclaw_store::task::{self, CancelTaskOutcome, TaskId};
use kubeclaw_store::PrincipalId;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::access::{Access, AdminRoutes, Authed};
use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, Page, PageQuery};
use super::strict::{self, parse_json_bytes, AdminPath, NoBody, NoParams};
use super::AdminState;
use crate::channel::delete::{acquire_slot, BUSY_POLL};
use crate::turn::agent::api::{
    ApiRefusal, ApiStartOutcome, ApiStartRequest, IN_PROGRESS_TEXT, KEY_USED_TEXT,
};
use crate::turn::agent::{
    run_metrics, validate_api_start, RESULT_HEADER_PREFIX, RESULT_HEADER_SUFFIX,
};
use crate::turn::control::{Canceller, SlotKey};

/// Long-polls open at once in this process.
pub const MAX_WAITERS: usize = 64;
/// Long-polls open at once for one principal.
pub const MAX_WAITERS_PER_PRINCIPAL: usize = 4;
/// The longest `wait` a read accepts, in seconds (the request timeout is 30 s).
pub const MAX_WAIT_SECONDS: u64 = 25;
/// How often a long-poll re-reads the row.
pub const POLL: Duration = Duration::from_secs(1);
/// The longest result served, in characters (the run's own report cap).
pub const RESULT_MAX_CHARS: usize = 16_000;
/// The longest `Idempotency-Key`, in characters.
pub const MAX_KEY_CHARS: usize = 128;

/// The gate's text.
const DISABLED_TEXT: &str = "the agent runs API is disabled";

/// Session or API key; own API runs only; a start needs the `api:agent_runs` invoke grant.
const AGENT_RUNS: Access = Access::Authenticated {
    handler_enforced: Some(
        "session or API key; own API runs only; a start needs invoke api:agent_runs",
    ),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .post("/v1/agent-runs", start_route, AGENT_RUNS)
        .get("/v1/agent-runs", list_route, AGENT_RUNS)
        .get("/v1/agent-runs/:id", get_route, AGENT_RUNS)
        .post("/v1/agent-runs/:id/cancel", cancel_route, AGENT_RUNS)
        .delete("/v1/agent-runs/:id", delete_route, AGENT_RUNS)
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Waiter permits

/// Counts open long-polls, in total and per principal (the `ApprovalStreams` shape).
#[derive(Clone)]
pub struct AgentRunWaiters {
    inner: Arc<WaitersInner>,
}

struct WaitersInner {
    global_cap: usize,
    per_principal_cap: usize,
    open: Mutex<(usize, HashMap<Uuid, usize>)>,
}

impl Default for AgentRunWaiters {
    fn default() -> Self {
        Self::with_caps(MAX_WAITERS, MAX_WAITERS_PER_PRINCIPAL)
    }
}

impl AgentRunWaiters {
    pub fn with_caps(global: usize, per_principal: usize) -> Self {
        Self {
            inner: Arc::new(WaitersInner {
                global_cap: global,
                per_principal_cap: per_principal,
                open: Mutex::new((0, HashMap::new())),
            }),
        }
    }

    /// A permit for one more long-poll, or `None` at either cap.
    fn acquire(&self, principal: PrincipalId) -> Option<WaiterPermit> {
        let mut open = self.inner.open.lock().unwrap_or_else(|e| e.into_inner());
        let mine = open.1.get(&principal.0).copied().unwrap_or(0);
        if open.0 >= self.inner.global_cap || mine >= self.inner.per_principal_cap {
            return None;
        }
        open.0 += 1;
        open.1.insert(principal.0, mine + 1);
        Some(WaiterPermit {
            inner: self.inner.clone(),
            principal: principal.0,
        })
    }

    /// Long-polls open now (tests).
    #[doc(hidden)]
    pub fn open(&self) -> usize {
        self.inner.open.lock().unwrap_or_else(|e| e.into_inner()).0
    }
}

/// Held by a long-poll for its whole life; dropping it frees the slot.
struct WaiterPermit {
    inner: Arc<WaitersInner>,
    principal: Uuid,
}

impl Drop for WaiterPermit {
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

// ---------------------------------------------------------------------------------------------------------------------------------
// Shared pieces

pub(crate) fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %format!("{e:#}"), "agent runs API store call failed");
    AdminError::internal()
}

/// Which of the two APIs over API-started runs a request came through. A direct tool call (docs/specs/2026-12-05-v2-tool-call-api.md) IS
/// an API run, of the reserved profile; each API serves only its own kind, so an id of one is a 404 on the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Run,
    ToolCall,
}

pub(crate) fn not_found(kind: Kind) -> AdminError {
    AdminError::not_found(match kind {
        Kind::Run => "no such agent run",
        Kind::ToolCall => "no such tool call",
    })
}

/// The full view of a run for the API it is served on.
pub(crate) async fn view_of(
    state: &AdminState,
    run: &ApiRun,
    kind: Kind,
    user: &Value,
) -> Result<Value, AdminError> {
    match kind {
        Kind::Run => run_view(state, run, user).await,
        Kind::ToolCall => Ok(super::tool_call_api::full_view(
            run,
            &run_result(state, run).await?,
            user,
        )),
    }
}

/// The caller as the `user` of the runs they read: `{id, username, integration}`. Never an error: it runs after a run was started or
/// cancelled, and a failed lookup there must not turn the success into a 401/500 (the unresolved reference is the fallback).
pub(crate) async fn owner_ref(state: &AdminState, principal: PrincipalId) -> Value {
    super::userref::after_effect(
        principal.0,
        kubeclaw_store::rbac::username_and_integration(&state.pool, principal.0).await,
    )
}

/// The caller: authenticated (the middleware did that) and not the anonymous principal (401). The enabled flag is NOT checked here: with
/// `KUBECLAW_AGENT_RUN_API=false` only a start is refused, so owners can still read, cancel and delete the runs the switch stranded.
pub(crate) fn caller(_state: &AdminState, authed: &Authed) -> Result<PrincipalId, AdminError> {
    refuse_anonymous(authed.principal)
}

/// The caller of a start: [`caller`] plus the enabled flag (404 `agent_run_api_disabled` after authentication).
pub(crate) fn start_caller(state: &AdminState, authed: &Authed) -> Result<PrincipalId, AdminError> {
    let principal = caller(state, authed)?;
    if !state.agent_run_api_enabled {
        return Err(AdminError::new(
            StatusCode::NOT_FOUND,
            "agent_run_api_disabled",
            DISABLED_TEXT,
        ));
    }
    Ok(principal)
}

/// Runs owned by the anonymous principal are never served: that principal is refused outright (401), as on `/v1/approvals`.
pub(crate) fn refuse_anonymous(principal: PrincipalId) -> Result<PrincipalId, AdminError> {
    if principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL {
        return Err(AdminError::unauthorized());
    }
    Ok(principal)
}

/// A malformed id is the same `404 not_found` as a missing one: these routes hide other users' runs behind 404, so (like
/// `/v1/approvals/:id`) the shape of an id tells nothing (programme spec, convention 4).
pub(crate) fn parse_id(id: &str, kind: Kind) -> Result<Uuid, AdminError> {
    Uuid::parse_str(id).map_err(|_| not_found(kind))
}

/// A query string parsed inside the handler (after the gate), so a malformed query never beats the 404 of a disabled API.
fn parse_query<T: DeserializeOwned>(uri: &Uri) -> Result<T, AdminError> {
    strict::parse_query_str(uri.query())
}

/// `Cache-Control: no-store` on every answer, success or error.
pub(crate) fn finish(result: Result<Response, AdminError>) -> Response {
    let mut response = result.unwrap_or_else(|e| e.into_response());
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn json_response(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

/// The `Idempotency-Key` header: absent is `None`; present it is 1 to 128 visible ASCII characters (`!` to `~`), exactly once.
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, AdminError> {
    let bad = || {
        AdminError::bad_request(
            "invalid_idempotency_key",
            "Idempotency-Key must be 1 to 128 visible ASCII characters",
        )
        .with_field("Idempotency-Key")
    };
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(bad());
    }
    let key = first.to_str().map_err(|_| bad())?;
    if !key_is_valid(key) {
        return Err(bad());
    }
    Ok(Some(key.to_string()))
}

/// An `Idempotency-Key` value: 1 to 128 visible ASCII characters (`!` to `~`). Shared with the gateway's background start.
pub(crate) fn key_is_valid(key: &str) -> bool {
    !key.is_empty() && key.len() <= MAX_KEY_CHARS && key.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

/// The request field a `validate_api_start` text is about, when it names one.
pub(crate) fn field_of(text: &str) -> Option<String> {
    if let Some(rest) = text.strip_prefix("unexpected argument `") {
        return rest.split('`').next().map(str::to_string);
    }
    [
        "profile",
        "task",
        "deadline_secs",
        "approvals",
        "attachments",
        "tool",
        "arguments",
        "max_iterations",
        "bound_task",
    ]
    .iter()
    .find(|f| text.starts_with(**f))
    .map(|f| f.to_string())
}

/// The name an "unknown field" refusal of the shared validation is about: its text is `unexpected argument `x`` (a run) or
/// `unknown field x` (a tool call).
fn unknown_name(text: &str) -> Option<String> {
    let name = match text.strip_prefix("unknown field ") {
        Some(rest) => Some(rest.to_string()),
        None => text
            .strip_prefix("unexpected argument `")
            .and_then(|r| r.split('`').next())
            .map(str::to_string),
    };
    name.map(|n| super::strict::echoable(&n))
}

/// The 400 for a start body the shared validation refused: `unknown_field` for an argument it does not take, `invalid_<field>` when the
/// text names the field it is about, else `invalid_body`.
pub(crate) fn invalid_request(text: &str) -> AdminError {
    if let Some(f) = unknown_name(text) {
        return AdminError::bad_request(
            "unknown_field",
            "the request has a field this route does not take",
        )
        .with_field(f);
    }
    match field_of(text) {
        Some(f) => AdminError::bad_request(format!("invalid_{f}"), text).with_field(f),
        None => AdminError::bad_request("invalid_body", text),
    }
}

/// The report text of a finished run's task: the framing header line dropped and at most [`RESULT_MAX_CHARS`] characters. Empty when
/// nothing is left (the caller then falls back to the preview).
pub(crate) fn report_text(raw: &str) -> String {
    let is_header =
        |l: &str| l.starts_with(RESULT_HEADER_PREFIX) && l.ends_with(RESULT_HEADER_SUFFIX);
    let body = match raw.split_once('\n') {
        Some((first, rest)) if is_header(first) => rest,
        None if is_header(raw) => "",
        _ => raw,
    };
    body.chars().take(RESULT_MAX_CHARS).collect()
}

pub(crate) use super::run_view::is_terminal;

/// The id of the API key that authenticated the request; `None` for a session.
pub(crate) fn key_id_of(authed: &Authed) -> Option<Uuid> {
    match authed.credential {
        super::Credential::ApiKey { key_id, .. } => Some(key_id),
        super::Credential::Session => None,
    }
}

/// The fields of the run view common to a list item and a full view: [`run_view::base`] plus the agent run's counters.
fn base_view(run: &ApiRun, user: &Value) -> serde_json::Map<String, Value> {
    let mut m = super::run_view::base(run, user);
    super::run_view::agent_counters(&mut m, &run.row);
    m
}

/// An item of the list (pub: the docs test derives the documented keys from it): the view without `task`, `result`, `result_source`,
/// `pending_approval_id` and `last_approval`.
pub fn list_item(run: &ApiRun, user: &Value) -> Value {
    Value::Object(base_view(run, user))
}

/// The full view `V`: a terminal run carries its result (the task's text, else the preview, else `null`/`null`).
pub(crate) async fn run_view(
    state: &AdminState,
    run: &ApiRun,
    user: &Value,
) -> Result<Value, AdminError> {
    let r = &run.row;
    let mut v = base_view(run, user);
    v.insert("task".into(), json!(r.task_text));
    let RunResult {
        text,
        source,
        pending,
        last_approval,
        job_name: _,
    } = run_result(state, run).await?;
    v.insert("pending_approval_id".into(), json!(pending));
    v.insert(
        "last_approval".into(),
        super::run_view::last_approval_json(last_approval.as_ref()),
    );
    v.insert("result".into(), json!(text));
    v.insert("result_source".into(), json!(source));
    Ok(Value::Object(v))
}

/// What a full view reads beyond the row: the pending approval of a parked run and a finished run's result.
pub(crate) struct RunResult {
    /// The task's text, else the preview, else `None`.
    pub text: Option<String>,
    /// `task` or `preview`, with `text`.
    pub source: Option<&'static str>,
    pub pending: Option<Uuid>,
    /// The run's most recent approval request that is no longer pending (`None` for a run that cannot park).
    pub last_approval: Option<kubeclaw_store::approval_request::LastApproval>,
    /// The Job name a direct tool call was registered under at dispatch (`None` for an agent run, before dispatch, and after the
    /// registration was pruned). The Job itself may not exist (its creation failed, or the runner is not Kubernetes).
    pub job_name: Option<String>,
}

async fn run_result(state: &AdminState, run: &ApiRun) -> Result<RunResult, AdminError> {
    let r = &run.row;
    let pending = if r.status() == Some(RunStatus::Waiting) {
        agent_run::pending_approval_id(&state.pool, r.id)
            .await
            .map_err(internal)?
    } else {
        None
    };
    let last_approval = if r.approval_reachable {
        kubeclaw_store::approval_request::last_decided_for_runs(&state.pool, &[r.id])
            .await
            .map_err(internal)?
            .remove(&r.id)
    } else {
        None
    };
    let job_name = if super::run_view::kind(r) == "tool_call" {
        kubeclaw_store::egress::job_of_run(&state.pool, r.id, r.principal)
            .await
            .map_err(internal)?
            .map(|(job, tool, turn)| crate::jobs::k8s::tool_job_name(&tool, &turn, job))
    } else {
        None
    };
    let (mut text, mut source) = (None, None);
    if is_terminal(r) {
        let from_task = task::api_result_text(&state.pool, r.id)
            .await
            .map_err(internal)?
            .map(|t| report_text(&t))
            .filter(|t| !t.is_empty());
        if let Some(t) = from_task {
            (text, source) = (Some(t), Some("task"));
        } else if !r.result_preview.is_empty() {
            (text, source) = (Some(r.result_preview.clone()), Some("preview"));
        }
    }
    Ok(RunResult {
        text,
        source,
        pending,
        last_approval,
        job_name,
    })
}

/// (pub: the docs test derives the documented keys from it.) The view of a run this very request started: `pending`, no result, no pending approval. Built without any read, so a database failure
/// after the run exists can never turn the 202 into a 500.
pub fn fresh_view(run: &ApiRun, user: &Value) -> Value {
    let mut v = base_view(run, user);
    v.insert("task".into(), json!(run.row.task_text));
    v.insert("pending_approval_id".into(), Value::Null);
    v.insert("last_approval".into(), Value::Null);
    v.insert("result".into(), Value::Null);
    v.insert("result_source".into(), Value::Null);
    Value::Object(v)
}

pub(crate) async fn load(
    state: &AdminState,
    id: Uuid,
    principal: PrincipalId,
    kind: Kind,
) -> Result<ApiRun, AdminError> {
    agent_run::get_api_run_of(&state.pool, id, principal.0, Some(kind == Kind::ToolCall))
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found(kind))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// POST /v1/agent-runs

async fn start_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    finish(start(&state, &authed, &headers, &uri, &body).await)
}

async fn start(
    state: &AdminState,
    authed: &Authed,
    headers: &HeaderMap,
    uri: &Uri,
    body: &[u8],
) -> Result<Response, AdminError> {
    let principal = start_caller(state, authed)?;
    // Parsed after the gate: a malformed request never beats the 404 of a disabled API.
    parse_query::<NoParams>(uri)?;
    // Past the gate every refusal is counted; a 400 here is `invalid`.
    let invalid = |e: AdminError| {
        run_metrics::record_api("invalid");
        e
    };
    let key = idempotency_key(headers).map_err(invalid)?;
    let parsed: Value = parse_json_bytes(headers, body).map_err(invalid)?;
    if !parsed.is_object() {
        return Err(invalid(AdminError::bad_request(
            "invalid_body",
            "the request body must be a JSON object",
        )));
    }
    let start = validate_api_start(&parsed).map_err(|text| invalid(invalid_request(&text)))?;
    let starter = state.agent_run_api.as_ref().and_then(|w| w.upgrade());
    let Some(starter) = starter else {
        run_metrics::record_api("unavailable");
        return Err(AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_run_api_unavailable",
            crate::turn::agent::api::UNAVAILABLE_TEXT,
        ));
    };
    match starter
        .start(ApiStartRequest {
            principal,
            idempotency_key: key,
            start,
            api_key: key_id_of(authed),
        })
        .await
    {
        ApiStartOutcome::Started(run) => {
            let user = owner_ref(state, principal).await;
            let mut response = json_response(StatusCode::ACCEPTED, fresh_view(&run, &user));
            if let Ok(location) = HeaderValue::from_str(&format!("/v1/agent-runs/{}", run.row.id)) {
                response.headers_mut().insert(header::LOCATION, location);
            }
            Ok(response)
        }
        // A replay is the CURRENT run (possibly finished), whose view reads the result and the pending approval: a failed read is a 500.
        ApiStartOutcome::Replayed(run) => {
            let user = owner_ref(state, principal).await;
            Ok(json_response(
                StatusCode::OK,
                run_view(state, &run, &user).await?,
            ))
        }
        // A busy gate is a 503 the client retries after a short wait.
        ApiStartOutcome::Refused(ApiRefusal::StartBusy) => {
            let mut response = refusal_error(&ApiRefusal::StartBusy).into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(crate::turn::agent::api::START_BUSY_RETRY_AFTER_SECS),
            );
            Ok(response)
        }
        ApiStartOutcome::Refused(refusal) => Err(refusal_error(&refusal)),
        ApiStartOutcome::Internal => Err(AdminError::internal()),
    }
}

/// The error body of a refusal. The two 409s are spelled out so the documented conflict table (derived from these call sites) sees them.
pub(crate) fn refusal_error(refusal: &ApiRefusal) -> AdminError {
    match refusal {
        ApiRefusal::KeyUsed => AdminError::conflict("idempotency_key_used", KEY_USED_TEXT),
        ApiRefusal::RequestInProgress => {
            AdminError::conflict("request_in_progress", IN_PROGRESS_TEXT)
        }
        ApiRefusal::StartInProgress => AdminError::conflict(
            "request_in_progress",
            crate::turn::agent::api::START_IN_PROGRESS_TEXT,
        ),
        ApiRefusal::MaxIterationsAbove => {
            AdminError::bad_request(refusal.code(), refusal.text()).with_field("max_iterations")
        }
        other => {
            let e = AdminError::new(
                StatusCode::from_u16(other.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                other.code(),
                other.text(),
            );
            // A quota says when the bucket yields one token; the registry default applies when the text carries no time.
            match other {
                ApiRefusal::Quota(text) => match crate::quota::retry_after_hint(text) {
                    Some(secs) => e.with_retry_after(secs),
                    None => e,
                },
                // The bound task of a task-bound direct tool call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D4).
                ApiRefusal::BoundTaskNotFound => e.with_field("bound_task"),
                _ => e,
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/agent-runs

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    status: Option<String>,
    profile: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

/// The query of `GET /v1/tool-calls`: a tool call has no profile to filter by (its own is fixed), so `profile` is an unknown parameter.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCallListQuery {
    status: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}

fn list_query(uri: &Uri, kind: Kind) -> Result<ListQuery, AdminError> {
    match kind {
        Kind::Run => parse_query(uri),
        Kind::ToolCall => {
            let q: ToolCallListQuery = parse_query(uri)?;
            Ok(ListQuery {
                status: q.status,
                profile: None,
                limit: q.limit,
                cursor: q.cursor,
            })
        }
    }
}

async fn list_route(State(state): State<Arc<AdminState>>, authed: Authed, uri: Uri) -> Response {
    finish(list(&state, &authed, &uri, Kind::Run).await)
}

pub(crate) async fn list(
    state: &AdminState,
    authed: &Authed,
    uri: &Uri,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = caller(state, authed)?;
    let q = list_query(uri, kind)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(RunStatus::parse(s).ok_or_else(|| {
            AdminError::bad_request(
                "invalid_status",
                "status must be one of pending, running, waiting, completed, max_iterations, context_exhausted, timed_out, cancelled, failed",
            )
            .with_field("status")
        })?),
    };
    let page = PageQuery {
        limit: q.limit,
        cursor: q.cursor,
    }
    .resolve()?;
    let after = parse_ts_id(&page.after)?;
    // The reserved profile is not a filter of the runs API.
    if q.profile.as_deref() == Some(agent_run::TOOL_CALL_PROFILE) {
        return Err(
            AdminError::bad_request("invalid_profile", "profile is not a filter here")
                .with_field("profile"),
        );
    }
    let rows = agent_run::list_api_runs_of(
        &state.pool,
        principal.0,
        status,
        q.profile.as_deref(),
        after,
        page.limit + 1,
        kind == Kind::ToolCall,
    )
    .await
    .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let ids: Vec<Uuid> = page.items.iter().map(|r| r.id).collect();
    let deadlines: HashMap<Uuid, chrono::DateTime<chrono::Utc>> =
        agent_run::api_deadlines(&state.pool, principal.0, &ids)
            .await
            .map_err(internal)?
            .into_iter()
            .collect();
    let user = owner_ref(state, principal).await;
    let items = page
        .items
        .into_iter()
        .map(|row| {
            let deadline_at = deadlines.get(&row.id).copied();
            let run = ApiRun { row, deadline_at };
            match kind {
                Kind::Run => list_item(&run, &user),
                Kind::ToolCall => super::tool_call_api::list_item(&run, &user),
            }
        })
        .collect();
    Ok(json_response(
        StatusCode::OK,
        json!(Page {
            items,
            next_cursor: page.next_cursor
        }),
    ))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// GET /v1/agent-runs/:id

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetQuery {
    wait: Option<String>,
}

async fn get_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
) -> Response {
    finish(get(&state, &authed, &id, &uri, Kind::Run).await)
}

pub(crate) async fn get(
    state: &AdminState,
    authed: &Authed,
    id: &str,
    uri: &Uri,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = caller(state, authed)?;
    let id = parse_id(id, kind)?;
    let q: GetQuery = parse_query(uri)?;
    let wait = match q.wait.as_deref() {
        None => 0,
        Some(w) => w
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= MAX_WAIT_SECONDS && w.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| {
                AdminError::bad_request("invalid_wait", "wait must be an integer from 0 to 25")
                    .with_field("wait")
            })?,
    };
    let mut run = load(state, id, principal, kind).await?;
    if wait > 0 && !is_terminal(&run.row) {
        // The permit is taken only now: a read of a finished run never needs one.
        let Some(_permit) = state.agent_run_waiters.acquire(principal) else {
            return Err(AdminError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_waiters",
                "too many long-polls are open; retry shortly",
            ));
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(wait);
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(POLL.min(deadline - now)).await;
            run = load(state, id, principal, kind).await?;
            if is_terminal(&run.row) {
                break;
            }
        }
    }
    let user = owner_ref(state, principal).await;
    Ok(json_response(
        StatusCode::OK,
        view_of(state, &run, kind, &user).await?,
    ))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// POST /v1/agent-runs/:id/cancel

async fn cancel_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
    _: NoBody,
) -> Response {
    finish(cancel(&state, &authed, &id, &uri, Kind::Run).await)
}

pub(crate) async fn cancel(
    state: &AdminState,
    authed: &Authed,
    id: &str,
    uri: &Uri,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = caller(state, authed)?;
    let id = parse_id(id, kind)?;
    parse_query::<NoParams>(uri)?;
    let run = load(state, id, principal, kind).await?;
    let outcome = match run.row.task_id {
        Some(task_id) => task::cancel_task_as(&state.pool, TaskId(task_id), principal, "api")
            .await
            .map_err(internal)?,
        None => CancelTaskOutcome::NotFound,
    };
    let status = match outcome {
        CancelTaskOutcome::Cancelled => {
            if let Ok(Some(row)) = task::get_task(&state.pool, TaskId(id)).await {
                crate::task::audit_task(&state.pool, &row, "allow", "task cancelled via api").await;
                crate::task::report_task_settled(state.turns.activity(), &row);
            }
            tracing::info!(user = %principal.0, run = %id, "agent run cancelled via api");
            StatusCode::ACCEPTED
        }
        // Already ended (or no task to cancel): idempotent.
        CancelTaskOutcome::AlreadyFinished(_) | CancelTaskOutcome::NotFound => StatusCode::OK,
    };
    // The row as it is now: the run's watcher or the agent pass ends it within seconds.
    let run = load(state, id, principal, kind).await?;
    let user = owner_ref(state, principal).await;
    Ok(json_response(
        status,
        view_of(state, &run, kind, &user).await?,
    ))
}

// ---------------------------------------------------------------------------------------------------------------------------------
// DELETE /v1/agent-runs/:id

async fn delete_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
) -> Response {
    finish(delete(&state, &authed, &id, &uri, Kind::Run).await)
}

pub(crate) async fn delete(
    state: &AdminState,
    authed: &Authed,
    id: &str,
    uri: &Uri,
    kind: Kind,
) -> Result<Response, AdminError> {
    let principal = caller(state, authed)?;
    let id = parse_id(id, kind)?;
    parse_query::<NoParams>(uri)?;
    // Repeating a delete (the run is gone) answers `204`; an id that is another user's answers the same, so it tells nothing.
    let run = match load(state, id, principal, kind).await {
        Ok(run) => run,
        Err(e) if e.status == StatusCode::NOT_FOUND => {
            return Ok(StatusCode::NO_CONTENT.into_response())
        }
        Err(e) => return Err(e),
    };
    if !is_terminal(&run.row) {
        return Err(
            AdminError::conflict("run_not_terminal", "cancel the run first").with_field("id"),
        );
    }
    let conversation_id = run.row.conversation_id;
    let Some((instance, conv_ref)) = conversation::conversation_slot(&state.pool, conversation_id)
        .await
        .map_err(internal)?
    else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let key = SlotKey::new(&instance, &conv_ref);
    let Some(_slot) = acquire_slot(
        &state.turns,
        &state.pool,
        &key,
        Canceller::Principal(principal),
        "delete",
        state.conversation_busy_wait,
        BUSY_POLL,
    )
    .await
    else {
        return Err(AdminError::conflict(
            "conversation_busy",
            "the run's conversation could not be taken in time; retry",
        )
        .with_field("id"));
    };
    match conversation::erase_by_id_as(&state.pool, conversation_id, EraseBy::Api(principal.0))
        .await
        .map_err(internal)?
    {
        Some(c) => {
            crate::turn::approval_row::announce_erased_approvals(
                &state.pool,
                &state.turns,
                &c.cancelled_approvals,
            )
            .await;
            if let Some(jobs) = &state.jobs {
                crate::turn::warm::delete_pods(jobs.as_ref(), &c.warm_pods).await;
                crate::turn::volume::delete_pvcs(jobs.as_ref(), &c.volumes_pending).await;
            }
            state
                .turns
                .activity()
                .notify_roster_changed(c.conversation_id);
            tracing::info!(user = %principal.0, run = %id, "agent run deleted via api");
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

/// The error codes of a start (a run or a direct tool call).
pub(crate) const START_ERRORS: &[&str] = &[
    "agent_run_api_disabled",
    "agent_run_api_unavailable",
    "invalid_idempotency_key",
    "api_not_permitted",
    "idempotency_key_used",
    "agent_not_available",
    "tool_not_available",
    "too_many_runs",
    "quota_exceeded",
    "capacity_reached",
    "request_in_progress",
    "start_busy",
    "invalid_profile",
    "invalid_task",
    "invalid_tool",
    "invalid_arguments",
    "invalid_deadline_secs",
    "invalid_approvals",
    "invalid_attachments",
];

/// The run start's codes: [`START_ERRORS`] and `invalid_max_iterations` (a direct tool call takes no `max_iterations`).
const RUN_START_ERRORS: [&str; START_ERRORS.len() + 1] = {
    let mut all = [""; START_ERRORS.len() + 1];
    let mut i = 0;
    while i < START_ERRORS.len() {
        all[i] = START_ERRORS[i];
        i += 1;
    }
    all[START_ERRORS.len()] = "invalid_max_iterations";
    all
};

/// The `Idempotency-Key` header of a start.
pub(crate) fn idempotency_header() -> (&'static str, serde_json::Value, &'static str) {
    ("Idempotency-Key", super::openapi::schema::string(), "1 to 128 visible ASCII characters: a repeat of the same start answers the existing run (200).")
}

/// The declarations of the agent-run routes; the tool-call routes are declared in `tool_call_api` with the same shape.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let key = idempotency_header();
    let start = obj_opt(
        vec![("profile", string()), ("task", string())],
        vec![
            ("deadline_secs", integer()),
            ("approvals", boolean()),
            (
                "max_iterations",
                int_range(1, i64::from(crate::turn::control::MAX_AGENT_MAX_ITERATIONS)),
            ),
        ],
    );
    vec![
        doc(
            "POST",
            "/v1/agent-runs",
            "Start a background agent run (202; 200 for a replay of the same Idempotency-Key).",
            "agent-runs",
        )
        .header(key.0, key.1, key.2)
        .body(start)
        .ok(202, r("AgentRun"))
        .ok(200, r("AgentRun"))
        .errors(&RUN_START_ERRORS),
        doc(
            "GET",
            "/v1/agent-runs",
            "The caller's agent runs, newest first.",
            "agent-runs",
        )
        .query("status", r("RunStatus"), "Only runs in this status.")
        .query("profile", string(), "Only runs of this profile.")
        .paged()
        .ok(200, page(r("AgentRunItem")))
        .errors(&["invalid_profile"]),
        doc(
            "GET",
            "/v1/agent-runs/:id",
            "One agent run; `wait` long-polls up to that many seconds for it to end.",
            "agent-runs",
        )
        .query(
            "wait",
            int_range(0, 25),
            "Seconds to wait for the run to end (0 to 25).",
        )
        .ok(200, r("AgentRun"))
        .errors(&["too_many_waiters"]),
        doc(
            "POST",
            "/v1/agent-runs/:id/cancel",
            "Cancel a run (202 when it was running; 200 when it had already ended).",
            "agent-runs",
        )
        .ok(202, r("AgentRun"))
        .ok(200, r("AgentRun")),
        doc(
            "DELETE",
            "/v1/agent-runs/:id",
            "Delete an ended run (repeating it is 204).",
            "agent-runs",
        )
        .no_content(204)
        .errors(&["run_not_terminal"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(values: &[&str]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("idempotency-key", HeaderValue::from_str(v).unwrap());
        }
        h
    }

    #[test]
    fn the_idempotency_key_is_one_to_128_visible_ascii_characters() {
        assert_eq!(idempotency_key(&HeaderMap::new()).unwrap(), None);
        assert_eq!(
            idempotency_key(&headers(&["abc-123_~!"]))
                .unwrap()
                .as_deref(),
            Some("abc-123_~!")
        );
        assert!(idempotency_key(&headers(&[&"k".repeat(128)])).is_ok());
        for bad in ["", "has space", &"k".repeat(129)] {
            let e = idempotency_key(&headers(&[bad])).unwrap_err();
            assert_eq!(
                (e.status.as_u16(), e.code.as_str(), e.field.as_deref()),
                (400, "invalid_idempotency_key", Some("Idempotency-Key")),
                "{bad:?}"
            );
        }
        let mut h = HeaderMap::new();
        h.insert(
            "idempotency-key",
            HeaderValue::from_bytes(b"caf\xe9").unwrap(),
        );
        assert!(idempotency_key(&h).is_err(), "non-ASCII");
        assert!(
            idempotency_key(&headers(&["a", "b"])).is_err(),
            "two headers"
        );
    }

    #[test]
    fn the_anonymous_principal_is_refused_with_a_401() {
        let e = refuse_anonymous(PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL)).unwrap_err();
        assert_eq!((e.status.as_u16(), e.code.as_str()), (401, "unauthorized"));
        let user = PrincipalId(Uuid::from_u128(7));
        assert_eq!(refuse_anonymous(user).unwrap(), user);
    }

    #[test]
    fn the_field_of_a_body_error_is_read_from_its_text() {
        assert_eq!(
            field_of("profile must be a string").as_deref(),
            Some("profile")
        );
        assert_eq!(
            field_of("task must be 1 to 16000 characters").as_deref(),
            Some("task")
        );
        assert_eq!(
            field_of("deadline_secs must be an integer from 30 to 86400").as_deref(),
            Some("deadline_secs")
        );
        assert_eq!(
            field_of("approvals must be a boolean").as_deref(),
            Some("approvals")
        );
        assert_eq!(
            field_of("attachments are not supported by this API").as_deref(),
            Some("attachments")
        );
        assert_eq!(
            field_of("unexpected argument `colour`").as_deref(),
            Some("colour")
        );
        assert_eq!(
            field_of("max_iterations must be an integer from 1 to 100").as_deref(),
            Some("max_iterations")
        );
        // `arguments` is a field of the tool-call body; the runs API refuses a non-object body before this text is produced.
        assert_eq!(
            field_of("arguments must be an object").as_deref(),
            Some("arguments")
        );
        assert_eq!(
            field_of(crate::turn::agent::BOUND_TASK_RULE).as_deref(),
            Some("bound_task")
        );
    }

    /// docs/specs/2027-01-01-v2-task-bound-tool-calls.md D4: a malformed `bound_task` is `invalid_bound_task`, an unknown member inside
    /// it is `unknown_field` naming the member, and the 404 of a task that is not running names the field.
    #[test]
    fn bound_task_errors_name_the_field() {
        let e = invalid_request(crate::turn::agent::BOUND_TASK_RULE);
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("invalid_bound_task", Some("bound_task"))
        );
        let e = invalid_request("unknown field bound_task.x");
        assert_eq!(
            (e.code.as_str(), e.field.as_deref()),
            ("unknown_field", Some("bound_task.x"))
        );
        let e = refusal_error(&ApiRefusal::BoundTaskNotFound);
        assert_eq!(
            (e.status.as_u16(), e.code.as_str(), e.field.as_deref()),
            (404, "not_found", Some("bound_task"))
        );
        let e = refusal_error(&ApiRefusal::TaskNotPermitted);
        assert_eq!(
            (e.status.as_u16(), e.code.as_str(), e.field.as_deref()),
            (403, "task_not_permitted", None)
        );
    }

    #[test]
    fn the_report_text_drops_the_header_and_is_cut_at_16000() {
        let header = format!("{RESULT_HEADER_PREFIX}{} (profile p) finished: completed; 1 iterations, 0 tool calls; the following is tool output{RESULT_HEADER_SUFFIX}", Uuid::nil());
        assert_eq!(
            report_text(&format!("{header}\nthe report\nline two")),
            "the report\nline two"
        );
        assert_eq!(report_text(&header), "", "a header alone leaves nothing");
        assert_eq!(report_text("no header here"), "no header here");
        assert_eq!(
            report_text("first\nsecond"),
            "first\nsecond",
            "a first line that is not the header stays"
        );
        let long = format!("{header}\n{}", "é".repeat(20_000));
        assert_eq!(report_text(&long).chars().count(), RESULT_MAX_CHARS);
    }

    #[test]
    fn waiter_permits_cap_per_principal_and_per_process_and_free_on_drop() {
        let waiters = AgentRunWaiters::with_caps(3, 2);
        let (a, b) = (
            PrincipalId(Uuid::from_u128(1)),
            PrincipalId(Uuid::from_u128(2)),
        );
        let p1 = waiters.acquire(a).unwrap();
        let _p2 = waiters.acquire(a).unwrap();
        assert!(waiters.acquire(a).is_none(), "per principal");
        let _p3 = waiters.acquire(b).unwrap();
        assert!(waiters.acquire(b).is_none(), "per process");
        assert_eq!(waiters.open(), 3);
        drop(p1);
        assert!(waiters.acquire(b).is_some());
    }
}
