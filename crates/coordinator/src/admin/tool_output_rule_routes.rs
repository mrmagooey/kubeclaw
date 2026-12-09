//! `PUT|GET|DELETE /admin/tool-output-rules/:name` and `GET /admin/tool-output-rules` (docs/specs/2026-11-29-v2-tool-output-rules.md 10).
//! Permission `admin:tool_output_rules` (read for GET, admin for PUT/DELETE). A rule's matcher value is returned as stored to a reader
//! (a literal rule may itself be a secret, so the grant is the control). Rule names and matcher values never reach a log line here;
//! the audit rows hold names and changed field names only. GET also reports `hits`: matches since process start, on the replica that
//! answers (never a metric label, `/metrics` is the unauthenticated listener).

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use kubeclaw_store::tool_output_rule::{self as store, PutResult, ToolOutputRule};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};

use super::error::AdminError;
use super::timefmt;
use super::strict::{AdminPath, NoParams, PageParams, StrictJson, StrictPage, StrictQuery};
use super::pagination::{Page};
use super::access::Authed;
use super::{AdminState};
use crate::output_rules::validate;


fn view(r: &ToolOutputRule) -> Value {
    json!({
        "name": r.name,
        "matcher": {"kind": r.matcher.kind, "value": r.matcher.value},
        "action": r.action,
        "tools": r.tools,
        "label": r.label,
        "rich": r.rich,
        "enabled": r.enabled,
        "apply_to_nested": r.apply_to_nested,
        "created_at": timefmt::rfc3339(r.created_at),
        "updated_at": timefmt::rfc3339(r.updated_at),
    })
}

fn view_with_hits(r: &ToolOutputRule, hits: &std::collections::BTreeMap<String, u64>) -> Value {
    let mut v = view(r);
    v["hits"] = json!(hits.get(&r.name).copied().unwrap_or(0));
    v
}

fn not_found(_name: &str) -> AdminError {
    AdminError::not_found("no such tool output rule")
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
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
    StrictJson(body): StrictJson<Value>,
) -> Result<Response, AdminError> {
    let invalid = |e: validate::FieldError| {
        let code = if e.message == "unknown field" { "unknown_field" } else { "invalid_rule" };
        AdminError::bad_request(code, e.message).with_field(super::strict::echoable(&e.field))
    };
    let rule = validate::validate(&name, &body).map_err(invalid)?.0;

    // The combined compile check runs inside the store's locked transaction, over the stored rules with this one applied, so two
    // concurrent PUTs cannot together make the set uncompilable.
    let outcome = store::put_checked(&state.pool, &rule, |candidate| validate::compile_check_put(candidate, &rule.name))
        .await
        .map_err(|_| AdminError::internal())?
        .map_err(invalid)?;
    let (status, stored, reason) = match outcome {
        PutResult::Created(r) => (StatusCode::CREATED, r, "created".to_string()),
        PutResult::Updated { rule: r, changed } => {
            // An idempotent PUT still writes its audit row, with the reason `unchanged`.
            let reason = if changed.is_empty() { "unchanged".to_string() } else { format!("updated: {}", changed.join(",")) };
            (StatusCode::OK, r, reason)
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
    _: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<Json<Value>, AdminError> {
    let rule = store::get(&state.pool, &name).await.map_err(|_| AdminError::internal())?.ok_or_else(|| not_found(&name))?;
    Ok(Json(view_with_hits(&rule, &state.turns.output_rules().rule_hits())))
}

pub async fn list_rules_route(
    State(state): State<Arc<AdminState>>,
    _: Authed,
    StrictQuery(q): StrictQuery<PageParams>,
) -> Result<Json<Page<Value>>, AdminError> {
    let page = q.page().resolve()?;
    let all = store::list(&state.pool).await.map_err(|_| AdminError::internal())?;
    let hits = state.turns.output_rules().rule_hits();
    let views: Vec<Value> = all.iter().map(|r| view_with_hits(r, &hits)).collect();
    Ok(Json(Page::from_all(views, &page, |v| vec![v["name"].as_str().unwrap_or_default().to_string()])))
}

pub async fn delete_rule_route(
    State(state): State<Arc<AdminState>>,
    Authed { principal, .. }: Authed,
    AdminPath(name): AdminPath<String>,
    StrictQuery(_): StrictQuery<NoParams>,
) -> Result<StatusCode, AdminError> {
    if !store::delete(&state.pool, &name).await.map_err(|_| AdminError::internal())? {
        // Repeating a delete (or deleting a name that never existed: the two cannot be told apart) is `204` too.
        super::strict::log_absent_delete("DELETE /admin/tool-output-rules/:name", &name);
        return Ok(StatusCode::NO_CONTENT);
    }
    reinstall(&state).await;
    audit(&state, principal, &name, "deleted").await;
    tracing::info!(admin = %principal.0, kind = "tool_output_rule", action = "delete", "admin tool output rule delete");
    Ok(StatusCode::NO_CONTENT)
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    let body = obj_opt(
        vec![
            ("matcher", obj(vec![("kind", enum_of(&["literal", "regex"])), ("value", string())])),
            ("action", enum_of(&["redact", "withhold"])),
            ("tools", array(string())),
        ],
        vec![
            ("name", string()),
            ("label", string()),
            ("rich", enum_of(&["keep", "drop"])),
            ("enabled", boolean()),
            ("apply_to_nested", boolean()),
        ],
    );
    vec![
        doc("GET", "/admin/tool-output-rules", "List tool output rules, ordered by name, with the matches this replica counted.", "tool-output-rules")
            .paged()
            .ok(200, page(r("ToolOutputRuleRead"))),
        doc("PUT", "/admin/tool-output-rules/:name", "Create or replace a rule (201 created, 200 replaced).", "tool-output-rules")
            .body(body)
            .ok(201, r("ToolOutputRulePut"))
            .ok(200, r("ToolOutputRulePut"))
            .errors(&["invalid_rule", "too_many_rules"]),
        doc("GET", "/admin/tool-output-rules/:name", "One rule with its match counter.", "tool-output-rules").ok(200, r("ToolOutputRuleRead")),
        doc("DELETE", "/admin/tool-output-rules/:name", "Delete a rule (repeatable).", "tool-output-rules").no_content(204),
    ]
}
