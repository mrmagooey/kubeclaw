//! A trait-level fake `CapabilityClient`, the same role `FakeLlm` plays for
//! `LlmProvider` and `FakeJobRunner` plays for `JobRunner`: integration
//! tests for the turn loop (Task 4 onward) script a capability's tools and
//! results through this rather than a live MCP server.

use super::{CallResult, CapabilityClient, McpTool};
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Mutex;

pub struct FakeCapability {
    tools: Vec<McpTool>,
    results: HashMap<String, CallResult>,
    unreachable: bool,
    /// Every (endpoint, token, tool) this fake was called with, so tests
    /// can assert WHICH token was presented — that is how Task 3's identity
    /// assertions are checked without a real capability. `tool` is empty
    /// for a `list_tools` call, since it names no single tool.
    pub calls: Mutex<Vec<(String, String, String)>>,
}

impl FakeCapability {
    pub fn new(tools: Vec<McpTool>, results: HashMap<String, CallResult>) -> Self {
        FakeCapability {
            tools,
            results,
            unreachable: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    /// A capability that fails every call — the fake's analogue of a
    /// capability server that's down, unreachable, or never dialed
    /// successfully. Every `CapabilityClient` method returns `Err`.
    pub fn unreachable() -> Self {
        FakeCapability {
            tools: Vec::new(),
            results: HashMap::new(),
            unreachable: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn record(&self, endpoint: &str, token: &str, tool: &str) {
        self.calls
            .lock()
            .expect("FakeCapability calls mutex poisoned")
            .push((endpoint.to_string(), token.to_string(), tool.to_string()));
    }
}

#[async_trait]
impl CapabilityClient for FakeCapability {
    async fn list_tools(&self, endpoint: &str, token: &str) -> anyhow::Result<Vec<McpTool>> {
        self.record(endpoint, token, "");
        if self.unreachable {
            anyhow::bail!("FakeCapability: endpoint {endpoint} is unreachable");
        }
        Ok(self.tools.clone())
    }

    async fn call_tool(
        &self,
        endpoint: &str,
        token: &str,
        tool: &str,
        _arguments: serde_json::Value,
    ) -> anyhow::Result<CallResult> {
        self.record(endpoint, token, tool);
        if self.unreachable {
            anyhow::bail!("FakeCapability: endpoint {endpoint} is unreachable");
        }
        self.results
            .get(tool)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("FakeCapability: no canned result for tool '{tool}'"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> McpTool {
        McpTool {
            name: name.to_string(),
            description: "a fake tool".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    #[tokio::test]
    async fn lists_the_scripted_tools_unchanged() {
        let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
        let tools = fake.list_tools("http://cap", "tok").await.unwrap();
        assert_eq!(tools, vec![tool("search")]);
    }

    #[tokio::test]
    async fn calls_the_canned_result_for_a_known_tool() {
        let mut results = HashMap::new();
        results.insert(
            "search".to_string(),
            CallResult {
                content: serde_json::json!([{"type": "text", "text": "found it"}]),
                is_error: false,
            },
        );
        let fake = FakeCapability::new(vec![tool("search")], results);
        let out = fake
            .call_tool("http://cap", "tok", "search", serde_json::json!({"q": "x"}))
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content[0]["text"], "found it");
    }

    #[tokio::test]
    async fn an_uncanned_tool_is_a_loud_error_not_a_default_success() {
        let fake = FakeCapability::new(vec![], HashMap::new());
        let err = fake
            .call_tool("http://cap", "tok", "missing", serde_json::json!({}))
            .await
            .expect_err("no canned result should be a hard error, not a silent Ok");
        assert!(err.to_string().contains("missing"));
    }

    #[tokio::test]
    async fn unreachable_fails_every_method() {
        let fake = FakeCapability::unreachable();
        assert!(fake.list_tools("http://cap", "tok").await.is_err());
        assert!(fake
            .call_tool("http://cap", "tok", "anything", serde_json::json!({}))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn records_the_endpoint_and_token_presented_on_each_call() {
        // Positive control for Task 3's identity assertions: this test
        // proves `calls` actually captures what was presented, not just
        // that the fake was invoked at all.
        let fake = FakeCapability::new(vec![tool("search")], HashMap::new());
        let _ = fake.list_tools("http://cap-1", "tok-a").await;
        let _ = fake
            .call_tool("http://cap-1", "tok-b", "search", serde_json::json!({}))
            .await;
        let calls = fake.calls.lock().unwrap();
        assert_eq!(
            *calls,
            vec![
                (
                    "http://cap-1".to_string(),
                    "tok-a".to_string(),
                    "".to_string()
                ),
                (
                    "http://cap-1".to_string(),
                    "tok-b".to_string(),
                    "search".to_string()
                ),
            ]
        );
    }
}
