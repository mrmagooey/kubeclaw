//! The approval row task (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.3): one spawned task owns an
//! `approval_request` row from its insert to its resolution, so no update can run before the insert, even when the gate
//! is dropped while it waits for the insert result.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use kubeclaw_store::approval_request::{self, ApprovalAudit, NewApproval};
use sqlx::PgPool;
use tokio::sync::oneshot;

use super::approval::{ApprovalEvent, ApprovalState, ApprovalView, Resolution};
use super::control::TurnControl;

/// How long a resolved row is kept (spec section 3).
pub const APPROVAL_RETENTION_DAYS: u64 = 30;
const APPROVAL_PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// What the gate holds: the insert result and the one-shot resolution channel. Dropping `resolve` without sending
/// cancels the approval (`cancelled` / `turn_cancelled`).
pub struct RowTask {
    pub inserted: oneshot::Receiver<anyhow::Result<()>>,
    pub resolve: oneshot::Sender<RowResolution>,
}

/// The one write that moves a row out of `pending`, with the audit row written in the same transaction.
pub struct RowResolution {
    pub state: ApprovalState,
    pub resolution: Resolution,
    pub audit_reason: &'static str,
    pub via: String,
    /// `true` when the transaction committed with `state`.
    pub done: oneshot::Sender<bool>,
}

#[cfg(any(test, feature = "test-hooks"))]
static TEST_INSERT_DELAY_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Test hook: delays the row insert of every task spawned afterwards (`None` clears it). Read when the task is spawned.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_insert_delay(d: Option<Duration>) {
    TEST_INSERT_DELAY_MS.store(
        d.map_or(0, |d| d.as_millis() as u64),
        std::sync::atomic::Ordering::SeqCst,
    );
}

fn current_insert_delay() -> Option<Duration> {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        match TEST_INSERT_DELAY_MS.load(std::sync::atomic::Ordering::SeqCst) {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        }
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    {
        None
    }
}

pub fn spawn_row_task(
    pool: PgPool,
    row: NewApproval,
    view: ApprovalView,
    qualified_tool: String,
    turn_control: Arc<TurnControl>,
) -> RowTask {
    let (inserted_tx, inserted) = oneshot::channel();
    let (resolve, resolve_rx) = oneshot::channel::<RowResolution>();
    let delay = current_insert_delay();
    tokio::spawn(async move {
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let inserted_ok = match approval_request::insert(&pool, &row).await {
            Ok(()) => {
                let _ = inserted_tx.send(Ok(()));
                true
            }
            Err(e) => {
                tracing::error!(approval_id = %view.id, error = %e, "approval row insert failed");
                // The gate may be gone already; nothing to tell it then.
                let _ = inserted_tx.send(Err(e));
                false
            }
        };
        if !inserted_ok {
            return;
        }
        match resolve_rx.await {
            Ok(r) => write_resolution(&pool, &view, &qualified_tool, r).await,
            Err(_) => cancel_row(&pool, view, &turn_control).await,
        }
    });
    RowTask { inserted, resolve }
}

async fn write_resolution(pool: &PgPool, view: &ApprovalView, qualified_tool: &str, r: RowResolution) {
    let state = r.state.as_str();
    let resolution = r.resolution.as_str();
    let audit = ApprovalAudit {
        principal: view.principal.0,
        qualified_tool,
        reason: r.audit_reason,
        turn_id: &view.turn_id,
        via: &r.via,
    };
    match approval_request::resolve_with_audit(pool, view.id, state, resolution, &audit).await {
        Ok(true) => {
            let _ = r.done.send(true);
            return;
        }
        Ok(false) => tracing::warn!(approval_id = %view.id, state, "approval row was no longer pending"),
        Err(e) => tracing::error!(approval_id = %view.id, state, error = %e, "recording the approval failed"),
    }
    if r.state == ApprovalState::Approved {
        // An approval that could not be recorded must not run the tool: close the row as a failed record.
        if let Err(e) = approval_request::resolve_row(pool, view.id, "cancelled", "record_failed").await {
            tracing::error!(approval_id = %view.id, error = %e, "marking the approval record_failed failed");
        }
    } else if let Err(e) = approval_request::resolve_row(pool, view.id, state, resolution).await {
        tracing::error!(approval_id = %view.id, state, error = %e, "row-only approval update failed");
    }
    let _ = r.done.send(false);
}

/// The gate went away without a resolution (turn cancelled): no audit row, `cancelled` / `turn_cancelled`.
async fn cancel_row(pool: &PgPool, mut view: ApprovalView, turn_control: &TurnControl) {
    if let Err(e) = approval_request::resolve_row(pool, view.id, "cancelled", "turn_cancelled").await {
        tracing::error!(approval_id = %view.id, error = %e, "cancelling the approval row failed");
    }
    view.state = ApprovalState::Cancelled;
    view.resolution = Some(Resolution::TurnCancelled);
    view.decided_at = Some(Utc::now());
    turn_control.approvals().emit(ApprovalEvent::Resolved(view));
}

/// Startup sweep (spec section 3): no live registry survives a restart, so every `pending` row is cancelled.
pub async fn sweep_on_start(pool: &PgPool) {
    match approval_request::sweep_pending(pool).await {
        Ok(n) => tracing::info!(cancelled = n, "swept pending approval rows at startup"),
        Err(e) => tracing::error!(error = %e, "sweeping pending approval rows failed"),
    }
}

/// Hourly prune of resolved rows for the life of the process; same never-die loop shape as `channel::run_inbound_pruner`.
pub async fn run_approval_pruner(pool: PgPool) {
    let mut interval = tokio::time::interval(APPROVAL_PRUNE_INTERVAL);
    loop {
        interval.tick().await;
        let tick = AssertUnwindSafe(approval_request::prune_resolved_older_than(
            &pool,
            Duration::from_secs(APPROVAL_RETENTION_DAYS * 86400),
        ))
        .catch_unwind()
        .await;
        match tick {
            Ok(Ok(pruned)) => tracing::debug!(pruned, "approval_request prune tick"),
            Ok(Err(e)) => tracing::error!(error = %e, "prune_resolved_older_than failed"),
            Err(panic) => tracing::error!(
                panic = %crate::panic_message(&*panic),
                "PANIC in approval_request prune tick -- recovered, pruner continuing to the next tick"
            ),
        }
    }
}
