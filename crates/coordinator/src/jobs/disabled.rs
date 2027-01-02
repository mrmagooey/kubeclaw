//! The `KUBECLAW_JOB_RUNNER=none` runner: there is no cluster to run a tool Job in, so every tool call is refused.
//! The refusal is a `JobResult::Error`, not an `Err`, so it reaches the model as a tool error and the turn goes on.

use super::{
    JobResult, JobRunner, ServiceGrant, ToolInvocation, ToolManifestRow, WorkspaceAttachment,
};
use async_trait::async_trait;
use kubeclaw_store::PrincipalId;

pub const TOOL_EXECUTION_DISABLED: &str = "tool execution is disabled: KUBECLAW_JOB_RUNNER=none";

pub struct DisabledJobRunner;

fn refusal() -> JobResult {
    JobResult::Error {
        exit_code: -1,
        stderr_tail: TOOL_EXECUTION_DISABLED.to_string(),
    }
}

#[async_trait]
impl JobRunner for DisabledJobRunner {
    /// `Unbound` for every row, as before declared profile requirements existed: this runner holds no profiles, so the trait
    /// default would read a declaring tool as `Missing` and refuse it with a false "no egress profile binds it", even when the
    /// operator's file binds it. Every call reaches the "tool execution is disabled" answer instead. A `network: profile` sandbox
    /// stays refused at admission by its `Unbound` arm, exactly as before.
    fn egress_gate(&self, _tool: &ToolManifestRow) -> crate::egress::EgressGate {
        crate::egress::EgressGate::Unbound
    }

    async fn run(
        &self,
        _tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
    ) -> anyhow::Result<JobResult> {
        Ok(refusal())
    }

    async fn run_with_services(
        &self,
        _tool: &ToolManifestRow,
        _inv: &ToolInvocation,
        _principal: &PrincipalId,
        _attachments: &[WorkspaceAttachment],
        _delegation: Option<&str>,
        _identity: Option<&str>,
        _services: &ServiceGrant,
    ) -> anyhow::Result<JobResult> {
        Ok(refusal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_run_is_a_tool_error_naming_the_setting_never_a_turn_error() {
        let tool: ToolManifestRow = serde_json::from_value(serde_json::json!({
            "name": "t", "image": "i", "description": "d", "args_json_schema": {},
            "credentials": [], "resources": {}, "timeout_seconds": 5, "needs_workspace": false
        }))
        .unwrap();
        let inv = ToolInvocation {
            exec_spec: None,
            mounts: Vec::new(),
            job_id: None,
            tool: "t".into(),
            arguments: serde_json::json!({}),
            turn_id: "turn".into(),
            workspace: "/w".into(),
            scope: kubeclaw_broker::ScopeClaim::Unscoped,
            egress_admitted: None,
        };
        let principal = PrincipalId(uuid::Uuid::new_v4());
        let r = DisabledJobRunner
            .run(&tool, &inv, &principal, &[], None, None)
            .await
            .unwrap();
        let JobResult::Error { stderr_tail, .. } = r else {
            panic!("expected a tool error")
        };
        assert!(stderr_tail.contains("KUBECLAW_JOB_RUNNER=none"));
        // Drift test (typed tool failures 4.3): the runner's REAL result is classified `tool_unavailable`.
        let real = DisabledJobRunner.run(&tool, &inv, &principal, &[], None, None).await.unwrap();
        assert_eq!(
            crate::turn::failure::from_job_result(&real),
            Some(crate::turn::failure::FailureCode::ToolUnavailable)
        );
        let r = DisabledJobRunner
            .run_with_services(
                &tool,
                &inv,
                &principal,
                &[],
                None,
                None,
                &ServiceGrant::default(),
            )
            .await
            .unwrap();
        assert!(matches!(r, JobResult::Error { .. }));
    }

    /// With no cluster, a tool that declares `network: "profile"` is not refused for a missing binding (this runner holds no
    /// profiles, so that would be false); its call gets the disabled answer like any other.
    #[tokio::test]
    async fn a_declaring_tool_is_not_read_as_missing_a_binding() {
        let mut tool: ToolManifestRow = serde_json::from_value(serde_json::json!({
            "name": "t", "image": "i", "description": "d", "args_json_schema": {},
            "credentials": [], "resources": {}, "timeout_seconds": 5, "needs_workspace": false
        }))
        .unwrap();
        tool.network = Some(kubeclaw_store::registry::ToolNetwork::Profile);
        assert_eq!(DisabledJobRunner.egress_gate(&tool), crate::egress::EgressGate::Unbound);
        assert_eq!(
            crate::jobs::FakeJobRunner::new(Default::default()).egress_gate(&tool),
            crate::egress::EgressGate::Missing,
            "control: a runner that holds (no) profiles reads it as missing"
        );
    }
}
