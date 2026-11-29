//! `PUT|GET|DELETE /admin/tool-output-rules/:name` and `GET /admin/tool-output-rules` (docs/specs/2026-11-29-v2-tool-output-rules.md 10).
//! Permission `admin:tool_output_rules` (read for GET, admin for PUT/DELETE). A rule's matcher value is returned as stored to a reader
//! (a literal rule may itself be a secret, so the grant is the control). Rule names and matcher values never reach a log line here;
//! the audit rows hold names and changed field names only. GET also reports `hits`: matches since process start, on the replica that
//! answers (never a metric label, `/metrics` is the unauthenticated listener).

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use chrono::SecondsFormat;
use kubeclaw_policy::Verb;
use kubeclaw_store::tool_output_rule::{self as store, PutResult, ToolOutputRule};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};

use super::error::AdminError;
use super::pagination::{AdminQuery, Page, PageQuery};
use super::AdminJson;
use super::{authenticated_principal, require_admin_grant, AdminState};
use crate::output_rules::validate;

const RESOURCE: &str = "admin:tool_output_rules";

fn view(r: &ToolOutputRule) -> Value {
    json!({
        "name": r.name,
        "matcher": {"kind": r.matcher.kind, "value": r.matcher.value},
        "action": r.action,
        "tools": r.tools,
        "label": r.label,
        "rich": r.rich,
        "enabled": r.enabled,
        "created_at": r.created_at.to_rfc3339_opts(SecondsFormat::Micros, true),
        "updated_at": r.updated_at.to_rfc3339_opts(SecondsFormat::Micros, true),
    })
}

fn view_with_hits(r: &ToolOutputRule, hits: &std::collections::BTreeMap<String, u64>) -> Value {
    let mut v = view(r);
    v["hits"] = json!(hits.get(&r.name).copied().unwrap_or(0));
    v
}

fn not_found(name: &str) -> AdminError {
    AdminError::not_found(format!("no tool output rule named `{}`", name.chars().filter(|c| !c.is_control()).take(100).collect::<String>()))
}

/// Non-fatal findings of a PUT (the response's `warnings`). Values are never mentioned.
async fn warnings(state: &AdminState, rule: &kubeclaw_store::tool_output_rule::NewRule) -> Vec<String> {
    let mut out = Vec::new();
    if !rule.enabled {
        return out;
    }
    if rule.action == "withhold" && rule.rich == "drop" {
        out.push("rich has no effect on a withhold rule: the whole result is replaced".to_string());
    }
    for tool in &rule.tools {
        if tool == "*" {
            continue;
        }
        if let Some((capability, _)) = tool.split_once("__") {
            match kubeclaw_store::capability::load_capability_manifest(&state.pool, capability).await {
                Ok(Some(_)) => {}
                Ok(None) => out.push(format!("tools: `{tool}` names a capability that is not registered")),
                Err(e) => tracing::warn!(error = %e, "reading a capability for a tool output rule warning failed"),
            }
        } else if !tool.contains('/') {
            match kubeclaw_store::registry::get_tool(&state.pool, tool).await {
                Ok(Some(_)) => {}
                Ok(None) => out.push(format!("tools: `{tool}` is not a registered tool")),
                Err(e) => tracing::warn!(error = %e, "reading a tool for a tool output rule warning failed"),
            }
        }
    }
    out
}

/// One audit row, best effort: a failed insert is logged and never undoes the write. `reason` holds field names only.
async fn audit(state: &AdminState, admin: PrincipalId, name: &str, reason: &str) {
    let resource = format!("tool_output_rule:{name}");
    if let Err(e) =
        kubeclaw_store::audit::insert_audit(&state.pool, admin.0, "admin", &resource, "allow", reason, Some("admin")).await
    {
        tracing::error!(error = %e, "writing a tool output rule audit row failed");
    }
}

/// Rebuilds the live snapshot through the serialized reload path. A failure is logged: the refresher converges within seconds.
async fn reinstall(state: &AdminState) {
    if let Err(e) = state.turns.output_rules().reload(&state.pool).await {
        tracing::warn!(error = %e, "reloading tool output rules after an admin write failed; the refresher will retry");
    }
}

pub async fn put_rule_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    AdminJson(body): AdminJson<Value>,
) -> Result<Response, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Admin).await?;

    let invalid = |e: validate::FieldError| AdminError::bad_request("invalid_rule", e.message).with_field(e.field);
    let rule = validate::validate(&name, &body).map_err(invalid)?.0;

    // The candidate set: the stored rules with this one applied (it only needs to compile, so the timestamps are placeholders).
    let stored = store::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    let now = chrono::Utc::now();
    let mut candidate: Vec<ToolOutputRule> = stored.into_iter().filter(|r| r.name != rule.name).collect();
    candidate.push(ToolOutputRule {
        name: rule.name.clone(),
        matcher: rule.matcher.clone(),
        action: rule.action.clone(),
        tools: rule.tools.clone(),
        label: rule.label.clone(),
        rich: rule.rich.clone(),
        enabled: rule.enabled,
        created_at: now,
        updated_at: now,
    });
    validate::compile_check(&candidate).map_err(invalid)?;

    let outcome = store::put(&state.pool, &rule).await.map_err(|_| AdminError::internal())?;
    let (status, stored, reason) = match outcome {
        PutResult::Created(r) => (StatusCode::CREATED, r, "created".to_string()),
        PutResult::Updated { rule: r, changed } => {
            let list = if changed.is_empty() { "-".to_string() } else { changed.join(",") };
            (StatusCode::OK, r, format!("updated: {list}"))
        }
        PutResult::TooMany => {
            return Err(AdminError::conflict(
                "too_many_rules",
                format!("at most {} tool output rules may exist (disabled ones count); delete one first", store::MAX_RULES),
            ));
        }
    };
    reinstall(&state).await;
    audit(&state, principal, &stored.name, &reason).await;
    tracing::info!(admin = %principal.0, kind = "tool_output_rule", action = "put", outcome = %reason, "admin tool output rule put");

    let mut out = view(&stored);
    out["warnings"] = json!(warnings(&state, &rule).await);
    Ok((status, Json(out)).into_response())
}

pub async fn get_rule_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Read).await?;
    let rule = store::get(&state.pool, &name).await.map_err(|_| AdminError::internal())?.ok_or_else(|| not_found(&name))?;
    Ok(Json(view_with_hits(&rule, &state.turns.output_rules().rule_hits())))
}

pub async fn list_rules_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    AdminQuery(page): AdminQuery<PageQuery>,
) -> Result<Json<Page<Value>>, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Read).await?;
    let page = page.resolve()?;
    let all = store::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    let hits = state.turns.output_rules().rule_hits();
    let views: Vec<Value> = all.iter().map(|r| view_with_hits(r, &hits)).collect();
    Ok(Json(Page::from_all(views, &page, |v| vec![v["name"].as_str().unwrap_or_default().to_string()])))
}

pub async fn delete_rule_route(
    State(state): State<Arc<AdminState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<StatusCode, AdminError> {
    let principal = authenticated_principal(&state, &headers).await?;
    require_admin_grant(state.policy.as_ref(), principal, RESOURCE, Verb::Admin).await?;
    if !store::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())? {
        return Err(not_found(&name));
    }
    reinstall(&state).await;
    audit(&state, principal, &name, "deleted").await;
    tracing::info!(admin = %principal.0, kind = "tool_output_rule", action = "delete", "admin tool output rule delete");
    Ok(StatusCode::NO_CONTENT)
}
