//! Delegated reads of runs (docs/specs/2026-12-05-v2-delegated-access.md D4, D6): `GET /v1/delegated/runs[?user=]` and
//! `GET /v1/delegated/runs/:id`, scope `runs_read`.
//!
//! - Login session only. What a delegate sees of a visible target is what the target sees on their own API routes: API-started agent runs
//!   (`/v1/agent-runs`) AND direct tool calls (`/v1/tool-calls`), each with `kind` (`agent_run` or `tool_call`) and the owner's `user`
//!   label. Both are runs on the system `kubeclaw-api` channel instance and nothing else: chat-started and scheduled runs, which the
//!   owner routes do not show either, are not served (the store queries filter by that instance, as the owner queries do). A target's
//!   own `/v1/agent-runs` and `/v1/tool-calls` list is one kind each; the delegated list merges them, newest first.
//! - An agent run is the owner's run view: the list item (no task, no result), and on `GET :id` the full view with the task text and
//!   result (accepted in D6: model or user text), without `pending_approval_id` or `last_approval` (D6: no id that leads to the arguments).
//! - A direct tool call (profile `kubeclaw-tool-call`) is shown by tool NAME, status, timestamps, deadline, approvals flag and API key
//!   only. Its arguments and its result are withheld (D6): nothing is derived from the task's `arguments` or from the result text, and
//!   the pending approval id of a waiting call is not shown either.
//! - One collection, deliberately: the owner has two (`/v1/agent-runs` and `/v1/tool-calls`), the delegate reads both kinds through
//!   `/v1/delegated/runs` and tells them apart by `kind` on each item. Every item (and the single read) carries `kind`, `terminal`
//!   (whether the run has ended), the owner's `user` reference and timestamps in the one format. Strict query; `limit`/`cursor` page.
//! - No `wait=` long-poll, no cancel, no delete. An id of a non-visible user, an unknown id, a malformed id, a wrong scope and an
//!   inactive grant all answer the one 404; `?user=` unknown or not visible is `delegation::user_not_found`.

#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::access_grant::Scope;
use kubeclaw_store::agent_run::{self, ApiRun, TOOL_CALL_PROFILE};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::access::AdminRoutes;
use super::agent_run_api::{list_item as run_item, run_view};
use super::delegated_api::DELEGATED;
use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::strict::{strict_page, AdminPath, NoParams, StrictPage, StrictQuery};
use super::tool_call_api::list_item as call_item;
use super::AdminState;
use crate::delegation::{self, ReadSurface, Session, Target};

const SCOPE: Scope = Scope::RunsRead;

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new()
        .get("/v1/delegated/runs", list_route, DELEGATED)
        .get("/v1/delegated/runs/:id", get_route, DELEGATED)
}

fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "delegated runs lookup failed");
    AdminError::internal()
}

/// The one answer for an unknown, malformed or invisible id.
fn not_found() -> AdminError {
    AdminError::not_found("no such run")
}

fn is_tool_call(run: &ApiRun) -> bool {
    run.row.profile == TOOL_CALL_PROFILE
}

/// The list item of a run: the owner's list view of its kind (a tool call: tool name, status and times only); `kind`, `terminal` and the
/// owner's `user` are keys of every run object.
fn item(run: &ApiRun, label: &Value) -> Value {
    if is_tool_call(run) {
        call_item(run, label)
    } else {
        run_item(run, label)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListQuery {
    user: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListQuery);

/// `GET /v1/delegated/runs[?user=&limit=&cursor=]`: newest first, agent runs and direct tool calls of the visible targets.
async fn list_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    StrictQuery(q): StrictQuery<ListQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let targets = delegation::resolve_user(&state.pool, caller, SCOPE, q.user.as_deref())
        .await?
        .into_targets();
    delegation::audit_read(&state.pool, caller, ReadSurface::Runs, &targets).await?;
    let principals: Vec<Uuid> = targets.iter().map(|t| t.id).collect();
    if principals.is_empty() {
        return Ok(Json(Page {
            items: Vec::new(),
            next_cursor: None,
        }));
    }
    let rows = agent_run::list_api_runs_for(&state.pool, &principals, after, page.limit + 1)
        .await
        .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let ids: Vec<Uuid> = page.items.iter().map(|r| r.id).collect();
    let deadlines: HashMap<Uuid, chrono::DateTime<chrono::Utc>> =
        agent_run::api_deadlines_for(&state.pool, &principals, &ids)
            .await
            .map_err(internal)?
            .into_iter()
            .collect();
    let labels = delegation::labels(&targets);
    Ok(Json(page.map(|row| {
        let label = labels.get(&row.principal).cloned().unwrap_or(Value::Null);
        let deadline_at = deadlines.get(&row.id).copied();
        item(&ApiRun { row, deadline_at }, &label)
    })))
}

/// `GET /v1/delegated/runs/:id`: the run when its owner is a visible target.
async fn get_route(
    State(state): State<Arc<AdminState>>,
    Session(caller): Session,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let id = Uuid::parse_str(&id).map_err(|_| not_found())?;
    let targets = delegation::visible(&state.pool, caller, SCOPE)
        .await
        .map_err(internal)?;
    let principals: Vec<Uuid> = targets.iter().map(|t| t.id).collect();
    let run = agent_run::get_api_run_for(&state.pool, id, &principals)
        .await
        .map_err(internal)?
        .ok_or_else(not_found)?;
    let owner: Vec<Target> = targets
        .into_iter()
        .filter(|t| t.id == run.row.principal)
        .collect();
    delegation::audit_read(&state.pool, caller, ReadSurface::Runs, &owner).await?;
    let label = owner.first().map_or(Value::Null, Target::label);
    Ok(Json(if is_tool_call(&run) {
        item(&run, &label)
    } else {
        full_agent_run(&state, &run, &label).await?
    }))
}

async fn full_agent_run(
    state: &AdminState,
    run: &ApiRun,
    label: &Value,
) -> Result<Value, AdminError> {
    let mut v = run_view(state, run, label).await?;
    // D6: the id of the approval a waiting run is parked on is not shown (it would lead to the arguments elsewhere).
    if let Some(o) = v.as_object_mut() {
        o.remove("pending_approval_id");
        o.remove("last_approval");
    }
    Ok(v)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    vec![
        doc("GET", "/v1/delegated/runs", "The granted users' agent runs and tool calls (`runs_read`), without task text, arguments or results.", "delegated")
            .query("user", string(), "Only this granted user.")
            .paged()
            .ok(200, page(one_of(vec![r("AgentRunItem"), r("ToolCallItem")])))
            .errors(&["session_required"]),
        doc("GET", "/v1/delegated/runs/:id", "One granted run: an agent run with its task and result, or a tool call without arguments or result.", "delegated")
            .ok(200, one_of(vec![r("DelegatedAgentRun"), r("ToolCallItem")]))
            .errors(&["session_required"]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::direct::direct_task;
    use kubeclaw_store::agent_run::{NewRun, RunStatus, StartedBy};
    use serde_json::json;

    const ARG_MARKER: &str = "ARGUMENT-MARKER-7f3a";
    const RESULT_MARKER: &str = "RESULT-MARKER-91bc";

    fn run(profile: &str, task: String) -> ApiRun {
        let new = NewRun {
            chain_depth: 0,
            started_by: StartedBy::Api,
            started_via: None,
            approval_reachable: true,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            id: None,
            profile: profile.to_string(),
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
            task_text: task,
            attachments: Vec::new(),
        };
        let mut run = ApiRun::fresh(&new, Uuid::new_v4(), chrono::Utc::now(), chrono::Utc::now());
        run.row.status = RunStatus::Completed.as_str().to_string();
        run.row.result_preview = RESULT_MARKER.to_string();
        run
    }

    fn label() -> Value {
        json!({"id": Uuid::nil(), "username": "alice", "integration": false})
    }

    #[test]
    fn a_tool_call_shows_its_tool_and_state_but_never_its_arguments_or_result() {
        let task = direct_task("http_get", &json!({"path": ARG_MARKER}));
        let v = item(&run(TOOL_CALL_PROFILE, task), &label());
        let text = v.to_string();
        assert!(!text.contains(ARG_MARKER), "{text}");
        assert!(!text.contains(RESULT_MARKER), "{text}");
        assert_eq!(
            (v["kind"].clone(), v["tool"].clone(), v["status"].clone()),
            (json!("tool_call"), json!("http_get"), json!("completed"))
        );
        assert_eq!(v["user"]["username"], "alice");
        for absent in [
            "arguments",
            "result",
            "is_error",
            "task",
            "pending_approval_id",
            "last_approval",
        ] {
            assert!(v.get(absent).is_none(), "{absent}");
        }
    }

    #[test]
    fn an_agent_run_list_item_has_no_task_and_no_result() {
        let v = item(&run("general", format!("summarize {ARG_MARKER}")), &label());
        let text = v.to_string();
        assert!(
            !text.contains(ARG_MARKER) && !text.contains(RESULT_MARKER),
            "{text}"
        );
        assert_eq!(
            (v["kind"].clone(), v["profile"].clone()),
            (json!("agent_run"), json!("general"))
        );
    }
}
