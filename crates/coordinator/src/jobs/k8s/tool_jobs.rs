//! The tool Jobs in the namespace, as the job registry sweep reads them: which ids exist and whether each is still running.

use super::*;
use crate::jobs::{ToolJobList, ToolJobPhase, ToolJobState};

/// The Jobs a tool call or a background task creates.
const TOOL_JOB_SELECTOR: &str = "kubeclaw.io/source in (foreground,background)";
/// Jobs per page.
const PAGE: u32 = 2000;
/// Pages read at most; a longer list is reported incomplete rather than paged without bound.
const MAX_PAGES: usize = 10;

impl K8sJobRunner {
    /// `JobRunner::tool_jobs`. Follows the continue token for up to [`MAX_PAGES`] pages; any page error is an `Err`, and a list still
    /// cut short after the last page is returned with `complete = false`.
    pub(super) async fn list_tool_jobs(&self) -> anyhow::Result<ToolJobList> {
        let api: Api<K8sJob> = Api::namespaced(self.client.clone(), &self.namespace);
        let (items, truncated) = collect_pages(MAX_PAGES, |token| {
            let api = api.clone();
            async move {
                let mut params = ListParams::default().labels(TOOL_JOB_SELECTOR).limit(PAGE);
                if let Some(t) = &token {
                    params = params.continue_token(t);
                }
                let list = timeout(SANDBOX_GET_TIMEOUT, api.list(&params))
                    .await
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "listing tool jobs timed out after {}s",
                            SANDBOX_GET_TIMEOUT.as_secs()
                        )
                    })?
                    .context("listing tool jobs")?;
                let next = list.metadata.continue_.filter(|c| !c.is_empty());
                Ok((list.items, next))
            }
        })
        .await?;
        Ok(tool_job_list(&items, truncated))
    }
}

/// Fetches pages from `fetch(continue token)` until a page has no token or `max_pages` were read; the flag is true when a token was
/// still outstanding after the last page.
async fn collect_pages<T, F, Fut>(max_pages: usize, mut fetch: F) -> anyhow::Result<(Vec<T>, bool)>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<(Vec<T>, Option<String>)>>,
{
    let mut all = Vec::new();
    let mut token = None;
    for _ in 0..max_pages {
        let (items, next) = fetch(token.take()).await?;
        all.extend(items);
        if next.is_none() {
            return Ok((all, false));
        }
        token = next;
    }
    Ok((all, true))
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

    #[tokio::test]
    async fn pages_follow_the_continue_token_and_stop_at_the_bound() {
        let fetch = |pages: usize| {
            move |t: Option<String>| async move {
                let n: usize = t.map_or(0, |t| t.parse().unwrap());
                Ok::<_, anyhow::Error>((vec![n], (n + 1 < pages).then(|| (n + 1).to_string())))
            }
        };
        assert_eq!(
            collect_pages(10, fetch(3)).await.unwrap(),
            (vec![0, 1, 2], false)
        );
        assert!(!collect_pages(10, fetch(10)).await.unwrap().1);
        let (items, cut) = collect_pages(10, fetch(11)).await.unwrap();
        assert_eq!((items.len(), cut), (10, true));
        let failing = |t: Option<String>| async move {
            if t.is_some() {
                anyhow::bail!("page 2 failed")
            } else {
                Ok((vec![0], Some("1".to_string())))
            }
        };
        assert!(
            collect_pages(10, failing).await.is_err(),
            "a page error is an error, not a short list"
        );
    }

    #[test]
    fn a_truncated_list_is_incomplete() {
        assert!(!tool_job_list(&[], true).complete);
    }
}
