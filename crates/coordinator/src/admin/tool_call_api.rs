//! Direct tool calls on the admin listener (docs/specs/2026-12-05-v2-tool-call-api.md): an authenticated user runs ONE tool call with
//! given arguments, with no model in between, and reads, lists, cancels and deletes their OWN calls.
//!
//! - `POST /v1/tool-calls`, `GET /v1/tool-calls`, `GET /v1/tool-calls/:id[?wait=0..25]`, `POST /v1/tool-calls/:id/cancel`,
//!   `DELETE /v1/tool-calls/:id`.
//! - A tool call IS an API run (`admin::agent_run_api`) of the reserved profile `kubeclaw-tool-call`, whose "model" is the in-process
//!   `llm::direct::DirectCallProvider`. So the call takes the same path as a tool call a model makes in a run: the user's grants and
//!   the API channel's ceiling, the argument schema, the `tool_invocation` quota, the argument guards, the approval gate (parking the
//!   call when the start said `approvals: true`), the Job behind the broker, the output rules and the audit. Read, list, cancel and
//!   delete are the run handlers, restricted to this kind (an agent run's id is a 404 here and the reverse).
//! - A start needs `invoke api:tool_calls` (user and channel ceiling) and the same switch as the runs API (`KUBECLAW_AGENT_RUN_API`).
//! - A tool-call KEY (a key created with `tools`) authenticates only these routes, and only starts for the tools it names; reads,
//!   cancels and deletes of the user's calls are not narrowed by the scope.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use kubeclaw_store::agent_run::{ApiRun, RunStatus};
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::agent_run_api::{self as runs, Kind, RunResult};
use super::error::AdminError;
use super::strict::{self, AdminPath, NoBody, NoParams};
use super::{AdminState, Credential};
use crate::llm::direct::{parse_direct_task, DirectResult};
use crate::turn::agent::api::{ApiRefusal, ApiStartOutcome, ApiStartRequest};
use crate::turn::agent::{run_metrics, validate_tool_call_start, TOOL_NOT_AVAILABLE};

/// The path prefix of these routes: the only paths a tool-call key authenticates (`admin::access::enforce`).
pub(crate) const PATH_PREFIX: &str = "/v1/tool-calls";

/// Session or API key; own calls only; a start needs the `api:tool_calls` invoke grant and, with a tool-call key, a tool the key names.
const TOOL_CALLS: Access = Access::Authenticated {
    handler_enforced: Some(
        "session or API key; own tool calls only; a start needs invoke api:tool_calls and, with a tool-call key, a tool in the key's scope",
    ),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .post("/v1/tool-calls", start_route, TOOL_CALLS)
        .get("/v1/tool-calls", list_route, TOOL_CALLS)
        .get("/v1/tool-calls/:id", get_route, TOOL_CALLS)
        .post("/v1/tool-calls/:id/cancel", cancel_route, TOOL_CALLS)
        .delete("/v1/tool-calls/:id", delete_route, TOOL_CALLS)
}

/// The refusal of a credential that may not be used here: a tool-call key outside `/v1/tool-calls`, or for a tool it does not name.
pub(crate) fn key_scope_refusal() -> AdminError {
    AdminError::forbidden_because(
        "key_scope",
        "this API key is limited to tool calls for the tools it names",
    )
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Views

/// The tool and arguments of a call, from the run's stored task (`null`s for a row that does not carry one).
fn tool_and_arguments(run: &ApiRun) -> (Value, Value) {
    match parse_direct_task(&run.row.task_text) {
        Some((tool, arguments)) => (json!(tool), arguments),
        None => (Value::Null, Value::Null),
    }
}

fn is_terminal(run: &ApiRun) -> bool {
    run.row.status().is_some_and(RunStatus::is_terminal)
}

/// An item of the list (pub: the docs test derives the documented keys from it): the call without `arguments`, `result`, `is_error`,
/// `truncated`, `pending_approval_id`, `last_approval` and `job_name`.
pub fn list_item(run: &ApiRun, user: &Value) -> Value {
    let mut v = super::run_view::base(run, user);
    v.insert("tool".into(), tool_and_arguments(run).0);
    let (bound_task, subject) = binding_keys(run);
    v.insert("bound_task".into(), bound_task);
    v.insert("subject".into(), subject);
    Value::Object(v)
}

/// `bound_task` (`{capability, external_id}`) and `subject` (`{id}`) of a task-bound call, both `null` for an unbound one
/// (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D1). The subject is named by id only: the caller is not entitled to another user's
/// username.
fn binding_keys(run: &ApiRun) -> (Value, Value) {
    let row = &run.row;
    match (
        &row.bound_task_capability,
        &row.bound_task_external_id,
        row.subject_principal,
    ) {
        (Some(capability), Some(external_id), Some(subject)) => (
            json!({"capability": capability, "external_id": external_id}),
            json!({"id": subject}),
        ),
        _ => (Value::Null, Value::Null),
    }
}

#[allow(clippy::too_many_arguments)] // one value per key of the view
fn view(
    run: &ApiRun,
    user: &Value,
    result: Value,
    is_error: Value,
    truncated: bool,
    pending: Value,
    last_approval: Value,
    job_name: Value,
) -> Value {
    let mut v = list_item(run, user);
    v["arguments"] = tool_and_arguments(run).1;
    v["pending_approval_id"] = pending;
    v["last_approval"] = last_approval;
    v["job_name"] = job_name;
    v["is_error"] = is_error;
    v["result"] = result;
    v["truncated"] = json!(truncated);
    v
}

/// The view of a call this very request started (pub: the docs test derives the documented keys from it): `pending`, no result.
pub fn fresh_view(run: &ApiRun, user: &Value) -> Value {
    view(
        run,
        user,
        Value::Null,
        Value::Null,
        false,
        Value::Null,
        Value::Null,
        Value::Null,
    )
}

/// The full view. A call that completed carries the tool's own result and error flag; a call that ended any other way (timed out,
/// cancelled, failed) carries the run's report as `result` with `is_error` true; a call that has not ended carries neither.
pub(crate) fn full_view(run: &ApiRun, read: &RunResult, user: &Value) -> Value {
    let pending = json!(read.pending);
    let last = super::run_view::last_approval_json(read.last_approval.as_ref());
    let job = json!(read.job_name);
    if !is_terminal(run) {
        return view(
            run,
            user,
            Value::Null,
            Value::Null,
            false,
            pending,
            last,
            job,
        );
    }
    let completed = run.row.status() == Some(RunStatus::Completed);
    match read
        .text
        .as_deref()
        .and_then(DirectResult::parse)
        .filter(|_| completed)
    {
        Some(r) => view(
            run,
            user,
            json!(r.text),
            json!(r.is_error),
            r.truncated,
            pending,
            last,
            job,
        ),
        None => view(
            run,
            user,
            json!(read.text),
            json!(true),
            false,
            pending,
            last,
            job,
        ),
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// POST /v1/tool-calls

async fn start_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    runs::finish(start(&state, &authed, &headers, &uri, &body).await)
}

/// The scope of the key that authenticated the request: `None` for a session or an ordinary key.
pub(crate) async fn key_scope(
    state: &AdminState,
    authed: &Authed,
) -> Result<Option<Vec<String>>, AdminError> {
    let Credential::ApiKey {
        scope_of: Some(key_id),
        ..
    } = authed.credential
    else {
        return Ok(None);
    };
    // A scoped key whose scope cannot be read is refused, never treated as unscoped.
    match kubeclaw_store::api_key::tool_scope(&state.pool, key_id).await {
        Ok(Some(scope)) => Ok(Some(scope)),
        Ok(None) => Err(key_scope_refusal()),
        Err(e) => Err(runs::internal(e)),
    }
}

async fn start(
    state: &AdminState,
    authed: &Authed,
    headers: &HeaderMap,
    uri: &Uri,
    body: &[u8],
) -> Result<Response, AdminError> {
    let principal = runs::start_caller(state, authed)?;
    strict::parse_query_str::<NoParams>(uri.query())?;
    let invalid = |e: AdminError| {
        run_metrics::record_api("invalid");
        e
    };
    let key = runs::idempotency_key(headers).map_err(invalid)?;
    let parsed: Value = strict::parse_json_bytes(headers, body).map_err(invalid)?;
    if !parsed.is_object() {
        return Err(invalid(AdminError::bad_request(
            "invalid_body",
            "the request body must be a JSON object",
        )));
    }
    let start =
        validate_tool_call_start(&parsed).map_err(|text| invalid(runs::invalid_request(&text)))?;
    // The key's own limit comes before anything is authorized or spent: a tool outside the scope is not looked up at all.
    if let Some(scope) = key_scope(state, authed).await? {
        if !start.tool_call.as_ref().is_some_and(|t| scope.contains(t)) {
            return Err(key_scope_refusal());
        }
    }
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
            api_key: runs::key_id_of(authed),
        })
        .await
    {
        ApiStartOutcome::Started(run) => {
            let user = runs::owner_ref(state, principal).await;
            let mut response = runs::json_response(StatusCode::ACCEPTED, fresh_view(&run, &user));
            if let Ok(location) = HeaderValue::from_str(&format!("{PATH_PREFIX}/{}", run.row.id)) {
                response.headers_mut().insert(header::LOCATION, location);
            }
            Ok(response)
        }
        // A replay is the CURRENT call (possibly finished): the same view a read gives.
        ApiStartOutcome::Replayed(run) => {
            let id = run.row.id.to_string();
            runs::get(state, authed, &id, &Uri::from_static("/"), Kind::ToolCall).await
        }
        ApiStartOutcome::Refused(ApiRefusal::StartBusy) => {
            let mut response = runs::refusal_error(&ApiRefusal::StartBusy).into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from(crate::turn::agent::api::START_BUSY_RETRY_AFTER_SECS),
            );
            Ok(response)
        }
        // The run path's "no such profile" is, for a direct call, "no such tool for you here".
        ApiStartOutcome::Refused(ApiRefusal::AgentNotAvailable) => Err(
            AdminError::forbidden_because("tool_not_available", TOOL_NOT_AVAILABLE),
        ),
        ApiStartOutcome::Refused(refusal) => Err(runs::refusal_error(&refusal)),
        ApiStartOutcome::Internal => Err(AdminError::internal()),
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Read, list, cancel, delete: the run handlers, for this kind

async fn list_route(State(state): State<Arc<AdminState>>, authed: Authed, uri: Uri) -> Response {
    runs::finish(runs::list(&state, &authed, &uri, Kind::ToolCall).await)
}

async fn get_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
) -> Response {
    runs::finish(runs::get(&state, &authed, &id, &uri, Kind::ToolCall).await)
}

async fn cancel_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
    _: NoBody,
) -> Response {
    runs::finish(runs::cancel(&state, &authed, &id, &uri, Kind::ToolCall).await)
}

async fn delete_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    AdminPath(id): AdminPath<String>,
    uri: Uri,
) -> Response {
    runs::finish(runs::delete(&state, &authed, &id, &uri, Kind::ToolCall).await)
}

/// The error codes of `POST /v1/tool-calls`: every code of a start ([`super::agent_run_api::START_ERRORS`], shared with
/// `POST /v1/agent-runs`) and the two of a task-bound call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D4), which only this route
/// answers.
const TOOL_CALL_START_ERRORS: &[&str] = &[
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
    "task_not_permitted",
    "invalid_bound_task",
];

/// The declarations of the direct tool-call routes (the shape of the agent-run routes with the tool call's own views).
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let key = super::agent_run_api::idempotency_header();
    let start = obj_opt(
        vec![("tool", string())],
        vec![
            ("arguments", open_obj(vec![])),
            ("deadline_secs", integer()),
            ("approvals", boolean()),
            (
                "bound_task",
                obj(vec![("capability", string()), ("external_id", string())]),
            ),
        ],
    );

    vec![
        doc(
            "POST",
            "/v1/tool-calls",
            "Call one tool directly (202; 200 for a replay of the same Idempotency-Key).",
            "tool-calls",
        )
        .header(key.0, key.1, key.2)
        .body(start)
        .ok(202, r("ToolCall"))
        .ok(200, r("ToolCall"))
        .errors(TOOL_CALL_START_ERRORS),
        doc(
            "GET",
            "/v1/tool-calls",
            "The caller's direct tool calls, newest first.",
            "tool-calls",
        )
        .query("status", r("RunStatus"), "Only calls in this status.")
        .paged()
        .ok(200, page(r("ToolCallItem"))),
        doc(
            "GET",
            "/v1/tool-calls/:id",
            "One tool call; `wait` long-polls up to that many seconds for it to end.",
            "tool-calls",
        )
        .query(
            "wait",
            int_range(0, 25),
            "Seconds to wait for the call to end (0 to 25).",
        )
        .ok(200, r("ToolCall"))
        .errors(&["too_many_waiters"]),
        doc(
            "POST",
            "/v1/tool-calls/:id/cancel",
            "Cancel a call (202 when it was running; 200 when it had already ended).",
            "tool-calls",
        )
        .ok(202, r("ToolCall"))
        .ok(200, r("ToolCall")),
        doc(
            "DELETE",
            "/v1/tool-calls/:id",
            "Delete an ended call (repeating it is 204).",
            "tool-calls",
        )
        .no_content(204)
        .errors(&["run_not_terminal"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::direct::direct_task;
    use kubeclaw_store::agent_run::{NewRun, StartedBy, TOOL_CALL_PROFILE};
    use uuid::Uuid;

    fn call(status: RunStatus) -> ApiRun {
        let new = NewRun {
            chain_depth: 0,
            started_by: StartedBy::Api,
            started_via: None,
            approval_reachable: true,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            id: None,
            profile: TOOL_CALL_PROFILE.to_string(),
            mode: "background".to_string(),
            principal: Uuid::new_v4(),
            conversation_id: Uuid::new_v4(),
            channel_instance_id: "kubeclaw-api".to_string(),
            conversation_ref: "run:x".to_string(),
            parent_turn_id: "api:x".to_string(),
            parent_tool_use_id: String::new(),
            task_id: None,
            status: RunStatus::Pending,
            profile_snapshot: json!({}),
            effective_tools: json!(["http_get"]),
            model: None,
            task_text: direct_task("http_get", &json!({"path": "/get"})),
            attachments: Vec::new(),
        };
        let mut run = ApiRun::fresh(&new, Uuid::new_v4(), chrono::Utc::now(), chrono::Utc::now());
        run.row.status = status.as_str().to_string();
        run
    }

    fn read(text: Option<&str>) -> RunResult {
        RunResult {
            text: text.map(str::to_string),
            source: text.map(|_| "task"),
            pending: None,
            last_approval: None,
            job_name: None,
        }
    }

    #[test]
    fn the_tool_call_start_errors_are_the_start_errors_and_the_two_binding_codes() {
        let (shared, extra) =
            TOOL_CALL_START_ERRORS.split_at(super::super::agent_run_api::START_ERRORS.len());
        assert_eq!(shared, super::super::agent_run_api::START_ERRORS);
        assert_eq!(extra, ["task_not_permitted", "invalid_bound_task"]);
    }

    #[test]
    fn a_bound_call_names_its_task_and_the_subject_id_only() {
        let unbound = call(RunStatus::Pending);
        let item = list_item(&unbound, &Value::Null);
        assert_eq!(
            (item["bound_task"].clone(), item["subject"].clone()),
            (Value::Null, Value::Null)
        );
        assert!(
            item.as_object().unwrap().contains_key("bound_task")
                && item.as_object().unwrap().contains_key("subject")
        );
        let subject = Uuid::new_v4();
        let bound =
            call(RunStatus::Pending).with_binding(Some(&kubeclaw_store::agent_run::BoundTask {
                task: Uuid::new_v4(),
                subject,
                capability: "echo".into(),
                external_id: "Eng-1".into(),
            }));
        for v in [
            list_item(&bound, &Value::Null),
            fresh_view(&bound, &Value::Null),
        ] {
            assert_eq!(
                v["bound_task"],
                json!({"capability": "echo", "external_id": "Eng-1"})
            );
            assert_eq!(
                v["subject"],
                json!({"id": subject}),
                "the id only, never a username"
            );
        }
    }

    #[test]
    fn a_fresh_call_names_its_tool_and_arguments_and_has_no_result() {
        let v = fresh_view(&call(RunStatus::Pending), &Value::Null);
        assert_eq!(
            (
                v["tool"].clone(),
                v["arguments"].clone(),
                v["status"].clone()
            ),
            (json!("http_get"), json!({"path": "/get"}), json!("pending"))
        );
        assert_eq!(
            (
                v["result"].clone(),
                v["is_error"].clone(),
                v["approvals"].clone()
            ),
            (Value::Null, Value::Null, json!(true))
        );
        // The run view's own fields are not part of this API.
        for absent in [
            "profile",
            "task",
            "iterations",
            "model_calls",
            "result_source",
        ] {
            assert!(v.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn a_completed_call_carries_the_tools_own_result_and_error_flag() {
        let ok = full_view(
            &call(RunStatus::Completed),
            &read(Some(r#"{"is_error":false,"text":"out"}"#)),
            &Value::Null,
        );
        assert_eq!(
            (
                ok["result"].clone(),
                ok["is_error"].clone(),
                ok["truncated"].clone()
            ),
            (json!("out"), json!(false), json!(false))
        );
        let failed = full_view(
            &call(RunStatus::Completed),
            &read(Some(
                r#"{"is_error":true,"text":"upstream returned 500","truncated":true}"#,
            )),
            &Value::Null,
        );
        assert_eq!(
            (
                failed["result"].clone(),
                failed["is_error"].clone(),
                failed["truncated"].clone()
            ),
            (json!("upstream returned 500"), json!(true), json!(true))
        );
    }

    #[test]
    fn a_call_that_ended_otherwise_is_an_error_with_the_report_as_its_result() {
        for status in [RunStatus::TimedOut, RunStatus::Cancelled, RunStatus::Failed] {
            let v = full_view(
                &call(status),
                &read(Some("the run timed out")),
                &Value::Null,
            );
            assert_eq!(
                (v["result"].clone(), v["is_error"].clone()),
                (json!("the run timed out"), json!(true)),
                "{status:?}"
            );
        }
        // A report that happens to look like a result is still the report of a call that did not complete.
        let v = full_view(
            &call(RunStatus::Cancelled),
            &read(Some(r#"{"is_error":false,"text":"x"}"#)),
            &Value::Null,
        );
        assert_eq!(v["is_error"], json!(true));
        let none = full_view(&call(RunStatus::Failed), &read(None), &Value::Null);
        assert_eq!(
            (none["result"].clone(), none["is_error"].clone()),
            (Value::Null, json!(true))
        );
    }

    #[test]
    fn a_waiting_call_names_its_pending_approval_and_nothing_else() {
        let id = Uuid::new_v4();
        let v = full_view(
            &call(RunStatus::Waiting),
            &RunResult {
                text: None,
                source: None,
                pending: Some(id),
                last_approval: None,
                job_name: None,
            },
            &Value::Null,
        );
        assert_eq!(
            (
                v["pending_approval_id"].clone(),
                v["result"].clone(),
                v["is_error"].clone()
            ),
            (json!(id), Value::Null, Value::Null)
        );
    }
}
