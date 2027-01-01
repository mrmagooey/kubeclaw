//! Architecture spec §7 step 6 (visible tool list) and step 9
//! (re-authorization). Both stages share `authorize_tool` so they can never
//! disagree about what "authorized" means, and every call -- allow or deny
//! -- goes through `PolicyEngine::authorize`, which writes its own audit
//! row.

use super::TurnContext;
use crate::capability::health::{CapabilityHealth, Observation, Source};
use crate::capability::{CapabilityClient, ErrorClass, McpTarget};
use crate::schema_guard::{SchemaKind, SchemaSite};
use kubeclaw_broker::KeyRing;
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, ResourceRef, Verb};
use kubeclaw_store::capability::CapabilityRow;
use kubeclaw_store::registry::ToolManifestSqlRow;
use kubeclaw_store::ChannelInstanceId;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

// `ToolManifestRow` is DEFINED IN `crate::jobs` (Task 4), not here.
//
// Both this task and Task 4 were drafted in parallel and each defined it,
// which would be a duplicate-definition compile error. It lives in `jobs`
// because `JobRunner::run(&self, tool: &ToolManifestRow, ..)` names it in
// its signature, and because the dependency direction is `turn -> jobs`:
// a lower-level module must not import from a higher-level one.
//
// This module QUERIES the registry table and constructs the type; it does
// not own it.
use crate::jobs::ToolManifestRow;

/// A12: appended verbatim to a `needs_workspace: true` registry tool's
/// model-visible description -- fixed and manifest-derived (never
/// turn-dependent), so whether the model knows to call a
/// workspace-enabled tool doesn't depend on each tool author's own free
/// text.
const WORKSPACE_TOOL_NOTE: &str =
    "This tool can read files attached to the user's current message.";

/// Extra, per-call context `BuiltinTool::call` needs beyond `ctx` and its
/// own `arguments` -- currently just the dispatched batch's size (F3,
/// docs/specs/2026-09-24-v2-m2d-findings.md), so `read_message`'s page size
/// can shrink the same way `render`'s per-result budget already does for a
/// parallel tool-call group, and a page it hands back can never itself need
/// re-capping. `schedule_turn` ignores this field entirely.
#[derive(Debug, Clone, Copy)]
pub struct CallMeta {
    /// The number of `tool_use` blocks in the assistant message being
    /// dispatched -- always ≥ 1 (the calling batch includes this very
    /// call).
    pub group_size: usize,
}

/// What a built-in that RETURNS MEDIA to the model needs beyond `call`'s arguments (docs/specs/2026-10-28-v2-attachment-handles.md
/// A4/A6): the producing call's `tool_use_id`, the turn's side-output state, the provider (to ask what it can read) and the
/// context window (for the shared document budget).
pub struct MediaCtx<'a> {
    pub tool_use_id: &'a str,
    pub rich: &'a mut super::rich::TurnRichState,
    pub llm: &'a dyn crate::llm::LlmProvider,
    /// The model of the calling loop (the turn's `TurnDeps.model`, or a run's profile model): capability questions go to the provider that answers it.
    pub model: &'a str,
    pub window: u32,
}

/// A built-in tool error whose message is meant for the MODEL (an argument or permission message, `no such schedule in this
/// conversation`). The built-in `Err` arm in `dispatch_tool_call` detects it by downcast and shows it; every other error a
/// built-in returns (sqlx text and the like) becomes `built-in tool {name} failed: internal error` and is logged
/// (PROJECT-STATE #142, docs/specs/2026-10-30-v2-typed-tool-failures.md D7). The trait signature is unchanged.
#[derive(Debug)]
pub struct ToolError(String);

impl ToolError {
    /// The marked error to return (as `anyhow::Error`) from `BuiltinTool::call`.
    pub fn user_facing(message: impl Into<String>) -> anyhow::Error {
        anyhow::Error::new(ToolError(message.into()))
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolError {}

/// A marked `anyhow::Error`: `user_err!("x {y}")` (format literal) or `user_err!(EXPR)` (anything `Into<String>`).
macro_rules! user_err {
    ($fmt:literal $(, $($arg:tt)*)?) => {
        $crate::turn::tools::ToolError::user_facing(format!($fmt $(, $($arg)*)?))
    };
    ($msg:expr $(,)?) => {
        $crate::turn::tools::ToolError::user_facing($msg)
    };
}
/// `anyhow::bail!` for a model-facing built-in error.
macro_rules! user_bail {
    ($($t:tt)*) => {
        return Err($crate::turn::tools::user_err!($($t)*))
    };
}
pub(crate) use {user_bail, user_err};

/// Why a call to a `kubeclaw/` built-in the turn did not offer is refused (`<tool> is not offered on this turn: <reason>`); the
/// sandbox tool's reasons are in `turn::sandbox`. Never names a profile or a grant.
pub const AGENT_NO_BACKGROUND_IN_RUN: &str = "a run cannot start a background run";
pub const AGENT_NO_NESTING: &str = "this run may not start subagents";
/// Covers every other cause alike (the tool not granted, no profile you may use, no profile allowing that mode or model).
pub const AGENT_NONE_AVAILABLE: &str = "no agent is available to you here";
pub const BUILTIN_NOT_IN_KIND: &str = "it is not available in this kind of turn";
pub const BUILTIN_NOT_IN_RUNS: &str = "built-in tools are not offered in agent runs";
pub const BUILTIN_NOT_PERMITTED: &str = "you may not use it here";

/// A coordinator built-in tool (architecture §7 step 6 amendment):
/// `kubeclaw/schedule_turn` is never a `tool_manifest` row -- that schema
/// rejects `/` in names -- but the model must still be able to see and call
/// it. This inverts the `kubeclaw/`-prefixed hook precedent (§6.3): hooks
/// are hidden from the model, built-ins are offered to it. A built-in still
/// passes the same grants-and-ceiling intersection as any registry tool.
#[async_trait::async_trait]
pub trait BuiltinTool: Send + Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn input_schema(&self) -> serde_json::Value;
    /// Whether this turn may even be OFFERED the tool (checked in `visible_tool_list`, before grants). Default: always. A tool that is
    /// only meaningful in some turns (the user service tools: DIRECT only) overrides it and ALSO re-checks inside `call`.
    fn offered_in(&self, _ctx: &TurnContext) -> bool {
        true
    }
    /// Return plain JSON: the turn loop wraps it as one MCP text block (the
    /// compact JSON string) before the model sees it. A value with a
    /// top-level array-valued `content` key is treated as already
    /// MCP-shaped and passed through untouched (as `read_message` returns),
    /// so never name a domain field `content` holding an array.
    async fn call(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        meta: CallMeta,
    ) -> anyhow::Result<serde_json::Value>;
    /// `call`, with the turn's media side channel. Dispatch calls THIS for every built-in; the default ignores the
    /// context, so only a built-in that stages media overrides it.
    async fn call_with_media(
        &self,
        ctx: &TurnContext,
        arguments: serde_json::Value,
        meta: CallMeta,
        media: &mut MediaCtx<'_>,
    ) -> anyhow::Result<serde_json::Value> {
        let _ = media;
        self.call(ctx, arguments, meta).await
    }
}

#[derive(Clone)]
pub enum ToolSource {
    Registry(ToolManifestRow),
    Builtin(Arc<dyn BuiltinTool>),
    /// A tool offered by a long-running MCP capability server. `capability`
    /// carries the row (name + endpoint) and `raw_tool_name` the
    /// capability's OWN unqualified tool name -- the pair dispatch needs to
    /// call it. `VisibleTool.name` (the map key the model sees and the turn
    /// loop looks up by) is the *qualified* `<capability>__<tool>` string;
    /// nothing ever parses that qualified name back apart to recover this
    /// pair, because it's carried here instead.
    Capability {
        capability: CapabilityRow,
        raw_tool_name: String,
    },
    /// `kubeclaw/run_agent` / `kubeclaw/start_agent` (docs/specs/2026-11-21-v2-subagents.md 4.1): not a `BuiltinTool`, because the
    /// call is dispatched by the turn loop itself, not by a `call` method. Reported as a built-in everywhere a source is shown
    /// (metrics, hook sources, the approval source object).
    Agent { mode: AgentToolMode },
    /// `kubeclaw/sandbox_exec` (docs/specs/2026-11-26-v2-sandbox-exec.md): one model-facing tool over the sandboxes the turn's
    /// principal may use, as they were when the tool list was built. Dispatched by the turn loop like a registry tool (it becomes a
    /// synthetic exec Job), authorized per sandbox (`sandbox:<name>`), never per tool name.
    Sandbox(super::sandbox::SandboxSnapshot),
}

/// Which of the two subagent tools a `ToolSource::Agent` is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentToolMode {
    /// `kubeclaw/run_agent`: the run happens inside the call and its report is the result.
    Foreground,
    /// `kubeclaw/start_agent`: the run starts as a task and the result arrives like any task result.
    Background,
}

/// `format!("{capability}__{tool}")` -- the one and only place a qualified
/// tool name is constructed. There is no inverse: see `ToolSource::Capability`
/// for why nothing ever needs to split it back apart.
pub fn qualify(capability: &str, tool: &str) -> String {
    format!("{capability}__{tool}")
}

/// Whether `name` is acceptable to the model API as a tool name: `^[a-zA-Z0-9_-]{1,64}$` (Anthropic's rule; the
/// OpenAI-style providers accept the same set). One bad name rejects the whole request for every user who can see
/// the capability, so qualified names are checked before they are offered.
pub fn is_valid_model_tool_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub struct VisibleTool {
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
    pub source: ToolSource,
    /// `input_schema` compiled on first use (once per turn, since `visible` is rebuilt each turn).
    pub args_check: ToolArgsCheck,
    /// `output_schema` compiled on first use (once per turn, like `args_check`).
    pub output_check: ToolArgsCheck,
    /// A capability tool's listed `outputSchema`, checked against its `structuredContent` (C5-2); `None` for every other tool.
    pub output_schema: Option<serde_json::Value>,
}

impl VisibleTool {
    /// Where this tool's schema of `kind` comes from, for the guarded compile (metric and warning labels).
    pub fn schema_site(&self, kind: SchemaKind) -> SchemaSite<'_> {
        match &self.source {
            ToolSource::Capability { capability, raw_tool_name } => {
                SchemaSite { kind, capability: &capability.name, tool: raw_tool_name }
            }
            _ => SchemaSite { kind: SchemaKind::Registry, capability: "registry", tool: &self.name },
        }
    }

    /// A copy with a fresh argument-schema cache. The subagent loop narrows the parent's list into its own slice, and a `VisibleTool`
    /// is not `Clone` (the compiled schema is a per-list cache), so the copy is explicit and never shares a cache.
    pub(crate) fn duplicate(&self) -> VisibleTool {
        VisibleTool {
            name: self.name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
            source: self.source.clone(),
            args_check: Default::default(),
            output_check: Default::default(),
            output_schema: self.output_schema.clone(),
        }
    }

    /// Whether a call to this tool may run concurrently with the other eligible calls of its model reply
    /// (docs/specs/2026-11-08-v2-parallel-tool-calls.md 6). Conservative: everything not explicitly opted in stays a barrier.
    ///
    /// * A built-in is never eligible (D4).
    /// * `kubeclaw/run_agent` is eligible (a run is self-contained, subagents spec Q3); `kubeclaw/start_agent` is not (task starts are serial).
    /// * A registry tool needs `parallel_safe`, must not be background or `requires_approval`, and its operator egress gate must be
    ///   `Unbound` or `Bound` without `requires_approval`: an `ImageMismatch` refuses in place, so it is a barrier too.
    /// * A capability tool needs its raw name in the capability's `parallel_tools` and must not be in `approval_tools` (gated wins).
    ///
    /// Together these imply that no approval gate can fire (`approval::gated_with`), which admission still checks.
    pub fn parallel_eligible(&self, egress: &crate::egress::EgressGate) -> bool {
        use crate::egress::EgressGate;
        match &self.source {
            ToolSource::Builtin(_) => false,
            ToolSource::Agent { mode } => *mode == AgentToolMode::Foreground,
            // The sandbox calls of one model reply run one at a time.
            ToolSource::Sandbox(_) => false,
            ToolSource::Registry(manifest) => {
                manifest.parallel_safe
                    && manifest.background_deadline_seconds.is_none()
                    && !manifest.requires_approval
                    && matches!(egress, EgressGate::Unbound | EgressGate::Bound { requires_approval: false, .. })
            }
            ToolSource::Capability { capability, raw_tool_name } => {
                capability.parallel_allowed(raw_tool_name) && !capability.approval_gated(raw_tool_name)
            }
        }
    }
}

/// The longest validation message handed back to the model, in bytes.
const ARG_ERROR_MAX_BYTES: usize = 1024;
/// How many violations a validation message lists before summarising the rest.
const ARG_ERROR_MAX_LISTED: usize = 5;

/// A tool's compiled argument schema, built lazily and at most once. Issue #102: the coordinator checks the
/// model-produced `arguments` against the declared schema before anything is dispatched.
///
/// A schema outside the bounded subset or that does not compile (a capability's `inputSchema` is remote, untrusted data) means
/// "cannot validate": it is counted, warned about once, and the call goes through. That is deliberately fail-OPEN: registry
/// schemas were already validated at registration, and a capability that publishes a broken schema should not make its tools
/// unusable. See `crate::schema_guard`.
#[derive(Default)]
pub struct ToolArgsCheck(std::sync::OnceLock<Option<kubeclaw_proto::ArgsSchema>>);

impl ToolArgsCheck {
    #[cfg(test)]
    pub(crate) fn compiled_is_set(&self) -> bool {
        self.0.get().is_some()
    }

    /// The compiled schema, built on first use through the guarded path; `None` means cannot validate (already counted and logged).
    pub fn compiled(
        &self,
        site: &SchemaSite<'_>,
        schema: &serde_json::Value,
    ) -> Option<&kubeclaw_proto::ArgsSchema> {
        self.0
            .get_or_init(|| {
                crate::schema_guard::compile_capability_schema(site.kind, site.capability, site.tool, schema)
            })
            .as_ref()
    }

    /// The compiled schema when `instance` may be evaluated against it: `None` when the schema cannot validate, or when it has
    /// patterns and the instance is over the pattern bound.
    pub fn compiled_for(
        &self,
        site: &SchemaSite<'_>,
        schema: &serde_json::Value,
        instance: &serde_json::Value,
    ) -> Option<&kubeclaw_proto::ArgsSchema> {
        self.compiled(site, schema)
            .filter(|c| crate::schema_guard::within_pattern_bound(site, schema, c, instance))
    }

    /// `Err(message)` is the model-visible text for a rejected call; `Ok` includes the cannot-validate case.
    pub fn check(
        &self,
        tool: &str,
        site: &SchemaSite<'_>,
        schema: &serde_json::Value,
        arguments: &serde_json::Value,
    ) -> Result<(), String> {
        let Some(compiled) = self.compiled_for(site, schema, arguments) else {
            return Ok(());
        };
        let errors = compiled.errors(arguments);
        if errors.is_empty() {
            return Ok(());
        }
        // Names and counts only: the argument values are the model's (possibly injected) text.
        tracing::info!(
            tool,
            violations = errors.len(),
            "tool call refused: arguments do not match the input schema"
        );
        Err(arguments_error_message(tool, &errors))
    }
}

/// The text of the tool error: the first few violations, capped at `ARG_ERROR_MAX_BYTES`.
fn arguments_error_message(tool: &str, errors: &[String]) -> String {
    let mut msg = format!("arguments for tool {tool} do not match its input schema: ");
    msg.push_str(
        &errors
            .iter()
            .take(ARG_ERROR_MAX_LISTED)
            .cloned()
            .collect::<Vec<_>>()
            .join("; "),
    );
    if errors.len() > ARG_ERROR_MAX_LISTED {
        msg.push_str(&format!(
            " (and {} more)",
            errors.len() - ARG_ERROR_MAX_LISTED
        ));
    }
    if msg.len() > ARG_ERROR_MAX_BYTES {
        let mut end = ARG_ERROR_MAX_BYTES - 3;
        while !msg.is_char_boundary(end) {
            end -= 1;
        }
        msg.truncate(end);
        msg.push_str("...");
    }
    msg
}

/// The one authorization check for tool visibility and tool invocation. It
/// is deliberately the *same* function at step 6 (build the visible list)
/// and step 9 (re-authorize before running) so the two can never disagree
/// about what "authorized" means, and every call -- allow or deny -- goes
/// through `PolicyEngine::authorize`, which writes its own audit row.
pub async fn authorize_tool(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    tool_name: &str,
    rationale: Option<&str>,
) -> anyhow::Result<bool> {
    authorize_tool_via(policy, ctx, tool_name, rationale, None).await
}

/// Same check as `authorize_tool`, but scoped to the CAPABILITY as a whole (`capability:<name>`). Used by listing's
/// first check (one audit row per capability), by hook gating and by the other capability-level sites; a CAPABILITY TOOL
/// is authorized by `authorize_capability_tool` below, whose resource this level covers through the grant hierarchy.
pub async fn authorize_capability(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    capability_name: &str,
) -> anyhow::Result<bool> {
    authorize_capability_in_run(policy, ctx.principal, &ctx.channel_instance, capability_name, ctx.agent_run()).await
}

/// The policy of an action that is about to run, checked to audit: a non-auditing dry-run view is an internal error, never a decision
/// (`kubeclaw_policy::require_auditing`). A model's tool call is re-authorized through this.
pub fn audited(policy: &dyn PolicyEngine) -> anyhow::Result<&dyn PolicyEngine> {
    kubeclaw_policy::require_auditing(policy)?;
    Ok(policy)
}

/// The resource strings every `authorize_*` check below decides, and `required::required_resources` lists (one place for each name).
pub fn tool_resource(name: &str) -> String {
    format!("tool:{name}")
}
pub fn agent_resource(profile: &str) -> String {
    format!("agent:{profile}")
}
pub fn sandbox_resource(name: &str) -> String {
    format!("sandbox:{name}")
}
pub fn credential_resource(id: &str) -> String {
    format!("credential:{id}")
}
pub fn volume_resource(class: &str) -> String {
    format!("volume:{class}")
}

/// `capability:<c>/<raw_tool>` when `raw_tool` matches `^[a-z0-9_-]+$` (`kubeclaw_store::rbac::safe_tool_name`, G5), else
/// `capability:<c>` (G9). `raw_tool` is the name the capability lists, never the qualified `<c>__<tool>` (G10).
pub fn capability_tool_resource(capability: &str, raw_tool: &str) -> String {
    if kubeclaw_store::rbac::safe_tool_name(raw_tool) {
        format!("capability:{capability}/{raw_tool}")
    } else {
        format!("capability:{capability}")
    }
}

/// The one gate for a capability TOOL (G2): evaluates `capability_tool_resource` through `authorize_resource`, so a
/// capability-level grant and a per-tool grant are decided by the same code, audited by `PolicyEngine::authorize` for every
/// allow and deny, under the channel ceiling.
pub async fn authorize_capability_tool(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    capability: &str,
    raw_tool: &str,
    rationale: Option<&str>,
) -> anyhow::Result<bool> {
    authorize_resource(
        policy,
        ctx.principal,
        &ctx.channel_instance,
        capability_tool_resource(capability, raw_tool),
        rationale,
        ctx.agent_run(),
    )
    .await
}

/// `agent:<name>` for the subagent profile `name` (verb `invoke`), under the channel ceiling like every tool check. Audited like every
/// decision, with `ctx.agent_run()` as lineage.
pub async fn authorize_agent(policy: &dyn PolicyEngine, ctx: &TurnContext, profile: &str) -> anyhow::Result<bool> {
    authorize_agent_via(policy, ctx, profile, None).await
}

/// `sandbox:<name>` (verb `invoke`) under the channel ceiling, audited like every decision (docs/specs/2026-11-26-v2-sandbox-exec.md). The listing
/// asks once per sandbox, a call asks again with the model's rationale; there is no `tool:` resource for `kubeclaw/sandbox_exec`.
pub async fn authorize_sandbox(policy: &dyn PolicyEngine, ctx: &TurnContext, sandbox: &str, rationale: Option<&str>) -> anyhow::Result<bool> {
    authorize_resource_via(policy, ctx.principal, &ctx.channel_instance, sandbox_resource(sandbox), rationale, ctx.agent_run(), None).await
}

/// `volume:<class>` (verb `invoke`) under the channel ceiling, audited like every decision (docs/specs/2026-11-26-v2-managed-volumes.md V5).
/// `tool:*` and `sandbox:*` never match it (resources are `kind:name`, and `*` does not cross kinds).
pub async fn authorize_volume(policy: &dyn PolicyEngine, ctx: &TurnContext, class: &str, rationale: Option<&str>) -> anyhow::Result<bool> {
    authorize_resource_via(policy, ctx.principal, &ctx.channel_instance, volume_resource(class), rationale, ctx.agent_run(), None).await
}

/// `authorize_tool` with an optional `via` (`capability:<name>`) for a call made by a capability on the turn's behalf: set on the request
/// and its audit row (docs/specs/2026-11-23-v2-gateway-agent-runs.md G3). `None` is exactly `authorize_tool`.
pub async fn authorize_tool_via(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    tool_name: &str,
    rationale: Option<&str>,
    via: Option<&str>,
) -> anyhow::Result<bool> {
    authorize_resource_via(policy, ctx.principal, &ctx.channel_instance, tool_resource(tool_name), rationale, ctx.agent_run(), via).await
}

/// `authorize_agent` with an optional `via` (see `authorize_tool_via`).
pub async fn authorize_agent_via(policy: &dyn PolicyEngine, ctx: &TurnContext, profile: &str, via: Option<&str>) -> anyhow::Result<bool> {
    authorize_resource_via(policy, ctx.principal, &ctx.channel_instance, agent_resource(profile), None, ctx.agent_run(), via).await
}

/// D0 (docs/specs/2026-10-02-v2-capability-composition.md §5, arch §5.4):
/// the invoking principal must hold `credential:<id>` (and the channel
/// ceiling must permit it) for EVERY credential a tool manifest declares,
/// checked before any Job -- and therefore any broker token -- exists.
/// Same `authorize()` chokepoint as tool/capability checks, so every
/// decision, allow or deny, is audited.
pub async fn authorize_credential(
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    credential_id: &str,
) -> anyhow::Result<bool> {
    authorize_resource(
        policy,
        ctx.principal,
        &ctx.channel_instance,
        credential_resource(credential_id),
        None,
        ctx.agent_run(),
    )
    .await
}

async fn authorize_resource(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: &str,
    resource: String,
    rationale: Option<&str>,
    agent_run: Option<uuid::Uuid>,
) -> anyhow::Result<bool> {
    authorize_resource_via(policy, principal, channel_instance, resource, rationale, agent_run, None).await
}

async fn authorize_resource_via(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: &str,
    resource: String,
    rationale: Option<&str>,
    agent_run: Option<uuid::Uuid>,
    via: Option<&str>,
) -> anyhow::Result<bool> {
    authorize_resource_chan(policy, principal, Some(channel_instance), resource, rationale, agent_run, via).await
}

/// The one authorization call. `channel: None` is a subject with no channel (a service-mode guarded call): the request carries
/// `channel: None`, so no channel ceiling applies, and never an empty channel id.
async fn authorize_resource_chan(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: Option<&str>,
    resource: String,
    rationale: Option<&str>,
    agent_run: Option<uuid::Uuid>,
    via: Option<&str>,
) -> anyhow::Result<bool> {
    let decision = policy
        .authorize(&AuthzRequest {
            principal,
            verb: Verb::Invoke,
            resource: ResourceRef(resource),
            channel: channel_instance.map(|c| ChannelInstanceId(c.to_string())),
            via: via.map(str::to_string),
            rationale: rationale.map(str::to_string),
            // Lineage only (Q20): the run an inner call belongs to, `None` outside a subagent run.
            agent_run,
        })
        .await?;
    Ok(matches!(decision, Decision::Allow))
}

/// `capability:<name>` for a principal and the channel instance whose ceiling applies, WITHOUT a `TurnContext`: the out-of-band
/// task-event worker has no turn. Same chokepoint (`PolicyEngine::authorize`, one audit row per call) as `authorize_capability`.
pub async fn authorize_capability_for(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: &str,
    capability: &str,
) -> anyhow::Result<bool> {
    authorize_capability_in_run(policy, principal, channel_instance, capability, None).await
}

/// `authorize_capability_for` with the subagent run the check belongs to (lineage only, Q20): the guards and hook gating of an inner
/// call write it on their `capability:<name>` audit rows, like every other authorization of a run.
pub async fn authorize_capability_in_run(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: &str,
    capability: &str,
    agent_run: Option<uuid::Uuid>,
) -> anyhow::Result<bool> {
    authorize_resource(
        policy,
        principal,
        channel_instance,
        format!("capability:{capability}"),
        None,
        agent_run,
    )
    .await
}

/// `authorize_capability_in_run` for a guard subject that may have no channel (`None`: a service-mode call). With `None` the request
/// carries `channel: None, via: None`; with a channel it is exactly `authorize_capability_in_run`.
pub async fn authorize_capability_for_subject(
    policy: &dyn PolicyEngine,
    principal: kubeclaw_store::PrincipalId,
    channel_instance: Option<&str>,
    capability: &str,
    agent_run: Option<uuid::Uuid>,
) -> anyhow::Result<bool> {
    authorize_resource_chan(policy, principal, channel_instance, format!("capability:{capability}"), None, agent_run, None).await
}

/// The text form of the folded `run_as` column -> `RunAs`. Text that is not JSON becomes `Null`, which the store's
/// `run_as_from_db` rejects with the WARN; a zero id is rejected the same way, so the Job falls back to 65532.
fn run_as_from_db(tool: &str, text: &str) -> Option<kubeclaw_store::registry::RunAs> {
    let v = serde_json::from_str::<serde_json::Value>(text).unwrap_or(serde_json::Value::Null);
    kubeclaw_store::registry::run_as_from_db(tool, Some(v))
}

/// The text form of the folded `background` column -> `(deadline, reporting)`. Text that is not JSON, or a deadline that is not an
/// `i32`, reads as "not background" (as an out-of-range deadline always did), and `reporting` is never true without a deadline.
fn background_pair(text: &str) -> (Option<i32>, bool) {
    let v = serde_json::from_str::<serde_json::Value>(text).unwrap_or(serde_json::Value::Null);
    let deadline = v
        .get("deadline_seconds")
        .and_then(serde_json::Value::as_i64)
        .and_then(|d| i32::try_from(d).ok());
    let reporting = deadline.is_some() && v.get("reporting").and_then(serde_json::Value::as_bool).unwrap_or(false);
    (deadline, reporting)
}

/// JSONB columns are fetched cast to `::text` and parsed with `serde_json`
/// here, rather than via sqlx's `Json<T>` support, so this module needs no
/// extra sqlx cargo feature beyond what Tasks 1-4 already enabled.
async fn load_all_tool_manifests(pool: &sqlx::PgPool) -> anyhow::Result<Vec<ToolManifestRow>> {
    let rows: Vec<ToolManifestSqlRow> = kubeclaw_store::registry::load_tool_manifest_sql_rows(pool).await?;

    rows.into_iter()
        .map(
            |ToolManifestSqlRow {
                name,
                image,
                description,
                schema_text,
                credentials,
                resources_text,
                timeout_seconds,
                needs_workspace,
                uses_text,
                identity_claims_text,
                background_text,
                user_services,
                gates_text,
                scratch_mib,
                run_as_text,
                shm_mib,
                exec_text,
                volumes_text,
                network,
            }| {
                // A value that is not JSON reads as Null, which `tool_gates_from_db` turns into (gated, serial) with a WARN.
                let (requires_approval, parallel_safe) = kubeclaw_store::registry::tool_gates_from_db(
                    &name,
                    serde_json::from_str(&gates_text).unwrap_or(serde_json::Value::Null),
                );
                let uses = kubeclaw_store::registry::uses_from_db(
                    "tool",
                    &name,
                    serde_json::from_str(&uses_text)?,
                );
                let identity_claims = kubeclaw_store::registry::identity_claims_from_db(
                    "tool",
                    &name,
                    identity_claims_text
                        .map(|t| serde_json::from_str(&t))
                        .transpose()?,
                );
                let run_as = run_as_text.as_deref().and_then(|t| run_as_from_db(&name, t));
                let (background_deadline_seconds, background_reporting) =
                    background_text.as_deref().map(background_pair).unwrap_or((None, false));
                // `exec::text` of a `jsonb` column is always valid JSON. A stored value that does not validate (a string, say) stays an
                // exec tool that cannot run (the call path re-validates and refuses it), never a wrapper tool.
                // One row's unparseable text never fails the whole load: it is kept as a JSON string, which validate refuses at call time.
                let exec = exec_text.map(|t| {
                    serde_json::from_str(&t).unwrap_or_else(|e| {
                        tracing::warn!(tool = ?name, error = %e, "a tool row's exec column is not valid JSON; calls to it will be refused");
                        serde_json::Value::String(t)
                    })
                });
                if let Some(e) = &exec {
                    let deadline = i64::from(background_deadline_seconds.unwrap_or(timeout_seconds));
                    let args_schema = serde_json::from_str(&schema_text).unwrap_or(serde_json::Value::Null);
                    if let Err(msg) =
                        crate::jobs::exec_template::validate(e, &args_schema, needs_workspace, deadline)
                    {
                        tracing::warn!(tool = ?name, error = %msg, "a tool row carries a malformed exec template; calls to it will be refused");
                    }
                }
                let volumes = kubeclaw_store::volume::decls_from_db(
                    "tool",
                    &name,
                    volumes_text.and_then(|t| serde_json::from_str(&t).ok()),
                );
                let network = kubeclaw_store::registry::tool_network_from_db(&name, network.as_deref());
                Ok(ToolManifestRow {
                    exec,
                    sandbox: None,
                    volumes,
                    user_services,
                    requires_approval,
                    parallel_safe,
                    scratch_mib,
                    run_as,
                    shm_mib,
                    name,
                    image,
                    description,
                    args_json_schema: serde_json::from_str(&schema_text)?,
                    credentials,
                    resources: serde_json::from_str(&resources_text)?,
                    timeout_seconds,
                    needs_workspace,
                    uses,
                    identity_claims,
                    background_deadline_seconds,
                    background_reporting,
                    network,
                })
            },
        )
        .collect()
}

/// Appended to a background tool's visible description (D15): the model must know the result is asynchronous.
pub const BACKGROUND_TOOL_SUFFIX: &str =
    " (runs in the background: returns a task id now; the result arrives later as a follow-up)";

/// Build a description for a registry tool, appending the workspace note
/// if needed. Final-review finding 2: a plain `format!("{} {NOTE}", ...)`
/// unconditionally inserts a single space, which produces a run-on
/// sentence for an author description with no terminal punctuation (e.g.
/// `"Reads a file This tool can read files attached..."`). `trim_end`
/// drops any trailing whitespace first so the punctuation check looks at
/// the description's real last character, and the separator becomes
/// `". "` only when that character isn't already one of `.`/`!`/`?`.
fn registry_tool_description(row: &ToolManifestRow) -> String {
    let base = base_tool_description(row);
    if row.background_deadline_seconds.is_some() {
        format!("{base}{BACKGROUND_TOOL_SUFFIX}")
    } else {
        base
    }
}

fn base_tool_description(row: &ToolManifestRow) -> String {
    if row.needs_workspace {
        let desc = row.description.trim_end();
        if desc.is_empty() {
            // No author text to join onto -- just the note, no leading
            // separator.
            return WORKSPACE_TOOL_NOTE.to_string();
        }
        let sep = if desc.ends_with(['.', '!', '?']) {
            " "
        } else {
            ". "
        };
        format!("{desc}{sep}{WORKSPACE_TOOL_NOTE}")
    } else {
        row.description.clone()
    }
}

/// The step-6 result plus the granted capabilities omitted for health (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.11).
pub struct VisibleTools {
    pub tools: Vec<VisibleTool>,
    /// Registered names, in the order the omissions occurred; the turn sorts and de-duplicates them (`unavailable_notes_text`).
    pub unavailable: Vec<String>,
}

/// The fixed health note for one omitted capability.
pub fn unavailable_note(name: &str) -> String {
    format!("capability {name} is currently unavailable; its tools are not offered in this turn")
}

/// The health notes as ONE text for the turn's system prompt: one `unavailable_note` per omitted capability, sorted and
/// de-duplicated, one per line. `None` when nothing was omitted. (Not `injected_context`: that is capability data, framed as data and
/// spliced before the turn's user message, which an operational note is not.)
pub fn unavailable_notes_text(names: &[String]) -> Option<String> {
    let mut sorted: Vec<&str> = names.iter().map(String::as_str).collect();
    sorted.sort();
    sorted.dedup();
    if sorted.is_empty() {
        return None;
    }
    Some(sorted.into_iter().map(unavailable_note).collect::<Vec<_>>().join("\n"))
}

/// Architecture spec §7 step 6: `(registry ∪ coordinator built-ins ∪
/// capability tools) ∩ principal grants ∩ channel ceiling`. Unauthorized
/// tools are simply absent from the returned list -- invisible to the
/// model, never surfaced as a denial.
///
/// `keyring: None` means this coordinator cannot mint an identity token, so
/// capability tools are not listed at all (binding constraint, M2b Task 4)
/// -- a coordinator that cannot prove who it's calling on behalf of must
/// not call a capability anonymously. Registry and builtin tools are
/// unaffected either way.
///
/// `health` is the circuit breaker's handle (G6c): an `unreachable` capability is not dialled.
///
/// The nine existing call sites keep this signature; the turn reads the omissions through `visible_tool_list_with_health`.
#[allow(clippy::too_many_arguments)]
pub async fn visible_tool_list(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
    capabilities: &dyn CapabilityClient,
    keyring: Option<&KeyRing>,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
) -> anyhow::Result<Vec<VisibleTool>> {
    Ok(visible_tool_list_with_health(pool, policy, ctx, builtins, capabilities, keyring, capability_token_ttl, health)
        .await?
        .tools)
}

/// `visible_tool_list` plus the granted capabilities that were omitted because they are unavailable.
#[allow(clippy::too_many_arguments)]
pub async fn visible_tool_list_with_health(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
    capabilities: &dyn CapabilityClient,
    keyring: Option<&KeyRing>,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
) -> anyhow::Result<VisibleTools> {
    visible_tool_list_with_agent_models(pool, policy, ctx, builtins, capabilities, keyring, capability_token_ttl, health, None, None).await
}

/// The registry tools `ctx`'s principal is offered: granted (`tool:<name>`, under the channel ceiling) and, for a tool that declares managed
/// volumes, with every class granted. THE registry half of every listing: a turn's, a run's, a direct call's and caller discovery's
/// (`GET /v1/tools`, which passes a non-auditing policy), so they cannot disagree on what is granted.
pub async fn visible_registry_tools(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    volumes_usable: bool,
    volume_asked: &mut HashMap<String, bool>,
) -> anyhow::Result<Vec<VisibleTool>> {
    visible_registry_tools_among(pool, policy, ctx, volumes_usable, volume_asked, &|_| true).await
}

/// [`visible_registry_tools`] over the manifests `among` selects: the others are never authorized (caller discovery narrows by `?name=`
/// and by a scoped key's scope BEFORE it asks the policy anything).
pub async fn visible_registry_tools_among(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    volumes_usable: bool,
    volume_asked: &mut HashMap<String, bool>,
    among: &(dyn Fn(&str) -> bool + Sync),
) -> anyhow::Result<Vec<VisibleTool>> {
    visible_registry_tools_scoped(pool, policy, ctx, ctx.scope_task(), volumes_usable, volume_asked, among).await
}

/// [`visible_registry_tools_among`] for tools that will run under `scope_task` (an admission listing of a background run passes the task
/// the run will have; every other listing passes the context's own).
pub(crate) async fn visible_registry_tools_scoped(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    scope_task: Option<uuid::Uuid>,
    volumes_usable: bool,
    volume_asked: &mut HashMap<String, bool>,
    among: &(dyn Fn(&str) -> bool + Sync),
) -> anyhow::Result<Vec<VisibleTool>> {
    let mut visible = Vec::new();
    let manifests = load_all_tool_manifests(pool).await?;
    let task_classes: std::collections::HashSet<String> = if manifests.iter().any(|m| !m.volumes.is_empty()) {
        kubeclaw_store::volume::task_class_names(pool).await?.into_iter().collect()
    } else {
        std::collections::HashSet::new()
    };
    for row in manifests {
        if !among(&row.name) {
            continue;
        }
        if authorize_tool(policy, ctx, &row.name, None).await?
            && super::volume::listed(policy, ctx, scope_task, &row.volumes, volumes_usable, volume_asked, &task_classes).await?
        {
            visible.push(VisibleTool {
                name: row.name.clone(),
                description: registry_tool_description(&row),
                input_schema: row.args_json_schema.clone(),
                source: ToolSource::Registry(row),
                args_check: ToolArgsCheck::default(),
                output_check: ToolArgsCheck::default(),
                output_schema: None,
            });
        }
    }
    Ok(visible)
}

/// `visible_tool_list_with_health`, plus the models the subagent offer may name (`(coordinator model, allowed models)`): a profile whose
/// model `agent::admit` would refuse is not offered. `None` (the listing helpers) applies no model filter. The turn passes `Some`.
#[allow(clippy::too_many_arguments)]
pub async fn visible_tool_list_with_agent_models(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
    capabilities: &dyn CapabilityClient,
    keyring: Option<&KeyRing>,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
    agent_models: Option<(&str, &[String])>,
    sandbox: Option<super::sandbox::SandboxOffer<'_>>,
) -> anyhow::Result<VisibleTools> {
    visible_tool_list_inner(pool, policy, ctx, builtins, capabilities, keyring, capability_token_ttl, health, Some(agent_models), sandbox).await
}

/// The listing of a DETACHED run (a capability's or the API's start): no `run_agent` / `start_agent` offer, so no audit row for an agent
/// tool grant the start never uses (`effective_tools` drops the agent tools of a run that does not nest, and only a model-started run does).
#[allow(clippy::too_many_arguments)]
pub async fn visible_tool_list_detached(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
    capabilities: &dyn CapabilityClient,
    keyring: Option<&KeyRing>,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
    sandbox: Option<super::sandbox::SandboxOffer<'_>>,
) -> anyhow::Result<VisibleTools> {
    visible_tool_list_inner(pool, policy, ctx, builtins, capabilities, keyring, capability_token_ttl, health, None, sandbox).await
}

/// `agent_models` is `None` for no agent offer at all, `Some(models)` for the offer with that model filter.
#[allow(clippy::too_many_arguments)]
async fn visible_tool_list_inner(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    builtins: &[Arc<dyn BuiltinTool>],
    capabilities: &dyn CapabilityClient,
    keyring: Option<&KeyRing>,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
    agent_models: Option<Option<(&str, &[String])>>,
    sandbox: Option<super::sandbox::SandboxOffer<'_>>,
) -> anyhow::Result<VisibleTools> {
    let mut visible = Vec::new();
    // V13: only the turn's own listing says managed volumes are usable here; the helpers that pass no offer never offer such a tool.
    let volumes_usable = sandbox.is_some_and(|o| o.volumes);
    let mut volume_asked = HashMap::new();

    let scope_task = ctx.scope_task().or(sandbox.and_then(|o| o.scope_task));
    visible.extend(visible_registry_tools_scoped(pool, policy, ctx, scope_task, volumes_usable, &mut volume_asked, &|_| true).await?);

    for b in builtins {
        if b.offered_in(ctx) && authorize_tool(policy, ctx, b.name(), None).await? {
            visible.push(VisibleTool {
                name: b.name().to_string(),
                description: b.description().to_string(),
                input_schema: b.input_schema(),
                source: ToolSource::Builtin(b.clone()),
                args_check: ToolArgsCheck::default(),
                output_check: ToolArgsCheck::default(),
                output_schema: None,
            });
        }
    }

    if let Some(models) = agent_models {
        visible.extend(super::agent::offer(pool, policy, ctx, models).await?);
    }

    if let Some(offer) = sandbox {
        visible.extend(super::sandbox::offer(pool, policy, ctx, offer).await?);
    }

    let mut unavailable = Vec::new();
    if let Some(keyring) = keyring {
        let (tools, omitted) =
            visible_capability_tools(pool, policy, ctx, capabilities, keyring, capability_token_ttl, health).await?;
        visible.extend(tools);
        unavailable = omitted;
    }

    Ok(VisibleTools { tools: visible, unavailable })
}

/// Claim-free listing token (spec D7): the principal and pinned context only, minted
/// via `KeyRing::mint_identity`, not even `channel_verified`.
fn listing_identity(
    keyring: &KeyRing,
    ctx: &TurnContext,
    capability: &str,
    ttl: Duration,
) -> anyhow::Result<String> {
    let p = ctx.principal.0.to_string();
    keyring.mint_identity(
        &p,
        &ctx.channel_instance,
        &ctx.conversation_ref,
        capability,
        ttl,
    )
}

/// Ceiling on the whole per-turn capability-listing phase, across all
/// capabilities at once.
///
/// Distinct from the per-request timeout inside `CapabilityClient`, which
/// bounds one call. This bounds the phase, so N capabilities cannot make a
/// turn N times slower before the LLM is even reached.
const CAPABILITY_LISTING_BUDGET: Duration = Duration::from_secs(10);

/// How a capability was admitted to the listing pass. `Full`: the capability-level check passed, every tool is kept (today's
/// behaviour, one audit row). `PerTool`: it was denied at capability level but the principal's grants could still allow
/// some tool, so each listed tool is checked on its own (G4).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Full,
    PerTool,
}

/// One capability admitted to the listing pass: its row, how to reach it, the identity token (empty for a broker target, which
/// needs none), the health epoch read before dialling and the admission mode.
struct Listing {
    row: CapabilityRow,
    target: McpTarget,
    token: String,
    epoch: u64,
    mode: ListMode,
}

/// Pass 1 of step 6's capability handling: for every `capability_manifest`
/// row the principal is authorized for at capability level, or holds a
/// per-tool grant for, list its tools and qualify each name
/// (`<capability>__<tool>`). An unreachable or erroring capability is
/// logged and skipped -- fail open, per architecture §7.2; it must not fail
/// the whole visible-tool-list build. `kubeclaw/`-prefixed names are hooks
/// (Task 5's job), hidden from the model here exactly as they are for the
/// registry.
async fn visible_capability_tools(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    capabilities: &dyn CapabilityClient,
    keyring: &KeyRing,
    capability_token_ttl: Duration,
    health: &CapabilityHealth,
) -> anyhow::Result<(Vec<VisibleTool>, Vec<String>)> {
    // qualified name -> every (capability, raw tool name, tool) that
    // produced it. Collected in full before any decision is made, so
    // collision detection cannot be defeated by insert order (last-writer-
    // wins would silently offer one of the two colliding tools).
    // qualified name -> every (capability, raw tool name, tool) that
    // produced it. Collected in full before any decision is made, so
    // collision detection cannot be defeated by insert order (last-writer-
    // wins would silently offer one of the two colliding tools).
    let mut producers: HashMap<String, Vec<(CapabilityRow, String, McpToolInfo)>> = HashMap::new();
    // Granted whole capabilities omitted for health (Ruling 6: `ListMode::Full` only).
    let mut unavailable: Vec<String> = Vec::new();

    // Authorize and mint FIRST, serially: both are local (a policy query and an EdDSA signature), and a capability for which
    // the principal holds no grant at any level must never be dialled at all, so this cannot be folded into the fan-out below.
    let mut to_list: Vec<Listing> = Vec::new();
    // `effective_grants` is a read with no audit row; fetched at most once per listing pass, only if some capability is denied.
    let mut held: Option<PermissionSet> = None;
    for row in kubeclaw_store::capability::load_all_capability_manifests(pool).await? {
        let mode = if authorize_capability(policy, ctx, &row.name).await? {
            ListMode::Full
        } else {
            if held.is_none() {
                held = Some(policy.effective_grants(ctx.principal).await?);
            }
            let grants = held.as_ref().expect("set just above");
            // Worth a dial when the raw grants name a tool of this capability, OR cover the capability itself: in the second
            // case the capability-level denial came from the channel ceiling, which may still allow a tool-level resource
            // (user `capability:*` ∩ ceiling `capability:echo/echo`). The pre-check is only an optimisation; the per-tool
            // `authorize` below is the authority (G4).
            if grants.names_capability_tools(Verb::Invoke, &row.name)
                || grants.allows(Verb::Invoke, &format!("capability:{}", row.name))
            {
                ListMode::PerTool
            } else {
                continue;
            }
        };
        // G6c circuit breaker (SD9): an `unreachable` capability is neither minted for nor dialled this turn. Recovery is
        // the prober's job (<= ~36 s); there is no half-open dial from here.
        if health.is_unreachable(&row.name) {
            tracing::debug!(capability = ?row.name, "capability health is unreachable; not listed this turn");
            if mode == ListMode::Full {
                unavailable.push(row.name.clone());
            }
            continue;
        }
        // One resolver for every caller (docs/specs/2026-11-09-v2-capability-upstream.md section 5). An upstream capability whose
        // transport cannot be resolved is unavailable; it is never dialled directly as a fallback.
        let target = match capabilities.target_for(&row.endpoint, row.upstream.as_ref()) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!(error = ?e, capability = %row.name, "resolving the capability transport failed; capability skipped");
                if mode == ListMode::Full {
                    unavailable.push(row.name.clone());
                }
                continue;
            }
        };
        // Listing is additive: a capability whose identity cannot be minted is skipped (never dialled). An upstream capability
        // is sent no identity token at all.
        let token = if target.is_broker() {
            String::new()
        } else {
            match listing_identity(keyring, ctx, &row.name, capability_token_ttl) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(error = ?e, capability = %row.name, "minting identity for tool listing failed; capability skipped");
                    continue;
                }
            }
        };
        // Read BEFORE dialling (SD5): a re-PUT during the listing drops this observation.
        let epoch = health.epoch(&row.name);
        to_list.push(Listing { row, target, token, epoch, mode });
    }

    // The network calls run CONCURRENTLY under one overall budget (spec §2).
    //
    // Awaiting these in a serial loop -- which an earlier revision did -- adds
    // every capability's latency to every turn, before the LLM call: N
    // capabilities each allowed the client's per-request timeout means a slow
    // or down subset costs N x that timeout on a turn that may need none of
    // them. That is the same unbounded-turn-cost defect class as one hanging
    // call, just multiplied by capability count.
    //
    // The per-request timeout inside `CapabilityClient` still bounds each
    // call; this bounds the PHASE, so adding capabilities cannot lengthen a
    // turn without limit.
    //
    // Each listing records its own outcome AS IT FINISHES, so a budget overrun can be blamed on the right capability.
    let finished = std::sync::Mutex::new(std::collections::HashSet::<String>::new());
    let listings = futures::future::join_all(to_list.iter().map(|l| {
        let finished = &finished;
        async move {
            // Direct capabilities keep today's `list_tools` call EXACTLY; only a broker target uses the new surface.
            let listed = match &l.target {
                McpTarget::Direct { endpoint } => capabilities.list_tools(endpoint, &l.token).await,
                McpTarget::Broker { .. } => capabilities.list_tools_at(&l.target, &l.token).await,
            };
            health.record_outcome(&l.row.name, l.epoch, Source::Listing, &listed);
            finished.lock().unwrap_or_else(|p| p.into_inner()).insert(l.row.name.clone());
            listed
        }
    }));
    let results = match tokio::time::timeout(CAPABILITY_LISTING_BUDGET, listings).await {
        Ok(results) => results,
        Err(_) => {
            // Spec 9.2: the capabilities that never completed are the timeouts. The budget behaviour itself is unchanged.
            {
                let done = finished.lock().unwrap_or_else(|p| p.into_inner());
                for l in &to_list {
                    if !done.contains(&l.row.name) {
                        health.record(&l.row.name, l.epoch, Observation::Failure(ErrorClass::Timeout, None));
                    }
                }
            }
            unavailable.extend(to_list.iter().filter(|l| l.mode == ListMode::Full).map(|l| l.row.name.clone()));
            // Fail open, exactly as an individual unreachable capability
            // does (§7.2): the turn proceeds with no capability tools rather
            // than failing. Loud, because a turn silently losing every
            // capability is worth noticing.
            tracing::warn!(
                budget_secs = CAPABILITY_LISTING_BUDGET.as_secs(),
                capabilities = to_list.len(),
                "capability listing exceeded its overall budget; omitting all capability tools for this turn"
            );
            return Ok((Vec::new(), unavailable));
        }
    };

    for (Listing { row, mode, .. }, listed) in to_list.into_iter().zip(results) {
        match listed {
            Ok(tools) => {
                for item in unmatched_approval_items(&row, &tools) {
                    tracing::warn!(capability = %row.name, item = %item, "approval_tools item matches no tool in this listing");
                }
                for item in unmatched_parallel_items(&row, &tools) {
                    tracing::warn!(capability = %row.name, item = %item, "parallel_tools item matches no tool in this listing");
                }
                for (qualified, tool) in
                    crate::capability::tool_policy::admit_capability_tools(&row.name, row.tools.as_ref(), tools).kept
                {
                    if mode == ListMode::PerTool {
                        // G9: no per-tool resource, so the step-1 `capability:<c>` deny row already stands for it; a second
                        // identical deny row would carry no information. Dropped WITHOUT calling `authorize`.
                        if !kubeclaw_store::rbac::safe_tool_name(&tool.name) {
                            continue;
                        }
                        if !authorize_capability_tool(policy, ctx, &row.name, &tool.name, None).await? {
                            continue;
                        }
                    }
                    producers.entry(qualified).or_default().push((
                        row.clone(),
                        tool.name.clone(),
                        McpToolInfo { description: tool.description, input_schema: tool.input_schema, output_schema: tool.output_schema },
                    ));
                }
            }
            Err(e) => {
                tracing::warn!(
                    error = ?e,
                    capability = %row.name,
                    endpoint = %row.endpoint,
                    "capability unreachable while listing tools; omitting its tools for this turn"
                );
                if mode == ListMode::Full {
                    unavailable.push(row.name.clone());
                }
            }
        }
    }

    // Pass 2: a key with exactly one producer is offered; a key with more
    // than one is offered by NEITHER -- shadowing one would let the model
    // invoke a tool believing it is a different one.
    let mut out = Vec::new();
    for (qualified_name, mut entries) in producers {
        if entries.len() == 1 {
            let (capability, raw_tool_name, tool) = entries.remove(0);
            out.push(VisibleTool {
                name: qualified_name,
                description: tool.description,
                input_schema: tool.input_schema,
                source: ToolSource::Capability {
                    capability,
                    raw_tool_name,
                },
                args_check: ToolArgsCheck::default(),
                output_check: ToolArgsCheck::default(),
                output_schema: tool.output_schema,
            });
        } else {
            let colliding: Vec<&str> = entries.iter().map(|(c, _, _)| c.name.as_str()).collect();
            tracing::warn!(
                qualified_name = %qualified_name,
                capabilities = ?colliding,
                "colliding qualified tool name produced by multiple capabilities; omitting from all of them"
            );
        }
    }

    Ok((out, unavailable))
}

/// `approval_tools` items that are not `"*"` and name no tool of `listed` (a typo here silently gates nothing).
pub fn unmatched_approval_items<'a>(row: &'a CapabilityRow, listed: &[crate::capability::McpTool]) -> Vec<&'a str> {
    unmatched_items(&row.approval_tools, listed)
}

/// `parallel_tools` items that are not `"*"` and name no tool of `listed` (a typo fails safe: the tool stays serial).
pub fn unmatched_parallel_items<'a>(row: &'a CapabilityRow, listed: &[crate::capability::McpTool]) -> Vec<&'a str> {
    unmatched_items(&row.parallel_tools, listed)
}

/// `unmatched_approval_items` over a bare list (the gateway reads the registry manifest, not a `CapabilityRow`).
pub fn unmatched_items<'a>(
    items: &'a [String],
    listed: &[crate::capability::McpTool],
) -> Vec<&'a str> {
    items
        .iter()
        .map(String::as_str)
        .filter(|i| *i != "*" && !listed.iter().any(|t| t.name == *i))
        .collect()
}

/// The bits of an `McpTool` this module still needs once its name has been
/// consumed into a qualified key -- kept separate from `McpTool` itself
/// only so `producers` doesn't have to carry a redundant, already-qualified
/// `name` field alongside the map key.
struct McpToolInfo {
    description: String,
    input_schema: serde_json::Value,
    output_schema: Option<serde_json::Value>,
}

#[cfg(test)]
mod description_tests {
    use super::*;
    use crate::jobs::ToolManifestRow;

    #[test]
    fn background_pair_reads_the_folded_text_and_never_invents_a_reporting_flag() {
        assert_eq!(background_pair(r#"{"deadline_seconds": 60, "reporting": true}"#), (Some(60), true));
        assert_eq!(background_pair(r#"{"deadline_seconds": 60, "reporting": false}"#), (Some(60), false));
        assert_eq!(background_pair(r#"{"deadline_seconds": 60}"#), (Some(60), false));
        // out of i32 range, not JSON, not an object: "not background", and reporting is never true without a deadline
        assert_eq!(background_pair(r#"{"deadline_seconds": 4294967296, "reporting": true}"#), (None, false));
        assert_eq!(background_pair("not json"), (None, false));
        assert_eq!(background_pair(r#"{"reporting": true}"#), (None, false));
        assert_eq!(background_pair("null"), (None, false));
    }

    fn tool(needs_workspace: bool) -> ToolManifestRow {
        tool_with_description("does a thing", needs_workspace)
    }

    fn tool_with_description(description: &str, needs_workspace: bool) -> ToolManifestRow {
        ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
        requires_approval: false,
        parallel_safe: false,
        user_services: false,
            uses: Default::default(),
            name: "t".to_string(),
            image: "example.com/t@sha256:0000000000000000000000000000000000000000000000000000000000000000".to_string(),
            description: description.to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    /// Final-review finding 2: "does a thing" has no terminal
    /// punctuation, so the separator must be ". " (not a bare space) --
    /// otherwise this reads as a run-on sentence.
    #[test]
    fn a_workspace_tool_gets_the_fixed_sentence_appended() {
        let desc = registry_tool_description(&tool(true));
        assert_eq!(
            desc,
            "does a thing. This tool can read files attached to the user's current message."
        );
    }

    /// Positive control: an ordinary tool's description is returned
    /// unchanged -- the sentence is conditional, not always appended.
    #[test]
    fn a_non_workspace_tool_keeps_its_plain_description() {
        assert_eq!(registry_tool_description(&tool(false)), "does a thing");
    }

    /// Final-review finding 2, the actual regression guard: a
    /// description that ALREADY ends in terminal punctuation must get a
    /// bare space, not a doubled "`.. `" or similar.
    #[test]
    fn a_workspace_tool_whose_description_already_ends_in_punctuation_gets_a_bare_space() {
        let desc = registry_tool_description(&tool_with_description("Reads a file.", true));
        assert_eq!(
            desc,
            "Reads a file. This tool can read files attached to the user's current message."
        );
    }

    /// `!`/`?` are also terminal punctuation, not just `.`.
    #[test]
    fn exclamation_and_question_marks_also_count_as_terminal_punctuation() {
        assert_eq!(
            registry_tool_description(&tool_with_description("Reads fast!", true)),
            "Reads fast! This tool can read files attached to the user's current message."
        );
        assert_eq!(
            registry_tool_description(&tool_with_description("Reads what?", true)),
            "Reads what? This tool can read files attached to the user's current message."
        );
    }

    /// Final-review finding 2: an empty author description must produce
    /// just the fixed note, with no leading separator/space at all.
    #[test]
    fn an_empty_description_produces_just_the_note_with_no_leading_space() {
        assert_eq!(
            registry_tool_description(&tool_with_description("", true)),
            "This tool can read files attached to the user's current message."
        );
    }

    /// Trailing whitespace on the author's own description must not
    /// leak into the joined sentence as a doubled space before the
    /// separator.
    #[test]
    fn trailing_whitespace_on_the_description_is_trimmed_before_joining() {
        assert_eq!(
            registry_tool_description(&tool_with_description("does a thing   ", true)),
            "does a thing. This tool can read files attached to the user's current message."
        );
    }
    #[test]
    fn a_background_tool_gets_the_fixed_suffix_once_after_the_workspace_note() {
        let mut bg = tool(true);
        bg.background_deadline_seconds = Some(60);
        assert_eq!(
            registry_tool_description(&bg),
            format!(
                "does a thing. This tool can read files attached to the user's current message.{BACKGROUND_TOOL_SUFFIX}"
            )
        );
        let mut plain_bg = tool(false);
        plain_bg.background_deadline_seconds = Some(60);
        let d = registry_tool_description(&plain_bg);
        assert!(
            d.ends_with(BACKGROUND_TOOL_SUFFIX) && d.matches("runs in the background").count() == 1,
            "{d}"
        );
        assert_eq!(
            BACKGROUND_TOOL_SUFFIX,
            " (runs in the background: returns a task id now; the result arrives later as a follow-up)"
        );
        // Positive control: a foreground tool is byte-identical to before.
        assert_eq!(
            registry_tool_description(&tool(false)),
            tool(false).description
        );
        assert!(!registry_tool_description(&tool(true)).contains("background"));
    }
}

#[cfg(test)]
mod d0_tests {
    use super::*;
    use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet};
    use std::sync::Mutex;

    struct Recording(Mutex<Vec<(String, Option<String>)>>, bool);
    #[async_trait::async_trait]
    impl PolicyEngine for Recording {
        async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
            self.0.lock().unwrap().push((
                req.resource.0.clone(),
                req.channel.as_ref().map(|c| c.0.clone()),
            ));
            Ok(if self.1 {
                Decision::Allow
            } else {
                Decision::Deny {
                    reason: "no".into(),
                }
            })
        }
        async fn effective_grants(
            &self,
            _p: kubeclaw_store::PrincipalId,
        ) -> anyhow::Result<PermissionSet> {
            Ok(PermissionSet(vec![]))
        }
    }

    fn ctx() -> TurnContext {
        TurnContext {
            started_via: None,
            kind: crate::turn::TurnKind::Inbound,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("t".into()),
        }
    }

    #[tokio::test]
    async fn authorize_capability_for_asks_the_capability_resource_with_the_given_channel_and_principal(
    ) {
        let allow = Recording(Mutex::new(vec![]), true);
        let who = kubeclaw_store::PrincipalId(uuid::Uuid::new_v4());
        assert!(
            authorize_capability_for(&allow, who, "task-chan", "notifier")
                .await
                .unwrap()
        );
        assert_eq!(
            allow.0.lock().unwrap()[0],
            (
                "capability:notifier".to_string(),
                Some("task-chan".to_string())
            ),
            "the capability resource (never capability:<c>/<tool>) under the TASK's channel"
        );
        let deny = Recording(Mutex::new(vec![]), false);
        assert!(
            !authorize_capability_for(&deny, who, "task-chan", "notifier")
                .await
                .unwrap(),
            "positive control: a denial is returned"
        );
        // the &TurnContext wrapper is the same check with the context's channel (behaviour unchanged)
        let a = Recording(Mutex::new(vec![]), true);
        assert!(authorize_capability(&a, &ctx(), "echo").await.unwrap());
        assert_eq!(
            a.0.lock().unwrap()[0],
            ("capability:echo".to_string(), Some("chan-1".to_string()))
        );
    }

    #[tokio::test]
    async fn asks_for_the_credential_resource_with_the_channel_and_returns_the_decision() {
        let allow = Recording(Mutex::new(vec![]), true);
        assert!(authorize_credential(&allow, &ctx(), "anthropic")
            .await
            .unwrap());
        assert_eq!(
            allow.0.lock().unwrap()[0],
            (
                "credential:anthropic".to_string(),
                Some("chan-1".to_string())
            )
        );
        // Positive control: the same call is refused when the engine denies.
        let deny = Recording(Mutex::new(vec![]), false);
        assert!(!authorize_credential(&deny, &ctx(), "anthropic")
            .await
            .unwrap());
    }

    #[test]
    fn capability_tool_resource_table() {
        assert_eq!(capability_tool_resource("echo", "echo"), "capability:echo/echo");
        assert_eq!(capability_tool_resource("echo", "slow_task"), "capability:echo/slow_task");
        assert_eq!(capability_tool_resource("echo", "some-tool"), "capability:echo/some-tool");
        // G9: a raw name outside ^[a-z0-9_-]+$ has no per-tool resource.
        assert_eq!(capability_tool_resource("echo", "Query"), "capability:echo");
        assert_eq!(capability_tool_resource("echo", "a.b"), "capability:echo");
        assert_eq!(capability_tool_resource("echo", "a b"), "capability:echo");
        assert_eq!(capability_tool_resource("echo", ""), "capability:echo");
    }

    #[tokio::test]
    async fn authorize_capability_tool_asks_about_the_raw_per_tool_resource_with_the_channel() {
        let allow = Recording(Mutex::new(vec![]), true);
        assert!(authorize_capability_tool(&allow, &ctx(), "echo", "whoami", None).await.unwrap());
        assert_eq!(
            allow.0.lock().unwrap()[0],
            ("capability:echo/whoami".to_string(), Some("chan-1".to_string()))
        );
        // An unsafe name asks about the capability.
        authorize_capability_tool(&allow, &ctx(), "echo", "Query", None).await.unwrap();
        assert_eq!(allow.0.lock().unwrap()[1].0, "capability:echo");
        // Positive control: the engine's denial is returned.
        let deny = Recording(Mutex::new(vec![]), false);
        assert!(!authorize_capability_tool(&deny, &ctx(), "echo", "whoami", None).await.unwrap());
    }
}

#[cfg(test)]
mod loader_tests {
    use super::*;
    use kubeclaw_store::registry::{put_tool, ToolManifest, Uses};

    fn manifest(name: &str, uses: Uses) -> ToolManifest {
        ToolManifest {
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            name: name.to_string(),
            image: format!("ex.com/{name}@sha256:{}", "0".repeat(64)),
            description: "d".to_string(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            uses,
            identity_claims: None,
            background: None,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            volumes: vec![],
            network: None,
        }
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_the_folded_background_pair() {
        // The SQL fold itself (`CASE ... jsonb_build_object(...)::text`), end to end through put_tool and the coordinator reader.
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let mut reporter = manifest("reporter", Uses::default());
        reporter.background = Some(kubeclaw_store::registry::BackgroundDecl { deadline_seconds: 90, reporting: true });
        let mut plain_bg = manifest("plainbg", Uses::default());
        plain_bg.background = Some(kubeclaw_store::registry::BackgroundDecl { deadline_seconds: 120, reporting: false });
        for m in [&reporter, &plain_bg, &manifest("fg", Uses::default())] {
            put_tool(&pool, m).await.unwrap();
        }
        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let pair = |n: &str| {
            let r = rows.iter().find(|r| r.name == n).unwrap();
            (r.background_deadline_seconds, r.background_reporting)
        };
        assert_eq!(pair("reporter"), (Some(90), true));
        assert_eq!(pair("plainbg"), (Some(120), false), "positive control: a background tool without reporting");
        assert_eq!(pair("fg"), (None, false), "positive control: a foreground tool");
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_uses_and_defaults_and_survives_a_malformed_row() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let declared = Uses {
            llm: true,
            embeddings: true,
            chat: false,
            capabilities: vec!["x".to_string()],
            ..Default::default()
        };
        put_tool(&pool, &manifest("with_uses", declared.clone()))
            .await
            .unwrap();
        put_tool(&pool, &manifest("plain", Uses::default()))
            .await
            .unwrap();
        put_tool(&pool, &manifest("corrupt", declared.clone()))
            .await
            .unwrap();
        sqlx::query("UPDATE tool_manifest SET uses = '\"garbage\"'::jsonb WHERE name = 'corrupt'")
            .execute(&pool)
            .await
            .unwrap();

        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let uses_of = |n: &str| rows.iter().find(|r| r.name == n).unwrap().uses.clone();
        assert_eq!(uses_of("with_uses"), declared);
        assert_eq!(uses_of("plain"), Uses::default(), "default control");
        assert_eq!(
            uses_of("corrupt"),
            Uses::default(),
            "malformed fails closed"
        );
    }

    /// docs/specs/2026-11-26-v2-exec-templates.md E2: the stored `exec` is carried raw; a malformed one is still an exec tool (it
    /// never turns into a wrapper tool) and does not fail the listing.
    #[tokio::test]
    async fn load_all_tool_manifests_carries_exec_and_survives_a_malformed_one() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let mut good = manifest("good_exec", Uses::default());
        let exec = serde_json::json!({"argv": ["/bin/true"]});
        good.exec = Some(exec.clone());
        put_tool(&pool, &good).await.unwrap();
        put_tool(&pool, &manifest("wrapper", Uses::default())).await.unwrap();
        let mut bad = manifest("bad_exec", Uses::default());
        bad.exec = Some(serde_json::json!({"argv": ["/bin/true"]}));
        put_tool(&pool, &bad).await.unwrap();
        sqlx::query("UPDATE tool_manifest SET exec = '\"garbage\"'::jsonb WHERE name = 'bad_exec'")
            .execute(&pool)
            .await
            .unwrap();

        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let exec_of = |n: &str| rows.iter().find(|r| r.name == n).unwrap().exec.clone();
        assert_eq!(exec_of("good_exec"), Some(exec));
        assert_eq!(exec_of("wrapper"), None);
        let garbage = exec_of("bad_exec").expect("a malformed exec stays an exec tool");
        assert!(crate::jobs::exec_template::validate(&garbage, &serde_json::json!({}), false, 30).is_err());
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_requires_approval() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let mut gated = manifest("gated", Uses::default());
        gated.requires_approval = true;
        put_tool(&pool, &gated).await.unwrap();
        put_tool(&pool, &manifest("plain", Uses::default())).await.unwrap();
        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let flag = |n: &str| rows.iter().find(|r| r.name == n).unwrap().requires_approval;
        assert!(flag("gated"));
        assert!(!flag("plain"), "default control");
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_parallel_safe_and_requires_approval() {
        // The fold itself (`jsonb_build_object(...)::text`), end to end through put_tool and the coordinator reader: every
        // combination, so neither bit can be read from the other's column.
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        for (name, ra, ps) in [("neither", false, false), ("approval", true, false), ("parallel", false, true), ("both", true, true)] {
            let mut m = manifest(name, Uses::default());
            m.requires_approval = ra;
            m.parallel_safe = ps;
            put_tool(&pool, &m).await.unwrap();
        }
        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let bits = |n: &str| {
            let r = rows.iter().find(|r| r.name == n).unwrap();
            (r.requires_approval, r.parallel_safe)
        };
        assert_eq!(bits("neither"), (false, false), "default control");
        assert_eq!(bits("approval"), (true, false));
        assert_eq!(bits("parallel"), (false, true));
        assert_eq!(bits("both"), (true, true));
    }

    #[tokio::test]
    async fn load_all_capability_manifests_carries_parallel_tools() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let m = kubeclaw_store::registry::CapabilityManifest {
            upstream: None,
            tools: None,
            name: "echo".into(),
            image: format!("ex.com/echo@sha256:{}", "0".repeat(64)),
            endpoint: "http://capability-echo:8080/mcp".into(),
            credentials: vec![],
            user_credentials: vec![],
            hooks: vec![],
            hook_config: Default::default(),
            approval_tools: vec!["send".into()],
            parallel_tools: vec!["sleep".into()],
            uses: Uses::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
        };
        kubeclaw_store::registry::put_capability(&pool, &m).await.unwrap();
        let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool).await.unwrap();
        assert_eq!(rows[0].parallel_tools, vec!["sleep".to_string()]);
        assert!(rows[0].parallel_allowed("sleep") && !rows[0].parallel_allowed("other"));
        assert!(rows[0].approval_gated("send") && !rows[0].approval_gated("sleep"), "the two lists are independent");
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_run_as_and_shm_mib() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let mut m = manifest("browser", Uses::default());
        m.run_as = Some(kubeclaw_store::registry::RunAs { uid: 1000, gid: 2000 });
        m.shm_mib = Some(256);
        put_tool(&pool, &m).await.unwrap();
        put_tool(&pool, &manifest("plain", Uses::default())).await.unwrap();
        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let row = |n: &str| rows.iter().find(|r| r.name == n).unwrap();
        assert_eq!(row("browser").run_as, Some(kubeclaw_store::registry::RunAs { uid: 1000, gid: 2000 }));
        assert_eq!(row("browser").shm_mib, Some(256));
        assert_eq!((row("plain").run_as, row("plain").shm_mib), (None, None), "default control");
    }

    #[test]
    fn a_stored_run_as_with_a_zero_id_is_ignored_so_the_job_falls_back_to_65532() {
        // A hand edit cannot get past the CHECK, so bypass it the only way a test can: parse the folded JSON directly.
        assert_eq!(
            super::run_as_from_db("t", &serde_json::json!({"uid": 0, "gid": 5}).to_string()),
            None,
            "uid 0 would break runAsNonRoot: ignored, never applied"
        );
        assert_eq!(super::run_as_from_db("t", "not json"), None);
        assert_eq!(
            super::run_as_from_db("t", &serde_json::json!({"uid": 7, "gid": 8}).to_string()),
            Some(kubeclaw_store::registry::RunAs { uid: 7, gid: 8 })
        );
    }

    #[tokio::test]
    async fn load_all_capability_manifests_carries_approval_tools() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let m = kubeclaw_store::registry::CapabilityManifest {
            upstream: None,
            tools: None,
            name: "echo".into(),
            image: format!("ex.com/echo@sha256:{}", "0".repeat(64)),
            endpoint: "http://capability-echo:8080/mcp".into(),
            credentials: vec![],
            user_credentials: vec![],
            hooks: vec![],
            hook_config: Default::default(),
            approval_tools: vec!["send".into()],
            parallel_tools: Vec::new(),
            uses: Uses::default(),
            identity_claims: None,
            workload: None,
            tool_timeouts: Default::default(),
        };
        kubeclaw_store::registry::put_capability(&pool, &m).await.unwrap();
        let rows = kubeclaw_store::capability::load_all_capability_manifests(&pool).await.unwrap();
        assert_eq!(rows[0].approval_tools, vec!["send".to_string()]);
        assert!(rows[0].approval_gated("send") && !rows[0].approval_gated("other"));
    }

    #[tokio::test]
    async fn load_all_tool_manifests_carries_identity_claims_and_fails_closed_on_a_malformed_row() {
        let (pool, _db) = kubeclaw_test_support::fresh_db().await;
        let decl: kubeclaw_store::registry::IdentityClaimsDecl =
            serde_json::from_value(serde_json::json!({"username": true})).unwrap();
        let mut with = manifest("with_claims", Uses::default());
        with.identity_claims = Some(decl.clone());
        put_tool(&pool, &with).await.unwrap();
        put_tool(&pool, &manifest("plain", Uses::default()))
            .await
            .unwrap();
        put_tool(&pool, &{
            let mut m = with.clone();
            m.name = "corrupt".to_string();
            m
        })
        .await
        .unwrap();
        sqlx::query(
            "UPDATE tool_manifest SET identity_claims = '{\"typo\": true}'::jsonb WHERE name = 'corrupt'",
        )
        .execute(&pool)
        .await
        .unwrap();

        let rows = load_all_tool_manifests(&pool).await.unwrap();
        let claims_of = |n: &str| {
            rows.iter()
                .find(|r| r.name == n)
                .unwrap()
                .identity_claims
                .clone()
        };
        assert_eq!(claims_of("with_claims"), Some(decl));
        assert_eq!(claims_of("plain"), None, "NULL control");
        assert_eq!(claims_of("corrupt"), None, "malformed fails closed");
    }
}

#[cfg(test)]
mod tool_name_tests {
    use super::is_valid_model_tool_name as ok;

    #[test]
    fn accepts_the_model_api_character_set() {
        assert!(ok("rag__search"));
        assert!(ok("A-b_9"));
        assert!(ok("a"));
    }

    #[test]
    fn the_length_limit_is_64_inclusive() {
        assert!(ok(&"a".repeat(64)));
        assert!(!ok(&"a".repeat(65)));
    }

    #[test]
    fn rejects_empty_dot_space_slash_colon_and_unicode() {
        for bad in [
            "",
            "a.b",
            "a b",
            "a/b",
            "a:b",
            "caf\u{e9}",
            "\u{65e5}\u{672c}",
            "a\n",
        ] {
            assert!(!ok(bad), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn length_counts_bytes_but_only_ascii_passes_so_it_equals_chars() {
        // A multi-byte char is rejected on the charset, never admitted by a char-vs-byte miscount.
        assert!(!ok(&"\u{e9}".repeat(10)));
    }
}

#[cfg(test)]
mod tool_error_tests {
    #[test]
    fn tool_error_is_marked_by_downcast_even_through_context_and_plain_errors_are_not() {
        use super::ToolError;
        let marked = ToolError::user_facing("no such schedule in this conversation");
        assert_eq!(marked.to_string(), "no such schedule in this conversation");
        assert!(marked.downcast_ref::<ToolError>().is_some());
        let wrapped = marked.context("while cancelling");
        assert!(wrapped.downcast_ref::<ToolError>().is_some(), "the marker survives .context()");
        let plain = anyhow::anyhow!("no such schedule in this conversation");
        assert!(plain.downcast_ref::<ToolError>().is_none(), "the same text WITHOUT the marker is opaque");
        let sqlx_err = anyhow::Error::new(sqlx::Error::PoolClosed);
        assert!(sqlx_err.downcast_ref::<ToolError>().is_none());
        // the macros
        fn lit(y: u32) -> anyhow::Result<()> {
            super::user_bail!("bad value {y}")
        }
        assert_eq!(lit(7).unwrap_err().to_string(), "bad value 7");
        const FIXED: &str = "fixed text";
        let e = super::user_err!(FIXED);
        assert!(e.downcast_ref::<ToolError>().is_some() && e.to_string() == "fixed text");
    }
}

#[cfg(test)]
mod args_check_tests {
    use super::*;

    fn check(schema: serde_json::Value, args: serde_json::Value) -> Result<(), String> {
        let site = SchemaSite { kind: SchemaKind::Input, capability: "c", tool: "t" };
        ToolArgsCheck::default().check("t", &site, &schema, &args)
    }

    #[test]
    fn valid_arguments_pass_and_a_type_mismatch_is_rejected_with_a_message() {
        let schema = serde_json::json!({"type":"object","properties":{"n":{"type":"integer"}}});
        assert_eq!(check(schema.clone(), serde_json::json!({"n": 3})), Ok(()));
        let msg = check(schema, serde_json::json!({"n": "three"})).unwrap_err();
        assert!(msg.contains("tool t") && msg.contains("/n"), "{msg}");
    }

    #[test]
    fn a_missing_required_property_is_rejected() {
        let schema = serde_json::json!({"type":"object","required":["url"]});
        assert!(check(schema.clone(), serde_json::json!({"url": "x"})).is_ok());
        let msg = check(schema, serde_json::json!({})).unwrap_err();
        assert!(msg.contains("url"), "{msg}");
    }

    fn patterned() -> serde_json::Value {
        serde_json::json!({"type":"object","properties":{"a":{"type":"string","pattern":"^[a-z]+$"}}})
    }

    #[test]
    fn a_large_instance_against_a_patterned_schema_is_not_validated_and_is_counted() {
        let _g = crate::schema_guard::COUNTERS.lock().unwrap_or_else(|p| p.into_inner());
        let kind = SchemaKind::Input;
        let before = crate::schema_guard::unvalidated_count(kind, crate::schema_guard::REASON_INSTANCE_TOO_LARGE);
        let big_bad = serde_json::json!({"a": "A".repeat(crate::schema_guard::MAX_PATTERN_INSTANCE_BYTES + 1)});
        assert_eq!(check(patterned(), big_bad), Ok(()), "over the bound: not evaluated");
        assert_eq!(
            crate::schema_guard::unvalidated_count(kind, crate::schema_guard::REASON_INSTANCE_TOO_LARGE),
            before + 1
        );
    }

    #[test]
    fn a_small_bad_instance_against_a_patterned_schema_is_refused() {
        let msg = check(patterned(), serde_json::json!({"a": "BAD"})).unwrap_err();
        assert!(msg.contains("/a"), "{msg}");
        assert_eq!(check(patterned(), serde_json::json!({"a": "good"})), Ok(()));
    }

    #[test]
    fn a_large_bad_instance_against_a_patterned_registry_schema_is_still_refused() {
        let site = SchemaSite { kind: SchemaKind::Registry, capability: "registry", tool: "t" };
        let big_bad = serde_json::json!({"a": "A".repeat(crate::schema_guard::MAX_PATTERN_INSTANCE_BYTES * 2)});
        assert!(ToolArgsCheck::default().check("t", &site, &patterned(), &big_bad).is_err());
    }

    #[test]
    fn a_large_instance_against_an_unpatterned_schema_is_still_validated() {
        let schema = serde_json::json!({"type":"object","properties":{"a":{"type":"integer"}}});
        let big_bad = serde_json::json!({"a": "A".repeat(crate::schema_guard::MAX_PATTERN_INSTANCE_BYTES * 2)});
        assert!(check(schema, big_bad).is_err());
    }

    #[test]
    fn an_empty_schema_accepts_anything() {
        assert!(check(serde_json::json!({}), serde_json::json!({"a": [1]})).is_ok());
        assert!(check(serde_json::json!({}), serde_json::json!("str")).is_ok());
    }

    /// Fail-open on a schema that cannot compile. Positive control: the same arguments are rejected by a
    /// compilable schema, so the `Ok` below is the fail-open path and not an input that was always valid.
    #[test]
    fn an_uncompilable_schema_fails_open() {
        let args = serde_json::json!({"n": "three"});
        assert!(check(
            serde_json::json!({"properties":{"n":{"type":"integer"}}}),
            args.clone()
        )
        .is_err());
        assert_eq!(
            check(
                serde_json::json!({"properties":{"n":{"type":"nope"}}}),
                args
            ),
            Ok(())
        );
    }

    #[test]
    fn the_message_lists_a_few_violations_and_is_capped() {
        let props: serde_json::Map<String, serde_json::Value> = (0..40)
            .map(|i| (format!("p{i}"), serde_json::json!({"type": "integer"})))
            .collect();
        let schema = serde_json::json!({"type":"object","properties":props});
        let args: serde_json::Map<String, serde_json::Value> = (0..40)
            .map(|i| (format!("p{i}"), serde_json::json!("x".repeat(100))))
            .collect();
        let msg = check(schema, serde_json::Value::Object(args)).unwrap_err();
        assert!(msg.len() <= ARG_ERROR_MAX_BYTES, "{}", msg.len());
        assert!(
            msg.matches("is not of type").count() <= ARG_ERROR_MAX_LISTED,
            "{msg}"
        );
        assert!(msg.contains("p"), "{msg}");
        let short = arguments_error_message("t", &vec!["e".to_string(); 7]);
        assert!(short.ends_with("(and 2 more)"), "{short}");
    }
}

#[cfg(test)]
mod parallel_eligible_tests {
    use super::*;
    use crate::egress::EgressGate;

    fn registry(parallel_safe: bool, background: bool, requires_approval: bool) -> VisibleTool {
        VisibleTool {
            name: "t".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({}),
            source: ToolSource::Registry(ToolManifestRow {
                                             sandbox: None,
                                             volumes: Vec::new(),
                requires_approval,
                parallel_safe,
                user_services: false,
                uses: Default::default(),
                name: "t".to_string(),
                image: format!("registry.example/t@sha256:{}", "0".repeat(64)),
                description: "d".to_string(),
                args_json_schema: serde_json::json!({}),
                credentials: vec![],
                resources: serde_json::json!({}),
                timeout_seconds: 30,
                needs_workspace: false,
                identity_claims: None,
                background_deadline_seconds: background.then_some(60),
                background_reporting: false,
                scratch_mib: None,
                run_as: None,
                shm_mib: None,
                exec: None,
                network: None,
            }),
            args_check: ToolArgsCheck::default(),
            output_check: ToolArgsCheck::default(),
            output_schema: None,
        }
    }

    fn capability(parallel: &[&str], approval: &[&str], raw: &str) -> VisibleTool {
        VisibleTool {
            name: format!("echo__{raw}"),
            description: "d".to_string(),
            input_schema: serde_json::json!({}),
            source: ToolSource::Capability {
                capability: CapabilityRow {
                    upstream: None,
                    tools: None,
                    name: "echo".into(),
                    endpoint: "http://echo".into(),
                    hooks: vec![],
                    user_credentials: vec![],
                    uses: Default::default(),
                    identity_claims: None,
                    hook_config: Default::default(),
                    approval_tools: approval.iter().map(|s| s.to_string()).collect(),
                    parallel_tools: parallel.iter().map(|s| s.to_string()).collect(),
                    tool_timeouts: Default::default(),
                },
                raw_tool_name: raw.to_string(),
            },
            args_check: ToolArgsCheck::default(),
            output_check: ToolArgsCheck::default(),
            output_schema: None,
        }
    }

    struct Ping;
    #[async_trait::async_trait]
    impl BuiltinTool for Ping {
        fn name(&self) -> &'static str {
            "ping"
        }
        fn description(&self) -> &'static str {
            "ping"
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type": "object"})
        }
        async fn call(&self, _c: &TurnContext, _a: serde_json::Value, _m: CallMeta) -> anyhow::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    fn gates() -> Vec<(EgressGate, bool)> {
        // (gate, whether this gate lets an otherwise eligible registry call through)
        vec![
            (EgressGate::Unbound, true),
            (EgressGate::Bound { profile: "p".into(), requires_approval: false, posture: "x".into() }, true),
            (EgressGate::Bound { profile: "p".into(), requires_approval: true, posture: "x".into() }, false),
            (EgressGate::ImageMismatch { profile: "p".into() }, false),
        ]
    }

    #[test]
    fn a_registry_call_is_eligible_only_when_every_condition_holds() {
        for parallel_safe in [false, true] {
            for background in [false, true] {
                for requires_approval in [false, true] {
                    for (gate, gate_ok) in gates() {
                        let want = parallel_safe && !background && !requires_approval && gate_ok;
                        assert_eq!(
                            registry(parallel_safe, background, requires_approval).parallel_eligible(&gate),
                            want,
                            "parallel_safe={parallel_safe} background={background} requires_approval={requires_approval} gate={gate:?}"
                        );
                    }
                }
            }
        }
        // the one all-true row, stated on its own so a broken matrix cannot hide it
        assert!(registry(true, false, false).parallel_eligible(&EgressGate::Unbound));
        assert!(!registry(false, false, false).parallel_eligible(&EgressGate::Unbound), "not opted in");
    }

    #[test]
    fn a_capability_call_needs_its_raw_name_in_parallel_tools_and_no_approval_gate() {
        let un = EgressGate::Unbound;
        assert!(capability(&["sleep"], &[], "sleep").parallel_eligible(&un), "exact name");
        assert!(capability(&["*"], &[], "anything").parallel_eligible(&un), "star");
        assert!(!capability(&["sleep"], &[], "sleep_serial").parallel_eligible(&un), "a near miss is a barrier");
        assert!(!capability(&["Sleep"], &[], "sleep").parallel_eligible(&un), "case-sensitive");
        assert!(!capability(&[], &[], "sleep").parallel_eligible(&un), "empty opts nothing in");
        // gated wins when both lists match, by name or by star
        assert!(!capability(&["sleep"], &["sleep"], "sleep").parallel_eligible(&un));
        assert!(!capability(&["sleep"], &["*"], "sleep").parallel_eligible(&un));
        assert!(!capability(&["*"], &["*"], "sleep").parallel_eligible(&un));
        // "*" beside a specific approval item: only the named tool is a barrier
        assert!(capability(&["*"], &["send"], "sleep").parallel_eligible(&un));
        assert!(!capability(&["*"], &["send"], "send").parallel_eligible(&un));
        // a capability call ignores the egress gate (it only ever applies to registry tools)
        assert!(capability(&["sleep"], &[], "sleep").parallel_eligible(&EgressGate::ImageMismatch { profile: "p".into() }));
    }

    #[test]
    fn a_builtin_is_never_eligible() {
        let tool = VisibleTool {
            name: "ping".to_string(),
            description: "d".to_string(),
            input_schema: serde_json::json!({}),
            source: ToolSource::Builtin(Arc::new(Ping)),
            args_check: ToolArgsCheck::default(),
            output_check: ToolArgsCheck::default(),
            output_schema: None,
        };
        for (gate, _) in gates() {
            assert!(!tool.parallel_eligible(&gate), "{gate:?}");
        }
    }
}

#[cfg(test)]
mod unmatched_approval_tests {
    use super::*;

    fn row(items: &[&str]) -> CapabilityRow {
        CapabilityRow {
            upstream: None,
            tools: None,
            name: "c".into(),
            endpoint: "http://c".into(),
            hooks: vec![],
            user_credentials: vec![],
            uses: Default::default(),
            identity_claims: None,
            hook_config: Default::default(),
            approval_tools: items.iter().map(|s| s.to_string()).collect(),
            parallel_tools: Vec::new(),
            tool_timeouts: Default::default(),
        }
    }

    fn listed(names: &[&str]) -> Vec<crate::capability::McpTool> {
        names
            .iter()
            .map(|n| crate::capability::McpTool {
                name: n.to_string(),
                description: String::new(),
                input_schema: serde_json::json!({}), title: None, output_schema: None, annotations: None,
            })
            .collect()
    }

    #[test]
    fn unmatched_items_skip_star_and_listed_names_and_are_case_sensitive() {
        let r = row(&["send", "ghost", "*", "Read"]);
        assert_eq!(unmatched_approval_items(&r, &listed(&["send", "read"])), vec!["ghost", "Read"]);
        assert!(unmatched_approval_items(&row(&["*"]), &listed(&[])).is_empty());
        assert!(unmatched_approval_items(&row(&[]), &listed(&["a"])).is_empty());
    }

    #[test]
    fn unmatched_parallel_items_use_the_same_rules_on_parallel_tools() {
        let with = |items: &[&str]| CapabilityRow { parallel_tools: items.iter().map(|s| s.to_string()).collect(), ..row(&[]) };
        let r = with(&["sleep", "ghost", "*", "Read"]);
        assert_eq!(unmatched_parallel_items(&r, &listed(&["sleep", "read"])), vec!["ghost", "Read"]);
        assert!(unmatched_parallel_items(&with(&["*"]), &listed(&[])).is_empty());
        assert!(unmatched_parallel_items(&with(&[]), &listed(&["a"])).is_empty());
        // approval_tools is not consulted: a typo in one list says nothing about the other
        let only_approval = CapabilityRow { approval_tools: vec!["ghost".into()], ..row(&[]) };
        assert!(unmatched_parallel_items(&only_approval, &listed(&[])).is_empty());
    }
}

#[cfg(test)]
mod health_note_tests {
    use super::*;

    #[test]
    fn the_health_note_text_is_exact_sorted_and_deduplicated() {
        let line = |n: &str| format!("capability {n} is currently unavailable; its tools are not offered in this turn");
        let text = unavailable_notes_text(&["zeta".to_string(), "alpha".to_string(), "alpha".to_string()]);
        assert_eq!(text, Some(format!("{}\n{}", line("alpha"), line("zeta"))));
        assert_eq!(
            unavailable_note("mail"),
            "capability mail is currently unavailable; its tools are not offered in this turn"
        );
        assert_eq!(unavailable_notes_text(&[]), None);
    }
}
