//! The owner's gate waits on the approval row (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D12; plan R8 task 4). A decision is ONE
//! conditional `UPDATE` of `approval_request` that any replica can run (`kubeclaw_store::approval_request::decide_live`); the gate that
//! owns the tool call learns of it from the `kc_approval` notification (a [`KeyedWaiters`] wake of its approval id) or from its own
//! poll of the row, so a lost notification or a dead dispatcher costs latency only. Nothing about a decision passes through memory.
//!
//! The row is the only authority. The gate proceeds only when it READ `approved`, so an approved tool never runs without a committed
//! row; a deadline is the gate's own conditional write of `expired`, and a decision that committed first is honoured.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::approval_request::{self, ApprovalRow, Settled};
use sqlx::PgPool;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use uuid::Uuid;

use super::approval::{ApprovalEvent, ApprovalState, ApprovalView, Refusal, Resolution};
use super::approval_row::RowExpiry;
use super::control::TurnControl;
use crate::signal_bus::{ApprovalTopic, SignalBus, Subscription};
use crate::signal_keyed::{Handle, KeyedWaiters};
use crate::supervise::{FailureEpisode, Transition};

/// The poll of a waiter that has no bus (a control built without the wiring, as tests do): the same as the bus default.
const DEFAULT_POLL: Duration = Duration::from_secs(2);

/// How a wait ended.
#[derive(Debug)]
pub enum Waited {
    /// The row left `pending` (decided by anyone, expired or cancelled by anyone).
    Settled(Settled),
    /// The deadline passed with the row still `pending` at the last read.
    Deadline,
}

/// Waiters on `approval_request` rows of this process, woken by the `kc_approval` signal of their id.
pub struct ApprovalWaits {
    pool: PgPool,
    poll: Duration,
    waiters: Arc<KeyedWaiters<Uuid>>,
    /// Taken by [`start`](Self::start); `None` for a poll-only set.
    sub: Mutex<Option<Subscription<ApprovalTopic>>>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

impl ApprovalWaits {
    /// A waiter set subscribed to `bus` (so no signal after this call is missed) whose dispatcher is not running yet: the process
    /// shutdown handle exists only once it serves ([`start`](Self::start)). Until then every waiter runs on its poll.
    pub fn unstarted(pool: PgPool, bus: &Arc<SignalBus>, poll: Duration) -> Arc<Self> {
        Arc::new(Self {
            pool,
            poll,
            waiters: KeyedWaiters::new(),
            sub: Mutex::new(Some(bus.subscribe())),
            dispatcher: Mutex::new(None),
        })
    }

    /// [`unstarted`](Self::unstarted) and [`start`](Self::start).
    pub fn new(
        pool: PgPool,
        bus: &Arc<SignalBus>,
        poll: Duration,
        shutdown: Shutdown,
    ) -> Arc<Self> {
        let waits = Self::unstarted(pool, bus, poll);
        waits.start(shutdown);
        waits
    }

    /// A set with no bus: waiters are woken by [`wake`](Self::wake) of this process and by their poll only.
    pub fn poll_only(pool: PgPool, poll: Duration) -> Arc<Self> {
        Arc::new(Self {
            pool,
            poll,
            waiters: KeyedWaiters::new(),
            sub: Mutex::new(None),
            dispatcher: Mutex::new(None),
        })
    }

    /// [`poll_only`](Self::poll_only) with the default poll.
    pub fn local(pool: PgPool) -> Arc<Self> {
        Self::poll_only(pool, DEFAULT_POLL)
    }

    /// Starts the dispatcher (one plain task, no loop name). Idempotent.
    pub fn start(&self, shutdown: Shutdown) {
        let Some(sub) = self.sub.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let task = self
            .waiters
            .spawn_dispatch(sub, |id| *id, self.poll, shutdown);
        *self.dispatcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    /// Aborts the dispatcher (tests: a dead dispatcher costs latency only).
    #[doc(hidden)]
    pub fn abort_dispatcher(&self) {
        if let Some(t) = self
            .dispatcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            t.abort();
        }
    }

    /// Registers a waiter of approval `id`. Register BEFORE the first read of its row.
    pub fn register(self: &Arc<Self>, id: Uuid) -> Handle<Uuid> {
        self.waiters.register(id)
    }

    /// Wakes the waiters of `id` in this process: the fast path of a decider that committed here (the signal reaches every other
    /// replica, and this one too, but later).
    pub fn wake(&self, id: Uuid) {
        self.waiters.wake(&id);
    }

    /// How many waiters are registered (tests).
    #[doc(hidden)]
    pub fn registered(&self) -> usize {
        self.waiters.registered()
    }

    /// Waits until the row of `id` leaves `pending` or `deadline` passes. Subscribe-then-read: the waiter is registered before the
    /// first read, so a decision between registering and that read is served by it. The pool is used per pass and never held across
    /// a wait. A failed read is logged once per episode and the loop goes on: the deadline's own write decides, and a gate that
    /// cannot read the row never proceeds.
    pub async fn wait_decision(self: &Arc<Self>, id: Uuid, deadline: Instant) -> Waited {
        let mut handle = self.register(id);
        let mut episode = FailureEpisode::default();
        loop {
            match approval_request::state_of(&self.pool, id).await {
                Ok(Some(s)) if s.state != "pending" => return Waited::Settled(s),
                // The row is gone (pruned or erased): nothing will ever decide it.
                Ok(None) => return Waited::Settled(gone()),
                Ok(Some(_)) => {
                    if episode.observe(false) == Transition::Recovered {
                        tracing::info!(approval_id = %id, "reading a pending approval works again");
                    }
                }
                Err(e) => {
                    if episode.observe(true) == Transition::Failed {
                        tracing::warn!(approval_id = %id, error = %e, "reading a pending approval failed; the next pass retries");
                    } else {
                        tracing::debug!(approval_id = %id, error = %e, "reading a pending approval failed again");
                    }
                }
            }
            if Instant::now() >= deadline {
                return Waited::Deadline;
            }
            tokio::select! {
                _ = handle.wait(self.poll) => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }
}

/// What a vanished row reads as: cancelled, never approved.
fn gone() -> Settled {
    Settled {
        state: "cancelled".into(),
        resolution: Some("turn_cancelled".into()),
        decided_by_delegate: None,
        decided_at: None,
    }
}

/// How a gate's wait ended, as the row records it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub state: ApprovalState,
    pub resolution: Resolution,
    /// `None` only for an approval.
    pub refusal: Option<Refusal>,
}

/// Maps a settled row to the gate's outcome (plan R8 ambiguity 5): `approved` proceeds; `denied` by an operator is `OperatorDenied`, by
/// a delegate `DelegateDenied`, else `Declined`; every other state is the one "never approved" text.
pub(crate) fn outcome_from_row(s: &Settled) -> Outcome {
    let state = ApprovalState::parse(&s.state).unwrap_or(ApprovalState::Cancelled);
    let resolution = s.resolution.as_deref().and_then(Resolution::parse);
    let refusal = match state {
        ApprovalState::Approved => None,
        _ => Some(Refusal::of_decided(&s.state, s.resolution.as_deref())),
    };
    let resolution = resolution.unwrap_or(match state {
        ApprovalState::Expired => Resolution::Timeout,
        _ => Resolution::TurnCancelled,
    });
    Outcome {
        state,
        resolution,
        refusal,
    }
}

/// The `kubeclaw_tool_approvals` outcome label of a resolved gate.
pub(crate) fn outcome_metric(state: ApprovalState) -> &'static str {
    match state {
        ApprovalState::Approved => "approved",
        ApprovalState::Denied => "denied",
        ApprovalState::Expired => "expired",
        // A `refused` row (a lost park race) is never waited on: it is stored already terminal and the resume path reads it through
        // `Refusal::of_decided`. Counted by the park, as `refused`; the arm keeps a stray one from reading as `cancelled`.
        ApprovalState::Refused => "refused",
        _ => "cancelled",
    }
}

/// The ONE budget past its deadline in which a gate keeps trying to learn what became of its approval, and the pause between tries: the
/// database may be briefly unreachable at the very moment the deadline's write and read are due. Bounded, inside the gate's own
/// (cancellable) path; the expiry write's retries and the read loop share it.
const EXPIRY_GRACE: Duration = Duration::from_secs(8);
const EXPIRY_BACKOFF: Duration = Duration::from_secs(1);

#[cfg(any(test, feature = "test-hooks"))]
static TEST_GRACE: Mutex<Option<(Duration, Duration)>> = Mutex::new(None);
#[cfg(any(test, feature = "test-hooks"))]
static TEST_READ_FAILURES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Test hook: the grace and backoff (`None` restores the defaults).
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_expiry_grace(g: Option<(Duration, Duration)>) {
    *TEST_GRACE.lock().unwrap() = g;
}

/// Test hook: the next `n` reads of the gate's row after its deadline fail.
#[cfg(any(test, feature = "test-hooks"))]
pub fn set_test_read_failures(n: usize) {
    TEST_READ_FAILURES.store(n, std::sync::atomic::Ordering::SeqCst);
}

/// `(grace, backoff)` of the deadline's write and read.
pub(crate) fn grace() -> (Duration, Duration) {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(g) = *TEST_GRACE.lock().unwrap() {
        return g;
    }
    (EXPIRY_GRACE, EXPIRY_BACKOFF)
}

async fn read_after_deadline(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Settled>> {
    #[cfg(any(test, feature = "test-hooks"))]
    if TEST_READ_FAILURES
        .fetch_update(
            std::sync::atomic::Ordering::SeqCst,
            std::sync::atomic::Ordering::SeqCst,
            |n| n.checked_sub(1),
        )
        .is_ok()
    {
        anyhow::bail!("test hook: the read failed");
    }
    approval_request::state_of(pool, id).await
}

/// The deadline's write: sends the expiry to the row task and awaits its conditional write. ONE budget (`grace` from the moment the
/// deadline passed, ending at `budget_end`) is shared by the write's retries (connection-class failures only) and the read loop below,
/// so the whole path ends within the grace plus the final attempt. A write that lost (a decider committed first) or failed is settled by
/// READING the row, retried with a backoff until `budget_end`, so a decision that won is honoured. `None` when the row is still unknown
/// then (unreadable, or still `pending` after a failed write): the caller must not claim `expired`, since a peer may have committed
/// `approved`.
pub(crate) async fn expire(
    pool: &PgPool,
    id: Uuid,
    via: String,
    resolve: oneshot::Sender<RowExpiry>,
) -> Option<Settled> {
    let (grace, backoff) = grace();
    let budget_end = Instant::now() + grace;
    let (done, done_rx) = oneshot::channel();
    let sent = resolve
        .send(RowExpiry {
            via,
            budget_end,
            done,
        })
        .is_ok();
    if sent && done_rx.await.unwrap_or(false) {
        return Some(Settled {
            state: "expired".into(),
            resolution: Some("timeout".into()),
            decided_by_delegate: None,
            decided_at: Some(chrono::Utc::now()),
        });
    }
    loop {
        match read_after_deadline(pool, id).await {
            Ok(Some(s)) if s.state != "pending" => return Some(s),
            Ok(None) => return Some(gone()),
            Ok(Some(_)) => {}
            Err(e) => {
                tracing::debug!(approval_id = %id, error = %e, "reading an approval after its deadline failed; retrying")
            }
        }
        if Instant::now() + backoff >= budget_end {
            return None;
        }
        tokio::time::sleep(backoff).await;
    }
}

/// Owner admission after a decision (HA R10): a gate that read `approved` runs the tool only while its turn is still admitted. A turn
/// that was fenced after the prompt, or taken over by another replica (a zombie), is refused with the "could not be recorded" text and
/// the gate's caller leaves `proceeded` false, so the dropped gate's row task writes `approved_not_run`. Any other `refusal` (and an
/// approval for a turn that is admitted) passes through unchanged.
pub(crate) fn admitted_after_decision(
    deps: &super::TurnDeps,
    turn_id: &str,
    refusal: Option<Refusal>,
) -> Result<Option<Refusal>, super::GateOutcome> {
    if refusal.is_none() && !deps.live_turns.admits_gate(turn_id) {
        tracing::warn!(turn_id = %turn_id, "an approved tool call is not run: its turn is no longer admitted on this coordinator");
        return Err(super::GateOutcome::Refused(
            super::failure::FailureCode::InternalError,
            super::error_result(super::approval::RECORD_FAILED_TEXT),
        ));
    }
    Ok(refusal)
}

/// The view a settled row announces: the gate's own view with the row's state, resolution and decision time overlaid; a delegate's
/// decision reads the row once more for the decider's label (a failed read leaves the label out).
pub(crate) async fn resolved_view(
    pool: &PgPool,
    mut view: ApprovalView,
    s: &Settled,
    o: &Outcome,
) -> ApprovalView {
    if s.decided_by_delegate.is_some() {
        if let Ok(Some(row)) = approval_request::get(pool, view.id).await {
            view.decided_by = ApprovalView::from(&row).decided_by;
        }
    }
    view.state = o.state;
    view.resolution = Some(o.resolution);
    view.decided_at = Some(s.decided_at.unwrap_or_else(chrono::Utc::now));
    view
}

/// After a decider of THIS process committed `row`: the owner's gate (if it is here) is woken without waiting for the signal, and the
/// resolution is announced to the stream and the activity hub unless the gate announced it first (whoever removes the registry entry
/// announces, so the owner announces once). A decider of another process finds no entry and announces nothing: the owner's gate does.
pub fn decided_here(turns: &TurnControl, pool: &PgPool, row: &ApprovalRow) {
    if turns.approvals().take(row.id) {
        turns
            .approvals()
            .emit(ApprovalEvent::Resolved(ApprovalView::from(row)));
    }
    turns.approval_waits(pool).wake(row.id);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lazy_pool() -> PgPool {
        sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .expect("a lazy pool")
    }

    fn settled(state: &str, resolution: Option<&str>, delegate: bool) -> Settled {
        Settled {
            state: state.into(),
            resolution: resolution.map(Into::into),
            decided_by_delegate: delegate.then(Uuid::new_v4),
            decided_at: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_wake_for_one_id_wakes_only_its_gate() {
        let waits = ApprovalWaits::poll_only(lazy_pool(), Duration::from_secs(3600));
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let (mut ha, mut hb) = (waits.register(a), waits.register(b));
        assert_eq!(waits.registered(), 2);
        waits.wake(a);
        let start = Instant::now();
        ha.wait(Duration::from_secs(3600)).await;
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "the woken gate returned at once"
        );
        let start = Instant::now();
        hb.wait(Duration::from_secs(3600)).await;
        assert!(
            start.elapsed() >= Duration::from_secs(3600),
            "the other gate waited out its poll"
        );
        drop((ha, hb));
        assert_eq!(waits.registered(), 0);
    }

    #[test]
    fn outcome_from_row_maps_delegate_operator_and_owner_denials() {
        use ApprovalState as S;
        let o = |state, res, delegate| outcome_from_row(&settled(state, res, delegate));
        assert_eq!(
            o("approved", Some("api"), false),
            Outcome {
                state: S::Approved,
                resolution: Resolution::Api,
                refusal: None
            }
        );
        assert_eq!(o("approved", Some("delegate"), true).refusal, None);
        assert_eq!(
            o("denied", Some("channel"), false).refusal,
            Some(Refusal::Declined)
        );
        assert_eq!(
            o("denied", Some("api"), false).refusal,
            Some(Refusal::Declined)
        );
        assert_eq!(
            o("denied", Some("admin"), false).refusal,
            Some(Refusal::OperatorDenied)
        );
        assert_eq!(
            o("denied", Some("delegate"), true),
            Outcome {
                state: S::Denied,
                resolution: Resolution::Delegate,
                refusal: Some(Refusal::DelegateDenied)
            }
        );
        assert_eq!(
            o("expired", Some("timeout"), false),
            Outcome {
                state: S::Expired,
                resolution: Resolution::Timeout,
                refusal: Some(Refusal::Expired)
            }
        );
        // A row cancelled by someone else (recovery, erase) was never approved.
        let c = o("cancelled", Some("coordinator_restart"), false);
        assert_eq!((c.state, c.refusal), (S::Cancelled, Some(Refusal::Expired)));
        // A stray value reads as cancelled, never as approved.
        assert_eq!(
            o("approvedish", None, false).refusal,
            Some(Refusal::Expired)
        );
        assert_eq!(outcome_metric(S::Approved), "approved");
        assert_eq!(outcome_metric(S::Denied), "denied");
        assert_eq!(outcome_metric(S::Expired), "expired");
        assert_eq!(outcome_metric(S::Cancelled), "cancelled");
        assert_eq!(outcome_metric(S::Refused), "refused");
    }

    #[test]
    fn a_vanished_row_reads_as_cancelled() {
        let o = outcome_from_row(&gone());
        assert_eq!(
            (o.state, o.resolution),
            (ApprovalState::Cancelled, Resolution::TurnCancelled)
        );
        assert!(o.refusal.is_some());
    }
}
