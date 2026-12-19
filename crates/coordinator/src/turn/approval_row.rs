//! The approval row task (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.3): one spawned task owns an
//! `approval_request` row from its insert to its resolution, so no update can run before the insert, even when the gate
//! is dropped while it waits for the insert result.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
#[cfg(any(test, feature = "test-hooks"))]
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use futures::FutureExt;
use kubeclaw_store::approval_request::{self, ApprovalAudit, NewApproval};
use sqlx::PgPool;
use tokio::sync::oneshot;

use super::approval::{ApprovalEvent, ApprovalState, ApprovalView, Resolution};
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

/// What the gate holds: the insert result and the channel of the deadline's write. Dropping `resolve` without sending cancels the
/// approval (`cancelled` / `turn_cancelled`) unless the row already left `pending`: a decision made elsewhere stands, and nothing is
/// announced for a row this task did not change.
///
/// `inserted` closing without a value (the task panicked during the insert) is an insert failure: the gate must treat it
/// like an `Err`, since no row exists to resolve.
pub struct RowTask {
    pub inserted: oneshot::Receiver<anyhow::Result<()>>,
    pub resolve: oneshot::Sender<RowExpiry>,
    /// Set by the gate just before it lets the approved call run. A drop that finds the row `approved` without it means the call never ran
    /// ([`note_approved_not_run`]).
    pub proceeded: Arc<AtomicBool>,
}

/// The one write the owner's task makes besides the insert and the cancel: the deadline's `expired` / `timeout`, with its audit row in
/// the same transaction. Every decision is a conditional write of any replica (`approval_request::decide_live`), never this task's.
pub struct RowExpiry {
    /// The audit row's `via`.
    pub via: String,
    /// The end of the one grace budget the gate shares with this write: connection-class failures are retried until then.
    pub budget_end: tokio::time::Instant,
    /// `true` when the transaction committed `expired`; `false` when the row had left `pending` first or the write failed. A dropped
    /// sender (the task panicked while writing) means it did not commit.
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
static TEST_RESOLVE_DELAY: Mutex<Option<(uuid::Uuid, Duration)>> = Mutex::new(None);

/// Test hook: delays the expiry write of this approval id by `Duration` (`None` clears it). Keyed by id so concurrent tests in one process are unaffected.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_resolve_delay(hook: Option<(uuid::Uuid, Duration)>) {
    *TEST_RESOLVE_DELAY.lock().unwrap() = hook;
}

#[cfg(any(test, feature = "test-hooks"))]
static TEST_PROMPT_HOLD: Mutex<Option<(String, Arc<tokio::sync::Semaphore>)>> = Mutex::new(None);

/// Test hook: holds the delivery of the approval prompt of this conversation (the row inserted and the entry published already) until
/// the semaphore is given a permit (`None` clears it). Keyed by conversation so concurrent tests in one process are unaffected.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_prompt_hold(hook: Option<(String, Arc<tokio::sync::Semaphore>)>) {
    *TEST_PROMPT_HOLD.lock().unwrap() = hook;
}

/// Waits for the test hook's permit when it names `conversation_ref` (nothing outside tests).
pub(super) async fn prompt_hold(conversation_ref: &str) {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let gate = TEST_PROMPT_HOLD.lock().unwrap().as_ref().filter(|(c, _)| c == conversation_ref).map(|(_, g)| g.clone());
        if let Some(g) = gate {
            if let Ok(permit) = g.acquire().await {
                permit.forget();
            }
        }
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    let _ = conversation_ref;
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
    let (resolve, resolve_rx) = oneshot::channel::<RowExpiry>();
    let delay = current_insert_delay();
    let proceeded = Arc::new(AtomicBool::new(false));
    let task_proceeded = proceeded.clone();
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
        let body = AssertUnwindSafe(async {
            match resolve_rx.await {
                Ok(r) => write_expiry(&pool, &view, &qualified_tool, r, fence.as_ref()).await,
                Err(_) => cancel_row(&pool, view.clone(), &qualified_tool, &task_proceeded, &turn_control).await,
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
            cancel_row(&pool, view, &qualified_tool, &task_proceeded, &turn_control).await;
        }
    });
    RowTask { inserted, resolve, proceeded }
}

/// The deadline's write with its fallback; the gate learns whether this transaction committed `expired`. The task does not announce:
/// the gate announces what it reads (whoever removes the registry entry announces).
async fn write_expiry(pool: &PgPool, view: &ApprovalView, qualified_tool: &str, r: RowExpiry, fence: Option<&kubeclaw_store::fence::Fence>) {
    let RowExpiry { via, budget_end, done } = r;
    #[cfg(any(test, feature = "test-hooks"))]
    {
        let delay = TEST_RESOLVE_DELAY.lock().unwrap().filter(|(id, _)| *id == view.id).map(|(_, d)| d);
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
    }
    let audit = ApprovalAudit {
        principal: view.principal.0,
        qualified_tool,
        reason: "expired",
        turn_id: &view.turn_id,
        via: &via,
        rationale: view.rationale.as_deref(),
        agent_run: view.agent_run.as_ref().map(|a| a.id),
    };
    // A connection-class failure at the deadline is retried until the gate's budget ends (the gate reads the row for as long); a
    // deterministic failure (an audit insert that always fails) is not, it falls through to the row-only write at once.
    let (_, backoff) = super::approval_wait::grace();
    let written = loop {
        match approval_request::resolve_with_audit_by(pool, view.id, "expired", "timeout", &audit, None, fence).await {
            Err(e) if is_connection_error(&e) && tokio::time::Instant::now() + backoff < budget_end => {
                tracing::warn!(approval_id = %view.id, error = %e, "recording the approval expiry failed; retrying");
                tokio::time::sleep(backoff).await;
            }
            r => break r,
        }
    };
    let committed = match written {
        Ok(true) => true,
        Ok(false) => {
            // A decider (or a cancel) committed first: the row is closed and nothing was recorded here.
            tracing::info!(approval_id = %view.id, "approval row was no longer pending at its deadline");
            false
        }
        Err(e) => {
            if kubeclaw_store::fence::is_fenced(&e) {
                // HA-D2: another process holds the requesting turn; the expiry is not recorded with its audit row.
                tracing::info!(approval_id = %view.id, "the approval expiry was not recorded: its turn is fenced");
            } else {
                tracing::error!(approval_id = %view.id, error = %e, "recording the approval expiry failed");
            }
            if let Err(e) = approval_request::resolve_row_by(pool, view.id, "expired", "timeout", None).await {
                tracing::error!(approval_id = %view.id, error = %e, "row-only approval expiry failed");
            }
            false
        }
    };
    let _ = done.send(committed);
}

/// Whether `e` is the database being unreachable (worth retrying) rather than a statement that fails by itself: an I/O or TLS error, a
/// closed or exhausted pool, a crashed worker, or SQLSTATE class 08 / admin shutdown / starting up.
fn is_connection_error(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<sqlx::Error>()).any(|se| match se {
        sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::PoolTimedOut | sqlx::Error::PoolClosed | sqlx::Error::WorkerCrashed => true,
        sqlx::Error::Database(d) => d.code().is_some_and(|c| c.starts_with("08") || c == "57P01" || c == "57P02" || c == "57P03"),
        _ => false,
    })
}

/// Closes the row as `cancelled` / `turn_cancelled` (no audit row) and announces it, but ONLY when this write changed the row: the turn
/// was cancelled or the task panicked, and a decision made elsewhere in the meantime stands unannounced here (its decider or the gate
/// that read it announces it). A failed write announces nothing: the stream recovers from the table.
///
/// A row found `approved` while the gate did not proceed is an approval whose call never ran: [`note_approved_not_run`].
async fn cancel_row(pool: &PgPool, mut view: ApprovalView, qualified_tool: &str, proceeded: &AtomicBool, turn_control: &TurnControl) {
    match approval_request::resolve_row(pool, view.id, "cancelled", "turn_cancelled").await {
        Ok(true) => {}
        Ok(false) => {
            if !proceeded.load(std::sync::atomic::Ordering::SeqCst) {
                note_approved_not_run(pool, &view, qualified_tool).await;
            }
            return;
        }
        Err(e) => {
            tracing::error!(approval_id = %view.id, error = %e, "cancelling the approval row failed");
            return;
        }
    }
    view.state = ApprovalState::Cancelled;
    view.resolution = Some(Resolution::TurnCancelled);
    view.decided_at = Some(Utc::now());
    turn_control.approvals().emit(ApprovalEvent::Resolved(view));
}

/// The surface that decided an approval, from the row's `resolution` and `decided_by_delegate` (HA R10 decision 10): `channel`, `api`,
/// `admin` or `delegate`; a missing or unknown resolution keeps `channel` (what this audit row always said before). The row does not
/// record which operator denied or approved, so an `admin` surface names the nil operator (`admin:00000000-...`): the decision's own
/// audit row carries the operator.
fn deciding_surface(resolution: Option<&str>, delegate: Option<uuid::Uuid>) -> super::approval::Surface {
    use super::approval::{DelegateRef, Surface};
    let delegated = |id: uuid::Uuid| {
        Surface::Delegate(DelegateRef {
            id: kubeclaw_store::PrincipalId(id),
            username: String::new(),
            integration: false,
            grant_id: uuid::Uuid::nil(),
        })
    };
    match (resolution, delegate) {
        // The delegate's own erase clears `decided_by_delegate`; the resolution `delegate` stays.
        (Some("delegate"), id) => delegated(id.unwrap_or_default()),
        (Some("api"), Some(id)) => delegated(id),
        (Some("api"), None) => Surface::Api,
        (Some("admin"), _) => Surface::Admin(kubeclaw_store::PrincipalId(uuid::Uuid::nil())),
        _ => Surface::Channel,
    }
}

/// The drop's write lost to a decision: when that decision is `approved` the tool never runs (the turn ended or the prompt was never
/// delivered), yet the row, the stream and the `approved` audit row all say approved. The row is NOT changed (it records the decision);
/// one `warn` and one `authz_audit` row with reason `approved_not_run` say what happened. Any other state (denied, expired, cancelled
/// elsewhere) needs no note: the call did not run, as recorded.
pub(super) async fn note_approved_not_run(pool: &PgPool, view: &ApprovalView, qualified_tool: &str) {
    let settled = match approval_request::state_of(pool, view.id).await {
        Ok(Some(settled)) if settled.state == "approved" => settled,
        Ok(_) => return,
        Err(e) => {
            tracing::error!(approval_id = %view.id, error = %e, "reading the approval row to check for an approved-not-run decision failed");
            return;
        }
    };
    tracing::warn!(approval_id = %view.id, turn_id = %view.turn_id, tool = %qualified_tool, "an approved tool call did not run: its turn ended before it did");
    let via = deciding_surface(settled.resolution.as_deref(), settled.decided_by_delegate).via(&view.channel_instance);
    let agent_run = view.agent_run.as_ref().map(|a| a.id);
    if let Err(e) = kubeclaw_store::audit::insert_approval_audit(
        pool,
        view.principal.0,
        qualified_tool,
        "approved_not_run",
        Some(&view.turn_id),
        &via,
        view.rationale.as_deref(),
        agent_run,
    )
    .await
    {
        tracing::error!(approval_id = %view.id, error = ?e, "recording an approved-not-run approval failed");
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
