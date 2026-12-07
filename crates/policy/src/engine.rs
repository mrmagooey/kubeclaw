use crate::context::DecisionContext;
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
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[
        Self::Allowed,
        Self::UserInactive,
        Self::NoGrant,
        Self::CeilingDenied,
        Self::CapDenied,
    ];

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
    /// the decision code between them (`SqlPolicyEngine::decide`). The default is the typed [`Unsupported`] error.
    async fn evaluate(&self, _req: &AuthzRequest) -> anyhow::Result<Evaluation> {
        Err(Unsupported("this policy engine has no dry run").into())
    }

    /// The channel instance's ceiling as `authorize` composes it. No audit row. The default is a refusal to answer.
    async fn channel_ceiling(
        &self,
        _channel: &kubeclaw_store::ChannelInstanceId,
    ) -> anyhow::Result<CeilingReport> {
        Err(Unsupported("this policy engine has no ceiling report").into())
    }

    /// Everything the decisions of one principal on one channel need, loaded once, so a caller that asks about many resources evaluates
    /// each in memory ([`DecisionContext::evaluate`]) with the engine's own matching. No audit row. The default is the typed
    /// [`Unsupported`] error.
    async fn decision_context(
        &self,
        _principal: PrincipalId,
        _channel: Option<&kubeclaw_store::ChannelInstanceId>,
    ) -> anyhow::Result<DecisionContext> {
        Err(Unsupported("this policy engine has no batched dry run").into())
    }

    /// Whether `authorize` writes an audit row for every decision. True for a real engine; false only for the [`DryRun`] view, which
    /// must never gate an action (see [`require_auditing`]).
    fn audits(&self) -> bool {
        true
    }
}

/// An engine that cannot answer a dry-run question (`evaluate`, `channel_ceiling`, `decision_context`). The operator routes map it to
/// `501 not_supported`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Whether `error` is an [`Unsupported`] refusal.
pub fn is_unsupported(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unsupported>().is_some()
}

/// The guard at every entry point that performs an effect on the strength of a decision (a run or tool-call start, a turn's tool
/// authorization, the admin access check): the engine there must audit. A [`DryRun`] passed by mistake is refused, never obeyed.
pub fn require_auditing(policy: &dyn PolicyEngine) -> anyhow::Result<()> {
    anyhow::ensure!(
        policy.audits(),
        "internal error: a non-auditing policy engine was used where an action is authorized"
    );
    Ok(())
}

/// A view of an engine whose `authorize` is its dry run: the same decision, no audit row. Listing code that asks "would this be allowed"
/// for many resources at once (caller discovery) takes this, so a read-only GET writes no `authz_audit` row per resource.
///
/// It reports `audits() == false`: the real entry points that perform effects refuse it ([`require_auditing`]), and a source-scan test
/// keeps its construction to `turn/agent/discovery.rs`.
///
/// [`DryRun::preloaded`] loads the principal's grants and the channel's ceiling ONCE; a request for that principal and channel is then
/// answered in memory by [`DecisionContext::evaluate`] (the code `decide` itself runs), so a listing of N resources costs a constant
/// number of queries. A request for another principal or channel is answered by the wrapped engine's own dry run.
pub struct DryRun<'a> {
    inner: &'a dyn PolicyEngine,
    loaded: Option<Loaded>,
}

struct Loaded {
    principal: PrincipalId,
    channel: Option<ChannelInstanceId>,
    context: DecisionContext,
}

impl<'a> DryRun<'a> {
    /// A dry run that asks the wrapped engine for every request.
    pub fn new(inner: &'a dyn PolicyEngine) -> Self {
        Self {
            inner,
            loaded: None,
        }
    }

    /// A dry run with `principal`'s decision inputs on `channel` loaded once. An engine without batching ([`Unsupported`]) is asked per
    /// request instead.
    pub async fn preloaded(
        inner: &'a dyn PolicyEngine,
        principal: PrincipalId,
        channel: Option<ChannelInstanceId>,
    ) -> anyhow::Result<Self> {
        let loaded = match inner.decision_context(principal, channel.as_ref()).await {
            Ok(context) => Some(Loaded {
                principal,
                channel,
                context,
            }),
            Err(e) if is_unsupported(&e) => None,
            Err(e) => return Err(e),
        };
        Ok(Self { inner, loaded })
    }
}

#[async_trait::async_trait]
impl PolicyEngine for DryRun<'_> {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        Ok(self.evaluate(req).await?.decision)
    }
    async fn effective_grants(&self, principal: PrincipalId) -> anyhow::Result<PermissionSet> {
        self.inner.effective_grants(principal).await
    }
    async fn evaluate(&self, req: &AuthzRequest) -> anyhow::Result<Evaluation> {
        match &self.loaded {
            Some(l) if l.principal == req.principal && l.channel == req.channel => {
                Ok(l.context.evaluate(req.verb, &req.resource.0))
            }
            _ => self.inner.evaluate(req).await,
        }
    }
    async fn channel_ceiling(&self, channel: &ChannelInstanceId) -> anyhow::Result<CeilingReport> {
        self.inner.channel_ceiling(channel).await
    }
    async fn decision_context(
        &self,
        principal: PrincipalId,
        channel: Option<&ChannelInstanceId>,
    ) -> anyhow::Result<DecisionContext> {
        self.inner.decision_context(principal, channel).await
    }
    fn audits(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod all_lists_outcome {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Outcome::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Outcome) -> usize {
        match v {
            Outcome::Allowed => 0,
            Outcome::UserInactive => 1,
            Outcome::NoGrant => 2,
            Outcome::CeilingDenied => 3,
            Outcome::CapDenied => 4,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Outcome::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..5).collect::<Vec<_>>());
    }
}
