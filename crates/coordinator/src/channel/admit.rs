//! Admission of an admitted-message Inbound to its conversation slot (the `enter` match of `handle_inbound_body`, extracted; HA R7).
//!
//! Single mode keeps the in-memory slot: [`TurnControl::enter`] decides, and [`run_entered`] records the dedupe key and the turn row
//! AFTER the grant (`admit_turn`, so a failed row insert stays `KeyOnly`). Active mode decides in the database: [`enter_active`] admits
//! the row, the dedupe key and the queue position in one transaction ([`admit_active`]), so a row exists before the turn is granted
//! anywhere, and a queued turn waits in its row ([`DbWait`]). Both modes then run the same `accept`, `mark_queued`, `run_accepted` and
//! `run_dequeued` code.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn_slot::{admit_active, request_cancel_scope, Admit, CancelScope, Caps};

use super::sink::RegistryOutboundSink;
use super::{
    accept, admit_turn, gate, inflight, release_turn_and_seen, respond, respond_duplicate,
    run_accepted, run_dequeued, Accepted, Reply, Seen, CONVERSATION_BUSY_CODE,
    CONVERSATION_BUSY_MESSAGE, IDENTITY_UNAVAILABLE_CODE, IDENTITY_UNAVAILABLE_MESSAGE,
};
use crate::turn::control::{
    Admission, BusyReason, Entered, Grant, Owner, SlotGuard, SlotKey, Waiter, MAX_QUEUED_PER_KEY,
    MAX_QUEUED_PER_OWNER,
};
use crate::turn::db_slots::{DbSlots, DbWait};
use crate::turn::durable::{inbound_row, scrub_str, turn_uuid};
use crate::turn::TurnDeps;

/// How long `/stop` waits for its row flags; the local cancel stands whatever they do.
const STOP_FLAG_BOUND: Duration = Duration::from_secs(2);

/// Everything the admission and the run of one admitted message need, moved out of `handle_inbound_body`.
pub(super) struct Entering {
    pub deps: Arc<TurnDeps>,
    pub sink: Arc<RegistryOutboundSink>,
    pub instance_id: String,
    pub turn_id: String,
    pub conversation_ref: String,
    pub bound: Arc<AtomicBool>,
    pub m: Accepted,
    pub verified_hash: String,
    pub admitted: inflight::Admitted,
    pub slot: gate::SeqSlot,
}

/// What [`enter_active`] decided.
pub(super) enum ActiveEntry {
    /// The row is `running` and the in-memory slot is held.
    Running(SlotGuard),
    /// The row waits (`queued`), or is `running` while a local turn that just ended still holds the in-memory slot.
    Waiting(DbWait),
    /// The process drains: the row is stored `queued` with no admitter for a peer to run; nothing waits here (HA-D22).
    Handed,
    /// The dedupe key was already recorded: nothing was written.
    Duplicate,
    /// A queue cap refused it: nothing was written and the key is not recorded.
    Busy(BusyReason),
    /// The admission transaction failed (lock timeout, database error): nothing was recorded, nothing starts.
    Failed,
    /// The process is shutting down.
    Shutdown,
}

/// What a waiting message waits on.
enum Pending {
    Local(Waiter),
    Db(DbWait),
}

impl Pending {
    async fn wait(self) -> Grant {
        match self {
            Pending::Local(w) => w.wait().await,
            Pending::Db(w) => w.wait().await,
        }
    }
}

/// [`Entered`] and [`ActiveEntry`] in one shape for [`run_entered`].
enum Entry {
    Running(SlotGuard),
    Waiting(Pending),
    Handed,
    Duplicate,
    Busy(BusyReason),
    Failed,
    Shutdown,
}

impl From<Entered> for Entry {
    fn from(e: Entered) -> Entry {
        match e {
            Entered::Running(g) => Entry::Running(g),
            Entered::Queued(w) => Entry::Waiting(Pending::Local(w)),
            Entered::Duplicate => Entry::Duplicate,
            Entered::Busy(r) => Entry::Busy(r),
            Entered::Shutdown => Entry::Shutdown,
        }
    }
}

impl From<ActiveEntry> for Entry {
    fn from(e: ActiveEntry) -> Entry {
        match e {
            ActiveEntry::Running(g) => Entry::Running(g),
            ActiveEntry::Waiting(w) => Entry::Waiting(Pending::Db(w)),
            ActiveEntry::Handed => Entry::Handed,
            ActiveEntry::Duplicate => Entry::Duplicate,
            ActiveEntry::Busy(r) => Entry::Busy(r),
            ActiveEntry::Failed => Entry::Failed,
            ActiveEntry::Shutdown => Entry::Shutdown,
        }
    }
}

/// Admits the message to its conversation slot and runs it: through the database in active mode (a turn id that is a uuid, so it has
/// a row), through the in-memory slot otherwise.
pub(super) async fn admit_and_run(e: Entering) {
    let key = SlotKey::new(&e.instance_id, &e.conversation_ref);
    let admission = Admission {
        turn_id: e.turn_id.clone(),
        owner: e.m.owner.clone(),
        idempotency_key: e.m.idem.clone(),
    };
    let slots = e
        .deps
        .turn_control
        .db_slots()
        .filter(|_| turn_uuid(&e.turn_id).is_some());
    match slots {
        Some(slots) => {
            let entry = enter_active(&e, slots, key, admission).await;
            run_entered(e, entry.into(), true).await
        }
        None => {
            let entry = e.deps.turn_control.enter(key, admission);
            run_entered(e, entry.into(), false).await
        }
    }
}

/// One transaction through [`admit_active`]: the dedupe key, the caps and the row commit together (a failed transaction records
/// nothing and fails closed). A `running` row is then entered into the in-memory slot as granted; a `queued` one waits in the database.
async fn enter_active(
    e: &Entering,
    slots: &Arc<DbSlots>,
    key: SlotKey,
    adm: Admission,
) -> ActiveEntry {
    let control = &e.deps.turn_control;
    let Some(id) = turn_uuid(&e.turn_id) else {
        return ActiveEntry::Failed;
    };
    if control.is_shut_down() {
        return ActiveEntry::Shutdown;
    }
    // Counted before the drain flag is read: a drain that has already cleared once waits for this admission (HA-D22).
    let _in_flight = control.admissions_in_flight();
    let me = e.deps.background.instance_id();
    let mut row = inbound_row(
        me,
        id,
        &e.instance_id,
        &e.conversation_ref,
        e.m.principal.0,
        &e.m.to_payload(&e.verified_hash),
    );
    // A message admitted while the process drains is claimable by any replica: the drain clears `admitted_by` once more after every
    // admission that started before the flag has finished.
    let handed = control.is_draining();
    row.admitted_by = (!control.is_shut_down() && !handed).then_some(me);
    let caps = Caps {
        per_key: MAX_QUEUED_PER_KEY as i64,
        per_owner: MAX_QUEUED_PER_OWNER as i64,
        // Stored `queued` even when the key is free: a draining replica runs nothing new.
        force_queued: handed,
    };
    // Listed as waited before the commit: no sweep may see the committed row without a waiter.
    let listed = slots.listed(id);
    let admitted = async {
        let mut tx = e.deps.pool.begin().await?;
        let out = admit_active(&mut tx, e.m.idem.as_deref(), &row, caps).await?;
        control.admission_pause_point().await;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(out)
    }
    .await;
    match admitted {
        Ok(Admit::Running) => granted_locally(e, slots, key, adm).await,
        Ok(Admit::Queued { .. }) if handed => ActiveEntry::Handed,
        Ok(Admit::Queued { .. }) => ActiveEntry::Waiting(DbWait::listed_row(
            slots.clone(),
            control.clone(),
            (key, Fence::fresh(id, me), adm),
            listed,
        )),
        Ok(Admit::Duplicate) => {
            tracing::debug!(instance_id = %e.instance_id, dedupe_key = ?e.m.idem, "dropping duplicate inbound delivery");
            ActiveEntry::Duplicate
        }
        Ok(Admit::QueueFull) => ActiveEntry::Busy(BusyReason::QueueFull),
        Ok(Admit::OwnerCap) => ActiveEntry::Busy(BusyReason::OwnerCap),
        // The admission lock was not free within its 2 s wait (`lock_timeout`): the key is busy, not the identity unavailable.
        Err(err) if is_lock_timeout(&err) => {
            tracing::info!(instance_id = %e.instance_id, "inbound admission lock wait timed out");
            ActiveEntry::Busy(BusyReason::Busy)
        }
        Err(err) => {
            // Fail closed: an inbound whose admission cannot be proven new and recorded must not start a turn.
            tracing::error!(error = %err, instance_id = %e.instance_id, "inbound admission failed");
            ActiveEntry::Failed
        }
    }
}

/// SQLSTATE 55P03: the `lock_timeout` of the admission lock wait fired.
fn is_lock_timeout(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|d| d.code())
        .is_some_and(|c| c == "55P03")
}

/// The row is `running`: take the in-memory slot as granted. A local turn that has ended its row but not yet released its slot
/// makes this a wait for it (the row stays `running`).
async fn granted_locally(
    e: &Entering,
    slots: &Arc<DbSlots>,
    key: SlotKey,
    adm: Admission,
) -> ActiveEntry {
    let control = &e.deps.turn_control;
    match control.enter_granted(key, adm) {
        Entered::Running(guard) => {
            slots.gate_flag(control, guard.turn_id()).await;
            ActiveEntry::Running(guard)
        }
        Entered::Queued(waiter) => {
            ActiveEntry::Waiting(DbWait::local(slots.clone(), control.clone(), waiter))
        }
        Entered::Shutdown => ActiveEntry::Shutdown,
        // `enter_granted` never answers these; fail closed rather than run a turn nobody holds the slot for, and release the row and
        // key so no `running` row is stranded.
        Entered::Duplicate | Entered::Busy(_) => {
            release_turn_and_seen(&e.deps, &e.instance_id, &e.turn_id, &e.m.idem).await;
            ActiveEntry::Failed
        }
    }
}

/// Single mode records the dedupe key and the row now (`admit_turn`, after the grant); an active-mode admission recorded both with the
/// row already.
#[allow(clippy::too_many_arguments)]
async fn record(
    recorded: bool,
    deps: &TurnDeps,
    instance_id: &str,
    turn_id: &str,
    conversation_ref: &str,
    m: &Accepted,
    verified_hash: &str,
    running: bool,
) -> Seen {
    if recorded {
        return Seen::Proceed;
    }
    admit_turn(
        deps,
        instance_id,
        turn_id,
        conversation_ref,
        m,
        verified_hash,
        running,
    )
    .await
}

/// Answers or runs the message according to how it entered. `recorded`: the dedupe key and the row exist already (active mode).
async fn run_entered(e: Entering, entry: Entry, recorded: bool) {
    let Entering {
        deps,
        sink,
        instance_id,
        turn_id,
        conversation_ref,
        bound,
        m,
        verified_hash,
        mut admitted,
        slot,
    } = e;
    let seen = |running| {
        record(
            recorded,
            &deps,
            &instance_id,
            &turn_id,
            &conversation_ref,
            &m,
            &verified_hash,
            running,
        )
    };
    match entry {
        // Dropped before any turn exists (spec D3), but answered: Start (with the replay's key) + End `duplicate_delivery`.
        Entry::Duplicate => {
            tracing::debug!(
                instance_id = %instance_id,
                conversation_ref = ?conversation_ref,
                "dropping an inbound whose idempotency key is already running or queued"
            );
            respond_duplicate(&sink, &instance_id, &turn_id, &conversation_ref, &bound).await;
        }
        Entry::Shutdown => {
            // The coordinator is shutting down: nothing new is admitted (generic wire text). An active-mode row exists already: it
            // and its dedupe key are released so the adapter's replay is not dropped.
            if recorded {
                release_turn_and_seen(&deps, &instance_id, &turn_id, &m.idem).await;
            }
            respond(
                &sink,
                &instance_id,
                &turn_id,
                &conversation_ref,
                &bound,
                Reply::Error {
                    code: crate::turn::TURN_ERROR_CODE,
                    message: crate::turn::TURN_ERROR_MESSAGE,
                },
            )
            .await;
        }
        Entry::Failed => {
            respond(
                &sink,
                &instance_id,
                &turn_id,
                &conversation_ref,
                &bound,
                Reply::Error {
                    code: IDENTITY_UNAVAILABLE_CODE,
                    message: IDENTITY_UNAVAILABLE_MESSAGE,
                },
            )
            .await;
        }
        Entry::Busy(reason) => {
            // One wire text for every cause; the cause goes to the log only.
            tracing::info!(
                instance_id = %instance_id,
                conversation_ref = ?conversation_ref,
                reason = ?reason,
                "refusing an inbound: conversation busy"
            );
            respond(
                &sink,
                &instance_id,
                &turn_id,
                &conversation_ref,
                &bound,
                Reply::Error {
                    code: CONVERSATION_BUSY_CODE,
                    message: CONVERSATION_BUSY_MESSAGE,
                },
            )
            .await;
        }
        Entry::Running(guard) => match seen(true).await {
            // The key was recorded by an earlier delivery (spec R6): answered with Start + End `duplicate_delivery`.
            Seen::Duplicate => {
                respond_duplicate(&sink, &instance_id, &turn_id, &conversation_ref, &bound).await;
            }
            Seen::Failed => {
                respond(
                    &sink,
                    &instance_id,
                    &turn_id,
                    &conversation_ref,
                    &bound,
                    Reply::Error {
                        code: IDENTITY_UNAVAILABLE_CODE,
                        message: IDENTITY_UNAVAILABLE_MESSAGE,
                    },
                )
                .await;
            }
            Seen::Proceed => {
                accept(&sink, &instance_id, &turn_id, &conversation_ref, &bound).await;
                admitted.fire();
                // E16: a roster behind this Inbound waits for `run_accepted` to ensure the conversation row.
                let ensure = slot.begin_ensure();
                drop(slot);
                run_accepted(
                    &deps,
                    &sink,
                    &instance_id,
                    &turn_id,
                    conversation_ref,
                    m,
                    guard,
                    Some(ensure),
                )
                .await;
            }
        },
        Entry::Handed => {
            // The row is durable and queued with no admitter: a peer claims and runs it. Answered as a queued message; nothing waits here.
            sink.mark_queued(&turn_id);
            accept(&sink, &instance_id, &turn_id, &conversation_ref, &bound).await;
            admitted.fire();
        }
        Entry::Waiting(waiter) => {
            // #171: the key is recorded BEFORE the queued Start goes out, so a Start (queued or running) always
            // means the dedupe key is durable. Whatever ends the wait without the turn running releases it again
            // (a cancel keeps it: R5). The waiter is dropped first on a duplicate/failure, which removes its queue entry.
            match seen(false).await {
                Seen::Duplicate => {
                    drop(waiter);
                    respond_duplicate(&sink, &instance_id, &turn_id, &conversation_ref, &bound)
                        .await;
                    return;
                }
                Seen::Failed => {
                    drop(waiter);
                    respond(
                        &sink,
                        &instance_id,
                        &turn_id,
                        &conversation_ref,
                        &bound,
                        Reply::Error {
                            code: IDENTITY_UNAVAILABLE_CODE,
                            message: IDENTITY_UNAVAILABLE_MESSAGE,
                        },
                    )
                    .await;
                    return;
                }
                Seen::Proceed => {}
            }
            sink.mark_queued(&turn_id);
            accept(&sink, &instance_id, &turn_id, &conversation_ref, &bound).await;
            admitted.fire();
            drop(slot);
            // DEQUEUE: wait for the slot (FIFO), then the same gates and run as a recovered row (`run_dequeued`).
            let grant = waiter.wait().await;
            run_dequeued(
                &deps,
                &sink,
                &instance_id,
                &turn_id,
                conversation_ref,
                m,
                &verified_hash,
                grant,
            )
            .await;
        }
    }
}

/// `/stop`: flags every unfinished turn of `owner` on the conversation (running and queued, on any replica) as cancel-requested by the
/// owner, in one transaction, waiting at most [`STOP_FLAG_BOUND`]. The caller's local cancel stands whatever this does: a failed or
/// timed-out write is logged and counts as none flagged. An anonymous owner matches only the rows of its own subject.
pub(super) async fn flag_owner_turns(
    deps: &TurnDeps,
    instance_id: &str,
    conversation_ref: &str,
    owner: &Owner,
) -> usize {
    let (principal, subject) = owner.parts();
    let subject = subject.map(scrub_str);
    let conversation_ref = scrub_str(conversation_ref);
    let flagged = async {
        let mut tx = deps.pool.begin().await?;
        let ids = request_cancel_scope(
            &mut tx,
            CancelScope::Owner {
                instance: instance_id,
                conversation_ref: &conversation_ref,
                principal: principal.0,
                subject: subject.as_deref(),
            },
            Some(principal.0),
        )
        .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>(ids.len())
    };
    match tokio::time::timeout(STOP_FLAG_BOUND, flagged).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, instance_id = %instance_id, "flagging the owner's turns for /stop failed; the local cancel stands");
            0
        }
        Err(_) => {
            tracing::warn!(instance_id = %instance_id, "flagging the owner's turns for /stop timed out; the local cancel stands");
            0
        }
    }
}
