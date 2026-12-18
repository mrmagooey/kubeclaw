//! The database half of the conversation slot (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9; R7). In active mode a queued turn
//! waits in its `turn` row, not in [`TurnControl`]'s in-memory queue: [`DbSlots::wait`] promotes it by compare-and-set when it becomes
//! the head of its key and no row of the key runs, then enters the in-memory slot through [`TurnControl::enter_granted`]. A wait is a
//! pass of reads and writes against the row followed by a sleep that a `kc_queue` signal of its key, a `kc_cancel` signal of its turn
//! or its own poll ends, so a lost notify or a dead dispatcher costs latency only.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::fence::{Fence, FenceError};
use kubeclaw_store::turn::{self as store, EndReason, TurnState};
use kubeclaw_store::turn_slot::{key_hash, promote, Promote};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

use super::control::{Admission, Canceller, Denied, Entered, Grant, SlotKey, TurnControl, Waiter};
use super::durable::{turn_uuid, LEASE};
use crate::signal_bus::{CancelTopic, QueueTopic, SignalBus, Subscription};
use crate::signal_keyed::KeyedWaiters;
use crate::supervise::{FailureEpisode, Transition};

type Subs = (Subscription<QueueTopic>, Subscription<CancelTopic>);

/// Waits for queued rows of this replica to become promotable.
pub struct DbSlots {
    pool: PgPool,
    poll: Duration,
    queue: Arc<KeyedWaiters<String>>,
    cancel: Arc<KeyedWaiters<Uuid>>,
    waiting: AtomicUsize,
    /// The turn ids a [`wait`](Self::wait) is running for (see [`Self::is_waiting`]).
    waiting_ids: Arc<Mutex<HashSet<Uuid>>>,
    passes: AtomicUsize,
    /// Taken by [`start`](Self::start).
    subs: Mutex<Option<Subs>>,
    dispatchers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

/// Counts one waiter in [`DbSlots::waiting`] for as long as it lives.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(n: &'a AtomicUsize) -> Self {
        n.fetch_add(1, Ordering::SeqCst);
        Waiting(n)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Lists a turn id in [`DbSlots::waiting_ids`] for as long as it lives, whatever way its wait ends (return, cancel, abort). Taken
/// before an admission commits ([`DbSlots::listed`]) and moved into the wait, so the orphan sweep never sees a row without it.
pub struct WaitingId(Arc<Mutex<HashSet<Uuid>>>, Uuid);

impl WaitingId {
    fn new(ids: &Arc<Mutex<HashSet<Uuid>>>, id: Uuid) -> Self {
        ids.lock().unwrap_or_else(|e| e.into_inner()).insert(id);
        WaitingId(ids.clone(), id)
    }
}

impl Drop for WaitingId {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.1);
    }
}

impl DbSlots {
    /// A waiter set subscribed to `bus` (so no signal after this call is missed) whose dispatchers are not running yet: the process
    /// shutdown handle exists only once it serves ([`start`](Self::start)). Until then every waiter runs on its poll.
    pub fn unstarted(pool: PgPool, bus: &Arc<SignalBus>, poll: Duration) -> Arc<DbSlots> {
        Arc::new(DbSlots {
            pool,
            poll,
            queue: KeyedWaiters::new(),
            cancel: KeyedWaiters::new(),
            waiting: AtomicUsize::new(0),
            waiting_ids: Arc::new(Mutex::new(HashSet::new())),
            passes: AtomicUsize::new(0),
            subs: Mutex::new(Some((bus.subscribe(), bus.subscribe()))),
            dispatchers: Mutex::new(Vec::new()),
        })
    }

    /// [`unstarted`](Self::unstarted) and [`start`](Self::start).
    pub fn new(
        pool: PgPool,
        bus: &Arc<SignalBus>,
        poll: Duration,
        shutdown: Shutdown,
    ) -> Arc<DbSlots> {
        let slots = Self::unstarted(pool, bus, poll);
        slots.start(shutdown);
        slots
    }

    /// Starts the two dispatchers (one plain task each, no loop name). Idempotent.
    pub fn start(&self, shutdown: Shutdown) {
        let Some((queue, cancel)) = self.subs.lock().unwrap_or_else(|e| e.into_inner()).take()
        else {
            return;
        };
        let tasks = vec![
            self.queue
                .spawn_dispatch(queue, |hash| hash.clone(), self.poll, shutdown.clone()),
            self.cancel
                .spawn_dispatch(cancel, |id| *id, self.poll, shutdown),
        ];
        *self.dispatchers.lock().unwrap_or_else(|e| e.into_inner()) = tasks;
    }

    /// Aborts the dispatchers (tests: a dead dispatcher costs latency only).
    #[doc(hidden)]
    pub fn abort_dispatchers(&self) {
        for t in self
            .dispatchers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            t.abort();
        }
    }

    /// The pool the waiter reads and writes through (maintenance slots use it too).
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Turns waiting for their key's slot in the database (the queued gauge adds them).
    pub fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    /// The turn ids a wait is running for right now: a `queued` row of this process that is NOT in this list has no waiter (its task
    /// was aborted or lost), so nothing will ever promote or end it (the orphan sweep ends it).
    pub fn waiting_ids(&self) -> Vec<Uuid> {
        self.waiting_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// Lists `turn` as waited from now until the returned handle drops: taken BEFORE the admission of a queued row commits and moved
    /// into its [`DbWait`], so no sweep sees the committed row without a waiter (R7 carry).
    pub fn listed(&self, turn: Uuid) -> WaitingId {
        WaitingId::new(&self.waiting_ids, turn)
    }

    /// Whether a wait is running for `id` right now.
    pub fn is_waiting(&self, id: Uuid) -> bool {
        self.waiting_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&id)
    }

    /// Read-and-promote passes finished so far (tests: "the first pass ran" without a sleep).
    #[doc(hidden)]
    pub fn passes(&self) -> usize {
        self.passes.load(Ordering::SeqCst)
    }

    /// Wakes every waiter (process shutdown: each sees the flag on its next pass).
    pub fn wake_all(&self) {
        self.queue.wake_all();
        self.cancel.wake_all();
    }

    /// Waits until the queued row of `f` is promoted and enters the in-memory slot, or says why it will not run. Subscribe-then-read:
    /// both handles are registered before the first pass, so a change between registering and the first read is served by that read.
    /// The pool is used per pass and never held across a wait.
    pub async fn wait(
        self: &Arc<Self>,
        control: &Arc<TurnControl>,
        key: SlotKey,
        f: Fence,
        adm: Admission,
    ) -> Grant {
        let listed = self.listed(f.turn);
        self.wait_listed(listed, control, key, f, adm).await
    }

    /// [`wait`](Self::wait) for a row already listed through [`listed`](Self::listed).
    pub async fn wait_listed(
        self: &Arc<Self>,
        _listed: WaitingId,
        control: &Arc<TurnControl>,
        key: SlotKey,
        f: Fence,
        adm: Admission,
    ) -> Grant {
        let _counted = Waiting::new(&self.waiting);
        let mut queue = self
            .queue
            .register(key_hash(&key.channel_instance, &key.conversation_ref));
        let mut cancel = self.cancel.register(f.turn);
        let mut episode = FailureEpisode::default();
        loop {
            if control.is_shut_down() {
                return Err(Denied::Shutdown);
            }
            let done = self.pass(control, &key, &f, &adm, &mut episode).await;
            self.passes.fetch_add(1, Ordering::SeqCst);
            if let Some(done) = done {
                return done;
            }
            tokio::select! { _ = queue.wait(self.poll) => {}, _ = cancel.wait(self.poll) => {} }
        }
    }

    /// One read-and-promote pass: `Some` when the wait is over.
    async fn pass(
        self: &Arc<Self>,
        control: &Arc<TurnControl>,
        key: &SlotKey,
        f: &Fence,
        adm: &Admission,
        episode: &mut FailureEpisode,
    ) -> Option<Grant> {
        // Once the shutdown flag is seen no row is promoted: it stays queued for the next process's recovery.
        if control.is_shut_down() {
            return Some(Err(Denied::Shutdown));
        }
        // A pass already past this check can still promote: the row then goes `running` here with its admitter intact, which is safe
        // (the drain waits for running turns, and the invariant is only that no QUEUED row keeps `admitted_by = me`).
        if control.is_draining() {
            return self.drain_pass(f).await;
        }
        let promoted = promote(&self.pool, f, LEASE).await;
        if promoted.is_ok() && episode.observe(false) == Transition::Recovered {
            tracing::info!(turn_id = %f.turn, "promoting a queued turn works again");
        }
        match promoted {
            Ok(Promote::Promoted) => Some(self.take_slot(control, key, adm).await),
            Ok(Promote::NotYet) => None,
            Ok(Promote::Cancelled { by }) => {
                let canceller = canceller_of(by, adm.owner.principal(), &key.channel_instance);
                self.end_cancelled(f, canceller).await
            }
            Ok(Promote::Ended | Promote::Fenced) => Some(Err(Denied::Fenced)),
            // One warn per failure episode of this wait (a database outage would otherwise log once per poll per waiter).
            Err(e) => {
                if episode.observe(true) == Transition::Failed {
                    tracing::warn!(error = %e, turn_id = %f.turn, "promoting a queued turn failed; the next pass retries");
                } else {
                    tracing::debug!(error = %e, turn_id = %f.turn, "promoting a queued turn failed again; the next pass retries");
                }
                None
            }
        }
    }

    /// The pass of a waiter on a draining replica (HA-D22): nothing is promoted (a peer claims the row, the drain cleared its admitter).
    /// Over once the row has ended or another owner or execution holds it.
    async fn drain_pass(&self, f: &Fence) -> Option<Grant> {
        match store::get(&self.pool, f.turn).await {
            Ok(Some(r)) if r.state != TurnState::Ended && Fence::of(&r) == *f => None,
            Ok(_) => Some(Err(Denied::Fenced)),
            Err(e) => {
                tracing::debug!(error = %e, turn_id = %f.turn, "reading a queued turn during the drain failed; the next pass retries");
                None
            }
        }
    }

    /// A waiter dropped between `Promoted` and this entry (its task aborted or panicked) leaves a `running` row with no in-memory
    /// turn: the row's lease lapses and recovery settles it.
    ///
    /// The row is `running` under this fence: take the in-memory slot (waiting for a local turn that has not released it yet) and
    /// check the cancel flag once the turn is registered.
    async fn take_slot(
        self: &Arc<Self>,
        control: &Arc<TurnControl>,
        key: &SlotKey,
        adm: &Admission,
    ) -> Grant {
        let admission = Admission {
            turn_id: adm.turn_id.clone(),
            owner: adm.owner.clone(),
            idempotency_key: adm.idempotency_key.clone(),
        };
        let guard = match control.enter_granted(key.clone(), admission) {
            Entered::Running(guard) => guard,
            Entered::Queued(waiter) => match waiter.wait().await {
                Ok(guard) => guard,
                // The caller's cancelled arm ends the row under its fence, audits it and sends the coded End: a failed write
                // here must not become a silent drop, so nothing is written in this arm.
                Err(Denied::Cancelled(by)) => return Err(Denied::Cancelled(by)),
                Err(other) => return Err(other),
            },
            Entered::Shutdown => return Err(Denied::Shutdown),
            Entered::Duplicate | Entered::Busy(_) => return Err(Denied::Fenced),
        };
        self.gate_flag(control, guard.turn_id()).await;
        Ok(guard)
    }

    /// Ends the row `cancelled` under the fence. `Some(Err(Cancelled))` when this call ended it, `Some(Err(Fenced))` when another
    /// holder has the row (nothing written), `None` when the write failed (the next pass sees the flag again).
    async fn end_cancelled(&self, f: &Fence, by: Canceller) -> Option<Grant> {
        match store::end(&self.pool, f, EndReason::Cancelled).await {
            Ok(_) => Some(Err(Denied::Cancelled(by))),
            Err(FenceError::Fenced | FenceError::TimedOut(_)) => Some(Err(Denied::Fenced)),
            Err(FenceError::Db(e)) => {
                tracing::warn!(error = %e, turn_id = %f.turn, "ending a cancelled queued turn failed; the next pass retries");
                None
            }
        }
    }

    /// After a turn registered in memory: a cancel flag written between its promotion (or admission) and now has no token to reach,
    /// so read the flag once and cancel the turn through `control` when it is set. The cancel poll is the backstop.
    pub async fn gate_flag(&self, control: &Arc<TurnControl>, turn_id: &str) {
        let Some(id) = turn_uuid(turn_id) else { return };
        match store::get(&self.pool, id).await {
            Ok(Some(row)) if row.state != TurnState::Ended && row.cancel_requested_at.is_some() => {
                let by = canceller_of(
                    row.cancel_requested_by,
                    PrincipalId(row.principal_id),
                    &row.channel_instance_id,
                );
                control.cancel_turn(turn_id, by);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %e, turn_id, "reading the cancel flag of a registered turn failed; the cancel poll is the backstop")
            }
        }
    }
}

/// A turn's claim on its conversation slot, held until it is awaited ([`wait`](Self::wait)): either a `queued` row waiting its turn in
/// the database, or a `running` row granted at admission whose in-memory slot a local turn that just ended still holds. Nothing is
/// registered (no waiter, no counter) before the wait starts; a dropped claim leaves its row to the lease and recovery.
pub enum DbWait {
    Row(Box<RowWait>),
    Local(Box<LocalWait>),
}

pub struct RowWait {
    slots: Arc<DbSlots>,
    control: Arc<TurnControl>,
    key: SlotKey,
    fence: Fence,
    adm: Admission,
    listed: WaitingId,
}

pub struct LocalWait {
    slots: Arc<DbSlots>,
    control: Arc<TurnControl>,
    waiter: Waiter,
}

impl DbWait {
    /// The wait of a `queued` row held under `fence` ([`DbSlots::wait`]); the row is listed as waited from now on.
    pub fn row(
        slots: Arc<DbSlots>,
        control: Arc<TurnControl>,
        key: SlotKey,
        fence: Fence,
        adm: Admission,
    ) -> DbWait {
        let listed = slots.listed(fence.turn);
        Self::listed_row(slots, control, (key, fence, adm), listed)
    }

    /// [`row`](Self::row) for a row listed earlier through [`DbSlots::listed`] (before its admission committed).
    pub fn listed_row(
        slots: Arc<DbSlots>,
        control: Arc<TurnControl>,
        (key, fence, adm): (SlotKey, Fence, Admission),
        listed: WaitingId,
    ) -> DbWait {
        DbWait::Row(Box::new(RowWait {
            slots,
            control,
            key,
            fence,
            adm,
            listed,
        }))
    }

    /// The wait of a `running` row for the local slot: `waiter` came from [`TurnControl::enter_granted`].
    pub fn local(slots: Arc<DbSlots>, control: Arc<TurnControl>, waiter: Waiter) -> DbWait {
        DbWait::Local(Box::new(LocalWait {
            slots,
            control,
            waiter,
        }))
    }

    /// Resolves with the slot, or why the turn will not run (see [`Grant`]). A granted turn has had its cancel flag read once.
    pub async fn wait(self) -> Grant {
        match self {
            DbWait::Row(w) => {
                let RowWait {
                    slots,
                    control,
                    key,
                    fence,
                    adm,
                    listed,
                } = *w;
                slots.wait_listed(listed, &control, key, fence, adm).await
            }
            DbWait::Local(w) => {
                let LocalWait {
                    slots,
                    control,
                    waiter,
                } = *w;
                let guard = waiter.wait().await?;
                slots.gate_flag(&control, guard.turn_id()).await;
                Ok(guard)
            }
        }
    }
}

/// Who a cancel flag names: the turn's own principal, another principal (an admin), or nobody (a channel or system cancel).
pub(crate) fn canceller_of(by: Option<Uuid>, principal: PrincipalId, instance: &str) -> Canceller {
    match by {
        Some(id) if id == principal.0 => Canceller::Principal(principal),
        Some(id) => Canceller::Admin(PrincipalId(id)),
        None => Canceller::Channel(instance.to_string()),
    }
}
