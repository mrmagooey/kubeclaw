//! The turn loop (architecture spec §7, steps 4-10) -- the single entry
//! point both inbound and originated turns converge on. Step 4 (loading or
//! creating/denying the conversation) is the caller's job; this module
//! takes an already-resolved `TurnContext` and never sees a wire message.

pub mod agent;
pub mod approval;
pub mod approval_row;
pub mod approval_wait;
pub(crate) mod capability_park;
#[doc(hidden)]
pub mod approval_decide;
pub mod attachment_tools;
pub mod cancel_poll;
pub mod db_slots;
pub(crate) mod channel_output;
pub use channel_output::render_reply_summaries;
pub mod context;
pub(crate) mod core_note;
pub mod control;
pub mod claim_gate;
pub mod dead_owner;
pub mod durable;
#[cfg(test)]
pub mod fence_census;
pub(crate) mod delegation;
pub(crate) mod egress;
pub mod egress_tag;
pub mod failure;
mod body;
pub mod stt;
mod held;
pub mod hook_frame;
pub mod hooks;
pub mod lease;
pub mod maintenance;
pub mod live;
pub mod metrics;
pub mod notice;
pub mod presence;
pub mod rationale;
pub mod recovery;
pub mod required;
pub mod resume;
pub mod resume_decide;
pub mod read_message;
pub mod reply_rich;
pub mod rich;
pub mod sandbox;
pub(crate) mod scope;
pub(crate) use scope::{
    is_mint_oversize as scope_mint_oversize, SCOPE_MINT_REFUSAL, SCOPE_POLICY_FAILED_REFUSAL, SCOPE_TARGET_DENIED_REFUSAL,
};
pub mod speak;
pub mod speaker;
pub mod volume;
pub mod volume_metrics;
pub(crate) mod warm;
mod warm_out;
mod warm_task;
mod warm_volumes;
mod schedule;
pub mod system_prompt;
pub mod tools;
pub(crate) mod workspace;

use crate::activity::{self, ActivityTap};
use crate::auth::matrix::MatrixVerifier;
use crate::capability::health::Source;
use crate::capability::{CallContext, CapabilityClient, McpTarget};
use crate::ids::{ConversationId, TurnId};
use crate::jobs::{JobResult, JobRunner, ToolInvocation};
use crate::llm::{CompletionRequest, LlmProvider, Message, Role, StreamEvent, ToolDef};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::schema_guard::SchemaKind;
use crate::RouteOutcome;
use base64::Engine;
use futures::{FutureExt, StreamExt};
use kubeclaw_broker::KeyRing;
use kubeclaw_policy::PolicyEngine;
use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::conversation::{
    insert_summary_if_newer, load_context, LoadedContext, Role as StoreRole,
    StoredMessage,
};
use kubeclaw_store::PrincipalId;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use body::run_turn_body;
use tools::{
    audited, authorize_capability_tool, authorize_credential, authorize_sandbox, authorize_tool, visible_tool_list_with_agent_models, BuiltinTool,
    ToolSource, VisibleTool,
};

/// What started a turn; sent to `on_turn_pre` capabilities as `turn_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnKind {
    Inbound,
    Scheduled,
    TaskResult,
    /// The inner loop of a subagent run (docs/specs/2026-11-21-v2-subagents.md, P1). Never the kind of a turn: a run's calls pass
    /// through admission with a context of this kind, hooks report `agent_run`, and the run id rides along for audit lineage
    /// (`TurnContext::agent_run`). `user_present` (docs/specs/2026-11-24-v2-agent-run-approvals.md, N7) is true only for a foreground
    /// run under a root `Inbound` turn that no capability started, directly or through a chain of foreground parents (a child carries
    /// its parent's flag): only then may an approval wait for a user. Background runs (and their children), capability-started runs and
    /// runs under a scheduled or task-result root have none, and a context of this kind that reaches the
    /// gate without a `RunGate` (a main turn driven with this kind) is refused (`NoUser`) as before.
    ///
    /// `depth` is the run's OWN `agent_run.run_depth` (a top-level run is 0) and `nest` whether the run is offered `kubeclaw/run_agent`
    /// (docs/specs/2026-11-24-v2-nested-agent-runs.md N3): its profile names the tool, it is model-started and `depth` is below
    /// `KUBECLAW_AGENT_MAX_RUN_DEPTH`. `user_present` of a child is its parent's, so the root turn's user can still answer.
    ///
    /// `scope_task` is the task the run's task-scoped resources (warm sandbox, volumes) belong to: a background run's parent task, else its
    /// own task, resolved once when the run starts; `None` for a foreground run outside a task and when it could not be resolved (task
    /// scoped resources are then refused). A foreground child inherits its parent's.
    ///
    /// `budget_root` is the root task of the budgeted task tree the run belongs to (docs/specs/2026-12-26-v2-task-budgets.md), `None` for a
    /// run outside one. It is loaded where `scope_task` is and never defaults to `None` on a read error. A foreground child inherits it.
    AgentRun { run: uuid::Uuid, user_present: bool, depth: i32, nest: bool, scope_task: Option<uuid::Uuid>, budget_root: Option<uuid::Uuid> },
}

impl TurnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TurnKind::Inbound => "inbound",
            TurnKind::Scheduled => "scheduled",
            TurnKind::TaskResult => "task_result",
            TurnKind::AgentRun { .. } => "agent_run",
        }
    }
}

impl TurnContext {
    /// The subagent run this context belongs to, `None` for an ordinary turn. Every admit-time authorization passes it as
    /// `AuthzRequest.agent_run` (lineage only, Q20).
    pub fn agent_run(&self) -> Option<uuid::Uuid> {
        match self.kind {
            TurnKind::AgentRun { run, .. } => Some(run),
            _ => None,
        }
    }

    /// The task this context's task-scoped resources belong to; `None` for every kind but an `AgentRun` that has one.
    pub fn scope_task(&self) -> Option<uuid::Uuid> {
        match self.kind {
            TurnKind::AgentRun { scope_task, .. } => scope_task,
            _ => None,
        }
    }

    /// The root task of the budgeted tree this context's model calls are counted against; `None` for every kind but an `AgentRun` in one.
    pub fn budget_root(&self) -> Option<uuid::Uuid> {
        match self.kind {
            TurnKind::AgentRun { budget_root, .. } => budget_root,
            _ => None,
        }
    }
}

/// An already-resolved turn: `conversation`, `principal`, `channel_instance`
/// and `conversation_ref` are pinned before `run_turn` is ever called.
/// Inbound turns resolve these from the wire message (architecture §7 steps
/// 1-4); originated turns (Task 7) resolve them from a `ScheduleRow`. Either
/// way `run_turn` itself never sees a wire message.
pub struct TurnContext {
    pub conversation: ConversationId,
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub turn_id: TurnId,
    /// Spec 5.1: where this turn came from. `origin.direct` is true only for a turn built from an Inbound the adapter declared DIRECT;
    /// scheduled turns and task follow-ups use the default (not direct). Per-user service credentials are minted only when it is true.
    pub origin: crate::secrets::resolve::TurnOrigin,
    /// The admitting Inbound's `native_identity`, as the adapter supplied it; stored on the user message row for `History`.
    /// `None` for turns no Inbound started (schedules, task follow-ups).
    pub native_identity: Option<String>,
    /// The admitting Inbound's `native_message_id` when it is storable (`channel::storable_native_message_id`: non-empty, at most 256
    /// bytes, no NUL); recorded on the user row so a later `MessageRetracted` can find it. `None` for turns no Inbound started
    /// (schedules, task follow-ups) and for an id that is not storable (the message is still stored).
    pub native_message_id: Option<String>,
    /// What started this turn (inbound message, schedule, or task result).
    pub kind: TurnKind,
    /// Who started the agent run this turn belongs to, when a capability did (`capability:<name>`, docs/specs/2026-11-23-v2-gateway-agent-runs.md
    /// G3). `None` for model-started runs and ordinary turns. Inner hook payloads carry it as `agent_started_via`.
    pub started_via: Option<std::sync::Arc<str>>,
}

/// Where an instance's current adapter session is, as a task delivery sees it ([`OutboundSink::session_place`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPlace {
    /// On this replica: this replica delivers.
    Here,
    /// On another alive replica, this replica is draining, or the place could not be read: this replica leaves the row untouched.
    Elsewhere,
    /// No live session anywhere: the delivery waits, counted and backed off.
    Nowhere,
}

/// Routes `OutboundStart`/`OutboundChunk`/`OutboundEnd` to wherever the
/// conversation's channel actually is. Task 1's live gRPC connection
/// registry implements this over the real `ChannelService` stream; the
/// turn loop itself never touches gRPC, tonic, or a wire message.
#[async_trait::async_trait]
pub trait OutboundSink: Send + Sync {
    /// Records that `turn_id` belongs to `instance_id`, before this turn's
    /// first `send_*` call. An inbound turn resolves this from the wire
    /// connection it arrived on (`channel::mod`'s `handle_inbound`); an
    /// originated turn (Task 7) never had a wire connection at all, so
    /// `schedule::fire_one` (Task 10 fix) is the other, equally required
    /// caller -- without it, `send_end` below has no `instance_id` to route
    /// through and can never report `RouteOutcome::Delivered`, which is
    /// exactly the signal `fire_one` needs to clear `pending_delivery`.
    fn bind_turn(&self, turn_id: &str, instance_id: &str);
    /// Drops everything recorded for a turn that was bound but never reached its terminal `send_end` (a failed or timed-out
    /// send). A turn that ended through `send_end` is already released; calling this again is harmless. The default does nothing.
    fn release_turn(&self, turn_id: &str) {
        let _ = turn_id;
    }
    /// Pins `turn_id` to the adapter session its Inbound arrived on (S6, #54); the default does nothing so test sinks need no change.
    fn pin_turn(&self, turn_id: &str, session: crate::channel::registry::SessionId) {
        let _ = (turn_id, session);
    }
    /// Whether `instance_id` has a live adapter session RIGHT NOW. Task follow-ups ask this before spending an LLM
    /// call: with no session (a coordinator restart whose adapters have not re-attached) the reply would reach
    /// nobody, so the delivery waits. The default is `true` (sinks that do not model sessions).
    fn has_session(&self, instance_id: &str) -> bool {
        let _ = instance_id;
        true
    }
    /// Whether the CURRENT session of `instance_id` is on this replica (HA-D17). Unsolicited work that would spend an LLM call (task
    /// follow-ups, the notice loops) asks this instead of [`Self::has_session`]. The default is `has_session`; an active sink reads the table.
    async fn session_here(&self, instance_id: &str) -> bool {
        self.has_session(instance_id)
    }
    /// Where the CURRENT session of `instance_id` is, for a task delivery (HA-D17, HA R11): here, on another replica (which delivers, so
    /// this one leaves the row alone), or nowhere. The default is [`Self::session_here`] read as here or nowhere, so a single-mode sink
    /// never answers elsewhere.
    async fn session_place(&self, instance_id: &str) -> SessionPlace {
        if self.session_here(instance_id).await {
            SessionPlace::Here
        } else {
            SessionPlace::Nowhere
        }
    }
    /// The `instances` whose current session is here, in order (the notice loops' per-instance selection).
    async fn filter_session_here(&self, instances: Vec<String>) -> Vec<String> {
        let mut here = Vec::with_capacity(instances.len());
        for i in instances {
            if self.session_here(&i).await {
                here.push(i);
            }
        }
        here
    }
    /// Whether this replica may fire a schedule of `instance_id` that has been due since `due_since` (HA-D17): the current session is
    /// here, or none exists and the due time is at least `NO_SESSION_FIRE_DELAY` old on the database clock. The default is `true`.
    async fn may_fire_schedule(&self, instance_id: &str, due_since: chrono::DateTime<chrono::Utc>) -> bool {
        let _ = (instance_id, due_since);
        true
    }
    /// Whether the End of `turn_id` is stored in a durable row that outlives this process (the active-mode outbox row of an End that was
    /// `Buffered` because no session of this replica took it yet). Such an End needs no resume of its turn: it is delivered from the
    /// row. The default is `false`: an in-memory buffered End (single mode) dies with the process.
    async fn end_is_stored(&self, instance_id: &str, turn_id: &str) -> bool {
        let _ = (instance_id, turn_id);
        false
    }
    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()>;
    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()>;
    /// A typing indicator for `turn_id` (S4, D27/D28): `true` = running, `false` = ended. Live-only and gated by the adapter's
    /// declared `Features.presence`; the default does nothing so test sinks need no change.
    async fn send_presence(&self, turn_id: &str, typing: bool) -> anyhow::Result<()> {
        let _ = (turn_id, typing);
        Ok(())
    }
    /// The `Features` the adapter session of `turn_id` declared (its pinned session when live, else the instance's current
    /// session), or `None` when nothing is known (the default: a sink that does not model sessions declares nothing, so the turn
    /// resolves to today's behaviour). The turn resolves its effective reply mode and tool activity from it once, at its start.
    fn declared_features(&self, turn_id: &str) -> Option<kubeclaw_proto::channel::Features> {
        let _ = turn_id;
        None
    }
    /// One live-only `ToolActivityEvent` of `turn_id` (docs/specs/2026-11-27-v2-channel-output.md O10), never buffered or stored.
    /// `level` is the lowest tool activity level the event needs (`status`, or `detail` for an event carrying arguments or results);
    /// the sink delivers it only to a session whose declared level is at least that. The default does nothing.
    async fn send_tool_activity(&self, turn_id: &str, level: kubeclaw_store::ToolLevel, event: kubeclaw_proto::channel::ToolActivityEvent) {
        let _ = (turn_id, level, event);
    }
    /// One live-only `ThinkingDelta` frame of `turn_id` (docs/specs/2026-11-27-v2-thinking.md T7), never buffered or stored; the sink
    /// delivers it only to a session that itself declared thinking STREAM. Must not block the model stream. The default does nothing.
    async fn send_thinking(&self, turn_id: &str, frame: kubeclaw_proto::channel::ThinkingDelta) {
        let _ = (turn_id, frame);
    }
    /// HA R2: asks the sink to write the turn's fenced row `end` and the stored End in ONE transaction when it finishes the turn.
    /// `true` only for an `acks` instance that stores its Ends (the sink then also ends the row); the default `false` leaves the row end to
    /// the caller.
    fn stage_end(&self, turn_id: &str, fence: kubeclaw_store::fence::Fence, reason: kubeclaw_store::turn::EndReason) -> bool {
        let _ = (turn_id, fence, reason);
        false
    }
    /// Whether the sink refused the turn's End as fenced (a stale staged fence, or owner admission); read once.
    fn take_end_fenced(&self, turn_id: &str) -> bool {
        let _ = turn_id;
        false
    }
    /// Whether `instance_id`'s adapter declared `acks` (its Ends are stored, not only buffered). Default `false`: a sink that does not
    /// model sessions stores nothing.
    fn instance_acks(&self, instance_id: &str) -> bool {
        let _ = instance_id;
        false
    }
    /// Whether `instance_id`'s adapter declared `attachments`; asked by `kubeclaw/speak` before it spends (docs/specs/2026-12-03-v2-voice.md
    /// E10). Default `true`: a sink that does not model sessions delivers whatever it is given.
    /// `turn_id` pins the session whose features delivery uses.
    fn accepts_attachments(&self, turn_id: &str, instance_id: &str) -> bool {
        let _ = (turn_id, instance_id);
        true
    }
    /// [`Self::accepts_attachments`] where the adapter's session may be on another replica (active mode reads the instance's current
    /// session row). Default: the synchronous answer.
    async fn accepts_attachments_for(&self, turn_id: &str, instance_id: &str) -> bool {
        self.accepts_attachments(turn_id, instance_id)
    }
    /// [`Self::declared_features`], with the same active-mode reading.
    async fn declared_features_for(&self, turn_id: &str) -> Option<kubeclaw_proto::channel::Features> {
        self.declared_features(turn_id)
    }
    /// [`Self::presence_enabled`], with the same active-mode reading.
    async fn presence_enabled_for(&self, turn_id: &str) -> bool {
        self.presence_enabled(turn_id)
    }
    /// Would `send_presence` reach an adapter for this turn right now? Default `false`.
    fn presence_enabled(&self, turn_id: &str) -> bool {
        let _ = turn_id;
        false
    }
    /// Returns the `RouteOutcome` of routing the turn's terminal message --
    /// `Delivered` means a live channel connection actually received it;
    /// anything else (`Buffered`, `Deduped`, `UnknownInstance`) means it did
    /// not. Callers that care whether a result truly reached its channel
    /// (currently only `schedule::fire_one`) read this instead of inventing
    /// a second delivery-tracking mechanism.
    ///
    /// `rich` is gated by the sink (declared `Features`), not by the caller.
    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
        rich: OutboundRich,
    ) -> anyhow::Result<RouteOutcome>;
    /// The terminal message with an explicit error CODE. `send_end`'s
    /// `error: Option<String>` always renders the code `turn_error`; the turn-control
    /// refusals and cancellations need their own. The default keeps every other sink
    /// working (it drops the code); `RegistryOutboundSink` overrides it.
    async fn send_end_coded(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<RouteOutcome> {
        let _ = code;
        self.send_end(
            turn_id,
            "",
            Some(message.to_string()),
            OutboundRich::default(),
        )
        .await
    }
    /// `send_end_coded` plus the turn's typed tool failures (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.4). The default
    /// drops the failures and calls `send_end_coded`, so every sink that overrides only the old method keeps working;
    /// `RegistryOutboundSink` overrides this one.
    async fn send_end_coded_with_failures(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
        tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
    ) -> anyhow::Result<RouteOutcome> {
        let _ = tool_failures;
        self.send_end_coded(turn_id, code, message).await
    }
    /// A live-only one-shot reply on `fresh_turn_id` (Start + End), pinned to the session `running_turn_id` arrived on,
    /// while the running turn keeps its own bindings. Never stored, never resent. Only `Delivered` means it reached a
    /// session. The default fails closed (`Dropped`): a sink unaware of this cannot deliver an approval prompt.
    async fn send_ephemeral_reply(
        &self,
        running_turn_id: &str,
        fresh_turn_id: &str,
        conversation_ref: &str,
        text: &str,
    ) -> RouteOutcome {
        let _ = (running_turn_id, fresh_turn_id, conversation_ref, text);
        RouteOutcome::Dropped
    }
    /// Would `send_approval_request` reach a session that declared `Features.approvals` for this turn right now? Default `false`.
    fn approvals_enabled(&self, running_turn_id: &str) -> bool {
        let _ = running_turn_id;
        false
    }
    /// [`Self::approvals_enabled`] for the gate, which may have to ask the database (active mode: the current session of the instance can be
    /// held by another replica). The default is the synchronous answer, so test sinks need no change.
    async fn approvals_enabled_for(&self, running_turn_id: &str) -> bool {
        self.approvals_enabled(running_turn_id)
    }
    /// One `ApprovalRequest` frame (spec 4.4), live only, pinned to the session `running_turn_id` arrived on. Only `Delivered`
    /// means it reached a session; the default fails closed (`Dropped`). `fresh_turn_id` is the id the text prompt would have used.
    async fn send_approval_request(
        &self,
        running_turn_id: &str,
        fresh_turn_id: &str,
        msg: kubeclaw_proto::channel::ApprovalRequest,
    ) -> RouteOutcome {
        let _ = (running_turn_id, fresh_turn_id, msg);
        RouteOutcome::Dropped
    }
    /// One `ApprovalResolved` frame, live and best effort, only to a session that declared `Features.approvals`.
    async fn send_approval_resolved(&self, running_turn_id: &str, msg: kubeclaw_proto::channel::ApprovalResolved) {
        let _ = (running_turn_id, msg);
    }
}

/// What a turn hands the channel besides its text (spec §6.3, R5): the
/// attachments the turn produced (already stored and linked) and the links its
/// successful tool calls reported. `RegistryOutboundSink::send_end` gates both
/// by the channel's declared `Features`. `Default` = nothing extra, which is
/// what every error path passes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutboundRich {
    pub attachments: Vec<AttachmentRef>,
    pub consulted_links: Vec<kubeclaw_proto::channel::Link>,
    /// The turn's failed tool calls (`Features.tool_events`-gated by the sink); platform classification, not hook-judged content.
    pub tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
}

/// A successful turn's terminal content.
pub struct TurnOutput {
    pub text: String,
    pub rich: OutboundRich,
    /// The End of this turn already went out (a resumed turn whose previous process routed it before dying): the body ends the row
    /// without sending it again (spec 10.2 state 2, errata of 2026-12-01).
    pub routed: bool,
}

/// What the final (tool-free) model response of a covered turn hands to the reply phase.
struct CoveredFinal {
    /// The original final-iteration content blocks (text first), persisted verbatim on a Pass.
    full_content: serde_json::Value,
    measured: Option<i32>,
    /// The text the turn will deliver per its reply mode (docs/specs/2026-11-27-v2-channel-output.md O7): the whole turn's model text
    /// (all iterations) for `narrated`, the last call's for `final`, the generated summary for `summary`. The hook's `reply`.
    final_text: String,
    /// `summary` mode: the reviewed summary stored as the final row's `delivered_summary` on a Pass or DropRich (O8).
    summary: Option<String>,
    /// The turn's effective reply mode is `summary`: a Replaced verdict then stores its replacement as the `delivered_summary`.
    summary_mode: bool,
    rich: rich::TurnRichState,
    /// The row's `text` for an opted-in `on_turn_reply` (the `on_turn_pre` text rule).
    text: Option<String>,
}

/// Spec 4.3 steps 2-4: runs the reply guards, persists per the verdict in one transaction and builds the `TurnOutput`. `Pass`
/// restores every held row and keeps the rich output (`finish_turn`); `Replaced` / `Withheld` leave the earlier rows text-free,
/// store the delivered text as the final row and drop staged attachments and links; `DropRich` persists exactly as a `Pass` (nothing
/// staged is stored) and delivers the text without attachments or links (docs/specs/2026-11-10-v2-reply-guard-rich.md section 6).
/// Rows that opted in with `include_rich` are handed the turn's attachments and links, with the bytes of any finished task's output
/// file read once.
async fn finish_covered_turn(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    plan: &hooks::ReplyPlan,
    held_rows: &held::HeldRows,
    fin: CoveredFinal,
) -> anyhow::Result<TurnOutput> {
    let args = hooks::turn_reply_args(ctx.kind, &fin.final_text);
    let has_rich = fin.rich.has_output();
    let text = fin.text;
    let verdict = {
        // The view borrows the turn's rich state; it is dropped at the end of this block, before the state moves into `finish_turn`.
        let mut review =
            (has_rich && plan.wants_rich()).then(|| reply_rich::RichReview::from_state(&fin.rich));
        let mut unavailable: Option<String> = None;
        if let Some(r) = review.as_mut() {
            let budgets = plan.rich_budgets(&args, text.as_deref(), r);
            if let Err(e) =
                reply_rich::load_bound_bytes(&deps.pool, &ctx.channel_instance, r, &budgets).await
            {
                tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "loading a bound attachment for the reply guard failed; opted-in guards fail per their on_error");
                unavailable = Some("a bound attachment could not be read".to_string());
            }
        }
        let rich_input = match (review.as_ref(), unavailable) {
            (_, Some(why)) => hooks::ReplyRich::Unavailable(why),
            (Some(r), None) => hooks::ReplyRich::Review(r),
            (None, None) if has_rich => hooks::ReplyRich::Unreviewed,
            (None, None) => hooks::ReplyRich::NoRich,
        };
        hooks::run_turn_reply_hooks_rich(deps, ctx, plan, args, text, rich_input).await?
    };
    let mut drop_text: Option<String> = None;
    // O8: Pass / DropRich store the reviewed summary, Replaced the replacement (summary mode only), Withheld none.
    let delivered_summary = match &verdict {
        hooks::ReplyVerdict::Pass | hooks::ReplyVerdict::DropRich(_) => fin.summary.clone(),
        hooks::ReplyVerdict::Replaced(t) => fin.summary_mode.then(|| t.clone()).filter(|t| !t.is_empty()),
        hooks::ReplyVerdict::Withheld(_) => None,
    };
    let (restores, content, delivered) = match verdict {
        hooks::ReplyVerdict::Pass => (held_rows.rows().to_vec(), fin.full_content, None),
        hooks::ReplyVerdict::DropRich(by) => {
            drop_text = Some(hooks::reply_rich_dropped_text(&by));
            (held_rows.rows().to_vec(), fin.full_content, None)
        }
        hooks::ReplyVerdict::Replaced(t) | hooks::ReplyVerdict::Withheld(t) => (
            Vec::new(),
            serde_json::json!([{"type": "text", "text": t}]),
            Some(t),
        ),
    };
    let assistant_id = kubeclaw_store::conversation::finish_assistant_rows(
        &deps.pool,
        ctx.conversation,
        &restores,
        &content,
        fin.measured,
        delivered_summary.as_deref(),
        durable::fence_of(deps, &ctx.turn_id.0).as_ref(),
    )
    .await?;
    trail.record(assistant_id);
    match (delivered, drop_text) {
        (Some(text), _) => Ok(TurnOutput {
            routed: false,
            text,
            rich: OutboundRich::default(),
        }),
        // A drop: the model's own text goes out unchanged, or the fixed text when the reply was rich-only. Staged deliveries are never
        // stored and a bound task ref stays bound to the conversation; neither reaches the End.
        (None, Some(fixed)) => Ok(TurnOutput {
            routed: false,
            text: if fin.final_text.is_empty() { fixed } else { fin.final_text },
            rich: OutboundRich::default(),
        }),
        (None, None) => finish_turn(deps, ctx, assistant_id, fin.final_text, fin.rich).await,
    }
}

/// Spec §6.1: stores the turn's user-audience blobs under the channel instance
/// and links them to the final assistant message in ONE transaction, then
/// builds the `OutboundRich`. Called only on the successful path, so an error
/// or a dropped (cancelled) turn never reaches it and stores nothing. A store
/// failure is NOT a turn error: text + the not-shown note, no refs (spec §6.1).
async fn finish_turn(
    deps: &TurnDeps,
    ctx: &TurnContext,
    assistant_id: i64,
    final_text: String,
    state: rich::TurnRichState,
) -> anyhow::Result<TurnOutput> {
    let (blobs, links, bound) = state.into_parts();
    let names: HashMap<String, String> = blobs
        .iter()
        .filter_map(|b| Some((b.sha256.clone(), b.name.clone()?)))
        .collect();
    let new: Vec<kubeclaw_store::attachment::NewOutboundBlob<'_>> = blobs
        .iter()
        .map(|b| kubeclaw_store::attachment::NewOutboundBlob {
            sha256: &b.sha256,
            mime: &b.mime,
            bytes: &b.bytes,
        })
        .collect();
    let consulted_links: Vec<kubeclaw_proto::channel::Link> = links
        .into_iter()
        .map(|l| kubeclaw_proto::channel::Link {
            uri: l.uri,
            title: l.title,
        })
        .collect();
    let stored = kubeclaw_store::attachment::store_outbound_attachments(
        &deps.pool,
        &ctx.channel_instance,
        assistant_id,
        &new,
        durable::fence_of(deps, &ctx.turn_id.0).as_ref(),
    )
    .await;
    if let Err(e) = &stored {
        tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "storing outbound attachments failed; delivering text with the undeliverable note");
    }
    Ok(turn_output_after_store(
        stored,
        final_text,
        bound,
        consulted_links,
        &names,
        new.len(),
    ))
}

/// The turn's output once the store call for its deliveries has answered (spec 4.7 item 6). Success: the BOUND refs (by reference
/// to blobs already bound to the conversation, such as a task's output) come FIRST, then the stored deliveries. Failure: the
/// assistant message is already persisted, so an error end would contradict history: the text goes out with the fixed note
/// appended HERE (the sink sees no attachments and never doubles it) and no delivery refs, but the bound refs hold no bytes and
/// need no store call, so they are kept. Links are still delivered per features.
fn turn_output_after_store(
    stored: anyhow::Result<Vec<kubeclaw_store::attachment::BlobRow>>,
    final_text: String,
    bound: Vec<AttachmentRef>,
    consulted_links: Vec<kubeclaw_proto::channel::Link>,
    names: &HashMap<String, String>,
    delivery_count: usize,
) -> TurnOutput {
    match stored {
        Err(_) => {
            let note = rich::attachments_undeliverable_note(delivery_count);
            let text = if final_text.is_empty() {
                note
            } else {
                format!("{final_text}\n\n{note}")
            };
            TurnOutput {
                routed: false,
                text,
                rich: OutboundRich {
                    attachments: bound,
                    consulted_links,
                    ..Default::default()
                },
            }
        }
        Ok(rows) => TurnOutput {
            routed: false,
            text: final_text,
            rich: OutboundRich {
                attachments: bound
                    .into_iter()
                    .chain(rows.iter().map(|r| AttachmentRef {
                        uri: format!("blob:sha256:{}", r.sha256),
                        name: names.get(&r.sha256).cloned().unwrap_or_default(),
                        mime: r.mime.clone(),
                        size: r.size as u64,
                        sha256: r.sha256.clone(),
                    }))
                    .collect(),
                consulted_links,
                ..Default::default()
            },
        },
    }
}

/// The `kubeclaw_attachment` reference block stored in a user message. The name is
/// per-message (never on the content-addressed blob) and absent when there is none.
pub(crate) fn attachment_block(
    blob: &kubeclaw_store::attachment::BlobRow,
    name: Option<&str>,
) -> serde_json::Value {
    let mut block = serde_json::json!({
        "type": "kubeclaw_attachment", "sha256": blob.sha256, "mime": blob.mime, "size": blob.size,
    });
    if let Some(n) = name {
        block["name"] = serde_json::json!(n);
    }
    block
}

/// Sanitised wire names keyed by sha256; the first name for a repeated sha wins (as outbound `add_delivery`).
pub(crate) fn inbound_names(attachments: &[AttachmentRef]) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for a in attachments {
        let Some(sha) = a.uri.strip_prefix("blob:sha256:") else {
            continue;
        };
        if let Some(n) = rich::sanitise_attachment_name(&a.name) {
            names.entry(sha.to_string()).or_insert(n);
        }
    }
    names
}

pub struct TurnDeps {
    pub pool: sqlx::PgPool,
    /// G5c: the in-flight set and the background knobs; shared with the reconciler.
    pub background: Arc<crate::task::background::BackgroundJobs>,
    pub policy: Arc<dyn PolicyEngine + Send + Sync>,
    pub llm: Arc<dyn LlmProvider>,
    pub jobs: Arc<dyn JobRunner>,
    pub outbound: Arc<dyn OutboundSink>,
    /// Coordinator built-ins (e.g. `kubeclaw/schedule_turn`, registered by
    /// Task 7). Empty is valid -- a coordinator with no built-ins wired in
    /// still runs a plain tool-calling turn.
    pub builtins: Vec<Arc<dyn BuiltinTool>>,
    /// The coordinator's only client for capability (MCP) servers -- sibling
    /// to `jobs` and `llm` above. Always present; whether capability tools
    /// are ever actually listed is gated by `keyring`, not by this.
    pub capabilities: Arc<dyn CapabilityClient>,
    /// `None` means this coordinator cannot mint an identity token, so
    /// capability tools are never listed or called -- a coordinator that
    /// cannot prove who it's calling on behalf of must not call a
    /// capability anonymously (M2b Task 4 binding constraint).
    pub keyring: Option<KeyRing>,
    /// TTL stamped on every identity token minted for a capability call.
    pub capability_token_ttl: std::time::Duration,
    /// The full-token byte budget (`KUBECLAW_IDENTITY_TOKEN_MAX_BYTES`, spec §3.4)
    /// every claim-carrying identity mint is checked against.
    pub identity_token_max_bytes: usize,
    /// The live-turn set (spec §4.7): `run_turn` registers its turn here for
    /// its whole duration, through `on_turn_post`; the workload gateway
    /// (shares this same `Arc`) honours a turn delegation only while live.
    pub live_turns: Arc<live::LiveTurns>,
    /// Per-conversation turn ordering, cancellation and the deadline
    /// (docs/specs/2026-10-05-v2-turn-control.md). Shared with the channel service, the
    /// scheduler and the admin surface (one registry per process).
    pub turn_control: Arc<control::TurnControl>,
    pub model: String,
    /// `KUBECLAW_DEFAULT_SYSTEM_PROMPT`: sent as `system` on instances with no prompt of their own.
    pub default_system_prompt: Option<String>,
    /// The context window (in tokens) this turn's prompts are sized
    /// against (spec §7/§8). Replaces the old fixed `history_cap`: instead
    /// of erroring once history grows past a hard row count, the turn loop
    /// now compacts older history into a persisted summary whenever the
    /// estimated prompt size crosses `context::threshold(context_window_tokens)`,
    /// so a long-running conversation never has to fail merely because it
    /// is long. `context::parse_context_window` is the only validator --
    /// refuses anything below `context::MIN_CONTEXT_WINDOW_TOKENS` -- so by
    /// the time a `TurnDeps` exists this is already known-sane.
    pub context_window_tokens: u32,
    /// `KUBECLAW_MAX_OUTPUT_TOKENS` (`context::parse_max_output_tokens`): the `max_tokens` of every turn model call. The summary call
    /// (`context::SUMMARY_MAX_TOKENS`) and gateway callers are separate.
    pub max_output_tokens: u32,
    /// `KUBECLAW_THINKING_BUDGET_TOKENS` (`context::parse_thinking_budget`): `Some` asks the model to think on the main loop's calls
    /// (docs/specs/2026-11-27-v2-thinking.md T1). Compaction and the reply summary never think; subagent run loops inherit it unless their
    /// profile sets `thinking_budget_tokens` (docs/specs/2026-11-27-v2-subagent-thinking.md).
    pub thinking_budget: Option<u32>,
    /// `KUBECLAW_LARGE_ATTACHMENT_MAX_BYTES` (`blob::parse_large_attachment_max_bytes`): 5 MiB when the large tier is off. The channel
    /// service advertises it as `Registered.limits.max_attachment_bytes`; the blob server holds the same value.
    pub large_attachment_max_bytes: usize,
    /// C17: the current inbound message's attachments per live turn, registered before the first hook and removed when the turn ends.
    /// The SAME `Arc` as the gateway's (`GatewayState::with_pending_attachments`), like `live_turns`.
    pub pending_attachments: Arc<live::PendingAttachments>,
    /// The verifier for `Inbound.signed_payload` when it carries an OIDC ID
    /// token (spec §2/§5, M2c Task 6). `None` when this deployment has no
    /// OIDC IdP configured (`CoordinatorConfig::oidc_issuer` etc. unset) --
    /// a channel whose manifest demands verified identity is refused in
    /// that case, and a `signed_payload` presented with no verifier
    /// configured is treated as unverifiable, never as absent.
    pub oidc: Option<Arc<crate::auth::OidcVerifier>>,
    /// `KUBECLAW_ADMIN_OIDC_AUDIENCE`, when set. A per-instance `oidc` override carrying this audience would make
    /// a channel ID token a valid admin login, so `oidc_verifier_for_instance` fails closed on one (the PUT refuses
    /// it too; this catches a row written before the admin audience was configured).
    pub admin_oidc_audience: Option<String>,
    /// The normalised install channel OIDC issuer and admin login issuer (`crate::oidc_issuer::reserved_issuers`).
    /// A per-instance override naming one of them is refused; empty when neither is configured.
    pub reserved_oidc_issuers: Vec<String>,
    /// The verifier for `Inbound.signed_payload` when it carries a Matrix
    /// event_id (spec §4, M2d Task 4). `None` when this deployment has no
    /// `KUBECLAW_BROKER_MATRIX_VERIFY_URL` configured -- a channel whose
    /// manifest declares `matrix_event` verification is refused in that
    /// case, the same fail-closed rule `oidc: None` already enforces for
    /// `oidc_jwt` channels.
    pub matrix: Option<Arc<MatrixVerifier>>,
    /// The verifier for `signed_webhook` channels (risk 97 gap-closure).
    /// `None` when `KUBECLAW_BROKER_VERIFY_BASE_URL` is unset -- a channel
    /// whose manifest declares `signed_webhook` is refused in that case,
    /// the same fail-closed rule `oidc`/`matrix: None` already enforce.
    pub signed_webhook: Option<Arc<crate::auth::SignedWebhookVerifier>>,
    /// G6c: the capability health handle (circuit breaker + opportunistic signals). `CapabilityHealth::disabled()` in
    /// tests and wherever no prober runs; the coordinator binary wires the live one (loaded from the table at startup).
    pub health: crate::capability::health::CapabilityHealth,
    /// Spec 5.1: the static catalog, the boundary policy and the broker origin that service resolution needs. `Default` (empty
    /// catalog, no policy, no origin) in tests that use no services: every service-bearing dispatch then fails closed.
    pub services: Arc<crate::secrets::resolve::ServiceContext>,
    /// The model prices usage is costed with (`KUBECLAW_MODEL_PRICES`). `Default` (no prices) in tests that do not cost usage.
    pub usage: Arc<crate::usage::UsageSettings>,
    /// `KUBECLAW_EGRESS_TAG_GRACE_MS`: how long a failed egress-declaring tool call waits for broker events before it is tagged (`egress_tag`).
    /// Zero (the `Default`) in tests that do not exercise the tag.
    pub egress_tag_grace: std::time::Duration,
}

/// C13: whether a stored blob is inline-size. Large is a property of the ROW (`size > MAX_ATTACHMENT_BYTES`), not of the current setting:
/// a blob stored while the large tier was on stays large if the tier is switched off.
pub(crate) fn is_inline(b: &kubeclaw_store::attachment::BlobRow) -> bool {
    b.size <= crate::blob::MAX_ATTACHMENT_BYTES as i64
}

/// G5a follow-up (spec 4.1): the documents this turn sends to the model natively, as indices into `owned`. A document some
/// capability that RECEIVED it answered with non-blank text (`hooks::document_covered`) stays text; otherwise the provider
/// must read its type (`supports`) or the whole message is refused. In index order, so the first unreadable one decides.
fn native_document_indices(
    owned: &[kubeclaw_store::attachment::BlobRow],
    records: &[hooks::HookRecord],
    supports: impl Fn(&str) -> bool,
) -> Result<Vec<usize>, DocumentExtractionUnavailable> {
    let mut native = Vec::new();
    for (index, b) in owned.iter().enumerate() {
        if crate::blob::attachment_kind(&b.mime) != Some(crate::blob::AttachmentKind::Document) {
            continue;
        }
        if !is_inline(b) {
            continue; // a large document is never native
        }
        if hooks::document_covered(records, index) {
            continue;
        }
        if !supports(&b.mime) {
            return Err(DocumentExtractionUnavailable);
        }
        native.push(index);
    }
    Ok(native)
}

/// A9: one MCP content block per attachment (image, audio or document), each paired with its MIME so `on_attachment` can filter per capability and
/// wrap the survivors under an `"attachments"` key (a JSON-RPC `arguments` object, matching `on_turn_pre`'s own `{}`
/// convention -- never a bare array). Pure: both inputs are already fully resolved by the caller.
fn attachment_descriptors(
    owned: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
    names: &HashMap<String, String>,
) -> anyhow::Result<Vec<hooks::AttachmentDescriptor>> {
    let mut out = Vec::with_capacity(owned.len());
    // `index` is the position in the inbound's own list (`owned` is 1:1 with it), so it stays stable however a
    // capability's MIME filter later narrows what it receives.
    for (index, b) in owned.iter().enumerate() {
        let Some(kind) = crate::blob::attachment_kind(&b.mime) else {
            tracing::warn!(index, mime = %b.mime, "attachment MIME has no kind (legacy row); not sent to hooks");
            continue;
        };
        let large = !is_inline(b);
        let mut block = if large {
            serde_json::json!({
                "type": kind.hook_type(),
                "handle": kubeclaw_store::attachment_handle::handle_for(&b.sha256),
                "mimeType": b.mime,
                "index": index,
                "sha256": b.sha256,
                "size": b.size,
            })
        } else {
            let data = resolved.get(&b.sha256).ok_or_else(|| {
                anyhow::anyhow!(
                    "attachment sha256={} (index {index}) missing from the resolved set",
                    b.sha256
                )
            })?;
            serde_json::json!({
                "type": kind.hook_type(),
                "data": data,
                "mimeType": b.mime,
                "index": index,
                "sha256": b.sha256,
                "size": b.size,
            })
        };
        if let Some(n) = names.get(&b.sha256) {
            block["name"] = serde_json::json!(n);
        }
        out.push(hooks::AttachmentDescriptor {
            mime: b.mime.clone(),
            block,
            large,
        });
    }
    Ok(out)
}

/// (fix round 2) Converts `err` -- `append_user_message_with_attachments`'s
/// `Result::Err`, unmodified -- into `AttachmentGone` when its chain
/// carries `kubeclaw_store::attachment::BlobGone` (the referenced blob was
/// swept or never uploaded between the ownership check and the bind);
/// every other error passes through untouched. Pure and synchronous, no
/// logging -- factored out of the call site's `.map_err` closure
/// specifically so this conversion is directly unit-testable without
/// forcing the real database race that produces `BlobGone` in production
/// (`bind_attachments`'s own doc comment: a concurrent `sweep_orphaned_blobs`
/// between the ownership check and the bind).
fn map_attachment_append_error(err: anyhow::Error) -> anyhow::Error {
    match err.downcast_ref::<kubeclaw_store::attachment::BlobGone>() {
        Some(_) => AttachmentGone.into(),
        None => err,
    }
}

/// A Job's `Ok` value is MCP-wrapped when it is not already MCP-shaped
/// (`rich::wrap_non_mcp`), so the model never sees `null`; errors and timeouts
/// are built MCP-shaped here.
pub(crate) fn job_result_to_content(result: JobResult) -> serde_json::Value {
    match result {
        JobResult::Ok(v) => rich::wrap_non_mcp(v),
        JobResult::Error {
            exit_code,
            stderr_tail,
        } => serde_json::json!({
            "content": [{"type": "text", "text": format!("tool exited {exit_code}: {stderr_tail}")}],
            "isError": true,
        }),
        JobResult::Timeout => serde_json::json!({
            "content": [{"type": "text", "text": "tool timed out"}],
            "isError": true,
        }),
    }
}

/// Builds one Anthropic `tool_result` block. `text` is the already-normalised
/// model-visible string (`rich::normalize_tool_content`) -- the history row
/// stores exactly this string, so it contains image PLACEHOLDERS, never image
/// bytes (spec §5.2).
pub(crate) fn tool_result_block(
    tool_use_id: &str,
    text: &str,
    is_error: bool,
) -> serde_json::Value {
    serde_json::json!({
        "type": "tool_result",
        "tool_use_id": tool_use_id,
        "content": text,
        "is_error": is_error,
    })
}

/// The fixed, generic text put in a synthetic `tool_result` when a tool
/// call's batch leaves an id unanswered -- either `execute_call`
/// erroring mid-batch, or a real result's own persist subsequently failing
/// (see the tool loop in `run_turn_body` below) -- never the triggering
/// error's own text: an internal failure (quota DB, authorization, a
/// capability client, a DB write) must not reach the
/// model, same rule `TURN_ERROR_MESSAGE` already enforces for the channel.
/// `pub` so tests can assert against this exact string rather than
/// duplicating the literal (mirrors `TURN_ERROR_MESSAGE`'s own doc comment).
pub const TOOL_CALL_FAILED_MESSAGE: &str = "tool call failed before completing";

/// The synthetic result of a sibling that WAS dispatched when another call of its batch failed (docs/specs/2026-11-08-v2-parallel-tool-calls.md
/// 8.2): in flight, or finished but not yet persisted. Unlike `TOOL_CALL_FAILED_MESSAGE` it does not claim the call never ran.
pub const TOOL_CALL_BATCH_INTERRUPTED_MESSAGE: &str =
    "tool call interrupted before its result was recorded (another call in the batch failed)";

/// Persists a synthetic `isError` `tool_result` for every id in
/// `remaining` -- a suffix of the current batch's `tool_calls` -- pushing
/// each onto `ctxw.messages` on success exactly like the real-result
/// success path in `run_turn_body`'s tool loop does. The single place
/// BOTH of that loop's failure arms funnel through (follow-up #18 and its
/// addendum): `admit_call` or `execute_call` erroring outright, where none of
/// `remaining` has a real result yet, and a real result's own persist
/// failing, where `remaining` still includes that same id -- its real
/// result never made it into the database, so it needs a synthetic row
/// exactly like everything after it. A failed synthetic persist is logged,
/// not propagated: the caller is already mid-failure and this cleanup
/// attempt must not mask (or panic on top of) the original error.
async fn persist_synthetic_error_results(
    deps: &TurnDeps,
    transcript: Transcript<'_>,
    ctxw: &mut LoadedContext,
    remaining: &[ModelCall],
    interrupted: &std::collections::HashSet<String>,
) {
    for ModelCall { id: rem_id, .. } in remaining {
        let text = if interrupted.contains(rem_id) { TOOL_CALL_BATCH_INTERRUPTED_MESSAGE } else { TOOL_CALL_FAILED_MESSAGE };
        let synthetic_content = serde_json::json!([tool_result_block(rem_id, text, true)]);
        match transcript.append(deps, "tool", &synthetic_content, None).await {
            Ok(row_id) => ctxw.messages.push(StoredMessage {
                id: row_id,
                role: StoreRole::Tool,
                content: synthetic_content,
                prompt_tokens: None,
                sender_principal_id: None,
                sender_username: None,
                sender_native_identity: None,
            }),
            Err(persist_err) => {
                tracing::error!(
                    error = ?persist_err,
                    tool_use_id = %rem_id,
                    "failed to persist synthetic tool_result after a tool call failure"
                );
            }
        }
    }
}

fn error_result(text: &str) -> serde_json::Value {
    serde_json::json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// Counts one in-run approval in `kubeclaw_agent_run_approvals_total` when the gate returns or is dropped. `None` run: counts nothing
/// (a turn's own approvals are not run approvals).
pub(crate) struct RunApprovalMetric {
    label: Option<(String, &'static str)>,
    outcome: std::sync::Mutex<&'static str>,
}

impl RunApprovalMetric {
    pub(crate) fn new(run: Option<RunGate<'_>>) -> Self {
        RunApprovalMetric { label: run.map(|g| (g.profile.to_string(), g.mode)), outcome: std::sync::Mutex::new("cancelled") }
    }
    /// Counts nothing when dropped (a park, or a call that was not run: neither is an approval outcome).
    fn disarm(&mut self) {
        self.label = None;
    }
    pub(crate) fn set(&self, outcome: &'static str) {
        *self.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = outcome;
    }
}

impl Drop for RunApprovalMetric {
    fn drop(&mut self) {
        if let Some((profile, mode)) = &self.label {
            agent::run_metrics::record_approval(profile, mode, *self.outcome.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
        }
    }
}

/// The row of a foreground approval, from the view the registry entry holds; `required` is the call's recorded `invoke` resources (O3).
fn foreground_row(
    ctx: &PromptSubject<'_>,
    view: &approval::ApprovalView,
    expires_at: chrono::DateTime<chrono::Utc>,
    required: Option<Vec<String>>,
    code: &str,
    owner: &control::Owner,
) -> kubeclaw_store::approval_request::NewApproval {
    kubeclaw_store::approval_request::NewApproval {
        id: view.id,
        principal: ctx.principal.0,
        turn_id: ctx.turn_id.to_string(),
        channel_instance: ctx.channel_instance.to_string(),
        conversation_ref: ctx.conversation_ref.to_string(),
        tool: view.tool.clone(),
        source: view.source.clone(),
        reasons: view.reasons.clone(),
        rewritten_by: view.rewritten_by.clone(),
        arguments_sha256: view.arguments_sha256.clone(),
        rationale: view.rationale.clone(),
        expires_at,
        required_resources: required,
        // The code is stored hashed while the request is pending, so any replica can decide `/approve CODE` (cleared on every path out
        // of `pending`); an anonymous owner's native identity is stored so another unlinked user of the conversation cannot match it.
        channel_code_hash: Some(approval::code_hash(code)),
        owner_subject: owner.parts().1.map(str::to_string),
    }
}

/// Spec 4.1: holds a gated call until the turn's owner answers `/approve` or `/deny`. `Proceed`, `Refused` (the
/// model-visible refusal) or, for a background run's call, `Parked`. Fail closed throughout. Cancel and deadline drop this future, and with it the registry guard.
/// The arguments and the code are never logged or audited.
#[allow(clippy::too_many_arguments)]
async fn approval_gate(
    deps: &TurnDeps,
    ctx: &TurnContext,
    name: &str,
    // The canonical string the gate digests and shows: `approval::canonical_args(arguments)` for a wrapper tool, the composite
    // `exec_template::gate_canonical` string for a command-template tool (docs/specs/2026-11-26-v2-exec-templates.md E13).
    canon: String,
    tool_use_id: &str,
    approvals: &approval::TurnApprovals,
    rewritten_by: Option<&str>,
    asked_by: &[hooks::AskedGuard],
    statically_gated: bool,
    source: &ToolSource,
    profile_requires_approval: bool,
    // The model's sanitized stated reason (UNTRUSTED, display and audit only). It is not part of `canon`, the digest, the
    // size ceiling or the `ApprovalKey`, and no decision reads it.
    rationale: Option<&str>,
    // The admitted profile's name for an Agent call (from the AgentAdmission, never the raw arguments).
    agent_profile: Option<&str>,
    // The admission's attachments (already sanitised); listed in the approval source (spec A11).
    agent_attachments: Option<&[kubeclaw_store::agent_run::RunAttachment]>,
    // `Some` for a subagent run's call: the disposition, the run's deadline and its label. `None`: a turn's own call.
    run: Option<RunGate<'_>>,
    // The batch's park cell; `Some` only for a background run's calls.
    parked: Option<&std::sync::Mutex<Option<ParkedCall>>>,
) -> GateOutcome {
    use approval::Refusal;
    // An in-run approval is counted once, by how it ended. The default is `cancelled`: dropping this future (the run's deadline, a
    // parent cancel) at any await point below is that outcome; every return path that knows better sets it first.
    let mut metric = RunApprovalMetric::new(run);
    // A builtin's canonical string is its canonical arguments: a reason may carry a digest of part of them (`kubeclaw/link_device`).
    let arguments: serde_json::Value = if matches!(source, ToolSource::Builtin(_)) { serde_json::from_str(&canon).unwrap_or_default() } else { serde_json::Value::Null };
    let arguments = &arguments;
    // The resume step (`pre_approval` is `Some`) acts on a request whose outcome was counted when it was decided, or at its expiry or cancel
    // (the decision's own transaction path): this gate counts nothing for it, so no later refusal counts the same call a second time.
    if run.is_some_and(|g| g.pre_approval.is_some()) {
        metric.disarm();
    }
    // Spec 4.2: a statically gated tool keeps one decision per tool; an ask-only call is decided per exact arguments.
    // A sandbox call is keyed per call, whatever gates it (docs/specs/2026-11-26-v2-sandbox-exec.md): a denied command must not suppress the
    // prompt of the next one. `ApprovalKey::stored` reads the `sandbox_approval` reason the same way.
    let key = approval::ApprovalKey::of_call(source, statically_gated, name, &canon, arguments);
    // Refusals before a row exists carry a text-path audit row; their `via` is the channel's.
    let via = approval::Surface::Channel.via(&ctx.channel_instance);
    let audit = |reason: &'static str| {
        let (pool, via) = (&deps.pool, &via);
        async move {
            kubeclaw_store::audit::insert_approval_audit(
                pool,
                ctx.principal.0,
                name,
                reason,
                Some(&ctx.turn_id.0),
                via,
                rationale,
                ctx.agent_run(),
            )
            .await
        }
    };
    // The one per-decision log line (turn id, tool, reason only).
    let log_refusal = |reason: &'static str| {
        tracing::info!(turn_id = %ctx.turn_id.0, tool = %name, reason, "tool approval refused");
    };
    // Best-effort audit row plus the log line, for refusals that never had a row.
    let note_refusal = |reason: &'static str| async move {
        if let Err(e) = audit(reason).await {
            tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, tool = %name, "recording an approval refusal failed");
        }
        log_refusal(reason);
    };
    let key = &key;
    // A refusal of an approval that has a row: the row task already wrote its audit row in the resolution transaction.
    let refuse_resolved = |r: Refusal| {
        log_refusal(r.reason());
        approvals.record(key, r);
        GateOutcome::Refused(failure::from_approval_refusal(r), error_result(approval_refusal_text(source, r.text())))
    };
    let metric_ref = &metric;
    let refuse = |r: Refusal| async move {
        metric_ref.set("refused");
        if let Err(e) = audit(r.reason()).await {
            tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, tool = %name, "recording an approval refusal failed");
        }
        refuse_resolved(r)
    };

    // P10, P16, C7: an approved parked call is let through only if everything the approval was bound to is unchanged: the tool, the digest of
    // the arguments as they are NOW (after the current guards), the reasons it needs approval and the guard that rewrote it. Anything
    // else falls through to the disposition (a new park, counted against the cap) as a call that was never approved.
    let pre_approved = run.and_then(|g| g.pre_approval).is_some_and(|pre| {
        let asked_now: Vec<(&str, Option<&str>)> = asked_by.iter().map(|a| (a.capability.as_str(), a.reason.as_deref())).collect();
        let reasons_now = approval::approval_reasons(source, profile_requires_approval, &asked_now, arguments);
        pre.matches(name, &approval::arguments_sha256(&canon), &reasons_now, rewritten_by)
    });
    // An approved call is not refused from the execution's memory either: its owner decided that exact call, so a denial recorded for the
    // same key (a sibling run's, loaded at the start of this execution) does not apply to it (spec C7). Any other call is refused as before.
    if let Some(text) = approvals.recorded(key).filter(|_| !pre_approved) {
        metric.set("refused");
        note_refusal("repeat_declined").await;
        return GateOutcome::Refused(failure::FailureCode::ApprovalDeclined, error_result(approval_refusal_text(source, text)));
    }
    // A run's call waits only with a user present (`Wait`) and parks only in a background run (`Park`). A turn's own call, and a
    // context of kind `AgentRun` that no run drives, keep the `Inbound` check. A foreground `Refuse` is the `NoUser` refusal, decided
    // before the size check as always; the background refusals are decided after it, like the gate decision they replace.
    let disposition = match &run {
        Some(g) => g.disposition,
        None if ctx.kind == TurnKind::Inbound => Disposition::Wait,
        None => Disposition::Refuse,
    };
    let refusal = run.map_or(Refusal::NoUser, |g| g.refusal);
    if disposition == Disposition::Refuse && refusal == Refusal::NoUser {
        return refuse(Refusal::NoUser).await;
    }
    if canon.len() > deps.turn_control.approval_max_args_bytes() {
        return refuse(Refusal::ArgsTooLarge).await;
    }
    if pre_approved {
        metric.disarm(); // the decision was counted when it was made
        tracing::info!(turn_id = %ctx.turn_id.0, tool = %name, reason = "approved", "parked tool approval consumed");
        return GateOutcome::Proceed;
    }
    if disposition == Disposition::Refuse {
        return refuse(refusal).await;
    }
    if disposition == Disposition::Park {
        // Nothing registers, prompts or waits. The call is stored in the batch's cell (compare-and-set) for `drive` to park.
        let Some(cell) = parked else {
            return refuse(Refusal::CannotWait).await; // fail closed: a park without a cell
        };
        if let Some(refusal) = capability_precheck(deps, run, name, key).await {
            return refuse(refusal).await;
        }
        let asked: Vec<(&str, Option<&str>)> = asked_by.iter().map(|a| (a.capability.as_str(), a.reason.as_deref())).collect();
        let request = kubeclaw_store::approval_request::NewParkedApproval {
            id: uuid::Uuid::new_v4(),
            principal: ctx.principal.0,
            turn_id: ctx.turn_id.0.clone(),
            channel_instance: ctx.channel_instance.clone(),
            conversation_ref: ctx.conversation_ref.clone(),
            tool: name.to_string(),
            source: approval::approval_source(source, agent_profile, agent_attachments),
            reasons: approval::approval_reasons(source, profile_requires_approval, &asked, arguments),
            rewritten_by: rewritten_by.map(str::to_string),
            arguments_sha256: approval::arguments_sha256(&canon),
            rationale: rationale.map(str::to_string),
            // Set by the park transaction's caller (now + the approval seconds); the store clamps it to the task deadline.
            expires_at: chrono::Utc::now(),
            required_resources: required::required_resources(source, name, agent_profile, agent_attachments.is_some_and(|a| !a.is_empty())),
            channel_code_hash: None,
            owner_subject: None,
        };
        // Neither a park nor a loser is an outcome of an approval: nothing is counted here (`refused` was counted above, if at all).
        metric.disarm();
        if !claim_park(cell, ParkedCall { request, tool_use_id: tool_use_id.to_string(), canonical_args: canon }) {
            return GateOutcome::Refused(failure::FailureCode::ApprovalDeclined, error_result(NOT_RUN_WAITING_TEXT));
        }
        return GateOutcome::Parked;
    }
    let asked: Vec<(&str, Option<&str>)> = asked_by.iter().map(|a| (a.capability.as_str(), a.reason.as_deref())).collect();
    let input = PromptInput {
        name,
        canon: &canon,
        key,
        source: approval::approval_source(source, agent_profile, agent_attachments),
        reasons: approval::approval_reasons(source, profile_requires_approval, &asked, arguments),
        asked: &asked,
        rewritten_by,
        rationale,
        // O3: every resource this call needs, recorded on the registry entry and the row (never on the view, which clients see).
        required: required::required_resources(source, name, agent_profile, agent_attachments.is_some_and(|a| !a.is_empty())),
        timeout_cap: None,
        run,
        approvals,
        metric: &metric,
        origin: None,
        trace: None,
    };
    prompt_and_wait(deps, &PromptSubject::of(ctx), input).await
}

/// Spec 5.3: for a capability-started run, the live sibling-denial and prompt-limit check before the call is stored for the park.
/// `None` when the park may go ahead (or the run is not a capability run); a store error is `CannotWait`.
async fn capability_precheck(deps: &TurnDeps, run: Option<RunGate<'_>>, name: &str, key: &approval::ApprovalKey) -> Option<approval::Refusal> {
    let cap = run.and_then(|g| g.capability)?;
    capability_park::precheck(&deps.pool, &cap, name, key).await.err()
}

/// Who a prompt is for: the turn's owner and the conversation the prompt is delivered to. Built from a turn's context
/// (`PromptSubject::of`) or from the `ApprovalContext` a live turn registered (`ApprovalContext::subject`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct PromptSubject<'a> {
    pub principal: PrincipalId,
    pub turn_id: &'a str,
    pub channel_instance: &'a str,
    pub conversation_ref: &'a str,
    pub native_identity: Option<&'a str>,
    /// The subagent run the call belongs to (lineage on the audit rows and the request's label); `None` for a turn's own call.
    pub agent_run: Option<uuid::Uuid>,
}

impl<'a> PromptSubject<'a> {
    fn of(ctx: &'a TurnContext) -> Self {
        PromptSubject {
            principal: ctx.principal,
            turn_id: &ctx.turn_id.0,
            channel_instance: &ctx.channel_instance,
            conversation_ref: &ctx.conversation_ref,
            native_identity: ctx.native_identity.as_deref(),
            agent_run: ctx.agent_run(),
        }
    }
}

/// C7: what a nested call of this turn needs to prompt the turn's user: `Some` only with a user present and outside an agent run (a run's
/// approvals route to the root turn's gate through the run's own sink, so a nested call from inside one stays refused).
pub(crate) fn approval_context_of(ctx: &TurnContext) -> Option<live::ApprovalContext> {
    (agent::user_present(ctx) && ctx.agent_run().is_none()).then(|| live::ApprovalContext {
        principal: ctx.principal,
        channel_instance: ctx.channel_instance.clone(),
        conversation_ref: ctx.conversation_ref.clone(),
        native_identity: ctx.native_identity.clone(),
    })
}

impl live::ApprovalContext {
    /// The subject of a prompt for the turn this context was registered for. A registered context never belongs to an agent run.
    pub(crate) fn subject<'a>(&'a self, turn_id: &'a str) -> PromptSubject<'a> {
        PromptSubject {
            principal: self.principal,
            turn_id,
            channel_instance: &self.channel_instance,
            conversation_ref: &self.conversation_ref,
            native_identity: self.native_identity.as_deref(),
            agent_run: None,
        }
    }
}

/// The latest end of a prompt's wait, for a caller bounded by something other than the approval timeout (C7-3: the delegation token).
/// Measured after the per-turn approval lock is held: less than `min_wait` left (or nothing) refuses `cannot_wait` without prompting.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TimeoutCap {
    pub latest_end: tokio::time::Instant,
    pub min_wait: std::time::Duration,
}

/// What `prompt_and_wait` asks about: the call and how it is shown, keyed and recorded.
pub(crate) struct PromptInput<'a> {
    pub name: &'a str,
    /// The canonical string the gate digests and shows.
    pub canon: &'a str,
    /// The key under which a decline is remembered in `approvals` (and read from it after the lock).
    pub key: &'a approval::ApprovalKey,
    /// The row's and the view's `source` (`approval::approval_source`, or the gateway's).
    pub source: serde_json::Value,
    /// The row's and the view's `reasons` (`approval::approval_reasons`).
    pub reasons: serde_json::Value,
    /// The guards that asked, `(capability, reason)`, for the text prompt.
    pub asked: &'a [(&'a str, Option<&'a str>)],
    pub rewritten_by: Option<&'a str>,
    /// UNTRUSTED display and audit text only.
    pub rationale: Option<&'a str>,
    /// The call's recorded `invoke` resources (O3).
    pub required: Option<Vec<String>>,
    pub timeout_cap: Option<TimeoutCap>,
    /// `Some` for a subagent run's call: its deadline and label.
    pub run: Option<RunGate<'a>>,
    /// Where a decline is remembered for the rest of the turn. A caller that must not share the turn's memory passes a fresh one.
    pub approvals: &'a approval::TurnApprovals,
    /// How the approval is counted; `RunApprovalMetric::new(None)` counts nothing.
    pub metric: &'a RunApprovalMetric,
    /// A nested gateway call's caller (`claims.via`), named in the text prompt; `None` for the turn's own gate (byte-identical prompts).
    pub origin: Option<&'a str>,
    /// What happened to the prompt, for a caller that must act on it (see [`PromptTrace`]); `None` for the turn's own gate.
    pub trace: Option<&'a PromptTrace>,
}

/// How far a prompt got: `shown` once it was delivered to the user, `refusal` the refusal it ended with (set whenever one was decided).
#[derive(Default)]
pub(crate) struct PromptTrace {
    pub shown: std::sync::atomic::AtomicBool,
    pub refusal: std::sync::Mutex<Option<approval::Refusal>>,
}

/// Spec 4.3: from the per-turn approval lock to the decision. Registers, prompts, writes the row, waits and resolves. Cancel and
/// deadline drop this future, and with it the registry guard and the row task's channel (the row resolves `turn_cancelled`).
pub(crate) async fn prompt_and_wait(deps: &TurnDeps, subject: &PromptSubject<'_>, input: PromptInput<'_>) -> GateOutcome {
    use approval::Refusal;
    let PromptInput { name, canon, key, source, reasons, asked, rewritten_by, rationale, required, timeout_cap, run, approvals, metric, origin, trace } = input;
    let via = approval::Surface::Channel.via(subject.channel_instance);
    let log_refusal = |reason: &'static str| {
        tracing::info!(turn_id = %subject.turn_id, tool = %name, reason, "tool approval refused");
    };
    let refuse_resolved = |r: Refusal| {
        log_refusal(r.reason());
        approvals.record(key, r);
        if let Some(t) = trace {
            *t.refusal.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(r);
        }
        GateOutcome::Refused(failure::from_approval_refusal(r), error_result(r.text()))
    };
    let audit = |reason: &'static str| async {
        if let Err(e) = kubeclaw_store::audit::insert_approval_audit(
            &deps.pool,
            subject.principal.0,
            name,
            reason,
            Some(subject.turn_id),
            &via,
            rationale,
            subject.agent_run,
        )
        .await
        {
            tracing::error!(error = ?e, turn_id = %subject.turn_id, tool = %name, "recording an approval refusal failed");
        }
    };
    let refuse = |r: Refusal| async move {
        metric.set("refused");
        audit(r.reason()).await;
        refuse_resolved(r)
    };
    let slot = control::SlotKey::new(subject.channel_instance, subject.conversation_ref);
    let owner = control::Owner::new(subject.principal, subject.native_identity.unwrap_or(""));
    // One approval at a time per turn. The wait for the mutex is bounded by whatever drops this future (the run's deadline, the turn's
    // cancel); a turn that is not live fails closed. Held until this function returns; the registry entry is gone by then.
    let Some(approval_lock) = deps.live_turns.approval_lock(subject.turn_id) else {
        return refuse(Refusal::PromptFailed).await;
    };
    let _turn_approval = approval_lock.lock_owned().await;
    // An approval decided while this call queued may have declined the same call.
    if let Some(text) = approvals.recorded(key) {
        metric.set("refused");
        audit("repeat_declined").await;
        log_refusal("repeat_declined");
        return GateOutcome::Refused(failure::FailureCode::ApprovalDeclined, error_result(text));
    }
    let mut timeout = deps.turn_control.approval_timeout();
    // C7-3: a caller bounded by something other than a run (a delegation token) gives the latest end of the wait. It is measured here,
    // after the lock, so a call that queued behind another one sees what is left.
    if let Some(cap) = timeout_cap {
        let remaining = cap.latest_end.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() || remaining < cap.min_wait {
            return refuse(Refusal::CannotWait).await;
        }
        timeout = timeout.min(remaining);
    }
    // The wait ends no later than the run's own deadline.
    let run_bound = run.map(|g| g.deadline);
    if let Some(d) = run_bound {
        let remaining = d.saturating_duration_since(tokio::time::Instant::now());
        // The run's time may have run out while this call queued on the mutex: refuse before anything registers or prompts.
        if remaining.is_zero() {
            return refuse(Refusal::PromptFailed).await;
        }
        timeout = timeout.min(remaining);
    }
    let mut view = approval::ApprovalView {
        announced: false,
        decided_by: None,
        id: uuid::Uuid::new_v4(),
        principal: subject.principal,
        state: approval::ApprovalState::Pending,
        resolution: None,
        tool: name.to_string(),
        source,
        reasons,
        rewritten_by: rewritten_by.map(str::to_string),
        arguments_sha256: approval::arguments_sha256(canon),
        turn_id: subject.turn_id.to_string(),
        channel_instance: subject.channel_instance.to_string(),
        conversation_ref: subject.conversation_ref.to_string(),
        created_at: chrono::Utc::now(),
        expires_at: chrono::Utc::now(),
        decided_at: None,
        rationale: rationale.map(str::to_string),
        // The label of a request raised inside a run; a foreground one is never parked.
        agent_run: run.zip(subject.agent_run).map(|(g, id)| approval::AgentRunLabel { id, profile: g.profile.to_string(), mode: g.mode.to_string(), api_key: None }),
        parked: false,
        // An in-turn request is never a capability background run's.
        started_via: None,
        parent_task: None,
    };
    let id = view.id;
    let registry = deps.turn_control.approvals();

    // Spec 4.3 step 1: register an unpublished entry.
    let Ok(approval::Registered { code, guard: _guard, expires_at, deadline }) =
        registry.register_with(&slot, view.clone(), canon.to_string(), required.clone(), timeout)
    else {
        return refuse(Refusal::PromptFailed).await;
    };
    view.expires_at = expires_at;

    // Step 3 (before the prompt): the row task inserts the pending row and owns it from here. Dropping this future closes its channel,
    // which resolves the row `cancelled` / `turn_cancelled`. The row exists before anyone can see the code, so a decision made the
    // moment the prompt arrives finds it.
    let feature = deps.outbound.approvals_enabled_for(subject.turn_id).await;
    let row = foreground_row(subject, &view, expires_at, required, &code, &owner);
    let approval_row::RowTask { inserted, resolve, proceeded } =
        approval_row::spawn_row_task_for_turn(deps.pool.clone(), row, view.clone(), name.to_string(), deps.turn_control.clone(), durable::fence_of(deps, subject.turn_id));
    // A closed channel (the task died during the insert) is an insert failure too.
    if !matches!(inserted.await, Ok(Ok(()))) {
        registry.take(id);
        // The row never existed, so there is no approval audit row; this is an internal failure, not a refusal.
        tracing::error!(turn_id = %subject.turn_id, tool = %name, reason = "record_failed", "tool approval could not be recorded");
        return GateOutcome::Refused(failure::FailureCode::InternalError, error_result(approval::RECORD_FAILED_TEXT));
    }

    // Publish before the prompt goes out: the `created` event fires when the row commits, and a reader that follows it (the arguments,
    // `required` and `can_decide` of `GET /v1/approvals/:id`) finds them only on a published entry.
    registry.publish(id);

    // Step 2: deliver the structured frame to a session that declared the feature, else the text prompt.
    approval_row::prompt_hold(subject.conversation_ref).await;
    let prompt = approval::render_prompt_in_run(name, canon, &code, expires_at, timeout.as_secs(), rewritten_by, rationale, asked, run.map(|g| g.profile), origin);
    let fresh = uuid::Uuid::new_v4().to_string();
    let outcome = if feature {
        let frame = kubeclaw_proto::channel::ApprovalRequest {
            approval: Some(view.to_proto()),
            arguments_json: canon.to_string(),
            prompt_text: prompt,
        };
        deps.outbound.send_approval_request(subject.turn_id, &fresh, frame).await
    } else {
        deps.outbound.send_ephemeral_reply(subject.turn_id, &fresh, subject.conversation_ref, &prompt).await
    };
    if outcome != RouteOutcome::Delivered {
        registry.take(id);
        // The row exists already (a decision must find it the moment the user sees the prompt) and nobody saw the prompt: withdraw THIS
        // row (by id, so a sibling of the turn is untouched) as `cancelled` / `turn_cancelled`, with no audit row and nothing announced.
        // If that write fails, dropping `resolve` lets the row task close it the same way. If the row was decided meanwhile (the entry was
        // published, so an owner could approve before this failure), the row task's drop finds it so and, for `approved`, records
        // `approved_not_run`: the tool does not run.
        if let Err(e) = kubeclaw_store::approval_request::resolve_row(&deps.pool, id, "cancelled", "turn_cancelled").await {
            tracing::warn!(approval_id = %id, error = ?e, "withdrawing the row of an undelivered prompt failed; the row task closes it");
        }
        return refuse(Refusal::PromptFailed).await;
    }

    if let Some(t) = trace {
        t.shown.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    // Step 4: announce (the entry was published before the prompt).
    // A decision that landed before this point already took the entry; announcing it would follow its `Resolved`.
    if registry.registered(id) {
        registry.emit(approval::ApprovalEvent::Created(view.clone()));
    }

    // Step 5: wait on the row (`approval_wait`): any replica's decision, the owner's own deadline, or a cancel that drops this future.
    let settled = match deps.turn_control.approval_waits(&deps.pool).wait_decision(id, deadline).await {
        approval_wait::Waited::Settled(s) => s,
        // The run's deadline is what ended the wait: the run's own timeout is dropping this future right now, and the dropped gate
        // resolves the row `turn_cancelled`, never `expired`. Never completes; the drop ends it.
        approval_wait::Waited::Deadline if run_bound.is_some_and(|d| tokio::time::Instant::now() >= d) => std::future::pending().await,
        approval_wait::Waited::Deadline => match approval_wait::expire(&deps.pool, id, via.clone(), resolve).await {
            Some(s) => s,
            None => return unknown_outcome(subject, name, id, metric),
        },
    };

    let concluded = conclude_prompt(deps, subject, metric, view, &settled, feature).await;
    let refusal = match approval_wait::admitted_after_decision(deps, subject.turn_id, concluded) {
        Ok(refusal) => refusal,
        Err(refused) => return refused,
    };
    match refusal {
        None => {
            tracing::info!(turn_id = %subject.turn_id, tool = %name, reason = "approved", "tool approval granted");
            proceeded.store(true, std::sync::atomic::Ordering::SeqCst);
            GateOutcome::Proceed
        }
        Some(r) => refuse_resolved(r),
    }
}

/// The deadline passed and the row stayed unreadable for the whole grace: what became of the approval is not known (a peer may have
/// committed `approved`). The tool is not run, the failure is the "could not be recorded" text, the metric counts `cancelled`, and
/// NOTHING is announced: a `Resolved(expired)` would contradict a row that may say otherwise.
fn unknown_outcome(subject: &PromptSubject<'_>, name: &str, id: uuid::Uuid, metric: &RunApprovalMetric) -> GateOutcome {
    metric.set("cancelled");
    tracing::error!(approval_id = %id, turn_id = %subject.turn_id, tool = %name, "the approval row could not be read at its deadline; the tool call is not run");
    GateOutcome::Refused(failure::FailureCode::InternalError, error_result(approval::RECORD_FAILED_TEXT))
}

/// Steps 6 and 7 of `prompt_and_wait`: turns what the row says into the gate's outcome (the metric is counted here, once, whoever
/// decided), announces the resolution unless a decider of this process already did, and sends the resolved frame. Returns the refusal the
/// row stands for (`None` for an approval).
async fn conclude_prompt(
    deps: &TurnDeps,
    subject: &PromptSubject<'_>,
    metric: &RunApprovalMetric,
    view: approval::ApprovalView,
    settled: &kubeclaw_store::approval_request::Settled,
    feature: bool,
) -> Option<approval::Refusal> {
    let outcome = approval_wait::outcome_from_row(settled);
    metric.set(approval_wait::outcome_metric(outcome.state));
    let resolved = approval_wait::resolved_view(&deps.pool, view, settled, &outcome).await;
    // Whoever removes the registry entry announces: a same-process decider may have, already.
    if deps.turn_control.approvals().take(resolved.id) {
        deps.turn_control.approvals().emit(approval::ApprovalEvent::Resolved(resolved.clone()));
    }
    // The frame is live best effort; a turn cancelled after the decision committed sends none (accepted limit).
    if feature {
        deps.outbound.send_approval_resolved(subject.turn_id, resolved_frame(&resolved)).await;
    }
    outcome.refusal
}

/// The `ApprovalResolved` frame for a resolved view.
fn resolved_frame(v: &approval::ApprovalView) -> kubeclaw_proto::channel::ApprovalResolved {
    kubeclaw_proto::channel::ApprovalResolved {
        approval_id: v.id.to_string(),
        state: v.state.as_str().to_string(),
        resolution: v.resolution.map(|r| r.as_str().to_string()).unwrap_or_default(),
        conversation_ref: v.conversation_ref.clone(),
    }
}

/// One tool call of a model reply, as collected from the provider stream.
#[derive(Debug)]
pub(crate) struct ModelCall {
    pub id: String,
    pub name: String,
    pub arguments: serde_json::Value,
    /// The model's stated reason (sanitized, capped), taken out of `arguments` at collection. Untrusted display/audit text only.
    pub rationale: Option<String>,
}

/// One call of a model reply's batch, borrowed from `tool_calls`.
#[derive(Clone, Copy)]
struct CallRef<'a> {
    idx: usize,
    id: &'a str,
    name: &'a str,
    arguments: &'a serde_json::Value,
    rationale: Option<&'a str>,
}

impl<'a> CallRef<'a> {
    fn of(calls: &'a [ModelCall], idx: usize) -> Self {
        let ModelCall { id, name, arguments, rationale } = &calls[idx];
        CallRef { idx, id, name, arguments, rationale: rationale.as_deref() }
    }
}

/// Where the per-call pipeline persists its rows: the turn's conversation, or (for a subagent's loop) an in-memory transcript that
/// never touches the database and hands out synthetic ids decreasing from -1.
#[derive(Clone, Copy)]
pub(crate) enum Transcript<'a> {
    /// The conversation and the turn's fence (`None`: a turn id with no durable row).
    Conversation(ConversationId, Option<kubeclaw_store::fence::Fence>),
    Memory(&'a std::sync::Mutex<i64>),
}

impl Transcript<'_> {
    pub(crate) async fn append(
        &self,
        deps: &TurnDeps,
        role: &str,
        content: &serde_json::Value,
        prompt_tokens: Option<i32>,
    ) -> anyhow::Result<i64> {
        match self {
            Transcript::Conversation(conversation, fence) => {
                kubeclaw_store::conversation::append_message_fenced(&deps.pool, *conversation, role, content, prompt_tokens, None, fence.as_ref()).await
            }
            Transcript::Memory(next) => Ok(next_memory_id(next)),
        }
    }
}

/// The next synthetic row id of an in-memory transcript: -1, -2, -3, ... (never a real database id).
fn next_memory_id(next: &std::sync::Mutex<i64>) -> i64 {
    let mut guard = next.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard -= 1;
    *guard
}

/// Everything the three phases of a call (`admit_call`, `execute_call` / `execute_external`, `post_call`) only READ. `Copy`, so a closure
/// in the parallel segment driver captures it by value and never borrows the turn's `&mut` state (`LoadedContext`, `TurnRichState`).
#[derive(Clone, Copy)]
struct CallEnv<'a> {
    deps: &'a TurnDeps,
    ctx: &'a TurnContext,
    visible: &'a [VisibleTool],
    owned_blobs: &'a [kubeclaw_store::attachment::BlobRow],
    resolved: &'a HashMap<String, String>,
    approvals: &'a approval::TurnApprovals,
    guard_authz: &'a hooks::GuardAuthz,
    trail: &'a TurnTrail,
    /// The batch's size, for the per-call response budget (`context::response_budget_bytes`).
    meta: tools::CallMeta,
    /// This batch's number, from 1 (the position of a result-guard notice is `(batch, call index)`).
    batch: u32,
    /// Where `post_call` and the synthetic error results persist their `tool` rows.
    transcript: Transcript<'a>,
    /// The context window this call's budgets are sized by: the coordinator's for a turn, the run model's (D5) inside a subagent run.
    window: u32,
    /// The model these calls' provider answers: the turn's, or the run's (`run_model`); capability questions (`read_attachment`) go to its provider.
    model: &'a str,
    /// The approval gate's run input: `Some` for a subagent run's calls (`drive`), `None` for a turn's own.
    run_gate: Option<RunGate<'a>>,
    /// This batch's park cell, shared by every segment driver; `Some` only for a background run's batch. `admit_call` reads it first.
    parked: Option<&'a std::sync::Mutex<Option<ParkedCall>>>,
    /// N5: the deadline of the run these calls belong to (`drive`); `None` for a turn's own calls. A nested `run_agent` never outlives it.
    run_deadline: Option<tokio::time::Instant>,
    /// Tool activity frames and summary notes: `Some` only for a turn's own calls when its effective tool activity is at least `status`
    /// (a subagent run's inner calls are never reported).
    activity: Option<&'a channel_output::ToolActivity>,
    /// The number of calls of this turn's earlier batches: `call_index` of a call is `call_base + its position + 1`. 0 for a run's calls.
    call_base: u32,
    /// The activity entry's publishing handle (`ActivityTap::disabled()` when the turn has none).
    tap: &'a ActivityTap,
    /// The instant after which nothing of this turn or run is still wanted: the turn's deadline, or the run's. A capability call's
    /// timeout is cut to what is left of it (`effective_call_timeout`).
    call_deadline: Option<tokio::time::Instant>,
    /// The run these calls belong to when it is a BACKGROUND execution (the id of its task row); `None` for a turn and a foreground run.
    background_task: Option<uuid::Uuid>,
}

/// What bounds one external call: the time its turn or run has left and, for a background execution, the run it reports progress to.
/// Built from the `CallEnv` of the call (`CallBounds::of`) and handed to both dispatch functions.
#[derive(Debug, Clone, Copy)]
pub(crate) struct CallBounds {
    pub call_deadline: Option<tokio::time::Instant>,
    pub background_task: Option<uuid::Uuid>,
}

impl CallBounds {
    fn of(env: &CallEnv<'_>) -> Self {
        CallBounds { call_deadline: env.call_deadline, background_task: env.background_task }
    }
}

/// The model-visible text of a capability call that hit its timeout. The default timeout keeps its short text; a call that ran under
/// a longer declared one says how long it was given and that its outcome is unknown (docs/specs/2026-12-24-v2-long-running-tools.md LT12).
pub(crate) fn timeout_failure_text(tool: &str, effective: std::time::Duration, extended: bool) -> String {
    if extended {
        format!(
            "capability tool {tool} failed: timeout after {} s; the call may or may not have completed. Check before repeating it.",
            effective.as_secs()
        )
    } else {
        format!("capability tool {tool} failed: timeout")
    }
}

/// What an approval inside a subagent run does when it is asked, computed per batch in `drive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// A foreground run whose parent turn has a user present: the gate waits in place.
    Wait,
    /// A background run that can wait: the gate stores the call in the batch's cell and `drive` parks the run durably.
    Park,
    /// The call is refused with `RunGate::refusal`: `NoUser` for a foreground run with no user (a capability-started run, or a scheduled
    /// or task-result parent); `CannotWait` or `TooManyApprovals` for a background run that may not park.
    Refuse,
}

/// The fixed text of every admission after the batch parked; nothing is consumed or run for it.
pub(crate) const NOT_RUN_WAITING_TEXT: &str = "Not run: an earlier call in this step is waiting for approval. Call it again later.";

/// The call a background run's batch parks on: everything the park transaction stores (`agent_run.parked_call` and the request row).
/// The request's `expires_at` is a placeholder until `execute` sets it.
#[derive(Clone)]
pub(crate) struct ParkedCall {
    pub request: kubeclaw_store::approval_request::NewParkedApproval,
    pub tool_use_id: String,
    /// Content at rest for the park's lifetime.
    pub canonical_args: String,
}

/// Hand-written so the arguments never reach a log line or a panic message through `ParkOutcome` or `RunOutcome`: `canonical_args` prints
/// as its length; the request carries only the digest of the arguments.
impl std::fmt::Debug for ParkedCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkedCall")
            .field("request", &self.request)
            .field("tool_use_id", &self.tool_use_id)
            .field("canonical_args", &format_args!("<redacted {} bytes>", self.canonical_args.len()))
            .finish()
    }
}

impl ParkedCall {
    /// The stored `parked_call` JSONB.
    pub(crate) fn stored(&self) -> serde_json::Value {
        serde_json::json!({
            "approval_id": self.request.id.to_string(),
            "tool_use_id": self.tool_use_id,
            "tool": self.request.tool,
            "canonical_args": self.canonical_args,
            "arguments_sha256": self.request.arguments_sha256,
            "reasons": self.request.reasons,
            "rewritten_by": self.request.rewritten_by,
        })
    }
}

/// The compare-and-set of a batch's park cell: stores `call` only if the cell is empty, under the mutex, and says whether it did.
/// Of any number of concurrent asked calls exactly one wins; every loser is told "Not run".
fn claim_park(cell: &std::sync::Mutex<Option<ParkedCall>>, call: ParkedCall) -> bool {
    let mut slot = cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if slot.is_some() {
        return false;
    }
    *slot = Some(call);
    true
}

/// What the approval gate decided.
pub(crate) enum GateOutcome {
    Proceed,
    /// The model-visible refusal and its code.
    Refused(failure::FailureCode, serde_json::Value),
    /// Background only: the call is in the batch's cell.
    Parked,
}

/// The pre-approval a resumed background run brings to the gate: the `(tool, arguments_sha256, reasons, rewritten_by)` of the
/// request its owner approved. The gate consumes it ONLY when the call, recomputed against current state, equals all four.
#[derive(Debug, Clone)]
pub(crate) struct PreApproval {
    pub tool: String,
    pub arguments_sha256: String,
    pub reasons: serde_json::Value,
    pub rewritten_by: Option<String>,
}

impl PreApproval {
    fn matches(&self, tool: &str, arguments_sha256: &str, reasons: &serde_json::Value, rewritten_by: Option<&str>) -> bool {
        self.tool == tool && self.arguments_sha256 == arguments_sha256 && &self.reasons == reasons && self.rewritten_by.as_deref() == rewritten_by
    }
}

/// What a run's calls give the approval gate beyond the context: the disposition, the run's deadline (the gate waits no longer than it,
/// P3), and the run's label for the request and the metric. `None` in `CallEnv` for a turn's own calls, whose gate path is the
/// `Inbound` check.
#[derive(Clone, Copy)]
pub(crate) struct RunGate<'a> {
    disposition: Disposition,
    deadline: tokio::time::Instant,
    profile: &'a str,
    mode: &'static str,
    /// What `Disposition::Refuse` says; `NoUser` unless a background run may not park.
    refusal: approval::Refusal,
    /// Set only by the resume step of an approved parked call.
    pre_approval: Option<&'a PreApproval>,
    /// Spec 5.3: set only for a run whose stored `started_by` is `capability` (never from the manifest); the park is pre-checked.
    capability: Option<capability_park::CapabilityGate>,
}

/// The `call_index` of a main-loop call in the activity stream: 1-based across the turn's batches; `None` inside a subagent run.
fn tool_call_index(env: CallEnv<'_>, idx: usize) -> Option<u32> {
    env.run_gate.is_none().then(|| {
        env.call_base
            .saturating_add(u32::try_from(idx).unwrap_or(u32::MAX))
            .saturating_add(1)
    })
}

/// What `admit_call` hands to execute.
enum Prepared<'a> {
    /// Admitted: dispatch it. `started` is when its own admission began (the duration of the call is measured from here).
    Admitted { call: CallRef<'a>, admitted: Admitted<'a>, tool_source: metrics::ToolSourceLabel, started: std::time::Instant },
    /// Refused before dispatch (task-result marker, quota, unknown tool, re-authorization, argument schema, `on_tool_call` guard, egress
    /// mismatch, approval): its ready result. Never passed through `on_tool_result`. `duration_ms` is the admit time.
    Refused {
        call: CallRef<'a>,
        kind: metrics::RefusalKind,
        result: serde_json::Value,
        code: failure::FailureCode,
        refused_by: Option<activity::RefusedBy>,
        tool_source: metrics::ToolSourceLabel,
        duration_ms: u64,
    },
    /// An infrastructure `Err` from admission (quota or policy query).
    Failed { call: CallRef<'a>, error: anyhow::Error, duration_ms: u64 },
    /// Never admitted: an earlier admission of the same segment failed (nothing was consumed, guarded or started for it).
    Skipped { call: CallRef<'a> },
    /// The batch parks on this call: no result row, nothing dispatched.
    Parked { call: CallRef<'a> },
}

impl Prepared<'_> {
    fn idx(&self) -> usize {
        match self {
            Prepared::Admitted { call, .. }
            | Prepared::Refused { call, .. }
            | Prepared::Failed { call, .. }
            | Prepared::Skipped { call }
            | Prepared::Parked { call } => call.idx,
        }
    }
}

/// One call's finished result, ready for the post phase.
struct Executed {
    idx: usize,
    /// The model-visible result AFTER the `on_tool_result` verdict (a refused call's result is its refusal text).
    result: serde_json::Value,
    record: metrics::ToolRecord,
    /// Whether the result guard passed the result untouched (a refused call is `false`).
    passed: bool,
    /// The typed classification of the UNDERLYING outcome; a result-guard verdict never changes it.
    failure: Option<failure::FailureCode>,
    /// Which control refused the call before dispatch, for the activity stream; `None` for a dispatched call.
    refused_by: Option<activity::RefusedBy>,
    /// From the start of the call's own admission to the end of its result guard (docs/specs/2026-11-08-v2-parallel-tool-calls.md 7.5).
    duration_ms: u64,
    /// A guard withheld or replaced a dispatched `read_attachment` result: the post phase also withholds its staged bytes.
    withheld_read: bool,
    /// A5/A6: a completed foreground run's files; empty unless the parent's verdict passed.
    agent_deliveries: Vec<rich::OutboundBlob>,
    /// What the tool output rules did to this result (the stronger of the result pass and a guard replacement's pass).
    filtered: crate::output_rules::Filtered,
    /// E2: the dispatched Job's id and whether its tool declares egress; `post_call` tags a failure from them.
    job_id: Option<uuid::Uuid>,
    declares_egress: bool,
}

/// What execute yields for one call.
enum CallDone {
    Ready(Executed),
    /// An infrastructure `Err` from admission, dispatch or the result guard.
    Failed { idx: usize, error: anyhow::Error, duration_ms: u64 },
    Skipped { idx: usize },
    /// The batch parks on this call: `settle` appends no result row for it.
    Parked,
}
/// What `dispatch_tool_call` returns: the raw MCP result and its typed classification (never inferred from the text).
pub(crate) struct DispatchResult {
    pub result: serde_json::Value,
    pub failure: Option<failure::FailureCode>,
    /// D4: set by a finished FOREGROUND `run_agent`: its run id, so `finish_call` stores the guarded preview after the verdict.
    pub agent_run: Option<uuid::Uuid>,
    /// D7: the notices of a finished foreground run. `finish_call` adds them AFTER the parent's own result-guard notices for the same
    /// call, so on a shared (hook, capability) the parent's notice (the guard that reviewed what the parent sees) wins the tie.
    pub agent_notices: Vec<hooks::Notice>,
    /// A5: the files of a finished foreground run that ended `completed`. `finish_call` keeps them only when the parent's verdict passed;
    /// `post_call` offers them to the parent's `TurnRichState` in call order. The parent's `on_tool_result` guard sees only the run's report
    /// text, not these bytes: the run's inner `on_tool_result` guards reviewed the files, and the turn-end reply guard sees them (`include_rich`).
    /// A boxed slice, not a `Vec`, to keep `DispatchResult` below the size at which `clippy::result_large_err` fires.
    pub agent_deliveries: Box<[rich::OutboundBlob]>,
    /// E2: the Job this call ran (a registry or sandbox Job path only), so `post_call` can tag a failure with the broker's refusals.
    pub job_id: Option<uuid::Uuid>,
    /// E2: the tool declares egress (credentials, services or a network), so a failed call is worth the short wait for broker events.
    pub declares_egress: bool,
    /// The core note of a `kubeclaw/schedule_turn` creation: taken out of the result before anything else sees it.
    pub core_note: Option<Box<core_note::CoreNote>>,
}

impl DispatchResult {
    /// A result with a typed outcome (or none) and nothing else.
    fn of(result: serde_json::Value, failure: Option<failure::FailureCode>) -> Self {
        DispatchResult {
            result,
            failure,
            agent_run: None,
            agent_notices: Vec::new(),
            agent_deliveries: Box::default(),
            job_id: None,
            declares_egress: false,
            core_note: None,
        }
    }
    /// A result with no typed failure.
    fn ok(result: serde_json::Value) -> Self {
        Self::of(result, None)
    }
    /// A failed call: the model-visible `isError` result and its typed code.
    fn failed(code: failure::FailureCode, result: serde_json::Value) -> Self {
        Self::of(result, Some(code))
    }
    /// E2: names the Job this result came from.
    fn with_job(mut self, job_id: Option<uuid::Uuid>, declares_egress: bool) -> Self {
        self.job_id = job_id;
        self.declares_egress = declares_egress;
        self
    }
}

/// A pre-dispatch refusal as `admit_tool_call` returns it: metrics kind, model-visible result, typed code.
type PreDispatchRefusal = (
    metrics::RefusalKind,
    serde_json::Value,
    failure::FailureCode,
    Option<activity::RefusedBy>,
);

/// Why `admit_tool_call` handed nothing to dispatch.
enum AdmitStop {
    /// A pre-dispatch refusal: its model-visible result.
    Refused(PreDispatchRefusal),
    /// This call is the one the batch parks on (the gate stored it in the batch's cell); it has no result row.
    Parked,
}

/// What admission decided that dispatch holds the call to.
#[derive(Debug, Clone, Default)]
struct AdmittedFacts {
    /// The warm row whose approved-command list let this `first_use` sandbox call skip the gate (also recorded on the narrowed entry
    /// the gate saw). Dispatch fails closed unless it claims exactly that row.
    sandbox_pre: Option<uuid::Uuid>,
    /// The egress gate a registry tool or a `network: profile` sandbox was admitted under (its approval was decided on it); the
    /// runner refuses the call when its own resolution at spawn differs (`ToolInvocation::egress_admitted`). `None` = no comparison.
    egress: Option<crate::egress::EgressGate>,
}

/// What `admit_tool_call` hands to dispatch: the tool, the arguments to dispatch with (the model's, or the one guard's rewrite of
/// them) and the guard that rewrote them, if any.
struct Admitted<'a> {
    tool: &'a VisibleTool,
    arguments: serde_json::Value,
    rewritten_by: Option<String>,
    /// Set for a `run_agent` / `start_agent` call: what the agent arm admitted (`agent::admit`).
    agent: Option<agent::AgentAdmission>,
    /// The warm row pre-approval and the egress gate admission decided on.
    facts: AdmittedFacts,
    /// The call's target scope, read once at admission (docs/specs/2026-12-24-v2-task-target-scope.md); every mint of the call
    /// carries it.
    scope: kubeclaw_broker::ScopeClaim,
}

/// Everything from the `TASK_RESULT_TOOL` check through the approval gate. `Ok(Err((kind, value)))` is a pre-dispatch refusal:
/// `Platform` for the platform's own rules, `Policy` for a decision about this principal (re-authorization, the approval gate).
#[allow(clippy::too_many_arguments)]
async fn admit_tool_call<'a>(
    deps: &TurnDeps,
    ctx: &TurnContext,
    visible: &'a [VisibleTool],
    name: &str,
    arguments: serde_json::Value,
    tool_use_id: &str,
    // The model's sanitized rationale for this call (untrusted display/audit text): passed to the admit-time authorization's audit row and
    // the approval row. It is never an input to a decision, and never part of `arguments` or their digest.
    rationale: Option<&str>,
    approvals: &approval::TurnApprovals,
    guard_authz: &hooks::GuardAuthz,
    run_gate: Option<RunGate<'_>>,
    parked: Option<&std::sync::Mutex<Option<ParkedCall>>>,
) -> anyhow::Result<Result<Admitted<'a>, AdmitStop>> {
    // A foreground `run_agent` inserts its `running` row inside the steps below, before the argument guards run, and its
    // `RunRowGuard` (inside the admission) owns that row. A later refusal or failure closes it here, awaited, so the row is never left
    // `running`; a drop of this future (the parent was cancelled mid-admission) drops the admission, and the guard closes the row.
    let mut slot = None;
    // A sandbox call counts once, by how it ended. The label is read before the arguments move on (a guard may not change it).
    let sandbox_label = visible.iter().find(|t| t.name == name).and_then(|t| match &t.source {
        ToolSource::Sandbox(snapshot) => Some(sandbox::named(&arguments).filter(|n| snapshot.entries.contains_key(*n)).unwrap_or("unknown").to_string()),
        _ => None,
    });
    let outcome = admit_tool_call_steps(deps, ctx, visible, name, arguments, tool_use_id, rationale, approvals, guard_authz, run_gate, parked, &mut slot).await;
    if let Some(label) = &sandbox_label {
        match &outcome {
            Ok(Err(AdmitStop::Refused((kind, ..)))) => sandbox::record(label, if *kind == metrics::RefusalKind::Policy { "denied" } else { "refused" }),
            // An internal failure of the admission (a database or policy error) ends the call as an error: it is counted too.
            Err(_) => sandbox::record(label, "refused"),
            _ => {}
        }
    }
    if let Some(mut admission) = slot {
        // Still here: the steps did not hand it to dispatch (a refusal or an error).
        if let Some(g) = admission.guard.as_mut() {
            // M4: disarm only when the row is really closed; a failed close leaves the guard armed, and its drop retries.
            if agent::abandon(&deps.pool, admission.run_id, admission.owner).await {
                g.disarm();
            }
        }
    }
    outcome
}

/// The tool-invocation quota of one call: consumed here; `Some` is the refusal when the quota is exceeded or the sender is anonymous.
async fn tool_quota_refusal(deps: &TurnDeps, ctx: &TurnContext) -> anyhow::Result<Option<AdmitStop>> {
    match quota::check_and_consume(
        &deps.pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::ToolInvocation,
    )
    .await?
    {
        QuotaDecision::Allow => {}
        QuotaDecision::Exceeded { retry_after_secs } => {
            return Ok(Some(AdmitStop::Refused((
                metrics::RefusalKind::Platform,
                serde_json::json!({
                    "content": [{"type": "text", "text": format!("quota exceeded for tool_invocation; retry after {retry_after_secs}s")}],
                    "isError": true,
                }),
                failure::FailureCode::QuotaExceeded,
                None,
            ))));
        }
        // fu-11: never render this as a numeric retry-after -- see
        // `quota::ANONYMOUS_DENIED_MESSAGE`'s own doc comment.
        QuotaDecision::AnonymousDenied => {
            tracing::warn!(reason = ANONYMOUS_NO_BUCKET_REASON, turn_id = %ctx.turn_id.0, instance_id = %ctx.channel_instance, "tool call refused: anonymous sender with no tool_invocation bucket");
            return Ok(Some(AdmitStop::Refused((
                metrics::RefusalKind::Platform,
                serde_json::json!({
                    "content": [{"type": "text", "text": quota::ANONYMOUS_DENIED_MESSAGE}],
                    "isError": true,
                }),
                failure::FailureCode::QuotaExceeded,
                None,
            ))));
        }
    }
    Ok(None)
}

/// The call's target scope. A scope that cannot be read refuses the call; it is never downgraded to an unscoped one.
async fn admit_scope(deps: &TurnDeps, ctx: &TurnContext) -> Result<kubeclaw_broker::ScopeClaim, AdmitStop> {
    match scope::scope_claim_for(deps, ctx).await {
        scope::ScopeLookup::Claim(claim) => Ok(claim),
        scope::ScopeLookup::Failed => {
            crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::LookupFailed);
            Err(AdmitStop::Refused((metrics::RefusalKind::Platform, error_result(scope::SCOPE_LOOKUP_REFUSAL), failure::FailureCode::ToolUnavailable, None)))
        }
    }
}

/// A scoped call that would run in an operator-profile pod: refused with `text` before any approval, task or Job, counted under `reason`.
fn scoped_profile_refusal(ctx: &TurnContext, name: &str, text: &str, reason: crate::target_scope_metrics::ScopedRefusal) -> AdmitStop {
    tracing::warn!(turn_id = %ctx.turn_id.0, tool = %name, "a task with a target scope may not use an egress profile pod: call refused");
    crate::target_scope_metrics::record_scoped_refusal(reason);
    AdmitStop::Refused((metrics::RefusalKind::Policy, error_result(text), failure::FailureCode::NotPermitted, None))
}

/// P9 for a registry tool: the gate its call is admitted under (a bound profile may require approval). A tool that declares
/// `network: "profile"` with no binding is refused first (there is no profile pod to confine; the missing binding is the reason). A
/// scoped call to a tool that has a profile (bound, or bound to another image) is refused `profile_pod` next while the task network
/// policies are off (TS28: the pod's egress is the operator's, not the task's; with them on the runner confines the pod); an image
/// mismatch fails closed.
fn registry_egress_gate(
    deps: &TurnDeps,
    ctx: &TurnContext,
    name: &str,
    manifest: &crate::jobs::ToolManifestRow,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Result<crate::egress::EgressGate, AdmitStop> {
    let gate = deps.jobs.egress_gate(manifest);
    if gate == crate::egress::EgressGate::Missing {
        tracing::warn!(turn_id = %ctx.turn_id.0, tool = %name, "a tool that declares network: profile has no egress profile binding: tool call refused");
        let text = crate::egress::unbound_message(name);
        return Err(AdmitStop::Refused((metrics::RefusalKind::Platform, error_result(&text), failure::FailureCode::ToolUnavailable, None)));
    }
    if scope::is_scoped(scope) && !matches!(gate, crate::egress::EgressGate::Unbound) {
        if let Some((text, reason)) = scope::profile_pod_refusal(deps, false) {
            return Err(scoped_profile_refusal(ctx, name, text, reason));
        }
    }
    match gate {
        crate::egress::EgressGate::Unbound | crate::egress::EgressGate::Bound { .. } | crate::egress::EgressGate::Missing => Ok(gate),
        crate::egress::EgressGate::ImageMismatch { profile } => {
            tracing::warn!(turn_id = %ctx.turn_id.0, tool = %name, profile = %profile, "egress profile image mismatch: tool call refused");
            Err(AdmitStop::Refused((
                metrics::RefusalKind::Policy,
                error_result(&crate::egress::mismatch_message(name, &profile)),
                failure::FailureCode::NotPermitted,
                None,
            )))
        }
    }
}

/// The refusal of a call whose name is not in the turn's visible list. A real `kubeclaw/` built-in the turn did not offer says why
/// (`<tool> is not offered on this turn: <reason>`), from the deployment switch and the turn's kind only (no policy call, no store
/// read, never a sandbox, profile or grant name); any other name stays `unknown tool <name>`. Same kind and failure code either way.
fn not_offered_refusal(deps: &TurnDeps, ctx: &TurnContext, name: &str) -> PreDispatchRefusal {
    let in_run = ctx.agent_run().is_some();
    let reason = if name == sandbox::SANDBOX_EXEC_TOOL {
        Some(if !deps.turn_control.sandbox_exec() {
            sandbox::SANDBOX_SWITCHED_OFF
        } else if !in_run && !agent::user_present(ctx) {
            sandbox::SANDBOX_NO_USER
        } else if in_run {
            sandbox::SANDBOX_NOT_IN_RUN
        } else {
            sandbox::SANDBOX_NONE_AVAILABLE
        })
    } else if name == agent::RUN_AGENT_TOOL || name == agent::START_AGENT_TOOL {
        Some(if in_run && name == agent::START_AGENT_TOOL {
            tools::AGENT_NO_BACKGROUND_IN_RUN
        } else if in_run && !matches!(ctx.kind, TurnKind::AgentRun { nest: true, .. }) {
            tools::AGENT_NO_NESTING
        } else {
            tools::AGENT_NONE_AVAILABLE
        })
    } else {
        deps.builtins.iter().find(|b| b.name() == name).map(|b| {
            if !b.offered_in(ctx) {
                tools::BUILTIN_NOT_IN_KIND
            } else if in_run {
                tools::BUILTIN_NOT_IN_RUNS
            } else {
                tools::BUILTIN_NOT_PERMITTED
            }
        })
    };
    let text = match reason {
        Some(reason) => {
            tracing::debug!(tool = name, reason, "a built-in the model named was not offered");
            format!("{name} is not offered on this turn: {reason}")
        }
        None => format!("unknown tool {name}"),
    };
    (
        metrics::RefusalKind::Platform,
        serde_json::json!({"content": [{"type": "text", "text": text}], "isError": true}),
        failure::FailureCode::InvalidCall,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
async fn admit_tool_call_steps<'a>(
    deps: &TurnDeps,
    ctx: &TurnContext,
    visible: &'a [VisibleTool],
    name: &str,
    mut arguments: serde_json::Value,
    tool_use_id: &str,
    rationale: Option<&str>,
    approvals: &approval::TurnApprovals,
    guard_authz: &hooks::GuardAuthz,
    run_gate: Option<RunGate<'_>>,
    parked: Option<&std::sync::Mutex<Option<ParkedCall>>>,
    admission_slot: &mut Option<agent::AgentAdmission>,
) -> anyhow::Result<Result<Admitted<'a>, AdmitStop>> {
    // The inert definition of the delivered-result marker (see the request build): never callable, never charged.
    if name == crate::task::TASK_RESULT_TOOL {
        return Ok(Err(AdmitStop::Refused((
            metrics::RefusalKind::Platform,
            serde_json::json!({
                "content": [{"type": "text", "text": crate::task::TASK_RESULT_TOOL_REFUSAL}],
                "isError": true,
            }),
            failure::FailureCode::InvalidCall,
            None,
        ))));
    }
    if let Some(stop) = tool_quota_refusal(deps, ctx).await? {
        return Ok(Err(stop));
    }

    let Some(tool) = visible.iter().find(|t| t.name == name) else {
        // Reachable only if the model names a tool it was never shown: step 6 never put it in `visible` in the first place.
        return Ok(Err(AdmitStop::Refused(not_offered_refusal(deps, ctx, name))));
    };

    // Step 9: re-authorize. Grants can change mid-conversation; step 6
    // having shown this tool to the model does not make it still allowed.
    // A capability tool is re-authorized per tool (`capability:<name>/<raw
    // tool>`, G2/G10): a capability-level grant covers that resource through
    // the grant hierarchy, so listing and calling are decided by the same code.
    let still_authorized = match &tool.source {
        ToolSource::Capability { capability, raw_tool_name } => {
            authorize_capability_tool(audited(deps.policy.as_ref())?, ctx, &capability.name, raw_tool_name, rationale).await?
        }
        // `authorize_tool` passes `ctx.agent_run()` to the audit row, for every call of a run (Q20).
        ToolSource::Registry(_) | ToolSource::Builtin(_) | ToolSource::Agent { .. } => {
            authorize_tool(audited(deps.policy.as_ref())?, ctx, name, rationale).await?
        }
        // docs/specs/2026-11-26-v2-sandbox-exec.md: the sandbox tool has no `tool:` resource. The sandbox is read leniently from the
        // arguments (they are not schema-checked yet) and must be one this turn's listing offered; then `sandbox:<name>` decides.
        ToolSource::Sandbox(snapshot) => {
            match sandbox::named(&arguments).filter(|n| snapshot.entries.contains_key(*n)) {
                Some(sandbox_name) => {
                    authorize_sandbox(deps.policy.as_ref(), ctx, sandbox_name, rationale).await?
                }
                None => {
                    return Ok(Err(AdmitStop::Refused((
                        metrics::RefusalKind::Platform,
                        error_result(sandbox::NO_SUCH_SANDBOX),
                        failure::FailureCode::InvalidCall,
                        None,
                    ))));
                }
            }
        },
    };
    if !still_authorized {
        let what = match &tool.source {
            ToolSource::Sandbox(_) => format!("sandbox {} is no longer authorized for this principal", sandbox::named(&arguments).unwrap_or("")),
            _ => format!("tool {name} is no longer authorized for this principal"),
        };
        return Ok(Err(AdmitStop::Refused((
            metrics::RefusalKind::Policy,
            serde_json::json!({
                "content": [{"type": "text", "text": what}],
                "isError": true,
            }),
            failure::FailureCode::NotPermitted,
            Some(activity::RefusedBy::Policy),
        ))));
    }

    // docs/specs/2026-11-26-v2-managed-volumes.md V5, V13: a tool or sandbox with volumes also needs `invoke volume:<class>` per class (the
    // call's channel ceiling applies), and managed volumes must still be usable on this install.
    {
        let decls: &[kubeclaw_store::volume::VolumeDecl] = match &tool.source {
            ToolSource::Registry(m) => &m.volumes,
            ToolSource::Sandbox(snapshot) => sandbox::named(&arguments).and_then(|n| snapshot.entries.get(n)).map(|e| e.volumes.as_slice()).unwrap_or(&[]),
            _ => &[],
        };
        if let Some(refusal) = volume::check_call(deps, ctx, decls, rationale).await? {
            let kind = if refusal.code == failure::FailureCode::NotPermitted {
                metrics::RefusalKind::Policy
            } else {
                metrics::RefusalKind::Platform
            };
            let by = (refusal.code == failure::FailureCode::NotPermitted).then_some(activity::RefusedBy::Policy);
            return Ok(Err(AdmitStop::Refused((kind, error_result(&refusal.text), refusal.code, by))));
        }
    }

    if let Some(stop) = link_device_precheck(deps, ctx, &tool.source, &arguments).await { return Ok(Err(stop)); }

    // #102: the model's arguments are untrusted. A registry or capability tool is only dispatched with arguments
    // that satisfy its declared schema; a violation goes back to the model as a retryable tool error. Built-ins
    // validate their own arguments in `call`, and the agent tools in `agent::admit`.
    if !matches!(tool.source, ToolSource::Builtin(_) | ToolSource::Agent { .. }) {
        if let Err(message) = tool.args_check.check(name, &tool.schema_site(SchemaKind::Input), &tool.input_schema, &arguments) {
            return Ok(Err(AdmitStop::Refused((
                metrics::RefusalKind::Platform,
                serde_json::json!({
                    "content": [{"type": "text", "text": message}],
                    "isError": true,
                }),
                failure::FailureCode::InvalidCall,
                None,
            ))));
        }
    }

    // The call's target scope is read ONCE, here, before the agent admission takes a run row and before any guard runs.
    let scope = match admit_scope(deps, ctx).await {
        Ok(claim) => claim,
        Err(stop) => return Ok(Err(stop)),
    };

    // Subagent tools: validate the arguments, authorize the profile and take the per-turn slot, the quota and (foreground) the run row.
    // Before the guards, so the guard still sees the call; a guard's rewrite of these arguments is refused (below), so the arguments
    // the profile was authorized with are the ones dispatch uses.
    if matches!(tool.source, ToolSource::Agent { .. }) {
        match agent::admit(deps, ctx, visible, tool, tool_use_id, &arguments).await? {
            // Kept in the caller's slot while the later steps run, so a refusal or an error there still finds it.
            Ok(admission) => *admission_slot = Some(admission),
            Err(refusal) => return Ok(Err(AdmitStop::Refused(refusal))),
        }
    }

    // docs/specs/2026-10-30-v2-tool-call-guard.md 4.2: the argument guards see the VALIDATED arguments, before the egress gate and
    // the approval prompt. The quota above was already consumed (D15). An `Err` is infrastructure (manifest load / policy query)
    // and fails the call like a quota DB error would.
    let verdict = {
        let (source, capability, raw_tool) = match &tool.source {
            // The outer subagent calls are built-ins to a guard (Q14, P5).
            ToolSource::Builtin(_) | ToolSource::Agent { .. } => (hooks::ToolCallSource::Builtin, None, None),
            ToolSource::Registry(_) => (hooks::ToolCallSource::Registry, None, None),
            ToolSource::Sandbox(_) => (hooks::ToolCallSource::Sandbox, None, None),
            ToolSource::Capability { capability, raw_tool_name } => (
                hooks::ToolCallSource::Capability,
                Some(capability.name.as_str()),
                Some(raw_tool_name.as_str()),
            ),
        };
        // A guard's rewrite is untrusted: it must satisfy the tool's own input schema, and a builtin (no admission-time schema)
        // cannot be rewritten at all (the row just fails). A rewrite over 4 KiB against a patterned capability schema is not validated.
        let rewrite_ok = |new: &serde_json::Value| -> Result<(), String> {
            if matches!(tool.source, ToolSource::Builtin(_) | ToolSource::Agent { .. }) {
                return Err("rewrite is not valid for a builtin tool".to_string());
            }
            tool.args_check
                .check(name, &tool.schema_site(SchemaKind::Input), &tool.input_schema, new)
                .map_err(|_| "the rewritten arguments do not satisfy the tool's input schema".to_string())
        };
        let request = hooks::ToolCallRequest { tool: name, source, capability, raw_tool, tool_use_id, arguments: &arguments, scope: Some(&scope) };
        let outcome = hooks::run_tool_call_hooks(deps, ctx, &request, guard_authz, &rewrite_ok, &scope).await?;
        (outcome.verdict, outcome.asked_by)
    };
    let (verdict, asked_by) = verdict;
    let mut rewritten_by = None;
    let mut exec_gate_canon_sandbox: Option<String> = None;
    match verdict {
        hooks::ToolCallVerdict::Pass => {}
        // Fixed core text, except that a deny may carry one sanitised guard message.
        hooks::ToolCallVerdict::Refused(text) => {
            // call_denied, call_guard_failed and call_ambiguous alike (spec 4.3).
            return Ok(Err(AdmitStop::Refused((
                metrics::RefusalKind::Policy,
                error_result(&text),
                failure::FailureCode::NotPermitted,
                Some(activity::RefusedBy::Guard),
            ))));
        }
        hooks::ToolCallVerdict::Rewritten { arguments: new, by } => {
            // The sandbox the call was authorized for is the sandbox it runs in.
            if matches!(tool.source, ToolSource::Sandbox(_)) && sandbox::named(&new) != sandbox::named(&arguments) {
                return Ok(Err(AdmitStop::Refused((
                    metrics::RefusalKind::Policy,
                    error_result(sandbox::GUARD_CHANGED_SANDBOX),
                    failure::FailureCode::NotPermitted,
                    Some(activity::RefusedBy::Guard),
                ))));
            }
            arguments = new;
            rewritten_by = Some(by);
        }
    }

    // A sandbox call is resolved on the FINAL arguments, against the entry of the listing that was authorized, before any
    // egress decision, approval or Job. The gate sees the snapshot narrowed to this call's sandbox.
    let mut sandbox_gate: Option<(ToolSource, bool)> = None;
    let mut facts = AdmittedFacts::default();
    if let ToolSource::Sandbox(snapshot) = &tool.source {
        match admit_sandbox(deps, ctx, snapshot, &arguments, &scope).await {
            Ok(SandboxAdmission { canon, narrowed, requires, pre, egress }) => {
                exec_gate_canon_sandbox = Some(canon);
                sandbox_gate = Some((narrowed, requires));
                facts = AdmittedFacts { sandbox_pre: pre, egress };
            }
            Err(stop) => return Ok(Err(stop)),
        }
    }

    // docs/specs/2026-11-26-v2-exec-templates.md E13: a command-template tool is validated and rendered on the FINAL arguments (after the
    // schema check and the guard rewrite), before any egress decision, approval or Job. A refusal here never falls back to running the tool
    // as a wrapper. The gate's canonical string is built from the symbolic rendering; dispatch renders again with the real workspace.
    let mut exec_gate_canon = None;
    if let ToolSource::Registry(manifest) = &tool.source {
        if let Some(raw) = &manifest.exec {
            match prepare_exec_gate(deps, manifest, raw, &arguments) {
                Ok(canon) => exec_gate_canon = Some(canon),
                Err(refusal) => {
                    refusal.warn(name);
                    let (text, code) = refusal.text_and_code();
                    return Ok(Err(AdmitStop::Refused((
                        refusal.kind(),
                        error_result(&text),
                        code,
                        None,
                    ))));
                }
            }
        }
    }

    // P9 (docs/specs/2026-10-26-v2-egress-profiles.md): resolve the operator's egress profile BEFORE the approval check
    // (and so before a background task can be queued). A bound name whose registered image differs fails closed here:
    // no prompt, no task, no Job.
    if let ToolSource::Registry(manifest) = &tool.source {
        match registry_egress_gate(deps, ctx, name, manifest, &scope) {
            Ok(gate) => facts.egress = Some(gate),
            Err(stop) => return Ok(Err(stop)),
        }
    }
    let profile_requires_approval = match &sandbox_gate {
        Some((_, requires)) => *requires,
        None => matches!(facts.egress, Some(crate::egress::EgressGate::Bound { requires_approval: true, .. })),
    };
    let gate_source = sandbox_gate.as_ref().map_or(&tool.source, |(narrowed, _)| narrowed);
    let statically_gated = approval::gated_with(gate_source, profile_requires_approval);
    if statically_gated || !asked_by.is_empty() {
        let canon = exec_gate_canon_sandbox.or(exec_gate_canon).unwrap_or_else(|| approval::canonical_args(&arguments));
        let gate = approval_gate(deps, ctx, name, canon, tool_use_id, approvals, rewritten_by.as_deref(), &asked_by, statically_gated, gate_source, profile_requires_approval, rationale, admission_slot.as_ref().map(|a| a.profile.name.as_str()), admission_slot.as_ref().map(|a| a.attachments.as_slice()), run_gate, parked).await;
        match gate {
            GateOutcome::Proceed => {}
            GateOutcome::Refused(code, blocked) => {
                let by = (code == failure::FailureCode::ApprovalDeclined)
                    .then_some(activity::RefusedBy::Approval);
                return Ok(Err(AdmitStop::Refused((
                    metrics::RefusalKind::Policy,
                    blocked,
                    code,
                    by,
                ))));
            }
            GateOutcome::Parked => return Ok(Err(AdmitStop::Parked)),
        }
    }
    Ok(Ok(Admitted { tool, arguments, rewritten_by, agent: admission_slot.take(), facts, scope }))
}

/// `kubeclaw/link_device` is refused outright outside a direct inbound turn, before any approval could be raised for it; `None` for
/// every other tool and for a call that may go on to its approval.
async fn link_device_precheck(deps: &TurnDeps, ctx: &TurnContext, source: &ToolSource, arguments: &serde_json::Value) -> Option<AdmitStop> {
    if !matches!(source, ToolSource::Builtin(b) if b.name() == crate::identity_link::LINK_DEVICE_TOOL) {
        return None;
    }
    let text = crate::identity_link::precondition_refusal(&deps.pool, ctx, arguments).await?;
    Some(AdmitStop::Refused((metrics::RefusalKind::Policy, error_result(text), failure::FailureCode::NotPermitted, None)))
}

/// The model-visible refusal text of the approval gate. A sandbox call's canonical string carries its stdin and settings, so the generic
/// "arguments too large" text is replaced by one that names the knob and the usual cause.
fn approval_refusal_text<'t>(source: &ToolSource, text: &'t str) -> &'t str {
    if matches!(source, ToolSource::Sandbox(_)) && text == approval::Refusal::ArgsTooLarge.text() {
        sandbox::CALL_TOO_LARGE
    } else {
        text
    }
}

/// What `admit_sandbox` decided.
struct SandboxAdmission {
    /// The canonical string for the approval gate.
    canon: String,
    /// The snapshot narrowed to this call's sandbox.
    narrowed: ToolSource,
    /// Whether a bound egress profile requires approval.
    requires: bool,
    /// The warm row that pre-approved this call's command.
    pre: Option<uuid::Uuid>,
    /// The egress gate of a `network: profile` sandbox (always `Bound`); `None` for the other networks.
    egress: Option<crate::egress::EgressGate>,
}

/// S4, S8, S9, S18 for a sandbox call on its FINAL arguments: resolves the argv against the listing's entry, checks the network policy and
/// the egress binding, and returns the canonical string for the approval gate, the snapshot narrowed to this call's sandbox and whether a
/// bound egress profile requires approval. `Err` is the refusal; nothing has been approved or started.
async fn admit_sandbox(
    deps: &TurnDeps,
    ctx: &TurnContext,
    snapshot: &sandbox::SandboxSnapshot,
    arguments: &serde_json::Value,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Result<SandboxAdmission, AdmitStop> {
    let refused =
        |kind, text: &str, code| AdmitStop::Refused((kind, error_result(text), code, None));
    let Some(entry) = sandbox::named(arguments).and_then(|n| snapshot.entries.get(n)) else {
        return Err(refused(metrics::RefusalKind::Platform, sandbox::NO_SUCH_SANDBOX, failure::FailureCode::InvalidCall));
    };
    let prepared = sandbox::prepare(entry, arguments).map_err(|text| refused(metrics::RefusalKind::Platform, &text, failure::FailureCode::InvalidCall))?;
    if entry.network == crate::jobs::SandboxNetwork::None && !deps.jobs.sandbox_network_ready().await {
        tracing::error!(turn_id = %ctx.turn_id.0, sandbox = %entry.name, "the sandbox network policy is missing or unreadable: the call is refused");
        return Err(refused(metrics::RefusalKind::Platform, sandbox::POLICY_MISSING, failure::FailureCode::ToolUnavailable));
    }
    // docs/specs/2026-12-24-v2-task-target-scope.md: a scoped run never reaches an operator-profile pod, per-call or warm, whatever
    // the binding says: the pod's egress is the operator's, not the task's. Refused before the binding check, any approval or any Job.
    if scope::is_scoped(scope) && entry.network == crate::jobs::SandboxNetwork::Profile {
        // A pod shared with other work (a conversation warm sandbox) is refused in both gate states; with the gate on every other profile
        // sandbox runs under the task's policy (the runner ensures it or refuses).
        if let Some((text, reason)) = scope::profile_pod_refusal(deps, entry.warm.is_some() && !entry.task_scoped()) {
            return Err(scoped_profile_refusal(ctx, &entry.name, text, reason));
        }
    }
    // P9 for a profile sandbox: the binding under `sandbox:<name>` must exist and match the image, before any prompt or Job.
    let mut profile_requires = entry.profile_requires_approval;
    let mut egress = None;
    if entry.network == crate::jobs::SandboxNetwork::Profile {
        let row = entry.job_row(&prepared.argv[0], sandbox::job_timeout_seconds(&prepared));
        let key = format!("sandbox:{}", entry.name);
        match deps.jobs.egress_gate(&row) {
            gate @ crate::egress::EgressGate::Bound { .. } => {
                profile_requires |= matches!(gate, crate::egress::EgressGate::Bound { requires_approval: true, .. });
                egress = Some(gate);
            }
            // `Missing` is what an unbound profile sandbox reads; `Unbound` cannot occur for one but stays refused.
            crate::egress::EgressGate::Missing | crate::egress::EgressGate::Unbound => {
                let text = format!("sandbox {} has network: profile but no egress profile binds {key}", entry.name);
                return Err(refused(metrics::RefusalKind::Platform, &text, failure::FailureCode::ToolUnavailable));
            }
            crate::egress::EgressGate::ImageMismatch { profile } => {
                tracing::warn!(turn_id = %ctx.turn_id.0, sandbox = %entry.name, profile = %profile, "egress profile image mismatch: sandbox call refused");
                // A configuration fault (the operator's binding), not a decision about this principal: counted `refused`, not `denied`.
                return Err(refused(metrics::RefusalKind::Platform, &crate::egress::mismatch_message(&key, &profile), failure::FailureCode::NotPermitted));
            }
        }
    }
    // A `first_use` call whose command the warm row already has approved skips the gate; the row id is recorded on the narrowed
    // per-call copy (and returned for dispatch, which fails closed unless it claims that very row).
    let mut narrowed = snapshot.only(&entry.name);
    let mut pre = None;
    // A task pod is looked up under the scope task's key, so only a pod of this run's own task can pre-approve its calls.
    if entry.approval == sandbox::Approval::FirstUse && entry.warm.is_some() && sandbox::task_refusal_for(entry, ctx).is_none() {
        let scope_task = entry.task_scoped().then(|| ctx.scope_task()).flatten();
        match kubeclaw_store::warm_sandbox::peek(&deps.pool, &entry.name, ctx.principal.0, ctx.conversation.0, scope_task).await {
            Ok(Some(row)) if row.fingerprint == scope::warm_fingerprint(entry.fingerprint(), scope, egress.as_ref().map(warm::profile_posture)) && row.approved_commands.iter().any(|c| c == &prepared.argv[0]) => {
                pre = Some(row.id);
                if let Some(e) = narrowed.entries.get_mut(&entry.name) {
                    e.preapproved_row = Some(row.id);
                }
            }
            Ok(_) => {}
            // Fail closed: the call is gated like a first use.
            Err(e) => tracing::warn!(turn_id = %ctx.turn_id.0, sandbox = %entry.name, error = ?e, "reading the warm sandbox's approved commands failed: the call is gated"),
        }
    }
    Ok(SandboxAdmission { canon: sandbox::canonical(entry, &prepared), narrowed: ToolSource::Sandbox(narrowed), requires: profile_requires, pre, egress })
}

/// The `_meta` key the executor writes its run facts under (E11).
const EXEC_META_KEY: &str = "kubeclaw/exec";

/// E11, E13: run first on a registry result (foreground, or a background Job's on completion), before anything else sees it. A WRAPPER
/// tool's `_meta."kubeclaw/exec"` is removed (only the executor may write it). A command-template tool's is read (absent is tolerated, and
/// so is any non-`Ok` result) for the one `exec tool` log line: tool, `argv[0]` (a literal path of the validated template), the argv
/// length and the run facts, never an argument value. `exec` is `Some((argv0, argv_len))` for an exec tool.
pub(crate) fn handle_exec_meta_shape(tool: &str, exec: Option<(&str, usize)>, result: &mut JobResult) {
    let Some((argv0, argv_len)) = exec else {
        if let JobResult::Ok(value) = result {
            if let Some(meta) = value.get_mut("_meta").and_then(serde_json::Value::as_object_mut) {
                meta.remove(EXEC_META_KEY);
            }
        }
        return;
    };
    let facts = match result {
        JobResult::Ok(value) => value.get("_meta").and_then(|m| m.get(EXEC_META_KEY)),
        _ => None,
    };
    let field = |k: &str| facts.and_then(|f| f.get(k)).cloned().unwrap_or(serde_json::Value::Null).to_string();
    tracing::info!(
        tool = %tool,
        argv0 = %argv0,
        argv_len = argv_len,
        exit_code = %field("exit_code"),
        signal = %field("signal"),
        timed_out = %field("timed_out"),
        duration_ms = %field("duration_ms"),
        "exec tool"
    );
}

/// The foreground form of `handle_exec_meta_shape`: the shape comes from the rendered executor spec.
fn handle_exec_meta(tool: &str, is_exec: bool, spec: Option<&serde_json::Value>, result: &mut JobResult) {
    let argv = spec.and_then(|s| s.get("argv")).and_then(serde_json::Value::as_array);
    let argv0 = argv.and_then(|a| a.first()).and_then(serde_json::Value::as_str).unwrap_or("");
    handle_exec_meta_shape(tool, is_exec.then_some((argv0, argv.map_or(0, Vec::len))), result);
}

enum ExecRefusal {
    /// The stored template no longer validates (never run as a wrapper).
    Template(String),
    /// This call's arguments cannot be rendered.
    Render(String),
}

impl ExecRefusal {
    /// The model-visible text and the failure classification (pure; the call site logs).
    fn text_and_code(&self) -> (String, failure::FailureCode) {
        match self {
            ExecRefusal::Template(msg) => {
                (format!("this tool's command template is invalid: {msg}"), failure::FailureCode::ToolUnavailable)
            }
            ExecRefusal::Render(msg) => (msg.clone(), failure::FailureCode::InvalidCall),
        }
    }

    /// The refusal kind for the metrics: the same one the neighbouring argument-schema refusal uses (`Platform`) for both a render
    /// refusal (the model's arguments) and a stored-template failure (the tool is unusable).
    fn kind(&self) -> metrics::RefusalKind {
        metrics::RefusalKind::Platform
    }

    /// Logs a stored-template failure once per refused call (a render refusal is the model's own mistake and is not logged).
    fn warn(&self, tool: &str) {
        if let ExecRefusal::Template(msg) = self {
            tracing::warn!(tool = %tool, error = %msg, "a command-template tool's stored template is invalid: the call is refused");
        }
    }
}

/// The effective Job deadline the template is validated against: the manifest timeout, or for a background tool the declared deadline
/// clamped to the operator cap.
fn exec_deadline(deps: &TurnDeps, manifest: &crate::jobs::ToolManifestRow) -> i64 {
    match manifest.background_deadline_seconds {
        Some(d) => u32::try_from(d).map_or(i64::from(d), |d| deps.background.config.effective_deadline(d) as i64),
        None => i64::from(manifest.timeout_seconds),
    }
}

/// E4-E13 at ADMISSION: re-validate the raw stored template with the effective deadline, render symbolically and return the string the
/// approval gate digests. Only the symbolic rendering is built (the real executor spec is dispatch's); the 6 MiB bound is checked on its
/// document, so an over-size call is refused before any approval prompt exists (dispatch re-checks the real spec, whose workspace prefix
/// is a few bytes longer). Pure in its inputs, so a resumed run (new turn id) gets the same string.
fn prepare_exec_gate(
    deps: &TurnDeps,
    manifest: &crate::jobs::ToolManifestRow,
    raw: &serde_json::Value,
    arguments: &serde_json::Value,
) -> Result<String, ExecRefusal> {
    prepare_exec_gate_with(manifest, raw, arguments, exec_deadline(deps, manifest))
}

fn prepare_exec_gate_with(
    manifest: &crate::jobs::ToolManifestRow,
    raw: &serde_json::Value,
    arguments: &serde_json::Value,
    deadline: i64,
) -> Result<String, ExecRefusal> {
    use crate::jobs::exec_template as et;
    let template = et::validate(raw, &manifest.args_json_schema, manifest.needs_workspace, deadline).map_err(ExecRefusal::Template)?;
    let symbolic = et::render(&template, arguments, et::Workspace::Symbolic).map_err(|e| ExecRefusal::Render(e.0))?;
    et::check_spec_size(&et::executor_spec(&symbolic)).map_err(|e| ExecRefusal::Render(e.0))?;
    Ok(et::gate_canonical(arguments, &symbolic))
}

/// E4-E13 at DISPATCH: the executor spec document with the real workspace path.
fn prepare_exec_spec(
    deps: &TurnDeps,
    ctx: &TurnContext,
    manifest: &crate::jobs::ToolManifestRow,
    raw: &serde_json::Value,
    arguments: &serde_json::Value,
) -> Result<serde_json::Value, ExecRefusal> {
    prepare_exec_spec_with(manifest, raw, arguments, &ctx.turn_id.0, exec_deadline(deps, manifest))
}

fn prepare_exec_spec_with(
    manifest: &crate::jobs::ToolManifestRow,
    raw: &serde_json::Value,
    arguments: &serde_json::Value,
    turn_id: &str,
    deadline: i64,
) -> Result<serde_json::Value, ExecRefusal> {
    use crate::jobs::exec_template as et;
    let template = et::validate(raw, &manifest.args_json_schema, manifest.needs_workspace, deadline).map_err(ExecRefusal::Template)?;
    let workspace = format!("/workspace/{turn_id}");
    let real = et::render(&template, arguments, et::Workspace::Real(&workspace)).map_err(|e| ExecRefusal::Render(e.0))?;
    let spec = et::executor_spec(&real);
    et::check_spec_size(&spec).map_err(|e| ExecRefusal::Render(e.0))?;
    Ok(spec)
}

/// docs/specs/2026-11-26-v2-sandbox-exec.md: the dispatch of an admitted `kubeclaw/sandbox_exec` call. The sandbox row is read
/// again, only to check that it still exists and still has the settings the call was approved against; the Job row and the executor spec
/// are then built from the SAME snapshot entry. Every refusal here is a model-visible tool error and NO Job is created.
async fn dispatch_sandbox(
    deps: &TurnDeps,
    ctx: &TurnContext,
    snapshot: &sandbox::SandboxSnapshot,
    arguments: serde_json::Value,
    facts: AdmittedFacts,
    tool_use_id: &str,
    scope: &kubeclaw_broker::ScopeClaim,
) -> anyhow::Result<DispatchResult> {
    let refused = |label: &str, outcome: &'static str, code: failure::FailureCode, text: &str| {
        sandbox::record(label, outcome);
        Ok(DispatchResult::failed(code, error_result(text)))
    };
    let Some(entry) = sandbox::named(&arguments).and_then(|n| snapshot.entries.get(n)) else {
        return refused("unknown", "refused", failure::FailureCode::InvalidCall, sandbox::NO_SUCH_SANDBOX);
    };
    if let Some(text) = sandbox::task_refusal_for(entry, ctx) {
        return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, text);
    }
    match kubeclaw_store::sandbox::get(&deps.pool, &entry.name).await {
        // Deleted: the name is no longer a registered one, so it counts under `unknown`; changed: the name is still registered, so it is the label.
        Ok(None) => return refused("unknown", "refused", failure::FailureCode::ToolUnavailable, sandbox::NO_SUCH_SANDBOX),
        Ok(Some(stored)) => match sandbox::SandboxEntry::from_manifest(&stored) {
            Ok(now) if now.clone().with_warm_switch(deps.turn_control.sandbox_warm()).with_export_switch(deps.turn_control.exports().is_some()).fingerprint() == entry.fingerprint() => {}
            _ => return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, sandbox::SANDBOX_CHANGED),
        },
        Err(e) => {
            tracing::error!(error = ?e, sandbox = %entry.name, "reading the sandbox before dispatch failed");
            return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, crate::task::background_text::TOOL_COULD_NOT_BE_RUN);
        }
    }
    let prepared = match sandbox::prepare(entry, &arguments) {
        Ok(p) => p,
        Err(text) => return refused(&entry.name, "refused", failure::FailureCode::InvalidCall, &text),
    };
    // A warm sandbox (only while warm sandboxes are switched on: `with_warm_switch`) runs in its conversation's pod.
    if entry.warm.is_some() {
        // Only a task-scoped warm sandbox mounts volumes (the admin route refuses a conversation-scoped pair; a hand-edited row fails closed).
        if !entry.volumes.is_empty() && !entry.task_scoped() {
            return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, crate::task::background_text::TOOL_COULD_NOT_BE_RUN);
        }
        return warm::dispatch(deps, ctx, entry, &prepared, facts.sandbox_pre, facts.egress.as_ref(), scope).await;
    }
    // D0 and the named services, only where the Job may carry credentials at all (`network: none` has none).
    let mut grant = crate::jobs::ServiceGrant::default();
    if entry.network != crate::jobs::SandboxNetwork::None {
        let mut denied: Vec<&str> = Vec::new();
        for credential_id in required::declared_credentials(&entry.credentials) {
            match authorize_credential(deps.policy.as_ref(), ctx, credential_id).await {
                Ok(true) => {}
                Ok(false) => denied.push(credential_id),
                Err(e) => {
                    sandbox::record(&entry.name, "refused");
                    return Err(e);
                }
            }
        }
        if !denied.is_empty() {
            let text = format!("sandbox {} is not permitted to use credential(s) {} for this principal", entry.name, denied.join(", "));
            return refused(&entry.name, "denied", failure::FailureCode::NotPermitted, &text);
        }
        let rdeps = crate::secrets::resolve::ResolveDeps::new(&deps.pool, &deps.services);
        grant = match crate::secrets::resolve::resolve_tool_grant(&rdeps, ctx.principal.0, &ctx.origin, &entry.credentials, false, &arguments).await {
            Ok(g) => g,
            Err(refusal) => {
                sandbox::record(&entry.name, "refused");
                return Ok(DispatchResult::failed(failure::from_resolve_error(&refusal), error_result(&refusal.user_message())));
            }
        };
    }
    let row = entry.job_row(&prepared.argv[0], sandbox::job_timeout_seconds(&prepared));
    let spec = sandbox::executor_spec(entry, &prepared);
    let mut invocation = ToolInvocation {
        exec_spec: Some(spec.clone()),
        mounts: Vec::new(),
        job_id: None,
        tool: row.name.clone(),
        arguments: serde_json::Value::Null,
        turn_id: ctx.turn_id.0.clone(),
        workspace: format!("/workspace/{}", ctx.turn_id.0),
        scope: scope.clone(),
        egress_admitted: facts.egress,
    };
    // V4-V7: the sandbox's managed volumes are taken (leases, heartbeats) just before the Job; `held` releases them behind the release
    // barrier when this call ends, however it ends. A `/work` volume replaces the emptyDir through its mount.
    let mut held = match volume::prepare(deps, ctx, &entry.volumes, &row.name, &mut invocation, std::time::Duration::from_secs(u64::from(sandbox::job_timeout_seconds(&prepared)))).await {
        Ok(h) => h,
        Err(refusal) => {
            sandbox::record(&entry.name, "refused");
            return Ok(refusal.result());
        }
    };
    // A `network: none` sandbox mints no token, so a registration that fails (logged by `register_job`) does not stop it.
    if egress::register_job(deps, ctx, &row.name, Some(tool_use_id), &mut invocation).await.is_err() && entry.network != crate::jobs::SandboxNetwork::None { return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, &egress::refusal_text(&row.name)); }
    let ran = deps.jobs.run_with_services(&row, &invocation, &ctx.principal, &[], None, None, &grant);
    let ran = match held.as_mut() {
        Some(h) => match h.guarded(ran).await {
            Ok(r) => r,
            Err(class) => {
                sandbox::record(&entry.name, "refused");
                return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, &volume::Held::removed_text(&class));
            }
        },
        None => ran.await,
    };
    let mut result = match ran {
        Ok(result) => result,
        Err(e) => {
            tracing::error!(error = ?e, sandbox = %entry.name, "sandbox Job run failed");
            if scope::is_mint_oversize(&e) {
                sandbox::record(&entry.name, "refused");
                return Ok(scope_mint_refusal());
            }
            return refused(&entry.name, "refused", failure::FailureCode::ToolUnavailable, crate::task::background_text::TOOL_COULD_NOT_BE_RUN);
        }
    };
    sandbox::record(&entry.name, sandbox::result_outcome(&result));
    handle_exec_meta(&row.name, true, Some(&spec), &mut result);
    let mut failure = failure::from_job_result(&result);
    let content = job_result_to_content(result);
    if failure.is_some() && !grant.per_user_names.is_empty() && crate::secrets::resolve::broker_refusal_code(&content).is_some() {
        failure = Some(failure::FailureCode::CredentialRequired);
    }
    let declares = entry.network != crate::jobs::SandboxNetwork::None;
    Ok(DispatchResult::of(crate::secrets::resolve::map_broker_codes(content, &grant), failure).with_job(invocation.job_id, declares))
}

/// The dispatch itself: returns the raw MCP result of a dispatched call (builtin, registry or capability).
#[allow(clippy::too_many_arguments)]
async fn dispatch_tool_call(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &VisibleTool,
    name: &str,
    arguments: serde_json::Value,
    meta: tools::CallMeta,
    tool_use_id: &str,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
    window: u32,
    model: &str,
    rich: &mut rich::TurnRichState,
    facts: AdmittedFacts,
    bounds: CallBounds,
    scope: &kubeclaw_broker::ScopeClaim,
) -> anyhow::Result<DispatchResult> {
    match &tool.source {
        ToolSource::Builtin(b) => {
            let mut media = tools::MediaCtx {
                tool_use_id,
                rich,
                llm: deps.llm.as_ref(),
                model,
                window,
            };
            match b.call_with_media(ctx, arguments, meta, &mut media).await {
                Ok(v) => {
                    // Only the schedule built-in's result carries the reserved member; it is removed here, before any rule, guard or the model.
                    let (v, core_note) = if b.name() == crate::schedule::SCHEDULE_TURN_TOOL { crate::schedule::split_core_note(v) } else { (v, None) };
                    let mut done = DispatchResult::ok(rich::wrap_non_mcp(v));
                    done.core_note = core_note.map(Box::new);
                    Ok(done)
                }
                Err(e) => {
                    // Full detail to the log; the model sees only a marked (user-facing) message, else an opaque one.
                    tracing::warn!(
                        error = ?e,
                        tool = %name,
                        principal = ?ctx.principal,
                        "built-in tool call failed"
                    );
                    let (code, text) = match e.downcast_ref::<tools::ToolError>() {
                        Some(marked) => (failure::FailureCode::ToolError, marked.to_string()),
                        None => (
                            failure::FailureCode::InternalError,
                            format!("built-in tool {name} failed: internal error"),
                        ),
                    };
                    Ok(DispatchResult::failed(code, error_result(&text)))
                }
            }
        }
        ToolSource::Registry(_) | ToolSource::Capability { .. } | ToolSource::Sandbox(_) => {
            dispatch_external_tool_call(deps, ctx, tool, name, arguments, meta, tool_use_id, owned_blobs, resolved, window, facts, bounds, scope).await
        }
        // The execute closures route an admitted agent call to `agent` before it gets here.
        ToolSource::Agent { .. } => anyhow::bail!("dispatch_tool_call was handed the agent tool {name}"),
    }
}

/// The `kubeclaw/tasks_allowed` hint from what the call already knows: `None` when the manifest declares no `uses.tasks`, else `Some(false)`
/// inside an agent run, past the follow-up chain limit, or with no active service principal, and `Some(true)` otherwise. Quota and the
/// running-task cap stay out: they change during the call. `principal_active` is read only when the earlier conditions leave it open.
fn tasks_allowed_decision(declares_tasks: bool, in_run: bool, past_chain_limit: bool, principal_active: Option<bool>) -> Option<bool> {
    declares_tasks.then(|| !in_run && !past_chain_limit && principal_active.unwrap_or(true))
}

/// The hint for one call. The service-principal read (one indexed lookup, the test of a task start's step 1) happens only for a capability
/// that declares tasks, outside a run and within the chain limit; a failed read leaves the hint `true`, as before.
async fn tasks_allowed_hint(deps: &TurnDeps, ctx: &TurnContext, capability: &kubeclaw_store::capability::CapabilityRow, upstream: bool) -> Option<bool> {
    let declares = capability.uses.tasks;
    let in_run = ctx.agent_run().is_some();
    let past = declares && !in_run && crate::task::turn_past_chain_limit(deps, &ctx.turn_id.0);
    let active = if declares && !upstream && !in_run && !past {
        match crate::task::capability_service_principal_active(&deps.pool, &capability.name).await {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!(error = ?e, capability = ?capability.name, "reading the service principal for the tasks hint failed");
                None
            }
        }
    } else {
        None
    };
    tasks_allowed_decision(declares, in_run, past, active)
}

/// The request `_meta` of a model-visible capability call: empty for an upstream capability, which receives nothing KubeClaw-minted.
fn capability_call_context(
    upstream: bool,
    ctx: &TurnContext,
    tool_use_id: &str,
    window: u32,
    group_size: usize,
    user_creds: Option<&CapabilityUserCredentials>,
    tasks_allowed: Option<bool>,
) -> CallContext {
    if upstream {
        return CallContext::default();
    }
    CallContext {
        turn_id: Some(ctx.turn_id.0.clone()),
        tool_use_id: Some(tool_use_id.to_string()),
        max_response_bytes: Some(context::response_budget_bytes(window, group_size)),
        agent_run_id: ctx.agent_run().map(|r| r.to_string()),
        tasks_allowed,
        user_services: user_creds.map(|u| u.services.clone()).unwrap_or_default(),
        ..CallContext::default()
    }
}

/// N1 step 8 on the turn path: the refusal of a call to a capability the circuit breaker holds `unreachable`. A typed failure
/// `CapabilityUnavailable`, a model text that names no endpoint, and an `authz_audit` row `capability_unavailable` (best effort, as the
/// turn path's other refusal rows are).
async fn capability_unavailable(deps: &TurnDeps, ctx: &TurnContext, capability: &str, name: &str) -> DispatchResult {
    let via = approval::Surface::Channel.via(&ctx.channel_instance);
    if let Err(e) = kubeclaw_store::audit::write_gateway_refusal(
        &deps.pool,
        ctx.principal.0,
        &via,
        &format!("capability:{capability}"),
        "capability_unavailable",
        ctx.agent_run(),
    )
    .await
    {
        tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, capability, "recording a capability_unavailable refusal failed");
    }
    DispatchResult::failed(
        failure::FailureCode::CapabilityUnavailable,
        error_result(&format!("capability tool {name} could not be called: capability unavailable")),
    )
}

/// How long one `tools/call` may take and whether that is longer than the client's default: the manifest's declared value under the
/// operator ceiling, cut to what the turn or run has left (an extended call only). docs/specs/2026-12-24-v2-long-running-tools.md LT7.
fn capability_call_timeout(deps: &TurnDeps, capability: &kubeclaw_store::capability::CapabilityRow, raw_tool_name: &str, bounds: CallBounds) -> (std::time::Duration, bool) {
    let default = deps.capabilities.default_call_timeout();
    let effective = crate::capability::effective_call_timeout(
        capability.tool_timeouts.get(raw_tool_name).map(|s| std::time::Duration::from_secs(u64::from(*s))),
        deps.turn_control.capability_tool_timeout_max(),
        default,
        bounds.call_deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now())),
    );
    (effective, effective > default)
}

/// Spec §4.6: the delegation of a registry tool with a non-empty `uses` (its TTL covers the Job's full lifetime, `timeout_seconds`
/// plus the slack). A mint failure is this call's model-visible refusal, with a fixed message. No keyring: a tool simply gets none.
fn registry_delegation(deps: &TurnDeps, ctx: &TurnContext, manifest: &crate::jobs::ToolManifestRow, scope: &kubeclaw_broker::ScopeClaim) -> Result<(Option<String>, Option<live::CallGuard>), DispatchResult> {
    let Some(keyring) = deps.keyring.as_ref() else { return Ok((None, None)) };
    delegation::guarded_turn_delegation(
        &deps.live_turns,
        keyring,
        ctx,
        format!("tool:{}", manifest.name),
        &manifest.uses, None,
        std::time::Duration::from_secs(manifest.timeout_seconds as u64)
            + crate::jobs::k8s::TIMEOUT_SLACK,
        scope,
    )
    .map_err(|e| {
        tracing::error!(error = ?e, tool = %manifest.name, "minting tool delegation token failed");
        if scope::is_mint_oversize(&e) {
            return scope_mint_refusal();
        }
        DispatchResult::failed(
            failure::FailureCode::InternalError,
            error_result(&format!("tool {} could not be run: delegation unavailable for this turn", manifest.name)),
        )
    })
}

/// The in-line form of a registry tool called in a BACKGROUND run (`bounds.background_task`): a tool that declares `background` and no
/// `background.reporting` runs as an ordinary foreground Job, so the returned clone has no `background_deadline_seconds` and its
/// `timeout_seconds` is the in-line timeout (the deadline under the operator maximum, cut to the run time left). `Ok(None)` for every
/// other call. `Err` is the refusal, decided before any Job, lease or task exists: a tool that mounts volumes (V4: the admin route refuses
/// the pair, a hand-edited row fails closed), or fewer than 10 s of run time left.
fn inline_registry_row(config: &crate::config::BackgroundConfig, manifest: &crate::jobs::ToolManifestRow, bounds: CallBounds) -> Result<Option<crate::jobs::ToolManifestRow>, DispatchResult> {
    let Some(deadline) = manifest.background_deadline_seconds else { return Ok(None) };
    if bounds.background_task.is_none() || manifest.background_reporting {
        return Ok(None);
    }
    if !manifest.volumes.is_empty() {
        return Err(DispatchResult::failed(failure::FailureCode::ToolUnavailable, error_result(crate::task::background_text::TOOL_COULD_NOT_BE_RUN)));
    }
    let effective = std::time::Duration::from_secs(config.effective_deadline(u32::try_from(deadline).unwrap_or(0)));
    let left = bounds.call_deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
    let seconds = agent::inline_timeout(effective, left)
        .map_err(|_| DispatchResult::failed(failure::FailureCode::ToolUnavailable, error_result(agent::INLINE_REFUSAL)))?;
    let mut row = manifest.clone();
    row.timeout_seconds = i32::try_from(seconds).unwrap_or(i32::MAX);
    row.background_deadline_seconds = None;
    Ok(Some(row))
}

/// The failure code and model-visible text of a failed capability `tools/call` (the code only, never the transport detail, which may
/// name the endpoint; the one exception is the capability's own JSON-RPC `error.message`, text it authored for the model). A call that
/// hit its timeout is counted and gets `timeout_failure_text`.
fn capability_failure(e: &anyhow::Error, capability: &str, name: &str, effective: std::time::Duration, extended: bool) -> (failure::FailureCode, String) {
    let (code, token) = failure::from_capability_error(e);
    if matches!(crate::capability::classify(e), Some((crate::capability::ErrorClass::Timeout, _))) {
        // Only a timeout of the `tools/call` request itself ran under the declared timeout; a session setup that timed out earlier did not.
        let extended = extended && crate::capability::timed_out_in_call(e);
        crate::capability::metrics::record_call_timeout(capability, extended);
        return (code, timeout_failure_text(name, effective, extended));
    }
    let text = match crate::capability::rpc_message(e) {
        Some(m) => format!("capability tool {name} failed: {token}: {}", clip_rpc_message(&m)),
        None => format!("capability tool {name} failed: {token}"),
    };
    (code, text)
}

/// The registry and capability arms of the dispatch. They never touch the turn's `TurnRichState`, so this takes no `&mut`: the form the
/// parallel segment's stream can hold (docs/specs/2026-11-08-v2-parallel-tool-calls.md D10). Returns the raw MCP result of a dispatched
/// call and its typed classification. A built-in is not dispatched here.
#[allow(clippy::too_many_arguments)]
async fn dispatch_external_tool_call(
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: &VisibleTool,
    name: &str,
    arguments: serde_json::Value,
    meta: tools::CallMeta,
    tool_use_id: &str,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    resolved: &HashMap<String, String>,
    window: u32,
    facts: AdmittedFacts,
    bounds: CallBounds,
    scope: &kubeclaw_broker::ScopeClaim,
) -> anyhow::Result<DispatchResult> {
    match &tool.source {
        ToolSource::Builtin(_) => anyhow::bail!("dispatch_external_tool_call was handed the built-in tool {name}"),
        ToolSource::Agent { .. } => anyhow::bail!("dispatch_external_tool_call was handed the agent tool {name}"),
        ToolSource::Sandbox(snapshot) => dispatch_sandbox(deps, ctx, snapshot, arguments, facts, tool_use_id, scope).await,
        ToolSource::Registry(manifest) => {
            // A background run runs a tool that declares `background` in-line: the foreground path below, with a clone whose timeout is
            // the in-line one (docs/specs/2026-12-24-v2-long-running-tools.md LT21, LT22). Every refusal comes before any Job or lease.
            let inline_row = match inline_registry_row(&deps.background.config, manifest, bounds) {
                Ok(row) => row,
                Err(refused) => return Ok(refused),
            };
            let manifest = inline_row.as_ref().unwrap_or(manifest);
            // D0 (spec §5): refuse BEFORE any Job is created. Every declared credential is checked (so every decision is audited); any
            // deny fails only this tool call with an isError naming the ids.
            let mut denied_credentials: Vec<&str> = Vec::new();
            for credential_id in required::declared_credentials(&manifest.credentials) {
                if !authorize_credential(deps.policy.as_ref(), ctx, credential_id).await? {
                    denied_credentials.push(credential_id);
                }
            }
            if !denied_credentials.is_empty() {
                return Ok(DispatchResult::failed(
                    failure::FailureCode::NotPermitted,
                    error_result(&format!(
                        "tool {name} is not permitted to use credential(s) {} for this principal",
                        denied_credentials.join(", ")
                    )),
                ));
            }
            // Spec 5.1: named operator services, per-user templates and `user_services`. Every refusal is a model-visible tool error and
            // NO Job is created (the same shape as the D0 refusal above). Per-user credentials resolve only for a DIRECT turn.
            let grant = {
                let rdeps = crate::secrets::resolve::ResolveDeps::new(&deps.pool, &deps.services);
                match crate::secrets::resolve::resolve_tool_grant(
                    &rdeps,
                    ctx.principal.0,
                    &ctx.origin,
                    &manifest.credentials,
                    manifest.user_services,
                    &arguments,
                )
                .await
                {
                    Ok(grant) => grant,
                    Err(refusal) => {
                        return Ok(DispatchResult::failed(
                            failure::from_resolve_error(&refusal),
                            error_result(&refusal.user_message()),
                        ));
                    }
                }
            };
            // A7: caps enforced BEFORE any Job is created -- a breach
            // fails only this tool call with an opaque, model-visible
            // message, never a raw `?`-propagated turn error. A
            // `needs_workspace: false` tool never even attempts to build
            // an attachment list, so it can never be affected by a cap
            // breach on this turn's attachments.
            let attachments = if manifest.needs_workspace {
                match workspace::build_workspace_attachments(owned_blobs, resolved) {
                    Ok(atts) => atts,
                    Err(msg) => {
                        return Ok(DispatchResult::failed(failure::FailureCode::ToolUnavailable, error_result(&msg)));
                    }
                }
            } else {
                Vec::new()
            };
            // E13: a command-template tool is fed the executor spec (real workspace path) instead of the invocation. Admission rendered the
            // same inputs successfully; a failure here is still a refusal, never a wrapper run.
            let exec_spec = match &manifest.exec {
                None => None,
                Some(raw) => match prepare_exec_spec(deps, ctx, manifest, raw, &arguments) {
                    Ok(spec) => Some(spec),
                    Err(refusal) => {
                        refusal.warn(name);
                        let (text, code) = refusal.text_and_code();
                        return Ok(DispatchResult::failed(code, error_result(&text)));
                    }
                },
            };
            let mut invocation = ToolInvocation {
                exec_spec,
                mounts: Vec::new(),
                job_id: None,
                tool: name.to_string(),
                arguments,
                turn_id: ctx.turn_id.0.clone(),
                workspace: format!("/workspace/{}", ctx.turn_id.0),
                scope: scope.clone(),
                egress_admitted: facts.egress.clone(),
            };
            // G5c: a tool that declares `background` NEVER runs inside the turn. Every gate above already ran (tool_invocation
            // quota, tool:<name>, D0 credentials, workspace caps). The row, the caps, the tokens and the detached supervisor are
            // `start`'s; nothing there returns `Err`, so a background-start problem never ends the turn.
            if manifest.background_deadline_seconds.is_some() {
                // V4: a background tool mounts no volumes this cycle (the admin route refuses the pair; a hand-edited row fails closed).
                if !manifest.volumes.is_empty() {
                    return Ok(DispatchResult::failed(
                        failure::FailureCode::ToolUnavailable,
                        error_result(crate::task::background_text::TOOL_COULD_NOT_BE_RUN),
                    ));
                }
                let (result, failure) =
                    crate::task::background::start(deps, ctx, manifest, invocation, attachments, grant).await;
                return Ok(DispatchResult::of(result, failure));
            }
            // Spec §4.6: a tool with a non-empty `uses` gets a delegation
            // (TTL covers the Job's full lifetime). A mint failure fails only
            // this call, model-visibly, with a fixed message.
            let (delegation, _call) = match registry_delegation(deps, ctx, manifest, scope) {
                Ok(d) => d,
                Err(refused) => return Ok(refused),
            };
            // Spec §3.5: a tool that declares `identity_claims` gets an identity file.
            // A mint failure (over budget, disabled principal, lookup failure) fails
            // only this call and NO Job is created.
            let identity = match tool_job_identity(
                deps,
                ctx,
                manifest,
                std::time::Duration::from_secs(manifest.timeout_seconds as u64)
                    + crate::jobs::k8s::TIMEOUT_SLACK,
            )
            .await
            {
                Ok(i) => i,
                Err(failed) => return Ok(DispatchResult::failed(failure::FailureCode::InternalError, failed)),
            };
            // A `JobRunner` `Err` (an infrastructure failure, as opposed to a `JobResult::Error` / `Timeout`, both handled
            // below) fails ONLY this call: it is logged here (the one place the cause is still available; the channel and the
            // model see only the fixed text), and the batch and the turn go on (docs/specs/2026-10-30-v2-typed-tool-failures.md
            // D8). The pre-Job bail sites in `jobs/k8s/` (gateway base-URL fold, egress mismatch, reserved env, keyring mint,
            // credential ids, `build_job_spec`) return `Err` too and take this same path. A DB failure persisting a real result
            // elsewhere in the loop stays turn-ending and still uses `persist_synthetic_error_results`.
            // V4-V7: the tool's managed volumes are taken (leases, heartbeats) just before the Job; `held` releases them behind the release
            // barrier when this call ends, however it ends (a drop included).
            let mut held = match volume::prepare(
                deps,
                ctx,
                &manifest.volumes,
                &manifest.name,
                &mut invocation,
                std::time::Duration::from_secs(manifest.timeout_seconds.max(1) as u64),
            )
            .await
            {
                Ok(h) => h,
                Err(refusal) => return Ok(refusal.result()),
            };
            if egress::register_job(deps, ctx, &manifest.name, Some(tool_use_id), &mut invocation).await.is_err() { return Ok(DispatchResult::failed(failure::FailureCode::ToolUnavailable, error_result(&egress::refusal_text(&manifest.name)))); }
            let ran = deps.jobs.run_with_services(
                manifest,
                &invocation,
                &ctx.principal,
                &attachments,
                delegation.as_deref(),
                identity.as_deref(),
                &grant,
            );
            let ran = match held.as_mut() {
                Some(h) => match h.guarded(ran).await {
                    Ok(r) => r,
                    Err(class) => {
                        return Ok(DispatchResult::failed(
                            failure::FailureCode::ToolUnavailable,
                            error_result(&volume::Held::removed_text(&class)),
                        ));
                    }
                },
                None => ran.await,
            };
            let result = match ran {
                Ok(result) => result,
                Err(e) => {
                    tracing::error!(error = ?e, tool = name, "tool Job run failed");
                    if scope::is_mint_oversize(&e) {
                        return Ok(scope_mint_refusal());
                    }
                    return Ok(DispatchResult::failed(
                        failure::FailureCode::ToolUnavailable,
                        error_result(crate::task::background_text::TOOL_COULD_NOT_BE_RUN),
                    ));
                }
            };
            let mut result = result;
            handle_exec_meta(name, manifest.exec.is_some(), invocation.exec_spec.as_ref(), &mut result);
            let mut failure = failure::from_job_result(&result);
            let content = job_result_to_content(result);
            if failure.is_some()
                && !grant.per_user_names.is_empty()
                && crate::secrets::resolve::broker_refusal_code(&content).is_some()
            {
                failure = Some(failure::FailureCode::CredentialRequired);
            }
            let declares = !manifest.credentials.is_empty() || manifest.user_services || !grant.service_ids.is_empty();
            Ok(DispatchResult::of(crate::secrets::resolve::map_broker_codes(content, &grant), failure).with_job(invocation.job_id, declares))
        }
        ToolSource::Capability {
            capability,
            raw_tool_name,
        } => {
            // Unreachable in practice: `visible` only ever contains a
            // `Capability` source when `visible_tool_list` was given
            // `Some(keyring)` (see `tools::visible_tool_list`), and `deps`
            // here is the very same `deps` that built `visible`. Checked
            // anyway rather than `.expect()`-ing a keyring into existence --
            // a coordinator that cannot mint identity must not call a
            // capability anonymously, full stop, even on a path that
            // "shouldn't" be reachable.
            let Some(keyring) = deps.keyring.as_ref() else {
                return Ok(DispatchResult::failed(
                    failure::FailureCode::InternalError,
                    error_result(&format!("capability {} has no identity keyring configured", capability.name)),
                ));
            };

            // N1 step 8: a capability the circuit breaker holds `unreachable` is neither minted for nor dialled.
            if deps.health.is_unreachable(&capability.name) {
                return Ok(capability_unavailable(deps, ctx, &capability.name, name).await);
            }
            // One resolver for every caller. A transport that cannot be resolved fails only this call; there is no direct fallback.
            let target = match deps.capabilities.target_for(&capability.endpoint, capability.upstream.as_ref()) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(error = ?e, capability = %capability.name, "resolving the capability transport failed");
                    return Ok(DispatchResult::failed(
                        failure::FailureCode::CapabilityUnavailable,
                        error_result(&format!("capability tool {name} could not be called: upstream unavailable")),
                    ));
                }
            };
            // An upstream capability receives nothing KubeClaw-minted (docs/specs/2026-11-09-v2-capability-upstream.md section 5):
            // no per-user credentials, no identity token, no delegation, no `kubeclaw/*` request `_meta`.
            let upstream = target.is_broker();
            // The identity mint is also what refuses a disabled or erased principal (`principal_claims.rs`: `PrincipalUnavailable`).
            // An upstream call mints no identity, so that refusal is made explicitly here instead.
            if upstream {
                match kubeclaw_store::task::principal_is_active(&deps.pool, ctx.principal).await {
                    Ok(true) => {}
                    Ok(false) => {
                        return Ok(DispatchResult::failed(
                            failure::FailureCode::NotPermitted,
                            error_result(&format!("capability tool {name} could not be called: identity unavailable for this turn")),
                        ));
                    }
                    Err(e) => {
                        tracing::error!(error = ?e, capability = %capability.name, "reading the principal state failed");
                        return Ok(DispatchResult::failed(
                            failure::FailureCode::InternalError,
                            error_result(&format!("capability tool {name} could not be called: identity unavailable for this turn")),
                        ));
                    }
                }
            }

            // Per-user credentials (forgejo #118): D0 -> resolve -> broker-origin check -> mint, BEFORE the identity and
            // delegation mints; every refusal returns here, before `record_outcome`. Principal, turn id and origin come
            // from the pinned `TurnContext`, never from `arguments`.
            let user_creds = if upstream {
                None
            } else {
                match capability_user_credentials_coded(deps, keyring, ctx, capability, name, scope).await {
                    Ok(u) => u,
                    Err((code, failed)) => return Ok(DispatchResult::failed(code, failed)),
                }
            };

            // Identity comes from the pinned `TurnContext`, never from the model-supplied `arguments`.
            let token = if upstream {
                String::new()
            } else {
                match capability_call_identity(deps, keyring, ctx, capability, name).await {
                    Ok(t) => t,
                    Err(failed) => return Ok(DispatchResult::failed(failure::FailureCode::InternalError, failed)),
                }
            };

            // How long this call may take (the approval wait is over and is not part of it; docs/specs/2026-12-24-v2-long-running-tools.md LT11).
            let (effective, extended) = capability_call_timeout(deps, capability, raw_tool_name, bounds);

            // A mint failure fails only this call, model-visibly, with a fixed message (no internals). The token outlives exactly the call.
            let (delegation, _call) = if upstream {
                (None, None)
            } else {
                match capability_call_delegation(deps, keyring, ctx, capability, name, effective, scope) {
                    Ok(d) => d,
                    Err(failed) => return Ok(failed),
                }
            };

            // A transport error becomes an `isError` result to the model, not a turn error. Fail open per architecture §7.2.
            let epoch = deps.health.epoch(&capability.name);
            let mut call_ctx = capability_call_context(upstream, ctx, tool_use_id, window, meta.group_size, user_creds.as_ref(), tasks_allowed_hint(deps, ctx, capability, upstream).await);
            call_ctx.call_timeout = Some(effective);
            call_ctx.progress_task = bounds.background_task;
            // Direct keeps today's `call_tool_with_meta` call EXACTLY; only a broker target uses the new surface (no delegation, no
            // user credentials: `None, None`).
            let called = match &target {
                McpTarget::Direct { endpoint } => {
                    deps.capabilities
                        .call_tool_with_meta(
                            endpoint,
                            &token,
                            raw_tool_name,
                            arguments,
                            delegation.as_deref(),
                            user_creds.as_ref().map(|u| &u.token),
                            &call_ctx,
                        )
                        .await
                }
                McpTarget::Broker { .. } => {
                    deps.capabilities
                        .call_tool_at(&target, &token, raw_tool_name, arguments, None, None, &call_ctx)
                        .await
                }
            };
            // Spec 9.1 site 2: a response (even `isError: true`) is a success signal; user-specific errors are ignored.
            deps.health
                .record_outcome(&capability.name, epoch, Source::Call, &called);
            match called {
                Ok(outcome) => {
                    let result_meta = if upstream { None } else { outcome.meta.as_ref() };
                    let mut failure = outcome.result.is_error.then_some(failure::FailureCode::CapabilityError);
                    // C5: validate `structuredContent` against the listed `outputSchema`; render a structured-only result as one JSON text block.
                    let (mut value, mismatch) = crate::capability::structured::finish_and_render(&capability.name, raw_tool_name, outcome.result, tool.output_schema.as_ref(), &tool.output_check);
                    failure = if mismatch { Some(failure::FailureCode::CapabilityError) } else { failure };
                    // G5b: a SUCCESSFUL result may carry a task handle in `_meta`. Hooks
                    // (`hooks.rs`) and the gateway's nested `/mcp` calls keep `call_tool`, which drops
                    // it, so only this model-visible call can start a task.
                    // A subagent run never starts a capability task (F8): the marker is ignored, once, with a WARN.
                    if ctx.agent_run().is_some() {
                        if result_meta.is_some_and(|m| m.get(crate::task::META_KEY).is_some()) {
                            tracing::warn!(
                                capability = %capability.name, tool = %raw_tool_name, run = ?ctx.agent_run(),
                                "a capability result inside a subagent run carried a task handle: ignored"
                            );
                        }
                    } else {
                        failure = crate::task::attach_task(deps, ctx, capability, &mut value, result_meta, raw_tool_name).await.or(failure);
                    }
                    apply_truncation_marker(&mut value, result_meta);
                    // A broker refusal the capability relayed (`secret_missing`, `binding_mismatch`) gains the same
                    // `/secret <name>` hint a tool Job result gets, and is `credential_required`.
                    let broker_refused = failure.is_some()
                        && user_creds.as_ref().is_some_and(|u| !u.names.is_empty())
                        && crate::secrets::resolve::broker_refusal_code(&value).is_some();
                    let value = match &user_creds {
                        Some(u) => crate::secrets::resolve::map_broker_codes(
                            value,
                            &crate::jobs::ServiceGrant {
                                per_user_names: u.names.clone(),
                                ..Default::default()
                            },
                        ),
                        None => value,
                    };
                    if broker_refused {
                        failure = Some(failure::FailureCode::CredentialRequired);
                    }
                    Ok(DispatchResult::of(value, failure))
                }
                Err(e) => {
                    tracing::warn!(error = ?e, capability = %capability.name, tool = %raw_tool_name, "capability tool call failed");
                    let (code, text) = capability_failure(&e, &capability.name, name, effective, extended);
                    Ok(DispatchResult::failed(code, error_result(&text)))
                }
            }
        }
    }
}

/// The capability's own JSON-RPC message as model text: control characters (`\x00`-`\x1f`, `\x7f`) become
/// spaces, and it is at most `RPC_MESSAGE_MAX_CHARS` characters (the last is `…` when clipped).
const RPC_MESSAGE_MAX_CHARS: usize = 2_000;
fn clip_rpc_message(m: &str) -> String {
    let clean = |c: char| if c.is_ascii_control() { ' ' } else { c };
    if m.chars().count() <= RPC_MESSAGE_MAX_CHARS {
        return m.chars().map(clean).collect();
    }
    let mut out: String = m.chars().take(RPC_MESSAGE_MAX_CHARS - 1).map(clean).collect();
    out.push('…');
    out
}

fn elapsed_ms(started: std::time::Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Phase 1 of a call: everything from the `TASK_RESULT_TOOL` check through the approval gate (`admit_tool_call`), as a `Prepared`.
/// `failed` is the segment's short-circuit flag: once any admission has returned `Err` it is set, and every later admission of the
/// segment yields `Skipped` without consuming quota, running a guard or starting anything. The clock of the call's `duration_ms` starts
/// here, so time spent queued behind earlier admissions is never counted.
async fn admit_call<'a>(env: CallEnv<'a>, failed: &std::sync::atomic::AtomicBool, call: CallRef<'a>) -> Prepared<'a> {
    use std::sync::atomic::Ordering;
    if failed.load(Ordering::SeqCst) {
        return Prepared::Skipped { call };
    }
    let started = std::time::Instant::now();
    let (_, tool_source) = metrics::tool_identity(env.visible, call.name);
    // HA-D2 owner admission: one check at the top covers the call's quota consume and every audit row of its admission; a
    // turn that was fenced or whose lease clock is stale consumes and records nothing.
    if let Err(fenced) = durable::admit(env.deps, env.ctx) {
        failed.store(true, Ordering::SeqCst);
        return Prepared::Failed { call, error: fenced.into(), duration_ms: elapsed_ms(started) };
    }
    // FIRST, before quota and guards: once the batch parked, nothing more is admitted, and nothing is consumed for it.
    if env.parked.is_some_and(|cell| cell.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()) {
        return Prepared::Refused {
            call,
            kind: metrics::RefusalKind::Policy,
            result: error_result(NOT_RUN_WAITING_TEXT),
            code: failure::FailureCode::ApprovalDeclined,
            refused_by: None,
            tool_source,
            duration_ms: elapsed_ms(started),
        };
    }
    let admitted = admit_tool_call(
        env.deps,
        env.ctx,
        env.visible,
        call.name,
        call.arguments.clone(),
        call.id,
        call.rationale,
        env.approvals,
        env.guard_authz,
        env.run_gate,
        env.parked,
    )
    .await;
    match admitted {
        Ok(Ok(admitted)) => Prepared::Admitted {
            call,
            admitted,
            tool_source,
            started,
        },
        Ok(Err(AdmitStop::Refused((kind, result, code, refused_by)))) => Prepared::Refused {
            call,
            kind,
            result,
            code,
            refused_by,
            tool_source,
            duration_ms: elapsed_ms(started),
        },
        Ok(Err(AdmitStop::Parked)) => Prepared::Parked { call },
        Err(error) => {
            failed.store(true, Ordering::SeqCst);
            Prepared::Failed { call, error, duration_ms: elapsed_ms(started) }
        }
    }
}

/// Phase 2 of a call, any source: dispatch (`dispatch_tool_call`, which keeps the built-in's `&mut TurnRichState`), then the result
/// guard. A serial segment awaits this directly.
async fn execute_call<'a>(
    env: CallEnv<'a>,
    rich: &mut rich::TurnRichState,
    prepared: Prepared<'a>,
    dispatched: &std::sync::atomic::AtomicBool,
) -> CallDone {
    execute_with(env, prepared, dispatched, |tool, arguments, call, admission, facts, scope| async move {
        if let ToolSource::Agent { mode } = &tool.source {
            return agent_arm(env, tool, *mode, admission).await;
        }
        dispatch_tool_call(
            env.deps,
            env.ctx,
            tool,
            call.name,
            arguments,
            env.meta,
            call.id,
            env.owned_blobs,
            env.resolved,
            env.window,
            env.model,
            rich,
            facts,
            CallBounds::of(&env),
            &scope,
        )
        .await
    })
    .await
}

/// The agent arm of dispatch, chosen inside the `execute_call` / `execute_external` closures (where the parent's `env` is in scope).
/// Foreground runs the loop; background only creates the task and a `pending` run (the agent pass of a task tick starts it). Boxed because the run's own calls come back
/// through `execute_call` (type-level recursion), and `BoxFuture` at a concrete lifetime keeps it `Send` for the parallel segment.
fn agent_arm<'a>(
    env: CallEnv<'a>,
    tool: &'a VisibleTool,
    mode: tools::AgentToolMode,
    admission: Option<agent::AgentAdmission>,
) -> futures::future::BoxFuture<'a, anyhow::Result<DispatchResult>> {
    Box::pin(async move {
        match mode {
            tools::AgentToolMode::Foreground => agent::dispatch_foreground(env, tool, admission).await,
            tools::AgentToolMode::Background => agent::dispatch_background(env.deps, env.ctx, admission).await,
        }
    })
}

/// Phase 2 for a registry or capability call: the same body as `execute_call`, but it takes no `&mut` turn state, so it can sit inside
/// the parallel segment's stream. A built-in reaching it is an internal error (a built-in is never eligible).
async fn execute_external<'a>(env: CallEnv<'a>, prepared: Prepared<'a>, dispatched: &std::sync::atomic::AtomicBool) -> CallDone {
    execute_with(env, prepared, dispatched, |tool, arguments, call, admission, facts, scope| async move {
        if let ToolSource::Agent { mode } = &tool.source {
            return agent_arm(env, tool, *mode, admission).await;
        }
        dispatch_external_tool_call(
            env.deps,
            env.ctx,
            tool,
            call.name,
            arguments,
            env.meta,
            call.id,
            env.owned_blobs,
            env.resolved,
            env.window,
            facts,
            CallBounds::of(&env),
            &scope,
        )
        .await
    })
    .await
}

/// The body both entry points share. For an `Admitted` call only, `dispatched` is set first (the failure path tells a sibling that was
/// dispatched from one that never started); a `Refused`, `Failed` or `Skipped` item sets nothing and dispatches nothing.
async fn execute_with<'a, F, Fut>(
    env: CallEnv<'a>,
    prepared: Prepared<'a>,
    dispatched: &std::sync::atomic::AtomicBool,
    dispatch: F,
) -> CallDone
where
    F: FnOnce(&'a VisibleTool, serde_json::Value, CallRef<'a>, Option<agent::AgentAdmission>, AdmittedFacts, kubeclaw_broker::ScopeClaim) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<DispatchResult>>,
{
    match prepared {
        Prepared::Admitted { call, admitted, tool_source, started } => {
            let Admitted { tool, arguments, rewritten_by, agent, facts, scope } = admitted;
            // D8: an inner call holds one permit of its turn's inner semaphore from after admission until its execution (dispatch and
            // result guard) completes. `settle` never waits on a permit, so a finished sibling parked in the stream cannot deadlock.
            // `started` was taken at admission, so `duration_ms` includes the wait for an inner permit.
            // N4: a `run_agent` call (an `Agent` source) takes NO permit: it holds nothing while its child run executes, so a child's own
            // calls (which take permits of the same semaphore) can never wait on a permit its parent holds. D8 still caps concurrent inner
            // tool calls per turn, because the child's calls are the ones that hold permits.
            let _permit = if matches!(tool.source, ToolSource::Agent { .. }) { None } else { inner_permit(env.deps, env.ctx).await };
            // O10: STARTED just before execution, after admission and any approval; `arguments` here are the model's, after the
            // rationale strip and any hook rewrite, and dispatch (grant and credential resolution) has not run yet.
            // Set before STARTED, so a call that got its STARTED always counts as dispatched.
            dispatched.store(true, std::sync::atomic::Ordering::SeqCst);
            // The activity hub sees every STARTED, whatever the channel's tool-activity level (a disabled tap publishes nothing).
            env.tap.tool_started(
                call.id,
                tool_call_index(env, call.idx),
                call.name,
                call.rationale,
                &arguments,
            );
            if let Some(activity) = env.activity {
                // An admitted call's name is in the visible list (or the platform's task-result marker), so it needs only sanitising;
                // `post_call` and `settle` derive the same value from the call's source for FINISHED (blank when unknown).
                let visible_name = failure::sanitize_tool_name(call.name);
                activity.started(env.deps, env.ctx, env.call_base, call.idx, &visible_name, &arguments).await;
            }
            let dispatch_result = dispatch(tool, arguments, call, agent, facts, scope).await;
            finish_call(
                env,
                call,
                tool,
                tool_source,
                rewritten_by,
                started,
                dispatch_result,
            )
            .await
        }
        Prepared::Refused {
            call,
            kind,
            result,
            code,
            refused_by,
            tool_source,
            duration_ms,
        } => CallDone::Ready(Executed {
            idx: call.idx,
            result,
            record: metrics::ToolRecord {
                source: tool_source,
                outcome: metrics::outcome_label(metrics::ToolPath::Refused(kind)),
            },
            passed: false,
            failure: Some(code),
            refused_by,
            duration_ms,
            withheld_read: false,
            agent_deliveries: Vec::new(),
            filtered: crate::output_rules::Filtered::None,
            job_id: None,
            declares_egress: false,
        }),
        Prepared::Failed { call, error, duration_ms } => CallDone::Failed { idx: call.idx, error, duration_ms },
        Prepared::Skipped { call } => CallDone::Skipped { idx: call.idx },
        Prepared::Parked { .. } => CallDone::Parked,
    }
}

/// D8: the permit an inner (subagent run) call holds while it executes; `None` for a turn's own call or when the turn is not live. The
/// semaphore's `Arc` is cloned out of `LiveTurns`' std mutex before the await.
async fn inner_permit(deps: &TurnDeps, ctx: &TurnContext) -> Option<tokio::sync::OwnedSemaphorePermit> {
    if !matches!(ctx.kind, TurnKind::AgentRun { .. }) {
        return None;
    }
    let Some(semaphore) = deps.live_turns.inner_semaphore(&ctx.turn_id.0) else {
        tracing::warn!(turn_id = %ctx.turn_id.0, "an inner call runs without a permit: its turn is not live");
        return None;
    };
    match semaphore.acquire_owned().await {
        Ok(permit) => Some(permit),
        Err(_) => {
            tracing::warn!(turn_id = %ctx.turn_id.0, "an inner call runs without a permit: the turn's inner semaphore is closed");
            None
        }
    }
}

/// After dispatch: the rewrite note, then the result guard (it sees the RAW result, before `normalize_tool_content` stages any rich
/// content). Its notices go straight to the trail at this call's position, so they survive a cancel that drops the rest of the body.
async fn finish_call(
    env: CallEnv<'_>,
    call: CallRef<'_>,
    tool: &VisibleTool,
    tool_source: metrics::ToolSourceLabel,
    rewritten_by: Option<String>,
    started: std::time::Instant,
    dispatched: anyhow::Result<DispatchResult>,
) -> CallDone {
    let DispatchResult { result, failure, agent_run, agent_notices, agent_deliveries, job_id, declares_egress, core_note } = match dispatched {
        Ok(d) => d,
        Err(error) => return CallDone::Failed { idx: call.idx, error, duration_ms: elapsed_ms(started) },
    };
    // The note is added first: a schedule that was created is told to the user even when a later step of this call fails.
    if let Some(n) = core_note {
        env.trail.add_core_note(*n);
    }
    // The typed classification of the call as the tool returned it: a rule never changes it (a withheld result is still the tool's own
    // outcome in the metric).
    let original_is_error = hooks::result_is_error(&result);
    // The tool output rules run on the RAW result, before the rewrite note and before any guard: a guard, the model, the channel, the
    // activity stream and the stored row see only what survives them. A withhold is the fixed text; a drop rule removes the rich blocks.
    let rules = env.deps.turn_control.output_rules();
    let subject = crate::task::store_result::AuditSubject {
        principal: Some(env.ctx.principal.0),
        subject: format!("turn:{}", env.ctx.turn_id.0),
        tool: Some(call.name.to_string()),
        agent_run: env.ctx.agent_run(),
    };
    let applied = rules.apply(result, crate::output_rules::Shape::McpResult, Some(call.name)).await;
    // The rule counters and audit rows are written only under owner admission (a fenced turn ends `Fenced` at the next check).
    if durable::admit(env.deps, env.ctx).is_ok() {
        crate::task::store_result::record_pass(&env.deps.pool, Some(call.name), &applied.hits, applied.overrun, &subject).await;
    }
    let mut filtered = applied.filtered;
    let dropped_rich = applied.dropped_rich;
    let mut result = applied.value;
    // The note is part of the result the guards see: it leads the content before rich normalisation and before `on_tool_result` runs,
    // so a result guard sees it. It is core text and is never scanned. History keeps the model's original `tool_use` (it was appended
    // before the loop).
    if let Some(by) = &rewritten_by {
        hooks::prepend_modified_note(&mut result, by);
    }
    let (source, capability, raw_tool) = match &tool.source {
        ToolSource::Builtin(_) | ToolSource::Agent { .. } => (hooks::ToolResultSource::Builtin, None, None),
        ToolSource::Registry(_) => (hooks::ToolResultSource::Registry, None, None),
        ToolSource::Capability { capability, raw_tool_name } => {
            (hooks::ToolResultSource::Capability, Some(capability.name.as_str()), Some(raw_tool_name.as_str()))
        }
        ToolSource::Sandbox(_) => (hooks::ToolResultSource::Sandbox, None, None),
    };
    let hook_call = hooks::ToolResultCall {
        tool: call.name,
        source,
        capability,
        raw_tool,
        tool_use_id: call.id,
        result: &result,
        max_response_bytes: context::response_budget_bytes(env.window, env.meta.group_size),
        filtered: filtered != crate::output_rules::Filtered::None,
    };
    let guarded = match hooks::run_tool_result_hooks(env.deps, env.ctx, &hook_call, env.guard_authz).await {
        Ok(g) => g,
        Err(error) => return CallDone::Failed { idx: call.idx, error, duration_ms: elapsed_ms(started) },
    };
    // D7: inside a run this is the run's own trail; `run` hands its notices to its caller, which delivers them.
    let pos = (env.batch, u32::try_from(call.idx).unwrap_or(u32::MAX));
    env.trail.add_notices(guarded.notices, pos);
    // D7: the run's own notices come second: on an equal position the first added wins, so the parent's notice beats the run's.
    env.trail.add_notices(agent_notices, pos);
    // A guard's replacement text is a second filter pass (the guard could echo what the first pass left); a withhold from either wins.
    let (verdict, replacement_filtered) =
        filter_replacement(rules, env.deps, env.ctx, Some(call.name), &subject, guarded.verdict).await;
    filtered = filtered.max(replacement_filtered);
    let withheld = matches!(verdict, hooks::ToolResultVerdict::Withheld(_)) || filtered == crate::output_rules::Filtered::Withheld;
    let outcome = metrics::outcome_label(metrics::ToolPath::Dispatched { original_is_error, withheld });
    let passed = matches!(verdict, hooks::ToolResultVerdict::Pass) && filtered != crate::output_rules::Filtered::Withheld && !dropped_rich;
    let mut result = hooks::apply_verdict(result, verdict);
    // Whenever the combined outcome is a withhold, what the model and the stored row get is the fixed withheld form, even when a
    // guard answered `Replaced` over a result a rule had already withheld.
    if filtered == crate::output_rules::Filtered::Withheld {
        result = crate::output_rules::withheld_value(crate::output_rules::Shape::McpResult);
    }
    if let Some(by) = &rewritten_by {
        hooks::prepend_modified_note(&mut result, by);
    }
    if let Some(run) = agent_run {
        // D4: what `admin:agent_runs` shows is what the parent model was allowed to see: the text AFTER the rules and the guard's verdict.
        // Derived from a result both already filtered: no second scan (and no second count).
        let text = agent::guarded_preview_text(&result);
        if let Err(error) = crate::task::store_result::set_preview_prefiltered(&env.deps.pool, run, None, &text).await {
            tracing::warn!(?error, %run, "could not store the guarded preview of a foreground subagent run");
        }
    }
    CallDone::Ready(Executed {
        idx: call.idx,
        result,
        record: metrics::ToolRecord { source: tool_source, outcome },
        passed,
        failure,
        refused_by: None,
        duration_ms: elapsed_ms(started),
        // A guard that withheld or replaced a read_attachment result also withholds its bytes (clarification 5). Only that built-in's
        // own tool_use_id: a capability's result never staged attachment media, so there is nothing to refund.
        withheld_read: call.name == attachment_tools::READ_ATTACHMENT_TOOL && !passed,
        // A5: withheld, rewritten and held results forward nothing: the buffer is dropped here.
        agent_deliveries: if passed { agent_deliveries.into_vec() } else { Vec::new() },
        filtered,
        job_id,
        declares_egress,
    })
}

/// The second filter pass over a guard's `Replaced(text)` (spec 8.1 step 5, 8.5): a withhold outcome becomes `Withheld(WITHHELD)`
/// (never a replacement that keeps the original text), a redaction a `Replaced` of the filtered text. `Pass` and `Withheld` verdicts
/// carry no scannable guard text and come back as they are. Returns the verdict and what this pass found.
async fn filter_replacement(
    rules: &crate::output_rules::OutputRules,
    deps: &TurnDeps,
    ctx: &TurnContext,
    tool: Option<&str>,
    subject: &crate::task::store_result::AuditSubject,
    verdict: hooks::ToolResultVerdict,
) -> (hooks::ToolResultVerdict, crate::output_rules::Filtered) {
    use crate::output_rules::{Filtered, Shape, WITHHELD};
    let hooks::ToolResultVerdict::Replaced(text) = verdict else {
        return (verdict, Filtered::None);
    };
    let applied = rules.apply(serde_json::Value::String(text), Shape::Plain, tool).await;
    if durable::admit(deps, ctx).is_ok() {
        crate::task::store_result::record_pass(&deps.pool, tool, &applied.hits, applied.overrun, subject).await;
    }
    let verdict = match (applied.filtered, applied.value) {
        (Filtered::Withheld, _) => hooks::ToolResultVerdict::Withheld(WITHHELD.to_string()),
        (_, serde_json::Value::String(t)) => hooks::ToolResultVerdict::Replaced(t),
        (_, _) => hooks::ToolResultVerdict::Withheld(WITHHELD.to_string()),
    };
    (verdict, applied.filtered)
}

/// Phase 3 of a call, serial and in call order: the metric and typed failure (recorded BEFORE the row is persisted, so a persist
/// failure still carries them), the withheld media, `normalize_tool_content` (which mutates the turn's deliveries and links), the
/// `read_attachment` label, then the `tool` row. An `Err` is the failed persist of the real result.
async fn post_call(
    env: CallEnv<'_>,
    call: CallRef<'_>,
    mut done: Executed,
    ctxw: &mut LoadedContext,
    rich: &mut rich::TurnRichState,
    images_enabled: bool,
) -> anyhow::Result<()> {
    let (reported_name, _) = metrics::tool_identity(env.visible, call.name);
    // The typed `tool` is the empty string unless the name is in this turn's visible list (a model-invented name is model text).
    let typed_tool = if matches!(done.record.source, metrics::ToolSourceLabel::Unknown) { "" } else { call.name };
    env.trail.metrics().record_tool(reported_name.clone(), done.record.source, done.record.outcome, done.duration_ms);
    let capability = metrics::capability_of(env.visible, call.name);
    metrics::observe_tool_call(done.record.source, capability, done.record.outcome, done.duration_ms as f64 / 1000.0);
    if let Some(code) = done.failure {
        env.trail.record_failure(typed_tool, code);
    }
    if done.withheld_read {
        rich.discard_tool_media(call.id);
    }
    // Anthropic's real content-block array for a tool result: a `tool_result` block naming the `tool_use_id` it answers. `wire_role`
    // (llm/anthropic.rs) already collapses `Role::Tool` to `"user"` on the wire.
    let mut normalized = rich::normalize_tool_content(call.id, &done.result, rich, images_enabled);
    // A5: the stored row for a read that attached media is the neutral label, never the JSON or any bytes.
    if call.name == attachment_tools::READ_ATTACHMENT_TOOL && done.passed {
        if let Some(label) = attachment_tools::persisted_label(&done.result) {
            normalized.text = label;
        }
    }
    // A6: serial and in call order, so the parent's cap is deterministic. The model is told only what really happened, no names.
    // Taken, so the buffered bytes (up to 10 MiB) are freed before the transcript await.
    for blob in std::mem::take(&mut done.agent_deliveries) {
        let line = if rich.offer_delivery(&blob.mime, &blob.bytes) {
            rich::user_only_placeholder(&blob.mime, blob.bytes.len())
        } else {
            rich::WITHHELD_TEXT.to_string()
        };
        normalized.text.push('\n');
        normalized.text.push_str(&line);
    }
    let egress_denied = tag_egress(&env, &done, &mut normalized.text).await;
    let egress_reasons = egress_denied.as_ref().map(egress_tag::reasons).unwrap_or_default();
    env.tap.tool_finished(
        call.id,
        tool_call_index(env, call.idx),
        typed_tool,
        done.failure,
        done.refused_by,
        &normalized.text,
        done.filtered,
        egress_denied.as_ref(),
    );
    // O10: FINISHED, serial and in call order; the text is the guard-vetted result the model sees (cut by the frame builder).
    if let Some(activity) = env.activity {
        activity
            .finished(
                env.deps,
                env.ctx,
                channel_output::Finished {
                    base: env.call_base,
                    position: call.idx,
                    tool: &failure::sanitize_tool_name(typed_tool),
                    reported_tool: &reported_name,
                    failure: done.failure,
                    result_text: &normalized.text,
                    egress_denied_reasons: &egress_reasons,
                },
            )
            .await;
    }
    let tool_content = serde_json::json!([tool_result_block(call.id, &normalized.text, normalized.is_error)]);
    use anyhow::Context as _;
    let tool_id = env.transcript.append(env.deps, "tool", &tool_content, None)
        .await
        .context("persisting a real tool_result")?;
    ctxw.messages.push(StoredMessage { id: tool_id, role: StoreRole::Tool, content: tool_content, prompt_tokens: None, sender_principal_id: None, sender_username: None, sender_native_identity: None });
    Ok(())
}

/// E2 (V8, V9): a FAILED dispatched Job is tagged with the broker's refusals for it. The note (fixed phrases only) goes on its own line at the
/// end of the result text, so the tap detail, the channel text and the stored row agree. The wait for the broker's events applies only to a tool
/// that declares egress and did not time out (a timed-out Job gets one query). Best effort: no events or a store error leave the text as it was.
async fn tag_egress(env: &CallEnv<'_>, done: &Executed, text: &mut String) -> Option<kubeclaw_store::egress::DeniedSummary> {
    let (Some(job), Some(code)) = (done.job_id, done.failure) else {
        return None;
    };
    let wait = done.declares_egress && code != failure::FailureCode::ToolTimedOut;
    let found = egress_tag::lookup(&env.deps.pool, job, env.deps.egress_tag_grace, wait).await?;
    egress_tag::append_note(text, &found);
    Some(found)
}

/// A call that ended in an infrastructure `Err`: one `Error` tool metric for it, with the duration from the start of its own admission.
fn record_failed_call(env: CallEnv<'_>, name: &str, duration_ms: u64) {
    let (reported_name, tool_source) = metrics::tool_identity(env.visible, name);
    env.trail.metrics().record_tool(reported_name, tool_source, metrics::ToolOutcomeLabel::Error, duration_ms);
    let capability = metrics::capability_of(env.visible, name);
    metrics::observe_tool_call(tool_source, capability, metrics::ToolOutcomeLabel::Error, duration_ms as f64 / 1000.0);
}

/// Takes one finished call through the post phase, or turns its failure into `(index, error)` for `end_batch_on_failure`.
async fn settle(
    env: CallEnv<'_>,
    calls: &[ModelCall],
    done: CallDone,
    ctxw: &mut LoadedContext,
    rich: &mut rich::TurnRichState,
    images_enabled: bool,
) -> Result<(), (usize, anyhow::Error)> {
    match done {
        CallDone::Ready(executed) => {
            let call = CallRef::of(calls, executed.idx);
            post_call(env, call, executed, ctxw, rich, images_enabled).await.map_err(|e| (call.idx, e))
        }
        CallDone::Failed { idx, error, duration_ms } => {
            record_failed_call(env, &calls[idx].name, duration_ms);
            // The hub gets the same FINISHED, whether or not the call got a STARTED (an admission failure has none).
            {
                let (_, source) = metrics::tool_identity(env.visible, &calls[idx].name);
                let typed = if matches!(source, metrics::ToolSourceLabel::Unknown) {
                    ""
                } else {
                    calls[idx].name.as_str()
                };
                env.tap.tool_finished(
                    &calls[idx].id,
                    tool_call_index(env, idx),
                    typed,
                    Some(failure::FailureCode::InternalError),
                    None,
                    "",
                    crate::output_rules::Filtered::None,
                    None,
                );
            }
            // O10: an infrastructure failure still closes the call's STARTED (when there was one) with a FINISHED, not ok.
            if let Some(activity) = env.activity {
                let (reported, source) = metrics::tool_identity(env.visible, &calls[idx].name);
                let typed = if matches!(source, metrics::ToolSourceLabel::Unknown) { "" } else { calls[idx].name.as_str() };
                activity
                    .finished(
                        env.deps,
                        env.ctx,
                        channel_output::Finished {
                            base: env.call_base,
                            position: idx,
                            tool: &failure::sanitize_tool_name(typed),
                            reported_tool: &reported,
                            failure: Some(failure::FailureCode::InternalError),
                            result_text: "",
                            egress_denied_reasons: &[],
                        },
                    )
                    .await;
            }
            Err((idx, error))
        }
        CallDone::Skipped { idx } => Err((idx, anyhow::anyhow!("tool call {idx} was skipped although no earlier call failed"))),
        // The parked call gets no result row; the park transaction stores the batch.
        CallDone::Parked => Ok(()),
    }
}

/// Which calls of a reply may overlap their siblings: none when the deployment runs one call at a time (`concurrency` 1).
pub(crate) fn call_eligibility(deps: &TurnDeps, visible: &[VisibleTool], calls: &[ModelCall], concurrency: usize) -> Vec<bool> {
    if concurrency > 1 {
        schedule::eligibility(deps.jobs.as_ref(), visible, calls.iter().map(|c| c.name.as_str()))
    } else {
        vec![false; calls.len()]
    }
}

/// The calls of one reply of a turn, as segments: a maximal run of opted-in calls is a parallel segment, every other call a serial one of
/// its own (a run of one takes the plain serial path, spec 7). A call that fails ends the batch (`end_batch_on_failure`) with its error.
async fn drive_turn_batch(
    env: CallEnv<'_>,
    calls: &[ModelCall],
    ctxw: &mut LoadedContext,
    rich: &mut rich::TurnRichState,
    images_enabled: bool,
) -> anyhow::Result<()> {
    let dispatched: Vec<std::sync::atomic::AtomicBool> = calls.iter().map(|_| std::sync::atomic::AtomicBool::new(false)).collect();
    let concurrency = env.deps.turn_control.tool_concurrency();
    let eligible = call_eligibility(env.deps, env.visible, calls, concurrency);
    for segment in schedule::partition_segments(&eligible) {
        let range = segment.start..segment.end;
        let driven = if segment.parallel && range.len() > 1 {
            drive_parallel_segment(env, calls, range, concurrency, &dispatched, ctxw, rich, images_enabled).await
        } else {
            drive_serial_segment(env, calls, range, &dispatched, ctxw, rich, images_enabled).await
        };
        if let Err((idx, error)) = driven {
            return Err(end_batch_on_failure(env, ctxw, calls, idx, error, &dispatched).await);
        }
    }
    Ok(())
}

/// A serial segment: any non-eligible call, every built-in, every gated call, and every segment when the concurrency is 1. No stream:
/// each call awaits `admit_call`, `execute_call` and `post_call` in turn, so no borrow overlaps and the built-in's `&mut rich` and the
/// post phase's `&mut rich` do not conflict.
async fn drive_serial_segment(
    env: CallEnv<'_>,
    calls: &[ModelCall],
    range: std::ops::Range<usize>,
    dispatched: &[std::sync::atomic::AtomicBool],
    ctxw: &mut LoadedContext,
    rich: &mut rich::TurnRichState,
    images_enabled: bool,
) -> Result<(), (usize, anyhow::Error)> {
    for idx in range {
        let call = CallRef::of(calls, idx);
        let never_failed = std::sync::atomic::AtomicBool::new(false);
        let prepared = admit_call(env, &never_failed, call).await;
        let done = execute_call(env, rich, prepared, &dispatched[idx]).await;
        settle(env, calls, done, ctxw, rich, images_enabled).await?;
    }
    Ok(())
}

/// The two stages of a parallel segment as named functions with ONE lifetime, boxed (`BoxFuture` is `Send` at a concrete lifetime).
fn admit_stage<'a>(
    env: CallEnv<'a>,
    failed: &'a std::sync::atomic::AtomicBool,
    calls: &'a [ModelCall],
    idx: usize,
) -> futures::future::BoxFuture<'a, Prepared<'a>> {
    Box::pin(admit_call(env, failed, CallRef::of(calls, idx)))
}

fn execute_stage<'a>(
    env: CallEnv<'a>,
    dispatched: &'a [std::sync::atomic::AtomicBool],
    prepared: Prepared<'a>,
) -> futures::future::BoxFuture<'a, CallDone> {
    let idx = prepared.idx();
    Box::pin(execute_external(env, prepared, &dispatched[idx]))
}

/// A parallel segment (only eligible calls, so never a built-in): admission is serial in call order, execution is concurrent up to
/// `concurrency` calls, and the post phase is serial in call order. It is the `iter.then(admit).map(execute).buffered(n)` pipeline of
/// docs/specs/2026-11-08-v2-parallel-tool-calls.md 7.2 written out by hand over a `FuturesOrdered`, because rustc cannot prove a future
/// holding those combinators `Send` inside the `tokio::spawn`ed `handle_inbound` ("implementation of `Send` is not general enough");
/// the rule is the same: the next admission starts when none is in progress and fewer than `n` results are pending. No `tokio::spawn`:
/// everything lives in this future, so dropping it (a failure here, or a cancel dropping the whole turn body) drops every in-flight call,
/// which deletes its Job and sends MCP `notifications/cancelled`. The stages capture only the `Copy` `env` and shared slices, never `ctxw`
/// or `rich`, so `settle` takes them mutably between polls while the in-flight set is alive.
///
/// In-flight calls are not polled while a `settle` (the post phase) awaits: that is by design, since there is no spawn to keep them running.
#[allow(clippy::too_many_arguments)]
async fn drive_parallel_segment(
    env: CallEnv<'_>,
    calls: &[ModelCall],
    range: std::ops::Range<usize>,
    concurrency: usize,
    dispatched: &[std::sync::atomic::AtomicBool],
    ctxw: &mut LoadedContext,
    rich: &mut rich::TurnRichState,
    images_enabled: bool,
) -> Result<(), (usize, anyhow::Error)> {
    use futures::StreamExt;
    let width = concurrency.min(range.len()).max(1);
    if range.len() >= 2 {
        tracing::debug!(size = range.len(), concurrency = width, "parallel tool segment");
    }
    // set when an admission returns `Err`: every later admission of this segment then admits nothing (8.1)
    let failed = std::sync::atomic::AtomicBool::new(false);
    let failed = &failed;
    let mut next = range.start;
    let mut admitting: Option<futures::future::BoxFuture<'_, Prepared<'_>>> = None;
    let mut running: futures::stream::FuturesOrdered<futures::future::BoxFuture<'_, CallDone>> =
        futures::stream::FuturesOrdered::new();
    loop {
        // admission is serial: the next call is admitted only when no admission is in progress and fewer than `width` results are
        // pending (running, or finished and not yet yielded) -- exactly `buffered(width)`'s rule
        if admitting.is_none() && next < range.end && running.len() < width {
            admitting = Some(admit_stage(env, failed, calls, next));
            next += 1;
        }
        if admitting.is_none() && running.is_empty() {
            break;
        }
        tokio::select! {
            // both branches are polled in the same pass, so call j executes while call j+1 is being admitted
            prepared = async { admitting.as_mut().expect("guarded").await }, if admitting.is_some() => {
                admitting = None;
                running.push_back(execute_stage(env, dispatched, prepared));
            }
            Some(done) = running.next(), if !running.is_empty() => {
                // results are yielded in call order, so this is the post phase of the lowest pending call; an `Err` returns here and
                // drops `running` and `admitting`, which cancels every in-flight sibling
                settle(env, calls, done, ctxw, rich, images_enabled).await?;
            }
        }
    }
    Ok(())
}

/// A call failed (admission, dispatch or result-guard `Err`, or its real result could not be persisted): this batch is over. Give the
/// failing call and every call after it a synthetic result, so history never holds an unanswered `tool_use`, and hand back the error.
async fn end_batch_on_failure(
    env: CallEnv<'_>,
    ctxw: &mut LoadedContext,
    calls: &[ModelCall],
    failing: usize,
    error: anyhow::Error,
    dispatched: &[std::sync::atomic::AtomicBool],
) -> anyhow::Error {
    let ModelCall { id, name, .. } = &calls[failing];
    // Siblings AFTER the failing call that were dispatched get the "interrupted" text; the failing call itself, a call that never started
    // and every call of a later segment get the "failed" text. The notices of this batch above the failing position are dropped, matching
    // the interrupted results (earlier batches, the delivery path and `on_turn_post` are untouched).
    let interrupted: std::collections::HashSet<String> = calls
        .iter()
        .enumerate()
        .skip(failing + 1)
        .filter(|(i, _)| dispatched[*i].load(std::sync::atomic::Ordering::SeqCst))
        .map(|(_, c)| c.id.clone())
        .collect();
    env.trail.drop_notices_after(env.batch, u32::try_from(failing).unwrap_or(u32::MAX));
    // Follow-up #18: the assistant row is already persisted with a `tool_use` block for every id in `calls`. Left bare, this id and
    // every later one would have no paired `tool_result`, every later turn's `load_context` would hand the model an unanswered
    // `tool_use`, the Anthropic API rejects that, and the conversation would be wedged. The turn still fails, without a corpse.
    tracing::error!(
        error = ?error,
        turn_id = %env.ctx.turn_id.0,
        tool = %name,
        tool_use_id = %id,
        "tool call failed before completing its batch; persisting synthetic error results for this and any remaining tool_use ids"
    );
    persist_synthetic_error_results(env.deps, env.transcript, ctxw, &calls[failing..], &interrupted).await;
    // O10: a sibling that got its STARTED was cancelled with the batch and never reaches `post_call`: close it, so every STARTED is
    // followed by its FINISHED.
    env.tap.close_open_tools();
    if let Some(activity) = env.activity {
        activity.close_open(env.deps, env.ctx).await;
    }
    error
}

/// A SUCCESSFUL result the capability reports truncated (`_meta["kubeclaw/truncated"]`) gets one appended
/// text block saying so; an error result, a malformed marker or non-array `content` is left untouched.
fn apply_truncation_marker(value: &mut serde_json::Value, meta: Option<&serde_json::Value>) {
    if value["isError"] != serde_json::Value::Bool(false) {
        return;
    }
    let Some(omitted) = meta.and_then(crate::capability::truncation_omitted_bytes) else {
        return;
    };
    // `get_mut`, not `value["content"]`: indexing a missing key inserts a null.
    if let Some(content) = value.get_mut("content").and_then(|c| c.as_array_mut()) {
        content.push(serde_json::json!({
            "type": "text",
            "text": crate::capability::truncation_text(omitted),
        }));
    }
}

/// What a capability call sends when the capability declares `user_credentials`.
struct CapabilityUserCredentials {
    token: crate::capability::UserCredentialToken,
    /// `<name> -> <broker origin>/s/<service uuid>`; the non-secret `_meta["kubeclaw/user_services"]`.
    services: BTreeMap<String, String>,
    /// The resolved names, for `map_broker_codes`.
    names: Vec<String>,
}

impl CapabilityUserCredentials {
    /// Test constructor (the token is wrapped, names are the map's keys).
    #[cfg(test)]
    pub(crate) fn for_tests(token: &str, services: BTreeMap<String, String>) -> Self {
        let names = services.keys().cloned().collect();
        CapabilityUserCredentials {
            token: crate::capability::UserCredentialToken::new(token.to_string()),
            services,
            names,
        }
    }
}

// Manual Debug: the service names only. Nothing derived could ever print the token or a broker URL's path.
impl std::fmt::Debug for CapabilityUserCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CapabilityUserCredentials")
            .field("services", &self.names)
            .finish_non_exhaustive()
    }
}

/// Spec 2026-10-18 section 4 steps 1-3: D0, resolve, broker-origin check, mint. `Ok(None)` = nothing declared (the capability
/// behaves exactly as before: no query, no audit row). EVERY `Err` is a model-visible refusal and the caller returns it BEFORE
/// `record_outcome`, so a user-specific refusal never touches capability health.
async fn capability_user_credentials(
    deps: &TurnDeps,
    keyring: &KeyRing,
    ctx: &TurnContext,
    capability: &kubeclaw_store::capability::CapabilityRow,
    tool: &str,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Result<Option<CapabilityUserCredentials>, serde_json::Value> {
    capability_user_credentials_coded(deps, keyring, ctx, capability, tool, scope)
        .await
        .map_err(|(_, refusal)| refusal)
}

/// `capability_user_credentials` with the typed classification of each refusal (spec 4.3): a D0 deny is `not_permitted`; a
/// resolve refusal is `from_resolve_error`; "user credentials unavailable for this turn" is `credential_required`.
async fn capability_user_credentials_coded(
    deps: &TurnDeps,
    keyring: &KeyRing,
    ctx: &TurnContext,
    capability: &kubeclaw_store::capability::CapabilityRow,
    tool: &str,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Result<Option<CapabilityUserCredentials>, (failure::FailureCode, serde_json::Value)> {
    use failure::FailureCode as F;
    let refusal = |text: String| error_result(&text);
    if capability.user_credentials.is_empty() {
        return Ok(None);
    }
    let unavailable = || {
        (
            F::CredentialRequired,
            refusal(format!(
                "capability tool {tool} could not be called: user credentials unavailable for this turn"
            )),
        )
    };
    let declared: Vec<String> = required::declared_credentials(&capability.user_credentials).into_iter().map(str::to_string).collect();
    // 1. D0, as for tool Jobs: every distinct name is checked (so every decision is audited); any deny fails the call.
    let mut denied: Vec<&str> = Vec::new();
    for id in &declared {
        match authorize_credential(deps.policy.as_ref(), ctx, id).await {
            Ok(true) => {}
            Ok(false) => denied.push(id.as_str()),
            Err(e) => {
                tracing::error!(error = ?e, capability = %capability.name, "credential authorization failed");
                return Err(unavailable());
            }
        }
    }
    if !denied.is_empty() {
        return Err((
            F::NotPermitted,
            refusal(format!(
                "capability tool {tool} is not permitted to use credential(s) {} for this principal",
                denied.join(", ")
            )),
        ));
    }
    // 2. Resolve with the tool-Job refusal rules; the first refusal fails the whole call.
    let rdeps = crate::secrets::resolve::ResolveDeps::new(&deps.pool, &deps.services);
    let resolved = crate::secrets::resolve::resolve_capability_user_credentials(
        &rdeps,
        ctx.principal.0,
        &ctx.origin,
        &declared,
    )
    .await
    .map_err(|e| (failure::from_resolve_error(&e), refusal(e.user_message())))?;
    // 3. A broker origin must be configured before anything is minted.
    let mut services = BTreeMap::new();
    for (name, d) in &resolved {
        let Some(url) = deps.services.service_url(d.id) else {
            let e = crate::secrets::resolve::ResolveError::Unavailable { name: name.clone() };
            return Err((failure::from_resolve_error(&e), refusal(e.user_message())));
        };
        services.insert(name.clone(), url);
    }
    let descriptors: Vec<_> = resolved.iter().map(|(_, d)| d.clone()).collect();
    let token = keyring
        .mint_user_credentials(
            &format!("capability:{}", capability.name),
            &ctx.principal.0.to_string(),
            &descriptors,
            &ctx.turn_id.0,
            kubeclaw_broker::USER_CREDENTIAL_TTL,
            scope,
        )
        .map_err(|e| {
            tracing::error!(error = ?e, capability = %capability.name, "minting user-credential token failed");
            if scope::is_mint_oversize(&e) {
                crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::MintOversize);
                return (F::ToolUnavailable, refusal(scope::SCOPE_MINT_REFUSAL.to_string()));
            }
            unavailable()
        })?;
    Ok(Some(CapabilityUserCredentials {
        token: crate::capability::UserCredentialToken::new(token),
        services,
        names: resolved.into_iter().map(|(n, _)| n).collect(),
    }))
}

/// The refusal of a call whose scoped credentials do not fit the token ceiling: never retried with an unscoped token.
fn scope_mint_refusal() -> DispatchResult {
    crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::MintOversize);
    DispatchResult::failed(failure::FailureCode::ToolUnavailable, error_result(scope::SCOPE_MINT_REFUSAL))
}

/// The delegation of one capability tool call (its TTL is the call's effective timeout). A mint failure is this call's model-visible
/// refusal, with a fixed message.
fn capability_call_delegation(
    deps: &TurnDeps,
    keyring: &KeyRing,
    ctx: &TurnContext,
    capability: &kubeclaw_store::capability::CapabilityRow,
    name: &str,
    effective: std::time::Duration,
    scope: &kubeclaw_broker::ScopeClaim,
) -> Result<(Option<String>, Option<live::CallGuard>), DispatchResult> {
    delegation::guarded_turn_delegation(
        &deps.live_turns,
        keyring,
        ctx,
        format!("capability:{}", capability.name),
        &capability.uses,
        None,
        crate::capability::delegation_ttl_for(effective),
        scope,
    )
    .map_err(|e| {
        tracing::error!(error = ?e, capability = %capability.name, "minting delegation token failed");
        if scope::is_mint_oversize(&e) {
            return scope_mint_refusal();
        }
        DispatchResult::failed(
            failure::FailureCode::InternalError,
            error_result(&format!("capability tool {name} could not be called: delegation unavailable for this turn")),
        )
    })
}

/// The identity token for one capability tool call, minted from the pinned
/// `TurnContext` plus the capability's declared claims (spec §4.3). A mint
/// failure fails only this call, model-visibly, with a fixed message (no
/// internals, never a claim value); an over-budget token names its code.
async fn capability_call_identity(
    deps: &TurnDeps,
    keyring: &KeyRing,
    ctx: &TurnContext,
    capability: &kubeclaw_store::capability::CapabilityRow,
    tool: &str,
) -> Result<String, serde_json::Value> {
    let workload = format!("capability:{}", capability.name);
    crate::principal_claims::mint_workload_identity(
        crate::principal_claims::WorkloadIdentityRequest {
            pool: &deps.pool,
            keyring,
            principal: ctx.principal,
            context: crate::principal_claims::ClaimsContext::Channel(&ctx.channel_instance),
            conversation_ref: &ctx.conversation_ref,
            audience: &capability.name,
            decl: capability.identity_claims.as_ref(),
            ttl: deps.capability_token_ttl,
            max_bytes: deps.identity_token_max_bytes,
            workload: &workload,
            purpose: None,
        },
    )
    .await
    .map(|minted| minted.token)
    .map_err(|e| {
        tracing::error!(error = %e, capability = %capability.name, "minting capability identity token failed");
        let reason = match &e {
            crate::principal_claims::ClaimsMintError::TooLarge(_) => {
                kubeclaw_broker::IDENTITY_CLAIMS_TOO_LARGE
            }
            _ => "identity unavailable for this turn",
        };
        serde_json::json!({
            "content": [{"type": "text", "text": format!(
                "capability tool {tool} could not be called: {reason}"
            )}],
            "isError": true,
        })
    })
}

/// The identity token for a tool Job (spec §3.5): minted iff the manifest declares a
/// non-empty `identity_claims`, `aud` = `tool:<name>` (spec §12 C1), lifetime `ttl`
/// (foreground: `timeout_seconds + TIMEOUT_SLACK`, the broker token's own formula, so they
/// expire together; background: the effective deadline + 60 s, P2). `Ok(None)` = nothing declared (no mint, no file). Declared but
/// unmintable (no signer, disabled principal, over budget, lookup failure) is an
/// `Err` carrying the model-visible `isError` result; the caller creates no Job.
pub(crate) async fn tool_job_identity(
    deps: &TurnDeps,
    ctx: &TurnContext,
    manifest: &crate::jobs::ToolManifestRow,
    ttl: std::time::Duration,
) -> Result<Option<String>, serde_json::Value> {
    let Some(decl) = manifest.identity_claims.as_ref().filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    let name = &manifest.name;
    let failed = |reason: &str| {
        serde_json::json!({
            "content": [{"type": "text", "text": format!("tool {name} could not be run: {reason}")}],
            "isError": true,
        })
    };
    let Some(keyring) = deps.keyring.as_ref() else {
        return Err(failed("identity unavailable for this turn"));
    };
    let workload = format!("tool:{name}");
    // C1: kind-qualified audience; registered names match ^[a-z0-9_]+$, so no capability can expect it.
    let aud = format!("tool:{name}");
    crate::principal_claims::mint_workload_identity(
        crate::principal_claims::WorkloadIdentityRequest {
            pool: &deps.pool,
            keyring,
            principal: ctx.principal,
            context: crate::principal_claims::ClaimsContext::Channel(&ctx.channel_instance),
            conversation_ref: &ctx.conversation_ref,
            audience: &aud,
            decl: Some(decl),
            ttl,
            max_bytes: deps.identity_token_max_bytes,
            workload: &workload,
            purpose: None,
        },
    )
    .await
    .map(|minted| Some(minted.token))
    .map_err(|e| {
        tracing::error!(error = %e, tool = %name, "minting tool identity token failed");
        match &e {
            crate::principal_claims::ClaimsMintError::TooLarge(_) => {
                failed(kubeclaw_broker::IDENTITY_CLAIMS_TOO_LARGE)
            }
            _ => failed("identity unavailable for this turn"),
        }
    })
}

/// Bounds how many LLM-call/tool-call round trips a single turn may make
/// (architecture §7 steps 8-9). Without this, a model that keeps requesting
/// a tool -- whether the tool succeeds, fails, or is denied at step 9 --
/// drives an unbounded number of paid LLM calls and Kubernetes Job spawns:
/// nothing else in the loop terminates it, since quota (step 5) is checked
/// once per turn, a denial produces an `isError` *result* rather than
/// stopping the turn, and a principal with no `quota_bucket` row is
/// unrestricted by design (`quota.rs`'s own `ponytail:` note). Picked
/// generously so a legitimate multi-step tool chain never hits it in
/// practice; hitting it is a turn error to the channel, never a silent cutoff
/// of the model's output.
pub const MAX_TURN_ITERATIONS: usize = 25;
/// The most compaction passes one `build_prompt` call may run (spec 10.1). A tombstone deletes every summary covering the row, so a
/// long conversation may need `N / (W/2)` passes to rebuild its summary; each successful pass persists, so a turn that hits the cap
/// ends with `context::IRREDUCIBLE_ERROR` and the next turn resumes. A pass `compact` loses (`insert_summary_if_newer` returned
/// false: the epoch moved, or another turn compacted at least as far) still counts.
/// A turn may therefore make up to 8 summariser LLM calls, bounded by the turn deadline; passes already persisted survive a
/// deadline, so the next turn resumes.
pub const MAX_COMPACTION_PASSES: u32 = 8;
/// Appended to a reply the provider cut off at the output limit (docs/specs/2026-10-29-v2-small-interface-items.md B4). Appended
/// verbatim, leading blank lines included, BEFORE any reply guard sees the text; stored in history and replayed (documented).
pub const OUTPUT_LIMIT_MARKER: &str = "\n\n[reply cut off: output limit reached]";
/// The only `StreamEvent::End` stop reason that counts as a truncation (B5); a future provider maps its own reason onto it.
pub const MAX_TOKENS_STOP_REASON: &str = "max_tokens";
/// Truncated responses since process start (B6). Exposed as `kubeclaw_turn_output_truncated_total` by `render_output_truncations`.
pub static OUTPUT_LIMIT_TRUNCATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Prometheus text exposition of `OUTPUT_LIMIT_TRUNCATIONS` (counter, no labels).
pub fn render_output_truncations() -> String {
    format!(
        "# HELP kubeclaw_turn_output_truncated_total Provider replies cut off at the output limit.\n# TYPE kubeclaw_turn_output_truncated_total counter\nkubeclaw_turn_output_truncated_total {}\n",
        OUTPUT_LIMIT_TRUNCATIONS.load(std::sync::atomic::Ordering::Relaxed)
    )
}

pub(crate) fn is_output_truncation(stop_reason: Option<&str>) -> bool {
    stop_reason == Some(MAX_TOKENS_STOP_REASON)
}

/// Splices `injected` (role User, already framed as data by `hook_frame`, never persisted -- see `run_turn_body`'s step 7
/// comment) into `rendered` immediately BEFORE the newest user-role row with id at most `hook_mark`: the user's own message of
/// this turn (on a continued turn, the newest such row of that turn's input, never an earlier one). The user's words stay the
/// last thing the model reads, so a poisoned document does not sit where the model weights most. With no such row (a
/// compaction folded it away) the old split is kept: before the first row with id above `hook_mark`, or at the end. Rows with
/// id above `hook_mark` always follow. `hook_mark` is captured once, after this turn's user row is persisted and before its
/// loop appends anything, so injected context stays pinned to the turn it was gathered for instead of drifting to the end of
/// a tail that keeps growing. `rendered` must be `context::render(&ctxw.messages, window, _)` for the same `ctxw` --
/// index-aligned 1:1, exactly what `render` guarantees.
fn splice_prompt(
    ctxw: &LoadedContext,
    rendered: &[Message],
    hook_mark: i64,
    injected: &[serde_json::Value],
) -> Vec<Message> {
    let mut prompt = Vec::new();
    if let Some(s) = &ctxw.summary {
        prompt.push(context::frame_summary(&s.content, &s.retained_message_ids));
    }
    let split = ctxw
        .messages
        .iter()
        .rposition(|m| m.role == StoreRole::User && m.id <= hook_mark)
        .or_else(|| ctxw.messages.iter().position(|m| m.id > hook_mark))
        .unwrap_or(rendered.len());
    prompt.extend(rendered[..split].iter().cloned());
    prompt.extend(injected.iter().map(|v| Message {
        role: Role::User,
        content: v.clone(),
    }));
    prompt.extend(rendered[split..].iter().cloned());
    prompt
}

/// Builds this iteration's prompt and enforces the compaction rule (spec
/// §7) before every LLM call: while the estimated size is over
/// `context::threshold(window)`, compact and rebuild from a freshly
/// reloaded `ctxw` (new summary, new retraction epoch, `restore_held` for a
/// covered turn) -- never drifting from what a later turn will load -- up to
/// [`MAX_COMPACTION_PASSES`] times, then fail the turn if it is STILL over
/// threshold (`context::IRREDUCIBLE_ERROR`, D11b) rather than silently
/// truncating. Each pass summarises at most about W/2 tokens
/// (`context::compaction_cut`), so the loop converges even when the whole
/// history is unsummarised, which is what a tombstone that deleted the
/// latest summary leaves behind (docs/specs/2026-10-30-v2-conversation-context.md
/// 10.3). In a covered turn the summariser is given `held::summary_source`
/// (unvetted text stripped, epoch carried) and the held rows' full content is put back in `ctxw` after each reload.
#[allow(clippy::too_many_arguments)]
async fn build_prompt(
    deps: &TurnDeps,
    ctx: &TurnContext,
    ctxw: &mut LoadedContext,
    window: u32,
    hook_mark: i64,
    injected: &[serde_json::Value],
    tool_defs: &[ToolDef],
    system: Option<&str>,
    current_message_id: Option<i64>,
    resolved_images: &HashMap<String, String>,
    native_documents: &HashSet<String>,
    model_images: &HashMap<String, Vec<rich::ModelImage>>,
    model_documents: &HashMap<String, Vec<rich::ModelDocument>>,
    held_rows: &held::HeldRows,
    thinking_budget: Option<u32>,
    speakers: Option<&speaker::Speakers>,
) -> anyhow::Result<(Vec<Message>, Option<u32>)> {
    let mut passes: u32 = 0;
    // The stored voice-note transcripts of `ctxw`'s rows: loaded once, and again only after a compaction reloads `ctxw`.
    let mut transcripts = stt::history_transcripts(&deps.pool, ctx.conversation, &ctxw.messages).await?;
    loop {
        let source_messages = match current_message_id {
            Some(id) => context::resolve_attachment_blocks_with(
                &ctxw.messages,
                id,
                resolved_images,
                native_documents,
                &transcripts,
            ),
            None => ctxw.messages.clone(),
        };
        // T4: thinking is asked for (and replayed) only while every assistant row of the current loop carries its own thinking block;
        // otherwise this call goes without it and the loop's blocks are stripped. Re-decided per pass: a compaction reloads `ctxw`.
        let call_budget = thinking_budget.filter(|_| context::loop_has_thinking(&ctxw.messages));
        let label = |row: &StoredMessage| speakers.and_then(|s| s.label(row));
        let (mut rendered, _elided) = context::render_with(&source_messages, window, call_budget.is_some(), speakers.map(|_| &label as context::Labeller<'_>));
        // Spec §5.2: this turn's tool images, attached AFTER render, BEFORE estimate.
        context::attach_turn_media(
            &mut rendered,
            &ctxw.messages,
            model_images,
            model_documents,
            hook_mark,
        );
        let summary_msg = ctxw
            .summary
            .as_ref()
            .map(|s| context::frame_summary(&s.content, &s.retained_message_ids));
        let e = context::estimate(
            summary_msg.as_ref(),
            &ctxw.messages,
            &rendered,
            ctxw.summary.as_ref().map(|s| s.inserted_after),
            injected,
            tool_defs,
            system,
        );
        if e <= context::threshold(window) {
            return Ok((splice_prompt(ctxw, &rendered, hook_mark, injected), call_budget));
        }
        if passes == MAX_COMPACTION_PASSES {
            anyhow::bail!(context::IRREDUCIBLE_ERROR);
        }
        // A covered turn's unvetted text is stripped from what the summariser sees, and put back in memory after the reload.
        compact(deps, ctx, &held::summary_source(ctxw, held_rows), window, e, &transcripts, speakers).await?;
        passes += 1;
        *ctxw = load_context(&deps.pool, ctx.conversation).await?;
        held::restore_held(&mut ctxw.messages, held_rows);
        transcripts = stt::history_transcripts(&deps.pool, ctx.conversation, &ctxw.messages).await?;
    }
}

/// Folds the oldest safe-to-cut prefix of `ctxw.messages` into an updated,
/// persisted summary (spec §7 step 2). Incremental by construction (D6):
/// the summarize request is `[frame(previous summary)?] +
/// render(tail[..cut], window)`, so its cost is proportional to the new
/// content since the last compaction, never the whole history over again.
/// `insert_summary_if_newer` returning `false` (another turn already
/// compacted at least this far) is not an error here -- the caller reloads
/// `ctxw` either way and re-estimates against whatever won the race.
async fn compact(
    deps: &TurnDeps,
    ctx: &TurnContext,
    ctxw: &LoadedContext,
    window: u32,
    estimate: u64,
    transcripts: &HashMap<String, String>,
    speakers: Option<&speaker::Speakers>,
) -> anyhow::Result<()> {
    // A8: a summarization pass never re-sends real image bytes -- message
    // id `0` never matches a real row, so every reference block becomes
    // the historical placeholder.
    let placeholders = context::resolve_attachment_blocks_with(&ctxw.messages, 0, &HashMap::new(), &HashSet::new(), transcripts);
    // The summariser sees who said what, so a summary of a shared conversation keeps its speakers.
    let label = |row: &StoredMessage| speakers.and_then(|s| s.label(row));
    let labeller = speakers.map(|_| &label as context::Labeller<'_>);
    // The previous summary is part of the summariser's input: count it (framed, as it is sent) against the front-chunk budget.
    let prev_summary_tokens = ctxw
        .summary
        .as_ref()
        .map_or(0, |s| context::tokens_of(&context::frame_summary(&s.content, &s.retained_message_ids).content));
    // The summariser's copy fences tool results with a token drawn once for this call.
    let token = channel_output::fence();
    let context::SummariserInput { fenced, elided, cut } = context::summariser_input(&ctxw.messages, &placeholders, window, labeller, prev_summary_tokens, &token);
    let cut = cut.ok_or_else(|| anyhow::anyhow!(context::IRREDUCIBLE_ERROR))?;
    let mut messages: Vec<Message> = ctxw
        .summary
        .iter()
        .map(|s| context::carried_summary(&context::frame_summary(&s.content, &s.retained_message_ids)))
        .collect();
    messages.extend(fenced[..cut].iter().cloned());
    messages.push(Message {
        role: Role::User,
        content: serde_json::json!(context::SUMMARIZE_INSTRUCTION),
    });
    let req = CompletionRequest {
        model: deps.model.clone(),
        system: Some(context::SUMMARIZE_SYSTEM_PROMPT.to_string()),
        messages,
        tools: vec![],
        max_tokens: context::SUMMARY_MAX_TOKENS,
        thinking_budget: None,
    };
    let mut text = String::new();
    // Compaction is recorded in the usage ledger and never refused by a usage budget (docs/specs/2026-12-01-v2-usage-budgets.md 5.3).
    // One record per call, however it ends: below, or by the guard's drop when the turn is cancelled or past its deadline mid-stream
    // (what was measured, else counted as unmeasured), as `agent::run::collect` does.
    let mut rec = crate::usage::RecordOnDrop::new(&deps.pool, &deps.usage, usage_context(ctx, kubeclaw_store::usage::Source::Compaction), &deps.model);
    let mut stream = crate::llm::complete_metered(deps.llm.as_ref(), req).await?;
    let mut streamed: anyhow::Result<()> = Ok(());
    while let Some(ev) = stream.next().await {
        match ev {
            Ok(StreamEvent::TextDelta(d)) => text.push_str(&d),
            Ok(StreamEvent::Usage {
                uncached_input_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                output_tokens,
                ..
            }) => rec.usage.set(uncached_input_tokens, cache_creation_tokens, cache_read_tokens, output_tokens),
            Ok(StreamEvent::Served { model, .. }) => rec.set_model(&model),
            Ok(_) => {}
            Err(e) => {
                streamed = Err(e);
                break;
            }
        }
    }
    rec.finish().await;
    streamed?;
    anyhow::ensure!(!text.trim().is_empty(), "summarize call returned no text");
    let covers_through = ctxw.messages[cut - 1].id;

    // F14 (docs/specs/2026-09-24-v2-m2d-findings.md): the new retained set
    // is the previous summary's own set, unioned with the ids `render`
    // elided among the rows THIS compaction folds away (indices `[..cut]`
    // -- exactly what the new summary covers). A row still in the kept
    // tail (`[cut..]`) keeps reaching the model in full via render's own
    // cap+marker on every later prompt regardless, so it is deliberately
    // excluded even if `render` happened to cap it on THIS pass -- only
    // "past the cut" makes a row worth recording here.
    let mut retained: Vec<i64> = ctxw
        .summary
        .as_ref()
        .map(|s| s.retained_message_ids.clone())
        .unwrap_or_default();
    retained.extend(elided[..cut].iter().flatten().copied());
    retained.sort_unstable();
    retained.dedup();

    let won = insert_summary_if_newer(
        &deps.pool,
        ctx.conversation,
        &text,
        covers_through,
        i32::try_from(estimate).unwrap_or(i32::MAX),
        &retained,
        ctxw.retraction_epoch,
        durable::fence_of(deps, &ctx.turn_id.0).as_ref(),
    )
    .await?;
    if won {
        tracing::info!(
            conversation = %ctx.conversation.0,
            covers_through,
            estimate,
            retained_count = retained.len(),
            "conversation compacted"
        );
    }
    Ok(())
}

/// The principal recorded as the sender of the turn's user row: the resolved turn principal, and only for an inbound turn. A scheduled
/// turn's user row is system-written (the prompt of a schedule), so it carries no sender. The anonymous principal is dropped by the store.
fn sender_principal_for_row(ctx: &TurnContext) -> Option<uuid::Uuid> {
    (ctx.kind == TurnKind::Inbound).then_some(ctx.principal.0)
}

/// Whether the turn's user row is an inbound row of the anonymous principal that no capability started: the store then marks it
/// when the row has neither an adapter identity nor a verified sender (see `kubeclaw_store::ANONYMOUS_NATIVE_IDENTITY`).
pub(super) fn anonymous_inbound_row(ctx: &TurnContext) -> bool {
    ctx.kind == TurnKind::Inbound && ctx.principal.0 == kubeclaw_store::ANONYMOUS_PRINCIPAL && ctx.started_via.is_none()
}

/// Persists the turn's user row (bare string, or reference blocks bound to the attachments) and returns its id. Called only
/// after `on_attachment` and `on_turn_pre` pass, so a refused message never reaches the history (guard-hooks spec 7.2).
async fn persist_user_row(
    deps: &TurnDeps,
    ctx: &TurnContext,
    text: &str,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    names: &HashMap<String, String>,
    retained: &[kubeclaw_store::attachment::RetainedText],
) -> anyhow::Result<i64> {
    // Bare string, not `{"text": text}` (Task 10 fix): `Message.content` is the exact JSON that goes out over HTTP, and
    // Anthropic takes a plain string or an array of content blocks for user turns. With attachments (A6): reference blocks,
    // never bytes, bound to the row via `message_attachment` in the same transaction (`bind_attachments`, blob rows locked sorted).
    let (content, shas) = user_row_content(text, owned_blobs, names);
    // T12: the turn row's inbound payload is nulled in the same transaction as this insert (`append_user_row` already runs one, so
    // no behaviour changes); a turn id with no row (a scheduled turn, a test) changes nothing.
    // `turn_link` is `None` only for kinds that persist no user row (a task result, a group result): Inbound and Scheduled always carry
    // their fence here.
    let appended = kubeclaw_store::conversation::append_user_row_for_turn(
        &deps.pool,
        kubeclaw_store::conversation::NewUserRow {
            conversation: ctx.conversation,
            instance: &ctx.channel_instance,
            conversation_ref: &ctx.conversation_ref,
            content: &content,
            attachment_shas: &shas,
            native_identity: ctx.native_identity.as_deref(),
            anonymous_inbound: anonymous_inbound_row(ctx),
            sender_principal: sender_principal_for_row(ctx),
            native_message_id: ctx.native_message_id.as_deref(),
            retained,
        },
        durable::turn_link(deps, ctx, match ctx.kind {
            TurnKind::Inbound => Some(kubeclaw_store::turn::TurnKind::Inbound),
            TurnKind::Scheduled => Some(kubeclaw_store::turn::TurnKind::Scheduled),
            _ => None,
        }),
    )
    .await;
    if owned_blobs.is_empty() {
        return appended;
    }
    appended.map_err(|e| {
        // `BlobGone` -> a clean turn error, never a raw sqlx/FK error (the pure conversion is `map_attachment_append_error`).
        if let Some(gone) = e.downcast_ref::<kubeclaw_store::attachment::BlobGone>() {
            tracing::warn!(
                channel_instance = ?ctx.channel_instance,
                sha256 = ?gone.0,
                "rejecting turn: attachment blob is gone (swept or never uploaded)"
            );
        }
        map_attachment_append_error(e)
    })
}

/// The user row's content (a bare string, or the text plus one `kubeclaw_attachment` reference block per owned blob) and the sha256 of
/// each owned blob in `ord` order. Factored out of `persist_user_row` so the `index == ord` mapping of docs/specs/2026-11-08-v2-retained-attachment-text.md
/// D12 is testable without a database: `attachment_descriptors` numbers a hook's `index` by the position in `owned_blobs`, and the
/// binding `ord` is the position in this sha list, which is the same order (a blob that appears twice appears twice).
fn user_row_content(
    text: &str,
    owned_blobs: &[kubeclaw_store::attachment::BlobRow],
    names: &HashMap<String, String>,
) -> (serde_json::Value, Vec<String>) {
    if owned_blobs.is_empty() {
        (serde_json::json!(text), Vec::new())
    } else {
        let mut blocks: Vec<serde_json::Value> = Vec::new();
        if !text.is_empty() {
            blocks.push(serde_json::json!({"type": "text", "text": text}));
        }
        for blob in owned_blobs {
            blocks.push(attachment_block(blob, names.get(&blob.sha256).map(String::as_str)));
        }
        (serde_json::json!(blocks), owned_blobs.iter().map(|b| b.sha256.clone()).collect())
    }
}

/// What `run_turn_body` logs once the user row is stored, for one retained item (docs/specs/2026-11-08-v2-retained-attachment-text.md D16):
/// the index, the capabilities that kept a part, the stored characters (the marker included) and whether the item was cut. Never the text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RetainedLog {
    index: usize,
    capabilities: Vec<String>,
    chars: usize,
    truncated: bool,
}

/// The hooks' retained text as the per-item rows the user row stores (spec 6 step 1): `retained_texts` (ascending by index), each
/// item's parts through `cap_retained` with the `retained text cut` warn (capability, index and count, never the text), and the value
/// the "stored" log line is written from AFTER the row is persisted. Pure apart from logging.
fn retained_for_row(records: &[hooks::HookRecord]) -> (Vec<kubeclaw_store::attachment::RetainedText>, Vec<RetainedLog>) {
    let mut rows = Vec::new();
    let mut logs = Vec::new();
    for (index, parts) in hooks::retained_texts(records) {
        let (parts, cut) = hooks::cap_retained(parts);
        if parts.is_empty() {
            continue;
        }
        if cut > 0 {
            let owner = parts.last().map(|p| p.by.as_str()).unwrap_or_default();
            tracing::warn!(capability = %owner, index, chars_not_retained = cut, "retained text cut");
        }
        logs.push(RetainedLog {
            index,
            capabilities: parts.iter().map(|p| p.by.clone()).collect(),
            chars: parts.iter().map(|p| p.text.chars().count()).sum(),
            truncated: cut > 0,
        });
        rows.push(kubeclaw_store::attachment::RetainedText { ord: index, parts });
    }
    (rows, logs)
}

/// Folds extra parts (the speech-to-text fallback's, `(ord, part)`) into the rows `retained_for_row` returned: an existing `ord` gets the
/// part appended after the capabilities' parts, a new `ord` becomes a new row, the parts go through `cap_retained` again, rows are
/// ascending by `ord` and the logs are rebuilt (an item already cut is left as it was: no part is added, nothing is re-capped). With no extra parts the inputs come back as is.
fn merge_retained(
    rows: Vec<kubeclaw_store::attachment::RetainedText>,
    logs: Vec<RetainedLog>,
    extra: Vec<(usize, kubeclaw_store::attachment::RetainedPart)>,
) -> (Vec<kubeclaw_store::attachment::RetainedText>, Vec<RetainedLog>) {
    if extra.is_empty() {
        return (rows, logs);
    }
    let was_cut: std::collections::HashSet<usize> = logs.iter().filter(|l| l.truncated).map(|l| l.index).collect();
    let mut by_ord: std::collections::BTreeMap<usize, Vec<kubeclaw_store::attachment::RetainedPart>> =
        rows.into_iter().map(|r| (r.ord, r.parts)).collect();
    for (ord, part) in extra {
        // An item already cut keeps its marked log as is: nothing more is appended and nothing is re-capped.
        if was_cut.contains(&ord) {
            continue;
        }
        by_ord.entry(ord).or_default().push(part);
    }
    let mut out = Vec::new();
    let mut out_logs = Vec::new();
    for (index, parts) in by_ord {
        if was_cut.contains(&index) {
            if let Some(log) = logs.iter().find(|l| l.index == index) {
                out_logs.push(log.clone());
                out.push(kubeclaw_store::attachment::RetainedText { ord: index, parts });
            }
            continue;
        }
        let (parts, cut) = hooks::cap_retained(parts);
        if parts.is_empty() {
            continue;
        }
        if cut > 0 {
            let owner = parts.last().map(|p| p.by.as_str()).unwrap_or_default();
            tracing::warn!(capability = %owner, index, chars_not_retained = cut, "retained text cut");
        }
        out_logs.push(RetainedLog {
            index,
            capabilities: parts.iter().map(|p| p.by.clone()).collect(),
            chars: parts.iter().map(|p| p.text.chars().count()).sum(),
            truncated: cut > 0 || was_cut.contains(&index),
        });
        out.push(kubeclaw_store::attachment::RetainedText { ord: index, parts });
    }
    (out, out_logs)
}

/// What triggered the turn, as the model saw it (the summary call's input, O6): the Inbound text, else the text of the newest user row
/// (a scheduled prompt, a delivered task result, an agent turn's prompt).
fn delivery_trigger(user_message: &Option<String>, ctxw: &LoadedContext) -> String {
    match user_message {
        Some(text) => text.clone(),
        None => ctxw
            .messages
            .iter()
            .rev()
            .find(|m| m.role == StoreRole::User)
            .map(|m| channel_output::message_text(&m.content))
            .unwrap_or_default(),
    }
}

/// The usage-ledger context of a model call made for turn `ctx` (docs/specs/2026-12-01-v2-usage-budgets.md 5.2): its principal, channel
/// instance, conversation and turn id.
pub(crate) fn usage_context(ctx: &TurnContext, source: kubeclaw_store::usage::Source) -> crate::usage::UsageContext {
    crate::usage::UsageContext {
        principal: ctx.principal.0,
        channel_instance: Some(ctx.channel_instance.clone()),
        conversation_id: Some(ctx.conversation.0),
        turn_id: uuid::Uuid::parse_str(&ctx.turn_id.0).ok(),
        agent_run_id: None,
        source,
        via: None,
        tree: ctx.budget_root(),
    }
}

/// A turn the policy layer declined to run (quota, anonymous, disabled principal), as opposed to one that broke.
fn is_refusal(err: &anyhow::Error) -> bool {
    err.downcast_ref::<QuotaExceeded>().is_some()
        || err.downcast_ref::<crate::usage::UsageBudgetExceeded>().is_some()
        || err.downcast_ref::<AnonymousQuotaDenied>().is_some()
        || err.downcast_ref::<PrincipalDisabled>().is_some()
        || err.downcast_ref::<hooks::GuardDenied>().is_some()
}

/// A guard ended the turn before the model ran: the vetoed text must not be handed to `on_turn_post` (spec 7.3).
fn withholds_post_text(err: &anyhow::Error) -> bool {
    err.downcast_ref::<hooks::GuardDenied>().is_some()
        || err
            .downcast_ref::<hooks::HookFailed>()
            .is_some_and(|h| h.guard)
}

/// The operator-facing cause of a refusal, for the log only (#151): the wire text stays the generic
/// `ANONYMOUS_DENIED_MESSAGE` so it never reveals identity state, but an operator can tell "no `llm_turn` bucket exists
/// for this anonymous sender" from a disabled principal, which share that text.
pub const ANONYMOUS_NO_BUCKET_REASON: &str = "anonymous_no_bucket";

fn refusal_reason(err: &anyhow::Error) -> Option<&'static str> {
    err.downcast_ref::<AnonymousQuotaDenied>()
        .map(|_| ANONYMOUS_NO_BUCKET_REASON)
}

/// (fix round 2, spec review round 2) The pure mapping from a
/// `run_turn_body` error to what the channel is told -- factored out of
/// `run_turn`'s `Err` branch below so every arm is directly unit-testable
/// without driving a full turn end to end. That matters in particular for
/// `AttachmentGone`: producing a real `BlobGone` requires racing a
/// concurrent `sweep_orphaned_blobs` against `bind_attachments` (see that
/// function's own doc comment in `kubeclaw_store::attachment`), and this
/// task's constraints forbid adding a test-only seam to production code
/// to force that race -- a unit test on this pure function is the only
/// practical way to cover the arm at all.
///
/// Every named arm here is a type whose `Display` is safe to put on the
/// wire (spec §7; `QuotaExceeded`'s own doc comment below states the
/// general rule: user-actionable, no catalog/schema/infrastructure
/// detail). Anything else stays `TURN_ERROR_MESSAGE` -- full detail goes
/// to the log only, via `run_turn`'s `tracing::error!` immediately before
/// this is called, never onto the wire.
///
/// The bare `kubeclaw_store::attachment::BlobGone` arm is defense in
/// depth, not the primary path: production code never lets a raw
/// `BlobGone` reach this function today -- `run_turn_body`'s
/// attachment-append `.map_err` (`map_attachment_append_error`) already
/// converts it to `AttachmentGone` before the `?` that propagates it here.
/// Handled anyway so this function's own contract ("every attachment
/// error gets a clear wire message, never `TURN_ERROR_MESSAGE`") holds
/// regardless of which layer a `BlobGone` happens to surface at.
fn wire_error_text(err: &anyhow::Error) -> String {
    if let Some(l) = err.downcast_ref::<RoundTripLimit>() {
        l.to_string()
    } else if let Some(q) = err.downcast_ref::<QuotaExceeded>() {
        q.to_string()
    } else if let Some(b) = err.downcast_ref::<crate::usage::UsageBudgetExceeded>() {
        // Usage budget (docs/specs/2026-12-01-v2-usage-budgets.md 7): names the subject and the reset, nothing internal.
        b.to_string()
    } else if let Some(h) = err.downcast_ref::<hooks::HookFailed>() {
        // #146: a fail-closed hook opted in to a user-visible message. Already sanitised and capped; the wire code
        // stays `turn_error`. Capability-authored text: adapters must render it as plain text.
        h.wire_text()
    } else if let Some(d) = err.downcast_ref::<hooks::GuardDenied>() {
        // A guard's deny: `<capability>: <sanitised message | "message declined">`, same plain-text rule as above.
        d.wire_text()
    } else if err.downcast_ref::<AnonymousQuotaDenied>().is_some() {
        // fu-11: same distinguishability rule as `QuotaExceeded` above,
        // for the anonymous fail-closed case specifically -- never a
        // numeric retry-after that was never real.
        AnonymousQuotaDenied.to_string()
    } else if err.downcast_ref::<PrincipalDisabled>().is_some() {
        // S3-T4: a disabled principal's own state, not an internal
        // failure -- same distinguishability rule as the quota types.
        PrincipalDisabled.to_string()
    } else if err
        .downcast_ref::<AudioTranscriptionUnavailable>()
        .is_some()
    {
        // Fix round 1 (spec review finding #1): A10's exact wire text
        // must reach the channel, same distinguishability rule as the
        // quota types above -- it names no internal detail, only the
        // caller's own missing capability.
        AudioTranscriptionUnavailable.to_string()
    } else if err.downcast_ref::<AudioTranscriptionFailed>().is_some() {
        // The speech-to-text fallback failed or refused the turn: fixed text, no upstream detail, status or entry.
        AudioTranscriptionFailed.to_string()
    } else if err
        .downcast_ref::<DocumentExtractionUnavailable>()
        .is_some()
    {
        // Static, actionable and free of user content: it names the missing opt-in filter, nothing else.
        DocumentExtractionUnavailable.to_string()
    } else if err.downcast_ref::<DocumentTooLargeForModel>().is_some() {
        // Static, actionable, free of user content (no filename or size).
        DocumentTooLargeForModel.to_string()
    } else if err.downcast_ref::<AttachmentTooLargeUnhandled>().is_some() {
        AttachmentTooLargeUnhandled.to_string()
    } else if err.downcast_ref::<AttachmentsTooLarge>().is_some() {
        AttachmentsTooLarge.to_string()
    } else if err.downcast_ref::<AttachmentNotOwned>().is_some() {
        // Fix round 1: A5's rejection, wire-safe and deliberately vague
        // about which of "never uploaded" / "owned by another instance"
        // it was -- the sha256 itself stays in the log line at the
        // rejection site, never echoed here.
        AttachmentNotOwned.to_string()
    } else if err.downcast_ref::<AttachmentGone>().is_some() {
        // Fix round 1: `BlobGone`, translated at the raise site -- same
        // reasoning as `AttachmentNotOwned` above.
        AttachmentGone.to_string()
    } else if err
        .downcast_ref::<kubeclaw_store::attachment::BlobGone>()
        .is_some()
    {
        // Fix round 2: defense in depth -- see this function's own doc
        // comment. Same wire text as `AttachmentGone`, never the sha256
        // `BlobGone` itself carries.
        AttachmentGone.to_string()
    } else {
        TURN_ERROR_MESSAGE.to_string()
    }
}

/// The single entry point both inbound and originated turns converge on
/// (architecture §7 step 4 onward). `ctx.conversation` is already loaded --
/// this function realises steps 5-10 only; step 4 (load-or-create for an
/// inbound turn, load-or-deny for an originated one) is the caller's job,
/// because the two entry points resolve it differently (M2a spec §6.2).
///
/// Guarantees a terminal `OutboundEnd` on every exit path, success or
/// failure (architecture §7.2: "a turn error to the channel", not silence).
/// `run_turn_body` propagates every fallible step via `?`; this function is
/// the one and only place that converts its `Result` into what the channel
/// is told, so no future error path inside the body can bypass it.
///
/// Returns the terminal message's `RouteOutcome` (Task 10 fix) -- on
/// *either* branch below, success or a turn error, since `fire_one` needs
/// to know whether a failed turn's error message actually reached the
/// channel just as much as it needs to know that for a successful one. A
/// schedule that wedges on its first failed turn is the same bug in a
/// different coat.
pub async fn run_turn(
    deps: &TurnDeps,
    ctx: TurnContext,
    user_message: Option<String>,
    attachments: Vec<AttachmentRef>,
) -> anyhow::Result<RouteOutcome> {
    run_turn_inner(deps, ctx, user_message, attachments, Vec::new(), None, None).await
}

/// A background task's follow-up turn (G5b): `run_turn` with NO user message and the task's synthetic
/// `tool_use`/`tool_result` pair injected where a user message would go (one pair per entry; an ungrouped task is a Vec of one). Everything else -- the quota
/// check, the single end path, the G5a cancel and deadline race, the hooks -- is the ordinary turn.
pub async fn run_followup_turn(
    deps: &TurnDeps,
    ctx: TurnContext,
    injections: Vec<TaskInjection>,
) -> anyhow::Result<RouteOutcome> {
    run_turn_inner(deps, ctx, None, Vec::new(), injections, None, None).await
}

/// What marks a follow-up as a task GROUP's (docs/specs/2026-10-30-v2-task-join.md 4.5, 4.6): the group the members flip with and the
/// header line of the first `tool_result` (built by the delivery pass: it knows the included count, the group's size and the
/// cancelled ids).
#[derive(Debug, Clone)]
pub struct GroupInjection {
    pub group_id: uuid::Uuid,
    pub header: String,
}

/// A task GROUP's follow-up turn: ONE assistant message with one `tool_use` per member and one result row per member, flipped
/// together in one transaction. `injections` are the included members in creation order, normally `lazy_raw` metadata injections.
pub async fn run_group_followup_turn(
    deps: &TurnDeps,
    ctx: TurnContext,
    group: GroupInjection,
    injections: Vec<TaskInjection>,
) -> anyhow::Result<RouteOutcome> {
    run_turn_inner(deps, ctx, None, Vec::new(), injections, Some(group), None).await
}

/// The `(outcome, refusal reason)` of an ending, for the "turn finished" log and `on_turn_post`.
fn ending_outcome(ending: &Ending) -> (&'static str, Option<&'static str>) {
    match ending {
        Ending::Finished(Ok(_)) => ("completed", None),
        Ending::Finished(Err(e)) if is_refusal(e) => ("refused", refusal_reason(e)),
        Ending::Finished(Err(e)) if e.downcast_ref::<RoundTripLimit>().is_some() => ("failed", Some("round_trip_limit")),
        Ending::Finished(Err(_)) => ("failed", None),
        Ending::Interrupted(Interrupt::Cancelled(_)) => ("cancelled", None),
        Ending::Interrupted(Interrupt::TimedOut | Interrupt::LeaseLost) => ("failed", None),
    }
}

/// The activity outcome of an ending. Unlike the log label, a timed-out turn is `timed_out`.
fn ending_activity_outcome(ending: &Ending) -> activity::Outcome {
    match ending {
        Ending::Finished(Ok(_)) => activity::Outcome::Completed,
        Ending::Finished(Err(e)) if is_refusal(e) => activity::Outcome::Refused,
        Ending::Finished(Err(_)) => activity::Outcome::Failed,
        Ending::Interrupted(Interrupt::Cancelled(_)) => activity::Outcome::Cancelled,
        Ending::Interrupted(Interrupt::TimedOut) => activity::Outcome::TimedOut,
        Ending::Interrupted(Interrupt::LeaseLost) => activity::Outcome::Failed,
    }
}

/// The deepest depth a turn can have: what the stores can hold (`i32::MAX`); never wraps.
const MAX_CHAIN_DEPTH: u32 = i32::MAX as u32;

/// D1: a follow-up's depth from the largest stored depth of its delivered tasks (`None`: no row found, counts as 0): one more,
/// saturating at `MAX_CHAIN_DEPTH`, so a stored `i32::MAX` stays at the maximum instead of wrapping to a small number.
fn follow_up_depth(max_stored: Option<i32>) -> u32 {
    u32::try_from(max_stored.unwrap_or(0)).unwrap_or(0).saturating_add(1).min(MAX_CHAIN_DEPTH)
}

/// The depth of this turn in a follow-up chain (0 for inbound and scheduled turns).
async fn follow_up_chain_depth(deps: &TurnDeps, ctx: &TurnContext, injections: &[TaskInjection], resume: Option<&resume::ResumeEntry>) -> u32 {
    // D1: a follow-up is one level deeper than the deepest task it delivers (any source, single or group); inbound and scheduled
    // turns are 0. Computed BEFORE the turn goes live so every task or run it creates is stamped with it. A failed read refuses
    // nothing here but counts as the deepest possible, so a chain cannot grow through a database error.
    // A continued follow-up's tasks come from its resume record (its injections were committed before the restart).
    let chain_ids: Vec<kubeclaw_store::task::TaskId> = if injections.is_empty() {
        resume
            .iter()
            .flat_map(|r| r.record.task_ids.iter().map(|id| kubeclaw_store::task::TaskId(*id)))
            .collect()
    } else {
        injections.iter().map(|i| i.task_id).collect()
    };
    if chain_ids.is_empty() {
        0
    } else {
        match kubeclaw_store::task::max_chain_depth(&deps.pool, &chain_ids).await {
            Ok(max) => follow_up_depth(max),
            Err(error) => {
                tracing::error!(?error, turn_id = %ctx.turn_id.0, "reading the chain depth of a follow-up's tasks failed; counting it as the deepest");
                MAX_CHAIN_DEPTH
            }
        }
    }
}

/// Sends the terminal message of the ending (the End, the generic error or the interrupt's End). Returns the route outcome and
/// whether a completed turn's End was left for the next process's resume (`drain_left`).
async fn send_ending(deps: &TurnDeps, ctx: &TurnContext, ending: Ending, trail: &TurnTrail) -> (anyhow::Result<RouteOutcome>, bool) {
    let mut drain_left = false;
    let outcome = match ending {
        Ending::Finished(Ok(out)) => {
            // Attached here, not inside `TurnOutput`: a covered turn's Replaced / Withheld verdicts drop staged rich content but
            // keep the platform's classification of what failed (spec 4.4, 4.12).
            if out.routed {
                // A resumed turn whose End the previous process already routed: nothing is sent again (the stored End of an `acks`
                // instance is resent by the outbox worker); the row ends `completed` below.
                tracing::info!(turn_id = %ctx.turn_id.0, "turn resume: the End was already routed; not sending it again");
                Ok(RouteOutcome::Deduped)
            } else {
                let rich = OutboundRich { tool_failures: trail.failures(), ..out.rich };
                // The one place the core note is appended. The note lives in this process's memory only: an End that is left for a later
                // resume (a draining process, a crash before the End) is sent by that resume without it.
                let text = core_note::render(out.text, trail.take_core_notes());
                let sent = deps.outbound.send_end(&ctx.turn_id.0, &text, None, rich).await;
                // Spec 3 (runtime safety): a completed turn whose End is only in this draining process's memory is left for the next
                // process's resume to resend (TR state 2): no `end_routed_at`, and the row stays `running` below.
                drain_left = matches!(sent, Ok(RouteOutcome::Buffered)) && drain_end_left(deps, ctx).await;
                // Turn resume 10.2: records that the End reached the End path (delivered, or stored / buffered for the adapter), so a
                // crash before the row's end write below is not followed, on resume, by a second End. Best effort, only logged.
                if !drain_left && matches!(sent, Ok(RouteOutcome::Delivered | RouteOutcome::Buffered)) {
                    if let Some(f) = durable::fence_of(deps, &ctx.turn_id.0) {
                        // Inline predicate: still `Held` after the row's own end (the row ended before the End was enqueued).
                        if let Err(e) = kubeclaw_store::turn::set_end_routed(&deps.pool, &f).await {
                            tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "recording end_routed_at of a live End failed");
                        }
                    }
                }
                sent
            }
        }
        Ending::Finished(Err(e)) => match e.downcast_ref::<RoundTripLimit>() {
            Some(l) => {
                tracing::warn!(turn_id = %ctx.turn_id.0, limit = MAX_TURN_ITERATIONS, background_tasks = l.running_tasks.len(), "turn stopped at the round-trip limit");
                deps.outbound.send_end_coded_with_failures(&ctx.turn_id.0, TURN_ROUND_TRIP_LIMIT_CODE, &l.to_string(), trail.failures()).await
            }
            None => {
                // Never relay `e`'s text to the channel (unchanged rule): full detail to the log,
                // a fixed generic message on the wire, chosen by the pure `wire_error_text`.
                tracing::error!(error = %e, reason = refusal_reason(&e), turn_id = %ctx.turn_id.0, "run_turn_body failed");
                let wire = wire_error_text(&e);
                deps.outbound
                    .send_end(
                        &ctx.turn_id.0,
                        "",
                        Some(wire),
                        OutboundRich { tool_failures: trail.failures(), ..Default::default() },
                    )
                    .await
            }
        },
        Ending::Interrupted(why) => end_interrupted(deps, ctx, why, trail).await,
    };
    (outcome, drain_left)
}

/// Step 10 of a turn: `on_turn_post`, then the buffered notices.
async fn run_turn_post(deps: &TurnDeps, ctx: &TurnContext, end_outcome: &'static str, post_text: Option<String>, post_reply: Option<String>, trail: &TurnTrail) {
    // Step 10: on_turn_post, after send_end, never before. Its result cannot change what the turn reported; the only thing read from
    // it is an optional `_meta["kubeclaw/notice"]`, which is buffered with the tool-result notices and queued for the user below
    // (docs/specs/2026-10-30-v2-hook-notices.md 4.5). This runs on EVERY ending path (completed, errored, cancelled, timed out,
    // guard-refused, reply denied or replaced), so each of them delivers its notices.
    match hooks::run_turn_post_hooks(
        deps,
        ctx,
        hooks::turn_post_args(ctx.kind, end_outcome),
        post_text,
        post_reply,
        Some(trail.metadata()),
    )
    .await
    {
        Ok(records) => trail.add_notices(hooks::notices_from(&records, hooks::HookKind::OnTurnPost), notice::POST_POS),
        Err(e) => tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "on_turn_post hook failed"),
    }
    notice::enqueue_buffered(deps, ctx, &trail.notices).await;
}

async fn run_turn_inner(
    deps: &TurnDeps,
    ctx: TurnContext,
    user_message: Option<String>,
    attachments: Vec<AttachmentRef>,
    injections: Vec<TaskInjection>,
    group: Option<GroupInjection>,
    // `Some` for a turn resumed after a coordinator restart (turn resume T3): the body takes its resume entry, and a refusal at entry
    // comes back as `Err(ResumeRefused)` with nothing sent and the row left to the caller.
    resume: Option<resume::ResumeEntry>,
) -> anyhow::Result<RouteOutcome> {
    // Counts this execution once, whatever way the function is left (outcome `aborted` unless set below: a panic or a dropped future).
    let mut timer = metrics::TurnTimer::start(ctx.kind);
    // Issue #71 (Decision 19): one info line at start and one at end; ids only, never a token, name or text.
    let started = std::time::Instant::now();
    let log_finished = |outcome: &'static str, reason: Option<&'static str>| {
        tracing::info!(
            turn_id = %ctx.turn_id.0, instance_id = %ctx.channel_instance, principal_id = %ctx.principal.0,
            outcome, reason, duration_ms = started.elapsed().as_millis() as u64,
            "turn finished"
        );
    };
    tracing::info!(
        turn_id = %ctx.turn_id.0, instance_id = %ctx.channel_instance, principal_id = %ctx.principal.0,
        "turn started"
    );
    let depth = follow_up_chain_depth(deps, &ctx, &injections, resume.as_ref()).await;
    // Spec §4.7: the turn is LIVE from here until `on_turn_post` returns
    // (the guard drops at function end -- every exit path, incl. panic).
    // A duplicate id (a bug upstream) is REFUSED: the gateway's liveness check is
    // keyed by turn id alone, so a second run under the same id would pass it and
    // spend the first turn's budget. No LLM/tool/hook work, no tokens minted; the
    // channel still gets its terminal message, with the fixed generic error.
    let mut _live = match deps.live_turns.register_with_approval_context(&ctx.turn_id.0, ctx.principal, depth, deps.turn_control.tool_concurrency(), approval_context_of(&ctx)) {
        Ok(g) => g,
        Err(_) => {
            tracing::error!(turn_id = %ctx.turn_id.0, "turn refused: its id is already live");
            log_finished("refused", None);
            timer.set_outcome(metrics::TurnOutcome::Refused);
            return deps
                .outbound
                .send_end(
                    &ctx.turn_id.0,
                    "",
                    Some(TURN_ERROR_MESSAGE.to_string()),
                    OutboundRich::default(),
                )
                .await;
        }
    };

    // T4: the turn's durable row. `end` below records the reason; a guard dropped without it (a panic) spawns a best-effort `failed`.
    // Created only after the id was accepted as unique (above), so a refused duplicate id never ends the live turn's row.
    let mut row_guard = durable::TurnRowGuard::new(&deps.pool, &deps.turn_control, durable::fence_of(deps, &ctx.turn_id.0));

    // The activity entry opens once the turn is registered (a turn refused above opens none). A local guard: a panic or any early return
    // below publishes `failed` / `cancelled` through its `Drop`. Its detail and members flags are read once, here.
    let activity = activity::open_info(deps, &ctx)
        .await
        .map(|info| deps.turn_control.activity().open(info));
    let tap = activity
        .as_ref()
        .map_or_else(|| ActivityTap::disabled_ref().clone(), activity::ActivityTurn::tap);

    // No `?` anywhere in this match -- captured in `outcome` rather than
    // returned directly -- so step 10's `on_turn_post` below always runs
    // after `send_end`, on every exit path, and can never be skipped by a
    // future edit adding an early return here.
    // Spec §4.4: race the body against the cancel token and the deadline. `body` and
    // everything it owns (tool Jobs, capability HTTP calls, the LLM stream) is DROPPED when
    // this block ends, BEFORE the cleanup below runs.
    let cancel = deps.turn_control.running_token(&ctx.turn_id.0);
    let trail = TurnTrail::default();
    // The same text `on_turn_pre` gets (none for a task result); cloned before `user_message` moves into the body.
    let post_text = match ctx.kind {
        TurnKind::TaskResult => None,
        _ => user_message.clone(),
    };
    let deadline_at = tokio::time::Instant::now() + deps.turn_control.max_turn();
    // Boxed: the body's future would otherwise sit in the frames of `race_body` and its `select!` (debug frames overflow a 2 MB test stack).
    let body = Box::pin(run_turn_body(deps, &ctx, user_message, attachments, &trail, injections, group, deadline_at, &tap, resume.as_ref()));
    let raced = race_body(body, cancel, deadline_at, &mut _live).await;
    let step = match raced {
        Ok(step) => step,
        Err(panic) => {
            log_finished("failed", None);
            unwind_after_panic(deps, &ctx, &trail, panic).await
        }
    };
    // Turn resume (spec 13): a refusal at the resumed body's entry sends nothing and leaves the row to the caller
    // (`recovery::end_resume_refused`: row `interrupted`, the coded End, the metric). The live registration and the slot are released
    // by the caller's return; the typing indicator and the activity entry close here.
    let step = match step {
        Step::Finished(Err(e)) if e.downcast_ref::<resume::ResumeRefused>().is_some() => {
            log_finished("refused", None);
            timer.set_outcome(metrics::TurnOutcome::Refused);
            if let Some(a) = activity {
                a.end(activity::Outcome::Refused);
            }
            if let Some(p) = trail.take_presence() {
                p.finish().await;
            }
            row_guard.leave_running();
            return Err(e);
        }
        step => step,
    };
    conclude_turn(deps, &ctx, step, post_text, TurnWrapUp { timer: &mut timer, activity, trail: &trail, row_guard: &mut row_guard, live: &_live, started }).await
}

/// What `run_turn_inner` hands the ending: the pieces it opened for the turn and the instant it started.
struct TurnWrapUp<'a, 't> {
    timer: &'a mut metrics::TurnTimer<'t>,
    activity: Option<activity::ActivityTurn>,
    trail: &'a TurnTrail,
    row_guard: &'a mut durable::TurnRowGuard,
    live: &'a live::LiveTurnGuard,
    started: std::time::Instant,
}

/// The one info line at a turn's end (Issue #71, Decision 19): ids only, never a token, name or text.
fn log_turn_finished(ctx: &TurnContext, started: std::time::Instant, outcome: &'static str, reason: Option<&'static str>) {
    tracing::info!(
        turn_id = %ctx.turn_id.0, instance_id = %ctx.channel_instance, principal_id = %ctx.principal.0,
        outcome, reason, duration_ms = started.elapsed().as_millis() as u64,
        "turn finished"
    );
}

/// Everything after the raced body (its own function, so `run_turn_inner`'s frame, which is live for the whole body, stays small): the
/// fenced ending, the row's end, the End, `on_turn_post`.
async fn conclude_turn(deps: &TurnDeps, ctx: &TurnContext, step: Step, post_text: Option<String>, wrap: TurnWrapUp<'_, '_>) -> anyhow::Result<RouteOutcome> {
    let TurnWrapUp { timer, activity, trail, row_guard, live, started } = wrap;
    // HA-D2: a self-stop (`LeaseLost`) or a timed-out guarded write says nothing yet about the row: ask the database first.
    let step = settle_step(deps, ctx, step).await;
    // Only a stale lease clock refuses owner admission at the end: the body's work stands. The row is checked first; a row still ours
    // (the check also renews, which freshens the clock) takes the turn's own ending below; `Lost`/`Absent` stay refused (silent), and
    // an unreachable database is noted for the orphan sweep (which sends the `lease_lost` End).
    if fenced_reason(&step).is_none() && fenced_at_admission(deps, ctx).is_some() && matches!(recheck_own_row(deps, ctx).await, OwnRow::Unreachable) {
        deps.live_turns.note_locally_fenced(&ctx.turn_id.0);
    }
    // HA-D2: stopped (fenced, or the lease clock went stale), a write was fenced, or owner admission is refused: nothing is written or
    // sent. The admission check comes before the ending's own bookkeeping (log, activity end, presence frame, `begin_end`), so a turn
    // fenced here gets the same ending as one the lease loop stopped.
    if let Some(reason) = fenced_reason(&step).or_else(|| fenced_at_admission(deps, ctx)) {
        end_fenced(ctx, timer, activity, trail, row_guard, reason);
        return Err(anyhow::Error::new(kubeclaw_store::fence::Fenced));
    }
    // One point decides cancel-vs-completion: marks the turn ending and reports a
    // cancel that was recorded before this call.
    let decision = deps.turn_control.begin_end(&ctx.turn_id.0);
    let ending = resolve_end(step, decision);
    let (end_outcome, reason) = ending_outcome(&ending);
    // The row's end reason: a cancel and a deadline stop are both `cancelled`; an error or refusal is `failed`.
    let row_reason = match &ending {
        Ending::Finished(Ok(_)) => kubeclaw_store::turn::EndReason::Completed,
        Ending::Finished(Err(_)) => kubeclaw_store::turn::EndReason::Failed,
        Ending::Interrupted(Interrupt::LeaseLost) => kubeclaw_store::turn::EndReason::Interrupted,
        Ending::Interrupted(_) => kubeclaw_store::turn::EndReason::Cancelled,
    };
    // The row ends before the End is enqueued; a fenced end write is the `Fenced` ending (nothing more is written or sent).
    if Box::pin(end_row_before_end(deps, ctx, &ending, trail, row_guard, row_reason)).await.is_err() {
        end_fenced(ctx, timer, activity, trail, row_guard, "fenced");
        return Err(anyhow::Error::new(kubeclaw_store::fence::Fenced));
    }
    log_turn_finished(ctx, started, end_outcome, reason);
    timer.set_outcome(match &ending {
        Ending::Interrupted(Interrupt::TimedOut) => metrics::TurnOutcome::TimedOut,
        _ => metrics::TurnOutcome::from_ending(end_outcome),
    });
    // The entry ends BEFORE the adapter's terminal message, so a reader never sees a live turn whose reply has gone.
    if let Some(a) = activity {
        a.end(ending_activity_outcome(&ending));
    }
    // The final assistant text, for an opted-in `on_turn_post`: present iff the turn completed.
    let post_reply = match &ending {
        Ending::Finished(Ok(out)) => Some(out.text.clone()),
        _ => None,
    };
    // A guard that ended the turn before the model ran also keeps the vetoed text from `on_turn_post` (spec 7.3).
    let withhold_post = matches!(&ending, Ending::Finished(Err(e)) if withholds_post_text(e));
    let post_text = if withhold_post { None } else { post_text };
    // typing=false goes out BEFORE the terminal message, on every ending (completed, failed, cancelled, timed out). A panic
    // never reaches here: the guard's Drop sends it while the panic unwinds.
    if let Some(p) = trail.take_presence() {
        p.finish().await;
    }
    let ending_error_kind = EndingError::of(&ending);
    let (outcome, drain_left) = send_ending(deps, ctx, ending, trail).await;
    // A staged end the sink refused as fenced: the End was not stored or sent, and the row belongs to its new owner.
    if deps.outbound.take_end_fenced(&ctx.turn_id.0) {
        timer.set_outcome(metrics::TurnOutcome::Fenced);
        row_guard.leave_running();
        live.finishing();
        return Err(anyhow::Error::new(kubeclaw_store::fence::Fenced));
    }
    // The row already ended before the End went out (`end_row_before_end`), except while the process drains: then the End goes first and
    // the row ends after it, never changing what was sent (a database error is only logged; a fenced write is moot, the End is out).
    // The shutdown flag (spec 11 item 2): a turn that FAILED while the process drains keeps its row `running` for the next process,
    // unless the failure is a refusal (S3-6).
    if failed_row_left_running(row_reason, &ending_error_kind, deps.turn_control.is_shut_down()) || drain_left {
        row_guard.leave_running();
    } else {
        let _ = row_guard.end(row_reason).await;
    }
    live.finishing();

    run_turn_post(deps, ctx, end_outcome, post_text, post_reply, trail).await;

    outcome
}

/// What the turn row says after a self-stop.
enum OwnRow {
    /// Still this process's (same owner and execution): the turn ends `interrupted` with an End.
    Ours,
    /// Taken over, ended elsewhere or without a row: the silent `Fenced` ending.
    Gone,
    /// The database did not answer within the bound: the row is left to the orphan sweep.
    Unreachable,
}

/// After a `LeaseLost` stop: once the database answers, whether the row is still this process's (`fence::state` is `Held`). A `Held` answer is
/// followed by one renewal, which also confirms the lease clock (the sink refuses an End while the clock is stale). Retried every
/// `RECHECK_PAUSE` for at most the clock's recheck bound (30 s), each attempt under `RECHECK_TIMEOUT`.
async fn recheck_own_row(deps: &TurnDeps, ctx: &TurnContext) -> OwnRow {
    use kubeclaw_store::fence::FenceState;
    let Some(fence) = durable::fence_of(deps, &ctx.turn_id.0) else { return OwnRow::Gone };
    let clock = deps.live_turns.lease_clock();
    let deadline = tokio::time::Instant::now() + clock.recheck_bound();
    loop {
        let attempt = async {
            match kubeclaw_store::fence::state(&deps.pool, &fence).await? {
                FenceState::Held => {
                    // The instant before the renewal statement, like the lease loop's confirmation.
                    let renewing = tokio::time::Instant::now();
                    let renewed = kubeclaw_store::turn::renew_leases(&deps.pool, fence.owner, durable::LEASE).await?;
                    Ok(if renewed.contains(&(fence.turn, fence.execution)) { Some(renewing) } else { None })
                }
                FenceState::Lost | FenceState::Absent => Ok(None),
            }
        };
        match tokio::time::timeout(lease::RECHECK_TIMEOUT, attempt).await {
            Ok(Ok(renewed_at)) => {
                return match renewed_at {
                    Some(at) => {
                        clock.confirm(at);
                        OwnRow::Ours
                    }
                    None => OwnRow::Gone,
                };
            }
            Ok(Err::<Option<tokio::time::Instant>, sqlx::Error>(e)) => tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "checking the row of a self-stopped turn failed; retrying"),
            Err(_) => tracing::warn!(turn_id = %ctx.turn_id.0, "checking the row of a self-stopped turn timed out; retrying"),
        }
        if tokio::time::Instant::now() + lease::RECHECK_PAUSE >= deadline {
            return OwnRow::Unreachable;
        }
        tokio::time::sleep(lease::RECHECK_PAUSE).await;
    }
}

/// Settles the two steps that only LOOK fenced. `Fenced(LeaseLost)`: the row is checked ([`recheck_own_row`]); a row still ours becomes
/// `LeaseStalled`, a row that is not stays fenced, and an unreachable database stays fenced but is noted for the orphan sweep (which
/// ends the row and sends the End). A guarded write that only timed out (`fence::is_timed_out`): the row is read once under a short
/// bound; only a `Lost` row stays fenced, otherwise the turn fails with a plain database error.
async fn settle_step(deps: &TurnDeps, ctx: &TurnContext, step: Step) -> Step {
    match step {
        Step::Fenced(live::StopReason::LeaseLost) => match recheck_own_row(deps, ctx).await {
            OwnRow::Ours => Step::LeaseStalled,
            OwnRow::Gone => step,
            OwnRow::Unreachable => {
                deps.live_turns.note_locally_fenced(&ctx.turn_id.0);
                step
            }
        },
        Step::Finished(Err(e)) if kubeclaw_store::fence::is_timed_out(&e) => {
            let Some(f) = durable::fence_of(deps, &ctx.turn_id.0) else { return Step::Finished(Err(e)) };
            let verdict = kubeclaw_store::fence::timeout_verdict(&deps.pool, &f).await;
            let (step, note) = settle_timed_out(verdict, e);
            if note {
                deps.live_turns.note_locally_fenced(&ctx.turn_id.0);
            }
            step
        }
        other => other,
    }
}

/// The step for a guarded write that timed out, given the verdict of the recheck, and whether to note the turn as locally fenced.
/// `Ours` is a plain database failure; `Lost` stays the original error; `Unreachable` stays the original error too, and is noted so the
/// orphan sweep ends the row and sends the `lease_lost` End.
fn settle_timed_out(verdict: kubeclaw_store::fence::TimeoutVerdict, e: anyhow::Error) -> (Step, bool) {
    use kubeclaw_store::fence::TimeoutVerdict as V;
    match verdict {
        V::Ours => (Step::Finished(Err(anyhow::anyhow!("a guarded write timed out; the turn row is still this process's"))), false),
        V::Lost => (Step::Finished(Err(e)), false),
        V::Unreachable => (Step::Finished(Err(e)), true),
    }
}

/// The raced body of a turn (spec 4.4): the body against the cancel token, the deadline and the lease stop. `biased`, body first, so a
/// finished body wins over a stop that fires in the same poll. A body PANIC comes back as `Err` (the body future is already dropped).
async fn race_body(
    body: impl std::future::Future<Output = anyhow::Result<TurnOutput>>,
    cancel: Option<tokio_util::sync::CancellationToken>,
    deadline_at: tokio::time::Instant,
    live: &mut live::LiveTurnGuard,
) -> Result<Step, Box<dyn std::any::Any + Send>> {
    std::panic::AssertUnwindSafe(async {
        tokio::pin!(body);
        let cancelled = async {
            match &cancel {
                Some(token) => token.cancelled().await,
                // No slot (a direct `run_turn` call): nothing can cancel this turn.
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancelled);
        let deadline = tokio::time::sleep_until(deadline_at);
        tokio::pin!(deadline);
        tokio::select! {
            biased;
            r = &mut body => Step::Finished(r),
            _ = &mut cancelled => Step::Cancelled,
            _ = &mut deadline => Step::TimedOut,
            reason = live.stopped() => Step::Fenced(reason),
        }
    })
    .catch_unwind()
    .await
}

/// Step (1) of an interrupted turn's cleanup: a persisted assistant `tool_use` with no `tool_result` would wedge the conversation
/// (follow-up #18: the Anthropic API rejects it forever), so the turn's own rows are closed from the database. It writes under the turn's
/// fence and so runs BEFORE the row ends (a `fence` treats the turn's own ended row as lost). `Err(Fenced)`: another process holds the
/// turn and closes the history itself.
async fn close_interrupted_history(deps: &TurnDeps, ctx: &TurnContext, trail: &TurnTrail) -> Result<(), kubeclaw_store::fence::Fenced> {
    let fence = durable::fence_of(deps, &ctx.turn_id.0);
    match reconcile_unanswered_tool_uses_fenced(&deps.pool, ctx.conversation, &trail.rows(), fence.as_ref()).await {
        Ok(n) => tracing::info!(turn_id = %ctx.turn_id.0, synthetic_results = n, "turn interrupted: history reconciled"),
        Err(e) if kubeclaw_store::fence::is_fenced(&e) => return Err(kubeclaw_store::fence::Fenced),
        Err(e) => tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "turn interrupted: reconciling unanswered tool_use rows failed"),
    }
    Ok(())
}

/// The turn's row ends BEFORE its End is enqueued (W32 ordering rule, spec section 8 item 13): the fenced `end` write must succeed first,
/// so a zombie's stale End can never shadow the new owner's. An interrupted turn closes its history first (it writes under the fence,
/// which an ended row is not). `Err(Fenced)`: nothing more is written or sent. While the process drains the End goes first (the row stays
/// `running` for the next process when the End was only buffered; `send_ending` and the caller's tail decide then).
async fn end_row_before_end(
    deps: &TurnDeps,
    ctx: &TurnContext,
    ending: &Ending,
    trail: &TurnTrail,
    row_guard: &mut durable::TurnRowGuard,
    reason: kubeclaw_store::turn::EndReason,
) -> Result<(), kubeclaw_store::fence::Fenced> {
    if matches!(ending, Ending::Interrupted(_)) {
        Box::pin(close_interrupted_history(deps, ctx, trail)).await?;
    }
    // Sampled once, here: a shutdown that starts after this point only means the End goes out under the non-drain order (row already
    // ended), which is the safe order; the drain tail below re-reads the flag for its own decision. The race is benign.
    if deps.turn_control.is_shut_down() {
        return Ok(());
    }
    // An `acks` instance stores its End: the sink then writes this fenced `end` and the stored End in ONE transaction (all or nothing,
    // so a crash between the two cannot lose the End), and the guard's own `end` after the send is a no-op on the ended row.
    if let Some(fence) = row_guard.fence() {
        if deps.outbound.stage_end(&ctx.turn_id.0, fence, reason) {
            return Ok(());
        }
    }
    row_guard.end(reason).await
}

/// Owner admission before the End path (HA-D11 rule 0b): `Some(reason)` when this process no longer owns the turn.
fn fenced_at_admission(deps: &TurnDeps, ctx: &TurnContext) -> Option<&'static str> {
    durable::admit(deps, ctx).err().map(|_| "fenced")
}

/// A body PANIC (not a cancel) may have persisted an assistant `tool_use` with no result (the follow-up #18 wedge): close this turn's own
/// rows from the database, then let the panic continue to the channel's recovery handler (spec section 14 C3).
async fn unwind_after_panic(deps: &TurnDeps, ctx: &TurnContext, trail: &TurnTrail, panic: Box<dyn std::any::Any + Send>) -> ! {
    let fence = durable::fence_of(deps, &ctx.turn_id.0);
    if let Err(e) = reconcile_unanswered_tool_uses_fenced(&deps.pool, ctx.conversation, &trail.rows(), fence.as_ref()).await {
        tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "turn panicked: reconciling unanswered tool_use rows failed");
    }
    std::panic::resume_unwind(panic)
}

/// Why a step is a fenced ending: the lease stop, or a body that failed on a fenced write. `None` for every other step.
fn fenced_reason(step: &Step) -> Option<&'static str> {
    match step {
        Step::Fenced(live::StopReason::Fenced) => Some("fenced"),
        Step::Fenced(live::StopReason::LeaseLost) => Some("lease_lost"),
        Step::Finished(Err(e)) if kubeclaw_store::fence::is_fenced(e) => Some("fenced"),
        _ => None,
    }
}

/// The `Fenced` ending (HA-D2): writes nothing and sends nothing. The row is left to its new owner, the activity entry ends `Failed`, the
/// presence indicator is dropped without a frame, the outcome is `fenced` and one line says why.
fn end_fenced(
    ctx: &TurnContext,
    timer: &mut metrics::TurnTimer,
    activity: Option<activity::ActivityTurn>,
    trail: &TurnTrail,
    row_guard: &mut durable::TurnRowGuard,
    reason: &'static str,
) {
    tracing::info!(turn_id = %ctx.turn_id.0, instance_id = %ctx.channel_instance, principal_id = %ctx.principal.0, reason, "turn fenced");
    timer.set_outcome(metrics::TurnOutcome::Fenced);
    if let Some(a) = activity {
        a.end(activity::Outcome::Failed);
    }
    if let Some(p) = trail.take_presence() {
        p.abandon();
    }
    row_guard.leave_running();
}

/// What kind of error a turn ended with, read before `send_ending` consumes the ending (S3-6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndingError {
    /// Not an error ending (completed, cancelled, timed out).
    None,
    /// A deterministic refusal (quota, budget, anonymous denial, disabled principal, guard deny or guard-hook failure): the next process
    /// would only refuse again and answer a second time, so the row ends `failed` even while draining.
    Refusal,
    /// Any other failure: during the drain it may be the shutdown itself, so the row stays `running`.
    Other,
}

impl EndingError {
    fn of(ending: &Ending) -> Self {
        match ending {
            Ending::Finished(Err(e)) if is_refusal(e) || withholds_post_text(e) || e.downcast_ref::<RoundTripLimit>().is_some() => Self::Refusal,
            Ending::Finished(Err(_)) => Self::Other,
            _ => Self::None,
        }
    }
}

/// Whether a turn that ended with `reason` leaves its row `running` for the next process: only a non-refusal failure while the process
/// drains (spec 11 item 2; a refusal ends `failed` like outside the drain, S3-6).
fn failed_row_left_running(reason: kubeclaw_store::turn::EndReason, error: &EndingError, shut_down: bool) -> bool {
    reason == kubeclaw_store::turn::EndReason::Failed && shut_down && *error != EndingError::Refusal
}

/// Spec 3 (runtime safety): whether the End just buffered by a draining process is left for the next process's resume: reads the row
/// once (`resume_count`, `created_at`) and applies [`control::drain_end_left_for_resend`]. A failed or missing read says no (today's
/// behaviour). A `Buffered` End that is a stored outbox row (active mode) is never left: it is durable. Called only for a `Buffered` End.
async fn drain_end_left(deps: &TurnDeps, ctx: &TurnContext) -> bool {
    if !deps.turn_control.is_shut_down() {
        return false;
    }
    // A stored End is durable (active mode): the next process or another replica sends it from the row, so the turn ends as usual.
    if deps.outbound.end_is_stored(&ctx.channel_instance, &ctx.turn_id.0).await {
        return false;
    }
    let policy = deps.turn_control.restart_policy();
    let Ok(id) = ctx.turn_id.0.parse::<uuid::Uuid>() else { return false };
    let row = match kubeclaw_store::turn::get(&deps.pool, id).await {
        Ok(Some(row)) => row,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %ctx.turn_id.0, "reading the turn row for the drain-window End failed; ending it as usual");
            return false;
        }
    };
    let left = control::drain_end_left_for_resend(
        true,
        deps.outbound.instance_acks(&ctx.channel_instance),
        true,
        policy.max_resumes,
        row.resume_count,
        policy.resume_max_age,
        chrono::Utc::now() - row.created_at,
    );
    if left {
        tracing::info!(turn_id = %ctx.turn_id.0, "the End was only buffered while draining; the row stays running for the next process to resend it");
    }
    left
}

/// The single cleanup for a turn whose body was dropped (spec §4.4), in this order: close the
/// history ([`close_interrupted_history`], run before the row ends), send exactly ONE coded End (never rich content, but the failures recorded before the stop), audit. `on_turn_post` runs in
/// `run_turn` afterwards, as after any End.
async fn end_interrupted(
    deps: &TurnDeps,
    ctx: &TurnContext,
    why: Interrupt,
    trail: &TurnTrail,
) -> anyhow::Result<RouteOutcome> {
    // Exactly one End. No rich storage ran for this turn (it lives in the dropped body).
    let (code, message) = match &why {
        Interrupt::Cancelled(_) => (TURN_CANCELLED_CODE, TURN_CANCELLED_MESSAGE),
        Interrupt::TimedOut => (TURN_TIMED_OUT_CODE, TURN_TIMED_OUT_MESSAGE),
        Interrupt::LeaseLost => (LEASE_LOST_CODE, LEASE_LOST_MESSAGE),
    };
    let outcome = deps
        .outbound
        .send_end_coded_with_failures(&ctx.turn_id.0, code, message, trail.failures())
        .await;
    // Audit: a cancel names its canceller; a deadline stop is a warn line.
    match &why {
        Interrupt::Cancelled(Some(by)) => audit_turn_cancel(&deps.pool, &ctx.turn_id.0, by).await,
        Interrupt::Cancelled(None) => tracing::warn!(
            turn_id = %ctx.turn_id.0,
            "turn cancelled with no recorded canceller"
        ),
        Interrupt::LeaseLost => tracing::warn!(
            turn_id = %ctx.turn_id.0,
            "turn stopped itself: its lease renewals stalled while its row was still this process's; ended interrupted"
        ),
        Interrupt::TimedOut => tracing::warn!(
            turn_id = %ctx.turn_id.0,
            max_seconds = deps.turn_control.max_turn().as_secs(),
            "turn exceeded its deadline and was stopped"
        ),
    }
    outcome
}

/// Assistant rows of `messages` with at least one `tool_use` that no later `tool` row answers.
fn assistant_rows_with_unanswered_tool_use(messages: &[StoredMessage]) -> Vec<i64> {
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role == StoreRole::Assistant)
        .filter(|(pos, m)| {
            let answered: HashSet<&str> = messages[pos + 1..]
                .iter()
                .filter(|x| x.role == StoreRole::Tool)
                .filter_map(|x| context::tool_result_id(&x.content))
                .collect();
            context::tool_use_ids(&m.content)
                .into_iter()
                .any(|id| !answered.contains(id))
        })
        .map(|(_, m)| m.id)
        .collect()
}

/// Restart recovery's eager heal (docs/specs/2026-11-30-v2-durable-turns.md T7): closes every unanswered `tool_use` of the conversation
/// with a synthetic `tool_result`, the same repair `close_orphan_tool_uses` does lazily at the next turn. Only correct while no turn
/// runs on the conversation (the caller checks the slot). Idempotent; returns how many rows it wrote.
pub(crate) async fn heal_orphan_tool_uses(pool: &sqlx::PgPool, conversation: ConversationId) -> anyhow::Result<usize> {
    let loaded = load_context(pool, conversation).await?;
    let rows = assistant_rows_with_unanswered_tool_use(&loaded.messages);
    if rows.is_empty() {
        return Ok(0);
    }
    reconcile_unanswered_tool_uses(pool, conversation, &rows).await
}

/// Defence in depth for the dropped-INSERT window (spec risk 172): an assistant row whose INSERT
/// was dropped in flight but committed anyway is in no turn's `TurnTrail`, so neither cleanup path
/// reconciled it and every later prompt would carry an orphan `tool_use` (the follow-up #18 wedge).
/// At the start of a turn the slot guarantees no other turn runs on this conversation, so every
/// unanswered `tool_use` in the loaded history belongs to a dead turn: close it (persisted,
/// idempotent, in `tool_use` order). Best-effort: a failure is logged and the turn proceeds
/// exactly as it would have before.
async fn close_orphan_tool_uses(deps: &TurnDeps, ctx: &TurnContext) {
    let loaded = match load_context(&deps.pool, ctx.conversation).await {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = ?e, turn_id = %ctx.turn_id.0, "checking history for orphan tool_use rows failed");
            return;
        }
    };
    let rows = assistant_rows_with_unanswered_tool_use(&loaded.messages);
    if rows.is_empty() {
        return;
    }
    let fence = durable::fence_of(deps, &ctx.turn_id.0);
    match reconcile_unanswered_tool_uses_fenced(&deps.pool, ctx.conversation, &rows, fence.as_ref()).await {
        Ok(n) => tracing::warn!(
            turn_id = %ctx.turn_id.0, assistant_rows = rows.len(), synthetic_results = n,
            "closed orphan tool_use rows left by an earlier turn"
        ),
        Err(e) => tracing::error!(
            error = ?e, turn_id = %ctx.turn_id.0,
            "closing orphan tool_use rows left by an earlier turn failed"
        ),
    }
}

/// Closes the history of an interrupted turn (spec §4.4): for each of the turn's OWN assistant
/// rows (`assistant_rows`, the ids it persisted; another turn's rows are never touched), every
/// `tool_use` id not answered by a later `tool` row gets a synthetic erroring `tool_result`, in
/// `tool_use` order. It reads the database, never the dropped body's memory, so it is correct
/// however far the body got and idempotent. Each synthetic row is a single
/// `INSERT .. WHERE NOT EXISTS` (a real result committed since the read is never doubled). Returns
/// how many rows it wrote; a failed READ is an `Err`, never `Ok(0)`. A failed single write is
/// logged and the rest still run. Residual window (spec risk): a body INSERT dropped in flight
/// that commits only after this statement's snapshot still doubles.
#[doc(hidden)]
pub async fn reconcile_unanswered_tool_uses(
    pool: &sqlx::PgPool,
    conversation: ConversationId,
    assistant_rows: &[i64],
) -> anyhow::Result<usize> {
    reconcile_unanswered_tool_uses_fenced(pool, conversation, assistant_rows, None).await
}

/// [`reconcile_unanswered_tool_uses`] for a turn's own rows: with `Some(fence)` every synthetic row is written under the turn's fence,
/// and a fenced write stops the pass with `Err(Fenced)` (another process holds the turn; it closes the history itself).
pub async fn reconcile_unanswered_tool_uses_fenced(
    pool: &sqlx::PgPool,
    conversation: ConversationId,
    assistant_rows: &[i64],
    fence: Option<&kubeclaw_store::fence::Fence>,
) -> anyhow::Result<usize> {
    let loaded = load_context(pool, conversation).await?;
    let mut written = 0;
    for row in assistant_rows {
        let Some(pos) = loaded.messages.iter().position(|m| m.id == *row) else {
            continue;
        };
        let wanted: Vec<String> = context::tool_use_ids(&loaded.messages[pos].content)
            .into_iter()
            .map(str::to_string)
            .collect();
        let answered: HashSet<String> = loaded.messages[pos + 1..]
            .iter()
            .filter(|m| m.role == StoreRole::Tool)
            .filter_map(|m| context::tool_result_id(&m.content).map(str::to_string))
            .collect();
        for id in wanted.iter().filter(|id| !answered.contains(*id)) {
            let content =
                serde_json::json!([tool_result_block(id, TOOL_CALL_INTERRUPTED_MESSAGE, true)]);
            let res = kubeclaw_store::conversation::insert_tool_result_unless_answered(
                pool,
                conversation,
                &content,
                id,
                *row,
                fence,
            )
            .await;
            match res {
                Ok(n) => written += n as usize,
                Err(e) if kubeclaw_store::fence::is_fenced(&e) => return Err(e),
                Err(e) => tracing::error!(
                    error = ?e, tool_use_id = %id,
                    "persisting a synthetic interrupted tool_result failed"
                ),
            }
        }
    }
    Ok(written)
}

/// The fixed, generic message `run_turn` puts on the wire for every
/// `run_turn_body` error, in place of the error's own text -- same rule
/// `channel::mod`'s identity/conversation failure paths and
/// `broker::proxy`'s `opaque_error` already enforce. `pub` so tests can
/// assert against this exact string rather than duplicating the literal.
/// A quota denial, as a distinct type so `run_turn` can tell it apart from
/// an internal failure without string-matching an error message.
///
/// Spec §7 requires quota denials be distinguishable on the wire. They were
/// not: every `run_turn_body` error collapsed into `TURN_ERROR_MESSAGE`, so
/// an operator who enabled anonymous access but forgot to provision a bucket
/// saw exactly what a database outage produces. That makes a correctly
/// denied turn look like a broken one, and sends them debugging the wrong
/// thing.
///
/// Unlike the internal errors `TURN_ERROR_MESSAGE` exists to withhold, this
/// one is safe to surface: it describes the caller's own quota state and
/// leaks no catalog, schema or infrastructure detail.
#[derive(Debug)]
pub struct QuotaExceeded {
    pub retry_after_secs: u64,
}

impl std::fmt::Display for QuotaExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "quota exceeded; retry after {}s", self.retry_after_secs)
    }
}

impl std::error::Error for QuotaExceeded {}

/// (fu-11, review follow-up) The anonymous-fail-closed quota denial
/// (`quota::QuotaDecision::AnonymousDenied`), as its own type -- sibling to
/// `QuotaExceeded` above, never folded into it. There is no
/// `retry_after_secs` to carry: this principal was never going to be
/// allowed regardless of how long it waited, so a caller must never
/// render a numeric wait for it (the bug this follow-up fixes: rendering
/// it as `QuotaExceeded { retry_after_secs: u64::MAX }` produced "retry
/// after 18446744073709551615s").
#[derive(Debug)]
pub struct AnonymousQuotaDenied;

impl std::fmt::Display for AnonymousQuotaDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", quota::ANONYMOUS_DENIED_MESSAGE)
    }
}

impl std::error::Error for AnonymousQuotaDenied {}

/// (fix round 1, spec review finding #1) A10's exact wire text (spec
/// `docs/specs/2026-09-27-v2-attachments.md` A10) must reach the channel
/// verbatim, not collapse into `TURN_ERROR_MESSAGE` -- same
/// distinguishability rule `QuotaExceeded` already established for a
/// caller-actionable, non-leaking condition. Raised in place of the bare
/// `anyhow::bail!` this type replaces at the audio-no-hook check
/// (`run_turn_body`, A10).
#[derive(Debug)]
pub struct AudioTranscriptionUnavailable;

impl std::fmt::Display for AudioTranscriptionUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "audio attachments need a transcription capability; none is enabled"
        )
    }
}

impl std::error::Error for AudioTranscriptionUnavailable {}

/// The speech-to-text fallback (docs/specs/2026-12-03-v2-voice.md section 3) could not transcribe the turn's voice notes: the upstream
/// failed, or more than `stt::MAX_STT_ITEMS` uncovered voice notes arrived. The text is fixed and carries no upstream detail.
#[derive(Debug)]
pub struct AudioTranscriptionFailed;

impl std::fmt::Display for AudioTranscriptionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio transcription failed")
    }
}

impl std::error::Error for AudioTranscriptionFailed {}

/// G5a (spec 6.2): a message carried a document attachment and no hook handled it. The text is static and names what to fix (the
/// opt-in `mime` filter); it echoes no filename, MIME or capability. Raised in `run_turn_body` after the audio check and before
/// the user row is persisted.
#[derive(Debug)]
pub struct DocumentExtractionUnavailable;

impl std::fmt::Display for DocumentExtractionUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "document attachments need a capability whose on_attachment mime filter covers them; none is enabled"
        )
    }
}

impl std::error::Error for DocumentExtractionUnavailable {}

/// G5a follow-up (spec 5.2): the documents this message would send natively exceed the budget. Static text, no filename or
/// size. Raised in step 7 after the coverage and native marking, before the user row is persisted.
#[derive(Debug)]
pub struct DocumentTooLargeForModel;

impl std::fmt::Display for DocumentTooLargeForModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the documents in this message are too large for the model to read directly; send a smaller document, or ask the \
             operator to enable a capability that extracts them"
        )
    }
}

impl std::error::Error for DocumentTooLargeForModel {}

/// C7 layer 2: a large attachment (above 5 MiB) that no `on_attachment` hook which received it covered (non-blank text) or consumed.
/// The model never sees a large item's bytes and nothing else can process it, so the message is refused before it is persisted.
/// Static, actionable and free of user content: no filename, no size.
#[derive(Debug)]
pub struct AttachmentTooLargeUnhandled;

impl std::fmt::Display for AttachmentTooLargeUnhandled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "This file is too large to process here.")
    }
}

impl std::error::Error for AttachmentTooLargeUnhandled {}

/// G5a follow-up (spec 6.1): an `on_attachment` capability's payload exceeded `hooks::MAX_INLINE_CONTENT_BYTES`. `on_attachment`
/// is always fail-closed, so this covers every kind. The capability name, hook spelling and byte count go to the log
/// (`run_phase`), never the wire.
#[derive(Debug)]
pub struct AttachmentsTooLarge;

impl std::fmt::Display for AttachmentsTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the attachments in this message are too large to send to a capability together; send them in separate messages"
        )
    }
}

impl std::error::Error for AttachmentsTooLarge {}

/// (fix round 1) A5's ownership rejection, as its own type -- the channel
/// gets a clear, actionable message instead of `TURN_ERROR_MESSAGE`, never
/// the attacker-supplied sha256 itself (that stays in the `tracing::warn!`
/// line at the rejection site, Debug-escaped, per `channel_instance =
/// ?ctx.channel_instance, sha256 = ?sha256`). Deliberately vague about
/// WHY -- "not found" covers both "never uploaded" and "uploaded by a
/// different instance" -- the wire is not the place to teach a prober
/// which case it hit.
#[derive(Debug)]
pub struct AttachmentNotOwned;

impl std::fmt::Display for AttachmentNotOwned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "attachment not found for this channel")
    }
}

impl std::error::Error for AttachmentNotOwned {}

/// (fix round 1) `kubeclaw_store::attachment::BlobGone`, translated to a
/// wire-safe, user-actionable message at the point it is caught -- sibling
/// to `AttachmentNotOwned` above, same reasoning: never echoes the sha256
/// on the wire (it is logged separately, Debug-escaped, at the catch
/// site).
#[derive(Debug)]
pub struct AttachmentGone;

impl std::fmt::Display for AttachmentGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "attachment no longer available; please re-upload")
    }
}

impl std::error::Error for AttachmentGone {}

/// (S3-T4) A turn for a principal whose `"user".status` is not `'active'`.
/// Sibling to `AnonymousQuotaDenied` above -- same "not permitted" wording
/// (`quota::ANONYMOUS_DENIED_MESSAGE`; a disabled account genuinely has no
/// access, the same fact that message already states), its own type so
/// `run_turn` can render it on the wire instead of collapsing it into
/// `TURN_ERROR_MESSAGE`. This is the caller's own state, not an internal
/// failure or a leak of anything sensitive: it says nothing `authenticated_
/// principal`'s 401 for the same case doesn't already say on the admin
/// surface.
#[derive(Debug)]
pub struct PrincipalDisabled;

impl std::fmt::Display for PrincipalDisabled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", quota::ANONYMOUS_DENIED_MESSAGE)
    }
}

impl std::error::Error for PrincipalDisabled {}

/// The wire code every generic turn failure carries (`send_end`'s `error: Some(..)` renders it).
pub const TURN_ERROR_CODE: &str = "turn_error";

pub const TURN_ERROR_MESSAGE: &str = "an internal error occurred while processing this turn";

/// What a task delivery adds to a follow-up turn (spec §9.3): the synthetic pair, persisted INSIDE the turn
/// by `store::task::inject_result`, and the rich state (the user-audience blobs of the result) that the
/// turn's own `finish_turn` stores and links to its final assistant message.
pub struct TaskInjection {
    pub task_id: kubeclaw_store::task::TaskId,
    /// `toolu_task_<32 hex>`: the synthetic pair's tool_use id AND the guard's `kubeclaw/tool_use_id`.
    pub tool_use_id: String,
    /// `TaskRow.capability`: the guard's `tool`.
    pub tool: String,
    /// `task_header(..)` with the status already chosen; no result text.
    pub header: String,
    /// The RAW `{"content": [...], "isError": bool}`, moved out of the row, never copied.
    pub raw: serde_json::Value,
    /// True for a timed-out task (the core timeout text) and for a self-cancelled task without a reason (nothing to guard): never
    /// guarded.
    pub core_text: bool,
    /// `Some(task::cancel_core_line(..))` only for a task its capability cancelled: framed under the header by `finish_member`,
    /// never in `raw`, so no guard sees it and no verdict removes it.
    pub core_line: Option<String>,
    /// The typed failure to report with this follow-up's End: `tool_timed_out` for a timed-out task, `tool_error` for a
    /// failed job, `capability_error` for a failed capability task, none for a completed one
    /// (docs/specs/2026-10-30-v2-typed-tool-failures.md 4.8).
    pub failure: Option<failure::FailureCode>,
    /// The task's finished output, read by `run_followup` (never by `build_injection`, which stays pure); `None` for every task
    /// without one.
    pub output: Option<OutputPreview>,
    /// True for a group member whose content is NOT in `raw` (`raw` is `Value::Null`): the turn body loads it with
    /// `task::load_result_content` one member at a time, so a group never holds more than one raw result.
    pub lazy_raw: bool,
    /// The stored `isError` of a `lazy_raw` result (known from the metadata read); unused otherwise.
    pub raw_is_error: bool,
    /// `Some(channel instance)` for a group Job member: the turn body loads its 5a output preview (`load_output_preview`).
    pub lazy_output: Option<String>,
    /// D4: the run a delivered `source = 'agent'` task belongs to (the task id IS the run id); `None` for every other source.
    pub agent_run: Option<uuid::Uuid>,
    /// The tool name the output rules select by (`task::store_result::rule_tool_of`, the writers' own rule): NOT `tool`, which is the
    /// row's `capability` column.
    pub rule_tool: Option<String>,
    /// `(row capability, origin_tool)` for a `capability` row whose `origin_tool` is not null; `None` otherwise: the guard's `capability`
    /// and `raw_tool`.
    pub capability_tool: Option<(String, String)>,
    /// The row's `result_filtered` is not `none`: the writer's pass over `raw`.
    pub result_filtered: bool,
}

/// A task's finished output as the follow-up turn sees it (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPreview {
    pub sha256: String,
    pub size: i64,
    /// `att_` + 12 hex of `sha256`: what the model and a later tool address the file by.
    pub handle: String,
    /// The stored mime when allowed, else `application/octet-stream` (`task::delivery::output_mime`).
    pub mime: String,
    /// The first at most 16 000 characters; `None` = the blob could not be read (the task is delivered without its output).
    pub text: Option<String>,
    /// The task failed or timed out: the block and the attachment name say so.
    pub failed: bool,
}

/// What `store::task::inject_result` must compare, clear and (when `bind`) bind for the output (spec 4.7 item 5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlipPlan {
    pub sha256: String,
    /// False under D15 (a guard withheld or replaced the Job's result) and for a missing blob.
    pub bind: bool,
}

/// A `TaskInjection` after the guard's verdict: what `inject_result` persists and the rich state the turn keeps.
pub struct FinishedInjection {
    pub assistant_content: serde_json::Value,
    pub tool_content: serde_json::Value,
    pub rich: rich::TurnRichState,
    pub output: Option<FlipPlan>,
}

/// What one member contributes to the follow-up: the persisted blocks and the output flip. The rich state is the turn's shared one.
pub struct FinishedMember {
    pub assistant_content: serde_json::Value,
    pub tool_content: serde_json::Value,
    pub output: Option<FlipPlan>,
    /// D4: for an agent task, the member's text AFTER the guard's verdict (no framing header), for the run's `result_preview`.
    pub agent_preview: Option<(uuid::Uuid, String)>,
}

/// One framed member waiting for the follow-up's single persist.
struct FinishedMemberEntry {
    task_id: kubeclaw_store::task::TaskId,
    failure: Option<failure::FailureCode>,
    tool: String,
    member: FinishedMember,
}

/// The injection transaction (spec 4.6 item 5): an ungrouped task through `inject_result` (one pair), a group through
/// `inject_group_results` (one assistant message, one Tool row per member, every member and the group flipped, the output blobs
/// bound, all or nothing). `AlreadyHandled` has the two meanings of `inject_result`'s, for the whole group: this turn adds nothing,
/// the caller re-reads and defers only what is still pending. Typed failures are recorded AFTER the commit, in member order.
async fn persist_followup(
    deps: &TurnDeps,
    ctx: &TurnContext,
    trail: &TurnTrail,
    group: Option<&GroupInjection>,
    mut finished: Vec<FinishedMemberEntry>,
) -> anyhow::Result<()> {
    use kubeclaw_store::task::{InjectOutcome, OutputFlip};
    let outcome = match group {
        None => {
            let f = finished.first().expect("one member");
            let flip = f.member.output.as_ref().map(|p| OutputFlip { sha256: &p.sha256, bind: p.bind });
            kubeclaw_store::task::inject_result(
                &deps.pool,
                f.task_id,
                ctx.conversation,
                &f.member.assistant_content,
                &f.member.tool_content,
                flip,
                durable::turn_link(deps, ctx, Some(kubeclaw_store::turn::TurnKind::TaskResult)),
            )
            .await?
        }
        Some(g) => {
            if let Some(first) = finished.first_mut() {
                crate::task::delivery::prefix_group_header(&mut first.member.tool_content, &g.header);
            }
            let members: Vec<(kubeclaw_store::task::TaskId, Option<OutputFlip<'_>>)> = finished
                .iter()
                .map(|f| (f.task_id, f.member.output.as_ref().map(|p| OutputFlip { sha256: &p.sha256, bind: p.bind })))
                .collect();
            // Distinct shas of the members that bind, in creation order: identical bytes are one blob and one `ord`.
            let mut bind_shas: Vec<String> = Vec::new();
            for f in &finished {
                if let Some(p) = f.member.output.as_ref().filter(|p| p.bind) {
                    if !bind_shas.contains(&p.sha256) {
                        bind_shas.push(p.sha256.clone());
                    }
                }
            }
            let assistant: Vec<serde_json::Value> = finished
                .iter()
                .flat_map(|f| f.member.assistant_content.as_array().cloned().unwrap_or_default())
                .collect();
            let tool_rows: Vec<serde_json::Value> = finished.iter().map(|f| f.member.tool_content.clone()).collect();
            kubeclaw_store::task_group::inject_group_results(
                &deps.pool,
                g.group_id,
                ctx.conversation,
                &members,
                &bind_shas,
                &serde_json::Value::Array(assistant),
                &tool_rows,
                durable::turn_link(deps, ctx, Some(kubeclaw_store::turn::TurnKind::TaskGroupResult)),
            )
            .await?
        }
    };
    match outcome {
        InjectOutcome::Injected { .. } => {
            // Rides this follow-up's End, in member order, so the user is told even if the model's prose is silent.
            for f in &finished {
                if let Some(code) = f.failure {
                    trail.record_failure(&f.tool, code);
                }
            }
            Ok(())
        }
        InjectOutcome::AlreadyHandled => anyhow::bail!("task result already delivered"),
    }
}

/// The assistant rows THIS turn persisted, so the interrupted-turn cleanup closes only its own
/// `tool_use`s (never another turn's on the same conversation, e.g. a slot-less scheduled turn).
#[derive(Default)]
struct TurnTrail {
    rows: std::sync::Mutex<Vec<i64>>,
    presence: std::sync::Mutex<Option<presence::PresenceGuard>>,
    /// Tool outcomes and usage for an opted-in `on_turn_post` (spec 4.6, 4.7). Outlives a dropped body.
    metrics: std::sync::Mutex<metrics::TurnMetrics>,
    /// The typed tool failures of this turn (capped log; outlives a dropped body).
    failures: failure::FailureLog,
    /// Hook notices read from `on_tool_result` and `on_turn_post` (docs/specs/2026-10-30-v2-hook-notices.md 4.5): first per (hook,
    /// capability) wins; enqueued once, after `run_turn_post_hooks`. Outlives a dropped body.
    notices: notice::NoticeBuffer,
    /// The schedules this turn created: appended once to a completed turn's End (`send_ending`), never stored.
    core_notes: core_note::CoreNoteBuffer,
}

impl TurnTrail {
    fn add_core_note(&self, n: core_note::CoreNote) {
        self.core_notes.add(n);
    }
    fn take_core_notes(&self) -> Vec<core_note::CoreNote> {
        self.core_notes.take()
    }

    fn drop_notices_after(&self, batch: u32, call: u32) {
        self.notices.drop_after(batch, call);
    }

    fn add_notices(&self, notices: Vec<hooks::Notice>, pos: notice::NoticePos) {
        for n in notices {
            self.notices.add_at(n, pos);
        }
    }
    fn record_failure(&self, tool: &str, code: failure::FailureCode) {
        self.failures.record(tool, code);
    }
    fn failures(&self) -> Vec<kubeclaw_proto::channel::ToolFailure> {
        self.failures.snapshot()
    }
    fn metrics(&self) -> std::sync::MutexGuard<'_, metrics::TurnMetrics> {
        self.metrics.lock().unwrap_or_else(|p| p.into_inner())
    }
    /// The `tools` / `usage` / `tools_truncated` members the opted-in `on_turn_post` rows get.
    fn metadata(&self) -> serde_json::Value {
        self.metrics().to_json()
    }
    fn set_presence(&self, g: Option<presence::PresenceGuard>) {
        *self.presence.lock().unwrap_or_else(|p| p.into_inner()) = g;
    }
    fn take_presence(&self) -> Option<presence::PresenceGuard> {
        self.presence
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }
    fn record(&self, assistant_row: i64) {
        self.rows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(assistant_row);
    }
    fn rows(&self) -> Vec<i64> {
        self.rows.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// How `run_turn`'s race resolved (spec §4.4). The race is advisory: the registry decides
/// (`TurnControl::begin_end`, spec R7).
enum Step {
    Finished(anyhow::Result<TurnOutput>),
    Cancelled,
    TimedOut,
    /// The lease stop fired (`LiveTurnGuard::stopped`); `run_turn_inner` ends it `Fenced` before `resolve_end`.
    Fenced(live::StopReason),
    /// The lease stop fired, and the database says the row is still this process's: the turn ends `interrupted` with an End.
    LeaseStalled,
}

/// How the turn ends once `begin_end` has been asked. Pure, so every combination is unit
/// tested.
enum Ending {
    Interrupted(Interrupt),
    Finished(anyhow::Result<TurnOutput>),
}

/// A cancel that was RECORDED before `begin_end` is always honoured, whichever arm won the
/// race (the canceller was told "cancelled"); otherwise the arm decides.
fn resolve_end(step: Step, decision: control::EndDecision) -> Ending {
    match (decision, step) {
        (control::EndDecision::Cancelled(by), _) => {
            Ending::Interrupted(Interrupt::Cancelled(Some(by)))
        }
        (control::EndDecision::Natural, Step::Cancelled) => {
            Ending::Interrupted(Interrupt::Cancelled(None))
        }
        (control::EndDecision::Natural, Step::TimedOut) => Ending::Interrupted(Interrupt::TimedOut),
        (control::EndDecision::Natural, Step::LeaseStalled) => Ending::Interrupted(Interrupt::LeaseLost),
        (control::EndDecision::Natural, Step::Finished(r)) => Ending::Finished(r),
        // `run_turn_inner` ends a fenced step before it gets here; a caller that does not is told it failed.
        (control::EndDecision::Natural, Step::Fenced(_)) => Ending::Finished(Err(anyhow::Error::new(kubeclaw_store::fence::Fenced))),
    }
}

enum Interrupt {
    /// The turn stopped itself (renewals stalled) but its row is still this process's (see `recheck_own_row`).
    LeaseLost,
    /// `None`: the cancel arm fired but no canceller was recorded (cannot happen with a
    /// real `TurnControl`; logged, never invented).
    Cancelled(Option<control::Canceller>),
    TimedOut,
}

/// Spec §5. Asserted against by name in tests, never by literal.
pub const TURN_CANCELLED_CODE: &str = "turn_cancelled";
pub const TURN_CANCELLED_MESSAGE: &str = "this turn was cancelled";
pub const TURN_TIMED_OUT_CODE: &str = "turn_timed_out";
pub const TURN_TIMED_OUT_MESSAGE: &str = "this turn exceeded its time limit and was stopped";
/// The End code of a turn stopped at `MAX_TURN_ITERATIONS` model and tool round trips without a final reply.
pub const TURN_ROUND_TRIP_LIMIT_CODE: &str = "turn_round_trip_limit";

/// A turn stopped at its round-trip limit; `running_tasks` are the background tasks it started that are still running.
#[derive(Debug)]
pub struct RoundTripLimit {
    pub running_tasks: Vec<uuid::Uuid>,
}

impl std::fmt::Display for RoundTripLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&round_trip_limit_message(&self.running_tasks))
    }
}

impl std::error::Error for RoundTripLimit {}

/// The fixed End text of a turn stopped at its round-trip limit, naming up to ten still-running tasks the turn started.
pub fn round_trip_limit_message(ids: &[uuid::Uuid]) -> String {
    const SHOWN: usize = 10;
    let head = format!("this turn stopped at its limit of {MAX_TURN_ITERATIONS} model and tool round trips");
    match ids {
        [] => format!("{head}; any background task it started keeps running and its result will arrive in this conversation"),
        [one] => format!("{head}; background task {one} that it started keeps running and its result will arrive in this conversation"),
        many => {
            let shown = many.iter().take(SHOWN).map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
            let more = if many.len() > SHOWN { format!(" and {} more", many.len() - SHOWN) } else { String::new() };
            format!("{head}; background tasks {shown}{more} that it started keep running and their results will arrive in this conversation")
        }
    }
}
/// HA-D2: the End of a turn this process stopped itself because its lease renewals stalled, while the turn row was still its own
/// (`conclude_turn`'s recheck, or the orphan sweep for a row the database never answered about). The code is an open string on the wire.
pub const LEASE_LOST_CODE: &str = "lease_lost";
pub const LEASE_LOST_MESSAGE: &str =
    "this turn was stopped because the coordinator lost contact with its database; it may have partly completed. Send it again if needed.";
/// The model-visible text of the synthetic `tool_result` a cancelled/timed-out turn
/// persists for an unanswered `tool_use` (spec §4.4).
pub const TOOL_CALL_INTERRUPTED_MESSAGE: &str =
    "tool call interrupted before completing (the turn was cancelled or timed out)";

/// One `authz_audit` row naming who cancelled a turn. Best-effort: a failed
/// insert is logged and never blocks the turn's End.
pub async fn audit_turn_cancel(pool: &sqlx::PgPool, turn_id: &str, by: &control::Canceller) {
    let verb = match by {
        control::Canceller::Principal(_) | control::Canceller::Channel(_) => "invoke",
        control::Canceller::Admin(_) => "admin",
    };
    let reason = match by {
        control::Canceller::Channel(instance) => {
            format!("turn cancelled by channel {instance} (conversation deleted)")
        }
        control::Canceller::Principal(p) | control::Canceller::Admin(p) => {
            format!("turn cancelled by {} {}", by.kind(), p.0)
        }
    };
    if let Err(e) = kubeclaw_store::audit::insert_turn_cancel_audit(
        pool,
        by.principal().map(|p| p.0),
        &format!("turn:{turn_id}"),
        verb,
        &reason,
        turn_id,
    )
    .await
    {
        tracing::error!(error = %e, turn_id = %turn_id, "writing the turn-cancel audit row failed");
    }
    tracing::info!(
        turn_id = %turn_id, canceller = by.kind(), principal = ?by.principal().map(|p| p.0),
        "turn cancelled"
    );
}

#[cfg(test)]
mod wire_error_tests {
    use super::*;

    /// A sha256 that must never appear in any wire-facing string this
    /// module produces -- every attachment-related arm below is checked
    /// against it, not just checked for the expected positive text.
    const SHA: &str = "deadbeefcafef00d";

    #[test]
    fn quota_exceeded_carries_its_retry_after_onto_the_wire() {
        let err: anyhow::Error = QuotaExceeded {
            retry_after_secs: 42,
        }
        .into();
        assert_eq!(wire_error_text(&err), "quota exceeded; retry after 42s");
    }

    #[test]
    fn anonymous_quota_denied_uses_the_fixed_message_never_a_numeric_retry_after() {
        let err: anyhow::Error = AnonymousQuotaDenied.into();
        assert_eq!(wire_error_text(&err), quota::ANONYMOUS_DENIED_MESSAGE);
    }

    #[test]
    fn only_the_anonymous_denial_carries_the_anonymous_no_bucket_reason() {
        let anon: anyhow::Error = AnonymousQuotaDenied.into();
        assert_eq!(refusal_reason(&anon), Some("anonymous_no_bucket"));
        let disabled: anyhow::Error = PrincipalDisabled.into();
        assert_eq!(refusal_reason(&disabled), None);
        assert_eq!(refusal_reason(&anyhow::anyhow!("boom")), None);
    }

    #[test]
    fn principal_disabled_uses_the_not_permitted_message_not_the_generic_error() {
        let err: anyhow::Error = PrincipalDisabled.into();
        assert_eq!(wire_error_text(&err), quota::ANONYMOUS_DENIED_MESSAGE);
    }

    #[test]
    fn audio_transcription_unavailable_is_a10s_exact_text() {
        let err: anyhow::Error = AudioTranscriptionUnavailable.into();
        assert_eq!(
            wire_error_text(&err),
            "audio attachments need a transcription capability; none is enabled"
        );
    }

    #[test]
    fn audio_transcription_failed_is_the_fixed_text_and_distinct_from_unavailable() {
        let err: anyhow::Error = AudioTranscriptionFailed.into();
        assert_eq!(wire_error_text(&err), "audio transcription failed");
        assert!(!is_refusal(&err));
        assert_ne!(wire_error_text(&err), AudioTranscriptionUnavailable.to_string());
    }

    #[test]
    fn document_extraction_unavailable_is_the_exact_static_text_and_not_a_refusal() {
        let err: anyhow::Error = DocumentExtractionUnavailable.into();
        assert_eq!(
            wire_error_text(&err),
            "document attachments need a capability whose on_attachment mime filter covers them; none is enabled"
        );
        assert!(!is_refusal(&err));
        assert_ne!(
            wire_error_text(&err),
            AudioTranscriptionUnavailable.to_string()
        );
    }

    #[test]
    fn the_two_size_errors_are_their_exact_static_texts_and_not_refusals() {
        let e: anyhow::Error = DocumentTooLargeForModel.into();
        assert_eq!(
            wire_error_text(&e),
            "the documents in this message are too large for the model to read directly; send a smaller document, or ask the operator to enable a capability that extracts them"
        );
        assert!(!is_refusal(&e));
        let e: anyhow::Error = AttachmentsTooLarge.into();
        assert_eq!(
            wire_error_text(&e),
            "the attachments in this message are too large to send to a capability together; send them in separate messages"
        );
        assert!(!is_refusal(&e));
        assert_ne!(
            wire_error_text(&DocumentTooLargeForModel.into()),
            DocumentExtractionUnavailable.to_string()
        );
    }

    fn blob(mime: &str) -> kubeclaw_store::attachment::BlobRow {
        kubeclaw_store::attachment::BlobRow {
            channel_instance_id: "c".into(),
            sha256: "0".repeat(64),
            mime: mime.into(),
            size: 3,
        }
    }

    fn doc_rec(received: &[usize], text: &str) -> hooks::HookRecord {
        hooks::HookRecord {
            capability: "x".into(),
            hook: "kubeclaw/on_attachment",
            received_audio: false,
            received: received.to_vec(),
            content: if text.is_empty() {
                serde_json::json!([])
            } else {
                serde_json::json!([{"type": "text", "text": text}])
            },
            meta: None,
            outcome: hooks::HookOutcome::Ok,
            on_error: kubeclaw_store::hook_config::OnError::Closed,
            retain: false,
        }
    }

    const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

    #[test]
    fn native_marking_skips_covered_documents_and_non_documents_and_keeps_index_order() {
        let owned = [
            blob("image/png"),
            blob("application/pdf"),
            blob("text/csv"),
            blob("audio/wav"),
        ];
        let readable = |m: &str| m == "application/pdf" || m == "text/csv";
        // Nothing covers: both documents are native, at their ORIGINAL indices.
        assert_eq!(
            native_document_indices(&owned, &[], readable).unwrap(),
            vec![1, 2]
        );
        // A hook that received index 1 and answered covers it only.
        let r = [doc_rec(&[1], "pdf text")];
        assert_eq!(
            native_document_indices(&owned, &r, readable).unwrap(),
            vec![2]
        );
        // A blank answer does not cover.
        let r = [doc_rec(&[1], "")];
        assert_eq!(
            native_document_indices(&owned, &r, readable).unwrap(),
            vec![1, 2]
        );
    }

    #[test]
    fn a_kindless_legacy_blob_before_a_document_keeps_the_documents_owned_index() {
        // Index 0 has no attachment kind (never sent to hooks); the document sits at index 1 of `owned`, the same index
        // `attachment_descriptors` stamps, so a hook that received index 1 covers exactly it.
        let owned = [
            blob("application/x-legacy"),
            blob("application/pdf"),
            blob("text/csv"),
        ];
        let readable = |_: &str| true;
        assert_eq!(
            native_document_indices(&owned, &[], readable).unwrap(),
            vec![1, 2]
        );
        let r = [doc_rec(&[1], "pdf text")];
        assert_eq!(
            native_document_indices(&owned, &r, readable).unwrap(),
            vec![2]
        );
        // Index 0 is not a document, so a record naming only it covers nothing.
        let r = [doc_rec(&[0], "x")];
        assert_eq!(
            native_document_indices(&owned, &r, readable).unwrap(),
            vec![1, 2]
        );
    }

    #[test]
    fn an_unreadable_uncovered_document_refuses_even_when_another_is_covered() {
        let owned = [blob("application/pdf"), blob(DOCX)];
        let readable = |m: &str| m == "application/pdf";
        let covered_pdf = [doc_rec(&[0], "pdf text")];
        assert!(native_document_indices(&owned, &covered_pdf, readable).is_err());
        // Once the docx is covered too, it passes and nothing is native.
        let both = [doc_rec(&[0, 1], "text")];
        assert_eq!(
            native_document_indices(&owned, &both, readable).unwrap(),
            Vec::<usize>::new()
        );
        // A provider that reads nothing refuses an uncovered PDF.
        assert!(native_document_indices(&owned[..1], &[], |_| false).is_err());
    }

    #[test]
    fn hook_failed_reaches_the_wire_as_capability_colon_message_only() {
        let err: anyhow::Error = hooks::HookFailed::new(
            "capability-echo".into(),
            "file too big".into(),
            "hook x on capability 'capability-echo' failed: isError".into(),
        )
        .into();
        assert_eq!(wire_error_text(&err), "capability-echo: file too big");
        assert!(!is_refusal(&err));
    }

    #[test]
    fn guard_denied_reaches_the_wire_is_a_refusal_and_withholds_post_text() {
        let denied: anyhow::Error =
            hooks::GuardDenied::new("echo".into(), Some("not today".into())).into();
        assert_eq!(wire_error_text(&denied), "echo: not today");
        assert!(is_refusal(&denied));
        assert_eq!(ending_outcome(&Ending::Finished(Err(denied))).0, "refused");
        let denied: anyhow::Error = hooks::GuardDenied::new("echo".into(), None).into();
        assert_eq!(wire_error_text(&denied), "echo: message declined");
        assert!(withholds_post_text(&denied));

        let failed = || -> anyhow::Error {
            hooks::HookFailed::guard_unavailable("echo".into(), "timed out".into()).into()
        };
        assert_eq!(wire_error_text(&failed()), "echo: guard unavailable");
        assert!(!is_refusal(&failed()));
        assert_eq!(ending_outcome(&Ending::Finished(Err(failed()))).0, "failed");
        assert!(withholds_post_text(&failed()));

        // an on_attachment HookFailed is neither: its on_turn_post text is unchanged
        let attach: anyhow::Error =
            hooks::HookFailed::new("echo".into(), "bad audio".into(), "d".into()).into();
        assert!(!withholds_post_text(&attach));
        assert!(!withholds_post_text(&anyhow::anyhow!("boom")));
    }

    #[test]
    fn attachment_not_owned_is_a5s_exact_text_and_never_contains_a_sha256() {
        let err: anyhow::Error = AttachmentNotOwned.into();
        let text = wire_error_text(&err);
        assert_eq!(text, "attachment not found for this channel");
        assert!(
            !text.contains(SHA),
            "the wire text must never echo a sha256: {text}"
        );
    }

    #[test]
    fn attachment_gone_is_the_reupload_text_and_never_contains_a_sha256() {
        let err: anyhow::Error = AttachmentGone.into();
        let text = wire_error_text(&err);
        assert_eq!(text, "attachment no longer available; please re-upload");
        assert!(
            !text.contains(SHA),
            "the wire text must never echo a sha256: {text}"
        );
    }

    #[test]
    fn a_bare_blob_gone_that_bypassed_the_map_err_conversion_still_gets_attachment_gones_text() {
        // Defense in depth (see `wire_error_text`'s own doc comment): even
        // if some future caller propagates a raw `BlobGone` without going
        // through `map_attachment_append_error` first, the wire text must
        // still be `AttachmentGone`'s, not `TURN_ERROR_MESSAGE`, and must
        // never contain the sha256 `BlobGone` itself carries.
        let err: anyhow::Error = kubeclaw_store::attachment::BlobGone(SHA.to_string()).into();
        let text = wire_error_text(&err);
        assert_eq!(text, AttachmentGone.to_string());
        assert!(
            !text.contains(SHA),
            "the wire text must never echo a sha256: {text}"
        );
    }

    #[test]
    fn an_unrecognized_error_falls_back_to_the_generic_turn_error_message() {
        let err = anyhow::anyhow!("some internal database failure with schema detail");
        assert_eq!(wire_error_text(&err), TURN_ERROR_MESSAGE);
    }

    #[test]
    fn map_attachment_append_error_converts_a_real_blob_gone_to_attachment_gone() {
        // (fix round 2) Confirms the specific path the spec review round 2
        // asked to be tested: `append_user_message_with_attachments`
        // returning `BlobGone` is actually converted to `AttachmentGone`
        // before it would ever reach `wire_error_text` above -- without
        // needing to force the real sweep/bind race that produces
        // `BlobGone` end to end.
        let blob_gone: anyhow::Error = kubeclaw_store::attachment::BlobGone(SHA.to_string()).into();
        let mapped = map_attachment_append_error(blob_gone);
        assert!(
            mapped.downcast_ref::<AttachmentGone>().is_some(),
            "a BlobGone must be converted to AttachmentGone: {mapped}"
        );
        assert!(
            mapped
                .downcast_ref::<kubeclaw_store::attachment::BlobGone>()
                .is_none(),
            "the original BlobGone must not still be reachable by downcast after conversion"
        );
    }

    #[test]
    fn map_attachment_append_error_leaves_every_other_error_untouched() {
        // Positive control for the test above: the conversion is
        // SPECIFIC to `BlobGone`, not a blanket rewrite of every error
        // this call site can produce.
        let other = anyhow::anyhow!("some unrelated database failure");
        let other_text = other.to_string();
        let mapped = map_attachment_append_error(other);
        assert_eq!(mapped.to_string(), other_text);
        assert!(mapped.downcast_ref::<AttachmentGone>().is_none());
    }
}

#[cfg(test)]
mod truncation_marker_tests {
    use super::apply_truncation_marker;
    use serde_json::json;

    fn meta(v: serde_json::Value) -> serde_json::Value {
        json!({ "kubeclaw/truncated": v })
    }
    fn ok() -> serde_json::Value {
        json!({"content": [{"type": "text", "text": "abc"}], "isError": false})
    }

    #[test]
    fn a_valid_marker_appends_exactly_one_block() {
        let mut v = ok();
        apply_truncation_marker(&mut v, Some(&meta(json!({"omitted_bytes": 123}))));
        assert_eq!(
            v["content"],
            json!([
                {"type": "text", "text": "abc"},
                {"type": "text", "text": "[output truncated by the capability: 123 bytes omitted]"}
            ])
        );
    }

    #[test]
    fn a_marker_next_to_a_task_handle_still_appends() {
        let mut v = ok();
        let m = json!({"kubeclaw/task": {"id": "x"}, "kubeclaw/truncated": {"omitted_bytes": 1}});
        apply_truncation_marker(&mut v, Some(&m));
        assert_eq!(v["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn everything_else_leaves_the_value_unchanged() {
        let valid = meta(json!({"omitted_bytes": 123}));
        let mut err = json!({"content": [], "isError": true});
        apply_truncation_marker(&mut err, Some(&valid));
        assert_eq!(err, json!({"content": [], "isError": true}));

        for bad in [
            meta(json!({"omitted_bytes": -1})),
            meta(json!(5)),
            json!({}),
        ] {
            let mut v = ok();
            apply_truncation_marker(&mut v, Some(&bad));
            assert_eq!(v, ok());
        }
        let mut v = ok();
        apply_truncation_marker(&mut v, None);
        assert_eq!(v, ok());

        for content in [json!("str"), serde_json::Value::Null] {
            let mut v = json!({"content": content, "isError": false});
            let before = v.clone();
            apply_truncation_marker(&mut v, Some(&valid));
            assert_eq!(v, before);
        }
        let mut v = serde_json::json!({"isError": false});
        apply_truncation_marker(&mut v, Some(&valid));
        assert_eq!(v, serde_json::json!({"isError": false}));
    }
}

#[cfg(test)]
pub(crate) mod claims_site_tests {
    use super::*;
    use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
    use std::collections::HashMap;
    use std::sync::Arc;

    struct NullSink;
    #[async_trait::async_trait]
    impl OutboundSink for NullSink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            _t: &str,
            _text: &str,
            _error: Option<String>,
            _rich: crate::turn::OutboundRich,
        ) -> anyhow::Result<crate::RouteOutcome> {
            Ok(crate::RouteOutcome::Delivered)
        }
    }

    pub(crate) fn deps(pool: &sqlx::PgPool, ring: &KeyRing) -> TurnDeps {
        TurnDeps {
            services: Default::default(),
            usage: Default::default(),
            egress_tag_grace: Default::default(),
            background: Arc::new(crate::task::background::BackgroundJobs::new(
                crate::config::BackgroundConfig::default(),
            )),
            pool: pool.clone(),
            policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
            llm: Arc::new(crate::llm::FakeLlm::scripted(vec![])),
            jobs: Arc::new(crate::jobs::FakeJobRunner::new(HashMap::new())),
            outbound: Arc::new(NullSink),
            builtins: vec![],
            capabilities: Arc::new(crate::capability::FakeCapability::new(
                vec![],
                HashMap::new(),
            )),
            keyring: Some(ring.clone()),
            capability_token_ttl: std::time::Duration::from_secs(60),
            identity_token_max_bytes: crate::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
            model: "m".into(),
            context_window_tokens: 200_000,
            max_output_tokens: 4096,
            thinking_budget: None,
            large_attachment_max_bytes: 5_242_880,
            pending_attachments: Default::default(),
            default_system_prompt: None,
            live_turns: Default::default(),
            turn_control: Default::default(),
            oidc: None,
            admin_oidc_audience: None,
            reserved_oidc_issuers: Vec::new(),
            matrix: None,
            signed_webhook: None,
            health: crate::capability::health::CapabilityHealth::disabled(),
        }
    }

    #[test]
    fn every_other_turn_kind_has_no_scope_task() {
        for kind in [TurnKind::Inbound, TurnKind::Scheduled, TurnKind::TaskResult] {
            let mut c = ctx_for(uuid::Uuid::new_v4());
            c.kind = kind;
            assert_eq!(c.scope_task(), None, "{kind:?}");
        }
        let scope = uuid::Uuid::new_v4();
        let mut run = ctx_for(uuid::Uuid::new_v4());
        run.kind = TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: Some(scope), budget_root: None };
        assert_eq!(run.scope_task(), Some(scope));
    }

    #[test]
    fn budget_root_is_none_for_every_other_turn_kind() {
        for kind in [TurnKind::Inbound, TurnKind::Scheduled, TurnKind::TaskResult] {
            let mut c = ctx_for(uuid::Uuid::new_v4());
            c.kind = kind;
            assert_eq!(c.budget_root(), None, "{kind:?}");
        }
        let root = uuid::Uuid::new_v4();
        let mut run = ctx_for(uuid::Uuid::new_v4());
        run.kind = TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: Some(root) };
        assert_eq!(run.budget_root(), Some(root));
    }

    #[test]
    fn usage_context_carries_the_budget_root_only_for_an_agent_run() {
        let root = uuid::Uuid::new_v4();
        let mut c = ctx_for(uuid::Uuid::new_v4());
        assert_eq!(usage_context(&c, kubeclaw_store::usage::Source::Turn).tree, None);
        c.kind = TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: Some(root) };
        assert_eq!(usage_context(&c, kubeclaw_store::usage::Source::Turn).tree, Some(root));
        c.kind = TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None };
        assert_eq!(usage_context(&c, kubeclaw_store::usage::Source::Turn).tree, None);
    }

    #[test]
    fn only_an_inbound_turn_records_a_sender_and_it_is_the_resolved_principal() {
        let me = uuid::Uuid::new_v4();
        let mut c = ctx_for(me);
        // The adapter-supplied identity names someone else; it never decides the recorded sender.
        c.native_identity = Some(uuid::Uuid::new_v4().to_string());
        assert_eq!(sender_principal_for_row(&c), Some(me));
        for kind in [
            TurnKind::Scheduled,
            TurnKind::TaskResult,
            TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: true, depth: 0, nest: false, scope_task: None, budget_root: None },
        ] {
            c.kind = kind;
            assert_eq!(sender_principal_for_row(&c), None, "{kind:?}");
        }
    }

    #[test]
    fn anonymous_inbound_row_table() {
        let anon = kubeclaw_store::ANONYMOUS_PRINCIPAL;
        let mut c = ctx_for(anon);
        assert!(anonymous_inbound_row(&c), "inbound, anonymous, not capability-started");
        assert!(!anonymous_inbound_row(&ctx_for(uuid::Uuid::new_v4())), "a linked principal");
        c.kind = TurnKind::Scheduled;
        assert!(!anonymous_inbound_row(&c), "a scheduled turn");
        let mut started = ctx_for(anon);
        started.started_via = Some("capability:echo".into());
        assert!(!anonymous_inbound_row(&started), "a capability-started inbound turn");
    }

    pub(crate) fn ctx_for(principal: uuid::Uuid) -> TurnContext {
        TurnContext {
            started_via: None,
            kind: TurnKind::Inbound,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(principal),
            channel_instance: "chan".into(),
            conversation_ref: "conv".into(),
            turn_id: crate::ids::TurnId("t".into()),
        }
    }

    /// A verified channel `chan`, a disabled user `off` and an active user `on`.
    async fn seed_users(pool: &sqlx::PgPool) -> (uuid::Uuid, uuid::Uuid) {
        insert_channel(pool, "chan", "oidc_jwt").await;
        let off = insert_user(pool, "off", None, "disabled").await;
        let on = insert_user(pool, "on", None, "active").await;
        (off, on)
    }

    fn parked_call(tool_use_id: &str) -> ParkedCall {
        ParkedCall {
            request: kubeclaw_store::approval_request::NewParkedApproval {
                id: uuid::Uuid::new_v4(),
                principal: uuid::Uuid::new_v4(),
                turn_id: "t".into(),
                channel_instance: "chan".into(),
                conversation_ref: "conv".into(),
                tool: "x".into(),
                source: serde_json::json!({}),
                reasons: serde_json::json!([]),
                rewritten_by: None,
                arguments_sha256: "0".repeat(64),
                rationale: None,
                expires_at: chrono::Utc::now(),
                required_resources: None,
                channel_code_hash: None,
                owner_subject: None,
            },
            tool_use_id: tool_use_id.into(),
            canonical_args: "{}".into(),
        }
    }

    #[test]
    fn the_park_cell_is_a_compare_and_set_one_of_many_racers_wins() {
        let cell = std::sync::Mutex::new(None);
        assert!(claim_park(&cell, parked_call("first")));
        assert!(!claim_park(&cell, parked_call("second")), "a full cell refuses");
        assert_eq!(cell.lock().unwrap().as_ref().unwrap().tool_use_id, "first", "the loser overwrote nothing");
        // Concurrent racers: exactly one wins, and the cell holds the winner's call.
        for _ in 0..50 {
            let cell = std::sync::Mutex::new(None);
            let barrier = std::sync::Barrier::new(8);
            let wins: Vec<(usize, bool)> = std::thread::scope(|s| {
                let handles: Vec<_> = (0..8)
                    .map(|i| {
                        let (cell, barrier) = (&cell, &barrier);
                        s.spawn(move || {
                            barrier.wait();
                            (i, claim_park(cell, parked_call(&i.to_string())))
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let winners: Vec<usize> = wins.iter().filter(|(_, w)| *w).map(|(i, _)| *i).collect();
            assert_eq!(winners.len(), 1, "exactly one racer parks: {wins:?}");
            assert_eq!(cell.lock().unwrap().as_ref().unwrap().tool_use_id, winners[0].to_string());
        }
    }

    /// C7: a turn registers an approval context only with a user present and outside an agent run.
    #[test]
    fn approval_context_is_registered_only_with_a_user_present() {
        let mut c = ctx_for(uuid::Uuid::new_v4());
        c.native_identity = Some("alice".into());
        let got = approval_context_of(&c).expect("an inbound turn has a user present");
        assert_eq!((got.principal, got.channel_instance.as_str(), got.conversation_ref.as_str(), got.native_identity.as_deref()), (c.principal, "chan", "conv", Some("alice")));
        let subject = got.subject("t");
        assert_eq!((subject.turn_id, subject.channel_instance, subject.native_identity, subject.agent_run), ("t", "chan", Some("alice"), None));
        // A capability-started run, a scheduled turn and a task result have none.
        let mut started = ctx_for(uuid::Uuid::new_v4());
        started.started_via = Some("capability:x".into());
        assert!(approval_context_of(&started).is_none(), "a capability started it");
        for kind in [TurnKind::Scheduled, TurnKind::TaskResult] {
            let mut other = ctx_for(uuid::Uuid::new_v4());
            other.kind = kind;
            assert!(approval_context_of(&other).is_none(), "{:?}", other.kind);
        }
        // An agent run: never, even under a user (its approvals route to the root gate).
        for user_present in [true, false] {
            let mut run = ctx_for(uuid::Uuid::new_v4());
            run.kind = TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present, depth: 1, nest: false, scope_task: None, budget_root: None };
            assert!(approval_context_of(&run).is_none(), "agent run, user_present={user_present}");
        }
    }

    fn gated_source() -> ToolSource {
        ToolSource::Registry(crate::jobs::ToolManifestRow {
                                 sandbox: None,
                                 volumes: Vec::new(),
            requires_approval: true,
            parallel_safe: false,
            user_services: false,
            uses: Default::default(),
            name: "gated".into(),
            image: format!("registry.example/gated@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 30,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        })
    }

    fn exec_manifest(exec: serde_json::Value) -> crate::jobs::ToolManifestRow {
        let ToolSource::Registry(mut m) = gated_source() else { unreachable!() };
        m.name = "xtool".into();
        m.needs_workspace = true;
        m.args_json_schema = serde_json::json!({
            "type": "object",
            "required": ["name", "file"],
            "properties": {"name": {"type": "string"}, "file": {"type": "string"}}
        });
        m.exec = Some(exec);
        m
    }

    /// E13: the gate's canonical string uses the symbolic workspace, so a resumed run (new turn id, new `/workspace/<turn id>`) re-renders to
    /// the SAME string while the executor spec carries the real path.
    #[test]
    fn the_exec_gate_string_is_stable_across_turn_ids_and_the_spec_is_not() {
        let raw = serde_json::json!({"argv": ["/bin/tool", "{name}", "{file}"], "paths": {"file": "workspace"}});
        let m = exec_manifest(raw.clone());
        let args = serde_json::json!({"name": "a", "file": "d/x"});
        let gate = |raw: &serde_json::Value| prepare_exec_gate_with(&m, raw, &args, 30).ok().unwrap();
        let one = prepare_exec_spec_with(&m, &raw, &args, "turn-1", 30).ok().unwrap();
        let two = prepare_exec_spec_with(&m, &raw, &args, "turn-2", 30).ok().unwrap();
        let canon = gate(&raw);
        assert!(canon.contains("<workspace>/d/x"), "{canon}");
        assert_eq!(one["argv"][2], "/workspace/turn-1/d/x");
        assert_eq!(two["argv"][2], "/workspace/turn-2/d/x");
        assert_eq!(one["cwd"], "/workspace/turn-1");
        // A changed template is a different string (a parked approval does not cover it).
        let other = serde_json::json!({"argv": ["/bin/tool", "-x", "{name}", "{file}"], "paths": {"file": "workspace"}});
        assert_ne!(canon, gate(&other));
    }

    #[test]
    fn prepare_exec_distinguishes_a_template_refusal_from_a_render_refusal() {
        let raw = serde_json::json!({"argv": ["/bin/tool", "{name}"]});
        let m = exec_manifest(raw.clone());
        // `name` is required, `file` is not used: renders. A dash is a render refusal.
        let err = prepare_exec_gate_with(&m, &raw, &serde_json::json!({"name": "-x", "file": "f"}), 30).err().unwrap();
        assert!(matches!(&err, ExecRefusal::Render(t) if t == "argument name may not start with \"-\""));
        assert_eq!(err.text_and_code().1, failure::FailureCode::InvalidCall);
        // A stored template that no longer validates is a template refusal, with the fixed prefix.
        for bad in [serde_json::json!("garbage"), serde_json::json!({"argv": ["rel"]}), serde_json::json!({"argv": ["/bin/x", "{zzz}"]})] {
            let err = prepare_exec_gate_with(&m, &bad, &serde_json::json!({"name": "a", "file": "f"}), 30).err().unwrap();
            assert!(matches!(prepare_exec_spec_with(&m, &bad, &serde_json::json!({"name": "a", "file": "f"}), "t", 30), Err(ExecRefusal::Template(_))));
            let (text, code) = err.text_and_code();
            assert!(text.starts_with("this tool's command template is invalid: "), "{text}");
            assert_eq!(code, failure::FailureCode::ToolUnavailable);
        }
        // The deadline decides validity: an explicit timeout at or above it is refused.
        let tight = serde_json::json!({"argv": ["/bin/tool"], "timeout_seconds": 30});
        assert!(matches!(prepare_exec_gate_with(&m, &tight, &serde_json::json!({}), 30), Err(ExecRefusal::Template(_))));
        assert!(prepare_exec_gate_with(&m, &tight, &serde_json::json!({}), 31).is_ok());
    }

    #[test]
    fn the_executor_spec_is_checked_against_the_six_mib_bound() {
        // Each part passes its own bound; JSON escaping then pushes the document over 6 MiB.
        let raw = serde_json::json!({"argv": ["/bin/tool", "{a}", "{b}", "{c}", "{d}"], "stdin": "{e}"});
        let mut m = exec_manifest(raw.clone());
        m.args_json_schema = serde_json::json!({
            "type": "object", "required": ["a", "b", "c", "d", "e"],
            "properties": {"a": {"type": "string"}, "b": {"type": "string"}, "c": {"type": "string"}, "d": {"type": "string"}, "e": {"type": "string"}}
        });
        let q = "\u{1}".repeat(100_000); // 100 000 bytes, 600 000 escaped
        let big = "\u{1}".repeat(131_072);
        let args = serde_json::json!({"a": big, "b": big, "c": big, "d": big, "e": "\u{1}".repeat(4 << 20)});
        // Refused at admission (before any approval prompt) AND at dispatch.
        let err = prepare_exec_gate_with(&m, &raw, &args, 30).err().unwrap();
        assert!(matches!(&err, ExecRefusal::Render(t) if t.contains("encoded command")), "{}", err.text_and_code().0);
        let small = serde_json::json!({"a": q, "b": "b", "c": "c", "d": "d", "e": "e"});
        assert!(matches!(prepare_exec_spec_with(&m, &raw, &args, "t", 30), Err(ExecRefusal::Render(_))));
        assert!(prepare_exec_gate_with(&m, &raw, &small, 30).is_ok());
        assert!(prepare_exec_spec_with(&m, &raw, &small, "t", 30).is_ok());
    }

    /// E11: only the executor may write `_meta."kubeclaw/exec"`; a wrapper tool's is removed before anything else sees it, other keys stay.
    #[test]
    fn a_wrapper_result_loses_the_exec_meta_key_and_an_exec_result_keeps_it() {
        let with_meta = || {
            JobResult::Ok(serde_json::json!({
                "content": [{"type": "text", "text": "x"}],
                "_meta": {"kubeclaw/exec": {"exit_code": 0}, "kubeclaw/user_message": "keep"}
            }))
        };
        let mut wrapper = with_meta();
        handle_exec_meta("w", false, None, &mut wrapper);
        let JobResult::Ok(v) = wrapper else { unreachable!() };
        assert_eq!(v["_meta"], serde_json::json!({"kubeclaw/user_message": "keep"}));

        let mut exec = with_meta();
        handle_exec_meta("x", true, Some(&serde_json::json!({"argv": ["/bin/t", "a"]})), &mut exec);
        let JobResult::Ok(v) = exec else { unreachable!() };
        assert!(v["_meta"].get("kubeclaw/exec").is_some());

        // The shape form (used by the background completion path) strips for a wrapper and tolerates every result variant for an exec tool.
        let mut bg = with_meta();
        handle_exec_meta_shape("w", None, &mut bg);
        let JobResult::Ok(v) = bg else { unreachable!() };
        assert!(v["_meta"].get("kubeclaw/exec").is_none());
        for r in [JobResult::Timeout, JobResult::Error { exit_code: 3, stderr_tail: "x".into() }, with_meta()] {
            let mut r2 = r.clone();
            handle_exec_meta_shape("x", Some(("/bin/t", 2)), &mut r2);
            assert_eq!(format!("{r:?}"), format!("{r2:?}"), "an exec result is never altered");
        }

        // Absent meta, a non-object `_meta`, an error and a timeout are all tolerated.
        for r in [
            JobResult::Ok(serde_json::json!({"content": []})),
            JobResult::Ok(serde_json::json!({"content": [], "_meta": 5})),
            JobResult::Ok(serde_json::json!("plain")),
            JobResult::Timeout,
        ] {
            for is_exec in [true, false] {
                let mut r = r.clone();
                handle_exec_meta("t", is_exec, None, &mut r);
            }
        }
    }

    /// A task-scoped sandbox entry reaching dispatch in a live turn (no scope task) is refused with the exact text before anything starts:
    /// no warm row, no pod.
    #[tokio::test]
    async fn dispatch_refuses_a_task_scoped_sandbox_outside_a_background_run() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        assert_eq!(ctx.scope_task(), None);
        let manifest = kubeclaw_store::sandbox::SandboxManifest {
            name: "box_task_unit".into(),
            image: "registry.example/box@sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
            description: "d".into(),
            commands: serde_json::json!({"mode": "allowlist", "allow": ["/bin/echo"]}),
            network: "none".into(),
            credentials: vec![],
            runtime_class: None,
            limits: serde_json::json!({"timeout_seconds": 60, "cpu": "1", "memory": "512Mi", "output_max_bytes": 262_144, "work_mib": 256}),
            approval: "never".into(),
            warm: Some(serde_json::json!({"idle_seconds": 900, "max_seconds": 3600, "scope": "task"})),
            run_as: None,
            volumes: vec![],
            export: true,
        };
        let entry = sandbox::SandboxEntry::from_manifest(&manifest).unwrap().with_warm_switch(true);
        assert!(entry.task_scoped());
        let snapshot = sandbox::SandboxSnapshot { entries: [(entry.name.clone(), entry)].into() };
        let args = serde_json::json!({"sandbox": "box_task_unit", "argv": ["/bin/echo", "hi"]});
        let out = dispatch_sandbox(&d, &ctx, &snapshot, args, AdmittedFacts::default(), "tu1", &kubeclaw_broker::ScopeClaim::Unscoped).await.unwrap();
        assert_eq!(out.failure, Some(failure::FailureCode::ToolUnavailable));
        assert_eq!(out.result["isError"], true);
        assert_eq!(out.result["content"][0]["text"], "available only in background runs");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM warm_sandbox").fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0, "no warm row");
    }

    /// A turn that is not live fails closed, driven through the gate itself: no mutex to wait on, no prompt, no registry entry, no
    /// row; the model sees the not-delivered text and the refusal is counted `refused`.
    #[tokio::test]
    async fn the_gate_fails_closed_for_a_turn_that_is_not_live() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        assert!(!d.live_turns.is_live(&ctx.turn_id.0), "positive control: the turn was never registered");
        let source = gated_source();
        let run = RunGate {
            disposition: Disposition::Wait,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            profile: "not_live_unit",
            mode: "foreground",
            refusal: approval::Refusal::NoUser,
            pre_approval: None,
            capability: None,
        };
        let approvals = approval::TurnApprovals::default();
        let gate = approval_gate(&d, &ctx, "gated", approval::canonical_args(&serde_json::json!({})), "tu1", &approvals, None, &[], true, &source, false, None, None, None, Some(run), None).await;
        match gate {
            GateOutcome::Refused(code, result) => {
                assert_eq!(code, failure::FailureCode::ApprovalDeclined);
                assert_eq!(result["content"][0]["text"], approval::Refusal::PromptFailed.text());
            }
            _ => panic!("a turn that is not live must be refused"),
        }
        assert!(d.turn_control.approvals().pending_all().is_empty(), "nothing registered");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0, "no request row");
        assert_eq!(crate::turn::agent::run_metrics::approvals_total("not_live_unit", "foreground", "refused"), 1);
        // The same turn, live, is not refused for that reason (the call would wait): the refusal above is the liveness check alone.
        let _live = d.live_turns.register(&ctx.turn_id.0, ctx.principal, 0, 1).unwrap();
        assert!(d.live_turns.approval_lock(&ctx.turn_id.0).is_some());
    }

    /// Task 2 review: a run whose time ran out while its call queued on the turn's mutex is refused (`PromptFailed`) BEFORE anything
    /// registers, prompts or inserts a row.
    #[tokio::test]
    async fn a_run_with_no_time_left_after_the_mutex_wait_is_refused_before_registering() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let _live = d.live_turns.register(&ctx.turn_id.0, ctx.principal, 0, 1).unwrap();
        let run = RunGate {
            disposition: Disposition::Wait,
            deadline: tokio::time::Instant::now(),
            profile: "no_time_unit",
            mode: "foreground",
            refusal: approval::Refusal::NoUser,
            pre_approval: None,
            capability: None,
        };
        let approvals = approval::TurnApprovals::default();
        let gate = approval_gate(&d, &ctx, "gated", approval::canonical_args(&serde_json::json!({})), "tu1", &approvals, None, &[], true, &gated_source(), false, None, None, None, Some(run), None).await;
        match gate {
            GateOutcome::Refused(_, result) => assert_eq!(result["content"][0]["text"], approval::Refusal::PromptFailed.text()),
            _ => panic!("a run with no time left must be refused"),
        }
        assert!(d.turn_control.approvals().pending_all().is_empty(), "nothing registered");
        assert_eq!(crate::turn::agent::run_metrics::approvals_total("no_time_unit", "foreground", "refused"), 1);
    }

    /// P6, P15 through the gate itself: two admissions of one batch share a cell; the first parks, the second finds it full and is told
    /// "Not run" (the compare-and-set, reached via `approval_gate` and not only `claim_park`). Nothing registers and no row is written.
    #[tokio::test]
    async fn the_gate_parks_the_first_call_of_a_batch_and_refuses_the_second_as_not_run() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let source = gated_source();
        let cell: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        let approvals = approval::TurnApprovals::default();
        let run = || RunGate {
            disposition: Disposition::Park,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            profile: "park_twice_unit",
            mode: "background",
            refusal: approval::Refusal::NoUser,
            pre_approval: None,
            capability: None,
        };
        let first = approval_gate(&d, &ctx, "gated", approval::canonical_args(&serde_json::json!({"n": 1})), "tu1", &approvals, None, &[], true, &source, false, None, None, None, Some(run()), Some(&cell)).await;
        assert!(matches!(first, GateOutcome::Parked), "the first call parks");
        let second = approval_gate(&d, &ctx, "gated", approval::canonical_args(&serde_json::json!({"n": 2})), "tu2", &approvals, None, &[], true, &source, false, None, None, None, Some(run()), Some(&cell)).await;
        match second {
            GateOutcome::Refused(_, result) => assert_eq!(result["content"][0]["text"], NOT_RUN_WAITING_TEXT),
            _ => panic!("the second call of the batch must be refused as not run"),
        }
        assert_eq!(cell.lock().unwrap().as_ref().unwrap().tool_use_id, "tu1", "the loser overwrote nothing");
        assert!(d.turn_control.approvals().pending_all().is_empty(), "nothing registered");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0, "the gate writes no row: the park transaction does");
    }

    /// A conversation, a capability parent task, a child agent task under it and a running run of `by` on it, for `user`.
    async fn seed_run_under_parent(pool: &sqlx::PgPool, user: uuid::Uuid, by: kubeclaw_store::agent_run::StartedBy) -> uuid::Uuid {
        use kubeclaw_store::agent_run::{self, NewRun, RunStatus, StartedBy};
        let conv: uuid::Uuid = sqlx::query_scalar("INSERT INTO conversation (id, channel_instance_id, conversation_ref) VALUES (gen_random_uuid(), 'chan', 'conv') RETURNING id")
            .fetch_one(pool)
            .await
            .unwrap();
        let insert_task = |source: &'static str, parent: Option<uuid::Uuid>| {
            let id = uuid::Uuid::new_v4();
            let q = sqlx::query(
                "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, conversation_ref, conversation_id, origin_turn_id, description, deadline_at, parent_task_id) \
                 VALUES ($1, $2, $7, $3, $3, $4, 'chan', 'conv', $5, 't1', 'd', now() + interval '1 hour', $6)",
            )
            .bind(id)
            .bind(source)
            .bind(if source == "agent" { format!("agent:{id}") } else { format!("ext-{id}") })
            .bind(user)
            .bind(conv)
            .bind(parent)
            .bind(if source == "agent" { "general" } else { "echo" });
            (id, q)
        };
        let (parent, q) = insert_task("capability", None);
        q.execute(pool).await.unwrap();
        let (child, q) = insert_task("agent", Some(parent));
        q.execute(pool).await.unwrap();
        let new = NewRun {
            chain_depth: 0,
            started_by: by,
            started_via: (by == StartedBy::Capability).then(|| "capability:echo".to_string()),
            approval_reachable: true,
            run_depth: 0,
            parent_run_id: None,
            api_key: None,
            attachments: vec![],
            id: None,
            profile: "general".into(),
            mode: "background".into(),
            principal: user,
            conversation_id: conv,
            channel_instance_id: "chan".into(),
            conversation_ref: "conv".into(),
            parent_turn_id: "turn-1".into(),
            parent_tool_use_id: "tu-1".into(),
            task_id: Some(child),
            status: RunStatus::Running,
            profile_snapshot: serde_json::json!({"name": "general"}),
            effective_tools: serde_json::json!(["gated"]),
            model: None,
            task_text: "t".into(),
        };
        agent_run::insert(pool, &new, uuid::Uuid::new_v4(), std::time::Duration::from_secs(60), None).await.unwrap()
    }

    fn capability_run(profile: &str, run: uuid::Uuid, principal: uuid::Uuid, per_task: i64) -> RunGate<'_> {
        RunGate {
            disposition: Disposition::Park,
            deadline: tokio::time::Instant::now() + std::time::Duration::from_secs(60),
            profile,
            mode: "background",
            refusal: approval::Refusal::NoUser,
            pre_approval: None,
            capability: Some(capability_park::CapabilityGate {
                run,
                principal,
                limits: kubeclaw_store::approval_request::CapabilityParkLimits { per_task, per_user: 1000, per_hour: 1000 },
            }),
        }
    }

    async fn audit_reasons(pool: &sqlx::PgPool) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = 'approval:gated' ORDER BY id").fetch_all(pool).await.unwrap()
    }

    /// Spec 5.3: a capability run's pre-check fails closed (a run with no parent reads as `Backlog`): the model sees the backlog text, the
    /// refusal is audited and counted, and the park cell is never reached.
    #[tokio::test]
    async fn the_gate_pre_check_fails_closed_for_a_run_with_no_parent() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let cell: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        let approvals = approval::TurnApprovals::default();
        let run = capability_run("precheck_closed_unit", uuid::Uuid::new_v4(), on, 1);
        let gate = approval_gate(&d, &ctx, "gated", approval::canonical_args(&serde_json::json!({})), "tu1", &approvals, None, &[], true, &gated_source(), false, None, None, None, Some(run), Some(&cell)).await;
        match gate {
            GateOutcome::Refused(code, result) => {
                assert_eq!(code, failure::FailureCode::ApprovalDeclined);
                assert_eq!(result["content"][0]["text"], approval::Refusal::ApprovalBacklog.text());
            }
            _ => panic!("an unknown run must be refused"),
        }
        assert_eq!(audit_reasons(&pool).await, vec!["approval_backlog".to_string()]);
        assert_eq!(crate::turn::agent::run_metrics::approvals_total("precheck_closed_unit", "background", "refused"), 1);
        assert!(cell.lock().unwrap().is_none(), "claim_park was never reached");
        let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM approval_request").fetch_one(&pool).await.unwrap();
        assert_eq!(rows, 0, "no approval_request row");
    }

    /// An approved parked call is consumed above the pre-check: the same gate that would refuse the run proceeds.
    #[tokio::test]
    async fn an_approved_pre_approval_proceeds_before_the_pre_check() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let source = gated_source();
        let canon = approval::canonical_args(&serde_json::json!({}));
        let pre = PreApproval {
            tool: "gated".into(),
            arguments_sha256: approval::arguments_sha256(&canon),
            reasons: approval::approval_reasons(&source, false, &[], &serde_json::Value::Null),
            rewritten_by: None,
        };
        let mut run = capability_run("preapproved_unit", uuid::Uuid::new_v4(), on, 1);
        run.pre_approval = Some(&pre);
        let cell: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        let gate = approval_gate(&d, &ctx, "gated", canon, "tu1", &approval::TurnApprovals::default(), None, &[], true, &source, false, None, None, None, Some(run), Some(&cell)).await;
        assert!(matches!(gate, GateOutcome::Proceed), "the approved call is not re-checked");
        assert!(audit_reasons(&pool).await.is_empty());
    }

    /// Spec C7: a sibling's denial, loaded into the execution's memory under the call's key, does not refuse the approved parked call
    /// that resumes (its owner decided that exact call); the same memory still refuses a call that is not pre-approved.
    #[tokio::test]
    async fn an_approved_pre_approval_is_not_refused_by_a_recorded_sibling_denial() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let source = gated_source();
        let canon = approval::canonical_args(&serde_json::json!({}));
        let pre = PreApproval {
            tool: "gated".into(),
            arguments_sha256: approval::arguments_sha256(&canon),
            reasons: approval::approval_reasons(&source, false, &[], &serde_json::Value::Null),
            rewritten_by: None,
        };
        let approvals = approval::TurnApprovals::default();
        approvals.record(&approval::ApprovalKey::live(true, "gated", &canon), approval::Refusal::RepeatDeclined);
        let mut run = capability_run("preapproved_vs_memory_unit", uuid::Uuid::new_v4(), on, 1);
        run.pre_approval = Some(&pre);
        let cell: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        let gate = approval_gate(&d, &ctx, "gated", canon.clone(), "tu1", &approvals, None, &[], true, &source, false, None, None, None, Some(run), Some(&cell)).await;
        assert!(matches!(gate, GateOutcome::Proceed), "the approved call is not refused from the memory");
        assert!(audit_reasons(&pool).await.is_empty());
        // The control: the same call without the approval is refused from the memory.
        let run = capability_run("preapproved_vs_memory_unit", uuid::Uuid::new_v4(), on, 1);
        let gate = approval_gate(&d, &ctx, "gated", canon, "tu1", &approvals, None, &[], true, &source, false, None, None, None, Some(run), Some(&cell)).await;
        assert!(matches!(gate, GateOutcome::Refused(..)), "an unapproved call still is");
        assert_eq!(audit_reasons(&pool).await, vec!["repeat_declined".to_string()]);
    }

    /// Review Focus 3: a backlog refusal is remembered for the rest of the execution under the call's key. The control proves a re-query
    /// would now be clear (the second gate's limit is not reached); the identical call is still refused with the backlog text and the audit
    /// reason `repeat_declined`, and the park cell stays empty.
    #[tokio::test]
    async fn a_backlog_refusal_is_remembered_for_the_execution() {
        use kubeclaw_store::agent_run::StartedBy;
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let ctx = ctx_for(on);
        let run_id = seed_run_under_parent(&pool, on, StartedBy::Capability).await;
        let source = gated_source();
        async fn call(d: &TurnDeps, ctx: &TurnContext, source: &ToolSource, run_id: uuid::Uuid, approvals: &approval::TurnApprovals, per_task: i64, cell: &std::sync::Mutex<Option<ParkedCall>>) -> GateOutcome {
            let run = capability_run("backlog_memory_unit", run_id, ctx.principal.0, per_task);
            let canon = approval::canonical_args(&serde_json::json!({"n": 1}));
            approval_gate(d, ctx, "gated", canon, "tu1", approvals, None, &[], true, source, false, None, None, None, Some(run), Some(cell)).await
        }
        let text = |g: GateOutcome| match g {
            GateOutcome::Refused(_, r) => r["content"][0]["text"].as_str().unwrap().to_string(),
            _ => panic!("expected a refusal"),
        };
        let approvals = approval::TurnApprovals::default();
        let cell1: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        // A per-task limit of zero is reached by the empty count: Backlog.
        assert_eq!(text(call(&d, &ctx, &source, run_id, &approvals, 0, &cell1).await), approval::Refusal::ApprovalBacklog.text());
        // Control (a fresh memory): the same call under the raised limit parks, so a re-query WOULD be clear.
        let fresh = approval::TurnApprovals::default();
        let control_cell: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        assert!(matches!(call(&d, &ctx, &source, run_id, &fresh, 4, &control_cell).await, GateOutcome::Parked), "positive control");
        // The identical call in the same execution is answered from memory, without a query.
        let cell2: std::sync::Mutex<Option<ParkedCall>> = std::sync::Mutex::new(None);
        assert_eq!(text(call(&d, &ctx, &source, run_id, &approvals, 4, &cell2).await), approval::Refusal::ApprovalBacklog.text());
        assert!(cell2.lock().unwrap().is_none(), "no park, no query");
        assert_eq!(audit_reasons(&pool).await, vec!["approval_backlog".to_string(), "repeat_declined".to_string()]);
    }

    #[tokio::test]
    async fn a_disabled_principal_gets_no_capability_identity_and_an_active_one_does() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let capability = kubeclaw_store::capability::CapabilityRow {
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            name: "echo".into(),
            endpoint: "http://echo:8080/mcp".into(),
            hooks: vec![],
            user_credentials: vec![],
            uses: Default::default(),
            identity_claims: Some(
                serde_json::from_value(serde_json::json!({"username": true})).unwrap(),
            ),
            hook_config: Default::default(),
            tool_timeouts: Default::default(),
        };
        let refused = capability_call_identity(&d, &ring, &ctx_for(off), &capability, "echo")
            .await
            .unwrap_err();
        assert_eq!(refused["isError"], true);
        assert!(
            refused["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("identity unavailable"),
            "{refused}"
        );
        assert!(
            capability_call_identity(&d, &ring, &ctx_for(on), &capability, "echo")
                .await
                .is_ok(),
            "positive control"
        );
    }

    /// Replaces `wire_error_tests::capability_call_identity_failure_is_a_fixed_iserror_and_success_is_a_token`
    /// (same assertions, async signature): a sane TTL mints; an overflowing TTL fails with the
    /// fixed, model-visible `isError` text and no internals.
    #[tokio::test]
    async fn capability_call_identity_failure_is_a_fixed_iserror_and_success_is_a_token() {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (_off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let capability = kubeclaw_store::capability::CapabilityRow {
            upstream: None,
            tools: None,
            approval_tools: Vec::new(),
            parallel_tools: Vec::new(),
            name: "rag".into(),
            endpoint: "http://rag:8080/mcp".into(),
            hooks: vec![],
            user_credentials: vec![],
            uses: Default::default(),
            identity_claims: None,
            hook_config: Default::default(),
            tool_timeouts: Default::default(),
        };
        let ok = deps(&pool, &ring);
        assert!(
            capability_call_identity(&ok, &ring, &ctx_for(on), &capability, "rag__echo")
                .await
                .is_ok()
        );
        let mut overflowing = deps(&pool, &ring);
        overflowing.capability_token_ttl = std::time::Duration::MAX;
        let err =
            capability_call_identity(&overflowing, &ring, &ctx_for(on), &capability, "rag__echo")
                .await
                .expect_err("an overflowing ttl cannot be minted");
        assert_eq!(err["isError"], true);
        assert_eq!(
            err["content"][0]["text"],
            "capability tool rag__echo could not be called: identity unavailable for this turn"
        );
    }

    fn manifest_with(
        claims: Option<serde_json::Value>,
        timeout: i32,
    ) -> crate::jobs::ToolManifestRow {
        crate::jobs::ToolManifestRow {
            sandbox: None,
            volumes: Vec::new(),
            requires_approval: false,
            parallel_safe: false,
            user_services: false,
            name: "probe".into(),
            image: format!("ex.com/probe@sha256:{}", "0".repeat(64)),
            description: "d".into(),
            args_json_schema: serde_json::json!({"type": "object"}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: timeout,
            needs_workspace: false,
            uses: Default::default(),
            identity_claims: claims.map(|c| serde_json::from_value(c).unwrap()),
            background_deadline_seconds: None,
            background_reporting: false,
            scratch_mib: None,
            run_as: None,
            shm_mib: None,
            exec: None,
            network: None,
        }
    }

    #[tokio::test]
    async fn a_tool_job_identity_is_minted_only_for_a_non_empty_declaration_and_a_disabled_principal_gets_none(
    ) {
        let (pool, _c) = kubeclaw_test_support::fresh_db().await;
        let (off, on) = seed_users(&pool).await;
        let ring = KeyRing::generate("k1");
        let d = deps(&pool, &ring);
        let declared = manifest_with(Some(serde_json::json!({"username": true})), 40);
        // no declaration, and an all-false declaration, mean no mint and no file
        assert_eq!(
            tool_job_identity(
                &d,
                &ctx_for(on),
                &manifest_with(None, 40),
                std::time::Duration::from_secs(55)
            )
            .await
            .unwrap(),
            None
        );
        assert_eq!(
            tool_job_identity(
                &d,
                &ctx_for(on),
                &manifest_with(Some(serde_json::json!({"username": false})), 40),
                std::time::Duration::from_secs(55)
            )
            .await
            .unwrap(),
            None
        );
        // declared + active: a token whose aud is `tool:<name>`
        let tok = tool_job_identity(
            &d,
            &ctx_for(on),
            &declared,
            std::time::Duration::from_secs(55),
        )
        .await
        .unwrap()
        .expect("declared -> minted");
        let c = ring
            .verifying_only()
            .verify_identity(&tok, "tool:probe")
            .unwrap();
        assert!(
            ring.verifying_only()
                .verify_identity(&tok, "probe")
                .is_err(),
            "the bare tool name is not its audience"
        );
        assert_eq!(c.username.as_deref(), Some("on"));
        // declared + disabled: no token; the call is refused model-visibly (the Job is never created)
        let refused = tool_job_identity(
            &d,
            &ctx_for(off),
            &declared,
            std::time::Duration::from_secs(55),
        )
        .await
        .unwrap_err();
        assert_eq!(refused["isError"], true);
        assert!(
            refused["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("identity unavailable"),
            "{refused}"
        );
        // declared but this coordinator has no signer: fail closed, never a Job without its file
        let mut no_keyring = deps(&pool, &ring);
        no_keyring.keyring = None;
        assert!(tool_job_identity(
            &no_keyring,
            &ctx_for(on),
            &declared,
            std::time::Duration::from_secs(55)
        )
        .await
        .is_err());
    }
}

#[cfg(test)]
mod end_path_tests {
    use super::*;

    #[test]
    fn resolve_end_honours_a_recorded_cancel_whatever_arm_won_and_otherwise_follows_the_arm() {
        use control::{Canceller, EndDecision};
        let by = Canceller::Principal(PrincipalId(uuid::Uuid::from_u128(1)));
        let ok = || {
            Step::Finished(Ok(TurnOutput {
                routed: false,
                text: "t".into(),
                rich: OutboundRich::default(),
            }))
        };
        // A recorded cancel wins even when the body finished, errored, or hit the deadline.
        assert!(matches!(
            resolve_end(ok(), EndDecision::Cancelled(by.clone())),
            Ending::Interrupted(Interrupt::Cancelled(Some(_)))
        ));
        assert!(matches!(
            resolve_end(
                Step::Finished(Err(anyhow::anyhow!("x"))),
                EndDecision::Cancelled(by.clone())
            ),
            Ending::Interrupted(Interrupt::Cancelled(Some(_)))
        ));
        assert!(matches!(
            resolve_end(Step::TimedOut, EndDecision::Cancelled(by.clone())),
            Ending::Interrupted(Interrupt::Cancelled(Some(_)))
        ));
        // The common real path: the cancel arm won AND the cancel was recorded.
        assert!(matches!(
            resolve_end(Step::Cancelled, EndDecision::Cancelled(by.clone())),
            Ending::Interrupted(Interrupt::Cancelled(Some(_)))
        ));
        // No recorded cancel: the arm decides (positive controls).
        assert!(matches!(
            resolve_end(ok(), EndDecision::Natural),
            Ending::Finished(Ok(_))
        ));
        assert!(matches!(
            resolve_end(Step::TimedOut, EndDecision::Natural),
            Ending::Interrupted(Interrupt::TimedOut)
        ));
        // The cancel arm fired with nothing recorded: still a cancel, never invented.
        assert!(matches!(
            resolve_end(Step::Cancelled, EndDecision::Natural),
            Ending::Interrupted(Interrupt::Cancelled(None))
        ));
    }

    #[test]
    fn the_fixed_texts_are_the_spec_five_ones() {
        assert_eq!(TURN_CANCELLED_CODE, "turn_cancelled");
        assert_eq!(TURN_CANCELLED_MESSAGE, "this turn was cancelled");
        assert_eq!(TURN_TIMED_OUT_CODE, "turn_timed_out");
        assert_eq!(
            TURN_TIMED_OUT_MESSAGE,
            "this turn exceeded its time limit and was stopped"
        );
        assert_eq!(
            TOOL_CALL_INTERRUPTED_MESSAGE,
            "tool call interrupted before completing (the turn was cancelled or timed out)"
        );
    }
}

#[cfg(test)]
mod attachment_block_tests {
    use super::{
        attachment_block, attachment_descriptors, hooks, inbound_names, is_inline, native_document_indices,
        merge_retained, retained_for_row, user_row_content, wire_error_text, AttachmentRef, AttachmentTooLargeUnhandled,
    };
    use std::collections::HashMap;

    fn blob(sha: &str, mime: &str, size: i64) -> kubeclaw_store::attachment::BlobRow {
        kubeclaw_store::attachment::BlobRow {
            channel_instance_id: "c".into(),
            sha256: sha.into(),
            mime: mime.into(),
            size,
        }
    }

    fn big(sha: &str, mime: &str) -> kubeclaw_store::attachment::BlobRow {
        blob(sha, mime, crate::blob::MAX_ATTACHMENT_BYTES as i64 + 1)
    }

    #[test]
    fn a_blob_is_inline_up_to_exactly_5_mib_and_large_by_its_row_above() {
        let at = blob("aa", "image/png", crate::blob::MAX_ATTACHMENT_BYTES as i64);
        assert!(is_inline(&at), "exactly 5 MiB is not large");
        assert!(!is_inline(&big("bb", "application/pdf")), "one byte over is large, whatever the current setting is");
        assert!(is_inline(&blob("cc", "image/png", 1)));
    }

    #[test]
    fn a_large_descriptor_has_a_handle_and_no_data_and_a_small_one_keeps_data_and_has_no_handle() {
        let sha_big = "0123456789ab".repeat(5) + "0123";
        let sha_small = "ab".repeat(32);
        let owned = vec![big(&sha_big, "application/pdf"), blob(&sha_small, "image/png", 3)];
        // the large blob is deliberately ABSENT from `resolved` (the loop never loads it): descriptors must not error on that
        let resolved = HashMap::from([(sha_small.clone(), "QUJD".to_string())]);
        let names = HashMap::from([(sha_big.clone(), "big.pdf".to_string())]);
        let d = attachment_descriptors(&owned, &resolved, &names).unwrap();
        assert!(d[0].large && !d[1].large);
        let mut keys: Vec<&str> = d[0].block.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["handle", "index", "mimeType", "name", "sha256", "size", "type"], "no `data`");
        assert_eq!(d[0].block["handle"], kubeclaw_store::attachment_handle::handle_for(&sha_big));
        assert_eq!((d[0].block["type"].as_str(), d[0].block["index"].as_u64()), (Some("document"), Some(0)));
        assert_eq!(d[0].block["size"], crate::blob::MAX_ATTACHMENT_BYTES as i64 + 1);
        assert_eq!((d[1].block["data"].as_str(), d[1].block.get("handle")), (Some("QUJD"), None));
        // both validate against the schema, which now takes data XOR handle
        for x in &d {
            kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnAttachmentArgs, &serde_json::json!({"attachments": [x.block.clone()]})).unwrap();
        }
    }

    #[test]
    fn the_unhandled_large_item_text_is_exact_and_reaches_the_wire_untouched() {
        assert_eq!(AttachmentTooLargeUnhandled.to_string(), "This file is too large to process here.");
        let err: anyhow::Error = AttachmentTooLargeUnhandled.into();
        assert_eq!(wire_error_text(&err), "This file is too large to process here.");
        assert_ne!(wire_error_text(&anyhow::anyhow!("boom")), AttachmentTooLargeUnhandled.to_string(), "control: other errors stay generic");
    }

    #[test]
    fn a_large_document_is_never_a_native_document() {
        let owned = vec![big("pdf1", "application/pdf"), blob("pdf2", "application/pdf", 10)];
        let got = native_document_indices(&owned, &[], |m| m == "application/pdf").unwrap();
        assert_eq!(got, vec![1], "only the inline PDF is sent natively");
    }

    #[test]
    fn a_consumed_document_is_covered_so_an_unsupported_mime_is_not_refused_and_it_is_not_native() {
        let owned = vec![
            blob("pdf1", "application/pdf", 10),
            blob("txt1", "text/plain", 10),
        ];
        let consumed = hooks::HookRecord {
            capability: "c".into(),
            hook: "kubeclaw/on_attachment",
            received_audio: false,
            received: vec![0],
            content: serde_json::json!([]),
            meta: Some(serde_json::json!({"kubeclaw/consumed": true})),
            outcome: hooks::HookOutcome::Ok,
            on_error: kubeclaw_store::hook_config::OnError::Closed,
            retain: false,
        };
        // index 0 consumed; index 1 supported natively; without the flag index 0 would be refused
        let got = native_document_indices(&owned, std::slice::from_ref(&consumed), |m| {
            m == "text/plain"
        })
        .unwrap();
        assert_eq!(got, vec![1]);
        assert!(
            native_document_indices(&owned, &[], |m| m == "text/plain").is_err(),
            "control: without the flag index 0 is refused"
        );
    }

    #[test]
    fn descriptors_carry_identity_fields_and_the_original_index() {
        let owned = [
            blob("aa", "video/mp4", 1),
            blob("bb", "image/png", 3),
            blob("cc", "audio/wav", 5),
        ];
        let resolved = HashMap::from([
            ("aa".to_string(), "AA".to_string()),
            ("bb".to_string(), "BB".to_string()),
            ("cc".to_string(), "CC".to_string()),
        ]);
        let names = HashMap::from([("bb".to_string(), "p.png".to_string())]);
        let d = attachment_descriptors(&owned, &resolved, &names).unwrap();
        // The unsupported MIME is dropped, but later indexes still count it.
        assert_eq!(d.len(), 2);
        assert_eq!(
            d[0].block,
            serde_json::json!({"type": "image", "data": "BB", "mimeType": "image/png",
                "index": 1, "sha256": "bb", "size": 3, "name": "p.png"})
        );
        assert_eq!(d[1].block["type"], "audio");
        assert_eq!(d[1].block["index"], 2);
        assert_eq!(d[1].block["size"], 5);
        assert!(d[1].block.get("name").is_none(), "name omitted when absent");
    }

    #[test]
    fn an_admitted_document_becomes_a_document_block_and_nothing_admitted_is_skipped() {
        let sha = |c: char| c.to_string().repeat(64);
        let mimes = [
            "image/png",
            "audio/wav",
            "application/pdf",
            "text/plain",
            "text/markdown",
            "text/csv",
            "application/json",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        ];
        let owned: Vec<_> = mimes
            .iter()
            .enumerate()
            .map(|(i, m)| blob(&sha(char::from_digit(i as u32, 16).unwrap()), m, 4))
            .collect();
        let resolved: HashMap<String, String> = owned
            .iter()
            .map(|b| (b.sha256.clone(), "QQ==".to_string()))
            .collect();
        let d = attachment_descriptors(&owned, &resolved, &HashMap::new()).unwrap();
        assert_eq!(
            d.len(),
            mimes.len(),
            "every admitted type yields a descriptor"
        );
        assert_eq!(d[0].block["type"], "image");
        assert_eq!(d[1].block["type"], "audio");
        for (i, desc) in d.iter().enumerate().skip(2) {
            assert_eq!(desc.block["type"], "document", "{}", mimes[i]);
            assert_eq!(desc.block["mimeType"], mimes[i]);
            assert_eq!(desc.block["index"], i);
        }
        // The real payload validates against the published schema (drift pin).
        let refs: Vec<&super::hooks::AttachmentDescriptor> = d.iter().collect();
        let payload = super::hooks::attachments_payload(&refs);
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnAttachmentArgs, &payload)
            .unwrap_or_else(|e| panic!("{e}"));
    }

    /// Drift pin (#131): the real descriptors, wrapped by the real payload builder, validate against
    /// `hook-on-attachment-args.schema.json` (named and nameless, image and audio, a skipped MIME in front).
    #[test]
    fn real_attachment_payload_validates_against_the_on_attachment_schema() {
        let sha = |c: char| c.to_string().repeat(64);
        let owned = [
            blob(&sha('a'), "video/mp4", 1),
            blob(&sha('b'), "image/png", 3),
            blob(&sha('c'), "audio/wav", 0),
        ];
        let resolved =
            HashMap::from([sha('a'), sha('b'), sha('c')].map(|h| (h, "QQ==".to_string())));
        let names = HashMap::from([(sha('b'), "p.png".to_string())]);
        let d = attachment_descriptors(&owned, &resolved, &names).unwrap();
        let refs: Vec<&super::hooks::AttachmentDescriptor> = d.iter().collect();
        let payload = super::hooks::attachments_payload(&refs);
        assert_eq!(payload["attachments"].as_array().unwrap().len(), 2);
        kubeclaw_proto::validate(kubeclaw_proto::SchemaKind::HookOnAttachmentArgs, &payload)
            .unwrap_or_else(|e| panic!("{e}"));
    }

    #[test]
    fn two_attachments_with_the_same_bytes_both_get_the_first_name() {
        let r = |n: &str| AttachmentRef {
            uri: "blob:sha256:aa".into(),
            name: n.into(),
            mime: "image/png".into(),
            size: 1,
            sha256: "aa".into(),
        };
        let names = inbound_names(&[r("first.png"), r("second.png")]);
        let owned = [blob("aa", "image/png", 1), blob("aa", "image/png", 1)];
        let resolved = HashMap::from([("aa".to_string(), "AA".to_string())]);
        let d = attachment_descriptors(&owned, &resolved, &names).unwrap();
        assert_eq!(d[0].block["name"], "first.png");
        assert_eq!(d[1].block["name"], "first.png");
        assert_eq!(
            (d[0].block["index"].clone(), d[1].block["index"].clone()),
            (0.into(), 1.into())
        );
    }

    #[test]
    fn a_blob_missing_from_the_resolved_set_is_an_error() {
        let owned = [blob("aa", "image/png", 1)];
        let err = attachment_descriptors(&owned, &HashMap::new(), &HashMap::new()).unwrap_err();
        assert!(err.to_string().contains("missing from the resolved set"));
    }

    #[test]
    fn a_repeated_sha_keeps_its_first_sanitised_name() {
        let r = |n: &str| AttachmentRef {
            uri: "blob:sha256:ab".into(),
            name: n.into(),
            mime: String::new(),
            size: 0,
            sha256: "ab".into(),
        };
        let names = inbound_names(&[r("\u{0}"), r("first.png"), r("../second.png")]);
        assert_eq!(names["ab"], "first.png");
    }

    fn retaining(cap: &str, received: &[usize], entries: serde_json::Value) -> hooks::HookRecord {
        hooks::HookRecord {
            capability: cap.into(),
            hook: "kubeclaw/on_attachment",
            received_audio: false,
            received: received.to_vec(),
            content: serde_json::json!([]),
            meta: Some(serde_json::json!({"kubeclaw/retain": entries})),
            outcome: hooks::HookOutcome::Ok,
            on_error: kubeclaw_store::hook_config::OnError::Closed,
            retain: true,
        }
    }

    #[test]
    fn retained_ord_equals_descriptor_index_for_duplicate_blobs() {
        let (a, legacy, c) = ("ab".repeat(32), "cd".repeat(32), "ef".repeat(32));
        let owned = vec![
            blob(&a, "image/png", 3),
            blob(&a, "image/png", 3), // the same blob twice
            blob(&legacy, "application/x-legacy", 3), // no kind: skipped by the descriptors, but it keeps its position
            blob(&c, "audio/wav", 3),
        ];
        let resolved = HashMap::from([(a.clone(), "QUJD".to_string()), (c.clone(), "QUJD".to_string())]);
        let d = attachment_descriptors(&owned, &resolved, &HashMap::new()).unwrap();
        assert_eq!(d.iter().map(|x| x.block["index"].as_u64().unwrap()).collect::<Vec<_>>(), vec![0, 1, 3], "the legacy row is not sent");
        let (content, shas) = user_row_content("hi", &owned, &HashMap::new());
        assert_eq!(shas, vec![a.clone(), a.clone(), legacy, c.clone()], "the sha list is owned_blobs order: position == ord");
        for desc in &d {
            let index = desc.block["index"].as_u64().unwrap() as usize;
            assert_eq!(shas[index], desc.block["sha256"].as_str().unwrap(), "descriptor index {index} is the binding ord");
        }
        // the content blocks are the text plus one reference block per owned blob, in the same order
        let blocks = content.as_array().unwrap();
        assert_eq!(blocks.len(), 1 + owned.len());
        assert_eq!(blocks[0]["type"], "text");
        // a message with no attachments stays a bare string and binds nothing
        assert_eq!(user_row_content("plain", &[], &HashMap::new()), (serde_json::json!("plain"), Vec::<String>::new()));
        // an attachment-only message has no text block
        let (only, _) = user_row_content("", &owned[..1], &HashMap::new());
        assert_eq!(only.as_array().unwrap().len(), 1);
    }

    #[test]
    fn retained_for_row_caps_each_item_orders_items_by_index_and_logs_without_the_text() {
        let big = "r".repeat(30_000);
        let recs = vec![
            retaining("alpha", &[0, 2], serde_json::json!([{"index": 2, "text": "two"}, {"index": 0, "text": big}])),
            retaining("beta", &[2], serde_json::json!([{"index": 2, "text": "beta two"}])),
        ];
        let (rows, logs) = retained_for_row(&recs);
        assert_eq!(rows.iter().map(|r| r.ord).collect::<Vec<_>>(), vec![0, 2], "ascending by index");
        let marker = "\n[… 6000 chars not retained …]";
        assert_eq!(rows[0].parts[0].text.chars().count(), 24_000 + marker.chars().count());
        assert!(rows[0].parts[0].text.ends_with(marker));
        assert_eq!(rows[1].parts.iter().map(|p| p.by.as_str()).collect::<Vec<_>>(), vec!["alpha", "beta"]);
        assert_eq!((logs[0].index, logs[0].truncated, logs[1].index, logs[1].truncated), (0, true, 2, false));
        assert_eq!(logs[1].capabilities, vec!["alpha".to_string(), "beta".to_string()]);
        assert_eq!(logs[1].chars, "two".len() + "beta two".len());
        let (none_rows, none_logs) = retained_for_row(&[]);
        assert!(none_rows.is_empty() && none_logs.is_empty());
    }

    fn stt_part(text: &str) -> (usize, kubeclaw_store::attachment::RetainedPart) {
        (0, kubeclaw_store::attachment::RetainedPart { by: "kubeclaw/stt".into(), text: text.into() })
    }

    #[test]
    fn merge_retained_appends_after_the_capability_parts_adds_rows_and_rebuilds_the_logs() {
        let recs = vec![retaining("alpha", &[0], serde_json::json!([{"index": 0, "text": "cap text"}]))];
        let (rows, logs) = retained_for_row(&recs);
        let mut extra = vec![stt_part("heard")];
        extra.push((3, kubeclaw_store::attachment::RetainedPart { by: "kubeclaw/stt".into(), text: "new".into() }));
        let (rows, logs) = merge_retained(rows, logs, extra);
        assert_eq!(rows.iter().map(|r| r.ord).collect::<Vec<_>>(), vec![0, 3], "ascending, a new ord is a new row");
        assert_eq!(rows[0].parts.iter().map(|p| p.by.as_str()).collect::<Vec<_>>(), vec!["alpha", "kubeclaw/stt"]);
        assert_eq!(logs[0].capabilities, vec!["alpha".to_string(), "kubeclaw/stt".to_string()]);
        assert_eq!(logs[0].chars, "cap text".len() + "heard".len());
        assert_eq!((logs[1].index, logs[1].truncated), (3, false));
        let (r2, l2) = merge_retained(Vec::new(), Vec::new(), Vec::new());
        assert!(r2.is_empty() && l2.is_empty(), "nothing to merge changes nothing");
    }

    #[test]
    fn a_cut_transcript_fits_the_cap_so_merge_retained_stores_exactly_what_was_injected() {
        let long = "é".repeat(hooks::RETAIN_MAX_CHARS + 500);
        let text = super::stt::finish_transcript(&long);
        assert!(text.ends_with("[transcript truncated]") && text.chars().count() <= hooks::RETAIN_MAX_CHARS);
        let (rows, logs) = merge_retained(Vec::new(), Vec::new(), vec![stt_part(&text)]);
        assert_eq!(rows[0].parts[0].text, text, "stored == injected");
        assert!(!logs[0].truncated, "never cut again");
    }

    #[test]
    fn merge_retained_reapplies_the_cap_and_keeps_an_earlier_cut_marked() {
        let recs = vec![retaining("alpha", &[0], serde_json::json!([{"index": 0, "text": "a".repeat(23_990)}]))];
        let (rows, logs) = retained_for_row(&recs);
        assert!(!logs[0].truncated);
        let (rows, logs) = merge_retained(rows, logs, vec![stt_part(&"s".repeat(100))]);
        assert!(logs[0].truncated);
        assert!(rows[0].parts[1].text.ends_with("chars not retained …]"));
        let big = retaining("beta", &[1], serde_json::json!([{"index": 1, "text": "b".repeat(30_000)}]));
        let (rows, logs) = retained_for_row(&[big]);
        assert!(logs[0].truncated);
        let extra = (1, kubeclaw_store::attachment::RetainedPart { by: "kubeclaw/stt".into(), text: "x".into() });
        let (rows, logs) = merge_retained(rows, logs, vec![extra]);
        assert!(logs[0].truncated, "an item cut by a capability stays marked truncated");
        assert_eq!(rows[0].parts.len(), 1, "an already-cut item takes no further part");
        assert!(!rows[0].parts[0].text.contains('x'));
    }

    #[test]
    fn the_attachment_block_carries_a_name_only_when_there_is_one() {
        let blob = kubeclaw_store::attachment::BlobRow {
            channel_instance_id: "c".into(),
            sha256: "ab".into(),
            mime: "image/png".into(),
            size: 3,
        };
        let with = attachment_block(&blob, Some("photo.png"));
        assert_eq!(with["name"], "photo.png");
        assert_eq!(with["type"], "kubeclaw_attachment");
        assert!(attachment_block(&blob, None).get("name").is_none());
    }
}

#[cfg(test)]
mod ending_outcome_tests {
    use super::*;

    #[test]
    fn every_ending_maps_to_its_post_outcome() {
        let out = || TurnOutput {
            routed: false,
            text: String::new(),
            rich: OutboundRich::default(),
        };
        let o = |e| ending_outcome(&e).0;
        assert_eq!(o(Ending::Finished(Ok(out()))), "completed");
        assert_eq!(
            o(Ending::Finished(Err(QuotaExceeded {
                retry_after_secs: 1
            }
            .into()))),
            "refused"
        );
        assert_eq!(o(Ending::Finished(Err(anyhow::anyhow!("boom")))), "failed");
        assert_eq!(
            o(Ending::Interrupted(Interrupt::Cancelled(None))),
            "cancelled"
        );
        assert_eq!(o(Ending::Interrupted(Interrupt::TimedOut)), "failed");
    }
}

#[cfg(test)]
mod tests {
    fn bg_row(volumes: bool, reporting: bool) -> crate::jobs::ToolManifestRow {
        serde_json::from_value(serde_json::json!({
            "name": "t", "image": format!("registry.example/t@sha256:{}", "0".repeat(64)), "description": "d",
            "args_json_schema": {}, "credentials": [], "resources": {}, "timeout_seconds": 30, "needs_workspace": false,
            "background_deadline_seconds": 100, "background_reporting": reporting,
            "volumes": if volumes { serde_json::json!([{"class": "c", "path": "/data"}]) } else { serde_json::json!([]) },
        }))
        .unwrap()
    }

    fn bounds(background: bool, left_secs: Option<u64>) -> super::CallBounds {
        super::CallBounds {
            call_deadline: left_secs.map(|s| tokio::time::Instant::now() + std::time::Duration::from_secs(s)),
            background_task: background.then(uuid::Uuid::new_v4),
        }
    }

    fn text(r: &super::DispatchResult) -> String {
        r.result["content"][0]["text"].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn inline_registry_row_is_decided_before_any_job() {
        use super::inline_registry_row;
        let config = crate::config::BackgroundConfig::default();
        // A qualifying tool in a background run: a clone that is no background tool and carries the in-line timeout.
        let row = inline_registry_row(&config, &bg_row(false, false), bounds(true, Some(3000))).ok().flatten().expect("in-line");
        assert_eq!((row.timeout_seconds, row.background_deadline_seconds), (100, None));
        let cut = inline_registry_row(&config, &bg_row(false, false), bounds(true, Some(40))).ok().flatten().expect("in-line");
        assert!((39..=40).contains(&cut.timeout_seconds), "{}", cut.timeout_seconds);
        // Twins: a foreground run or turn (no background task), a reporting tool and a plain tool keep their path.
        assert!(inline_registry_row(&config, &bg_row(false, false), bounds(false, Some(3000))).ok().unwrap().is_none());
        assert!(inline_registry_row(&config, &bg_row(false, true), bounds(true, Some(3000))).ok().unwrap().is_none());
        let mut plain = bg_row(false, false);
        plain.background_deadline_seconds = None;
        assert!(inline_registry_row(&config, &plain, bounds(true, Some(3000))).ok().unwrap().is_none());
        // Refusals: a tool that mounts volumes stays refused; under 10 s left is the fixed text.
        let Err(r) = inline_registry_row(&config, &bg_row(true, false), bounds(true, Some(3000))) else { panic!("refused") };
        assert_eq!((r.failure, text(&r)), (Some(super::failure::FailureCode::ToolUnavailable), "the tool could not be run".to_string()));
        let Err(r) = inline_registry_row(&config, &bg_row(false, false), bounds(true, Some(9))) else { panic!("refused") };
        assert_eq!((r.failure, text(&r)), (Some(super::failure::FailureCode::ToolUnavailable), super::agent::INLINE_REFUSAL.to_string()));
    }

    #[test]
    fn tasks_allowed_follows_the_run_and_the_manifest() {
        use super::{capability_call_context, TurnContext, TurnKind};
        let turn = |kind: TurnKind| TurnContext {
            started_via: None,
            kind,
            native_identity: None,
            native_message_id: None,
            origin: Default::default(),
            conversation: crate::ids::ConversationId(uuid::Uuid::new_v4()),
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::new_v4()),
            channel_instance: "chan-1".into(),
            conversation_ref: "conv-1".into(),
            turn_id: crate::ids::TurnId("turn-1".into()),
        };
        let model = turn(TurnKind::Inbound);
        let run = turn(TurnKind::AgentRun { run: uuid::Uuid::new_v4(), user_present: false, depth: 0, nest: false, scope_task: None, budget_root: None });
        let call = |upstream, ctx: &TurnContext, declares: bool| {
            let hint = super::tasks_allowed_decision(declares, ctx.agent_run().is_some(), false, Some(true));
            capability_call_context(upstream, ctx, "u1", 200_000, 1, None, hint)
        };
        assert_eq!(call(false, &model, false).tasks_allowed, None, "not declared");
        assert_eq!(call(false, &run, false).tasks_allowed, None, "not declared, inside a run");
        assert_eq!(call(false, &model, true).tasks_allowed, Some(true));
        assert_eq!(call(false, &turn(TurnKind::Scheduled), true).tasks_allowed, Some(true), "a scheduled turn is not a run");
        assert_eq!(call(false, &run, true).tasks_allowed, Some(false));
        assert_eq!(call(true, &model, true), crate::capability::CallContext::default(), "upstream gets the default context");
    }

    #[test]
    fn tasks_allowed_is_false_past_the_chain_limit_and_without_a_service_principal() {
        use super::tasks_allowed_decision as d;
        use crate::task::chain_limit_refused as past;
        // Depth at the limit still allows; one past it does not (the comparison a task start uses).
        assert_eq!(d(true, false, past(3, 3), Some(true)), Some(true), "at the limit");
        assert_eq!(d(true, false, past(4, 3), Some(true)), Some(false), "one past the limit");
        assert_eq!(d(true, false, past(1, 0), Some(true)), Some(false), "limit 0 refuses every follow-up");
        assert_eq!(d(true, false, false, Some(false)), Some(false), "no active service principal");
        assert_eq!(d(true, false, false, Some(true)), Some(true));
        assert_eq!(d(true, true, false, Some(true)), Some(false), "inside a run");
        assert_eq!(d(false, false, true, Some(false)), None, "undeclared stays absent");
    }

    #[test]
    fn timeout_failure_text_default_is_unchanged_and_extended_names_the_seconds() {
        use super::timeout_failure_text;
        use std::time::Duration;
        assert_eq!(timeout_failure_text("echo__x", Duration::from_secs(120), false), "capability tool echo__x failed: timeout");
        assert_eq!(
            timeout_failure_text("echo__x", Duration::from_secs(200), true),
            "capability tool echo__x failed: timeout after 200 s; the call may or may not have completed. Check before repeating it."
        );
    }

    #[test]
    fn only_a_timeout_in_the_call_phase_gets_the_extended_text_and_label() {
        use crate::capability::{CapabilityError, ErrorClass};
        use std::time::Duration;
        let early = CapabilityError::err(ErrorClass::Timeout, None, "initialize timed out");
        let (_, text) = super::capability_failure(&early, "p2early", "echo__x", Duration::from_secs(200), true);
        assert_eq!(text, "capability tool echo__x failed: timeout", "an earlier phase keeps the default text");
        let late = crate::capability::mark_call_phase(CapabilityError::err(ErrorClass::Timeout, None, "tools/call timed out"));
        let (_, text) = super::capability_failure(&late, "p2late", "echo__x", Duration::from_secs(200), true);
        assert!(text.contains("timeout after 200 s; the call may or may not have completed"), "{text}");
        let mut out = String::new();
        crate::capability::metrics::render(&mut out);
        assert!(out.contains("kubeclaw_capability_call_timeouts_total{capability=\"p2early\",extended=\"false\"} 1"), "{out}");
        assert!(out.contains("kubeclaw_capability_call_timeouts_total{capability=\"p2late\",extended=\"true\"} 1"), "{out}");
    }

    #[test]
    fn an_unreachable_recheck_of_a_timed_out_write_is_noted_for_the_orphan_sweep_and_the_other_verdicts_are_not() {
        use super::{settle_timed_out, Step};
        use kubeclaw_store::fence::TimeoutVerdict as V;
        let err = || anyhow::anyhow!("timed out");
        let (step, note) = settle_timed_out(V::Unreachable, err());
        assert!(note && matches!(step, Step::Finished(Err(_))));
        let (step, note) = settle_timed_out(V::Lost, err());
        assert!(!note && matches!(&step, Step::Finished(Err(e)) if e.to_string() == "timed out"));
        let (step, note) = settle_timed_out(V::Ours, err());
        assert!(!note && matches!(&step, Step::Finished(Err(e)) if e.to_string().contains("still this process's")));
    }

    #[test]
    fn an_unknown_outcome_is_the_could_not_be_recorded_internal_error_counted_as_cancelled() {
        let subject = PromptSubject {
            principal: kubeclaw_store::PrincipalId(uuid::Uuid::nil()),
            turn_id: "t",
            channel_instance: "c",
            conversation_ref: "r",
            native_identity: None,
            agent_run: None,
        };
        let metric = RunApprovalMetric::new(None);
        metric.set("expired");
        let out = unknown_outcome(&subject, "mail__send", uuid::Uuid::nil(), &metric);
        assert_eq!(*metric.outcome.lock().unwrap(), "cancelled");
        let GateOutcome::Refused(code, _) = out else { panic!("expected a refusal") };
        assert!(matches!(code, failure::FailureCode::InternalError));
    }

    #[test]
    fn only_a_non_refusal_failure_leaves_the_row_running_during_the_drain() {
        use super::{failed_row_left_running as left, Ending, EndingError};
        use kubeclaw_store::turn::EndReason::{Completed, Failed};
        let refusal = Ending::Finished(Err(super::PrincipalDisabled.into()));
        let other = Ending::Finished(Err(anyhow::anyhow!("provider down")));
        assert_eq!(EndingError::of(&refusal), EndingError::Refusal);
        assert_eq!(EndingError::of(&other), EndingError::Other);
        assert_eq!(EndingError::of(&Ending::Finished(Ok(super::TurnOutput { text: String::new(), rich: Default::default(), routed: false }))), EndingError::None);
        assert!(left(Failed, &EndingError::Other, true), "a failure while draining may be the shutdown itself");
        assert!(!left(Failed, &EndingError::Refusal, true), "a refusal is final");
        assert!(!left(Failed, &EndingError::Other, false), "outside the drain every failure ends the row");
        assert!(!left(Completed, &EndingError::None, true));
    }

    #[test]
    fn round_trip_limit_texts_and_classification() {
        use super::{ending_outcome, failed_row_left_running as left, round_trip_limit_message as msg, Ending, EndingError, RoundTripLimit};
        let ids: Vec<uuid::Uuid> = (1..=12u128).map(uuid::Uuid::from_u128).collect();
        let head = "this turn stopped at its limit of 25 model and tool round trips";
        assert_eq!(super::MAX_TURN_ITERATIONS, 25);
        assert_eq!(super::TURN_ROUND_TRIP_LIMIT_CODE, "turn_round_trip_limit");
        assert_eq!(msg(&[]), format!("{head}; any background task it started keeps running and its result will arrive in this conversation"));
        let a = ids[0];
        assert_eq!(msg(&[a]), format!("{head}; background task {a} that it started keeps running and its result will arrive in this conversation"));
        let b = ids[1];
        assert_eq!(msg(&[a, b]), format!("{head}; background tasks {a}, {b} that it started keep running and their results will arrive in this conversation"));
        let ten = ids[..10].iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ");
        assert_eq!(msg(&ids[..10]), format!("{head}; background tasks {ten} that it started keep running and their results will arrive in this conversation"));
        assert_eq!(msg(&ids), format!("{head}; background tasks {ten} and 2 more that it started keep running and their results will arrive in this conversation"));
        let err = anyhow::Error::new(RoundTripLimit { running_tasks: vec![a] });
        assert_eq!(super::wire_error_text(&err), msg(&[a]));
        let ending = Ending::Finished(Err(err));
        assert_eq!(ending_outcome(&ending), ("failed", Some("round_trip_limit")));
        assert_eq!(EndingError::of(&ending), EndingError::Refusal);
        assert!(!left(kubeclaw_store::turn::EndReason::Failed, &EndingError::of(&ending), true));
        assert!(!super::is_refusal(&anyhow::Error::new(RoundTripLimit { running_tasks: vec![] })), "not a refusal elsewhere");
    }

    #[test]
    fn follow_up_depth_saturates_and_never_wraps() {
        assert_eq!(super::follow_up_depth(None), 1);
        assert_eq!(super::follow_up_depth(Some(0)), 1);
        assert_eq!(super::follow_up_depth(Some(3)), 4);
        assert_eq!(super::follow_up_depth(Some(-5)), 1, "a negative (impossible: CHECK >= 0) reads as 0");
        assert_eq!(super::follow_up_depth(Some(i32::MAX)), i32::MAX as u32, "no wrap");
        assert_eq!(super::follow_up_depth(Some(i32::MAX - 1)), i32::MAX as u32);
        // Still refused at the largest allowed limit (10).
        assert!(super::follow_up_depth(Some(i32::MAX)) > 10);
    }


    fn out_ref(name: &str, sha: &str) -> AttachmentRef {
        AttachmentRef { uri: format!("blob:sha256:{sha}"), name: name.into(), mime: "text/plain".into(), size: 9, sha256: sha.into() }
    }

    #[test]
    fn bound_refs_come_first_on_success_and_survive_a_store_failure() {
        let bound = vec![out_ref("output.txt", "aa")];
        let rows = vec![kubeclaw_store::attachment::BlobRow {
            channel_instance_id: "chan-1".into(),
            sha256: "bb".into(),
            mime: "image/png".into(),
            size: 3,
        }];
        let names: HashMap<String, String> = HashMap::from([("bb".to_string(), "chart.png".to_string())]);
        // success: the bound ref first, then the stored delivery, named from `names`
        let ok = turn_output_after_store(Ok(rows), "reply".into(), bound.clone(), vec![], &names, 1);
        let order: Vec<&str> = ok.rich.attachments.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(order, vec!["output.txt", "chart.png"], "bound refs first");
        assert_eq!(ok.text, "reply");
        // the store failed: the bound ref (no bytes, no store call) is still delivered, with the fixed note on the text
        let failed = turn_output_after_store(Err(anyhow::anyhow!("db down")), "reply".into(), bound.clone(), vec![], &names, 1);
        assert_eq!(failed.rich.attachments, bound, "the store-failure branch keeps the bound refs");
        assert!(failed.text.starts_with("reply\n\n") && failed.text.len() > "reply\n\n".len(), "{}", failed.text);
        // positive control: nothing bound and a failed store delivers no refs at all (the old behaviour)
        let none = turn_output_after_store(Err(anyhow::anyhow!("db down")), String::new(), vec![], vec![], &names, 2);
        assert!(none.rich.attachments.is_empty());
    }
    use super::*;

    #[test]
    fn only_the_exact_max_tokens_stop_reason_counts_as_a_truncation() {
        assert!(is_output_truncation(Some("max_tokens")));
        for not in [None, Some("end_turn"), Some("tool_use"), Some("max_tokens "), Some("MAX_TOKENS"), Some("")] {
            assert!(!is_output_truncation(not), "{not:?}");
        }
        assert_eq!(OUTPUT_LIMIT_MARKER, "\n\n[reply cut off: output limit reached]");
    }

    /// A sink that overrides only the old method: the default `send_end_coded_with_failures` must reach it.
    struct OldSink(std::sync::Mutex<Vec<(String, String, String)>>);
    #[async_trait::async_trait]
    impl OutboundSink for OldSink {
        fn bind_turn(&self, _t: &str, _i: &str) {}
        async fn send_start(&self, _t: &str, _c: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_chunk(&self, _t: &str, _d: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(&self, _t: &str, _x: &str, _e: Option<String>, _r: OutboundRich) -> anyhow::Result<RouteOutcome> {
            Ok(RouteOutcome::Delivered)
        }
        async fn send_end_coded(&self, t: &str, code: &str, message: &str) -> anyhow::Result<RouteOutcome> {
            self.0.lock().unwrap().push((t.into(), code.into(), message.into()));
            Ok(RouteOutcome::Delivered)
        }
    }

    #[tokio::test]
    async fn the_default_send_end_coded_with_failures_delegates_and_drops_the_failures() {
        let sink = OldSink(Default::default());
        let failures = vec![failure::FailureCode::ToolError.to_wire("a")];
        let outcome = sink.send_end_coded_with_failures("t", "turn_cancelled", "m", failures).await.unwrap();
        assert_eq!(outcome, RouteOutcome::Delivered);
        assert_eq!(*sink.0.lock().unwrap(), vec![("t".to_string(), "turn_cancelled".to_string(), "m".to_string())]);
    }
}

#[cfg(test)]
mod agent_recursion {
    use super::*;

    fn assert_send<T: Send>(_: &T) {}

    /// Compile-time proof on the REAL recursion shape, never called, only type-checked: the future of `execute_external` (the closure
    /// that reaches `agent_arm` -> `agent::dispatch_foreground` -> `agent::run` -> `drive_serial_segment` -> `execute_call` ...) is
    /// `Send`, and so is the boxed stage a parallel segment holds in its `FuturesOrdered`.
    #[allow(dead_code)]
    fn prove<'a>(
        env: CallEnv<'a>,
        prepared: Prepared<'a>,
        dispatched: &'a std::sync::atomic::AtomicBool,
        deps: &'a TurnDeps,
        inner: &'a TurnContext,
        visible: &'a [VisibleTool],
        adm: &'a agent::AgentAdmission,
        calls: &'a [ModelCall],
        ctxw: &'a mut LoadedContext,
        rich: &'a mut rich::TurnRichState,
        all: &'a [std::sync::atomic::AtomicBool],
        counts: &'a agent::SharedCounts,
    ) {
        assert_send(&execute_external(env, prepared, dispatched));
        assert_send(&agent::run(deps, inner, visible, adm, tokio::time::Instant::now(), counts, env.tap));
        assert_send(&drive_serial_segment(env, calls, 0..calls.len(), all, ctxw, rich, false));
        assert_send(&drive_parallel_segment(env, calls, 0..calls.len(), 2, all, ctxw, rich, false));
    }

    #[test]
    fn the_run_loop_recursion_is_send() {}

    #[test]
    fn memory_transcript_ids_are_unique_and_negative() {
        let next = std::sync::Mutex::new(0_i64);
        let ids: Vec<i64> = (0..3).map(|_| next_memory_id(&next)).collect();
        assert_eq!(ids, vec![-1, -2, -3]);
    }
}

#[cfg(test)]
mod parked_call_debug_tests {
    use super::*;

    #[test]
    fn the_debug_of_a_parked_call_never_prints_its_arguments() {
        let call = ParkedCall {
            request: kubeclaw_store::approval_request::NewParkedApproval {
                id: uuid::Uuid::from_u128(1),
                principal: uuid::Uuid::from_u128(2),
                turn_id: "t".into(),
                channel_instance: "c".into(),
                conversation_ref: "r".into(),
                tool: "mail__send".into(),
                source: serde_json::json!({}),
                reasons: serde_json::json!([]),
                rewritten_by: None,
                arguments_sha256: "ab".repeat(32),
                rationale: None,
                expires_at: chrono::Utc::now(),
                required_resources: None,
                channel_code_hash: None,
                owner_subject: None,
            },
            tool_use_id: "tu".into(),
            canonical_args: "{\"to\":\"SECRET-ARG\"}".into(),
        };
        let shown = format!("{call:?} {:?}", Some(&call));
        assert!(!shown.contains("SECRET-ARG"), "{shown}");
        assert!(shown.contains("mail__send") && shown.contains("<redacted"), "{shown}");
    }
}

#[cfg(test)]
mod hook_splice_tests {
    use super::*;
    use serde_json::json;

    fn row(id: i64, role: StoreRole, text: &str) -> StoredMessage {
        StoredMessage { id, role, content: json!(text), prompt_tokens: None, sender_principal_id: None, sender_username: None, sender_native_identity: None }
    }

    fn texts(prompt: &[Message]) -> Vec<String> {
        prompt.iter().map(|m| m.content.as_str().unwrap_or("<blocks>").to_string()).collect()
    }

    fn splice(messages: Vec<StoredMessage>, hook_mark: i64, injected: &[serde_json::Value]) -> Vec<String> {
        let ctxw = LoadedContext { summary: None, messages, retraction_epoch: 0 };
        let (rendered, _) = context::render(&ctxw.messages, 100_000, false);
        texts(&splice_prompt(&ctxw, &rendered, hook_mark, injected))
    }

    #[test]
    fn splice_inserts_before_the_newest_user_row() {
        let rows = vec![row(1, StoreRole::User, "old"), row(2, StoreRole::Assistant, "ok"), row(3, StoreRole::User, "mine")];
        let got = splice(rows, 3, &[json!("FRAME")]);
        assert_eq!(got, ["old", "ok", "FRAME", "mine"]);
    }

    #[test]
    fn splice_on_a_continued_turn_uses_the_input_row_not_an_earlier_one() {
        // Input row 3; the crashed run already appended an assistant row 4 and a user-role row 5 (a later turn's text must not matter).
        let rows = vec![
            row(1, StoreRole::User, "old"),
            row(2, StoreRole::Assistant, "ok"),
            row(3, StoreRole::User, "input"),
            row(4, StoreRole::Assistant, "partial"),
        ];
        let got = splice(rows, 3, &[json!("FRAME")]);
        assert_eq!(got, ["old", "ok", "FRAME", "input", "partial"], "before ITS input row, rows above the mark still follow");
    }

    #[test]
    fn splice_when_compaction_folded_the_input_row_away_keeps_the_old_split() {
        // The summary covers rows up to 4 (the turn's input row among them); only later rows remain in the tail. The older
        // user row 1 is gone too. Context goes after the summary, before the first row above the mark.
        let summary = kubeclaw_store::conversation::Summary {
            content: "earlier".into(),
            covers_through: 4,
            inserted_after: 4,
            retained_message_ids: vec![],
        };
        let ctxw = LoadedContext {
            summary: Some(summary),
            messages: vec![row(5, StoreRole::Assistant, "a"), row(6, StoreRole::Assistant, "b")],
            retraction_epoch: 0,
        };
        let (rendered, _) = context::render(&ctxw.messages, 100_000, false);
        let got = splice_prompt(&ctxw, &rendered, 4, &[json!("FRAME")]);
        assert_eq!(got.len(), 4, "summary, frame, a, b");
        assert_eq!(texts(&got)[1..], ["FRAME", "a", "b"]);
        // An older user row below the mark is NOT mistaken for the input row only when it is above the summary cut: here
        // it is the newest user row at or below the mark, so the frame goes before it (the documented rule).
        let ctxw = LoadedContext { messages: vec![row(3, StoreRole::User, "kept"), row(5, StoreRole::Assistant, "a")], ..ctxw };
        let (rendered, _) = context::render(&ctxw.messages, 100_000, false);
        assert_eq!(texts(&splice_prompt(&ctxw, &rendered, 4, &[json!("FRAME")]))[1..], ["FRAME", "kept", "a"]);
    }

    #[test]
    fn splice_without_a_user_row_falls_back() {
        let rows = vec![row(1, StoreRole::Assistant, "a"), row(2, StoreRole::Assistant, "b")];
        assert_eq!(splice(rows.clone(), 1, &[json!("F")]), ["a", "F", "b"], "before the first row above the mark");
        assert_eq!(splice(rows, 2, &[json!("F")]), ["a", "b", "F"], "else at the end");
    }

    #[test]
    fn no_injection_leaves_the_prompt_unchanged() {
        let rows = vec![row(1, StoreRole::User, "a"), row(2, StoreRole::Assistant, "b"), row(3, StoreRole::User, "c")];
        assert_eq!(splice(rows, 3, &[]), ["a", "b", "c"]);
    }

    #[test]
    fn estimate_counts_the_frame() {
        let rows = vec![row(1, StoreRole::User, "hello")];
        let (rendered, _) = context::render(&rows, 100_000, false);
        let est = |inj: &[serde_json::Value]| context::estimate(None, &rows, &rendered, None, inj, &[], None);
        let bare = json!("chunk");
        let framed = hook_frame::frame_injected("rag", bare.clone());
        assert!(est(std::slice::from_ref(&framed)) > est(std::slice::from_ref(&bare)), "the frame text is counted");
        assert_eq!(est(&[]) + context::tokens_of(&framed), est(std::slice::from_ref(&framed)), "estimate adds exactly the framed value's tokens");
    }
}
