//! `PUT|GET|DELETE /admin/agent-profiles/:name`, `GET /admin/agent-profiles` (grant `admin:agent_profiles`) and
//! `GET /admin/agent-runs[/:id]` (grant `admin:agent_runs`), docs/specs/2026-11-21-v2-subagents.md sections 4.2 and Q18.
//! Exposure: `admin:agent_runs` shows every user's run, including task text, profile snapshot and result previews, just
//! as `admin:tasks` shows other users' task descriptions and results; grant it as sensitively.
//! Reads need `read`, mutations `admin`. A PUT is validated field by field (`validation::agent_profile_errors`) before any
//! database write; its body answers with the stored profile plus `warnings` (`[]` when there are none).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile, PutOutcome, MAX_PROFILES};
use kubeclaw_store::agent_run::{self, ApiRun, RunFilter, RunRow, RunStatus};
use kubeclaw_store::task::{self, CancelTaskOutcome, TaskId};
use kubeclaw_store::registry;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::error::AdminError;
use super::strict::{AdminPath, NoBody, NoParams, PageParams, StrictJson, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::timefmt;
use super::userref::UserRefs;
use super::validation;
use super::access::Authed;
use super::{AdminState};


/// `effective_max_iterations` is read-only: the stored value held to the operator ceiling (the run's real limit).
fn profile_view(p: &AgentProfile, ceiling: u32) -> Value {
    json!({
        "name": p.name,
        "description": p.description,
        "system_prompt": p.system_prompt,
        "model": p.model,
        "tools": p.tools,
        "max_iterations": p.max_iterations,
        "effective_max_iterations": p.max_iterations.min(i32::try_from(ceiling).unwrap_or(i32::MAX)),
        "max_output_tokens": p.max_output_tokens,
        "timeout_secs": p.timeout_seconds,
        "default_deadline_secs": p.default_deadline_seconds,
        "modes": p.modes.as_str(),
        "thinking_budget_tokens": p.thinking_budget_tokens,
        "updated_at": timefmt::rfc3339(p.updated_at),
    })
}

/// A run in a list: [`super::run_view::base`] and the agent counters, plus what only an operator sees (the conversation, the parent,
/// the model, the stored result preview). No `profile_snapshot`, `effective_tools` or `task` (up to 48 000 characters each row).
fn run_summary(r: &RunRow, link: Option<&RunLink>, (user, subject): (&Value, &Value), progress: Option<&RunProgress>) -> Value {
    let run = ApiRun { row: r.clone(), deadline_at: link.map(|l| l.deadline_at) };
    let mut m = super::run_view::base(&run, user);
    super::run_view::agent_counters(&mut m, r);
    for (k, v) in [
        ("mode", json!(r.mode)),
        ("conversation_id", json!(r.conversation_id)),
        ("channel_instance", json!(r.channel_instance_id)),
        ("conversation_ref", json!(r.conversation_ref)),
        ("parent_turn_id", json!(r.parent_turn_id)),
        ("parent_tool_use_id", json!(r.parent_tool_use_id)),
        ("task_id", json!(r.task_id)),
        ("model", json!(r.model)),
        ("result_preview", json!(r.result_preview)),
        ("started_by", json!(r.started_by)),
        ("started_via", json!(r.started_via)),
        ("parent_task", json!(parent_task_of(link))),
        ("progress", json!(progress.and_then(|p| p.0.clone()))),
        ("progress_at", timefmt::value(progress.and_then(|p| p.1))),
    ] {
        m.insert(k.to_string(), v);
    }
    if super::run_view::kind(r) == "tool_call" {
        restrict_tool_call(&mut m, r);
        // A task-bound call (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the bound task with its id, and the subject as a full user
        // reference; both `null` for an unbound call.
        let bound = r.bound_task_id.map(|id| json!({"id": id, "capability": r.bound_task_capability, "external_id": r.bound_task_external_id}));
        m.insert("bound_task".to_string(), json!(bound));
        m.insert("subject".to_string(), if r.subject_principal.is_some() { subject.clone() } else { Value::Null });
    }
    Value::Object(m)
}

/// The operator's view of a direct tool call (programme spec, review fix D3-1): the tool's NAME only. The arguments (inside the task
/// text) and the tool's output (the result preview, the result, attachments) are the owner's alone, as on the owner's and the delegate's
/// views; a restricted view omits the keys it withholds. The same rule is applied to the task of such a run in `task_routes`.
const TOOL_CALL_WITHHELD: &[&str] = &["task", "result_preview", "result", "attachments", "progress", "progress_at"];

fn restrict_tool_call(m: &mut serde_json::Map<String, Value>, r: &RunRow) {
    for k in TOOL_CALL_WITHHELD {
        m.remove(*k);
    }
    let tool = crate::llm::direct::parse_direct_task(&r.task_text).map(|(t, _)| t);
    m.insert("tool".to_string(), json!(tool));
}

fn run_full(r: &RunRow, link: Option<&RunLink>, user: (&Value, &Value), pending_approval_id: Option<Uuid>, progress: Option<&RunProgress>) -> Value {
    let mut v = run_summary(r, link, user, progress);
    v["profile_snapshot"] = r.profile_snapshot.clone();
    v["effective_tools"] = r.effective_tools.clone();
    if super::run_view::kind(r) != "tool_call" {
        v["task"] = Value::String(r.task_text.clone());
        v["attachments"] = r.attachments.clone();
    }
    v["owner_instance"] = serde_json::json!(r.owner_instance);
    v["lease_until"] = timefmt::value(r.lease_until);
    // Counts only (T11): no transcript content is ever shown.
    v["resume_count"] = serde_json::json!(r.resume_count);
    v["compactions"] = serde_json::json!(r.compactions);
    // The id of the approval a `waiting` run is parked on. The id only: the parked call (tool arguments) is never shown here; the
    // arguments are the owner's alone.
    // Nesting lineage (N2, N6).
    v["run_depth"] = serde_json::json!(r.run_depth);
    v["parent_run_id"] = serde_json::json!(r.parent_run_id);
    v["pending_approval_id"] = serde_json::json!(pending_approval_id);
    v
}

/// The task link of a run: its task's deadline and, for a capability-started run, its parent task.
type RunLink = agent_run::RunTaskLink;

/// The progress note and its time of a run's task.
type RunProgress = (Option<String>, Option<chrono::DateTime<chrono::Utc>>);

/// The progress of the runs among `rows` (one query); a run without a task has none.
async fn progress_of(state: &AdminState, rows: &[RunRow]) -> Result<std::collections::HashMap<Uuid, RunProgress>, AdminError> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    Ok(agent_run::progress_of_runs(&state.pool, &ids)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(|(id, note, at)| (id, (note, at)))
        .collect())
}

/// `{id, external_id}` of the parent task, as the gateway's run view shows it; `null` for a run that is not a child.
fn parent_task_of(link: Option<&RunLink>) -> Option<Value> {
    let (id, external_id) = link?.parent.as_ref()?;
    Some(json!({"id": id, "external_id": external_id}))
}

/// The task links (deadline, parent) of the runs among `rows` on any channel (one query); a run without a task has none.
async fn links_of(state: &AdminState, rows: &[RunRow]) -> Result<std::collections::HashMap<Uuid, RunLink>, AdminError> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    Ok(agent_run::task_links_of(&state.pool, &ids)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(|l| (l.run_id, l))
        .collect())
}

/// `GET /admin/agent-profiles`: every profile (at most 20), ordered by name.
pub async fn list_agent_profiles_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let rows = agent_profile::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    let page = Page::from_all(rows, &page, |p| vec![p.name.clone()]);
    Ok(Json(page.map(|p| profile_view(&p, state.agent_limits.max_iterations))))
}

/// `GET /admin/agent-profiles/:name`.
pub async fn get_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let p = agent_profile::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such agent profile"))?;
    Ok(Json(profile_view(&p, state.agent_limits.max_iterations)))
}

/// `PUT /admin/agent-profiles/:name`: 201 created, 200 updated; 400 naming the first offending field; 409
/// `limit_reached` for a 21st profile.
pub async fn put_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<Value>,
) -> Result<Response, AdminError> {
    if let Some(key) = body.as_object().and_then(|o| o.keys().find(|k| !validation::AGENT_PROFILE_FIELDS.contains(&k.as_str()))) {
        let key = super::strict::echoable(key);
        return Err(AdminError::bad_request("unknown_field", "the request has a field this route does not take").with_field(key));
    }
    if let Some((field, message)) = validation::agent_profile_errors(&name, &body, &state.agent_limits).into_iter().next() {
        return Err(AdminError::bad_request("invalid_agent_profile", message).with_field(field));
    }
    // Validation proved the shapes and ranges below.
    let int = |k: &str, default: i32| body.get(k).and_then(Value::as_i64).map_or(default, |n| n as i32);
    let profile = AgentProfile {
        name: name.clone(),
        description: body["description"].as_str().unwrap_or_default().to_string(),
        system_prompt: body["system_prompt"].as_str().unwrap_or_default().to_string(),
        model: body.get("model").and_then(Value::as_str).map(str::to_string),
        tools: body["tools"].as_array().map_or_else(Vec::new, |a| {
            a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect()
        }),
        max_iterations: int("max_iterations", 10),
        max_output_tokens: body.get("max_output_tokens").and_then(Value::as_i64).map(|n| n as i32),
        timeout_seconds: int("timeout_secs", 300),
        default_deadline_seconds: int("default_deadline_secs", 3600),
        modes: body.get("modes").and_then(Value::as_str).and_then(AgentMode::parse).unwrap_or(AgentMode::Both),
        thinking_budget_tokens: body
            .get("thinking_budget_tokens")
            .and_then(Value::as_i64)
            .map(i32::try_from)
            .transpose()
            .map_err(|_| AdminError::bad_request("invalid_agent_profile", "thinking_budget_tokens is out of range").with_field("thinking_budget_tokens"))?,
        updated_at: chrono::Utc::now(),
    };
    let tool_names: Vec<String> = registry::list_tools(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(|t| t.name)
        .collect();
    let manifests = registry::list_capabilities(&state.pool).await.map_err(|_| AdminError::internal())?;
    let capabilities: Vec<String> = manifests.iter().map(|c| c.name.clone()).collect();
    let capability_uses: Vec<(String, Vec<String>)> = manifests.into_iter().map(|c| (c.name, c.uses.capabilities)).collect();
    let mut warnings = validation::agent_profile_tool_warnings(&profile.tools, &tool_names, &capabilities);
    warnings.extend(validation::agent_profile_uses_warnings(&profile.tools, &capability_uses));
    warnings.extend(validation::agent_profile_thinking_warnings(profile.thinking_budget_tokens, profile.max_output_tokens, &state.agent_limits));

    let outcome = agent_profile::put(&state.pool, &profile).await.map_err(|e| {
        tracing::error!(error = %e, profile = %name, "agent profile put failed");
        AdminError::internal()
    })?;
    let status = match outcome {
        PutOutcome::Created => StatusCode::CREATED,
        PutOutcome::Updated => StatusCode::OK,
        PutOutcome::LimitReached => {
            return Err(AdminError::conflict(
                "limit_reached",
                format!("at most {MAX_PROFILES} agent profiles may exist; delete one first"),
            ))
        }
    };
    // A concurrent DELETE between the write and this read must not turn a successful write into an error.
    let stored = agent_profile::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .unwrap_or(profile);
    tracing::info!(admin = %principal.0, profile = %name, created = (status == StatusCode::CREATED), "admin agent profile put");
    state.usage.warn_profile_model(&state.pool, &name, stored.model.as_deref()).await;
    let mut out = profile_view(&stored, state.agent_limits.max_iterations);
    out["warnings"] = json!(warnings);
    Ok((status, Json(out)).into_response())
}

/// `DELETE /admin/agent-profiles/:name`: 204; 404 when absent. A running run keeps its snapshot (Q21).
pub async fn delete_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    let removed = agent_profile::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())?;
    // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
    if removed {
        tracing::info!(admin = %principal.0, profile = %name, "admin agent profile deleted");
    } else {
        super::strict::log_absent_delete("DELETE /admin/agent-profiles/:name", &name);
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListRunsQuery {
    user: Option<String>,
    conversation: Option<String>,
    status: Option<String>,
    profile: Option<String>,
    capability: Option<String>,
    parent_task: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListRunsQuery);

/// `GET /admin/agent-runs[?user=<username>&conversation=<uuid>&status=&profile=&limit=&cursor=]`: newest first.
pub async fn list_agent_runs_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListRunsQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(RunStatus::parse(s).ok_or_else(|| {
            AdminError::bad_request("invalid_status", "`status` is not a run status").with_field("status")
        })?),
    };
    let conversation_id = match q.conversation.as_deref() {
        None => None,
        Some(c) => Some(Uuid::parse_str(c).map_err(|_| {
            AdminError::bad_request("invalid_id", "conversation must be a UUID").with_field("conversation")
        })?),
    };
    let owner = match &q.user {
        None => None,
        Some(username) => {
            let id: Option<Uuid> = kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                .await
                .map_err(|_| AdminError::internal())?;
            Some(id.ok_or_else(|| {
                AdminError::not_found("no such user").with_field("user")
            })?)
        }
    };
    let capability = match q.capability.as_deref() {
        None => None,
        Some(c) if crate::agent_names::valid_capability_name(c) => Some(c.to_string()),
        Some(_) => {
            return Err(AdminError::bad_request("invalid_capability", "`capability` is not a capability name").with_field("capability"))
        }
    };
    let parent_task = match q.parent_task.as_deref() {
        None => None,
        Some(t) => Some(Uuid::parse_str(t).map_err(|_| {
            AdminError::bad_request("invalid_id", "parent_task must be a UUID").with_field("parent_task")
        })?),
    };
    let filter = RunFilter { principal: owner, status, profile: q.profile.clone(), conversation_id, capability, parent_task };
    let rows = agent_run::list_page(&state.pool, &filter, after, page.limit + 1)
        .await
        .map_err(|_| AdminError::internal())?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    let users = UserRefs::load(&state.pool, page.items.iter().flat_map(|r| [Some(r.principal), r.subject_principal]).flatten().collect()).await?;
    let links = links_of(&state, &page.items).await?;
    let progress = progress_of(&state, &page.items).await?;
    Ok(Json(page.map(|r| run_summary(&r, links.get(&r.id), (&users.get(r.principal), &subject_ref(&users, &r)), progress.get(&r.id)))))
}

/// `GET /admin/agent-runs/:id`: the run with its profile snapshot, effective tools and task text.
pub async fn get_agent_run_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let id = Uuid::parse_str(&id)
        .map_err(|_| AdminError::bad_request("invalid_id", "agent run id must be a UUID").with_field("id"))?;
    let run = agent_run::get(&state.pool, id)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found("no such agent run"))?;
    Ok(Json(full_view(&state, &run).await?))
}

/// The full operator object of `run`.
async fn full_view(state: &AdminState, run: &RunRow) -> Result<Value, AdminError> {
    let pending = agent_run::pending_approval_id(&state.pool, run.id).await.map_err(|_| AdminError::internal())?;
    let users = UserRefs::load(&state.pool, [Some(run.principal), run.subject_principal].into_iter().flatten().collect()).await?;
    let links = links_of(state, std::slice::from_ref(run)).await?;
    let progress = progress_of(state, std::slice::from_ref(run)).await?;
    Ok(run_full(run, links.get(&run.id), (&users.get(run.principal), &subject_ref(&users, run)), pending, progress.get(&run.id)))
}

/// [`full_view`] after a state change took effect: every lookup that fails falls back (unresolved user, no pending approval, no
/// deadline) instead of turning the success into an error.
async fn full_view_after_effect(state: &AdminState, run: &RunRow) -> Value {
    let pending = agent_run::pending_approval_id(&state.pool, run.id).await.ok().flatten();
    let users = UserRefs::load_after_effect(&state.pool, [Some(run.principal), run.subject_principal].into_iter().flatten().collect()).await;
    let links = links_of(state, std::slice::from_ref(run)).await.unwrap_or_default();
    let progress = progress_of(state, std::slice::from_ref(run)).await.unwrap_or_default();
    run_full(run, links.get(&run.id), (&users.get(run.principal), &subject_ref(&users, run)), pending, progress.get(&run.id))
}

/// The user reference of a task-bound call's subject (`null` for an unbound run).
fn subject_ref(users: &UserRefs, r: &RunRow) -> Value {
    r.subject_principal.map_or(Value::Null, |s| users.get(s))
}

/// `POST /admin/agent-runs/:id/cancel`: the operator's cancel, with the semantics of the owner's `POST /v1/agent-runs/:id/cancel`: the
/// run's task is cancelled (`202` and the run, whose status settles within seconds); a run whose task already ended is answered
/// unchanged with `200`. A foreground run has no task: it belongs to its turn, and the answer is `409 foreground_run` naming the turn
/// (`POST /admin/turns/:turn_id/cancel`). `404` for an unknown id.
/// Audited only when a cancel was requested: the task's own row, an `authz_audit` row under `agent_run:<id>` naming the operator, and
/// `cancelled_by = 'admin:<operator>'`.
pub async fn cancel_agent_run_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Response, AdminError> {
    let id = Uuid::parse_str(&id)
        .map_err(|_| AdminError::bad_request("invalid_id", "agent run id must be a UUID").with_field("id"))?;
    let internal = |e: anyhow::Error| {
        tracing::error!(error = %format!("{e:#}"), "admin agent run cancel failed");
        AdminError::internal()
    };
    let run = agent_run::get(&state.pool, id).await.map_err(internal)?.ok_or_else(|| AdminError::not_found("no such agent run"))?;
    let Some(task_id) = run.task_id else {
        return Ok(foreground_run_refusal(&run));
    };
    let outcome = task::admin_cancel_task(&state.pool, TaskId(task_id), principal).await.map_err(internal)?;
    let status = match outcome {
        CancelTaskOutcome::Cancelled => {
            if let Ok(Some(row)) = task::get_task(&state.pool, TaskId(task_id)).await {
                crate::task::audit_task(&state.pool, &row, "allow", &format!("task cancelled by admin {}", principal.0)).await;
                crate::task::report_task_settled(state.turns.activity(), &row);
            }
            if let Err(e) = kubeclaw_store::audit::insert_audit(&state.pool, principal.0, "admin", &format!("agent_run:{id}"), "allow", "cancel outcome=cancelled", Some("admin")).await {
                tracing::warn!(error = %e, run = %id, "the agent run cancel audit row could not be written");
            }
            StatusCode::ACCEPTED
        }
        CancelTaskOutcome::AlreadyFinished(_) | CancelTaskOutcome::NotFound => StatusCode::OK,
    };
    tracing::info!(admin = %principal.0, kind = "agent_run", name = %id, action = "cancel", outcome = %status, "admin agent run cancel");
    // The row as it is now: the run's watcher or the agent pass ends it within seconds. The cancel has taken effect: a failed read
    // below answers with what is known, never an error.
    let run = agent_run::get(&state.pool, id).await.ok().flatten().unwrap_or(run);
    Ok((status, Json(full_view_after_effect(&state, &run).await)).into_response())
}

/// `409 foreground_run` with the `turn_id` of the run's turn in the body.
fn foreground_run_refusal(run: &RunRow) -> Response {
    AdminError::conflict(
        "foreground_run",
        "a foreground run belongs to its turn: cancel it with POST /admin/turns/:turn_id/cancel",
    )
    .into_response_with_turn(&run.parent_turn_id)
}

/// The declarations of the agent profile and operator agent run routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let put = obj_opt(
        vec![("description", string()), ("system_prompt", string()), ("tools", array(string()))],
        vec![
            ("name", string()),
            ("model", nullable(string())),
            ("max_iterations", integer()),
            ("max_output_tokens", nullable(integer())),
            ("timeout_secs", integer()),
            ("default_deadline_secs", integer()),
            ("modes", enum_of(&super::openapi::enums::agent_modes())),
            ("thinking_budget_tokens", nullable(integer())),
        ],
    );
    let item = || one_of(vec![r("OperatorAgentRunItem"), r("OperatorToolCallItem")]);
    let full = || one_of(vec![r("OperatorAgentRun"), r("OperatorToolCall")]);
    vec![
        doc("GET", "/admin/agent-profiles", "List agent profiles, ordered by name.", "agent-profiles").paged().ok(200, page(r("AgentProfile"))),
        doc("PUT", "/admin/agent-profiles/:name", "Create or replace an agent profile (201 created, 200 replaced).", "agent-profiles")
            .body(put)
            .ok(201, r("AgentProfilePut"))
            .ok(200, r("AgentProfilePut"))
            .errors(&["invalid_agent_profile", "limit_reached"]),
        doc("GET", "/admin/agent-profiles/:name", "One agent profile.", "agent-profiles").ok(200, r("AgentProfile")),
        doc("DELETE", "/admin/agent-profiles/:name", "Delete an agent profile (repeatable).", "agent-profiles").no_content(204),
        doc("GET", "/admin/agent-runs", "List every user's API-started runs and direct tool calls, newest first (a tool call withholds task and result).", "agent-runs")
            .paged()
            .query("user", string(), "Only runs of this user (username).")
            .query("conversation", uuid(), "Only runs of this conversation.")
            .query("status", r("RunStatus"), "Only runs in this status.")
            .query("profile", string(), "Only runs of this agent profile.")
            .query("capability", string(), "Only runs this capability started (`started_via` is `capability:<name>`).")
            .query("parent_task", uuid(), "Only runs whose task is a child of this task.")
            .ok(200, page(item()))
            .errors(&["invalid_id", "invalid_capability"]),
        doc("GET", "/admin/agent-runs/:id", "One run (an agent run or a direct tool call).", "agent-runs").ok(200, full()),
        doc("POST", "/admin/agent-runs/:id/cancel", "Cancel a background run (202 requested, 200 when its task already ended).", "agent-runs")
            .ok(202, full())
            .ok(200, full())
            .errors(&["foreground_run"]),
    ]
}
