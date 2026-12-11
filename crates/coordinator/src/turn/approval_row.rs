//! The approval row task (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.3): one spawned task owns an
//! `approval_request` row from its insert to its resolution, so no update can run before the insert, even when the gate
//! is dropped while it waits for the insert result.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(any(test, feature = "test-hooks"))]
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use kubeclaw_store::approval_request::{self, ApprovalAudit, NewApproval};
use sqlx::PgPool;
use tokio::sync::oneshot;

use super::approval::{ApprovalEvent, ApprovalState, ApprovalView, Recorded, Resolution};
use super::control::TurnControl;

/// P8, P9, P13: announces a parked request that just left `pending` (decided through the API, expired, or cancelled with its task or as
/// an orphan): reads the stored row (the source of truth, with the run's label from the join), emits SSE `Resolved`, and counts the
/// run approval as `outcome` (`approved`, `denied`, `expired`, `cancelled`). Best effort: a failed read is logged and the stream recovers
/// on the next snapshot. Returns the view for a caller that answers with it.
pub async fn announce_parked_resolution(pool: &PgPool, turns: &TurnControl, id: uuid::Uuid, outcome: &'static str) -> Option<ApprovalView> {
    announce_parked_resolution_or(pool, turns, id, outcome, None).await
}

/// [`announce_parked_resolution`] with a `fallback` view (built by the caller from data it already holds) used when the read-back fails,
/// so a committed decision is still announced and counted, and the caller still has a body to answer with.
pub async fn announce_parked_resolution_or(
    pool: &PgPool,
    turns: &TurnControl,
    id: uuid::Uuid,
    outcome: &'static str,
    fallback: Option<ApprovalView>,
) -> Option<ApprovalView> {
    let view = match approval_request::get(pool, id).await {
        Ok(Some(row)) => ApprovalView::from(&row),
        Ok(None) => return fallback,
        Err(error) => {
            tracing::warn!(?error, approval = %id, "reading a resolved parked request to announce it failed");
            fallback?
        }
    };
    if let Some(label) = &view.agent_run {
        let mode: &'static str = if label.mode == "foreground" { "foreground" } else { "background" };
        super::agent::run_metrics::record_approval(&label.profile, mode, outcome);
    }
    turns.approvals().emit(ApprovalEvent::Resolved(view.clone()));
    Some(view)
}

/// Announces the parked approvals an ERASE cancelled (`(id, run profile, run mode)`, returned by the store's erase paths: the run row is
/// gone by then, so the label travels with the id). Emits SSE `Resolved` and counts `cancelled`. Best effort, after the commit.
pub async fn announce_erased_approvals(pool: &PgPool, turns: &TurnControl, cancelled: &[(uuid::Uuid, String, String)]) {
    for (id, profile, mode) in cancelled {
        match approval_request::get(pool, *id).await {
            Ok(Some(row)) => {
                let mut view = ApprovalView::from(&row);
                view.agent_run = Some(super::approval::AgentRunLabel { id: row.agent_run_id.unwrap_or(*id), profile: profile.clone(), mode: mode.clone(), api_key: None });
                let m: &'static str = if mode == "foreground" { "foreground" } else { "background" };
                super::agent::run_metrics::record_approval(profile, m, "cancelled");
                turns.approvals().emit(ApprovalEvent::Resolved(view));
            }
            Ok(None) => {}
            Err(error) => tracing::warn!(?error, approval = %id, "reading an erased parked request to announce it failed; the snapshot recovers"),
        }
    }
}

/// How long a resolved row is kept (spec section 3).
pub const APPROVAL_RETENTION_DAYS: u64 = 30;
const APPROVAL_PRUNE_INTERVAL: Duration = Duration::from_secs(3600);

/// What the gate holds: the insert result and the one-shot resolution channel. Dropping `resolve` without sending
/// cancels the approval (`cancelled` / `turn_cancelled`).
///
/// `inserted` closing without a value (the task panicked during the insert) is an insert failure: the gate must treat it
/// like an `Err`, since no row exists to resolve.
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
    /// The delegate behind the decision (D10), stored with the resolution.
    pub by: Option<kubeclaw_store::approval_request::DelegateDecision>,
    /// The resolved view the gate intends (state, resolution and `decided_at` set). The task announces it after the write, or
    /// the cancelled / `record_failed` form of it when an approval did not commit.
    pub view: ApprovalView,
    /// The decider's acknowledgement, answered by the task with the announced view (dropped if the task panics).
    pub ack: Option<oneshot::Sender<Recorded>>,
    /// `true` when the transaction committed with `state`. A dropped sender (the task panicked while writing) means it
    /// did not commit.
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

#[cfg(any(test, feature = "test-hooks"))]
static TEST_RESOLVE_PANIC: Mutex<Option<uuid::Uuid>> = Mutex::new(None);

/// Test hook: makes the resolution write of this approval id panic (`None` clears it). Keyed by id so concurrent tests in
/// one process are unaffected.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_resolve_panic(id: Option<uuid::Uuid>) {
    *TEST_RESOLVE_PANIC.lock().unwrap() = id;
}

#[cfg(any(test, feature = "test-hooks"))]
static TEST_RESOLVE_DELAY: Mutex<Option<(uuid::Uuid, Duration)>> = Mutex::new(None);

/// Test hook: delays the resolution write of this approval id by `Duration`, so its acknowledgement arrives late (`None`
/// clears it). Keyed by id so concurrent tests in one process are unaffected.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_resolve_delay(hook: Option<(uuid::Uuid, Duration)>) {
    *TEST_RESOLVE_DELAY.lock().unwrap() = hook;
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

/// [`spawn_row_task_for_turn`] for a request that no turn owns (tests, fixtures).
#[doc(hidden)]
pub fn spawn_row_task(
    pool: PgPool,
    row: NewApproval,
    view: ApprovalView,
    qualified_tool: String,
    turn_control: Arc<TurnControl>,
) -> RowTask {
    spawn_row_task_for_turn(pool, row, view, qualified_tool, turn_control, None)
}

/// Spawns the row task of one approval. `fence` is the requesting turn's (W21, W22): the insert and the owner's decision write run under
/// it, so a turn another process took over writes neither (the cancel-on-drop CAS is exempt, W39).
pub fn spawn_row_task_for_turn(
    pool: PgPool,
    row: NewApproval,
    view: ApprovalView,
    qualified_tool: String,
    turn_control: Arc<TurnControl>,
    fence: Option<kubeclaw_store::fence::Fence>,
) -> RowTask {
    let (inserted_tx, inserted) = oneshot::channel();
    let (resolve, resolve_rx) = oneshot::channel::<RowResolution>();
    let delay = current_insert_delay();
    tokio::spawn(async move {
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let run = view.agent_run.as_ref().map(|a| a.id);
        let insert = async {
            let mut conn = pool.acquire().await?;
            approval_request::insert_in(&mut conn, &row, run, false, fence.as_ref()).await
        };
        let inserted_ok = match insert.await {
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
        // Set while an `Approved` resolution is being written, so a panic there closes the row as `record_failed`.
        let approving = Arc::new(AtomicBool::new(false));
        let body = AssertUnwindSafe(async {
            match resolve_rx.await {
                Ok(r) => write_resolution(&pool, &view, &qualified_tool, r, &approving, &turn_control, fence.as_ref()).await,
                Err(_) => cancel_row(&pool, view.clone(), "turn_cancelled", Resolution::TurnCancelled, &turn_control).await,
            }
        })
        .catch_unwind()
        .await;
        if let Err(panic) = body {
            tracing::error!(
                approval_id = %view.id,
                panic = %crate::panic_message(&*panic),
                "PANIC in the approval row task -- closing the row"
            );
            // The panic dropped any `done` sender, which the gate reads as not committed.
            let (reason, res) = if approving.load(Ordering::SeqCst) {
                ("record_failed", Resolution::RecordFailed)
            } else {
                ("turn_cancelled", Resolution::TurnCancelled)
            };
            cancel_row(&pool, view, reason, res, &turn_control).await;
        }
    });
    RowTask { inserted, resolve }
}

async fn write_resolution(
    pool: &PgPool,
    view: &ApprovalView,
    qualified_tool: &str,
    r: RowResolution,
    approving: &AtomicBool,
    turn_control: &TurnControl,
    fence: Option<&kubeclaw_store::fence::Fence>,
) {
    let RowResolution { state, resolution, audit_reason, via, by, view: intended, ack, done } = r;
    approving.store(state == ApprovalState::Approved, Ordering::SeqCst);
    #[cfg(any(test, feature = "test-hooks"))]
    if *TEST_RESOLVE_PANIC.lock().unwrap() == Some(view.id) {
        panic!("test hook: resolution write panicked");
    }
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let delay = TEST_RESOLVE_DELAY.lock().unwrap().filter(|(id, _)| *id == view.id).map(|(_, d)| d);
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }
    let w = Write { state, resolution, audit_reason, via: &via, by };
    let committed = write(pool, view, qualified_tool, &w, fence).await;
    // The task announces what it wrote, so a gate dropped after the commit still produces the event and the ack.
    let mut announced = intended;
    if state == ApprovalState::Approved && !committed {
        announced.state = ApprovalState::Cancelled;
        announced.resolution = Some(Resolution::RecordFailed);
    }
    turn_control.approvals().emit(ApprovalEvent::Resolved(announced.clone()));
    if let Some(ack) = ack {
        let _ = ack.send(Recorded::Resolved(announced));
    }
    let _ = done.send(committed);
}

/// What [`write`] records: the resolution, its audit facts and the delegate behind it.
#[derive(Clone, Copy)]
struct Write<'a> {
    state: ApprovalState,
    resolution: Resolution,
    audit_reason: &'a str,
    via: &'a str,
    by: Option<approval_request::DelegateDecision>,
}

/// The transactional write with its fallbacks; `true` when the transaction committed with `state`.
async fn write(pool: &PgPool, view: &ApprovalView, qualified_tool: &str, w: &Write<'_>, fence: Option<&kubeclaw_store::fence::Fence>) -> bool {
    let Write { state, resolution, audit_reason, via, by } = *w;
    let (state_s, resolution_s) = (state.as_str(), resolution.as_str());
    let audit = ApprovalAudit {
        principal: view.principal.0,
        qualified_tool,
        reason: audit_reason,
        turn_id: &view.turn_id,
        via,
        rationale: view.rationale.as_deref(),
        agent_run: view.agent_run.as_ref().map(|a| a.id),
    };
    match approval_request::resolve_with_audit_by(pool, view.id, state_s, resolution_s, &audit, by, fence).await {
        Ok(true) => return true,
        Ok(false) => {
            // The row left `pending` by another path (the startup sweep, or a cancel). It is already closed, so there is
            // nothing to repair, and nothing was recorded: report not committed.
            tracing::warn!(approval_id = %view.id, state = state_s, "approval row was no longer pending");
            return false;
        }
        Err(e) if kubeclaw_store::fence::is_fenced(&e) => {
            // HA-D2: another process holds the requesting turn; the decision is not recorded and the row falls to the fallbacks below.
            tracing::info!(approval_id = %view.id, state = state_s, "the approval was not recorded: its turn is fenced")
        }
        Err(e) => tracing::error!(approval_id = %view.id, state = state_s, error = %e, "recording the approval failed"),
    }
    if state == ApprovalState::Approved {
        // An approval that could not be recorded must not run the tool: close the row as a failed record.
        if let Err(e) = approval_request::resolve_row(pool, view.id, "cancelled", "record_failed").await {
            tracing::error!(approval_id = %view.id, error = %e, "marking the approval record_failed failed");
        }
    } else if let Err(e) = approval_request::resolve_row_by(pool, view.id, state_s, resolution_s, by).await {
        tracing::error!(approval_id = %view.id, state = state_s, error = %e, "row-only approval update failed");
    }
    false
}

/// Closes the row as `cancelled` with `reason` (no audit row) and announces it: the turn was cancelled, or the task panicked.
async fn cancel_row(pool: &PgPool, mut view: ApprovalView, reason: &str, resolution: Resolution, turn_control: &TurnControl) {
    if let Err(e) = approval_request::resolve_row(pool, view.id, "cancelled", reason).await {
        tracing::error!(approval_id = %view.id, error = %e, "cancelling the approval row failed");
    }
    view.state = ApprovalState::Cancelled;
    view.resolution = Some(resolution);
    view.decided_at = Some(Utc::now());
    turn_control.approvals().emit(ApprovalEvent::Resolved(view));
}

/// Startup sweep: no live registry survives a restart, so every `pending` row is cancelled. Correct only because the
/// coordinator runs as a single replica with strategy `Recreate` (deploy/base/coordinator.yaml): when this runs, no other
/// process can own a live pending approval (docs/specs/2026-11-20-v2-structured-approvals.md section 3).
pub async fn sweep_on_start(pool: &PgPool) {
    match approval_request::sweep_pending(pool).await {
        Ok(n) => tracing::info!(cancelled = n, "swept pending approval rows at startup"),
        Err(e) => tracing::error!(error = %e, "sweeping pending approval rows failed"),
    }
}

/// Hourly prune of resolved rows for the life of the process; same never-die loop shape as `channel::run_inbound_pruner`.
pub fn run_approval_pruner(pool: PgPool) -> impl std::future::Future<Output = ()> + Send + 'static {
    crate::supervise::guarded("approval_pruner", move |handle| async move {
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
                Ok(Ok(pruned)) => {
                    handle.pass(crate::supervise::PassResult::Ok);
                    tracing::debug!(pruned, "approval_request prune tick")
                }
                Ok(Err(e)) => {
                    handle.pass(crate::supervise::PassResult::Failed);
                    tracing::error!(error = %e, "prune_resolved_older_than failed")
                }
                Err(panic) => {
                    handle.pass(crate::supervise::PassResult::Panicked);
                    tracing::error!(
                        panic = %crate::panic_message(&*panic),
                        "PANIC in approval_request prune tick -- recovered, pruner continuing to the next tick"
                    )
                }
            }
        }
    })
}
