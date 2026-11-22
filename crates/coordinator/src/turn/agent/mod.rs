//! Subagents: the two tools that start a coordinator-run agent loop (`kubeclaw/run_agent`, foreground and parallel-eligible;
//! `kubeclaw/start_agent`, background) and their admission (docs/specs/2026-11-21-v2-subagents.md 4.1).
//!
//! This module offers the tools (`offer`), computes what a run may call (`effective_tools`, Q6) and admits a call (`admit`):
//! argument validation, profile authorization, the per-turn cap, the `agent_run` quota and, for a foreground call, the
//! `agent_run` row. `run` (the loop) lives in `run.rs`; `dispatch_foreground` runs an admitted foreground call and frames its report.
//!
//! The foreground/background split in `admit`: a foreground call inserts its `running` row here. A background call computes the
//! same `AgentAdmission` but inserts NOTHING: its row is `pending` and needs the task row that only the background start
//! creates (`agent_run::insert` refuses `pending` without a `task_id`), so that start inserts it.

pub mod run_metrics;
mod run;

pub(crate) use run::{inner_context, result_block, run};
pub use run::{RunOutcome, FINAL_REPORT_LINE, SYSTEM_PREFIX};

use super::tools::{authorize_agent, authorize_tool, AgentToolMode, ToolSource, VisibleTool};
use super::{failure, metrics, PreDispatchRefusal, TurnContext, TurnDeps};
use crate::jobs::JobRunner;
use crate::quota::{self, QuotaDecision, QuotaKind};
use kubeclaw_policy::PolicyEngine;
use kubeclaw_store::agent_profile::{self, AgentProfile};
use kubeclaw_store::agent_run::{self, NewRun, RunCounts, RunStatus};
use serde_json::{json, Value};
use uuid::Uuid;

pub const RUN_AGENT_TOOL: &str = "kubeclaw/run_agent";
pub const START_AGENT_TOOL: &str = "kubeclaw/start_agent";

/// The one text for an unknown profile, a profile the principal may not use, a profile whose mode does not fit the tool and a
/// profile whose model is no longer allowed: the model cannot tell them apart.
pub const PROFILE_NOT_AVAILABLE: &str = "agent profile not available";
/// The per-turn cap (`KUBECLAW_AGENT_MAX_PER_TURN`).
pub const TURN_LIMIT_REACHED: &str = "subagent limit reached for this turn";
/// The longest `task`, in characters.
pub const MAX_TASK_CHARS: usize = 16_000;
/// The bounds of `start_agent`'s `deadline_seconds`.
pub const MIN_DEADLINE_SECONDS: u64 = 30;
pub const MAX_DEADLINE_SECONDS: u64 = 86_400;
/// The text of an admitted call's result until the run loop exists.
pub const NOT_WIRED: &str = "subagents are not wired yet";

/// Owns a foreground run's `running` row from the moment admission inserts it until the run's own finish (a RAII guard, so no path
/// leaves the row `running`). Dropped while armed (the parent turn was cancelled, hit its deadline, or a sibling call failed and
/// dropped this one's future) it spawns a detached `agent_run::finish(.., Cancelled, ..)`; a normal end calls `disarm` after its own
/// finish. A crash is covered by the startup reconcile (Q17).
pub struct RunRowGuard {
    run_id: Uuid,
    pool: sqlx::PgPool,
    armed: bool,
}

impl RunRowGuard {
    fn new(pool: &sqlx::PgPool, run_id: Uuid) -> Self {
        RunRowGuard { run_id, pool: pool.clone(), armed: true }
    }
    /// The row is closed (or someone else owns closing it): the drop does nothing.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for RunRowGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let (pool, run_id) = (self.pool.clone(), self.run_id);
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(%run_id, "a subagent run row was dropped outside a runtime; the startup reconcile will close it");
            return;
        };
        handle.spawn(async move {
            if let Err(error) =
                agent_run::finish(&pool, run_id, RunStatus::Cancelled, &RunCounts::default(), "the run ended before it finished").await
            {
                tracing::warn!(?error, %run_id, "could not close the agent_run row of a dropped subagent run");
            }
        });
    }
}

impl std::fmt::Debug for RunRowGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunRowGuard").field("run_id", &self.run_id).field("armed", &self.armed).finish()
    }
}

/// What `admit` decided for one admitted `run_agent` / `start_agent` call. The run loop consumes it whole.
#[derive(Debug)]
pub struct AgentAdmission {
    /// The `agent_run` id. Foreground: the row inserted `running` at admission. Background: reserved for the row the start inserts.
    pub run_id: Uuid,
    /// The profile as it was at admission (Q21: later edits and deletes do not reach the run).
    pub profile: AgentProfile,
    /// The names the run may call (Q6), in the parent's tool order.
    pub effective: Vec<String>,
    pub task: String,
    /// Background only: the deadline in seconds, clamped to `KUBECLAW_AGENT_MAX_DEADLINE_SECONDS`.
    pub deadline: Option<u64>,
    /// Foreground only: owns the `running` row until the run finishes it (see `RunRowGuard`). `None` for a background admission.
    pub guard: Option<RunRowGuard>,
}

/// Whether one profile `tools` item selects a tool: exactly its name, `"*"`, or `"<cap>__*"` for a tool of capability `<cap>`.
/// `capability` is the tool's capability, `None` for a registry tool, so a registry tool whose own name happens to start with
/// `<cap>__` is never swept in by a capability prefix.
pub fn item_matches(item: &str, name: &str, capability: Option<&str>) -> bool {
    if item == "*" {
        return true;
    }
    if let Some(cap) = item.strip_suffix("__*") {
        return !cap.is_empty() && capability == Some(cap) && name.starts_with(&format!("{cap}__"));
    }
    item == name
}

/// Q6: the tools a run may call. The parent's visible tools (so a run never widens) minus every built-in and subagent tool, every
/// statically approval-gated tool, every background registry tool, and every tool whose egress gate is not
/// `Unbound` / `Bound { requires_approval: false }`; then only those a `profile.tools` item selects.
pub fn effective_tools(parent_visible: &[VisibleTool], jobs: &dyn JobRunner, profile: &AgentProfile) -> Vec<String> {
    use crate::egress::EgressGate;
    parent_visible
        .iter()
        .filter(|t| {
            let capability = match &t.source {
                ToolSource::Builtin(_) | ToolSource::Agent { .. } => return false,
                ToolSource::Registry(manifest) => {
                    if manifest.background_deadline_seconds.is_some() {
                        return false;
                    }
                    None
                }
                ToolSource::Capability { capability, .. } => Some(capability.name.as_str()),
            };
            if super::approval::gated(&t.source) {
                return false;
            }
            if !matches!(
                super::schedule::egress_gate_of(jobs, t),
                EgressGate::Unbound | EgressGate::Bound { requires_approval: false, .. }
            ) {
                return false;
            }
            profile.tools.iter().any(|item| item_matches(item, &t.name, capability))
        })
        .map(|t| t.name.clone())
        .collect()
}

fn agent_tool(name: &str, description: String, mode: AgentToolMode) -> VisibleTool {
    let mut properties = json!({
        "profile": {"type": "string", "description": "The name of one of the listed profiles."},
        "task": {
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_TASK_CHARS,
            "description": "What the subagent should do. It sees nothing else of this conversation, so include everything it needs.",
        },
    });
    if mode == AgentToolMode::Background {
        properties["deadline_seconds"] = json!({
            "type": "integer",
            "minimum": MIN_DEADLINE_SECONDS,
            "maximum": MAX_DEADLINE_SECONDS,
            "description": "How long the background run may take; the profile's default when omitted.",
        });
    }
    VisibleTool {
        name: name.to_string(),
        description,
        input_schema: json!({
            "type": "object",
            "properties": properties,
            "required": ["profile", "task"],
            "additionalProperties": false,
        }),
        source: ToolSource::Agent { mode },
        args_check: Default::default(),
    }
}

fn profile_lines(profiles: &[&AgentProfile]) -> String {
    profiles.iter().map(|p| format!("- {}: {}", p.name, p.description)).collect::<Vec<_>>().join("\n")
}

/// Whether a profile's model may run: none (the coordinator's own), the coordinator model, or one the gateway allows.
fn model_allowed(profile: &AgentProfile, coordinator_model: &str, allowed: &[String]) -> bool {
    profile.model.as_ref().is_none_or(|m| m == coordinator_model || allowed.contains(m))
}

/// The subagent tools this turn's principal is offered, appended after the built-ins. Empty inside a run (an inner context is
/// never offered more tools) and when the tool is not granted or no profile is usable. Each tool needs its own `tool:` grant
/// (neither is seeded), at least one profile the principal may `invoke` (`agent:<name>`, both under the channel ceiling) that allows
/// its mode. Takes the pool and policy rather than `TurnDeps` because `visible_tool_list_with_health` has no `TurnDeps`; `models` is `(coordinator model, allowed models)` when the caller can supply it.
pub async fn offer(
    pool: &sqlx::PgPool,
    policy: &dyn PolicyEngine,
    ctx: &TurnContext,
    models: Option<(&str, &[String])>,
) -> anyhow::Result<Vec<VisibleTool>> {
    if ctx.agent_run().is_some() {
        return Ok(Vec::new());
    }
    let run_granted = authorize_tool(policy, ctx, RUN_AGENT_TOOL, None).await?;
    let start_granted = authorize_tool(policy, ctx, START_AGENT_TOOL, None).await?;
    if !run_granted && !start_granted {
        return Ok(Vec::new());
    }
    // At most 20 profiles (store MAX_PROFILES), so at most 20 audit rows per turn.
    let mut permitted = Vec::new();
    for profile in agent_profile::list(pool).await? {
        // A profile `admit` would refuse for its model is not offered (the model could never use it); `None` = no filter.
        let model_ok = models.is_none_or(|(coordinator, allowed)| model_allowed(&profile, coordinator, allowed));
        if model_ok && authorize_agent(policy, ctx, &profile.name).await? {
            permitted.push(profile);
        }
    }
    permitted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = Vec::new();
    let foreground: Vec<&AgentProfile> = permitted.iter().filter(|p| p.modes.allows_foreground()).collect();
    if run_granted && !foreground.is_empty() {
        out.push(agent_tool(
            RUN_AGENT_TOOL,
            format!(
                "Run a subagent on a self-contained task and wait for its report. The subagent has its own tools and context and \
                 cannot ask the user anything. Profiles:\n{}",
                profile_lines(&foreground)
            ),
            AgentToolMode::Foreground,
        ));
    }
    let background: Vec<&AgentProfile> = permitted.iter().filter(|p| p.modes.allows_background()).collect();
    if start_granted && !background.is_empty() {
        out.push(agent_tool(
            START_AGENT_TOOL,
            format!(
                "Start a subagent on a self-contained task in the background; its report arrives later like any background task \
                 result. Profiles:\n{}",
                profile_lines(&background)
            ),
            AgentToolMode::Background,
        ));
    }
    Ok(out)
}

fn refusal(kind: metrics::RefusalKind, text: &str, code: failure::FailureCode) -> PreDispatchRefusal {
    (kind, super::error_result(text), code)
}

fn invalid(text: &str) -> PreDispatchRefusal {
    refusal(metrics::RefusalKind::Platform, text, failure::FailureCode::InvalidCall)
}

fn not_available() -> PreDispatchRefusal {
    refusal(metrics::RefusalKind::Policy, PROFILE_NOT_AVAILABLE, failure::FailureCode::NotPermitted)
}

/// A profile name worth looking up: the capability-name rules (`^[a-z0-9]+(_[a-z0-9]+)*$`, at most 61). Anything else cannot be a
/// profile, and is refused as not available without an audit row for a resource that is not a name.
fn plausible_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 61
        && name.split('_').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
}

struct Args {
    profile: String,
    task: String,
    deadline_seconds: Option<u64>,
}

fn parse_args(mode: AgentToolMode, arguments: &Value) -> Result<Args, PreDispatchRefusal> {
    let Some(map) = arguments.as_object() else {
        return Err(invalid("arguments must be an object"));
    };
    for key in map.keys() {
        let known = key == "profile" || key == "task" || (key == "deadline_seconds" && mode == AgentToolMode::Background);
        if !known {
            return Err(invalid(&format!("unexpected argument `{key}`")));
        }
    }
    let Some(profile) = map.get("profile").and_then(Value::as_str) else {
        return Err(invalid("profile must be a string"));
    };
    let Some(task) = map.get("task").and_then(Value::as_str) else {
        return Err(invalid("task must be a string"));
    };
    let n = task.chars().count();
    if n == 0 || n > MAX_TASK_CHARS {
        return Err(invalid(&format!("task must be 1 to {MAX_TASK_CHARS} characters")));
    }
    let deadline_seconds = match map.get("deadline_seconds") {
        None => None,
        Some(v) => match v.as_u64() {
            Some(s) if (MIN_DEADLINE_SECONDS..=MAX_DEADLINE_SECONDS).contains(&s) => Some(s),
            _ => {
                return Err(invalid(&format!(
                    "deadline_seconds must be an integer from {MIN_DEADLINE_SECONDS} to {MAX_DEADLINE_SECONDS}"
                )))
            }
        },
    };
    Ok(Args { profile: profile.to_string(), task: task.to_string(), deadline_seconds })
}

/// Admits one `run_agent` / `start_agent` call (after `admit_tool_call`'s re-authorization and before the argument guards).
/// `Ok(Err(refusal))` is a refusal the model sees. Order: arguments, profile authorization (`agent:<name>`, audited, with the run
/// lineage of `ctx`), profile mode and model, the per-turn cap, the `agent_run` quota, then the effective tool set and, for a
/// foreground call, the `running` row. Everything that can be refused for the model's own reasons comes before anything is consumed.
pub async fn admit(
    deps: &TurnDeps,
    ctx: &TurnContext,
    visible: &[VisibleTool],
    tool: &VisibleTool,
    tool_use_id: &str,
    arguments: &Value,
) -> anyhow::Result<Result<AgentAdmission, PreDispatchRefusal>> {
    let ToolSource::Agent { mode } = &tool.source else {
        anyhow::bail!("agent::admit was handed the non-agent tool {}", tool.name);
    };
    let mode = *mode;
    let args = match parse_args(mode, arguments) {
        Ok(a) => a,
        Err(r) => return Ok(Err(r)),
    };
    if !plausible_profile_name(&args.profile) {
        return Ok(Err(not_available()));
    }
    // Authorize BEFORE reading the profile: an unknown name and a forbidden one are the same audited deny.
    if !authorize_agent(deps.policy.as_ref(), ctx, &args.profile).await? {
        return Ok(Err(not_available()));
    }
    let Some(profile) = agent_profile::get(&deps.pool, &args.profile).await? else {
        return Ok(Err(not_available()));
    };
    let mode_ok = match mode {
        AgentToolMode::Foreground => profile.modes.allows_foreground(),
        AgentToolMode::Background => profile.modes.allows_background(),
    };
    if !mode_ok {
        return Ok(Err(not_available()));
    }
    let limits = deps.turn_control.agent_run_limits();
    if !model_allowed(&profile, &deps.model, &limits.allowed_models) {
        tracing::warn!(profile = %profile.name, model = ?profile.model, "agent profile names a model that is no longer allowed: run refused");
        return Ok(Err(not_available()));
    }
    // The per-turn slot (and the quota below) is spent BEFORE the argument guards run, like `tool_invocation` in `admit_tool_call`
    // (D15): a guard that then refuses the call has still been charged, and the row it opened is closed by `abandon`.
    if !deps.live_turns.consume_agent_slot(&ctx.turn_id.0, limits.max_per_turn) {
        return Ok(Err(refusal(metrics::RefusalKind::Platform, TURN_LIMIT_REACHED, failure::FailureCode::QuotaExceeded)));
    }
    match quota::check_and_consume(&deps.pool, &ctx.principal, Some(&ctx.channel_instance), QuotaKind::AgentRun).await? {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return Ok(Err(refusal(
                metrics::RefusalKind::Platform,
                &format!("quota exceeded for agent_run; retry after {retry_after_secs}s"),
                failure::FailureCode::QuotaExceeded,
            )));
        }
        QuotaDecision::AnonymousDenied => {
            return Ok(Err(refusal(
                metrics::RefusalKind::Platform,
                quota::ANONYMOUS_DENIED_MESSAGE,
                failure::FailureCode::QuotaExceeded,
            )));
        }
    }
    let effective = effective_tools(visible, deps.jobs.as_ref(), &profile);
    let run_id = Uuid::new_v4();
    let deadline = (mode == AgentToolMode::Background).then(|| {
        // A stored default is clamped into the documented range, never `unwrap_or(0)`: a malformed row cannot make a run that ends at once.
        let default = u64::try_from(profile.default_deadline_seconds).unwrap_or(MIN_DEADLINE_SECONDS).clamp(MIN_DEADLINE_SECONDS, MAX_DEADLINE_SECONDS);
        args.deadline_seconds.unwrap_or(default).min(limits.max_deadline_seconds)
    });
    let mut guard = None;
    if mode == AgentToolMode::Foreground {
        agent_run::insert(
            &deps.pool,
            &NewRun {
                id: Some(run_id),
                profile: profile.name.clone(),
                mode: "foreground".to_string(),
                principal: ctx.principal.0,
                conversation_id: ctx.conversation.0,
                channel_instance_id: ctx.channel_instance.clone(),
                conversation_ref: ctx.conversation_ref.clone(),
                parent_turn_id: ctx.turn_id.0.clone(),
                parent_tool_use_id: tool_use_id.to_string(),
                task_id: None,
                status: RunStatus::Running,
                profile_snapshot: profile_snapshot(&profile),
                effective_tools: json!(effective),
                model: profile.model.clone(),
                task_text: args.task.clone(),
            },
        )
        .await?;
        guard = Some(RunRowGuard::new(&deps.pool, run_id));
    }
    Ok(Ok(AgentAdmission { run_id, profile, effective, task: args.task, deadline, guard }))
}

/// The profile as stored on the run row (Q21).
pub fn profile_snapshot(p: &AgentProfile) -> Value {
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
    })
}

/// A call that was admitted (a foreground `running` row exists) but then refused by a later admission step (an argument guard, the
/// approval gate) or failed there: the row must not stay `running` until the next restart.
pub async fn abandon(pool: &sqlx::PgPool, run_id: Uuid) {
    let counts = RunCounts::default();
    if let Err(error) = agent_run::finish(pool, run_id, RunStatus::Cancelled, &counts, "the call was refused before the run started").await {
        tracing::warn!(?error, %run_id, "could not close the agent_run row of a refused subagent call");
    }
}

/// 4.4: dispatch of an admitted FOREGROUND call: the run loop inside the parent's call future, then the framed report as the result.
/// The row is finished here from the outcome and the guard disarmed; a drop before that (parent cancel, deadline, a failed sibling)
/// leaves the guard armed and it closes the row `cancelled`. `run` is bounded by the profile's `timeout_seconds`; the parent's own
/// turn deadline and cancellation drop this future.
pub(super) async fn dispatch_foreground(
    env: super::CallEnv<'_>,
    tool: &VisibleTool,
    admission: Option<AgentAdmission>,
) -> anyhow::Result<super::DispatchResult> {
    let Some(mut adm) = admission else {
        anyhow::bail!("the agent tool {} reached dispatch without an admission", tool.name);
    };
    let started = std::time::Instant::now();
    let inner = inner_context(env.ctx, adm.run_id);
    let timeout = adm.profile.timeout_seconds.clamp(1, 600) as u64;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout);
    let outcome = run(env.deps, &inner, env.visible, &adm, deadline).await;
    let closed = agent_run::finish(&env.deps.pool, adm.run_id, outcome.status, &outcome.counts, &outcome.text).await;
    match closed {
        Ok(_) => {
            if let Some(g) = adm.guard.as_mut() {
                g.disarm();
            }
        }
        // Left armed: the guard's drop retries the close (as `cancelled`; the conditional update is a no-op if this one landed).
        Err(error) => tracing::warn!(?error, run = %adm.run_id, "could not finish the agent_run row"),
    }
    run_metrics::record_run(
        &adm.profile.name,
        "foreground",
        outcome.status.as_str(),
        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        outcome.counts.input_tokens,
        outcome.counts.output_tokens,
    );
    let result = result_block(adm.run_id, &adm.profile.name, &outcome);
    Ok(match outcome.status {
        RunStatus::TimedOut => super::DispatchResult::failed(failure::FailureCode::AgentTimedOut, result),
        RunStatus::Cancelled | RunStatus::Failed => super::DispatchResult::failed(failure::FailureCode::AgentFailed, result),
        _ => super::DispatchResult::ok(result),
    })
}

/// What dispatch of an admitted BACKGROUND agent call returns until its start exists. The foreground row is closed `failed` so no row stays
/// `running`.
pub(crate) async fn dispatch_stub(deps: &TurnDeps, tool: &VisibleTool, admission: Option<AgentAdmission>) -> anyhow::Result<super::DispatchResult> {
    if let (Some(a), ToolSource::Agent { mode: AgentToolMode::Foreground }) = (&admission, &tool.source) {
        let _ = agent_run::finish(&deps.pool, a.run_id, RunStatus::Failed, &RunCounts::default(), NOT_WIRED).await;
    }
    Ok(super::DispatchResult::failed(failure::FailureCode::InternalError, super::error_result(NOT_WIRED)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_matcher_is_exact_star_or_capability_prefix() {
        assert!(item_matches("*", "anything", None));
        assert!(item_matches("fetch", "fetch", None));
        assert!(!item_matches("fetch", "fetch2", None));
        assert!(item_matches("rag__*", "rag__search", Some("rag")));
        assert!(!item_matches("rag__*", "rag2__search", Some("rag2")), "another capability");
        assert!(!item_matches("rag__*", "rag__search", None), "a registry tool is never swept in by a capability prefix");
        assert!(!item_matches("__*", "__x", Some("")), "an empty capability prefix selects nothing");
        assert!(!item_matches("rag__", "rag__search", Some("rag")), "no trailing star, no prefix");
        assert!(item_matches("rag__search", "rag__search", Some("rag")), "exact names still work for capability tools");
    }

    #[test]
    fn profile_name_plausibility_follows_the_capability_name_rules() {
        for ok in ["general", "a1", "research_agent", "x_1_y"] {
            assert!(plausible_profile_name(ok), "{ok}");
        }
        for bad in ["", "_a", "a_", "a__b", "A", "a-b", "a b", "a/b", &"a".repeat(62)] {
            assert!(!plausible_profile_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn arguments_are_validated_per_mode() {
        use serde_json::json;
        let fg = AgentToolMode::Foreground;
        let bg = AgentToolMode::Background;
        assert!(parse_args(fg, &json!({"profile": "p", "task": "t"})).is_ok());
        assert!(parse_args(fg, &json!({"profile": "p", "task": ""})).is_err());
        assert!(parse_args(fg, &json!({"profile": "p", "task": "x".repeat(16_000)})).is_ok());
        assert!(parse_args(fg, &json!({"profile": "p", "task": "x".repeat(16_001)})).is_err());
        assert!(parse_args(fg, &json!({"profile": "p", "task": "é".repeat(16_000)})).is_ok(), "characters, not bytes");
        assert!(parse_args(fg, &json!({"profile": 1, "task": "t"})).is_err());
        assert!(parse_args(fg, &json!({"profile": "p"})).is_err());
        assert!(parse_args(fg, &json!({"profile": "p", "task": "t", "deadline_seconds": 60})).is_err(), "run_agent has no deadline");
        assert!(parse_args(fg, &json!({"profile": "p", "task": "t", "other": 1})).is_err());
        assert!(parse_args(fg, &json!(["p"])).is_err());
        for ok in [30, 86_400] {
            assert_eq!(parse_args(bg, &json!({"profile": "p", "task": "t", "deadline_seconds": ok})).unwrap().deadline_seconds, Some(ok));
        }
        for bad in [json!(29), json!(86_401), json!("60"), json!(60.5), json!(-1)] {
            assert!(parse_args(bg, &json!({"profile": "p", "task": "t", "deadline_seconds": bad})).is_err(), "{bad}");
        }
        assert_eq!(parse_args(bg, &json!({"profile": "p", "task": "t"})).unwrap().deadline_seconds, None);
    }
}
