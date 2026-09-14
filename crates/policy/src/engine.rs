use crate::{ResourceRef, Verb};
use kubeclaw_store::{ChannelInstanceId, PrincipalId};

/// A single authorization question: can `principal` `verb` `resource`,
/// optionally within the ceiling of `channel`?
pub struct AuthzRequest {
    pub principal: PrincipalId,
    pub verb: Verb,
    pub resource: ResourceRef,
    pub channel: Option<ChannelInstanceId>,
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
}
