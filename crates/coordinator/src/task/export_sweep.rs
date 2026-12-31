//! The leader's run file export sweep (docs/specs/2026-12-30-v2-run-file-export.md 8.9): it finishes every row the move pipeline, an
//! erase or retention left behind. Database steps come first and need no bucket:
//!
//! 1. expire: `ready` rows whose anchor ended more than the retention ago go to `erasing`;
//!
//! then, only when the bucket answered its last probe:
//!
//! 2. reclaim: `uploading` rows older than [`RECLAIM_AGE`] (longer than any move a call can make): abort the multipart upload when one
//!    is recorded, delete the object (a single put the server applied, or a completed upload whose commit was lost), delete the row;
//! 3. delete: up to [`DELETE_BATCH`] `erasing` rows: abort any recorded upload, delete the object (a missing object is success), delete
//!    the row.
//!
//! A failed bucket call keeps the row for the next pass and counts a failure: a row is never dropped while its object may exist. Rows
//! are read in bounded batches and no database lock is held across a bucket call. Deleting the row releases its cap accounting (the
//! caps are sums over the rows).

use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_store::run_export::{self, ExportRow};

use crate::export::{metrics, Exports};
use crate::turn::TurnDeps;

/// A process sweeps at most this often.
pub const EVERY: Duration = Duration::from_secs(60);
/// `uploading` rows older than this are reclaimed.
pub const RECLAIM_AGE: Duration = Duration::from_secs(15 * 60);
/// `erasing` rows deleted per pass (and `uploading` rows reclaimed per pass).
pub const DELETE_BATCH: i64 = 100;
/// The whole pass is bounded so a bucket that hangs cannot stall the task tick.
pub const BUDGET: Duration = Duration::from_secs(55);
/// One row's bucket calls are bounded too.
const ROW_BUDGET: Duration = Duration::from_secs(10);
/// A pass gives up on the bucket after this many failed rows in a row (it is down; the next pass retries).
const GIVE_UP_AFTER: u32 = 5;
/// Rows moved to `erasing` per expire statement, and the most statements per pass.
const EXPIRE_BATCH: i64 = 500;
const EXPIRE_ROUNDS: usize = 20;

/// What one pass did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExportSweepReport {
    /// `ready` rows moved to `erasing`.
    pub expired: u64,
    /// Stale `uploading` rows finished.
    pub reclaimed: u64,
    /// `erasing` rows finished.
    pub deleted: u64,
    /// Rows left for the next pass because a bucket call or the database failed.
    pub failures: u64,
}

/// The task tick's entry: when this process is the leader and the sweep is due, it runs in its own bounded task (panics caught), so a
/// slow bucket never delays the tick. A follower returns before the timer is consumed, so it sweeps at once when promoted.
pub async fn tick(deps: &Arc<TurnDeps>) {
    if deps.turn_control.exports().is_none() {
        return;
    }
    if !deps.background.singletons().gate().is_leader() {
        // The gauges are the leader's: a replica that lost leadership must not keep exporting its last values.
        metrics::set_stored(0, 0);
        metrics::set_backed_off(0);
        return;
    }
    if !deps.background.export_sweep_due(EVERY) {
        return;
    }
    let deps = deps.clone();
    tokio::spawn(async move {
        let run = std::panic::AssertUnwindSafe(tokio::time::timeout(BUDGET, sweep_once(&deps)))
            .catch_unwind()
            .await;
        match run {
            Ok(Ok(Ok(r))) if r == ExportSweepReport::default() => {}
            Ok(Ok(Ok(r))) => tracing::info!(report = ?r, "export sweep"),
            Ok(Ok(Err(e))) => {
                // `sweep_once` has counted the failed pass.
                tracing::error!(error = ?e, "the export sweep failed");
            }
            Ok(Err(_)) => {
                metrics::record_sweep_failure();
                tracing::warn!("the export sweep ran out of time; it resumes on the next pass");
            }
            Err(panic) => {
                metrics::record_sweep_failure();
                tracing::error!(
                    panic = %crate::panic_message(&*panic),
                    "PANIC in the export sweep -- recovered; it resumes on the next pass"
                );
            }
        }
    });
}

/// One pass (tests call it directly). Does nothing unless this process is the leader at the moment it starts and before each bucket step.
pub async fn sweep_once(deps: &Arc<TurnDeps>) -> anyhow::Result<ExportSweepReport> {
    let mut report = ExportSweepReport::default();
    let Some(exports) = deps.turn_control.exports().cloned() else {
        return Ok(report);
    };
    let gate = deps.background.singletons().gate();
    if !gate.verify().await {
        return Ok(report);
    }
    let result = run_steps(deps, &exports, &mut report).await;
    if report.failures > 0 || result.is_err() {
        metrics::record_sweep_failure();
    }
    result.map(|()| report)
}

async fn run_steps(
    deps: &Arc<TurnDeps>,
    exports: &Exports,
    report: &mut ExportSweepReport,
) -> anyhow::Result<()> {
    let retain = exports.config.retain;
    for _ in 0..EXPIRE_ROUNDS {
        let n = run_export::expire(&deps.pool, retain, EXPIRE_BATCH).await?;
        report.expired += n;
        if n < EXPIRE_BATCH as u64 {
            break;
        }
    }
    if exports.available() && deps.background.singletons().gate().verify().await {
        let stale = run_export::stale_uploading(&deps.pool, RECLAIM_AGE, DELETE_BATCH).await?;
        let (done, failed) = finish_rows(deps, exports, stale, "uploading").await;
        report.reclaimed += done;
        report.failures += failed;
    }
    if exports.available() && deps.background.singletons().gate().verify().await {
        let erasing = run_export::erasing(&deps.pool, DELETE_BATCH).await?;
        let (done, failed) = finish_rows(deps, exports, erasing, "erasing").await;
        report.deleted += done;
        report.failures += failed;
    }
    let (bytes, objects) = run_export::held_totals(&deps.pool).await?;
    metrics::set_stored(bytes, objects);
    metrics::set_backed_off(run_export::backed_off(&deps.pool).await?);
    Ok(())
}

/// The metric reason of a finished row: a stale upload is `reclaimed`; an `erasing` row is `expired` (the retention mark) or `erased`.
fn reason(row: &ExportRow) -> &'static str {
    if row.state == "uploading" {
        "reclaimed"
    } else if row.path == run_export::EXPIRED_PATH {
        "expired"
    } else {
        "erased"
    }
}

/// Takes each row's object out of the bucket, then the row. Returns `(rows finished, rows kept for the next pass)`.
///
/// A refusal that names one object (403, an object lock) backs that row off (`note_sweep_failure`) and the pass moves on to the next row,
/// so a few undeletable rows never hold up newer ones. A failure of the connection to the bucket says nothing about the row: the pass
/// gives up after [`GIVE_UP_AFTER`] of those in a row and the rows are tried again at the next pass. A row that ran out of time counts
/// toward giving up and is backed off as well, so a slow row cannot hold up the batch pass after pass.
async fn finish_rows(
    deps: &Arc<TurnDeps>,
    exports: &Exports,
    rows: Vec<ExportRow>,
    state: &'static str,
) -> (u64, u64) {
    let (mut done, mut failed, mut streak) = (0u64, 0u64, 0u32);
    for row in rows {
        if streak >= GIVE_UP_AFTER {
            break;
        }
        let outcome = tokio::time::timeout(ROW_BUDGET, remove_object(exports, &row)).await;
        let transport = match &outcome {
            Ok(Ok(())) => {
                streak = 0;
                match run_export::delete_row(&deps.pool, row.id, state).await {
                    Ok(_) => {
                        done += 1;
                        metrics::record_sweep(reason(&row), 1);
                    }
                    Err(e) => {
                        failed += 1;
                        tracing::warn!(error = ?e, "an export row could not be deleted; it stays for the next pass");
                    }
                }
                continue;
            }
            Ok(Err(e)) => e.is_transport(),
            Err(_) => true,
        };
        let timed_out = outcome.is_err();
        // The error text can carry a response body, so only the fact is logged.
        failed += 1;
        tracing::warn!(export = %row.id, state, transport, timed_out, "an export object could not be removed; its row stays for the next pass");
        if transport {
            streak += 1;
        } else {
            streak = 0;
        }
        // A row that ran out of time may be the slow one (a huge multipart abort, a stalled key): it is backed off too, so it cannot
        // take the row budget of every pass while the rows behind it wait; it still counts toward giving up on the bucket.
        if !transport || timed_out {
            if let Err(e) = run_export::note_sweep_failure(&deps.pool, row.id, state).await {
                tracing::warn!(error = ?e, "an export row's backoff could not be recorded");
            }
        }
    }
    (done, failed)
}

/// Aborts the recorded multipart upload (when there is one) and deletes the object at the row's key. Both are idempotent, and the delete
/// runs even after an abort: a completed upload whose commit was lost, or a single put the server applied, leaves an object.
async fn remove_object(
    exports: &Exports,
    row: &ExportRow,
) -> Result<(), crate::export::StoreError> {
    crate::export::upload::remove(
        exports.store.as_ref(),
        &row.object_key,
        row.upload_id.as_deref(),
    )
    .await
}
