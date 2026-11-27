//! `PUT|GET|DELETE /admin/agent-profiles/:name`, `GET /admin/agent-profiles` (grant `admin:agent_profiles`) and
//! `GET /admin/agent-runs[/:id]` (grant `admin:agent_runs`), docs/specs/2026-11-21-v2-subagents.md sections 4.2 and Q18.
//! Exposure: `admin:agent_runs` shows every user's run, including task text, profile snapshot and result previews, just
//! as `admin:tasks` shows other users' task descriptions and results; grant it as sensitively.
//! Reads need `read`, mutations `admin`. A PUT is validated field by field (`validation::agent_profile_errors`) before any
//! database write; its body answers with the stored profile plus `warnings` (only when there are some).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_policy::Verb;
use kubeclaw_store::agent_profile::{self, AgentMode, AgentProfile, PutOutcome, MAX_PROFILES};
use kubeclaw_store::agent_run::{self, RunFilter, RunRow, RunStatus};
use kubeclaw_store::registry;
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::error::AdminError;
use super::pagination::{parse_ts_id, ts_id_key, AdminQuery, Page, PageQuery};
use super::validation;
use super::{authenticated_principal, require_admin_grant, AdminJson, AdminState};

const PROFILES_GRANT: &str = "admin:agent_profiles";
const RUNS_GRANT: &str = "admin:agent_runs";

fn profile_view(p: &AgentProfile) -> Value {
    json!({
        "name": p.name,
        "description": p.description,
        "system_prompt": p.system_prompt,
        "model": p.model,
        "tools": p.tools,
        "max_iterations": p.max_iterations,
        "max_output_tokens": p.max_output_tokens,
        "timeout_seconds": p.timeout_seconds,
        "default_deadline_seconds": p.default_deadline_seconds,
        "modes": p.modes.as_str(),
        "thinking_budget_tokens": p.thinking_budget_tokens,
        "updated_at": p.updated_at,
    })
}

/// A run in a list: no `profile_snapshot`, `effective_tools` or `task_text` (up to 48 000 characters each row).
fn run_summary(r: &RunRow) -> Value {
    json!({
        "id": r.id,
        "profile": r.profile,
        "mode": r.mode,
        "principal": r.principal,
        "conversation_id": r.conversation_id,
        "channel_instance_id": r.channel_instance_id,
        "conversation_ref": r.conversation_ref,
        "parent_turn_id": r.parent_turn_id,
        "parent_tool_use_id": r.parent_tool_use_id,
        "task_id": r.task_id,
        "status": r.status,
        "model": r.model,
        "iterations": r.iterations,
        "tool_calls": r.tool_calls,
        "model_calls": r.model_calls,
        "input_tokens": r.input_tokens,
        "output_tokens": r.output_tokens,
        "result_preview": r.result_preview,
        "created_at": r.created_at,
        "started_at": r.started_at,
        "ended_at": r.ended_at,
        "started_by": r.started_by,
        "started_via": r.started_via,
    })
}

fn run_full(r: &RunRow, pending_approval_id: Option<Uuid>) -> Value {
    let mut v = run_summary(r);
    v["profile_snapshot"] = r.profile_snapshot.clone();
    v["effective_tools"] = r.effective_tools.clone();
    v["task_text"] = Value::String(r.task_text.clone());
    v["attachments"] = r.attachments.clone();
    v["owner_instance"] = serde_json::json!(r.owner_instance);
    v["lease_until"] = serde_json::json!(r.lease_until);
    // Counts only (T11): no transcript content is ever shown.
    v["resume_count"] = serde_json::json!(r.resume_count);
    v["compactions"] = serde_json::json!(r.compactions);
    // Approvals (P11): how many times the run parked, whether it can be asked at all, and the id of the approval a `waiting` run is parked
    // on. The id only: the parked call (tool arguments) is never shown here; the arguments are the owner's alone.
    // Nesting lineage (N2, N6).
    v["run_depth"] = serde_json::json!(r.run_depth);
    v["parent_run_id"] = serde_json::json!(r.parent_run_id);
    v["approvals"] = serde_json::json!(r.approvals);
    v["approval_reachable"] = serde_json::json!(r.approval_reachable);
    v["pending_approval_id"] = serde_json::json!(pending_approval_id);
    v
}

/// `GET /admin/agent-profiles`: every profile (at most 20), ordered by name.
pub async fn list_agent_profiles_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, PROFILES_GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    let rows = agent_profile::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    let page = Page::from_all(rows, &page, |p| vec![p.name.clone()]);
    Ok(Json(page.map(|p| profile_view(&p))))
}

/// `GET /admin/agent-profiles/:name`.
pub async fn get_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, PROFILES_GRANT, Verb::Read).await?;
    let p = agent_profile::get(&state.pool, &name)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found(format!("no agent profile named `{name}`")))?;
    Ok(Json(profile_view(&p)))
}

/// `PUT /admin/agent-profiles/:name`: 201 created, 200 updated; 400 naming the first offending field; 409
/// `limit_reached` for a 21st profile.
pub async fn put_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    AdminJson(body): AdminJson<Value>,
) -> Result<Response, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, PROFILES_GRANT, Verb::Admin).await?;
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
        timeout_seconds: int("timeout_seconds", 300),
        default_deadline_seconds: int("default_deadline_seconds", 3600),
        modes: body.get("modes").and_then(Value::as_str).and_then(AgentMode::parse).unwrap_or(AgentMode::Both),
        thinking_budget_tokens: match body.get("thinking_budget_tokens").and_then(Value::as_i64) {
            None => None,
            Some(n) => Some(i32::try_from(n).map_err(|_| {
                AdminError::bad_request("invalid_agent_profile", "thinking_budget_tokens is out of range").with_field("thinking_budget_tokens")
            })?),
        },
        updated_at: chrono::Utc::now(),
    };
    let tool_names: Vec<String> = registry::list_tools(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(|t| t.name)
        .collect();
    let capabilities: Vec<String> = registry::list_capabilities(&state.pool)
        .await
        .map_err(|_| AdminError::internal())?
        .into_iter()
        .map(|c| c.name)
        .collect();
    let mut warnings = validation::agent_profile_tool_warnings(&profile.tools, &tool_names, &capabilities);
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
    let mut out = profile_view(&stored);
    if !warnings.is_empty() {
        out["warnings"] = json!(warnings);
    }
    Ok((status, Json(out)).into_response())
}

/// `DELETE /admin/agent-profiles/:name`: 204; 404 when absent. A running run keeps its snapshot (Q21).
pub async fn delete_agent_profile_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, PROFILES_GRANT, Verb::Admin).await?;
    let removed = agent_profile::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())?;
    if !removed {
        return Err(AdminError::not_found(format!("no agent profile named `{name}`")));
    }
    tracing::info!(admin = %principal.0, profile = %name, "admin agent profile deleted");
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub(crate) struct ListRunsQuery {
    principal: Option<String>,
    conversation: Option<String>,
    status: Option<String>,
    profile: Option<String>,
}

/// `GET /admin/agent-runs[?principal=<username>&conversation=<uuid>&status=&profile=&limit=&cursor=]`: newest first.
pub async fn list_agent_runs_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(q): AdminQuery<ListRunsQuery>,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RUNS_GRANT, Verb::Read).await?;
    let page = page.resolve()?;
    let after = parse_ts_id(&page.after)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(RunStatus::parse(s).ok_or_else(|| {
            AdminError::bad_request("invalid_status", format!("{s:?} is not a run status")).with_field("status")
        })?),
    };
    let conversation_id = match q.conversation.as_deref() {
        None => None,
        Some(c) => Some(Uuid::parse_str(c).map_err(|_| {
            AdminError::bad_request("invalid_id", "conversation must be a UUID").with_field("conversation")
        })?),
    };
    let owner = match &q.principal {
        None => None,
        Some(username) => {
            let id: Option<Uuid> = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = $1"#)
                .bind(username)
                .fetch_optional(&state.pool)
                .await
                .map_err(|_| AdminError::internal())?;
            Some(id.ok_or_else(|| {
                AdminError::not_found(format!("no user named `{username}`")).with_field("principal")
            })?)
        }
    };
    let filter = RunFilter { principal: owner, status, profile: q.profile.clone(), conversation_id };
    let rows = agent_run::list_page(&state.pool, &filter, after, page.limit + 1)
        .await
        .map_err(|_| AdminError::internal())?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id));
    Ok(Json(page.map(|r| run_summary(&r))))
}

/// `GET /admin/agent-runs/:id`: the run with its profile snapshot, effective tools and task text.
pub async fn get_agent_run_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RUNS_GRANT, Verb::Read).await?;
    let id = Uuid::parse_str(&id)
        .map_err(|_| AdminError::bad_request("invalid_id", "agent run id must be a UUID").with_field("id"))?;
    let run = agent_run::get(&state.pool, id)
        .await
        .map_err(|_| AdminError::internal())?
        .ok_or_else(|| AdminError::not_found(format!("no agent run `{id}`")))?;
    let pending = agent_run::pending_approval_id(&state.pool, id).await.map_err(|_| AdminError::internal())?;
    Ok(Json(run_full(&run, pending)))
}
