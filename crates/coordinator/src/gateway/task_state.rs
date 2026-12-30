//! `GET /v1/tasks/:external_id` (a capability reads the state of its own task), `POST /v1/tasks/:external_id/extend`
//! (it moves the deadline of its own running task later) and `POST /v1/tasks/:external_id/cancel` (it ends its own running
//! task as `cancelled`, with an optional reason the tool output rules filter before it is stored).
//!
//! The handler reuses the pipeline pieces of [`super::tasks`], so an unknown id, another capability's id and an erased
//! row all leave through the one shared empty 404. The answer carries the EFFECTIVE status (a running row past its
//! deadline reads `timed_out` before the sweep writes it) and a closed end vocabulary; it never carries the cancel
//! cause, the actor identity, the description, the result or the progress note.

use super::agent_runs_bg::{digits, query_pairs, BAD_CURSOR_TEXT, BAD_LIMIT_TEXT, BAD_QUERY_TEXT};
use super::error::Reason;
use super::permits::Pool;
use super::tasks::{admit_caller, check_id, check_kind_and_via, not_found, Caller, Refusal};
use super::wire::{has_duplicate_top_level_key, read_capped_body_with};
use super::{authenticate, internal, GatewayState};
use crate::admin::pagination::{
    decode_cursor, parse_ts_id, ts_id_key, Page, DEFAULT_LIMIT, MAX_LIMIT,
};
use crate::output_rules::{Hit, Shape, WITHHELD};
use crate::task::cap_notice;
use crate::task::store_result::{record_pass, AuditSubject, Writer};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header::CACHE_CONTROL, HeaderMap, Uri};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::{DateTime, Utc};
use kubeclaw_broker::DelegationClaims;
use kubeclaw_policy::{AuthzRequest, Decision, ResourceRef, Verb};
use kubeclaw_store::task::{
    self, CapabilityCancelOutcome, ExtendOutcome, OwnListStatus, OwnTaskView, ResultFiltered,
    TaskRow, TaskStatus, MAX_DEADLINE_SECONDS,
};
use kubeclaw_store::ChannelInstanceId;
use serde_json::{json, Value};
use std::sync::Arc;
use uuid::Uuid;

/// The `400` text of a `status` that is not one of the five task statuses.
pub(crate) const BAD_TASK_STATUS_TEXT: &str = "invalid_request_error: status must be a task status";

/// Every `end_reason` the read can answer (the notice's seven reasons plus `completed` and `failed`).
pub(crate) const READ_END_REASONS: &[&str] = &[
    "deadline",
    "completed",
    "failed",
    "cancelled",
    "capability_removed",
    "tasks_undeclared",
    "conversation_deleted",
    "refused",
    "other",
];

/// Every non-null `actor` the read can answer.
pub(crate) const READ_ACTORS: &[&str] = &["user", "operator", "capability", "system"];

/// The effective state of one task as the read presents it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskState {
    pub status: &'static str,
    pub ended_at: Option<DateTime<Utc>>,
    pub end_reason: Option<&'static str>,
    pub actor: Option<&'static str>,
}

/// The pure mapping of a stored row to its read. `None` for an erased row (the handler answers the shared 404).
pub(crate) fn state_view(v: &OwnTaskView) -> Option<TaskState> {
    if cap_notice::erased_markers(v.cancelled_by.as_deref(), &v.conversation_ref) {
        return None;
    }
    let deadline = |ended_at| TaskState {
        status: "timed_out",
        ended_at,
        end_reason: Some("deadline"),
        actor: Some("system"),
    };
    Some(match v.status {
        TaskStatus::Running if v.overdue => deadline(None),
        TaskStatus::Running => TaskState {
            status: "running",
            ended_at: None,
            end_reason: None,
            actor: None,
        },
        // The sweep has written the row: its `ended_at` is real. The overdue-running arm above stays null until then.
        TaskStatus::TimedOut => deadline(v.ended_at),
        TaskStatus::Completed => TaskState {
            status: "completed",
            ended_at: v.ended_at,
            end_reason: Some("completed"),
            actor: None,
        },
        TaskStatus::Failed => TaskState {
            status: "failed",
            ended_at: v.ended_at,
            end_reason: Some("failed"),
            actor: None,
        },
        TaskStatus::Cancelled => {
            let (reason, actor) = cap_notice::end_reason_and_actor(
                "cancelled",
                v.cancel_reason.as_deref(),
                v.cancelled_by.as_deref(),
            );
            TaskState {
                status: "cancelled",
                ended_at: v.ended_at,
                end_reason: Some(reason.as_str()),
                actor: Some(actor.as_str()),
            }
        }
    })
}

fn rfc3339(t: Option<DateTime<Utc>>) -> Value {
    t.map_or(Value::Null, |t| Value::String(t.to_rfc3339()))
}

pub(crate) async fn get_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match get_run(&state, &external_id, &headers).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn get_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: &HeaderMap,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task read refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    let view = task::own_view(&state.pool, &caller.capability, external_id)
        .await
        .map_err(internal("gateway task read failed"))?;
    let Some(view) = view else {
        return Err(not_found(state, &claims, &caller).await);
    };
    let Some(s) = state_view(&view) else {
        return Err(not_found(state, &claims, &caller).await);
    };
    let body = item_json(&view, &s);
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// The one function that builds the object of the read and of a list item: `external_id`, `status`, `deadline_at`,
/// `ended_at`, `end_reason`, `actor`. The vocabulary is closed in release builds too: a value outside it reads as
/// `other` / `system`, never as stored.
pub(crate) fn item_json(view: &OwnTaskView, s: &TaskState) -> Value {
    let end_reason = s.end_reason.map(|r| {
        if READ_END_REASONS.contains(&r) {
            r
        } else {
            "other"
        }
    });
    let actor = s.actor.map(|a| {
        if READ_ACTORS.contains(&a) {
            a
        } else {
            "system"
        }
    });
    json!({
        "external_id": view.external_id,
        "status": s.status,
        "deadline_at": view.deadline_at.to_rfc3339(),
        "ended_at": rfc3339(s.ended_at),
        "end_reason": end_reason,
        "actor": actor,
    })
}

/// The only query keys of the list.
const LIST_KEYS: [&str; 3] = ["status", "limit", "cursor"];

/// `status`, `limit` and `cursor` of a list request, validated.
struct ListQuery {
    status: Option<OwnListStatus>,
    limit: i64,
    after: Option<(DateTime<Utc>, Uuid)>,
}

/// First fault wins, in the order `status`, `limit`, `cursor` (the key set is judged earlier by `query_pairs`).
fn parse_list_query(pairs: &[(String, String)]) -> Result<ListQuery, &'static str> {
    let value = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let status = match value("status") {
        None => None,
        Some(s) => Some(OwnListStatus::parse(s).ok_or(BAD_TASK_STATUS_TEXT)?),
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

/// `GET /v1/tasks`: the calling capability's own tasks, newest first. Auth first, query second; no audit row, no probe
/// limiter and no 404.
pub(crate) async fn list_handler(
    State(state): State<Arc<GatewayState>>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    match list_run(&state, &headers, &uri).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

async fn list_run(
    state: &Arc<GatewayState>,
    headers: &HeaderMap,
    uri: &Uri,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task list refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    let pairs = query_pairs(uri, &LIST_KEYS).ok_or(Reason::InvalidRequest(BAD_QUERY_TEXT))?;
    let q = parse_list_query(&pairs).map_err(Reason::InvalidRequest)?;
    let rows = task::own_list(
        &state.pool,
        &caller.capability,
        q.status,
        q.after,
        q.limit + 1,
    )
    .await
    .map_err(internal("gateway task list failed"))?;
    let page = Page::from_probe(rows, q.limit, |v| ts_id_key(v.created_at, v.id.0));
    // A row the read would answer 404 for is never listed (defence in depth beside the query's own predicate).
    let items: Vec<Value> = page
        .items
        .iter()
        .filter_map(|v| state_view(v).map(|s| item_json(v, &s)))
        .collect();
    let body = json!({"items": items, "next_cursor": page.next_cursor});
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// Body cap of `extend`: one small member.
pub(crate) const EXTEND_BODY_CAP_BYTES: usize = 1024;

const DEADLINE_RANGE: &str =
    "invalid_deadline: deadline_seconds must be an integer from 1 to 604800";
const DEADLINE_EARLIER: &str =
    "invalid_deadline: the new deadline cannot be earlier than the current one";

/// The shape of the extend body, in memory, before any database access: a JSON object with no repeated top-level key and a
/// `deadline_seconds` member, returned untyped (its value is judged by [`check_deadline`] only after the task is found and
/// known to be running). Order: not JSON, not an object, duplicate key, missing member.
pub(crate) fn parse_extend_body(body: &[u8]) -> Result<Value, Reason> {
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    obj.get("deadline_seconds")
        .cloned()
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: deadline_seconds is required",
        ))
}

/// The requested number of seconds since creation: a JSON integer in `1..=MAX_DEADLINE_SECONDS` whose deadline
/// (`created_at + n`) is not earlier than the current one.
pub(crate) fn check_deadline(
    created_at: DateTime<Utc>,
    current: DateTime<Utc>,
    member: &Value,
) -> Result<u64, Reason> {
    let n = member
        .as_u64()
        .filter(|n| (1..=MAX_DEADLINE_SECONDS).contains(n))
        .ok_or(Reason::InvalidRequest(DEADLINE_RANGE))?;
    let secs = i64::try_from(n).map_err(|_| Reason::InvalidRequest(DEADLINE_RANGE))?;
    if created_at + chrono::Duration::seconds(secs) < current {
        return Err(Reason::InvalidRequest(DEADLINE_EARLIER));
    }
    Ok(n)
}

/// The answer to the guarded write: the extended row, or the refusal for a task that ended (409) or whose deadline a
/// concurrent extension moved past this value (400).
pub(crate) fn extend_response(outcome: ExtendOutcome) -> Result<TaskRow, Reason> {
    match outcome {
        ExtendOutcome::Extended(row) => Ok(row),
        ExtendOutcome::NotLive => Err(Reason::TaskNotRunning),
        ExtendOutcome::Earlier => Err(Reason::InvalidRequest(DEADLINE_EARLIER)),
    }
}

/// The task's user must still be active and still hold `invoke capability:<task capability>` (the grant a task-mode call
/// needs), judged by the policy engine's dry run (no audit row per call). Otherwise `409 task_not_running`.
async fn ensure_user_may_still_run(state: &GatewayState, view: &OwnTaskView) -> Result<(), Reason> {
    let live = task::running_task(&state.pool, view.id)
        .await
        .map_err(internal("gateway task extend failed"))?
        .ok_or(Reason::TaskNotRunning)?;
    let eval = state
        .policy
        .evaluate(&AuthzRequest {
            principal: live.principal,
            verb: Verb::Invoke,
            resource: ResourceRef(format!("capability:{}", live.capability)),
            channel: Some(ChannelInstanceId(live.channel_instance.clone())),
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .map_err(internal("gateway task extend failed"))?;
    if eval.principal_active && matches!(eval.decision, Decision::Allow) {
        Ok(())
    } else {
        Err(Reason::TaskNotRunning)
    }
}

pub(crate) async fn extend_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match extend_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

/// Refusal order: the body shape (400, no row read), unknown or foreign or erased (404), not running (409), the value (400).
async fn extend_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task extend refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    let bytes = read_capped_body_with(state, &headers, body, EXTEND_BODY_CAP_BYTES).await?;
    let member = parse_extend_body(&bytes)?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    let view = task::own_view(&state.pool, &caller.capability, external_id)
        .await
        .map_err(internal("gateway task extend failed"))?;
    let Some(view) = view.filter(|v| state_view(v).is_some()) else {
        return Err(not_found(state, &claims, &caller).await);
    };
    if view.status != TaskStatus::Running || view.overdue {
        return Err(Reason::TaskNotRunning.into());
    }
    ensure_user_may_still_run(state, &view).await?;
    let seconds = check_deadline(view.created_at, view.deadline_at, &member)?;
    let outcome = task::extend_deadline(&state.pool, view.id, seconds)
        .await
        .map_err(internal("gateway task extend failed"))?;
    let row = extend_response(outcome)?;
    // One extension audit row per task per minute: the extension itself always applies.
    if row.deadline_at != view.deadline_at
        && state
            .extend_audit_limiter
            .try_take(&view.id.0.to_string(), std::time::Instant::now())
    {
        crate::task::audit_task(
            &state.pool,
            &row,
            "allow",
            &format!("task deadline extended by capability {}", row.capability),
        )
        .await;
    }
    let body = json!({"deadline_at": row.deadline_at.to_rfc3339()});
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

/// Body cap of `cancel`: the progress cap.
pub(crate) const CANCEL_BODY_CAP_BYTES: usize = super::tasks::PROGRESS_BODY_CAP_BYTES;

/// The `400` text of a reason outside the description rule.
const CANCEL_REASON_TEXT: &str =
    "invalid_request_error: reason must be 1 to 200 characters with no control characters";

/// The cancel body, in memory, before any database access. Zero bytes is no reason; otherwise a JSON object whose only
/// member is an optional `reason` string, trimmed, that satisfies the description rule. Order: not JSON, not an object,
/// duplicate key, unknown member, not a string, the description rule.
pub(crate) fn parse_cancel_body(body: &[u8]) -> Result<Option<String>, Reason> {
    if body.is_empty() {
        return Ok(None);
    }
    let v: Value = serde_json::from_slice(body)
        .map_err(|_| Reason::InvalidRequest("invalid_request_error: body is not valid JSON"))?;
    let obj = v.as_object().ok_or(Reason::InvalidRequest(
        "invalid_request_error: body must be a JSON object",
    ))?;
    if has_duplicate_top_level_key(body) {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: duplicate keys in the request body",
        ));
    }
    if obj.keys().any(|k| k != "reason") {
        return Err(Reason::InvalidRequest(
            "invalid_request_error: unknown field in the request body",
        ));
    }
    let Some(member) = obj.get("reason") else {
        return Ok(None);
    };
    let reason = member
        .as_str()
        .ok_or(Reason::InvalidRequest(
            "invalid_request_error: reason must be a string",
        ))?
        .trim();
    if !task::valid_description(reason) {
        return Err(Reason::InvalidRequest(CANCEL_REASON_TEXT));
    }
    Ok(Some(reason.to_string()))
}

pub(crate) async fn cancel_handler(
    State(state): State<Arc<GatewayState>>,
    Path(external_id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match cancel_run(&state, &external_id, headers, body).await {
        Ok(resp) => resp,
        Err(refusal) => refusal.into_response(),
    }
}

/// Refusal order: the body (400, no row read), unknown or foreign or erased (404), ended or overdue (409). The reason goes
/// through the tool output rules before the write; the store writes the cancel and its audit row in one transaction.
/// Unlike `extend`, the route does not re-check that the user may still run or that the grant holds: cancelling lends no
/// time, so a disabled user's task is cancelled and its follow-up is refused at delivery.
async fn cancel_run(
    state: &Arc<GatewayState>,
    external_id: &str,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    let pre_auth = state.take_pre_auth()?;
    let claims = authenticate(state, &headers).inspect_err(|r| {
        tracing::warn!(
            reason = r.code(),
            "gateway task cancel refused before a verified principal"
        );
    })?;
    let _permit = state.take_route(Pool::Other, &claims)?;
    drop(pre_auth);
    check_id(external_id)?;
    let identity = check_kind_and_via(state, &claims, "task-probe").await?;
    let bytes = read_capped_body_with(state, &headers, body, CANCEL_BODY_CAP_BYTES).await?;
    let reason = parse_cancel_body(&bytes)?;
    let caller = admit_caller(state, &claims, identity, |u| u.tasks).await?;
    let found =
        task::find_by_external_id(&state.pool, "capability", &caller.capability, external_id)
            .await
            .map_err(internal("gateway task cancel failed"))?;
    let Some(row) = found.filter(|r| !cap_notice::is_erased(r)) else {
        return Err(not_found(state, &claims, &caller).await);
    };
    // An ended row is refused before the scan; an overdue one (and a race) is refused by the store, on the database clock.
    if row.status != TaskStatus::Running {
        return Err(Reason::TaskNotRunning.into());
    }
    let note = filter_reason(state, &row, reason).await;
    let outcome = task::cancel_by_capability(
        &state.pool,
        &caller.capability,
        external_id,
        note.text.as_deref(),
        note.filtered,
    )
    .await
    .map_err(internal("gateway task cancel failed"))?;
    let row = match outcome {
        CapabilityCancelOutcome::Cancelled(row) => row,
        CapabilityCancelOutcome::NotRunning => return Err(Reason::TaskNotRunning.into()),
        CapabilityCancelOutcome::NotFound => return Err(not_found(state, &claims, &caller).await),
    };
    note.record(state, &row).await;
    cancel_answer(state, &claims, &caller, &row).await
}

/// The reason as the tool output rules left it, with what the audit rows of the pass need.
struct CancelNote {
    text: Option<String>,
    tool: Option<String>,
    hits: Vec<Hit>,
    overrun: bool,
    /// The redaction left a string the description rule refuses, so the fixed withheld text was stored.
    unfit: bool,
    /// What the rules did to the reason, as the row stores it: `Withheld` whenever the stored text is the fixed withheld text.
    filtered: ResultFiltered,
}

/// Scans the reason as plain text with the rules of the task's tool. A withhold, a non-text result and a redaction that
/// leaves the description rule are all stored as the fixed withheld text: never the raw reason.
async fn filter_reason(state: &GatewayState, row: &TaskRow, reason: Option<String>) -> CancelNote {
    let tool = Writer::for_row(row).tool;
    let Some(reason) = reason else {
        return CancelNote {
            text: None,
            tool,
            hits: Vec::new(),
            overrun: false,
            unfit: false,
            filtered: ResultFiltered::None,
        };
    };
    let applied = state
        .output_rules()
        .apply(Value::String(reason), Shape::Plain, tool.as_deref())
        .await;
    let valid = match &applied.value {
        Value::String(s) => Some(task::valid_description(s)),
        _ => None,
    };
    let unfit = valid == Some(false);
    let fit = valid == Some(true);
    let filtered = if fit {
        applied.filtered.stored()
    } else {
        ResultFiltered::Withheld
    };
    let text = match applied.value {
        Value::String(s) if fit => s,
        _ => WITHHELD.to_string(),
    };
    CancelNote {
        text: Some(text),
        tool,
        hits: applied.hits,
        overrun: applied.overrun,
        unfit,
        filtered,
    }
}

impl CancelNote {
    /// The audit rows of the pass, after the cancel committed (best effort, as for a completion).
    async fn record(&self, state: &GatewayState, row: &TaskRow) {
        let subject = AuditSubject {
            principal: Some(row.principal.0),
            subject: format!("task:{}", row.id.0),
            tool: self.tool.clone(),
            agent_run: None,
        };
        record_pass(
            &state.pool,
            self.tool.as_deref(),
            &self.hits,
            self.overrun,
            &subject,
        )
        .await;
        if self.unfit {
            crate::task::store_result::record_cap_withhold(
                &state.pool,
                &subject,
                self.tool.as_deref().unwrap_or("-"),
                &format!(
                    "task:{} reason over the stored length after redaction",
                    row.id.0
                ),
            )
            .await;
        }
    }
}

/// The `200`: the read's object of the cancelled task, read fresh; then the task's activity settles.
async fn cancel_answer(
    state: &GatewayState,
    claims: &DelegationClaims,
    caller: &Caller,
    row: &TaskRow,
) -> Result<Response, Refusal> {
    let view = task::own_view(&state.pool, &caller.capability, &row.external_id)
        .await
        .map_err(internal("gateway task cancel failed"))?;
    let Some((view, s)) = view.and_then(|v| state_view(&v).map(|s| (v, s))) else {
        return Err(not_found(state, claims, caller).await);
    };
    if let Some(hub) = state.activity() {
        crate::task::report_task_settled(hub, row);
    }
    let body = item_json(&view, &s);
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use kubeclaw_store::task::TaskId;

    fn view(
        status: TaskStatus,
        overdue: bool,
        reason: Option<&str>,
        by: Option<&str>,
        conv: &str,
    ) -> OwnTaskView {
        let now = Utc::now();
        OwnTaskView {
            id: TaskId(uuid::Uuid::nil()),
            external_id: "t".into(),
            status,
            overdue,
            created_at: now - Duration::hours(1),
            deadline_at: now,
            ended_at: (status != TaskStatus::Running).then_some(now),
            cancel_reason: reason.map(str::to_string),
            cancelled_by: by.map(str::to_string),
            conversation_ref: conv.into(),
        }
    }

    #[test]
    fn state_view_table() {
        let v = view(TaskStatus::Running, false, None, None, "c");
        assert_eq!(
            state_view(&v).unwrap(),
            TaskState {
                status: "running",
                ended_at: None,
                end_reason: None,
                actor: None
            }
        );
        let v = view(TaskStatus::Running, true, None, None, "c");
        assert_eq!(
            state_view(&v).unwrap(),
            TaskState {
                status: "timed_out",
                ended_at: None,
                end_reason: Some("deadline"),
                actor: Some("system")
            }
        );
        let v = view(TaskStatus::TimedOut, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("timed_out", v.ended_at, Some("deadline"), Some("system"))
        );
        let v = view(TaskStatus::Completed, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("completed", v.ended_at, Some("completed"), None)
        );
        let v = view(TaskStatus::Failed, false, None, None, "c");
        let s = state_view(&v).unwrap();
        assert_eq!(
            (s.status, s.ended_at, s.end_reason, s.actor),
            ("failed", v.ended_at, Some("failed"), None)
        );
        // Every cancel cause goes through the notice's mapping and its result is copied.
        let causes: Vec<(Option<&str>, Option<&str>)> = vec![
            (Some("cancelled"), Some("tool:u")),
            (Some("cancelled"), Some("api:u")),
            (Some("cancelled"), Some("admin:u")),
            (Some("cancelled"), Some("capability:x")),
            (
                Some("capability_removed"),
                Some("system:capability_removed"),
            ),
            (Some("tasks_undeclared"), Some("system:tasks_undeclared")),
            (
                Some("conversation_deleted"),
                Some("system:conversation_deleted"),
            ),
            (Some("quota"), Some("system:quota")),
            (Some("anonymous"), Some("system:anonymous")),
            (Some("task_limit"), Some("system:task_limit")),
            (Some("parent_ended"), Some("system:parent_ended")),
            (Some("cancelled"), Some("capability-self:echo")),
            (Some("cancelled"), Some("capability:echo")),
            (None, None),
        ];
        for (reason, by) in causes {
            let v = view(TaskStatus::Cancelled, false, reason, by, "c");
            let (r, a) = cap_notice::end_reason_and_actor("cancelled", reason, by);
            let s = state_view(&v).unwrap();
            assert_eq!(s.status, "cancelled");
            assert_eq!(s.ended_at, v.ended_at);
            assert_eq!(s.end_reason, Some(r.as_str()), "{reason:?} {by:?}");
            assert_eq!(s.actor, Some(a.as_str()), "{reason:?} {by:?}");
        }
    }

    #[test]
    fn an_erased_row_has_no_view() {
        for (by, conv) in [
            (Some("system:principal_erased"), "c"),
            (Some("self:u"), "c"),
            (Some("admin:u"), "erased:principal"),
        ] {
            let v = view(TaskStatus::Cancelled, false, Some("cancelled"), by, conv);
            assert!(state_view(&v).is_none(), "{by:?} {conv}");
        }
        for by in ["admin:u", "tool:u"] {
            let v = view(
                TaskStatus::Cancelled,
                false,
                Some("cancelled"),
                Some(by),
                "c",
            );
            assert!(state_view(&v).is_some(), "{by}");
        }
    }

    #[test]
    fn the_read_vocabulary_is_closed() {
        let mut reasons = std::collections::BTreeSet::new();
        let mut actors = std::collections::BTreeSet::new();
        for status in TaskStatus::ALL {
            for overdue in [false, true] {
                for reason in [
                    None,
                    Some("cancelled"),
                    Some("capability_removed"),
                    Some("tasks_undeclared"),
                    Some("conversation_deleted"),
                    Some("quota"),
                    Some("anonymous"),
                    Some("task_limit"),
                    Some("parent_ended"),
                    Some("zzz"),
                ] {
                    for by in [
                        None,
                        Some("tool:u"),
                        Some("api:u"),
                        Some("admin:u"),
                        Some("system:x"),
                        Some("capability:x"),
                    ] {
                        let v = view(*status, overdue, reason, by, "c");
                        let s = state_view(&v).unwrap();
                        if let Some(r) = s.end_reason {
                            reasons.insert(r);
                        }
                        if let Some(a) = s.actor {
                            actors.insert(a);
                        }
                    }
                }
            }
        }
        for r in &reasons {
            assert!(READ_END_REASONS.contains(r), "{r}");
        }
        for a in &actors {
            assert!(READ_ACTORS.contains(a), "{a}");
        }
        // The notice's reasons are a subset of the read's.
        for r in [
            cap_notice::EndReason::Deadline,
            cap_notice::EndReason::Cancelled,
            cap_notice::EndReason::CapabilityRemoved,
            cap_notice::EndReason::TasksUndeclared,
            cap_notice::EndReason::ConversationDeleted,
            cap_notice::EndReason::Refused,
            cap_notice::EndReason::Other,
        ] {
            assert!(READ_END_REASONS.contains(&r.as_str()), "{}", r.as_str());
        }
        assert!(READ_ACTORS.contains(&"capability"));
    }

    #[test]
    fn parse_cancel_body_table() {
        let texts = [
            "invalid_request_error: body is not valid JSON",
            "invalid_request_error: body must be a JSON object",
            "invalid_request_error: duplicate keys in the request body",
            "invalid_request_error: unknown field in the request body",
            "invalid_request_error: reason must be a string",
            "invalid_request_error: reason must be 1 to 200 characters with no control characters",
        ];
        let refused = |b: &[u8]| match parse_cancel_body(b) {
            Err(Reason::InvalidRequest(t)) => t,
            other => panic!("{:?}: {other:?}", String::from_utf8_lossy(b)),
        };
        let reason = |b: &str| parse_cancel_body(b.as_bytes()).unwrap();
        // No reason.
        assert_eq!(reason(""), None);
        assert_eq!(reason("{}"), None);
        assert_eq!(reason(" { } "), None);
        // A reason, trimmed.
        assert_eq!(reason(r#"{"reason":"x"}"#), Some("x".to_string()));
        assert_eq!(reason(r#"{"reason":" x "}"#), Some("x".to_string()));
        assert_eq!(reason(r#"{"reason":"\tx\n"}"#), Some("x".to_string()));
        // Each text, in order; a body with two faults answers the earlier one.
        let table: [(&[u8], usize); 20] = [
            (b"nope", 0),
            (b" ", 0),
            (b"{\"reason\": \"\xff\"}", 0),
            (b"[{\"reason\": \"x\"}]", 1),
            (b"\"x\"", 1),
            (b"null", 1),
            (b"{\"reason\": 1, \"reason\": 2}", 2),
            (b"{\"reason\": \"x\", \"Reason\": \"y\"}", 2),
            (b"{\"why\": 1, \"why\": 2}", 2),
            (b"{\"reason\": \"x\", \"why\": 1}", 3),
            (b"{\"reason\": 1, \"why\": 1}", 3),
            (b"{\"reason\": null}", 4),
            (b"{\"reason\": 7}", 4),
            (b"{\"reason\": [\"x\"]}", 4),
            (b"{\"reason\": \"   \"}", 5),
            (b"{\"reason\": \"\"}", 5),
            (b"{\"reason\": \"a\\u0007b\"}", 5),
            (b"{\"reason\": \"a\\nb\"}", 5),
            (b"{\"reason\": \"a\\u2028b\"}", 5),
            (b"{\"reason\": \"a\\u0000b\"}", 5),
        ];
        for (body, i) in table {
            assert_eq!(
                refused(body),
                texts[i],
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
        // 200 characters pass and 201 do not, counted in characters (multibyte: more than 200 bytes).
        for c in ["x", "\u{e9}", "\u{1f600}"] {
            let ok = c.repeat(200);
            assert_eq!(
                reason(&json!({ "reason": ok }).to_string()),
                Some(ok.clone()),
                "{c}"
            );
            let long = c.repeat(201);
            assert_eq!(
                refused(json!({ "reason": long }).to_string().as_bytes()),
                texts[5],
                "{c}"
            );
        }
        // Padding does not count: the trimmed text is judged.
        let padded = format!("  {}  ", "x".repeat(200));
        assert_eq!(
            reason(&json!({ "reason": padded }).to_string()),
            Some("x".repeat(200))
        );
        assert_eq!(CANCEL_BODY_CAP_BYTES, 4 * 1024);
    }

    #[test]
    fn parse_extend_body_table() {
        let refused_body = |b: &str| {
            assert!(
                matches!(
                    parse_extend_body(b.as_bytes()),
                    Err(Reason::InvalidRequest(_))
                ),
                "{b}"
            )
        };
        refused_body("nope");
        refused_body("[1]");
        refused_body(r#"{"deadline_seconds": 1, "deadline_seconds": 2}"#);
        refused_body("{}");
        refused_body(r#"{"other": 1}"#);
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": 3600}"#).unwrap(),
            json!(3600)
        );
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": 3600, "extra": true}"#).unwrap(),
            json!(3600)
        );
        // The member stays untyped here.
        assert_eq!(
            parse_extend_body(br#"{"deadline_seconds": "x"}"#).unwrap(),
            json!("x")
        );
    }

    #[test]
    fn check_deadline_table() {
        let created = Utc::now() - Duration::hours(2);
        let current = created + Duration::seconds(3600);
        for n in [3600, 3601, 604_800] {
            assert_eq!(check_deadline(created, current, &json!(n)), Ok(n as u64));
        }
        let range = Err(Reason::InvalidRequest(DEADLINE_RANGE));
        for v in [
            json!(0),
            json!(604_801),
            json!(3600.0),
            json!("3600"),
            json!(null),
            json!(-1),
            json!(true),
        ] {
            assert_eq!(check_deadline(created, current, &v), range, "{v}");
        }
        assert_eq!(
            check_deadline(created, current, &json!(3599)),
            Err(Reason::InvalidRequest(DEADLINE_EARLIER))
        );
        // 1 and the maximum are accepted when not earlier than the current deadline.
        assert_eq!(
            check_deadline(created, created + Duration::seconds(1), &json!(1)),
            Ok(1)
        );
    }

    #[test]
    fn the_two_deadline_refusals_have_the_code_invalid_deadline() {
        assert_eq!(
            Reason::InvalidRequest(DEADLINE_RANGE).code(),
            "invalid_deadline"
        );
        assert_eq!(
            Reason::InvalidRequest(DEADLINE_EARLIER).code(),
            "invalid_deadline"
        );
    }

    #[test]
    fn extend_response_returns_the_extended_row() {
        let now = Utc::now();
        let row = TaskRow {
            id: TaskId(uuid::Uuid::nil()),
            source: "capability".into(),
            capability: "echo".into(),
            external_id: "x".into(),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::nil()),
            channel_instance: "c".into(),
            conversation_ref: "r".into(),
            conversation_id: None,
            origin_turn_id: "t".into(),
            description: "d".into(),
            status: TaskStatus::Running,
            delivery: kubeclaw_store::task::DeliveryStatus::None,
            delivery_attempts: 0,
            delivery_reason: None,
            next_attempt_at: None,
            created_at: now,
            deadline_at: now,
            ended_at: None,
            delivered_at: None,
            cancelled_by: None,
            cancel_reason: None,
            result_is_error: None,
            result_preview: None,
            result_content: None,
            result_filtered: kubeclaw_store::task::ResultFiltered::None,
            nested_calls: 0,
            cap_notified_at: None,
            cap_notify_attempts: 0,
            cap_notify_next_at: None,
            notice_sent_at: None,
            progress_note: None,
            progress_at: None,
            cancel_note: None,
            origin_tool: None,
            group_id: None,
            result_pruned_at: None,
            parent_task_id: None,
            budget_tokens: None,
            budget_cost_microusd: None,
            spent_tokens: 0,
            spent_cost_microusd: 0,
            username: None,
        };
        let got = extend_response(ExtendOutcome::Extended(row.clone())).unwrap();
        assert_eq!(got.id, row.id);
        assert_eq!(got.deadline_at, row.deadline_at);
    }

    #[test]
    fn extend_response_maps_every_outcome() {
        assert_eq!(
            extend_response(ExtendOutcome::NotLive).unwrap_err(),
            Reason::TaskNotRunning
        );
        assert_eq!(
            extend_response(ExtendOutcome::Earlier).unwrap_err(),
            Reason::InvalidRequest(DEADLINE_EARLIER)
        );
    }

    type Position = (DateTime<Utc>, Uuid);

    fn parse_query(
        q: &str,
    ) -> Result<(Option<OwnListStatus>, i64, Option<Position>), &'static str> {
        let uri: Uri = format!(
            "/v1/tasks{}",
            if q.is_empty() {
                String::new()
            } else {
                format!("?{q}")
            }
        )
        .parse()
        .unwrap();
        let pairs = query_pairs(&uri, &LIST_KEYS).ok_or(BAD_QUERY_TEXT)?;
        parse_list_query(&pairs).map(|q| (q.status, q.limit, q.after))
    }

    #[test]
    fn list_query_table() {
        let when = Utc::now();
        let id = Uuid::new_v4();
        let cursor = crate::admin::pagination::encode_cursor(&ts_id_key(when, id));
        // Defaults and bounds.
        assert_eq!(parse_query("").unwrap(), (None, 100, None));
        assert_eq!(parse_query("limit=1").unwrap().1, 1);
        assert_eq!(parse_query("limit=500").unwrap().1, 500);
        // The shared digit helper accepts leading zeros up to six characters; pinned as it is.
        assert_eq!(parse_query("limit=0100").unwrap().1, 100);
        for (name, want) in [
            ("running", OwnListStatus::Running),
            ("completed", OwnListStatus::Completed),
            ("failed", OwnListStatus::Failed),
            ("cancelled", OwnListStatus::Cancelled),
            ("timed_out", OwnListStatus::TimedOut),
        ] {
            assert_eq!(
                parse_query(&format!("status={name}")).unwrap().0,
                Some(want)
            );
        }
        // A cursor encodes and decodes to the same position (microsecond precision of the encoding).
        let (_, _, after) = parse_query(&format!("cursor={cursor}")).unwrap();
        let (t, i) = after.unwrap();
        assert_eq!((t.timestamp_micros(), i), (when.timestamp_micros(), id));
        // The key set.
        for q in [
            "status=running&status=failed",
            "limit=1&limit=2",
            "capability=x",
            "user=x",
            "since=x",
            "id=x",
            "bogus",
            "status=running&capability=x",
        ] {
            assert_eq!(parse_query(q), Err(BAD_QUERY_TEXT), "{q}");
        }
        for q in [
            "status=bogus",
            "status=",
            "status=Running",
            "status=running%20",
        ] {
            assert_eq!(parse_query(q), Err(BAD_TASK_STATUS_TEXT), "{q}");
        }
        for q in [
            "limit=0",
            "limit=501",
            "limit=-1",
            "limit=1.5",
            "limit=abc",
            "limit=",
            "limit=9999999",
        ] {
            assert_eq!(parse_query(q), Err(BAD_LIMIT_TEXT), "{q}");
        }
        let not_a_position = crate::admin::pagination::encode_cursor(&["x".to_string()]);
        for q in [
            "cursor=!!!",
            "cursor=",
            "cursor=AAAA".to_string().as_str(),
            &format!("cursor={not_a_position}"),
        ] {
            assert_eq!(parse_query(q), Err(BAD_CURSOR_TEXT), "{q}");
        }
        // First fault wins, in the order key set, status, limit, cursor.
        assert_eq!(
            parse_query("status=x&limit=0&cursor=!"),
            Err(BAD_TASK_STATUS_TEXT)
        );
        assert_eq!(parse_query("limit=0&cursor=!"), Err(BAD_LIMIT_TEXT));
        assert_eq!(
            parse_query("cursor=!&limit=0&status=x&since=1"),
            Err(BAD_QUERY_TEXT)
        );
        // The texts.
        assert_eq!(
            BAD_TASK_STATUS_TEXT,
            "invalid_request_error: status must be a task status"
        );
        assert_eq!(
            BAD_LIMIT_TEXT,
            "invalid_request_error: limit must be an integer from 1 to 500"
        );
        assert_eq!(
            BAD_CURSOR_TEXT,
            "invalid_request_error: the cursor is not valid"
        );
        assert_eq!(
            BAD_QUERY_TEXT,
            "invalid_request_error: the query string is not valid"
        );
    }

    #[test]
    fn item_is_the_read_object() {
        for status in TaskStatus::ALL {
            let v = view(*status, false, Some("cancelled"), Some("admin:u"), "c");
            let s = state_view(&v).unwrap();
            let item = item_json(&v, &s);
            let mut keys: Vec<&str> = item
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            keys.sort();
            assert_eq!(
                keys,
                [
                    "actor",
                    "deadline_at",
                    "end_reason",
                    "ended_at",
                    "external_id",
                    "status"
                ]
            );
            assert_eq!(item["external_id"], "t");
            assert_eq!(item["status"], s.status);
        }
    }

    #[test]
    fn read_actors_contains_capability_and_item_json_keeps_it() {
        assert_eq!(READ_ACTORS, ["user", "operator", "capability", "system"]);
        let v = view(
            TaskStatus::Cancelled,
            false,
            Some("cancelled"),
            Some("capability-self:echo"),
            "c",
        );
        let s = state_view(&v).unwrap();
        assert_eq!(s.actor, Some("capability"));
        assert_eq!(item_json(&v, &s)["actor"], "capability");
    }

    #[test]
    fn item_vocabulary_is_closed() {
        let v = view(TaskStatus::Cancelled, false, None, None, "c");
        let s = TaskState {
            status: "cancelled",
            ended_at: None,
            end_reason: Some("zzz"),
            actor: Some("capability"),
        };
        let item = item_json(&v, &s);
        assert_eq!(item["end_reason"], "other");
        assert_eq!(item["actor"], "capability");
        let s = TaskState {
            actor: Some("robot"),
            ..s
        };
        assert_eq!(item_json(&v, &s)["actor"], "system");
        let s = TaskState {
            end_reason: Some("deadline"),
            actor: Some("operator"),
            ..s
        };
        let item = item_json(&v, &s);
        assert_eq!(
            (item["end_reason"].as_str(), item["actor"].as_str()),
            (Some("deadline"), Some("operator"))
        );
        let s = TaskState {
            end_reason: None,
            actor: None,
            ..s
        };
        let item = item_json(&v, &s);
        assert!(item["end_reason"].is_null() && item["actor"].is_null());
    }

    #[test]
    fn status_clause_table_matches_effective_status() {
        let all = [
            OwnListStatus::Running,
            OwnListStatus::Completed,
            OwnListStatus::Failed,
            OwnListStatus::Cancelled,
            OwnListStatus::TimedOut,
        ];
        // The clause text of each filter, judged on a stored row; an unknown clause fails the test.
        let admits = |f: OwnListStatus, v: &OwnTaskView| match f.clause() {
            "status = 'running' AND deadline_at > now()" => {
                v.status == TaskStatus::Running && !v.overdue
            }
            "status = 'completed'" => v.status == TaskStatus::Completed,
            "status = 'failed'" => v.status == TaskStatus::Failed,
            "status = 'cancelled'" => v.status == TaskStatus::Cancelled,
            "(status = 'timed_out' OR (status = 'running' AND deadline_at <= now()))" => {
                v.status == TaskStatus::TimedOut || (v.status == TaskStatus::Running && v.overdue)
            }
            other => panic!("unknown clause {other}"),
        };
        for (status, overdue) in [
            (TaskStatus::Running, false),
            (TaskStatus::Running, true),
            (TaskStatus::TimedOut, false),
            (TaskStatus::Completed, false),
            (TaskStatus::Failed, false),
            (TaskStatus::Cancelled, false),
        ] {
            let v = view(status, overdue, Some("cancelled"), Some("admin:u"), "c");
            let effective = state_view(&v).unwrap().status;
            let admitting: Vec<&str> = all
                .iter()
                .filter(|f| admits(**f, &v))
                .map(|f| f.as_str())
                .collect();
            assert_eq!(admitting, [effective], "{status:?} overdue={overdue}");
        }
    }
}
