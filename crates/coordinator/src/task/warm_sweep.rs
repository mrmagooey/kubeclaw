//! The warm sandbox sweep (docs/specs/2026-11-26-v2-warm-sandboxes.md W6, W8, W13): every process runs it from the task tick, at most every
//! 30 s. It only moves rows towards `stopping` and deletes the pods and rows of `stopping` ones, so several processes running it at once
//! converge on the same state (every statement is conditional on the row's state).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::warm_sandbox as store;
use uuid::Uuid;

use crate::jobs::{WarmPhase, WarmPod};
use crate::turn::sandbox;
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(30);
/// A pod without a row is an orphan only after this long (its row is inserted before the pod, but a deleted row's pod may linger).
pub const ORPHAN_AGE: Duration = Duration::from_secs(120);
/// Scope rows (the generation counters) untouched for this long with no row are dropped.
pub const SCOPE_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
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
}

/// The task tick's entry: the sweep when this process is due, in its own `catch_unwind` and time budget.
pub async fn tick(deps: &Arc<TurnDeps>) {
    if !deps.background.warm_sweep_due(EVERY) {
        return;
    }
    let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(deps)))
        .catch_unwind()
        .await;
    match run {
        Ok(Ok(Ok(report))) if report == WarmSweepReport::default() => {}
        Ok(Ok(Ok(report))) => tracing::info!(?report, "warm sandbox sweep"),
        Ok(Ok(Err(e))) => tracing::error!(error = ?e, "the warm sandbox sweep failed"),
        Ok(Err(_)) => {
            tracing::warn!("the warm sandbox sweep ran out of time; it resumes on the next sweep")
        }
        Err(panic) => tracing::error!(
            panic = %crate::panic_message(&*panic),
            "PANIC in the warm sandbox sweep -- recovered; it resumes on the next sweep"
        ),
    }
}

fn note(report: &mut WarmSweepReport, stopped: Vec<store::Stopped>) {
    for s in stopped {
        report.stopped.push((s.sandbox, s.reason));
    }
}

/// One unguarded sweep (tests call it directly).
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<WarmSweepReport> {
    let pool = &deps.pool;
    let settings = deps.turn_control.sandbox_warm_settings();
    let mut report = WarmSweepReport::default();

    // Rows that stop for a reason of their own.
    note(&mut report, store::lapse_leases(pool).await?);
    if !deps.turn_control.sandbox_warm() {
        note(
            &mut report,
            store::stop_all_live(pool, "disabled", false).await?,
        );
    }
    note(
        &mut report,
        store::stop_idle_and_expired(pool, Duration::from_secs(settings.max_seconds)).await?,
    );
    note(&mut report, store::stop_disabled_principals(pool).await?);
    note(&mut report, store::stop_orphaned(pool).await?);

    // Pods are listed BEFORE the rows are read: a pod whose row is missing from the later read really has none (the row is inserted first).
    // A runner without warm operations (`KUBECLAW_JOB_RUNNER=none`, no RBAC component): no pod calls at all.
    let pods: Option<Vec<WarmPod>> = if deps.jobs.warm_available() {
        match deps.jobs.warm_pods().await {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = ?e, "listing the warm sandbox pods failed; pod checks are skipped this sweep");
                None
            }
        }
    } else {
        None
    };

    let live = store::live_rows(pool).await?;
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
            if !healthy && store::mark_stopping(pool, row.id, "failed").await? {
                report.stopped.push((row.sandbox.clone(), "failed".into()));
            }
        }
    }

    // W6 step 4: while any live `network: none` row exists, the deny policy must exist.
    let mut none_names = HashSet::new();
    let mut seen = HashSet::new();
    for row in live.iter().filter(|r| seen.insert(r.sandbox.clone())) {
        if let Some(m) = kubeclaw_store::sandbox::get(pool, &row.sandbox).await? {
            if m.network == "none" {
                none_names.insert(row.sandbox.clone());
            }
        }
    }
    if !none_names.is_empty() && !deps.jobs.sandbox_network_ready().await {
        note(
            &mut report,
            store::stop_all_live(pool, "network", true).await?,
        );
    }

    // Step 1: every `stopping` row loses its pod; the row goes once the pod is confirmed gone.
    let stopping = store::stopping_rows(pool).await?;
    if pods.is_some() {
        for row in &stopping {
            if let Err(e) = deps.jobs.warm_delete(&row.pod_name).await {
                tracing::warn!(warm = %row.id, pod = %row.pod_name, error = ?e, "deleting a stopping warm sandbox pod failed");
                continue;
            }
            match deps.jobs.warm_pod_exists(&row.pod_name).await {
                Ok(false) => {
                    if store::delete_row(pool, row.id).await? {
                        report.rows_deleted += 1;
                        sandbox::record_warm_stop(
                            &row.sandbox,
                            row.stop_reason.as_deref().unwrap_or("other"),
                        );
                    }
                }
                Ok(true) => {}
                Err(e) => {
                    tracing::warn!(warm = %row.id, error = ?e, "checking a warm sandbox pod failed")
                }
            }
        }
    }

    // Step 6: pods no row refers to, once old enough.
    if let Some(pods) = &pods {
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
                match deps.jobs.warm_delete(&pod.name).await {
                    Ok(()) => {
                        report.orphans_deleted += 1;
                        sandbox::record_warm_stop("unknown", "orphan");
                    }
                    Err(e) => {
                        tracing::warn!(pod = %pod.name, error = ?e, "deleting an orphan warm sandbox pod failed")
                    }
                }
            }
        }
    }

    store::drop_stale_scopes(pool, SCOPE_AGE).await?;
    sandbox::set_warm_active(store::live_rows(pool).await?.len() as u64);
    Ok(report)
}
