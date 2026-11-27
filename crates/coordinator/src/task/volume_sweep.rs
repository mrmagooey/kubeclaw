//! The managed volume sweep (docs/specs/2026-11-26-v2-managed-volumes.md V9-V11): every process runs it from the task tick, at most every
//! 60 s. Every statement is conditional on the row's state and every PVC delete is idempotent and guarded by name and label
//! (`JobRunner::volume_delete`), so several processes sweeping at once converge on the same state.
//!
//! Order: lapsed leases return to `ready` once no labelled pod remains, idle rows go `erasing`, the PVC of every `erasing` row is deleted
//! and the row dropped once the PVC is gone, and PVCs no row accounts for are deleted. The steps that need Kubernetes run only when the
//! runner may touch PVCs (`volume_available`); with `KUBECLAW_VOLUMES` off the sweep still runs, so erasing rows and orphans are cleaned up.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::volume as store;
use uuid::Uuid;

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

/// Kubernetes calls of one step that run at once. There is no per-step row cap: a cap would let rows that never converge (a PVC that
/// cannot be deleted) starve the rest; every row is visited, eight at a time, and the step's own timeout bounds the sweep.
const CONCURRENCY: usize = 8;
/// One step's own bound (three Kubernetes steps fit the whole budget).
const STEP_BUDGET: Duration = Duration::from_secs(15);
/// A lapsed volume that still has pods this many sweeps in a row is reported (once) at warn level.
const STUCK_AFTER: u32 = 10;

/// Consecutive sweeps (of this process) that found a lapsed volume's pods still present.
static STUCK: Mutex<BTreeMap<Uuid, u32>> = Mutex::new(BTreeMap::new());

/// Runs one step under its own bound; a step that is cut off is logged by name and the rest of the sweep carries on.
async fn bounded<F: std::future::Future<Output = ()>>(name: &str, fut: F) {
    if tokio::time::timeout(STEP_BUDGET, fut).await.is_err() {
        tracing::warn!(step = name, "a managed volume sweep step ran out of time and was cut off; it resumes on the next sweep");
    }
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

/// One unguarded sweep (tests call it directly). Every step logs and continues, each bounded by its own timeout and row cap, and the
/// per-row Kubernetes work of a step runs a few rows at a time.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<VolumeSweepReport> {
    use futures::StreamExt;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    let pool = &deps.pool;
    let jobs = deps.jobs.as_ref();
    let k8s_ok = jobs.volume_available();
    let (returned, rows_deleted, delete_failures, orphans_deleted) = (
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    );
    let (returned, rows_deleted, delete_failures, orphans_deleted) =
        (&returned, &rows_deleted, &delete_failures, &orphans_deleted);

    // The gauge first: a slow or cut-off step must not leave it stale.
    let live = u64::try_from(store::count_live(pool).await?).unwrap_or(0);
    volume::set_active(live);

    // (a) A lapsed lease: the call died or its barrier timed out. The volume is free again once no labelled pod remains.
    if k8s_ok {
        bounded("lapse", async {
            let Some(rows) = note("lapse", store::lapsed_busy(pool).await) else { return };
            let seen: HashSet<Uuid> = rows.iter().map(|r| r.id).collect();
            STUCK.lock().unwrap_or_else(|p| p.into_inner()).retain(|id, _| seen.contains(id));
            futures::stream::iter(rows.into_iter())
                .for_each_concurrent(CONCURRENCY, |row| async move {
                    match tokio::time::timeout(K8S_CALL, jobs.pods_with_volume(row.id)).await {
                        Ok(Ok(0)) => {
                            STUCK.lock().unwrap_or_else(|p| p.into_inner()).remove(&row.id);
                            if let Some(Some(state)) = note("return", store::return_to_ready(pool, row.id).await) {
                                tracing::info!(volume = %row.id, class = %row.class, state = %state, "a lapsed managed volume lease was recovered");
                                returned.fetch_add(1, SeqCst);
                            }
                        }
                        Ok(Ok(n)) => {
                            let sweeps = {
                                let mut m = STUCK.lock().unwrap_or_else(|p| p.into_inner());
                                let c = m.entry(row.id).or_insert(0);
                                *c += 1;
                                *c
                            };
                            if sweeps == STUCK_AFTER {
                                tracing::warn!(volume = %row.id, class = %row.class, pods = n, sweeps, "a lapsed managed volume has had pods for many sweeps in a row; it stays busy");
                            } else {
                                tracing::debug!(volume = %row.id, pods = n, "a lapsed managed volume still has pods; it stays busy");
                            }
                        }
                        Ok(Err(e)) => tracing::warn!(volume = %row.id, error = ?e, "counting a managed volume's pods failed; it stays busy"),
                        Err(_) => tracing::warn!(volume = %row.id, "counting a managed volume's pods timed out; it stays busy"),
                    }
                })
                .await;
        })
        .await;
    }

    // (b) Idle.
    let idled = note("idle", store::stop_idle(pool).await).map_or(0, |rows| rows.len());

    // (c) Erasing rows: delete the PVC (the pvc-protection finalizer holds it while a pod still uses it), drop the row once it is gone.
    if k8s_ok {
        bounded("erasing", async {
            let Some(rows) = note("erasing", store::erasing_rows(pool).await) else { return };
            futures::stream::iter(rows.into_iter())
                .for_each_concurrent(CONCURRENCY, |row| async move {
                    let deleted = match tokio::time::timeout(K8S_CALL, jobs.volume_delete(&row.pvc_name)).await {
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
                        && match tokio::time::timeout(K8S_CALL, jobs.volume_exists(&row.pvc_name)).await {
                            Ok(Ok(exists)) => !exists,
                            Ok(Err(e)) => {
                                tracing::warn!(volume = %row.id, error = ?e, "checking a managed volume PVC failed (retried by the next sweep)");
                                false
                            }
                            Err(_) => false,
                        };
                    if gone {
                        if let Some(true) = note("drop", store::delete_row(pool, row.id).await) {
                            volume::record_deleted(&row.class, row.stop_reason.as_deref().unwrap_or("other"));
                            rows_deleted.fetch_add(1, SeqCst);
                        }
                    } else if !deleted {
                        volume::record_delete_failure(&row.class);
                        delete_failures.fetch_add(1, SeqCst);
                    }
                })
                .await;
        })
        .await;
    }

    // (d) Orphans. The PVCs are listed BEFORE the rows are read: a row is inserted before its PVC, so a PVC of the earlier listing whose
    // id is missing from the later read really has no row.
    if k8s_ok {
        bounded("orphans", async {
            let listed = match tokio::time::timeout(K8S_CALL, jobs.volumes()).await {
                Ok(Ok(v)) => v,
                Ok(Err(e)) => {
                    tracing::warn!(error = ?e, "listing the managed volume PVCs failed; the orphan check is skipped this sweep");
                    return;
                }
                Err(_) => {
                    tracing::warn!("listing the managed volume PVCs timed out; the orphan check is skipped this sweep");
                    return;
                }
            };
            let ids: Option<HashSet<_>> = note("ids", store::all_ids(pool).await).map(|v| v.into_iter().collect());
            let claims: Option<HashSet<_>> = note("claims", store::class_claims(pool).await).map(|v| v.into_iter().collect());
            let (Some(ids), Some(claims)) = (ids, claims) else { return };
            let min_age = chrono::Duration::from_std(ORPHAN_AGE).unwrap_or_else(|_| chrono::Duration::minutes(10));
            let candidates: Vec<_> = listed
                .into_iter()
                .filter(|pvc| {
                    // The name must be the one the id derives (a label naming another volume is not ours), and nothing may account for it.
                    pvc.volume_id.is_some_and(|id| {
                        !pvc.deleting
                            && !pvc.owned
                            && !ids.contains(&id)
                            && !claims.contains(&pvc.name)
                            && pvc.name == crate::jobs::volume_pvc_name(id)
                            && chrono::Utc::now() - pvc.created >= min_age
                    })
                })
                .collect();
            futures::stream::iter(candidates)
                .for_each_concurrent(CONCURRENCY, |pvc| async move {
                    // Counted only when the PVC was there to delete (a concurrent sweep may have removed it).
                    match tokio::time::timeout(K8S_CALL, jobs.volume_exists(&pvc.name)).await {
                        Ok(Ok(true)) => {}
                        Ok(Ok(false)) => return,
                        Ok(Err(e)) => {
                            tracing::warn!(pvc = %pvc.name, error = ?e, "checking an orphan managed volume PVC failed (retried by the next sweep)");
                            return;
                        }
                        Err(_) => return,
                    }
                    match tokio::time::timeout(K8S_CALL, jobs.volume_delete(&pvc.name)).await {
                        Ok(Ok(())) => {
                            volume::record_deleted("unknown", "orphan");
                            orphans_deleted.fetch_add(1, SeqCst);
                        }
                        Ok(Err(e)) => {
                            tracing::warn!(pvc = %pvc.name, error = ?e, "deleting an orphan managed volume PVC failed (retried by the next sweep)");
                            volume::record_delete_failure("unknown");
                            delete_failures.fetch_add(1, SeqCst);
                        }
                        Err(_) => {
                            tracing::warn!(pvc = %pvc.name, "deleting an orphan managed volume PVC timed out (retried by the next sweep)");
                            volume::record_delete_failure("unknown");
                            delete_failures.fetch_add(1, SeqCst);
                        }
                    }
                })
                .await;
        })
        .await;
    }

    // The gauge again, best effort: the steps above moved rows.
    let live = match store::count_live(pool).await {
        Ok(n) => u64::try_from(n).unwrap_or(0),
        Err(e) => {
            tracing::warn!(error = ?e, "counting the live managed volumes failed");
            live
        }
    };
    volume::set_active(live);
    Ok(VolumeSweepReport {
        returned: returned.load(SeqCst),
        idled,
        rows_deleted: rows_deleted.load(SeqCst),
        delete_failures: delete_failures.load(SeqCst),
        orphans_deleted: orphans_deleted.load(SeqCst),
        live,
    })
}
