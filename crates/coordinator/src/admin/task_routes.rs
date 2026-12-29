//! `GET /admin/tasks`, `GET /admin/tasks/:id` and `POST /admin/tasks/:id/cancel` (G5b,
//! docs/specs/2026-10-06-v2-background-tasks.md §11.2). Grant kind `admin:tasks`; the bootstrap admin's
//! `admin:*` covers it through the same generic matcher every `admin:<kind>` grant uses -- no seed code.
//! No escalation guard: a cancel grants nothing. The list exposes OTHER principals' task descriptions and
//! result previews, so it has its own grant (the `audit_routes.rs` reasoning).

use std::sync::Arc;

use axum::extract::State;
use axum::Json;
use kubeclaw_store::task::{self, CancelTaskOutcome, TaskId, TaskRow, TaskStatus, TreeChild};
use kubeclaw_store::PrincipalId;
use serde::Deserialize;

use super::error::AdminError;
use super::timefmt;
use super::userref::UserRefs;
use super::strict::{AdminPath, NoBody, NoParams, StrictPage, StrictQuery, strict_page};
use super::pagination::{parse_ts_id, ts_id_key, Page};
use super::access::Authed;
use super::{require_admin_grant, AdminState};
use kubeclaw_policy::Verb;


/// A store failure becomes a bodiless 500; the cause is logged, never sent to the client.
fn internal(e: impl std::fmt::Display) -> AdminError {
    tracing::error!(error = %e, "admin task route failed");
    AdminError::internal()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListTasksQuery {
    user: Option<String>,
    status: Option<String>,
    parent_task: Option<String>,
    source: Option<String>,
    capability: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ListTasksQuery);

/// The `source` and `capability` filters of the list, as the `source` column value to match and the capability name. A
/// capability implies `source = 'capability'` and conflicts with `job` and `agent`.
fn parse_source_filters(
    source: Option<&str>,
    capability: Option<&str>,
) -> Result<(Option<&'static str>, Option<String>), AdminError> {
    let source = match source {
        None => None,
        Some("capability") => Some("capability"),
        Some("job") => Some("job"),
        Some("agent") => Some("agent"),
        Some(_) => {
            return Err(AdminError::bad_request("invalid_source", "`source` is not a task source").with_field("source"))
        }
    };
    let capability = match capability {
        None => None,
        Some(c) if crate::agent_names::valid_capability_name(c) => Some(c.to_string()),
        Some(_) => {
            return Err(
                AdminError::bad_request("invalid_capability", "`capability` is not a capability name").with_field("capability")
            )
        }
    };
    if capability.is_some() {
        if matches!(source, Some("job") | Some("agent")) {
            return Err(AdminError::bad_request(
                "conflicting_parameters",
                "capability implies source=capability and conflicts with source=job and source=agent",
            )
            .with_field("capability"));
        }
        return Ok((Some("capability"), capability));
    }
    Ok((source, None))
}

/// One entry of the admin views. The list never carries `result_content`; `GET :id` adds it while retained. `users` holds the owner
/// and the cancelling user of every row of the page (one lookup).
fn task_json(row: &TaskRow, users: &UserRefs, parents: &Parents) -> serde_json::Value {
    let mut v = task_object(row, users, parents);
    if is_tool_call_task(row) {
        // A direct tool call's task describes its arguments and holds the tool's output: the owner's alone (a restricted view omits keys).
        if let Some(m) = v.as_object_mut() {
            for k in ["description", "result_preview", "progress", "progress_at"] {
                m.remove(k);
            }
        }
    }
    v
}

/// The task of a direct tool call (`POST /v1/tool-calls`): a background run of the reserved profile.
fn is_tool_call_task(row: &TaskRow) -> bool {
    row.source == "agent" && row.capability == kubeclaw_store::agent_run::TOOL_CALL_PROFILE
}

/// The `external_id` of each parent task of a page, by parent id.
type Parents = std::collections::HashMap<uuid::Uuid, String>;

/// `{id, external_id}` of the task's parent (the shape of the gateway's run view); `null` for a task that is not a child.
fn parent_task_json(row: &TaskRow, parents: &Parents) -> serde_json::Value {
    row.parent_task_id.map_or(serde_json::Value::Null, |id| {
        serde_json::json!({"id": id.to_string(), "external_id": parents.get(&id)})
    })
}

/// The capability named by a `cancelled_by` label of the prefixes `capability-self` (a capability ended its own task) and
/// `capability` (a child cancelled through the agent-runs route): the text after the first `:`. Any other label is `None`.
pub(crate) fn cancelled_by_capability(cancelled_by: Option<&str>) -> Option<&str> {
    let (prefix, name) = cancelled_by?.split_once(':')?;
    matches!(prefix, "capability-self" | "capability").then_some(name)
}

fn task_object(row: &TaskRow, users: &UserRefs, parents: &Parents) -> serde_json::Value {
    let (budget, spent) = crate::task_budget::views(
        kubeclaw_store::task_budget::TaskBudgetValues { tokens: row.budget_tokens, cost_microusd: row.budget_cost_microusd },
        row.spent_tokens,
        row.spent_cost_microusd,
    );
    serde_json::json!({
        "id": row.id.0.to_string(),
        "source": row.source,
        "capability": row.capability,
        "external_id": row.external_id,
        "user": users.get(row.principal.0),
        "channel_instance": row.channel_instance,
        "conversation_ref": row.conversation_ref,
        "origin_turn_id": row.origin_turn_id,
        "description": row.description,
        "status": row.status.as_str(),
        "delivery": row.delivery.as_str(),
        "delivery_attempts": row.delivery_attempts,
        "delivery_reason": row.delivery_reason,
        "created_at": timefmt::rfc3339(row.created_at),
        "deadline_at": timefmt::rfc3339(row.deadline_at),
        "ended_at": timefmt::value(row.ended_at),
        "delivered_at": timefmt::value(row.delivered_at),
        "group": row.group_id.map(|g| g.to_string()),
        "cancelled_by": users.actor(row.cancelled_by.as_deref()),
        "cancelled_by_capability": cancelled_by_capability(row.cancelled_by.as_deref()),
        "cancel_reason": row.cancel_reason,
        "cancel_note": row.cancel_note,
        "progress": row.progress_note,
        "progress_at": timefmt::value(row.progress_at),
        "result_is_error": row.result_is_error,
        "result_preview": row.result_preview,
        "result_filtered": row.result_filtered.as_str(),
        "result_pruned_at": timefmt::value(row.result_pruned_at),
        "nested_calls": row.nested_calls,
        "parent_task": parent_task_json(row, parents),
        "budget": budget,
        "spent": spent,
    })
}

/// Order, as every admin route: auth, grant, input validation (400), `user` resolution (404 for an
/// unknown username), then the keyset query (`limit + 1` rows, the extra one decides `next_cursor`).
pub async fn list_tasks_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<ListTasksQuery>,
) -> Result<Json<Page<serde_json::Value>>, AdminError> {
    let page = q.page().resolve()?;
    let after = parse_ts_id(&page.after)?;
    let status = match q.status.as_deref() {
        None => None,
        Some(s) => Some(
            TaskStatus::parse(s)
                .ok_or_else(|| AdminError::bad_request("invalid_status", "unknown status").with_field("status"))?,
        ),
    };
    let (source, capability) = parse_source_filters(q.source.as_deref(), q.capability.as_deref())?;
    let filter = match &q.user {
        Some(username) => {
            let id: Option<uuid::Uuid> =
                kubeclaw_store::rbac::user_id_by_username(&state.pool, username)
                    .await
                    .map_err(internal)?;
            Some(PrincipalId(id.ok_or_else(|| {
                AdminError::not_found("no such user").with_field("user")
            })?))
        }
        None => None,
    };
    let parent = match q.parent_task.as_deref() {
        None => None,
        Some(t) => Some(uuid::Uuid::parse_str(t).map_err(|_| {
            AdminError::bad_request("invalid_id", "parent_task must be a UUID").with_field("parent_task")
        })?),
    };
    let rows = task::list_tasks_admin(&state.pool, filter, status, page.limit + 1, after, parent, source, capability.as_deref())
        .await
        .map_err(internal)?;
    let page = Page::from_probe(rows, page.limit, |r| ts_id_key(r.created_at, r.id.0));
    let users = users_of(&state, &page.items).await?;
    let parents = parents_of(&state.pool, &page.items).await?;
    Ok(Json(page.map(|r| task_json(&r, &users, &parents))))
}

pub async fn get_task_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = TaskId(id);
    let row = task::get_task(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AdminError::not_found(format!("no task with id `{}`", id.0)))?;
    Ok(Json(full_view(&state, &row).await?))
}

/// The `GET :id` object: the list entry plus `result_content` while retained.
async fn full_view(state: &AdminState, row: &TaskRow) -> Result<serde_json::Value, AdminError> {
    let users = users_of(state, std::slice::from_ref(row)).await?;
    let parents = parents_of(&state.pool, std::slice::from_ref(row)).await?;
    Ok(render_full(row, &users, &parents))
}

/// [`full_view`] after a cancel took effect: a failed user lookup falls back to unresolved references instead of an error answer.
async fn full_view_after_effect(state: &AdminState, row: &TaskRow) -> serde_json::Value {
    let users = UserRefs::load_after_effect(&state.pool, user_ids_of(std::slice::from_ref(row))).await;
    let parents = parents_of(&state.pool, std::slice::from_ref(row)).await.unwrap_or_default();
    render_full(row, &users, &parents)
}

fn render_full(row: &TaskRow, users: &UserRefs, parents: &Parents) -> serde_json::Value {
    let mut v = task_json(row, users, parents);
    if !is_tool_call_task(row) {
        v["result_content"] = row
            .result_content
            .clone()
            .unwrap_or(serde_json::Value::Null);
    }
    v
}

/// The `external_id` of the parent tasks of `rows`, in one lookup.
async fn parents_of(pool: &sqlx::PgPool, rows: &[TaskRow]) -> Result<Parents, AdminError> {
    let mut ids: Vec<uuid::Uuid> = rows.iter().filter_map(|r| r.parent_task_id).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.is_empty() {
        return Ok(Parents::new());
    }
    Ok(task::external_ids_of(pool, &ids).await.map_err(internal)?.into_iter().collect())
}

/// The owners and cancelling users of `rows`, in one lookup.
async fn users_of(state: &AdminState, rows: &[TaskRow]) -> Result<UserRefs, AdminError> {
    UserRefs::load(&state.pool, user_ids_of(rows)).await
}

fn user_ids_of(rows: &[TaskRow]) -> Vec<uuid::Uuid> {
    let mut ids = Vec::new();
    for r in rows {
        ids.push(r.principal.0);
        ids.extend(r.cancelled_by.as_deref().and_then(super::userref::actor_user));
    }
    ids
}

/// `POST /admin/tasks/:id/cancel`: cancel, idempotent. A running task becomes `cancelled` (`200`, the task object); any other status
/// is answered as it is and left alone (a pending delivery included). `404` for an unknown id. The audit trail is the `info` line
/// naming the operator, the `authz_audit` row under `task:<id>` and the durable `cancelled_by = 'admin:<operator>'`.
pub async fn cancel_task_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
    _: NoBody,
) -> Result<Json<serde_json::Value>, AdminError> {
    let id = TaskId(id);
    let outcome = task::admin_cancel_task(&state.pool, id, principal)
        .await
        .map_err(internal)?;
    let outcome_str = match outcome {
        CancelTaskOutcome::Cancelled => {
            if let Ok(Some(row)) = task::get_task(&state.pool, id).await {
                crate::task::audit_task(
                    &state.pool,
                    &row,
                    "allow",
                    &format!("task cancelled by admin {}", principal.0),
                )
                .await;
                crate::task::report_task_settled(state.turns.activity(), &row);
            }
            "cancelled"
        }
        CancelTaskOutcome::AlreadyFinished(s) => s.as_str(),
        CancelTaskOutcome::NotFound => {
            return Err(AdminError::not_found(format!("no task with id `{}`", id.0)))
        }
    };
    tracing::info!(
        admin = %principal.0, kind = "task", name = %id.0, action = "cancel",
        outcome = outcome_str, "admin task cancel"
    );
    let row = task::get_task(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AdminError::not_found(format!("no task with id `{}`", id.0)))?;
    Ok(Json(full_view_after_effect(&state, &row).await))
}

/// The most children a tree shows.
const TREE_CHILD_CAP: usize = 256;

/// `GET /admin/tasks/:id/tree`: the task and its child tasks with their runs. The middleware checked `read admin:tasks`; the runs are a
/// second resource, so `read admin:agent_runs` is checked here BEFORE any row is read.
pub async fn task_tree_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(id): AdminPath<uuid::Uuid>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<serde_json::Value>, AdminError> {
    // The path id is parsed before this check (400 before 403), as on the other second-check routes.
    require_admin_grant(state.policy.as_ref(), principal, "admin:agent_runs", Verb::Read).await?;
    let id = TaskId(id);
    let row = task::get_task(&state.pool, id)
        .await
        .map_err(internal)?
        .ok_or_else(|| AdminError::not_found(format!("no task with id `{}`", id.0)))?;
    let mut kids = task::tree_children(&state.pool, id, TREE_CHILD_CAP as i64 + 1).await.map_err(internal)?;
    let truncated = kids.len() > TREE_CHILD_CAP;
    kids.truncate(TREE_CHILD_CAP);
    let users = users_of(&state, std::slice::from_ref(&row)).await?;
    let parents = parents_of(&state.pool, std::slice::from_ref(&row)).await?;
    Ok(Json(serde_json::json!({
        "task": task_json(&row, &users, &parents),
        "children": kids.iter().map(tree_child_json).collect::<Vec<_>>(),
        "truncated": truncated,
    })))
}

/// One child of a tree. A direct tool call's child shows no progress note (the note may quote the call).
fn tree_child_json(c: &TreeChild) -> serde_json::Value {
    let tool_call = c.profile == kubeclaw_store::agent_run::TOOL_CALL_PROFILE;
    let mut v = serde_json::json!({
        "task_id": c.task_id.to_string(),
        "run_id": c.run_id.map(|r| r.to_string()),
        "kind": if tool_call { "tool_call" } else { "agent_run" },
        "profile": c.profile,
        "status": c.status.as_str(),
        "run_status": c.run_status,
        "cancel_reason": c.cancel_reason,
        "created_at": timefmt::rfc3339(c.created_at),
        "ended_at": timefmt::value(c.ended_at),
    });
    if !tool_call {
        v["progress"] = serde_json::json!(c.progress_note);
        v["progress_at"] = timefmt::value(c.progress_at);
    }
    v
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let item = || one_of(vec![r("Task"), r("TaskToolCall")]);
    let full = || one_of(vec![r("TaskDetail"), r("TaskToolCall")]);
    vec![
        doc("GET", "/admin/tasks", "List every user's background tasks, newest first (a direct tool call's task withholds description and result).", "tasks")
            .paged()
            .query("user", string(), "Only tasks of this user (username).")
            .query("status", enum_of(&super::openapi::enums::task_statuses()), "Only tasks in this status.")
            .query("parent_task", uuid(), "Only tasks that are children of this task.")
            .query("source", enum_of(&["capability", "job", "agent"]), "Only tasks started from this source; implied by `capability`.")
            .query("capability", string(), "Only tasks of this capability; implies `source=capability`.")
            .errors(&["invalid_id", "invalid_source", "invalid_capability", "conflicting_parameters"])
            .ok(200, page(item())),
        doc("GET", "/admin/tasks/:id", "One task.", "tasks").ok(200, full()),
        doc("GET", "/admin/tasks/:id/tree", "A task with its child tasks and their runs (also needs read on agent runs; at most 256 children).", "tasks")
            .errors(&["invalid_id"])
            .ok(200, r("TaskTree")),
        doc("POST", "/admin/tasks/:id/cancel", "Cancel a task (200 with the task as it is now; a finished task is unchanged).", "tasks").ok(200, full()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fault(source: Option<&str>, capability: Option<&str>) -> Option<(String, Option<String>)> {
        parse_source_filters(source, capability).err().map(|e| (e.code, e.field))
    }

    #[test]
    fn list_filter_validation_table() {
        for s in ["capability", "job", "agent"] {
            assert_eq!(parse_source_filters(Some(s), None).unwrap(), (Some(s), None));
        }
        for s in ["Capability", "", "usage"] {
            assert_eq!(fault(Some(s), None), Some(("invalid_source".into(), Some("source".into()))), "{s:?}");
        }
        assert_eq!(parse_source_filters(None, Some("echo")).unwrap(), (Some("capability"), Some("echo".into())));
        let long = "a".repeat(300);
        for c in ["Bad Name", "", long.as_str()] {
            assert_eq!(fault(None, Some(c)), Some(("invalid_capability".into(), Some("capability".into()))), "{c:?}");
        }
        for s in ["job", "agent"] {
            assert_eq!(fault(Some(s), Some("echo")).unwrap().0, "conflicting_parameters");
        }
        assert_eq!(
            parse_source_filters(Some("capability"), Some("echo")).unwrap(),
            (Some("capability"), Some("echo".into()))
        );
        assert_eq!(fault(Some("usage"), Some("Bad Name")).unwrap().0, "invalid_source");
    }

    #[test]
    fn cancelled_by_capability_derivation() {
        assert_eq!(cancelled_by_capability(Some("capability-self:echo")), Some("echo"));
        assert_eq!(cancelled_by_capability(Some("capability:echo")), Some("echo"));
        for by in [
            Some("admin:6f1c2a52-0b1e-4a55-9d0c-1f2e3d4c5b6a"),
            Some("system:x"),
            Some("tool:x"),
            Some("task:6f1c2a52-0b1e-4a55-9d0c-1f2e3d4c5b6a"),
            Some("capabilityx:echo"),
            Some("capability"),
            Some(""),
            None,
        ] {
            assert_eq!(cancelled_by_capability(by), None, "{by:?}");
        }
    }

    fn child(profile: &str) -> TreeChild {
        let now = chrono::Utc::now();
        TreeChild {
            task_id: uuid::Uuid::new_v4(),
            run_id: None,
            profile: profile.into(),
            status: TaskStatus::Running,
            run_status: None,
            progress_note: Some("note".into()),
            progress_at: Some(now),
            cancel_reason: None,
            created_at: now,
            ended_at: None,
        }
    }

    #[test]
    fn tree_child_json_omits_progress_for_a_tool_call() {
        let v = tree_child_json(&child(kubeclaw_store::agent_run::TOOL_CALL_PROFILE));
        assert_eq!(v["kind"], "tool_call");
        assert!(v.get("progress").is_none() && v.get("progress_at").is_none(), "{v}");
        let v = tree_child_json(&child("general"));
        assert_eq!(v["kind"], "agent_run");
        assert_eq!(v["progress"], "note");
    }
}
