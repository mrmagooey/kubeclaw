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

/// A `tools/call` result plus the MCP `_meta` member it carried (G5b). `meta` is the whole `_meta` object,
/// unparsed: `task::meta` owns its meaning. `None` when the result had no `_meta`.
#[derive(Debug, Clone, PartialEq)]
pub struct CallOutcome {
    pub result: CallResult,
    pub meta: Option<serde_json::Value>,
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

    /// `call_tool` that also returns the result's `_meta`. Only the TURN LOOP's capability arm calls it
    /// (spec R2): hooks and the gateway's nested `/mcp` calls keep `call_tool`, which drops `_meta`, so
    /// neither can start a task. The default has no `_meta`.
    async fn call_tool_with_meta(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        arguments: serde_json::Value,
        delegation: Option<&str>,
    ) -> anyhow::Result<CallOutcome> {
        self.call_tool(endpoint, token, tool, arguments, delegation)
            .await
            .map(|result| CallOutcome { result, meta: None })
    }

    /// Tells a capability that a task it reported ended WITHOUT its completion (`cancelled` or `timed_out`),
    /// best effort (spec R19). The capability learns the rest from the 409 of a late completion. The default
    /// does nothing.
    async fn notify_task_ended(
        &self,
        endpoint: &str,
        token: &str,
        external_id: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        let _ = (endpoint, token, external_id, status);
        Ok(())
    }
}

/// One notification a fake capability received: `(endpoint, bearer token, external_id, status)`.
pub type TaskNotice = (String, String, String, String);

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    struct Plain;

    #[async_trait]
    impl CapabilityClient for Plain {
        async fn list_tools(&self, _endpoint: &str, _token: &str) -> anyhow::Result<Vec<McpTool>> {
            Ok(vec![])
        }
        async fn call_tool(
            &self,
            _endpoint: &str,
            _token: &str,
            _tool: &str,
            _arguments: serde_json::Value,
            _delegation: Option<&str>,
        ) -> anyhow::Result<CallResult> {
            Ok(CallResult {
                content: serde_json::json!([{"type": "text", "text": "plain"}]),
                is_error: false,
            })
        }
    }

    #[tokio::test]
    async fn the_default_call_tool_with_meta_returns_the_plain_result_and_no_meta() {
        let out = Plain
            .call_tool_with_meta("e", "t", "x", serde_json::json!({}), None)
            .await
            .unwrap();
        assert_eq!(out.result.content[0]["text"], "plain");
        assert_eq!(
            out.meta, None,
            "a client that never heard of _meta can never start a task"
        );
    }

    #[test]
    fn delegation_ttl_is_the_call_timeout_plus_five_seconds() {
        assert_eq!(CAPABILITY_CALL_TIMEOUT, Duration::from_secs(30));
        assert_eq!(delegation_ttl(), Duration::from_secs(35));
    }
}
