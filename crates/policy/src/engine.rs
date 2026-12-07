use crate::{Grant, PermissionSet, ResourceRef, Verb};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};

/// A single authorization question: can `principal` `verb` `resource`,
/// optionally within the ceiling of `channel`?
pub struct AuthzRequest {
    pub principal: PrincipalId,
    pub verb: Verb,
    pub resource: ResourceRef,
    pub channel: Option<ChannelInstanceId>,
    /// The workload a nested call is made through (`capability:<n>` / `tool:<n>`);
    /// recorded on every audit row. None for every pre-gateway caller. Must
    /// come only from a verified delegation token's `via` claim, never from
    /// request input.
    pub via: Option<String>,
    /// The model's stated reason for a tool call (T2 of the tool-call rationale feature), recorded verbatim on the
    /// audit row this request writes. UNTRUSTED model text, sanitized by the caller: an engine must never let it
    /// influence the decision. Only the admit-time authorization of a model's tool call sets it; every other caller
    /// passes an explicit `None`.
    pub rationale: Option<String>,
    /// The subagent run this request is made inside (docs/specs/2026-11-21-v2-subagents.md Q20), recorded on the
    /// audit row as `agent_run_id`. LINEAGE ONLY: an engine must never let it influence the decision. `None` for
    /// every caller that is not a subagent run. Like `via`, it must be set only from the coordinator's own run context
    /// (the `TurnContext`'s run id), never from model or request input.
    pub agent_run: Option<uuid::Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// `reason` is human-readable and goes straight into the audit row and,
    /// eventually, into an error surfaced to the user or operator ("why
    /// couldn't Bob use the browser tool" — spec §4.3).
    Deny {
        reason: String,
    },
}

/// The pluggable seam (spec §4.3). `SqlPolicyEngine` is the only
/// implementation in Milestone 1; the trait exists so that OPA/Cedar or a
/// caching layer can be dropped in later without touching call sites.
///
/// `Send + Sync` supertraits (Task 10 fix): every other seam trait in the
/// coordinator (`JobRunner`, `LlmProvider`, `OutboundSink`, `BuiltinTool`)
/// already declares them, but this one didn't, and nothing caught it
/// because every existing caller only ever `.await`ed a turn directly
/// inside a `#[tokio::test]` future, never inside a `tokio::spawn`ed one.
/// Task 10 is the first to spawn a turn per inbound message
/// (`channel::mod::handle_inbound`), and `tokio::spawn` requires its
/// future to be `Send` -- which a `&dyn PolicyEngine` held across an
/// `.await` (`turn::tools::visible_tool_list`) cannot be without this.
/// Fixed once here, at the trait, rather than by re-annotating every
/// individual call site that happens to hold one across an await point.
/// Why a decision came out as it did: a stable code for operators and clients (`as_code`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Allowed,
    /// The principal is disabled, erased or unknown.
    UserInactive,
    /// The user (own and group grants) holds nothing that covers the request.
    NoGrant,
    /// The user holds a covering grant, the channel's own ceiling does not.
    CeilingDenied,
    /// The channel's ceiling would permit it, the unverified/attested cap removes it.
    CapDenied,
}

impl Outcome {
    pub fn as_code(self) -> &'static str {
        match self {
            Outcome::Allowed => "allowed",
            Outcome::UserInactive => "user_inactive",
            Outcome::NoGrant => "no_grant",
            Outcome::CeilingDenied => "ceiling_denied",
            Outcome::CapDenied => "cap_denied",
        }
    }
}

/// The ceiling's part in one decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CeilingEvaluation {
    /// Whether the request survives the intersection of the user's grants with the channel's (capped) ceiling.
    pub allowed: bool,
    /// The protected cap role applied to this channel, if its trust is not verified.
    pub cap_role: Option<String>,
}

/// A decision without its audit row: the one computation `authorize` records and a dry run reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evaluation {
    pub decision: Decision,
    pub outcome: Outcome,
    /// False for a disabled, erased or unknown principal.
    pub principal_active: bool,
    /// The user's own or group grant that covers the request, before any ceiling.
    pub matched: Option<Grant>,
    /// `None` when the request names no channel.
    pub ceiling: Option<CeilingEvaluation>,
}

/// A channel's ceiling as the engine composes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CeilingReport {
    /// Every permission of a role bound to the channel instance.
    pub raw: PermissionSet,
    /// What the engine intersects user grants with: `raw` narrowed by the trust cap.
    pub capped: PermissionSet,
    pub cap_role: Option<String>,
}

#[async_trait::async_trait]
pub trait PolicyEngine: Send + Sync {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision>;

    /// The principal's raw effective grants (own + every group it belongs
    /// to), with NO ceiling intersection -- `channel=None`'s meaning for
    /// `authorize`, exposed as its own call so the coordinator's
    /// administration guards (A9/A10) can feed both an actor's and a
    /// target's grants into `dominates` without going through a yes/no
    /// `authorize` decision for every single grant. This is a read used by
    /// guards, not an authorization decision: it writes no audit row.
    async fn effective_grants(&self, principal: PrincipalId) -> anyhow::Result<PermissionSet>;

    /// The decision `authorize` would take for `req`, with its reason, and NO audit row: a dry run. An engine that implements both shares
    /// the decision code between them (`SqlPolicyEngine::decide`). The default is a refusal to answer.
    async fn evaluate(&self, _req: &AuthzRequest) -> anyhow::Result<Evaluation> {
        anyhow::bail!("this policy engine has no dry run")
    }

    /// The channel instance's ceiling as `authorize` composes it. No audit row. The default is a refusal to answer.
    async fn channel_ceiling(
        &self,
        _channel: &kubeclaw_store::ChannelInstanceId,
    ) -> anyhow::Result<CeilingReport> {
        anyhow::bail!("this policy engine has no ceiling report")
    }
}

/// A view of an engine whose `authorize` is its dry run: the same decision, no audit row. Listing code that asks "would this be allowed"
/// for many resources at once (caller discovery) takes this, so a read-only GET writes no `authz_audit` row per resource.
pub struct DryRun<'a>(pub &'a dyn PolicyEngine);

#[async_trait::async_trait]
impl PolicyEngine for DryRun<'_> {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        Ok(self.0.evaluate(req).await?.decision)
    }
    async fn effective_grants(
        &self,
        principal: kubeclaw_store::PrincipalId,
    ) -> anyhow::Result<PermissionSet> {
        self.0.effective_grants(principal).await
    }
    async fn evaluate(&self, req: &AuthzRequest) -> anyhow::Result<Evaluation> {
        self.0.evaluate(req).await
    }
    async fn channel_ceiling(
        &self,
        channel: &kubeclaw_store::ChannelInstanceId,
    ) -> anyhow::Result<CeilingReport> {
        self.0.channel_ceiling(channel).await
    }
}
