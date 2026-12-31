//! The launcher behind `POST /v1/agent-runs` (docs/specs/2026-11-23-v2-gateway-agent-runs.md G5, G6, G8, G9): runs one foreground subagent
//! for a capability that holds a Turn-mode delegation, inside the live turn the delegation belongs to. The gateway (Task 4) authenticates
//! and parses; everything here is derived from the delegation's claims plus the body's `{profile, task, attachments}`.

use super::{
    admit_for_capability, capability_not_forwarded_line, inner_context_rooted, result_block_with, run, settle_foreground, CapabilityAdmit, RunOutcome, RunRowGuard,
};
pub use super::capability_bg::{BackgroundRunOutcome, BackgroundRunRequest};
use crate::turn::{TurnContext, TurnDeps, TurnKind};
use kubeclaw_store::agent_run::{self, RunStatus};
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

/// The margin kept free of the token's life: the capability needs it to return its own result (G5).
pub const TOKEN_MARGIN: Duration = Duration::from_secs(15);
/// A request whose remaining window (after the margin) is shorter than this is refused before anything is spent (G5).
pub const MIN_WINDOW: Duration = Duration::from_secs(10);

/// What the gateway hands the launcher: the claims-derived identity and the body.
#[derive(Debug, Clone)]
pub struct AgentRunRequest {
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub turn_id: String,
    /// `capability:<name>`, validated by admission.
    pub via: String,
    /// The delegation token's absolute expiry, unix seconds.
    pub token_exp: i64,
    pub profile: String,
    pub task: String,
    pub attachments: Vec<String>,
    /// The manifest's `uses.agents` `{profile, tools}` ceiling for this profile; `None` for a plain-name entry.
    pub ceiling: Option<Vec<String>>,
    /// The root task of the budgeted tree the delegation belongs to (its verified `tree` claim); `None` outside one.
    pub tree: Option<Uuid>,
}

/// A run that reached an end.
#[derive(Debug, Clone)]
pub struct AgentRunResult {
    pub run_id: Uuid,
    pub status: RunStatus,
    pub is_error: bool,
    /// `result_block`'s content: one text block, then at most 20 resource links.
    pub content: Vec<Value>,
    /// What the run's exports are filed under (`export::anchor_of` of the run's context): its scope task, else the run.
    pub anchor: kubeclaw_store::run_export::Anchor,
}

#[derive(Debug, Clone)]
pub enum AgentRunOutcome {
    Ok(AgentRunResult),
    /// An admission refusal, with the model path's fixed text. NO audit row was written for it (the per-turn limit, the quota, a profile
    /// the model or mode does not allow, an unknown or foreign attachment handle).
    Refused(String),
    /// An admission refusal because an authorization was denied (`tool:kubeclaw/run_agent`, `agent:<profile>`, or the attachment read):
    /// the policy check already wrote the deny row, with `via`.
    Denied(String),
    /// The turn ended before admission or during the run (the row, when there was one, is `cancelled`).
    TurnEnded,
    /// The token's remaining window is too short; nothing was spent.
    Expired,
    /// `via` is not `capability:<valid name>`; nothing was listed, audited or written.
    BadRequest,
    /// No launcher is wired (or it was dropped).
    Unavailable,
    Internal,
}

#[async_trait::async_trait]
pub trait AgentLauncher: Send + Sync {
    async fn start(&self, request: AgentRunRequest) -> AgentRunOutcome;

    /// Starts a BACKGROUND run under the capability's own running task (`POST /v1/agent-runs` with `background: true`). The default is for
    /// launchers that cannot: `Unavailable`.
    async fn start_background(&self, request: BackgroundRunRequest) -> BackgroundRunOutcome {
        let _ = request;
        BackgroundRunOutcome::Unavailable
    }
}

/// The window the token leaves a run: `exp - now - 15 s`, or `None` when it is under 10 s (G5).
pub fn token_window(token_exp: i64, now: i64) -> Option<Duration> {
    let left = token_exp.saturating_sub(now).saturating_sub(TOKEN_MARGIN.as_secs() as i64);
    let left = u64::try_from(left).ok()?;
    (left >= MIN_WINDOW.as_secs()).then(|| Duration::from_secs(left))
}

/// A run's budget: the profile's timeout (clamped to 1..600 s) bounded by the token's window.
pub fn run_budget(profile_timeout_seconds: i32, window: Duration) -> Duration {
    Duration::from_secs(u64::try_from(profile_timeout_seconds.clamp(1, 600)).unwrap_or(1)).min(window)
}

/// The production launcher: the foreground run engine over the shared `TurnDeps`.
pub struct TurnAgentLauncher {
    pub(super) deps: Arc<TurnDeps>,
    /// Caps the API starts that hold a start lock (each pins a pool connection): a quarter of the pool, at least one; also holds the
    /// per-principal in-process mutex a start takes before it needs a permit.
    pub(super) start_gate: kubeclaw_store::agent_run::ApiStartGate,
    /// How long a capability background start waits for its principal's start lock and a gate permit (the API's is `START_LOCK_WAIT`).
    pub(super) start_wait: Duration,
}

impl TurnAgentLauncher {
    pub fn new(deps: Arc<TurnDeps>) -> Self {
        let permits = kubeclaw_store::agent_run::api_start_gate_permits(deps.pool.options().get_max_connections());
        TurnAgentLauncher { deps, start_gate: kubeclaw_store::agent_run::ApiStartGate::new(permits), start_wait: super::api::START_LOCK_WAIT }
    }

    /// Replaces the start gate with one of `permits` (tests that want a small cap).
    pub fn with_start_permits(mut self, permits: usize) -> Self {
        self.start_gate = kubeclaw_store::agent_run::ApiStartGate::new(permits);
        self
    }

    /// Test-only: replaces how long a capability background start waits for the start lock.
    #[doc(hidden)]
    pub fn with_start_wait(mut self, wait: Duration) -> Self {
        self.start_wait = wait;
        self
    }

    /// Test-only: the start gate (shared by every start of this launcher); tests hold a lock on it to exercise the start's waits.
    #[doc(hidden)]
    pub fn start_gate(&self) -> kubeclaw_store::agent_run::ApiStartGate {
        self.start_gate.clone()
    }

    /// A launcher over the same deps and the same gate, for a start that runs detached.
    pub(super) fn share(&self) -> TurnAgentLauncher {
        TurnAgentLauncher { deps: self.deps.clone(), start_gate: self.start_gate.clone(), start_wait: self.start_wait }
    }

    async fn start_inner(&self, req: AgentRunRequest) -> anyhow::Result<AgentRunOutcome> {
        let deps = &*self.deps;
        // `via` is stored on the row and every audit row and copied into the context: it is validated before anything is listed or built.
        match req.via.strip_prefix("capability:") {
            Some(name) if crate::agent_names::valid_capability_name(name) => {}
            _ => return Ok(AgentRunOutcome::BadRequest),
        }
        // G5: a short window is refused before anything is read or spent.
        let begun = std::time::Instant::now();
        let Some(window) = token_window(req.token_exp, chrono::Utc::now().timestamp()) else {
            return Ok(AgentRunOutcome::Expired);
        };
        // G6: the conversation is resolved from the claims exactly as `gateway/attachments.rs` does.
        let Some(conversation) =
            kubeclaw_store::conversation::load_conversation(&deps.pool, &req.channel_instance, &req.conversation_ref).await?
        else {
            anyhow::bail!("the delegation's conversation does not exist");
        };
        let ctx = TurnContext {
            conversation,
            principal: req.principal,
            channel_instance: req.channel_instance.clone(),
            conversation_ref: req.conversation_ref.clone(),
            turn_id: crate::TurnId(req.turn_id.clone()),
            origin: crate::secrets::resolve::TurnOrigin::not_direct(),
            native_identity: None,
            native_message_id: None,
            kind: TurnKind::Inbound,
            started_via: Some(Arc::from(req.via.as_str())),
        };
        let mut arguments = json!({"profile": req.profile, "task": req.task});
        if !req.attachments.is_empty() {
            arguments["attachments"] = json!(req.attachments);
        }
        let (mut adm, mut end, visible) =
            match admit_for_capability(deps, &ctx, &req.via, req.ceiling.as_deref(), &arguments).await? {
                CapabilityAdmit::Admitted(adm, end, visible) => (*adm, end, visible),
                CapabilityAdmit::Refused((_, result, _, _)) => {
                    let text = result["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    return Ok(AgentRunOutcome::Refused(text));
                }
                CapabilityAdmit::Denied((_, result, _, _)) => {
                    let text = result["content"][0]["text"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string();
                    return Ok(AgentRunOutcome::Denied(text));
                }
                CapabilityAdmit::TurnEnded => return Ok(AgentRunOutcome::TurnEnded),
            };
        let started = std::time::Instant::now();
        if let Err(error) = agent_run::set_task_text(&deps.pool, adm.run_id, adm.owner, 0, &adm.task).await {
            tracing::warn!(?error, run = %adm.run_id, "could not store the task text of a capability-started subagent run");
        }
        // The window shrinks by what listing and admission took; the deadline covers the turn's inner-semaphore wait too (it is inside `run`).
        let budget = run_budget(adm.profile.timeout_seconds, window.saturating_sub(begun.elapsed()));
        let deadline = tokio::time::Instant::now() + budget;
        let inner = inner_context_rooted(deps, &ctx, &adm, req.tree);
        let counts = adm.guard.as_ref().map(RunRowGuard::counts).unwrap_or_default();
        // The run's own activity entry (spec 4.2, E1): a fresh key (the context keeps the parent's turn id), the parent's turn as its
        // parent, opened after admission so a refused start publishes none. Dropped without `end` (any early exit) it closes as cancelled.
        let label = crate::activity::RunLabel { id: adm.run_id, profile: adm.profile.name.clone(), mode: "foreground".to_string() };
        let entry_id = Uuid::new_v4().to_string();
        crate::task::agent::record_activity_turn_id(&deps.pool, adm.run_id, adm.owner, 0, &entry_id).await;
        let act = crate::activity::open_run_entry(deps, &ctx, entry_id, &req.turn_id, label).await;
        // G5: the run is raced against the turn's end. `changed()` returns Err when the turn's entry (and its sender) is dropped; nothing is
        // ever sent, so an Ok is ignored. The loser's future is dropped: a dropped run leaves the row to the finish below.
        let turn_ended = async {
            while end.changed().await.is_ok() {}
        };
        let mut outcome = tokio::select! {
            outcome = run(deps, &inner, &visible, &adm, deadline, &counts, act.tap()) => outcome,
            () = turn_ended => {
                // The same ending as any other: the spent counts, status `cancelled`, recorded once and finished through `settle_foreground`.
                let spent = adm.guard.as_ref().map(RunRowGuard::current_counts).unwrap_or_default();
                let cancelled = RunOutcome {
                    status: RunStatus::Cancelled,
                    text: String::new(),
                    links: Vec::new(),
                    counts: spent,
                    notices: Vec::new(),
                    deliveries: Vec::new(),
                    unforwarded: 0,
                    fenced: false,
                    parked: None,
                };
                settle_foreground(deps, &mut adm, &cancelled, started).await;
                act.end(RunStatus::Cancelled, &cancelled.counts);
                return Ok(AgentRunOutcome::TurnEnded);
            }
        };
        // G9: inner guard notices are enqueued with the run's own context (as a background run does). The turn id is fresh: the run's turn id
        // is the parent's, and the notice dedupe key is (turn, hook, capability), so the parent's own notices would swallow them.
        let notices = std::mem::take(&mut outcome.notices);
        if !notices.is_empty() {
            let buffer = crate::turn::notice::NoticeBuffer::default();
            for n in notices {
                buffer.add_at(n, (0, 0));
            }
            let notice_ctx = TurnContext { turn_id: crate::TurnId(Uuid::new_v4().to_string()), ..inner_context_rooted(deps, &ctx, &adm, req.tree) };
            crate::turn::notice::enqueue_buffered(deps, &notice_ctx, &buffer).await;
        }
        // G8: the run's files are dropped, never delivered; the fixed line says how many.
        outcome.unforwarded += std::mem::take(&mut outcome.deliveries).len();
        settle_foreground(deps, &mut adm, &outcome, started).await;
        act.end(outcome.status, &outcome.counts);
        let mut block = result_block_with(adm.run_id, &adm.profile.name, &outcome, capability_not_forwarded_line);
        // G9: the preview is the report text (no header); no parent guard runs over it. It is written AFTER the finish, by design (cycle 1, D4:
        // `agent_run::finish` takes fixed core texts or '' only, and the guarded text goes through `store_result::set_preview`, which scans it), so a reader can see
        // the row `completed` with an empty preview for a moment, and a failed write below (logged) leaves it empty.
        let preview = super::guarded_preview_text(&block);
        if let Err(error) = crate::task::store_result::set_preview(deps.turn_control.output_rules(), &deps.pool, Some(super::RUN_AGENT_TOOL), ctx.principal.0, adm.run_id, None, &preview).await {
            tracing::warn!(?error, run = %adm.run_id, "could not store the preview of a capability-started subagent run");
        }
        let is_error = block.get("isError").and_then(Value::as_bool).unwrap_or(true);
        let content = match block.get_mut("content").map(std::mem::take) {
            Some(Value::Array(c)) => c,
            _ => Vec::new(),
        };
        let anchor = crate::export::anchor_of(&inner);
        Ok(AgentRunOutcome::Ok(AgentRunResult { run_id: adm.run_id, status: outcome.status, is_error, content, anchor }))
    }
}

#[async_trait::async_trait]
impl AgentLauncher for TurnAgentLauncher {
    async fn start(&self, request: AgentRunRequest) -> AgentRunOutcome {
        match self.start_inner(request).await {
            Ok(o) => o,
            Err(error) => {
                tracing::error!(?error, "a capability-started subagent run failed internally");
                AgentRunOutcome::Internal
            }
        }
    }

    async fn start_background(&self, request: BackgroundRunRequest) -> BackgroundRunOutcome {
        self.start_background_detached(request).await
    }
}

/// C7: nested `/mcp` calls of a user's live turn are decided through the turn's own approval gate.
#[async_trait::async_trait]
impl crate::gateway::GatewayApprover for TurnAgentLauncher {
    async fn prompt(&self, p: crate::gateway::NestedPrompt) -> crate::gateway::NestedVerdict {
        use crate::gateway::NestedVerdict;
        use crate::turn::{approval, failure, GateOutcome, PromptInput, RunApprovalMetric, TimeoutCap};
        let deps = &*self.deps;
        let subject = p.context.subject(&p.turn_id);
        let refused = |r: approval::Refusal| NestedVerdict::Refused { code: failure::from_approval_refusal(r).code(), text: r.text().to_string() };
        if p.canon.len() > deps.turn_control.approval_max_args_bytes() {
            let r = approval::Refusal::ArgsTooLarge;
            let via = approval::Surface::Channel.via(subject.channel_instance);
            if let Err(e) =
                kubeclaw_store::audit::insert_approval_audit(&deps.pool, subject.principal.0, &p.tool, r.reason(), Some(&p.turn_id), &via, None, None).await
            {
                tracing::error!(error = ?e, turn_id = %p.turn_id, tool = %p.tool, "recording an approval refusal failed");
            }
            return refused(r);
        }
        // C7 prompt-spam bound, before the per-turn lock and any prompt: a remembered decline of this exact call by this caller, and the
        // per-turn cap of prompts shown.
        let memory_key: crate::turn::live::NestedKey = (p.caller.clone(), p.tool.clone(), p.canon.clone());
        let early = |r: approval::Refusal| {
            let via = approval::Surface::Channel.via(subject.channel_instance);
            let (pool, principal, tool, turn_id) = (&deps.pool, subject.principal.0, &p.tool, &p.turn_id);
            async move {
                if let Err(e) = kubeclaw_store::audit::insert_approval_audit(pool, principal, tool, r.reason(), Some(turn_id), &via, None, None).await {
                    tracing::error!(error = ?e, turn_id = %turn_id, tool = %tool, "recording an approval refusal failed");
                }
                tracing::info!(turn_id = %turn_id, tool = %tool, reason = r.reason(), "tool approval refused");
                refused(r)
            }
        };
        use crate::turn::live::NestedAdmit;
        match deps.live_turns.nested_admit(&p.turn_id, &memory_key) {
            NestedAdmit::Declined => return early(approval::Refusal::Declined).await,
            NestedAdmit::TooMany => return early(approval::Refusal::TooManyApprovals).await,
            NestedAdmit::NotLive => return early(approval::Refusal::PromptFailed).await,
            NestedAdmit::Reserved => {}
        }
        // Per call and per caller: the key is the per-arguments one, and the decline memory is a fresh one that is neither read nor
        // written for the turn's own calls.
        let key = approval::ApprovalKey::live(false, &p.tool, &p.canon);
        let approvals = approval::TurnApprovals::default();
        let metric = RunApprovalMetric::new(None);
        let asked: Vec<(&str, Option<&str>)> = p.asked.iter().map(|(g, m)| (g.as_str(), m.as_deref())).collect();
        let trace = crate::turn::PromptTrace::default();
        // The slot reserved above goes back unless the prompt reached the user (also when this future is dropped while queued).
        let _slot = SlotGuard { live: &deps.live_turns, turn_id: &p.turn_id, trace: &trace };
        let input = PromptInput {
            name: &p.tool,
            canon: &p.canon,
            key: &key,
            source: approval::gateway_approval_source(&p.capability, &p.caller),
            reasons: p.reasons.clone(),
            asked: &asked,
            rewritten_by: p.rewritten_by.as_deref(),
            rationale: None,
            required: p.required.clone(),
            timeout_cap: Some(TimeoutCap { latest_end: p.latest_end, min_wait: NESTED_MIN_WAIT }),
            run: None,
            approvals: &approvals,
            metric: &metric,
            origin: Some(&p.caller),
            trace: Some(&trace),
        };
        match crate::turn::prompt_and_wait(deps, &subject, input).await {
            GateOutcome::Proceed => NestedVerdict::Proceed,
            GateOutcome::Refused(code, result) => {
                use approval::Refusal as R;
                let refusal = *trace.refusal.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if matches!(refusal, Some(R::Declined | R::Expired | R::OperatorDenied | R::DelegateDenied)) {
                    deps.live_turns.nested_record_decline(&p.turn_id, memory_key);
                }
                let text = result["content"][0]["text"].as_str().unwrap_or_default().to_string();
                NestedVerdict::Refused { code: code.code(), text }
            }
            // Only a background run parks; a nested prompt has no run.
            GateOutcome::Parked => refused(approval::Refusal::PromptFailed),
        }
    }
}

/// Gives a reserved nested-prompt slot back on drop unless the prompt was shown.
struct SlotGuard<'a> {
    live: &'a crate::turn::live::LiveTurns,
    turn_id: &'a str,
    trace: &'a crate::turn::PromptTrace,
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        if !self.trace.shown.load(std::sync::atomic::Ordering::SeqCst) {
            self.live.nested_release(self.turn_id);
        }
    }
}

/// C7-3: a nested prompt with less than this left of the token's life is refused `cannot_wait` without prompting.
pub const NESTED_MIN_WAIT: Duration = Duration::from_secs(15);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_is_bounded_by_the_token() {
        let now = 1_000_000;
        // A window under 10 s (after the 15 s margin) is Expired; exactly 10 s is allowed.
        assert!(token_window(now + 24, now).is_none());
        assert!(token_window(now + 10, now).is_none());
        assert!(token_window(now - 5, now).is_none(), "an expired token");
        assert_eq!(token_window(now + 25, now), Some(Duration::from_secs(10)));
        // Today's 125 s per-call token caps a 600 s profile at about 110 s.
        let window = token_window(now + 125, now).unwrap();
        assert_eq!(window, Duration::from_secs(110));
        assert_eq!(run_budget(600, window), Duration::from_secs(110));
        // A short profile timeout wins; the profile's own clamp applies (0 -> 1 s, 9999 -> 600 s).
        assert_eq!(run_budget(30, window), Duration::from_secs(30));
        assert_eq!(run_budget(0, window), Duration::from_secs(1));
        assert_eq!(run_budget(9999, Duration::from_secs(5000)), Duration::from_secs(600));
    }
}
