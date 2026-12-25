//! The tool Jobs in the namespace, as the job registry sweep reads them: which ids exist and whether each is still running.

use super::*;
use crate::jobs::{ToolJobList, ToolJobPhase, ToolJobState};

/// The Jobs a tool call or a background task creates.
const TOOL_JOB_SELECTOR: &str = "kubeclaw.io/source in (foreground,background)";
/// One page; a longer list is reported incomplete rather than paged without bound.
const PAGE: u32 = 2000;

impl K8sJobRunner {
    /// `JobRunner::tool_jobs`. An API error is an `Err`; a list the server cut short is returned with `complete = false`.
    pub(super) async fn list_tool_jobs(&self) -> anyhow::Result<ToolJobList> {
        let api: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let params = ListParams::default().labels(TOOL_JOB_SELECTOR).limit(PAGE);
        let list = timeout(SANDBOX_GET_TIMEOUT, api.list(&params))
            .await
            .map_err(|_| {
                anyhow::anyhow!(
                    "listing tool jobs timed out after {}s",
                    SANDBOX_GET_TIMEOUT.as_secs()
                )
            })?
            .context("listing tool jobs")?;
        Ok(tool_job_list(
            &list.items,
            list.metadata
                .continue_
                .as_deref()
                .is_some_and(|c| !c.is_empty()),
        ))
    }
}

/// The list the sweep reads from Jobs as listed. A Job without a parsable id annotation is not ours to judge and is left out.
pub(super) fn tool_job_list(items: &[K8sJob], truncated: bool) -> ToolJobList {
    let jobs = items
        .iter()
        .filter_map(|j| {
            let id = j
                .spec
                .as_ref()?
                .template
                .metadata
                .as_ref()?
                .annotations
                .as_ref()?
                .get(JOB_ID_ANNOTATION)?;
            Some(ToolJobState {
                job_id: id.parse().ok()?,
                state: phase_of(j),
            })
        })
        .collect();
    ToolJobList {
        complete: !truncated,
        jobs,
    }
}

fn phase_of(job: &K8sJob) -> ToolJobPhase {
    let finished = job
        .status
        .as_ref()
        .and_then(|s| s.conditions.as_deref())
        .unwrap_or(&[])
        .iter()
        .any(|c| (c.type_ == "Complete" || c.type_ == "Failed") && c.status == "True");
    if job.metadata.deletion_timestamp.is_some() {
        ToolJobPhase::Deleting
    } else if finished {
        ToolJobPhase::Finished
    } else {
        ToolJobPhase::Active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn job(id: Option<&str>, conditions: serde_json::Value, deleting: bool) -> K8sJob {
        let mut v = json!({
            "metadata": {"name": "j"},
            "spec": {"template": {"metadata": {}, "spec": {"containers": []}}},
            "status": {"conditions": conditions},
        });
        if let Some(id) = id {
            v["spec"]["template"]["metadata"]["annotations"] = json!({"kubeclaw.io/job-id": id});
        }
        if deleting {
            v["metadata"]["deletionTimestamp"] = json!("2026-12-25T00:00:00Z");
        }
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn states_are_read_from_conditions_and_the_deletion_timestamp() {
        let id = |n: u128| uuid::Uuid::from_u128(n).to_string();
        let list = tool_job_list(
            &[
                job(Some(&id(1)), json!([]), false),
                job(
                    Some(&id(2)),
                    json!([{"type": "Complete", "status": "True"}]),
                    false,
                ),
                job(
                    Some(&id(3)),
                    json!([{"type": "Failed", "status": "True", "reason": "DeadlineExceeded"}]),
                    false,
                ),
                job(Some(&id(4)), json!([]), true),
                job(
                    Some(&id(5)),
                    json!([{"type": "Complete", "status": "False"}]),
                    false,
                ),
                job(None, json!([]), false),
                job(Some("not-a-uuid"), json!([]), false),
            ],
            false,
        );
        let phases: Vec<_> = list.jobs.iter().map(|j| j.state).collect();
        assert!(list.complete);
        assert_eq!(
            phases,
            vec![
                ToolJobPhase::Active,
                ToolJobPhase::Finished,
                ToolJobPhase::Finished,
                ToolJobPhase::Deleting,
                ToolJobPhase::Active
            ]
        );
    }

    #[test]
    fn a_truncated_list_is_incomplete() {
        assert!(!tool_job_list(&[], true).complete);
    }
}
