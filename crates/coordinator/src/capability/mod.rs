//! `CapabilityClient`: the seam between the turn loop and a long-running
//! MCP server that provides tools (and, later, hooks — Task 5) for a
//! conversation turn. Sibling to `LlmProvider` (`crates/coordinator/src/llm/mod.rs`)
//! and `JobRunner` (`crates/coordinator/src/jobs/mod.rs`): the coordinator
//! is a capability's only client and dials it directly, the same way it
//! dials the broker for an LLM completion or Kubernetes for a tool Job.
//!
//! One implementation ships here — `HttpMcpClient`, a minimal MCP
//! streamable-HTTP client (`mcp.rs`) — plus a scripted fake for tests that
//! must not depend on a live capability server (`fake.rs`).
//!
//! `McpTool.name` is deliberately the capability's OWN unqualified name.
//! Qualifying/namespacing tool names across multiple capabilities is a
//! later task's job (Task 4); nothing in this module ever prefixes one.

use async_trait::async_trait;

pub mod fake;
pub mod mcp;

pub use fake::FakeCapability;
pub use mcp::HttpMcpClient;

/// Request timeout for every capability (MCP) call. Moved here from the
/// coordinator binary so `delegation_ttl` and the HTTP client share ONE value.
pub const CAPABILITY_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// TTL of a delegation token minted for one capability/hook call
/// (spec §4.6): the call timeout + 5 s, so it outlives exactly the call.
pub fn delegation_ttl() -> std::time::Duration {
    CAPABILITY_CALL_TIMEOUT + std::time::Duration::from_secs(5)
}

/// One tool a capability exposes via `tools/list`, forwarded unchanged —
/// same shape as `llm::ToolDef`, but kept as a separate type rather than
/// reused: `ToolDef` is Anthropic's wire vocabulary, this is MCP's, and
/// Task 4 is the place those two get reconciled (with qualification), not
/// this trait.
#[derive(Debug, Clone, PartialEq)]
pub struct McpTool {
    /// The capability's OWN name, unqualified — never prefixed or
    /// namespaced here.
    pub name: String,
    pub description: String,
    pub input_schema: serde_json::Value,
}

/// The result of one `tools/call`. `content` is passed through unchanged —
/// MCP content blocks (text, image, resource, ...) are exactly what has to
/// go back to the model, so typing them here would only be a lossy round
/// trip through a second representation, the same reasoning `llm::Message`
/// uses for its own `content: serde_json::Value`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallResult {
    pub content: serde_json::Value,
    pub is_error: bool,
}

#[async_trait]
pub trait CapabilityClient: Send + Sync {
    /// `initialize` then `tools/list`. Called once per turn per capability.
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>>;

    /// `tools/call` with the capability's own unqualified tool name.
    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallResult>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn delegation_ttl_is_the_call_timeout_plus_five_seconds() {
        assert_eq!(CAPABILITY_CALL_TIMEOUT, Duration::from_secs(30));
        assert_eq!(delegation_ttl(), Duration::from_secs(35));
    }
}
