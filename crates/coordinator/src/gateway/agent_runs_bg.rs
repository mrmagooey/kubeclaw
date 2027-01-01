//! The background branch of `POST /v1/agent-runs` (docs/specs/2026-12-22-v2-capability-background-runs.md 5.1, 5.7, section 6): a
//! capability holding a Task-mode delegation starts a run under its own running task. `agent_runs::run` has authenticated the token,
//! admitted the session, validated the body and checked the live `uses`; this module parses the `Idempotency-Key`, hands the request to
//! [`AgentLauncher::start_background`] and maps every [`BackgroundRunOutcome`] to its HTTP answer.
//!
//! No budget unit is taken here: the parent's nested-call unit is spent inside the store transaction that inserts the child, so a refused
//! start spends nothing. Every refusal after the principal is known writes a deny row through `refuse()` (the launcher's own policy
//! denial is already audited and writes no second row).
use super::agent_runs::{
    custom, invalid_max_iterations, permission_denied, unavailable, BODY_CAP_BYTES, RESOURCE,
};
use super::error::Reason;
use super::permits::{Pool, RoutePermit};
use super::wire::read_capped_body_with;
use super::{admit_session, authenticate_with_exp, internal, refuse, task_id_of, GatewayState};
use crate::admin::agent_run_api::report_text;
use crate::admin::pagination::{
    decode_cursor, parse_ts_id, ts_id_key, Page, DEFAULT_LIMIT, MAX_LIMIT,
};
use crate::admin::run_view;
use crate::turn::agent::capability_bg::{BackgroundRunOutcome, BackgroundRunRequest};
use crate::turn::agent::launcher::AgentLauncher;
use crate::turn::agent::RunBody;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_broker::{DelegationClaims, DelegationMode};
use kubeclaw_store::agent_run::{self, ChildRun, RunStatus};
use kubeclaw_store::approval_request::LastApproval;
use kubeclaw_store::audit;
use kubeclaw_store::run_export::Anchor;
use kubeclaw_store::task::{CancelTaskOutcome, TaskId};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use uuid::Uuid;

const KEY_TEXT: &str =
    "invalid_request_error: Idempotency-Key must be 1 to 128 visible ASCII characters";

/// The `Idempotency-Key` header: absent is `None`; present it is 1 to 128 visible ASCII characters, exactly once (the admin API's rule).
pub(crate) fn idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Reason> {
    let bad = Reason::InvalidRequest(KEY_TEXT);
    let mut values = headers.get_all("idempotency-key").iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(bad);
    }
    let key = first.to_str().map_err(|_| bad)?;
    if crate::admin::agent_run_api::key_is_valid(key) {
        Ok(Some(key.to_string()))
    } else {
        Err(bad)
    }
}

/// The run object of a capability-started run without its result: `run_view::base`, the agent counters, `parent_task` and
/// `started_via`. The read routes add `result` and `result_source`; a start answer adds them as `null`. The `user` is `{"id"}` only: a
/// capability sees a username only through `identity_claims.username` on a verified channel, never from a run view (amended in final
/// review). `last` is the run's `last_approval` (`None` renders `null`).
pub(crate) fn view_json(child: &ChildRun, last: Option<&LastApproval>) -> Map<String, Value> {
    let user = json!({"id": child.run.row.principal});
    let mut m = run_view::base(&child.run, &user);
    run_view::agent_counters(&mut m, &child.run.row);
    m.insert(
        "parent_task".to_string(),
        json!({"id": child.parent_id, "external_id": child.parent_external_id}),
    );
    m.insert("started_via".to_string(), json!(child.run.row.started_via));
    // The id only, null unless `waiting`: the engine never sees the parked call.
    m.insert(
        "pending_approval_id".to_string(),
        json!(child.pending_approval_id),
    );
    m.insert(
        "last_approval".to_string(),
        run_view::last_approval_json(last),
    );
    m.insert("progress".to_string(), progress_json(child));
    m.insert(
        "target_scope".to_string(),
        target_scope_json(child.target_scope.as_ref()),
    );
    m
}

/// `{"task_id": <the scope root>, "targets": [...]}` for a run under a scope, else `null`. The stored value is re-canonicalised
/// through the parser, never forwarded as read (jsonb reorders members). A stored value that no longer parses is a 500-class
/// inconsistency: it is shown as `null` only after being logged, never as a half-read scope.
fn target_scope_json(stored: Option<&(Uuid, Value)>) -> Value {
    let Some((root, stored)) = stored else {
        return Value::Null;
    };
    match kubeclaw_broker::TargetScope::parse(stored) {
        Ok(scope) => {
            let mut view = scope.canonical_json();
            view["task_id"] = json!(root);
            view
        }
        Err(error) => {
            tracing::error!(%error, root = %root, "a stored target scope does not parse");
            Value::Null
        }
    }
}

/// `{"note", "at"}` while the child task carries a progress note, else `null`
/// (docs/specs/2026-12-24-v2-long-running-tools.md LT19). Never shown to the run's own model.
fn progress_json(child: &ChildRun) -> Value {
    match (&child.progress_note, child.progress_at) {
        (Some(note), Some(at)) => json!({
            "note": note,
            "at": crate::admin::timefmt::rfc3339(at),
        }),
        _ => Value::Null,
    }
}

/// The answer of a new start: the run object with no result yet (202), with the file retrieval token when one is issued. A replay
/// (200) answers the full view, result included.
fn run_response(child: &ChildRun, status: StatusCode, export_token: Option<String>) -> Response {
    let mut view = view_json(child, None);
    view.insert("result".to_string(), Value::Null);
    view.insert("result_source".to_string(), Value::Null);
    if let Some(token) = export_token {
        view.insert("export_token".to_string(), Value::String(token));
    }
    (status, Json(Value::Object(view))).into_response()
}

/// The file retrieval token of a start's answer: the new run files its exports under the capability's own task, its parent.
async fn export_token(state: &GatewayState, via: &str, child: &ChildRun) -> Option<String> {
    super::export_token::for_start(state, via, &Anchor::Task(child.parent_id)).await
}

/// The 429 `capacity_reached` (amended in final review): the launcher's dynamic sentence behind the code, `Retry-After: 5`, one deny
/// row with the same code. It clears when a run ends, so the hint is a pause, not a promise.
async fn capacity_reached(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    text: &str,
) -> Result<Response, Reason> {
    let reason = Reason::CapacityReached;
    match refuse(state, principal, via, resource, reason, None).await {
        Reason::Internal => Err(Reason::Internal),
        _ => Ok(reason.render_with_message(
            super::error::ErrorShape::Anthropic,
            &format!("capacity_reached: {text}"),
        )),
    }
}

/// The audited refusal `reason`, or the 500 of a deny row that could not be written.
async fn refused(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    reason: Reason,
) -> Result<Response, Reason> {
    Err(refuse(state, principal, via, resource, reason, None).await)
}

/// Every outcome of the start, as its HTTP answer.
async fn answer(
    state: &GatewayState,
    principal: PrincipalId,
    via: &str,
    resource: &str,
    outcome: BackgroundRunOutcome,
) -> Result<Response, Reason> {
    match outcome {
        BackgroundRunOutcome::Started(child) => {
            let token = export_token(state, via, &child).await;
            Ok(run_response(&child, StatusCode::ACCEPTED, token))
        }
        // A replay shows the CURRENT state with its result, as a GET does: the run may have ended since the first answer (a worker
        // that restarted and replays its key must not read a finished run as one with no result). It carries a fresh token too.
        BackgroundRunOutcome::Replayed(child) => {
            let mut view = run_view(state, &child, true).await?;
            if let (Some(token), Some(m)) =
                (export_token(state, via, &child).await, view.as_object_mut())
            {
                m.insert("export_token".to_string(), Value::String(token));
            }
            Ok((StatusCode::OK, Json(view)).into_response())
        }
        // The policy check wrote the deny row, so there is no second one; otherwise the gateway writes it.
        BackgroundRunOutcome::NotAvailable {
            text,
            audited: true,
        } => Ok(custom(StatusCode::FORBIDDEN, "permission_error", &text)),
        BackgroundRunOutcome::NotAvailable {
            text,
            audited: false,
        }
        | BackgroundRunOutcome::Quota(text) => {
            permission_denied(
                state,
                principal,
                via,
                resource,
                Reason::NotPermitted,
                None,
                &text,
            )
            .await
        }
        BackgroundRunOutcome::Capacity(text) => {
            capacity_reached(state, principal, via, resource, &text).await
        }
        BackgroundRunOutcome::ParentNotRunning => {
            refused(state, principal, via, resource, Reason::TaskNotRunning).await
        }
        BackgroundRunOutcome::DeadlineTooClose => {
            refused(
                state,
                principal,
                via,
                resource,
                Reason::TaskDeadlineTooClose,
            )
            .await
        }
        BackgroundRunOutcome::TooManyRuns => {
            refused(state, principal, via, resource, Reason::TooManyRuns).await
        }
        BackgroundRunOutcome::TaskBudget => {
            refused(state, principal, via, resource, Reason::TaskBudgetExceeded).await
        }
        BackgroundRunOutcome::KeyUsed => {
            refused(state, principal, via, resource, Reason::IdempotencyKeyUsed).await
        }
        BackgroundRunOutcome::RequestInProgress => {
            refused(state, principal, via, resource, Reason::RequestInProgress).await
        }
        BackgroundRunOutcome::StartBusy => {
            refused(state, principal, via, resource, Reason::StartBusy).await
        }
        BackgroundRunOutcome::DatabaseBusy => {
            refused(state, principal, via, resource, Reason::DatabaseBusy).await
        }
        BackgroundRunOutcome::Unavailable => {
            unavailable(state, principal, via, resource, None).await
        }
        BackgroundRunOutcome::TargetScopeRequired => {
            refused(state, principal, via, resource, Reason::TargetScopeRequired).await
        }
        BackgroundRunOutcome::TargetScopeConflict => {
            refused(state, principal, via, resource, Reason::TargetScopeConflict).await
        }
        BackgroundRunOutcome::TargetScopeTooLate => {
            refused(state, principal, via, resource, Reason::TargetScopeTooLate).await
        }
        BackgroundRunOutcome::MaxIterationsAbove => {
            let why = crate::turn::agent::MAX_ITERATIONS_ABOVE_PROFILE;
            invalid_max_iterations(state, principal, via, resource, None, why).await
        }
        BackgroundRunOutcome::Internal => Err(Reason::Internal),
    }
}

/// Steps 7 and 8 onward of spec 5.1: the `Idempotency-Key`, then the launcher's start. Identity and the parent task come from the
/// verified claims (the row is the authority; `admit_session` has already checked the claims against it), never from the body.
pub(crate) async fn start(
    state: &Arc<GatewayState>,
    launcher: Arc<dyn AgentLauncher>,
    claims: DelegationClaims,
    principal: PrincipalId,
    body: RunBody,
    headers: &HeaderMap,
    uses: &kubeclaw_store::registry::Uses,
) -> Result<Response, Reason> {
    let via = claims.via.clone();
    let resource = format!("agent:{}", audit::scrub_audit_text(&body.profile, 64));
    let idempotency_key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(reason) => return refused(state, principal, &via, &resource, reason).await,
    };
    let parent_task = task_id_of(&claims).ok_or(Reason::BadToken)?;
    let ceiling = uses
        .agent_entry(&body.profile)
        .and_then(kubeclaw_store::registry::AgentUse::ceiling)
        .map(<[String]>::to_vec);
    let approvals = uses
        .agent_entry(&body.profile)
        .is_some_and(kubeclaw_store::registry::AgentUse::approvals);
    let scope_required = uses
        .agent_entry(&body.profile)
        .is_some_and(kubeclaw_store::registry::AgentUse::scoped);
    let max_nested_calls = super::task_nested_cap(state, parent_task).await?;
    let outcome = launcher
        .start_background(BackgroundRunRequest {
            principal,
            via: via.clone(),
            parent_task,
            profile: body.profile,
            task: body.task,
            attachments: body.attachments,
            deadline_seconds: body.deadline_seconds,
            idempotency_key,
            ceiling,
            approvals,
            max_nested_calls,
            target_scope: body.target_scope,
            scope_required,
            max_iterations: body.max_iterations,
        })
        .await;
    answer(state, principal, &via, &resource, outcome).await
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The read, list and cancel routes (spec 5.6)

pub(crate) const BAD_QUERY_TEXT: &str = "invalid_request_error: the query string is not valid";
const BAD_ID_TEXT: &str = "invalid_request_error: the run id must be a UUID";
const BAD_WAIT_TEXT: &str = "invalid_request_error: wait must be an integer from 0 to 25";
const BAD_STATUS_TEXT: &str = "invalid_request_error: status must be a run status";
pub(crate) const BAD_LIMIT_TEXT: &str =
    "invalid_request_error: limit must be an integer from 1 to 500";
pub(crate) const BAD_CURSOR_TEXT: &str = "invalid_request_error: the cursor is not valid";
const NO_SUCH_RUN_TEXT: &str = "not_found: unknown agent run";
/// The longest `?wait=`, in seconds.
const MAX_WAIT_SECONDS: u64 = 25;
/// The pause between two reads of a waited-for run.
const POLL: std::time::Duration = std::time::Duration::from_secs(1);

/// The verified, admitted caller of a read route: the task its token was issued for and the user it acts for.
struct Caller {
    principal: PrincipalId,
    parent: TaskId,
    via: String,
}

/// Whether a Task token is the capability's OWN token for its live task: depth 1 and `via` equal to the task's own party. A nested child
/// token (depth > 1, minted for a callee capability) keeps the caller's task and `sub` but carries the callee's `via`; it must not act
/// on the caller's runs. A task that is not live is not the token's own.
pub(super) async fn is_own_task_token(
    state: &GatewayState,
    claims: &DelegationClaims,
) -> Result<bool, Reason> {
    let Some(task_id) = task_id_of(claims) else {
        return Ok(false);
    };
    let live = kubeclaw_store::task::running_task(&state.pool, task_id)
        .await
        .map_err(super::internal("gateway background run task read failed"))?;
    Ok(live.is_some_and(|task| {
        claims.depth == 1
            && claims.via == kubeclaw_store::task::via_label(&task.source, &task.capability)
    }))
}

/// The shared prologue (spec 5.6): pre-auth permit, authentication, the `Other` permit, session admission (an ended parent is
/// `task_ended`), then the mode: a Task token of a capability, else `wrong_kind` (audited). The route permit is returned for the caller
/// to hold or to drop (a wait drops it).
async fn admit(state: &GatewayState, headers: &HeaderMap) -> Result<(Caller, RoutePermit), Reason> {
    let pre_auth = state.take_pre_auth()?;
    let (claims, _exp) = authenticate_with_exp(state, headers)?;
    let route = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    let (principal, _channel) = admit_session(state, &claims, RESOURCE, false).await?;
    let task_ok = claims.mode == DelegationMode::Task
        && claims.via.starts_with("capability:")
        && is_own_task_token(state, &claims).await?;
    let parent = task_id_of(&claims).filter(|_| task_ok);
    let Some(parent) = parent else {
        return Err(refuse(
            state,
            principal,
            &claims.via,
            RESOURCE,
            Reason::WrongKind,
            None,
        )
        .await);
    };
    Ok((
        Caller {
            principal,
            parent,
            via: claims.via,
        },
        route,
    ))
}

/// A 400 after the principal is known: its deny row, then the refusal.
async fn bad_request(state: &GatewayState, c: &Caller, text: &'static str) -> Reason {
    refuse(
        state,
        c.principal,
        &c.via,
        RESOURCE,
        Reason::InvalidRequest(text),
        None,
    )
    .await
}

/// The query as `(key, value)` pairs, percent-decoded; a key that is not in `allowed` or that repeats is `None`.
pub(crate) fn query_pairs(uri: &Uri, allowed: &[&str]) -> Option<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = vec![];
    for (k, v) in form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        if !allowed.contains(&&*k) || pairs.iter().any(|(seen, _)| *seen == *k) {
            return None;
        }
        pairs.push((k.into_owned(), v.into_owned()));
    }
    Some(pairs)
}

pub(crate) fn digits(text: &str) -> Option<u64> {
    let all_digits =
        !text.is_empty() && text.len() <= 6 && text.bytes().all(|b| b.is_ascii_digit());
    all_digits.then(|| text.parse().ok()).flatten()
}

/// `wait`: absent is 0; digits only, `0..=25`.
fn parse_wait(pairs: &[(String, String)]) -> Option<u64> {
    match pairs.iter().find(|(k, _)| k == "wait") {
        None => Some(0),
        Some((_, v)) => digits(v).filter(|n| *n <= MAX_WAIT_SECONDS),
    }
}

/// The 404 of an unknown, foreign or other user's run: one text, never audited.
fn unknown_run() -> Response {
    custom(StatusCode::NOT_FOUND, "not_found_error", NO_SUCH_RUN_TEXT)
}

/// The run as this caller's: its task is a child of the token's task and the user is the token's `sub`.
async fn owned(state: &GatewayState, c: &Caller, id: Uuid) -> Result<Option<ChildRun>, Reason> {
    agent_run::child_run_owned(&state.pool, id, c.parent.0, c.principal.0)
        .await
        .map_err(internal("gateway background run read failed"))
}

/// The result of a terminal run for its view: the report text of the task (`"task"`), or nothing for a pruned one (`"pruned"`), or
/// nothing at all.
async fn result_of(state: &GatewayState, child: &ChildRun) -> Result<(Value, Value), Reason> {
    if !run_view::is_terminal(&child.run.row) {
        return Ok((Value::Null, Value::Null));
    }
    if child.result_pruned {
        return Ok((Value::Null, json!("pruned")));
    }
    let raw = kubeclaw_store::task::api_result_text(&state.pool, child.run.row.id)
        .await
        .map_err(internal("gateway background run result read failed"))?;
    let text = raw.map(|t| report_text(&t)).filter(|t| !t.is_empty());
    Ok(match text {
        Some(t) => (json!(t), json!("task")),
        None => (Value::Null, Value::Null),
    })
}

/// The run view of spec 5.7: [`view_json`] plus, with `with_result`, `result` and `result_source` (a list item has neither key).
pub(crate) async fn run_view(
    state: &GatewayState,
    child: &ChildRun,
    with_result: bool,
) -> Result<Value, Reason> {
    let last = last_approvals(state, std::slice::from_ref(child)).await?;
    let mut view = view_json(child, last.get(&child.run.row.id));
    if with_result {
        let (result, source) = result_of(state, child).await?;
        view.insert("result".to_string(), result);
        view.insert("result_source".to_string(), source);
    }
    Ok(Value::Object(view))
}

/// The `last_approval` of each of `children` that may park (one query for a whole list page; a run that cannot park has none).
async fn last_approvals(
    state: &GatewayState,
    children: &[ChildRun],
) -> Result<std::collections::HashMap<Uuid, LastApproval>, Reason> {
    let ids: Vec<Uuid> = children
        .iter()
        .filter(|c| c.run.row.approval_reachable)
        .map(|c| c.run.row.id)
        .collect();
    kubeclaw_store::approval_request::last_decided_for_runs(&state.pool, &ids)
        .await
        .map_err(internal("gateway background run approval read failed"))
}

fn finish(answer: Result<Response, Reason>) -> Response {
    let mut resp = answer.unwrap_or_else(IntoResponse::into_response);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// One poll of the transition-wait: `(return_now, armed_next)`. A `waiting` run returns only when the wait is `armed`, i.e. it has
/// seen the run outside `waiting` (or started on a run that was not `waiting`); a wait that started on `waiting` therefore blocks until
/// the run leaves `waiting` and parks again, so a caller looping on the wait never spins.
fn wait_decision(armed: bool, waiting: bool) -> (bool, bool) {
    if waiting {
        (armed, armed)
    } else {
        (false, true)
    }
}

/// The wait: reads `id` once a second until it is terminal, until it moves INTO `waiting` (see [`wait_decision`]) or `wait` seconds
/// have passed (a deadline-bounded loop; nothing is held between reads). A park decided within one poll interval is missed; the next
/// `GET` shows the truth. `None` when the run disappeared meanwhile.
async fn wait_for(
    state: &GatewayState,
    c: &Caller,
    mut child: ChildRun,
    wait: u64,
) -> Result<Option<ChildRun>, Reason> {
    let id = child.run.row.id;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait);
    let mut armed = child.run.row.status != RunStatus::Waiting.as_str();
    while !run_view::is_terminal(&child.run.row) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        tokio::time::sleep(POLL.min(deadline - now)).await;
        match owned(state, c, id).await? {
            Some(next) => child = next,
            None => return Ok(None),
        }
        let waiting = child.run.row.status == RunStatus::Waiting.as_str();
        let (return_now, armed_next) = wait_decision(armed, waiting);
        if return_now {
            break;
        }
        armed = armed_next;
    }
    Ok(Some(child))
}

pub(crate) async fn get_handler(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    finish(get(&state, &id, &headers, &uri).await)
}

async fn get(
    state: &GatewayState,
    id: &str,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Response, Reason> {
    let (c, route) = admit(state, headers).await?;
    let Ok(id) = Uuid::parse_str(id) else {
        return Err(bad_request(state, &c, BAD_ID_TEXT).await);
    };
    let Some(pairs) = query_pairs(uri, &["wait"]) else {
        return Err(bad_request(state, &c, BAD_QUERY_TEXT).await);
    };
    let Some(wait) = parse_wait(&pairs) else {
        return Err(bad_request(state, &c, BAD_WAIT_TEXT).await);
    };
    let Some(mut child) = owned(state, &c, id).await? else {
        return Ok(unknown_run());
    };
    if wait > 0 && !run_view::is_terminal(&child.run.row) {
        // The waiter permit first (never audited); the route permit goes back, a wait is not pool work.
        let _waiter = state.agent_run_waiters.take(&c.via)?;
        drop(route);
        match wait_for(state, &c, child, wait).await? {
            Some(next) => child = next,
            None => return Ok(unknown_run()),
        }
    }
    let view = run_view(state, &child, true).await?;
    Ok(Json(view).into_response())
}

pub(crate) async fn list_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    finish(list(&state, &headers, &uri).await)
}

/// `status`, `limit` and `cursor` of a list request, validated.
struct ListQuery {
    status: Option<RunStatus>,
    limit: i64,
    after: Option<(DateTime<Utc>, Uuid)>,
}

fn parse_list_query(pairs: &[(String, String)]) -> Result<ListQuery, &'static str> {
    let value = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let status = match value("status") {
        None => None,
        Some(s) => Some(RunStatus::parse(s).ok_or(BAD_STATUS_TEXT)?),
    };
    let limit = match value("limit") {
        None => i64::from(DEFAULT_LIMIT),
        Some(l) => digits(l)
            .filter(|n| (1..=u64::from(MAX_LIMIT)).contains(n))
            .map(|n| n as i64)
            .ok_or(BAD_LIMIT_TEXT)?,
    };
    let after = match value("cursor") {
        None => None,
        Some(c) => {
            let position = decode_cursor(c).map(Some).map_err(|_| BAD_CURSOR_TEXT)?;
            parse_ts_id(&position).map_err(|_| BAD_CURSOR_TEXT)?
        }
    };
    Ok(ListQuery {
        status,
        limit,
        after,
    })
}

async fn list(state: &GatewayState, headers: &HeaderMap, uri: &Uri) -> Result<Response, Reason> {
    let (c, _route) = admit(state, headers).await?;
    let Some(pairs) = query_pairs(uri, &["status", "limit", "cursor"]) else {
        return Err(bad_request(state, &c, BAD_QUERY_TEXT).await);
    };
    let q = match parse_list_query(&pairs) {
        Ok(q) => q,
        Err(text) => return Err(bad_request(state, &c, text).await),
    };
    let rows = agent_run::list_child_runs(
        &state.pool,
        c.parent.0,
        c.principal.0,
        q.status,
        q.after,
        q.limit + 1,
    )
    .await
    .map_err(internal("gateway background run list failed"))?;
    let page = Page::from_probe(rows, q.limit, |r| {
        ts_id_key(r.run.row.created_at, r.run.row.id)
    });
    let last = last_approvals(state, &page.items).await?;
    let items = page
        .items
        .iter()
        .map(|child| Value::Object(view_json(child, last.get(&child.run.row.id))))
        .collect::<Vec<_>>();
    Ok(Json(json!({"items": items, "next_cursor": page.next_cursor})).into_response())
}

pub(crate) async fn cancel_handler(
    State(state): State<Arc<GatewayState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    finish(cancel(&state, &id, &headers, body).await)
}

async fn cancel(
    state: &GatewayState,
    id: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, Reason> {
    let (c, _route) = admit(state, headers).await?;
    // The body is read under the cap and ignored.
    if let Err(reason) = read_capped_body_with(state, headers, body, BODY_CAP_BYTES).await {
        return Err(refuse(state, c.principal, &c.via, RESOURCE, reason, None).await);
    }
    let Ok(id) = Uuid::parse_str(id) else {
        return Err(bad_request(state, &c, BAD_ID_TEXT).await);
    };
    let Some(child) = owned(state, &c, id).await? else {
        return Ok(unknown_run());
    };
    // A child always has its task (the run id is the task id).
    let task_id = child.run.row.task_id.ok_or(Reason::Internal)?;
    // Neither `report_task_settled` nor `audit_task` here: a capability child emits no `task.started` tap (so no settle to report), and
    // `cancel_task_labelled` writes the audit row in its own transaction.
    let outcome = kubeclaw_store::task::cancel_task_labelled(
        &state.pool,
        TaskId(task_id),
        c.principal,
        &c.via,
        &c.via,
    )
    .await
    .map_err(internal("gateway background run cancel failed"))?;
    let (status, child) = match outcome {
        CancelTaskOutcome::Cancelled => (
            StatusCode::ACCEPTED,
            owned(state, &c, id).await?.unwrap_or(child),
        ),
        CancelTaskOutcome::AlreadyFinished(_) => (StatusCode::OK, child),
        CancelTaskOutcome::NotFound => return Ok(unknown_run()),
    };
    let view = run_view(state, &child, true).await?;
    Ok((status, Json(view)).into_response())
}

impl GatewayState {
    /// Test hook (the production values come from `GatewayConfig::pools.run_waiters`).
    #[doc(hidden)]
    pub fn with_agent_run_waiters(mut self, total: usize, per_capability: usize) -> Self {
        self.agent_run_waiters = super::permits::AgentRunWaiters::new(total, per_capability);
        self
    }

    /// Long-polls of `GET /v1/agent-runs/:id?wait=` open now (tests).
    #[doc(hidden)]
    pub fn agent_run_waiters_open(&self) -> usize {
        self.agent_run_waiters.open()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(values: &[&[u8]]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for v in values {
            h.append("idempotency-key", HeaderValue::from_bytes(v).unwrap());
        }
        h
    }

    #[test]
    fn idempotency_key_rules() {
        assert_eq!(idempotency_key(&HeaderMap::new()).unwrap(), None);
        for ok in ["a".to_string(), "a".repeat(128), "k!~-_.:".to_string()] {
            assert_eq!(
                idempotency_key(&headers(&[ok.as_bytes()])).unwrap(),
                Some(ok)
            );
        }
        let long = "a".repeat(129);
        let bad: [&[u8]; 5] = [
            b"",
            b"two words",
            "caf\u{e9}".as_bytes(),
            long.as_bytes(),
            b"tab\there",
        ];
        for v in bad {
            assert_eq!(
                idempotency_key(&headers(&[v])),
                Err(Reason::InvalidRequest(KEY_TEXT)),
                "{v:?}"
            );
        }
        assert_eq!(
            idempotency_key(&headers(&[b"one", b"one"])),
            Err(Reason::InvalidRequest(KEY_TEXT))
        );
    }

    fn pairs(query: &str) -> Option<Vec<(String, String)>> {
        let uri: Uri = format!("/v1/agent-runs/x{query}").parse().unwrap();
        query_pairs(&uri, &["wait"])
    }

    #[test]
    fn wait_rules() {
        assert_eq!(parse_wait(&pairs("").unwrap()), Some(0));
        for (q, want) in [
            ("?wait=0", 0),
            ("?wait=00", 0),
            ("?wait=25", 25),
            ("?wait=7", 7),
        ] {
            assert_eq!(parse_wait(&pairs(q).unwrap()), Some(want), "{q}");
        }
        for q in [
            "?wait=26",
            "?wait=",
            "?wait=-1",
            "?wait=1.5",
            "?wait=%2B1",
            "?wait=1000000000",
        ] {
            assert_eq!(parse_wait(&pairs(q).unwrap()), None, "{q}");
        }
        assert!(pairs("?wait=1&wait=2").is_none(), "a repeated key");
        assert!(pairs("?other=1").is_none(), "an unknown key");
    }

    #[test]
    fn wait_decision_table() {
        assert_eq!(wait_decision(true, true), (true, true));
        assert_eq!(wait_decision(false, true), (false, false));
        assert_eq!(wait_decision(true, false), (false, true));
        assert_eq!(wait_decision(false, false), (false, true));
    }

    /// The index of the poll at which a wait started on `seq[0]` returns, if it does (`seq[1..]` are the polled statuses).
    fn returns_at(seq: &[&str]) -> Option<usize> {
        let mut armed = seq[0] != "waiting";
        for (i, status) in seq.iter().enumerate().skip(1) {
            let (now, next) = wait_decision(armed, *status == "waiting");
            if now {
                return Some(i);
            }
            armed = next;
        }
        None
    }

    #[test]
    fn view_json_has_target_scope() {
        assert_eq!(target_scope_json(None), Value::Null);
        let root = Uuid::from_u128(7);
        // A value as jsonb hands it back (members in any order, ports not canonical) is shown re-canonicalised.
        let stored = json!({"targets": [{"ports": [443, 80], "host": "A.example.test"}]});
        let view = target_scope_json(Some(&(root, stored)));
        assert_eq!(
            view,
            json!({"task_id": root, "targets": [{"host": "a.example.test", "ports": [80, 443]}]})
        );
        // A stored value that no longer parses is never shown half-read.
        assert_eq!(
            target_scope_json(Some(&(root, json!({"targets": 1})))),
            Value::Null
        );
    }

    #[test]
    fn wait_sequence_over_statuses() {
        assert_eq!(returns_at(&["running", "running", "waiting"]), Some(2));
        assert_eq!(returns_at(&["running", "waiting"]), Some(1));
        assert_eq!(
            returns_at(&["waiting", "waiting", "waiting", "running", "waiting"]),
            Some(4)
        );
        assert_eq!(returns_at(&["waiting", "waiting", "waiting"]), None);
        assert_eq!(returns_at(&["pending", "running", "waiting"]), Some(2));
        // Within one poll window a decided-and-parked-again run is not seen leaving `waiting`: documented miss.
        assert_eq!(returns_at(&["waiting", "waiting", "waiting"]), None);
    }

    #[test]
    fn list_query_rules() {
        let q = |s: &str| {
            let uri: Uri = format!("/v1/agent-runs{s}").parse().unwrap();
            parse_list_query(&query_pairs(&uri, &["status", "limit", "cursor"]).unwrap())
        };
        let ok = q("").unwrap();
        assert_eq!((ok.status, ok.limit, ok.after), (None, 100, None));
        assert_eq!(q("?limit=500&status=running").unwrap().limit, 500);
        for bad in [
            "?limit=0",
            "?limit=501",
            "?limit=-1",
            "?status=x",
            "?cursor=!!",
            "?cursor=W10",
        ] {
            assert!(q(bad).is_err(), "{bad}");
        }
    }
}
