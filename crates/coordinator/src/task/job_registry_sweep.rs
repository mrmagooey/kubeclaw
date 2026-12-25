//! The leader's Job registry sweep: it ends the `egress_workload` row of every Job that is gone but whose row the end paths missed (a
//! crash between the Job and its row, a foreground call that returned before its guard existed, a row written before the registry
//! learned to end rows). A live row is ended when
//!
//! * it is older than the longest Job token lifetime ([`EXPIRED_AGE`]): no Job can outlive its token, so nothing needs the row, whatever
//!   the cluster says (this also retires every row that predates the registry columns);
//! * (a) its task is finished, cancelled, timed out or gone;
//! * (b) its Job is listed and finished or being deleted;
//! * (c) it is older than [`ORPHAN_AGE`] and no Job carries its id, but only when the Job list is complete.
//!
//! A row younger than [`LIVE_MIN_AGE`] is never judged (its Job may not exist yet), and a Job that is listed and active with a running
//! task is left alone. When the Job list cannot be read, or was cut short, rules (b) and (c) do nothing: a missing Job proves nothing
//! then. Leadership is verified before every write, and every write ends at most [`MAX_END_BATCH`] rows.

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::egress::{self, LiveRow, MAX_END_BATCH};
use uuid::Uuid;

use crate::jobs::{ToolJobList, ToolJobPhase};
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(30);
/// The whole sweep is bounded so a degraded API server or database cannot stall the tick.
pub const BUDGET: Duration = Duration::from_secs(25);
/// A row younger than this is never judged.
pub const LIVE_MIN_AGE: Duration = Duration::from_secs(60);
/// The floor of the age past which a row with no Job (and a complete Job list) is ended; see [`orphan_age`].
pub const ORPHAN_AGE: Duration = Duration::from_secs(600);
/// A row older than this is ended unconditionally: the longest Job token lifetime (seven days) plus its clock allowance.
pub const EXPIRED_AGE: Duration = Duration::from_secs(604_860);

/// How old a row must be before "no Job carries its id" ends it: [`ORPHAN_AGE`], or a minute past the configured background start bound
/// when that is longer, so a slow but legitimate start is never ended under its own feet.
pub fn orphan_age(start_seconds: u64) -> Duration {
    ORPHAN_AGE.max(Duration::from_secs(start_seconds.saturating_add(60)))
}

/// What one sweep ended, by rule.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Rows whose task was finished, cancelled, timed out or gone.
    pub ended_task: u64,
    /// Rows whose Job was finished or being deleted.
    pub ended_finished: u64,
    /// Rows with no Job at all, past [`ORPHAN_AGE`].
    pub ended_orphan: u64,
    /// Rows older than [`EXPIRED_AGE`].
    pub ended_expired: u64,
}

impl SweepReport {
    fn total(&self) -> u64 {
        self.ended_task + self.ended_finished + self.ended_orphan + self.ended_expired
    }
}

/// The task tick's entry: when this process is the leader and the sweep is due, it runs in its own bounded task (panics caught), so a
/// slow Kubernetes API never delays the tick. A follower returns before the timer is consumed, so it sweeps at once when promoted.
pub async fn tick(deps: &Arc<TurnDeps>) {
    if !deps.background.singletons().gate().is_leader()
        || !deps.background.job_registry_sweep_due(EVERY)
    {
        return;
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(&deps)))
            .catch_unwind()
            .await;
        match run {
            Ok(Ok(Ok(_))) => {}
            Ok(Ok(Err(e))) => tracing::error!(error = ?e, "the job registry sweep failed"),
            Ok(Err(_)) => tracing::warn!(
                "the job registry sweep ran out of time; it resumes on the next sweep"
            ),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in the job registry sweep -- recovered; it resumes on the next sweep"
            ),
        }
    });
}

/// One sweep (tests call it directly). Writes nothing unless this process is still the leader at the moment of each write.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<SweepReport> {
    let mut report = SweepReport::default();
    let result = sweep_rules(deps, &mut report).await;
    if report.total() > 0 {
        tracing::info!("the job registry sweep ended {} rows", report.total());
    }
    result.map(|()| report)
}

async fn sweep_rules(deps: &Arc<TurnDeps>, report: &mut SweepReport) -> anyhow::Result<()> {
    if !expire_old_rows(deps, report).await? {
        return Ok(());
    }
    let mut jobs = LazyJobs::default();
    let mut after = None;
    loop {
        let page =
            egress::live_rows_older_than(&deps.pool, LIVE_MIN_AGE, after, MAX_END_BATCH as i64)
                .await?;
        let Some(last) = page.last() else {
            return Ok(());
        };
        after = Some((last.created_at, last.job_id));
        if !judge_page(deps, &mut jobs, &page, report).await? {
            return Ok(());
        }
        if page.len() < MAX_END_BATCH {
            return Ok(());
        }
    }
}

/// Ends every live row older than [`EXPIRED_AGE`], a batch at a time. False when this process stopped being the leader.
async fn expire_old_rows(deps: &Arc<TurnDeps>, report: &mut SweepReport) -> anyhow::Result<bool> {
    loop {
        let page =
            egress::live_rows_older_than(&deps.pool, EXPIRED_AGE, None, MAX_END_BATCH as i64)
                .await?;
        let ids: Vec<Uuid> = page.iter().map(|r| r.job_id).collect();
        let Some(ended) = end_rows(deps, &ids).await? else {
            return Ok(false);
        };
        report.ended_expired += ended;
        if ended == 0 || page.len() < MAX_END_BATCH {
            return Ok(true);
        }
    }
}

/// The namespace's Job list, read at most once per sweep and only when a row needs it. `None` inside is a list that could not be read.
#[derive(Default)]
struct LazyJobs(Option<Option<ToolJobList>>);

impl LazyJobs {
    async fn get(&mut self, deps: &TurnDeps) -> Option<&ToolJobList> {
        if self.0.is_none() {
            self.0 = Some(match deps.jobs.tool_jobs().await {
                Ok(list) => Some(list),
                Err(e) => {
                    tracing::warn!(error = ?e, "the job registry sweep could not list the Jobs; it ends only rows of finished tasks");
                    None
                }
            });
        }
        self.0.as_ref().and_then(Option::as_ref)
    }
}

/// Applies rules (a) to (c) to one page of rows. False when this process stopped being the leader.
async fn judge_page(
    deps: &Arc<TurnDeps>,
    jobs: &mut LazyJobs,
    page: &[LiveRow],
    report: &mut SweepReport,
) -> anyhow::Result<bool> {
    let ids: Vec<Uuid> = page.iter().map(|r| r.job_id).collect();
    let by_task = egress::live_rows_of_ended_tasks(&deps.pool, &ids).await?;
    let Some(n) = end_rows(deps, &by_task).await? else {
        return Ok(false);
    };
    report.ended_task += n;
    let rest: Vec<&LiveRow> = page
        .iter()
        .filter(|r| !by_task.contains(&r.job_id))
        .collect();
    let Some(list) = (if rest.is_empty() {
        None
    } else {
        jobs.get(deps).await
    }) else {
        return Ok(true);
    };
    let (finished, orphan) = by_job_state(
        list,
        &rest,
        orphan_age(deps.background.config.start_seconds),
    );
    let Some(n) = end_rows(deps, &finished).await? else {
        return Ok(false);
    };
    report.ended_finished += n;
    let Some(n) = end_rows(deps, &orphan).await? else {
        return Ok(false);
    };
    report.ended_orphan += n;
    Ok(true)
}

/// The state of the Job carrying `id`. Should several listed Jobs carry it, an active one wins (the row is treated as live).
fn state_of(list: &ToolJobList, id: Uuid) -> Option<ToolJobPhase> {
    let mut found = None;
    for j in list.jobs.iter().filter(|j| j.job_id == id) {
        if j.state == ToolJobPhase::Active {
            return Some(ToolJobPhase::Active);
        }
        found = Some(j.state);
    }
    found
}

/// Rows whose Job is finished or being deleted (b), and rows past `orphan_after` that no Job carries (c). Neither for a list that
/// was cut short: it is not trusted for either. A row's age is the database's.
fn by_job_state(
    list: &ToolJobList,
    rows: &[&LiveRow],
    orphan_after: Duration,
) -> (Vec<Uuid>, Vec<Uuid>) {
    let (mut finished, mut orphan) = (Vec::new(), Vec::new());
    if !list.complete {
        return (finished, orphan);
    }
    for row in rows {
        match state_of(list, row.job_id) {
            Some(ToolJobPhase::Finished | ToolJobPhase::Deleting) => finished.push(row.job_id),
            Some(ToolJobPhase::Active) => {}
            None if row.age_secs > orphan_after.as_secs() => orphan.push(row.job_id),
            None => {}
        }
    }
    (finished, orphan)
}

/// Ends the rows, a statement per [`MAX_END_BATCH`] ids, after verifying leadership. `None` when this process is not the leader.
async fn end_rows(deps: &Arc<TurnDeps>, ids: &[Uuid]) -> anyhow::Result<Option<u64>> {
    let mut ended = 0;
    for chunk in ids.chunks(MAX_END_BATCH) {
        if !deps.background.singletons().gate().verify().await {
            return Ok(None);
        }
        ended += egress::end_jobs(&deps.pool, chunk).await?;
    }
    Ok(Some(ended))
}
