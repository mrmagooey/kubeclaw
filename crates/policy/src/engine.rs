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
#[async_trait::async_trait]
pub trait PolicyEngine {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision>;
}
