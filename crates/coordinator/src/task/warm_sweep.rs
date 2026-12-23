//! The warm sandbox sweep (docs/specs/2026-11-26-v2-warm-sandboxes.md W6, W8, W13): every process runs it from the task tick, at most every
//! 30 s. It only moves rows towards `stopping` and deletes the pods and rows of `stopping` ones, so several processes running it at once
//! converge on the same state (every statement is conditional on the row's state).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::warm_sandbox as store;
use uuid::Uuid;

use crate::jobs::{NetworkState, WarmPhase, WarmPod};
use crate::turn::sandbox;
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(30);
/// A pod without a row is an orphan only after this long (its row is inserted before the pod, but a deleted row's pod may linger).
pub const ORPHAN_AGE: Duration = Duration::from_secs(120);
/// Scope rows (the generation counters) untouched for this long with no row are dropped.
pub const SCOPE_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
/// A `ready`/`busy` row younger than this whose pod is not in the pod list is not failed: the list may predate the pod.
const YOUNG_ROW: Duration = Duration::from_secs(30);
/// The whole sweep is bounded so a degraded API server cannot stall the tick.
const BUDGET: Duration = Duration::from_secs(25);

/// What one sweep did, for tests and the log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct WarmSweepReport {
    /// Rows moved to `stopping` by this sweep, by reason.
    pub stopped: Vec<(String, String)>,
    /// Rows deleted (their pods are gone).
    pub rows_deleted: usize,
    /// Orphan pods deleted.
    pub orphans_deleted: usize,
    /// Live (non-stopping) rows after the sweep (the `kubeclaw_sandbox_warm_active` gauge; per process, whichever swept last).
    pub live: u64,
}

/// The task tick's entry: when this process is due, the sweep runs in its own task (bounded, panics caught), so a slow
/// Kubernetes API never delays the tick.
pub async fn tick(deps: &Arc<TurnDeps>) {
    // Leader duty (HA-D7): a follower returns before the timer is consumed, so it sweeps at once when it is promoted.
    if !deps.background.singletons().gate().is_leader() || !deps.background.warm_sweep_due(EVERY) {
        return;
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        // Leadership is verified right before the side effects.
        if !deps.background.singletons().gate().verify().await {
            return;
        }
        let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(&deps)))
            .catch_unwind()
            .await;
        match run {
            Ok(Ok(Ok(report)))
                if report.stopped.is_empty()
                    && report.rows_deleted == 0
                    && report.orphans_deleted == 0 => {}
            Ok(Ok(Ok(report))) => tracing::info!(?report, "warm sandbox sweep"),
            Ok(Ok(Err(e))) => tracing::error!(error = ?e, "the warm sandbox sweep failed"),
            Ok(Err(_)) => tracing::warn!(
                "the warm sandbox sweep ran out of time; it resumes on the next sweep"
            ),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in the warm sandbox sweep -- recovered; it resumes on the next sweep"
            ),
        }
    });
}

fn note(report: &mut WarmSweepReport, what: &str, stopped: anyhow::Result<Vec<store::Stopped>>) {
    match stopped {
        Ok(v) => report
            .stopped
            .extend(v.into_iter().map(|s| (s.sandbox, s.reason))),
        Err(e) => {
            tracing::warn!(step = what, error = ?e, "a warm sandbox sweep step failed; the rest continues")
        }
    }
}

/// Deletes the pod and then the row of every `stopping` row. Needs no pod list.
async fn reap_stopping(deps: &Arc<TurnDeps>, report: &mut WarmSweepReport) -> anyhow::Result<()> {
    for row in store::stopping_rows(&deps.pool).await? {
        if crate::turn::warm::reap(deps.jobs.as_ref(), &deps.pool, &row).await {
            report.rows_deleted += 1;
        }
    }
    Ok(())
}

/// The database-only steps of a task's end: its rows go `stopping` (`task_ended`) and its scope rows are dropped. They need no runner and
/// no switch, so they run before the early return; the pods are deleted (and the holds released) by the reap, which needs the runner.
async fn task_end_steps(pool: &sqlx::PgPool, report: &mut WarmSweepReport) {
    note(report, "task_ended", store::stop_task_ended(pool).await);
    drop_task_scopes(pool).await;
}

async fn drop_task_scopes(pool: &sqlx::PgPool) {
    match store::drop_task_scopes(pool).await {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = ?e, "dropping the scope rows of ended tasks failed; the rest continues")
        }
    }
}

/// One unguarded sweep (tests call it directly). Only the reads that decide what to do are fatal; every other step logs and continues.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<WarmSweepReport> {
    let pool = &deps.pool;
    let settings = deps.turn_control.sandbox_warm_settings();
    let mut report = WarmSweepReport::default();
    let k8s = crate::turn::warm::K8S_CALL;

    // Rows that stop for a reason of their own.
    note(&mut report, "lapse", store::lapse_leases(pool).await);
    task_end_steps(pool, &mut report).await;
    if !deps.turn_control.sandbox_warm() {
        note(
            &mut report,
            "disabled",
            store::stop_all_live(pool, "disabled", false).await,
        );
    }
    note(
        &mut report,
        "idle",
        store::stop_idle_and_expired(pool, Duration::from_secs(settings.max_seconds)).await,
    );
    note(
        &mut report,
        "principal",
        store::stop_disabled_principals(pool).await,
    );
    note(&mut report, "orphaned", store::stop_orphaned(pool).await);

    // A runner without warm operations (`KUBECLAW_JOB_RUNNER=none`, no RBAC component): no pod calls at all. This returns before the
    // `stopping` rows are reaped: there is no pod API to delete their pods with, so they stay (counting against the caps) until the
    // runner is available again.
    if !deps.jobs.warm_available() {
        store::drop_stale_scopes(pool, SCOPE_AGE).await.ok();
        report.live = store::live_rows(pool).await?.len() as u64;
        sandbox::set_warm_active(report.live);
        return Ok(report);
    }

    // Step 1 first: it needs no pod list.
    if let Err(e) = reap_stopping(deps, &mut report).await {
        tracing::warn!(error = ?e, "reaping the stopping warm sandboxes failed; the rest continues");
    }
    // The rows of an ended task are gone now, and with them what kept their scope rows.
    drop_task_scopes(pool).await;

    // Pods are listed BEFORE the rows are read: a pod whose row is missing from the later read really has none (the row is inserted first).
    let pods: Option<Vec<WarmPod>> = match tokio::time::timeout(k8s, deps.jobs.warm_pods()).await {
        Ok(Ok(p)) => Some(p),
        Ok(Err(e)) => {
            tracing::warn!(error = ?e, "listing the warm sandbox pods failed; pod checks are skipped this sweep");
            None
        }
        Err(_) => {
            tracing::warn!(
                "listing the warm sandbox pods timed out; pod checks are skipped this sweep"
            );
            None
        }
    };

    let live = store::live_rows(pool).await?;
    let mut newly_stopped = false;
    let mut live_count = live.len() as u64;
    if let Some(pods) = &pods {
        // A `ready` or `busy` row whose pod is gone or not running failed (`Unknown` is not a failure: the phase is not known yet).
        for row in live
            .iter()
            .filter(|r| r.state == "ready" || r.state == "busy")
        {
            let healthy = pods
                .iter()
                .find(|p| p.name == row.pod_name)
                .is_some_and(|p| {
                    !p.deleting && matches!(p.phase, WarmPhase::Running | WarmPhase::Unknown)
                });
            let in_list = pods.iter().any(|p| p.name == row.pod_name);
            let young = chrono::Utc::now()
                .signed_duration_since(row.created_at)
                .to_std()
                .is_ok_and(|age| age < YOUNG_ROW);
            // The pod list was read before the rows: a row created since then has a pod the list cannot show yet.
            if !healthy && !(young && !in_list) {
                match store::mark_stopping(pool, row.id, "failed").await {
                    Ok(true) => {
                        report.stopped.push((row.sandbox.clone(), "failed".into()));
                        live_count = live_count.saturating_sub(1);
                        newly_stopped = true;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!(warm = %row.id, error = ?e, "stopping a warm sandbox row failed")
                    }
                }
            }
        }
    }

    // W6 step 4: while any live `network: none` row exists, the deny policy must exist. A row whose manifest is gone counts as `none`
    // (its pod may have been started as one). Only a definitive "missing" stops them: a failed check (timeout, API error) changes
    // nothing here (per-call dispatch still fails closed on anything but `Ready`).
    match kubeclaw_store::sandbox::list(pool).await {
        Ok(manifests) => {
            let none_mode: HashSet<&str> = manifests
                .iter()
                .filter(|m| m.network == "none")
                .map(|m| m.name.as_str())
                .collect();
            let known: HashSet<&str> = manifests.iter().map(|m| m.name.as_str()).collect();
            let any_none = live.iter().any(|r| {
                none_mode.contains(r.sandbox.as_str()) || !known.contains(r.sandbox.as_str())
            });
            if any_none {
                match deps.jobs.sandbox_network_state().await {
                    NetworkState::Ready => {}
                    NetworkState::Unknown => {
                        tracing::warn!("the sandbox network policy could not be checked; the none-network warm sandboxes are left running this sweep")
                    }
                    NetworkState::Missing => {
                        match store::stop_all_live(pool, "network", true).await {
                            Ok(v) => {
                                newly_stopped |= !v.is_empty();
                                live_count = live_count.saturating_sub(v.len() as u64);
                                report
                                    .stopped
                                    .extend(v.into_iter().map(|s| (s.sandbox, s.reason)));
                            }
                            Err(e) => {
                                tracing::warn!(error = ?e, "stopping the none-network warm sandboxes failed")
                            }
                        }
                    }
                }
            }
        }
        Err(e) => tracing::warn!(error = ?e, "reading the sandboxes for the network check failed"),
    }

    // Rows this sweep just stopped lose their pods now rather than one sweep later.
    if newly_stopped {
        if let Err(e) = reap_stopping(deps, &mut report).await {
            tracing::warn!(error = ?e, "reaping the stopping warm sandboxes failed; the rest continues");
        }
    }

    // Step 6: pods no row refers to, once old enough.
    if let Some(pods) = &pods {
        match store::stopping_rows(pool).await {
            Ok(stopping) => {
                let known: HashSet<Uuid> = live
                    .iter()
                    .map(|r| r.id)
                    .chain(stopping.iter().map(|r| r.id))
                    .collect();
                let now = chrono::Utc::now();
                for pod in pods {
                    let orphan = pod.warm_id.is_none_or(|id| !known.contains(&id));
                    let old = now
                        .signed_duration_since(pod.created)
                        .to_std()
                        .is_ok_and(|age| age > ORPHAN_AGE);
                    if orphan && old && !pod.deleting {
                        match tokio::time::timeout(k8s, deps.jobs.warm_delete(&pod.name)).await {
                            Ok(Ok(())) => {
                                report.orphans_deleted += 1;
                                sandbox::record_warm_stop("unknown", "orphan");
                            }
                            Ok(Err(e)) => {
                                tracing::warn!(pod = %pod.name, error = ?e, "deleting an orphan warm sandbox pod failed")
                            }
                            Err(_) => {
                                tracing::warn!(pod = %pod.name, "deleting an orphan warm sandbox pod timed out")
                            }
                        }
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = ?e, "reading the stopping warm sandboxes failed; orphan pods are left this sweep")
            }
        }
    }

    if let Err(e) = store::drop_stale_scopes(pool, SCOPE_AGE).await {
        tracing::warn!(error = ?e, "dropping stale warm sandbox scopes failed");
    }
    report.live = live_count;
    sandbox::set_warm_active(live_count);
    Ok(report)
}
