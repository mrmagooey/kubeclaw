//! The managed volume sweep (docs/specs/2026-11-26-v2-managed-volumes.md V9-V11): every process runs it from the task tick, at most every
//! 60 s. Every statement is conditional on the row's state and every PVC delete is idempotent and guarded by name and label
//! (`JobRunner::volume_delete`), so several processes sweeping at once converge on the same state.
//!
//! Order: lapsed leases return to `ready` once no labelled pod remains, idle rows go `erasing`, the PVC of every `erasing` row is deleted
//! and the row dropped once the PVC is gone, and PVCs no row accounts for are deleted. The steps that need Kubernetes run only when the
//! runner may touch PVCs (`volume_available`); with `KUBECLAW_VOLUMES` off the sweep still runs, so erasing rows and orphans are cleaned up.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::volume as store;

use crate::turn::volume::{self, K8S_CALL};
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(60);
/// The whole sweep is bounded so a degraded API server cannot stall the tick.
const BUDGET: Duration = Duration::from_secs(50);
/// A PVC without a row is an orphan only after this long (its row is inserted before the PVC, but a listing may predate the row).
pub const ORPHAN_AGE: Duration = Duration::from_secs(10 * 60);

/// What one sweep did, for tests and the log.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VolumeSweepReport {
    /// Lapsed `busy` rows returned to `ready` (or, unprovisioned, to `erasing`).
    pub returned: usize,
    /// Rows moved to `erasing` for idleness.
    pub idled: usize,
    /// Rows dropped after their PVC was confirmed gone.
    pub rows_deleted: usize,
    /// PVC deletes that failed (the row stays `erasing`).
    pub delete_failures: usize,
    /// Orphan PVCs deleted.
    pub orphans_deleted: usize,
    /// Live (non-erasing) rows after the sweep (the `kubeclaw_volume_active` gauge; per process, whichever swept last).
    pub live: u64,
}

impl VolumeSweepReport {
    fn quiet(&self) -> bool {
        self.returned == 0
            && self.idled == 0
            && self.rows_deleted == 0
            && self.delete_failures == 0
            && self.orphans_deleted == 0
    }
}

/// The task tick's entry: when this process is due, the sweep runs in its own task (bounded, panics caught), so a slow Kubernetes API
/// never delays the tick.
pub async fn tick(deps: &Arc<TurnDeps>) {
    if !deps.background.volume_sweep_due(EVERY) {
        return;
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(&deps)))
            .catch_unwind()
            .await;
        match run {
            Ok(Ok(Ok(report))) if report.quiet() => {}
            Ok(Ok(Ok(report))) => tracing::info!(?report, "managed volume sweep"),
            Ok(Ok(Err(e))) => tracing::error!(error = ?e, "the managed volume sweep failed"),
            Ok(Err(_)) => tracing::warn!(
                "the managed volume sweep ran out of time; it resumes on the next sweep"
            ),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in the managed volume sweep -- recovered; it resumes on the next sweep"
            ),
        }
    });
}

/// Logs a failed step and carries on with the rest.
fn note<T>(what: &str, r: anyhow::Result<T>) -> Option<T> {
    match r {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(step = what, error = ?e, "a managed volume sweep step failed; the rest continues");
            None
        }
    }
}

/// One unguarded sweep (tests call it directly). Every step logs and continues; only the final read of the gauge is fatal.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<VolumeSweepReport> {
    let pool = &deps.pool;
    let jobs = deps.jobs.as_ref();
    let mut report = VolumeSweepReport::default();
    let k8s_ok = jobs.volume_available();

    // (a) A lapsed lease: the call died or its barrier timed out. The volume is free again once no labelled pod remains.
    if k8s_ok {
        if let Some(rows) = note("lapse", store::lapsed_busy(pool).await) {
            for row in rows {
                match tokio::time::timeout(K8S_CALL, jobs.pods_with_volume(row.id)).await {
                    Ok(Ok(0)) => {
                        if let Some(Some(state)) =
                            note("return", store::return_to_ready(pool, row.id).await)
                        {
                            tracing::info!(volume = %row.id, class = %row.class, state = %state, "a lapsed managed volume lease was recovered");
                            report.returned += 1;
                        }
                    }
                    Ok(Ok(n)) => {
                        tracing::info!(volume = %row.id, pods = n, "a lapsed managed volume still has pods; it stays busy")
                    }
                    Ok(Err(e)) => {
                        tracing::warn!(volume = %row.id, error = ?e, "counting a managed volume's pods failed; it stays busy")
                    }
                    Err(_) => {
                        tracing::warn!(volume = %row.id, "counting a managed volume's pods timed out; it stays busy")
                    }
                }
            }
        }
    }

    // (b) Idle.
    if let Some(rows) = note("idle", store::stop_idle(pool).await) {
        report.idled = rows.len();
    }

    // (c) Erasing rows: delete the PVC (the pvc-protection finalizer holds it while a pod still uses it), drop the row once it is gone.
    if k8s_ok {
        if let Some(rows) = note("erasing", store::erasing_rows(pool).await) {
            for row in rows {
                let deleted = match tokio::time::timeout(
                    K8S_CALL,
                    jobs.volume_delete(&row.pvc_name),
                )
                .await
                {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        tracing::warn!(volume = %row.id, pvc = %row.pvc_name, error = ?e, "deleting a managed volume PVC failed (retried by the next sweep)");
                        false
                    }
                    Err(_) => {
                        tracing::warn!(volume = %row.id, pvc = %row.pvc_name, "deleting a managed volume PVC timed out (retried by the next sweep)");
                        false
                    }
                };
                let gone = deleted
                    && match tokio::time::timeout(K8S_CALL, jobs.volume_exists(&row.pvc_name)).await
                    {
                        Ok(Ok(exists)) => !exists,
                        Ok(Err(e)) => {
                            tracing::warn!(volume = %row.id, error = ?e, "checking a managed volume PVC failed (retried by the next sweep)");
                            false
                        }
                        Err(_) => false,
                    };
                if gone {
                    if let Some(true) = note("drop", store::delete_row(pool, row.id).await) {
                        volume::record_deleted(
                            &row.class,
                            row.stop_reason.as_deref().unwrap_or("other"),
                        );
                        report.rows_deleted += 1;
                    }
                } else if !deleted {
                    volume::record_delete_failure(&row.class);
                    report.delete_failures += 1;
                }
            }
        }
    }

    // (d) Orphans. The PVCs are listed BEFORE the rows are read: a row is inserted before its PVC, so a PVC of the earlier listing whose
    // id is missing from the later read really has no row.
    if k8s_ok {
        let listed = match tokio::time::timeout(K8S_CALL, jobs.volumes()).await {
            Ok(Ok(v)) => Some(v),
            Ok(Err(e)) => {
                tracing::warn!(error = ?e, "listing the managed volume PVCs failed; the orphan check is skipped this sweep");
                None
            }
            Err(_) => {
                tracing::warn!("listing the managed volume PVCs timed out; the orphan check is skipped this sweep");
                None
            }
        };
        if let Some(pvcs) = listed {
            let ids: Option<HashSet<_>> =
                note("ids", store::all_ids(pool).await).map(|v| v.into_iter().collect());
            let claims: Option<HashSet<_>> =
                note("claims", store::class_claims(pool).await).map(|v| v.into_iter().collect());
            if let (Some(ids), Some(claims)) = (ids, claims) {
                let min_age = chrono::Duration::from_std(ORPHAN_AGE)
                    .unwrap_or_else(|_| chrono::Duration::minutes(10));
                for pvc in pvcs {
                    let Some(id) = pvc.volume_id else { continue };
                    if pvc.deleting
                        || pvc.owned
                        || ids.contains(&id)
                        || claims.contains(&pvc.name)
                        || !crate::jobs::is_managed_pvc_name(&pvc.name)
                        || chrono::Utc::now() - pvc.created < min_age
                    {
                        continue;
                    }
                    match tokio::time::timeout(K8S_CALL, jobs.volume_delete(&pvc.name)).await {
                        Ok(Ok(())) => {
                            volume::record_deleted("unknown", "orphan");
                            report.orphans_deleted += 1;
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(pvc = %pvc.name, error = ?e, "deleting an orphan managed volume PVC failed (retried by the next sweep)");
                            volume::record_delete_failure("unknown");
                            report.delete_failures += 1;
                        }
                        Err(_) => {
                            tracing::warn!(pvc = %pvc.name, "deleting an orphan managed volume PVC timed out (retried by the next sweep)")
                        }
                    }
                }
            }
        }
    }

    report.live = u64::try_from(store::count_live(pool).await?).unwrap_or(0);
    volume::set_active(report.live);
    Ok(report)
}
