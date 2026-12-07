//! Caller discovery (API programme cycle F, F-02): what an authenticated caller could start through the API right now.
//!
//! - [`callable_tools`] (`GET /v1/tools`): the tools `POST /v1/tool-calls` would not refuse as `tool_not_available`.
//! - [`startable_profiles`] (`GET /v1/agent-profiles`): the profiles `POST /v1/agent-runs` would not refuse as `agent_not_available`.
//!
//! Each asks the SAME functions the start asks, not copies of them: `api::authorize_start` (the API permission, user grant AND the API
//! channel's ceiling), `tools::visible_registry_tools` (the registry listing), [`super::tool_callable`] (the direct-call decision),
//! `tools::authorize_agent_via`, [`super::mode_allowed`] and [`super::model_allowed`] (the profile checks), [`super::effective_tools`]
//! (what a run is offered). The only difference is the policy handed in: [`kubeclaw_policy::DryRun`], whose `authorize` is the real
//! decision without its audit row, so a GET writes no `authz_audit` row per tool or profile, and spends no quota and takes no slot.
//! A listing is a snapshot: a grant that changes after it is not seen (the start decides again).
//!
//! What an offer carries is what the caller may already learn by being offered the tool or profile: names, descriptions, the argument
//! schema, the default deadline. Never an image, a resource limit, an exec path, a credential, a system prompt, a model or a thinking
//! budget.

use kubeclaw_policy::DryRun;
use kubeclaw_store::PrincipalId;
use serde_json::Value;
use uuid::Uuid;

use super::api::{api_context, authorize_start, API_RUNS_RESOURCE, API_TOOL_CALLS_RESOURCE};
use super::API_VIA;
use super::{
    effective_tools, mode_allowed, model_allowed, tool_call_profile, tool_callable, EffectiveRules,
};
use crate::turn::tools::{authorize_agent_via, visible_registry_tools, AgentToolMode, VisibleTool};
use crate::turn::{volume, TurnContext, TurnDeps};
use kubeclaw_store::agent_profile;

/// One tool a caller may call directly.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolOffer {
    pub name: String,
    pub description: String,
    /// The argument schema as registered.
    pub args_json_schema: Value,
    /// A call is gated: it needs `approvals: true` on the start (and its owner's decision).
    pub requires_approval: bool,
}

/// One agent profile a caller may name on a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileOffer {
    pub name: String,
    pub description: String,
    pub default_deadline_secs: i64,
    /// The tools a run of the profile would be offered to this caller (a start without `approvals`).
    pub tools: Vec<String>,
}

/// The context the start's admission runs under; the run id is never stored.
fn discovery_context(principal: PrincipalId) -> TurnContext {
    api_context(principal, Uuid::new_v4())
}

/// The registry listing of `ctx` for the dry-run policy, as a start's listing builds it.
async fn registry_listing(
    deps: &TurnDeps,
    dry: &DryRun<'_>,
    ctx: &TurnContext,
) -> anyhow::Result<Vec<VisibleTool>> {
    let mut volume_asked = std::collections::HashMap::new();
    visible_registry_tools(
        &deps.pool,
        dry,
        ctx,
        volume::available(deps),
        &mut volume_asked,
    )
    .await
}

/// The tools `principal` may call through `POST /v1/tool-calls`, by name. Empty without `invoke api:tool_calls` (a start answers
/// `not_permitted` then, whatever the tool).
pub async fn callable_tools(
    deps: &TurnDeps,
    principal: PrincipalId,
) -> anyhow::Result<Vec<ToolOffer>> {
    let dry = DryRun(deps.policy.as_ref());
    if !authorize_start(&dry, principal, API_TOOL_CALLS_RESOURCE).await? {
        return Ok(Vec::new());
    }
    let ctx = discovery_context(principal);
    let listed = registry_listing(deps, &dry, &ctx).await?;
    let mut out = Vec::new();
    for tool in &listed {
        let profile = tool_call_profile(&tool.name);
        // Callable without approvals, or only with them (a gated tool).
        let plain = tool_callable(&listed, deps.jobs.as_ref(), &tool.name, false, &profile);
        if plain || tool_callable(&listed, deps.jobs.as_ref(), &tool.name, true, &profile) {
            out.push(ToolOffer {
                name: tool.name.clone(),
                description: tool.description.clone(),
                args_json_schema: tool.input_schema.clone(),
                requires_approval: !plain,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The profiles `principal` may name on `POST /v1/agent-runs`: the user holds `invoke agent:<name>` under the API ceiling, the profile
/// allows background runs and its model is allowed. Empty without `invoke api:agent_runs`. The reserved direct-call profile is not a
/// stored profile and never appears.
pub async fn startable_profiles(
    deps: &TurnDeps,
    principal: PrincipalId,
) -> anyhow::Result<Vec<ProfileOffer>> {
    let dry = DryRun(deps.policy.as_ref());
    if !authorize_start(&dry, principal, API_RUNS_RESOURCE).await? {
        return Ok(Vec::new());
    }
    let ctx = discovery_context(principal);
    let limits = deps.turn_control.agent_run_limits();
    let mut startable = Vec::new();
    for profile in agent_profile::list(&deps.pool).await? {
        if profile.name == super::TOOL_CALL_PROFILE
            || !authorize_agent_via(&dry, &ctx, &profile.name, Some(API_VIA)).await?
            || !mode_allowed(&profile, AgentToolMode::Background)
            || !model_allowed(&profile, &deps.model, &limits.allowed_models)
        {
            continue;
        }
        startable.push(profile);
    }
    if startable.is_empty() {
        return Ok(Vec::new());
    }
    let listed = super::list_with(deps, &dry, &ctx, false).await?;
    Ok(startable
        .into_iter()
        .map(|p| {
            let tools = effective_tools(
                &listed,
                deps.jobs.as_ref(),
                &p,
                EffectiveRules {
                    approval_reachable: false,
                    nest: false,
                },
            );
            ProfileOffer {
                name: p.name,
                description: p.description,
                default_deadline_secs: i64::from(p.default_deadline_seconds),
                tools,
            }
        })
        .collect())
}
