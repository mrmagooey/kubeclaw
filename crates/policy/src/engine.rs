use crate::{PermissionSet, ResourceRef, Verb};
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
}
