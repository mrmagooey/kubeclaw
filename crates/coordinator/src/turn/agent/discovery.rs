//! Caller discovery (API programme cycle F, F-02): what an authenticated caller could start through the API right now.
//!
//! - [`callable_tools`] (`GET /v1/tools`): the tools `POST /v1/tool-calls` would not refuse as `tool_not_available`.
//! - [`startable_profiles`] (`GET /v1/agent-profiles`): the profiles `POST /v1/agent-runs` would not refuse as `agent_not_available`.
//!
//! Each asks the SAME functions the start asks, not copies of them: `api::authorize_start` (the API permission, user grant AND the API
//! channel's ceiling), `tools::visible_registry_tools` (the registry listing), [`super::tool_callable`] (the direct-call decision),
//! `tools::authorize_agent_via`, [`super::mode_allowed`] and [`super::model_allowed`] (the profile checks), [`super::effective_tools`]
//! (what a run is offered). The only difference is the policy handed in: [`kubeclaw_policy::DryRun::preloaded`], whose `authorize` is the
//! real decision (`DecisionContext::evaluate`, the code `decide` runs) without its audit row, over the caller's grants and the API
//! channel's ceiling loaded ONCE per request, so a GET writes no `authz_audit` row, costs a bounded number of queries whatever the size of
//! the registry, and spends no quota and takes no slot. A listing is a snapshot: a grant that changes after it is not seen (the start
//! decides again).
//!
//! `?name=` and a scoped key's scope narrow the manifests BEFORE anything is evaluated ([`ToolFilter`]). `GET /v1/agent-profiles` never
//! contacts a capability and mints no token: a profile's `tools` are the REGISTRY tools a run would be offered; the tools of a
//! capability are known only by asking the capability, so they are not enumerated here (a run still offers them to the model).
//!
//! What an offer carries is what the caller may already learn by being offered the tool or profile: names, descriptions, the argument
//! schema, the default deadline. Never an image, a resource limit, an exec path, a credential, a system prompt, a model or a thinking
//! budget.

use kubeclaw_policy::DryRun;
use kubeclaw_store::registry::API_CHANNEL_INSTANCE;
use kubeclaw_store::ChannelInstanceId;
use kubeclaw_store::PrincipalId;
use serde_json::Value;
use uuid::Uuid;

use super::api::{api_context, authorize_start, API_RUNS_RESOURCE, API_TOOL_CALLS_RESOURCE};
use super::API_VIA;
use super::{
    callable_registry_names, effective_tools, mode_allowed, model_allowed, EffectiveRules,
};
use crate::agent_names::valid_agent_profile_name;
use crate::turn::tools::{
    authorize_agent_via, visible_registry_tools_among, AgentToolMode, VisibleTool,
};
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

/// What `GET /v1/tools` narrows the registry to BEFORE any decision: `?name=` and a scoped key's scope.
#[derive(Debug, Clone, Default)]
pub struct ToolFilter {
    pub name: Option<String>,
    pub scope: Option<Vec<String>>,
}

impl ToolFilter {
    fn admits(&self, tool: &str) -> bool {
        self.name.as_deref().is_none_or(|n| n == tool)
            && self
                .scope
                .as_ref()
                .is_none_or(|s| s.iter().any(|t| t == tool))
    }
}

/// The context the start's admission runs under; the run id is never stored.
fn discovery_context(principal: PrincipalId) -> TurnContext {
    api_context(principal, Uuid::new_v4())
}

/// The caller's decision inputs on the API channel, loaded once. THE one place a non-auditing policy view is built for a listing.
async fn dry_run(deps: &TurnDeps, principal: PrincipalId) -> anyhow::Result<DryRun<'_>> {
    DryRun::preloaded(
        deps.policy.as_ref(),
        principal,
        Some(ChannelInstanceId(API_CHANNEL_INSTANCE.to_string())),
    )
    .await
}

/// The registry listing of `ctx` for the dry-run policy, as a start's listing builds it, over the manifests `among` admits.
async fn registry_listing(
    deps: &TurnDeps,
    dry: &DryRun<'_>,
    ctx: &TurnContext,
    among: &(dyn Fn(&str) -> bool + Sync),
) -> anyhow::Result<Vec<VisibleTool>> {
    let mut volume_asked = std::collections::HashMap::new();
    visible_registry_tools_among(
        &deps.pool,
        dry,
        ctx,
        volume::available(deps),
        &mut volume_asked,
        among,
    )
    .await
}

/// The tools `principal` may call through `POST /v1/tool-calls`, by name, within `filter`. Empty without `invoke api:tool_calls` (a start
/// answers `not_permitted` then, whatever the tool).
///
/// A gated tool is listed with `requires_approval` true: every credential (login session, plain key, approvals key, tool-scoped key) may
/// start it with `approvals: true`, and the call parks until its owner decides. (Whether the key may itself decide is another question,
/// the approvals flag, and never part of starting.)
pub async fn callable_tools(
    deps: &TurnDeps,
    principal: PrincipalId,
    filter: &ToolFilter,
) -> anyhow::Result<Vec<ToolOffer>> {
    let dry = dry_run(deps, principal).await?;
    if !authorize_start(&dry, principal, API_TOOL_CALLS_RESOURCE).await? {
        return Ok(Vec::new());
    }
    let ctx = discovery_context(principal);
    let listed = registry_listing(deps, &dry, &ctx, &|n| filter.admits(n)).await?;
    // `tool_callable`'s decision for every tool, once per rule set.
    let plain = callable_registry_names(&listed, deps.jobs.as_ref(), false);
    let gated = callable_registry_names(&listed, deps.jobs.as_ref(), true);
    let mut out: Vec<ToolOffer> = listed
        .iter()
        .filter(|t| gated.contains(&t.name))
        .map(|t| ToolOffer {
            name: t.name.clone(),
            description: t.description.clone(),
            args_json_schema: t.input_schema.clone(),
            requires_approval: !plain.contains(&t.name),
        })
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// The profiles `principal` may name on `POST /v1/agent-runs`: the user holds `invoke agent:<name>` under the API ceiling, the profile
/// allows background runs and its model is allowed. Empty without `invoke api:agent_runs`. The reserved direct-call profile is not a
/// stored profile and never appears. Each profile's `tools` are the registry tools a run would be offered (no capability is contacted).
pub async fn startable_profiles(
    deps: &TurnDeps,
    principal: PrincipalId,
) -> anyhow::Result<Vec<ProfileOffer>> {
    let dry = dry_run(deps, principal).await?;
    if !authorize_start(&dry, principal, API_RUNS_RESOURCE).await? {
        return Ok(Vec::new());
    }
    let ctx = discovery_context(principal);
    let limits = deps.turn_control.agent_run_limits();
    let mut startable = Vec::new();
    for profile in agent_profile::list(&deps.pool).await? {
        // The start's own predicates, in its order: the name shape, the reserved name, the grant, the mode and the model.
        if profile.name == super::TOOL_CALL_PROFILE
            || !valid_agent_profile_name(&profile.name)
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
    let listed = registry_listing(deps, &dry, &ctx, &|_| true).await?;
    Ok(startable
        .into_iter()
        .map(|p| {
            // An unscoped description of the profile: discovery is not a run, so no scope applies.
            let tools = effective_tools(
                &listed,
                deps.jobs.as_ref(),
                &p,
                EffectiveRules {
                    scoped: false,
                    ..EffectiveRules::default()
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

#[cfg(test)]
mod tests {
    /// `DryRun` is the non-auditing view: only caller discovery builds one (a start, a turn and the admin access check refuse it through
    /// `require_auditing`, but the construction itself is pinned here too).
    #[test]
    fn a_dry_run_view_is_built_only_in_discovery() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        let mut offenders = Vec::new();
        for file in files {
            if file.ends_with("turn/agent/discovery.rs") {
                continue;
            }
            let text = std::fs::read_to_string(&file).unwrap();
            for (n, line) in text.lines().enumerate() {
                let code = line.trim_start();
                if code.starts_with("//") {
                    continue;
                }
                if ["DryRun(", "DryRun::new(", "DryRun::preloaded("]
                    .iter()
                    .any(|needle| code.contains(needle))
                {
                    offenders.push(format!("{}:{}", file.display(), n + 1));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "DryRun is built in turn/agent/discovery.rs only: {offenders:?}"
        );
    }
}
