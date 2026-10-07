//! A `JobRunner` fake for integration tests (`tests/turn_loop.rs`, a later
//! task) that must not depend on a live cluster. Results are canned by
//! tool name, chosen up front by the test author, so a test can force any
//! of `JobResult`'s three shapes — including `Timeout`, which is otherwise
//! only reachable by actually waiting out a real deadline.

use super::{JobResult, JobRunner, ToolInvocation, ToolManifestRow, WorkspaceAttachment};
use async_trait::async_trait;
use kubeclaw_store::PrincipalId;
use std::collections::HashMap;
use std::sync::Mutex;

pub struct FakeJobRunner {
    canned: HashMap<String, JobResult>,
    /// (tool name, attachments) recorded on EVERY call, whether or not
    /// a canned result exists for it -- integration tests (Task 3)
    /// assert against this to prove the turn loop passed the right
    /// bytes through, with no live cluster.
    received: Mutex<Vec<(String, Vec<WorkspaceAttachment>)>>,
    /// (tool name, delegation) recorded on every call.
    delegations: Mutex<Vec<(String, Option<String>)>>,
    /// (tool name, identity) recorded on every call.
    identities: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeJobRunner {
    pub fn new(canned: HashMap<String, JobResult>) -> Self {
        FakeJobRunner {
            canned,
            received: Mutex::new(Vec::new()),
            delegations: Mutex::new(Vec::new()),
            identities: Mutex::new(Vec::new()),
        }
    }

    /// The delegation tokens this runner was handed for `tool_name`, in
    /// call order.
    pub fn delegations_for(&self, tool_name: &str) -> Vec<Option<String>> {
        self.delegations
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, d)| d.clone())
            .collect()
    }

    /// The identity tokens this runner was handed for `tool_name`, in call order.
    pub fn identities_for(&self, tool_name: &str) -> Vec<Option<String>> {
        self.identities
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, i)| i.clone())
            .collect()
    }

    /// Every `(tool_name, attachments)` this runner has observed via
    /// `run()`, in call order.
    pub fn received(&self) -> Vec<(String, Vec<WorkspaceAttachment>)> {
        self.received.lock().unwrap().clone()
    }

    /// Convenience filter: just the attachment lists this runner saw
    /// for calls to `tool_name`, in call order.
    pub fn received_for(&self, tool_name: &str) -> Vec<Vec<WorkspaceAttachment>> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool_name)
            .map(|(_, atts)| atts.clone())
            .collect()
    }
}

#[async_trait]
impl JobRunner for FakeJobRunner {
    async fn run(
        &self,
        tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        attachments: &[WorkspaceAttachment],
        delegation: Option<&str>,
        identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        self.identities
            .lock()
            .unwrap()
            .push((tool.name.clone(), identity.map(str::to_string)));
        self.delegations
            .lock()
            .unwrap()
            .push((tool.name.clone(), delegation.map(str::to_string)));
        self.received
            .lock()
            .unwrap()
            .push((tool.name.clone(), attachments.to_vec()));
        self.canned.get(&tool.name).cloned().ok_or_else(|| {
            anyhow::anyhow!("FakeJobRunner: no canned result for tool '{}'", tool.name)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{JobResult, ToolInvocation, ToolManifestRow};
    use kubeclaw_store::PrincipalId;
    use std::collections::HashMap;

    fn tool(name: &str) -> ToolManifestRow {
        ToolManifestRow {
            uses: Default::default(),
            name: name.to_string(),
            image: "example.com/x@sha256:2222222222222222222222222222222222222222222222222222222222222222".to_string(),
            description: "test".to_string(),
            args_json_schema: serde_json::json!({}),
            credentials: vec![],
            resources: serde_json::json!({}),
            timeout_seconds: 10,
            needs_workspace: false,
            identity_claims: None,
            background_deadline_seconds: None,
        }
    }

    fn invocation(name: &str) -> ToolInvocation {
        ToolInvocation {
            tool: name.to_string(),
            arguments: serde_json::json!({}),
            turn_id: "turn-1".to_string(),
            workspace: "/workspace".to_string(),
        }
    }

    #[tokio::test]
    async fn returns_the_canned_result_for_a_known_tool_name() {
        let mut canned = HashMap::new();
        canned.insert(
            "web_search".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let result = runner
            .run(
                &tool("web_search"),
                &invocation("web_search"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            result,
            JobResult::Ok(serde_json::json!({"content": [], "isError": false}))
        );
    }

    #[tokio::test]
    async fn an_uncanned_tool_name_is_a_loud_error_not_a_default_success() {
        let runner = FakeJobRunner::new(HashMap::new());
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let err = runner
            .run(
                &tool("unmapped"),
                &invocation("unmapped"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .expect_err("no canned result should be a hard error, not a silent Ok");
        assert!(err.to_string().contains("unmapped"));
    }

    #[tokio::test]
    async fn timeout_and_error_are_distinct_even_when_error_carries_exit_code_zero() {
        // The regression this pins: M1 once collapsed "never started" and
        // "ran and failed" into the same observable state. A canned
        // `Timeout` and a canned `Error { exit_code: 0, .. }` must not
        // compare equal, and callers matching on the result must be able to
        // tell them apart.
        let mut canned = HashMap::new();
        canned.insert("slow".to_string(), JobResult::Timeout);
        canned.insert(
            "broken".to_string(),
            JobResult::Error {
                exit_code: 0,
                stderr_tail: String::new(),
            },
        );
        let runner = FakeJobRunner::new(canned);
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let slow = runner
            .run(
                &tool("slow"),
                &invocation("slow"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        let broken = runner
            .run(
                &tool("broken"),
                &invocation("broken"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_ne!(slow, broken);
        assert!(matches!(slow, JobResult::Timeout));
        assert!(matches!(broken, JobResult::Error { exit_code: 0, .. }));
    }

    #[test]
    fn job_runner_trait_object_is_send_and_sync() {
        // The concurrency model (Task 4's "Interfaces" note, architecture
        // spec §7.1) depends on `run()`'s future never pinning a thread and
        // being safely awaited from wherever the turn loop fans out
        // parallel tool calls — both require the trait object itself to be
        // `Send + Sync`. A compile failure here is the check; there's
        // nothing to run at runtime.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<std::sync::Arc<dyn JobRunner>>();
    }

    #[tokio::test]
    async fn records_the_attachments_it_was_given_even_when_empty() {
        let runner = FakeJobRunner::new(HashMap::from([(
            "web_search".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        )]));
        let principal = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(
                &tool("web_search"),
                &invocation("web_search"),
                &principal,
                &[],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.received_for("web_search"), vec![Vec::new()]);
    }

    #[tokio::test]
    async fn records_non_empty_attachments_exactly() {
        let runner = FakeJobRunner::new(HashMap::from([(
            "workspace_tool".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        )]));
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let atts = vec![WorkspaceAttachment {
            sha256: "abc".to_string(),
            mime: "image/png".to_string(),
            bytes: vec![1, 2, 3],
        }];
        runner
            .run(
                &tool("workspace_tool"),
                &invocation("workspace_tool"),
                &principal,
                &atts,
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(runner.received_for("workspace_tool"), vec![atts]);
    }

    #[tokio::test]
    async fn records_the_delegation_per_call() {
        let mut canned = HashMap::new();
        canned.insert(
            "t".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let p = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], Some("dtok"), None)
            .await
            .unwrap();
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, None)
            .await
            .unwrap();
        assert_eq!(
            runner.delegations_for("t"),
            vec![Some("dtok".to_string()), None]
        );
    }

    #[tokio::test]
    async fn records_the_identity_per_call() {
        let mut canned = HashMap::new();
        canned.insert(
            "t".to_string(),
            JobResult::Ok(serde_json::json!({"content": [], "isError": false})),
        );
        let runner = FakeJobRunner::new(canned);
        let p = PrincipalId(uuid::Uuid::new_v4());
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, Some("itok"))
            .await
            .unwrap();
        runner
            .run(&tool("t"), &invocation("t"), &p, &[], None, None)
            .await
            .unwrap();
        assert_eq!(
            runner.identities_for("t"),
            vec![Some("itok".to_string()), None]
        );
    }
}
