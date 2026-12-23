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
    /// Rows of ended tasks moved to `erasing` (their PVCs are deleted by the erasing step).
    pub task_ended: usize,
    /// Holds of a missing warm row cleared by the backstop.
    pub holds_cleared: usize,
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
            && self.task_ended == 0
            && self.holds_cleared == 0
            && self.rows_deleted == 0
            && self.delete_failures == 0
            && self.orphans_deleted == 0
    }
}

/// The task tick's entry: when this process is due, the sweep runs in its own task (bounded, panics caught), so a slow Kubernetes API
/// never delays the tick.
pub async fn tick(deps: &Arc<TurnDeps>) {
    // Leader duty (HA-D7): a follower returns before the timer is consumed, so it sweeps at once when it is promoted.
    if !deps.background.singletons().gate().is_leader() || !deps.background.volume_sweep_due(EVERY)
    {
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

/// The orphan predicate (spec 9.2), shared by sweep step (d), `GET /admin/volume-orphans` and the release guard: the PVCs are listed
/// BEFORE the rows are read (a row is inserted before its PVC, so a PVC of the earlier listing whose id is missing from the later read
/// really has no row), then filtered: it has a volume id, is not deleting, not owned, no row has that id, no deployment class claims its
/// name, its name is the one the id derives (a label naming another volume is not ours) and it is at least `ORPHAN_AGE` old.
/// Oldest first. A listing error or timeout is an error (callers must not treat it as "no orphans").
pub(crate) async fn orphans(
    pool: &sqlx::PgPool,
    jobs: &dyn crate::jobs::JobRunner,
) -> anyhow::Result<Vec<crate::jobs::ManagedPvc>> {
    let listed = tokio::time::timeout(K8S_CALL, jobs.volumes())
        .await
        .map_err(|_| anyhow::anyhow!("listing the managed volume PVCs timed out"))??;
    let ids: HashSet<_> = store::all_ids(pool).await?.into_iter().collect();
    let claims: HashSet<_> = store::class_claims(pool).await?.into_iter().collect();
    let min_age =
        chrono::Duration::from_std(ORPHAN_AGE).unwrap_or_else(|_| chrono::Duration::minutes(10));
    let now = chrono::Utc::now();
    let mut found: Vec<_> = listed
        .into_iter()
        .filter(|pvc| {
            pvc.volume_id.is_some_and(|id| {
                !pvc.deleting
                    && !pvc.owned
                    && !ids.contains(&id)
                    && !claims.contains(&pvc.name)
                    && pvc.name == crate::jobs::volume_pvc_name(id)
                    && now - pvc.created >= min_age
            })
        })
        .collect();
    found.sort_by(|a, b| a.created.cmp(&b.created).then_with(|| a.name.cmp(&b.name)));
    Ok(found)
}

/// When this process last logged that the sweep is held (the log is at most every 10 minutes).
static HELD_LOGGED: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const HELD_LOG_EVERY: Duration = Duration::from_secs(10 * 60);

fn warn_held() {
    let mut last = HELD_LOGGED.lock().unwrap_or_else(|p| p.into_inner());
    if last.is_some_and(|t| t.elapsed() < HELD_LOG_EVERY) {
        return;
    }
    *last = Some(std::time::Instant::now());
    tracing::warn!("orphan PVC deletion is held after a restore; list candidates with 'kubeclaw-admin volume orphans list'");
}

/// Task-end step (database only, no Kubernetes): `ready` volumes of ended tasks, past their class's retention, go `erasing`. A volume
/// created after an earlier pass (a start that raced the task end) is caught by the next one. Recorded by a log line per row; the
/// metric is counted when the PVC is gone, and no `authz_audit` row is written (a sweep makes no authorization decision).
async fn task_ended(pool: &sqlx::PgPool) -> usize {
    let Some(rows) = note("task_ended", store::stop_task_ended(pool).await) else {
        return 0;
    };
    for row in &rows {
        tracing::info!(volume = %row.id, class = %row.class, reason = "task_ended", "the volume of an ended task is being erased");
    }
    rows.len()
}

/// The hold backstop: a hold whose warm row no longer exists is cleared once no pod mounts the volume (two checks at least a second
/// apart). Needs Kubernetes. Returns how many holds were cleared.
async fn clear_orphan_holds(pool: &sqlx::PgPool, jobs: &dyn crate::jobs::JobRunner) -> usize {
    let Some(held) = note("holds", store::orphan_holds(pool).await) else {
        return 0;
    };
    let mut cleared = 0;
    for row in held {
        if !volume::volumes_clear(jobs, &[row.id]).await {
            continue;
        }
        if let Some(true) = note("clear_hold", store::clear_orphan_hold(pool, row.id).await) {
            tracing::info!(volume = %row.id, class = %row.class, "a managed volume hold without a warm sandbox row was cleared");
            cleared += 1;
        }
    }
    cleared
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
    let mut holds_cleared = 0;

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

    // (a2) The hold backstop (needs Kubernetes: it counts pods).
    if k8s_ok {
        bounded("holds", async {
            holds_cleared = clear_orphan_holds(pool, jobs).await
        })
        .await;
    }

    // (b) Idle.
    let idled = note("idle", store::stop_idle(pool).await).map_or(0, |rows| rows.len());

    // (b2) Ended tasks: database only, so it runs with `KUBECLAW_VOLUMES` off and without a runner.
    let task_ended = task_ended(pool).await;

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

    // (d) Orphans, unless held after a restore (spec 9.3). A hold read that fails counts as held: the step fails closed. The hold is
    // read and the gauge set whether or not this process may touch PVCs (errata E10): a process without Kubernetes access still
    // reports an active hold, never a reset to 0.
    let held = match store::restore_hold(pool).await {
        Ok(None) => false,
        Ok(Some(_)) => true,
        Err(e) => {
            tracing::warn!(error = ?e, "reading the restore hold failed; orphan PVC deletion is held this sweep");
            true
        }
    };
    volume::set_orphan_sweep_held(held);
    if held {
        warn_held();
    }
    if k8s_ok && !held {
        bounded("orphans", async {
            let candidates = match orphans(pool, jobs).await {
                Ok(v) => v,
                Err(e) => {
                    tracing::warn!(error = ?e, "the orphan managed volume check failed; it is skipped this sweep");
                    return;
                }
            };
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
        task_ended,
        holds_cleared,
        rows_deleted: rows_deleted.load(SeqCst),
        delete_failures: delete_failures.load(SeqCst),
        orphans_deleted: orphans_deleted.load(SeqCst),
        live,
    })
}
