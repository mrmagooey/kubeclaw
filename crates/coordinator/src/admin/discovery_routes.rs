//! Caller discovery (API programme cycle F, finding F-02; docs/specs/2026-12-06-v2-api-consistency.md O9): what the caller may start.
//!
//! - `GET /v1/tools[?name=]`: the tools `POST /v1/tool-calls` would accept from this caller now.
//! - `GET /v1/agent-profiles`: the agent profiles `POST /v1/agent-runs` would accept from this caller now.
//!
//! Both are `{items, next_cursor}` collections (`limit`, `cursor`), computed by `turn::agent::discovery` with the SAME decision code
//! the starts use (see that module), under a non-auditing policy view, so a listing writes no `authz_audit` row. Credentials: a login
//! session, a plain key and an approvals key; a tool-scoped key reaches `GET /v1/tools` (narrowed to its scope) and nothing of
//! `GET /v1/agent-profiles` (`403 key_scope`, as for every route outside `/v1/tool-calls*`). Like a start, both answer
//! `404 agent_run_api_disabled` when `KUBECLAW_AGENT_RUN_API` is off and `503 agent_run_api_unavailable` before the launcher is wired.
//!
//! What an item shows: a tool's `name`, `description`, `args_json_schema` (as registered) and `requires_approval`; a profile's `name`,
//! `description`, `default_deadline_secs` and `tools`. Withheld: everything operator-side (image, resources, exec, volumes, credentials
//! the tool uses, a profile's system prompt, model and thinking budget): the caller cannot read those anywhere else either.
//! `requires_approval` is true when the tool is gated, so a start must say `approvals: true`; a gated tool is listed only because a
//! start with approvals would accept it.

#![allow(clippy::result_large_err)]

use std::sync::Arc;

use axum::extract::State;
use axum::http::{StatusCode, Uri};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

use super::access::{Access, AdminRoutes, Authed};
use super::agent_run_api as runs;
use super::error::AdminError;
use super::pagination::Page;
use super::strict::{self, strict_page, StrictPage};
use super::tool_call_api;
use super::AdminState;
use crate::turn::agent::api::ApiRunStarter;
use crate::turn::agent::discovery::ToolFilter;

const TOOLS: Access = Access::Authenticated {
    handler_enforced: Some(
        "session or API key; the tools this caller may call through /v1/tool-calls, narrowed to a tool-scoped key's scope",
    ),
};
const PROFILES: Access = Access::Authenticated {
    handler_enforced: Some("session or API key (not a tool-scoped key); the agent profiles this caller may name on /v1/agent-runs"),
};

pub(crate) fn routes() -> AdminRoutes {
    AdminRoutes::new().get("/v1/tools", tools_route, TOOLS).get(
        "/v1/agent-profiles",
        profiles_route,
        PROFILES,
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolsQuery {
    name: Option<String>,
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ToolsQuery);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfilesQuery {
    limit: Option<u32>,
    cursor: Option<String>,
}
strict_page!(ProfilesQuery);

/// The caller's starter: the same gates as a start (anonymous 401, disabled 404, unwired 503).
fn starter(
    state: &AdminState,
    authed: &Authed,
) -> Result<(kubeclaw_store::PrincipalId, Arc<dyn ApiRunStarter>), AdminError> {
    let principal = runs::start_caller(state, authed)?;
    match state.agent_run_api.as_ref().and_then(|w| w.upgrade()) {
        Some(s) => Ok((principal, s)),
        None => Err(AdminError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "agent_run_api_unavailable",
            crate::turn::agent::api::UNAVAILABLE_TEXT,
        )),
    }
}

async fn tools_route(State(state): State<Arc<AdminState>>, authed: Authed, uri: Uri) -> Response {
    runs::finish(tools(&state, &authed, &uri).await)
}

async fn tools(state: &AdminState, authed: &Authed, uri: &Uri) -> Result<Response, AdminError> {
    let (principal, starter) = starter(state, authed)?;
    let q: ToolsQuery = strict::parse_query_str(uri.query())?;
    let page = q.page().resolve()?;
    // A key's own limit narrows the listing; a scope that cannot be read refuses (never an unscoped listing).
    let scope = tool_call_api::key_scope(state, authed).await?;
    // Both narrow the registry before anything is evaluated.
    let filter = ToolFilter {
        name: q.name.clone(),
        scope,
    };
    let offers = starter
        .callable_tools(principal, &filter)
        .await
        .map_err(runs::internal)?;
    let items = Page::from_all(offers, &page, |t| vec![t.name.clone()]).map(|t| {
        json!({
            "name": t.name,
            "description": t.description,
            "args_json_schema": t.args_json_schema,
            "requires_approval": t.requires_approval,
        })
    });
    Ok(runs::json_response(StatusCode::OK, to_value(items)))
}

async fn profiles_route(
    State(state): State<Arc<AdminState>>,
    authed: Authed,
    uri: Uri,
) -> Response {
    runs::finish(profiles(&state, &authed, &uri).await)
}

async fn profiles(state: &AdminState, authed: &Authed, uri: &Uri) -> Result<Response, AdminError> {
    let (principal, starter) = starter(state, authed)?;
    let q: ProfilesQuery = strict::parse_query_str(uri.query())?;
    let page = q.page().resolve()?;
    let offers = starter
        .startable_profiles(principal)
        .await
        .map_err(runs::internal)?;
    let items = Page::from_all(offers, &page, |p| vec![p.name.clone()]).map(|p| {
        json!({
            "name": p.name,
            "description": p.description,
            "default_deadline_secs": p.default_deadline_secs,
            "tools": p.tools,
        })
    });
    Ok(runs::json_response(StatusCode::OK, to_value(items)))
}

fn to_value(page: Page<Value>) -> Value {
    json!({"items": page.items, "next_cursor": page.next_cursor})
}

/// The declarations of these routes.
pub(crate) fn api() -> Vec<super::openapi::RouteDoc> {
    use super::openapi::doc;
    use super::openapi::schema::*;
    const GATES: &[&str] = &["agent_run_api_disabled", "agent_run_api_unavailable"];
    let tool = obj(vec![
        ("name", string()),
        ("description", string()),
        ("args_json_schema", any()),
        ("requires_approval", boolean()),
    ]);
    let profile = obj(vec![
        ("name", string()),
        ("description", string()),
        ("default_deadline_secs", integer()),
        ("tools", array(string())),
    ]);
    vec![
        doc(
            "GET",
            "/v1/tools",
            "The tools the caller may call through `/v1/tool-calls` now.",
            "discovery",
        )
        .query("name", string(), "Only the tool of this exact name.")
        .paged()
        .ok(200, page(tool))
        .errors(GATES),
        doc(
            "GET",
            "/v1/agent-profiles",
            "The agent profiles the caller may start through `/v1/agent-runs` now.",
            "discovery",
        )
        .paged()
        .ok(200, page(profile))
        .errors(GATES),
    ]
}
