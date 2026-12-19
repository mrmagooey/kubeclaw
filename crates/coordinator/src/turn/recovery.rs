//! Restart recovery of durable turn rows (docs/specs/2026-11-30-v2-durable-turns.md T5-T8, T15).
//!
//! [`recover_pass`] claims the unfinished `turn` rows a DEAD owner left, and the rows whose lease lapsed whatever their owner
//! (`kubeclaw_store::turn::claim_recoverable_excluding`: `FOR UPDATE SKIP LOCKED`, never this process's own), in batches of
//! `CLAIM_BATCH` rows, one transaction per batch. Who is dead is decided by `dead_owner::dead_owners` at the top of every claim attempt:
//! an owner with no live `coordinator_instance` row, or one whose row still reads alive but whose instance lock is free. A live owner's
//! row with a fresh lease is never claimed. Each claimed row is settled:
//!
//! * `queued` inbound, young enough (`KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`): taken over (owner and lease) and, after the commit, admitted
//!   to the `TurnControl` in `created_at` order through `enter_recovered` (per-key FIFO and cap, no owner cap) and run by a detached task
//!   through the SAME function the live waiter path uses after its wait (`channel::run_recovered_inbound` -> `run_dequeued`: the three
//!   dequeue gates, then `run_accepted` under the ORIGINAL turn id). A key whose queue is full ends `expired`.
//! * `queued` older than the max age, or `0` (never resume): ended `expired`, with a coded End.
//! * `running` (any kind), on EVERY pass: decided by `resume_decide::decide`; continued from its durable transcript
//!   (`take_over_for_resume` plus a slot reserved through `enter_recovered`) or ended `interrupted`, its history healed and its pending
//!   approvals cancelled (in the claim transaction, resumed or not), then a coded End. A follow-up's task is still `pending` and the
//!   delivery loop redelivers it as a new turn.
//!
//! After the batches, `approval_request::cancel_pending_for_dead_owners` cancels the pending approvals of every dead owner's turns and
//! agent runs, and the unattributable leftovers once they are stale. A replica without a session on a row's channel instance waits one
//! stagger (`dead_owner::ClaimPreference`) before it claims the row, except in the startup pass.
//!
//! [`recover_startup`] is the process's first pass (docs/specs/2026-12-01-v2-turn-resume.md sections 7 to 9): the same claim with the
//! larger limit and the retries. Phase 1 is database work only and fires the scheduler's gate on EVERY exit; phase 2 starts the detached
//! runs first, then heals and sends the Ends, in the background. [`recover_claims`] is the claim-only pass of the 5 s active-mode tick.
//!
//! The full periodic pass also sweeps orphans (`sweep_orphans`): a `running` row of THIS process that no live turn holds, at two consecutive
//! passes, ends `interrupted` and is healed; the coded End goes only for a row recovery took over (`resume_count > 0`, a takeover whose run
//! never started), never for a normal turn whose End already went out and whose end write was lost. A failed write on a taken-over row parks it under the nil owner (`store::release_for_reclaim`) so the next
//! pass claims it.
//!
//! Per-row writes run in a savepoint of the batch's transaction: a row whose writes fail is logged (its id only) and rolled back alone,
//! the rows behind it are still settled in the same pass, and it is retried by the next one. An interrupted turn's history is healed
//! AFTER the commit, holding the conversation's slot (a live turn there means the heal is skipped: its own `tool_use` may be unanswered).
//!
//! Every End is sent only AFTER the database transaction commits, through `RegistryOutboundSink::end_recovered`, and `end_routed_at` is
//! set once the End path took it. Nothing here changes what a live turn does.

use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::FutureExt;
use kubeclaw_proto::channel::Error as WireError;
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{self as store, EndReason, ResumeRecord, TurnKind, TurnRow, TurnState};
use sqlx::{Acquire, PgPool};
use uuid::Uuid;

use super::claim_gate::{ReplicaVersion, VersionGate};
use super::control::{Admission, Entered, Owner, SlotKey};
use super::dead_owner::{dead_owners, ClaimPreference, LockProbe, NoProbe, CLAIM_STAGGER};
use super::durable::{InboundTurnPayload, Phase1Signal, LEASE};
use super::metrics::{note_recovered, note_resume};
use super::resume::ResumedTurn;
use super::resume_decide::{decide, DbFacts, Outcome, ResumeCfg};
use super::TurnDeps;
use crate::channel::registry::RouteOutcome;
use crate::channel::sink::RegistryOutboundSink;
use crate::channel::Dequeued;

/// The most rows one pass claims.
pub const CLAIM_LIMIT: i64 = 100;
/// The most rows the startup pass claims (spec 7); a row beyond it is settled by the periodic pass (`interrupted`).
pub const STARTUP_CLAIM_LIMIT: i64 = 1000;
/// The most rows one claim transaction locks (`FOR UPDATE`): a pass claims, decides and commits in batches of this size, so the row
/// locks are not held across the decisions of up to [`STARTUP_CLAIM_LIMIT`] rows.
pub const CLAIM_BATCH: i64 = 50;
/// How many times the startup pass retries a failed claim (a claim transaction error, or a row left by a failed fact read) before it
/// gives the rest to the periodic pass (S3-2). The waits double from [`STARTUP_RETRY_BASE`]: 1 s, 2 s, 4 s.
pub const STARTUP_CLAIM_RETRIES: u32 = 3;
/// The first wait before a startup claim retry.
pub const STARTUP_RETRY_BASE: Duration = Duration::from_secs(1);
/// How often the `turn_recovery` loop runs a FULL pass (claim plus orphan sweep; the startup pass runs from `serve`). The sweep's
/// two-pass confirmation must not tighten, so a faster tick runs [`recover_claims`] in between.
pub const FULL_PASS_EVERY: Duration = Duration::from_secs(30);
/// The loop's tick in active mode: a claim-only pass every 5 s, so a dead peer's turns are recovered promptly (HA-D5).
pub const RECOVERY_TICK_ACTIVE: Duration = Duration::from_secs(5);

/// The wire code of every End recovery sends (a string; the proto has no enum for it).
pub const RESTARTED_CODE: &str = "coordinator_restarted";
/// Text of the End of a running turn that was cut.
pub const INTERRUPTED_MESSAGE: &str =
    "This turn was interrupted by a coordinator restart; it may have partly completed. Send it again if needed.";
/// Text of the End of a queued turn that was not resumed.
pub const EXPIRED_MESSAGE: &str =
    "This message was not started before a coordinator restart; send it again.";

/// What recovery needs. Cheap to clone.
#[derive(Clone)]
pub struct Recovery {
    pub deps: Arc<TurnDeps>,
    /// The process's shared sink (`wiring.sink`, the same value as `deps.outbound`).
    pub sink: Arc<RegistryOutboundSink>,
    /// `KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`; zero = never resume a queued turn.
    pub max_age: Duration,
    /// The resume bounds of [`recover_startup`] (`KUBECLAW_TURN_MAX_RESUMES`, `KUBECLAW_TURN_RESUME_MAX_AGE_SECS`).
    pub resume: ResumeCfg,
    /// How dead owners are told and who claims first (see [`ClaimPolicy`]).
    pub claims: ClaimPolicy,
    /// The orphan sweep's memory: the rows of this process that no live turn held at the previous periodic pass (shared by clones).
    orphan_seen: Arc<Mutex<HashSet<Uuid>>>,
    /// False between [`Self::await_startup`] and the return of [`recover_startup`]: [`recover_pass`] does nothing meanwhile, so the
    /// periodic loop (started once the 30 s cap fired the gate) cannot claim a foreign `running` row the startup pass has not reached
    /// yet and end it `interrupted` instead of resuming it. True from construction (a caller that never runs a startup pass).
    startup_done: Arc<AtomicBool>,
    /// Test hook of the orphan sweep: runs between its listing and the write of each confirmed row.
    #[doc(hidden)]
    pub sweep_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Test hook of a resumed run: called inside the run's panic guard before the turn body, so a hook that panics exercises the panic arm.
    #[doc(hidden)]
    pub resume_fault: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Test hook of the claim: called before every claim transaction; `true` makes that claim fail as a database error would.
    #[doc(hidden)]
    pub claim_fault: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    /// Test hook: every claim batch parks after its drain check, before its transaction: `(reached, release)` (`notify_one` both).
    #[doc(hidden)]
    pub claim_pause: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    /// The first wait before a startup claim retry (doubles each retry); tests shorten it.
    #[doc(hidden)]
    pub retry_base: Duration,
}

/// Sets the flag on every exit of [`recover_startup`] (return, error or panic).
struct StartupDone(Arc<AtomicBool>);

impl Drop for StartupDone {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Recovery {
    /// `sink` must be the value `deps.outbound` was built from (`wiring.sink`): the two references are one sink, seen once as the
    /// trait object the turn code sends through and once as the concrete type recovery's End path needs.
    pub fn new(deps: Arc<TurnDeps>, sink: Arc<RegistryOutboundSink>, max_age: Duration) -> Self {
        debug_assert!(
            std::ptr::eq(
                Arc::as_ptr(&deps.outbound).cast::<()>(),
                Arc::as_ptr(&sink).cast::<()>()
            ),
            "Recovery's sink must be the process's shared sink (deps.outbound)"
        );
        Self {
            deps,
            sink,
            max_age,
            // Resume off until `with_resume` says otherwise: every running row ends `interrupted`, and a caller that only runs a pass needs
            // no knobs.
            resume: ResumeCfg {
                max_resumes: 0,
                max_age: Duration::from_secs(3600),
            },
            claims: ClaimPolicy::local(),
            orphan_seen: Arc::default(),
            startup_done: Arc::new(AtomicBool::new(true)),
            sweep_hook: None,
            resume_fault: None,
            claim_fault: None,
            claim_pause: None,
            retry_base: STARTUP_RETRY_BASE,
        }
    }

    /// Makes [`recover_pass`] a no-op until [`recover_startup`] has returned (see the field). `serve` calls it on the one value its
    /// startup task and its periodic loop share.
    pub fn await_startup(mut self) -> Self {
        self.startup_done = Arc::new(AtomicBool::new(false));
        self
    }

    /// Sets the resume bounds (see the field).
    pub fn with_resume(mut self, max_resumes: u32, resume_max_age: Duration) -> Self {
        self.resume = ResumeCfg {
            max_resumes,
            max_age: resume_max_age,
        };
        self
    }

    /// Sets the lock probe and the claim preference (see [`ClaimPolicy`]).
    pub fn with_claims(mut self, claims: ClaimPolicy) -> Self {
        self.claims = claims;
        self
    }
}

/// How recovery tells a dead owner from a live one and who claims a dead owner's row first. Cheap to clone; the clones share their state.
#[derive(Clone)]
pub struct ClaimPolicy {
    /// Whether an owner's instance lock is free (a row that still reads alive but whose process is gone).
    pub probe: Arc<dyn LockProbe>,
    /// The claim stagger of the replicas that hold no session of a row's channel instance.
    pub preference: Arc<ClaimPreference>,
    /// The version gate (HA-D6): when it holds, resumable `running` rows are left to a newer ready replica. None: never gated (single
    /// mode, tests).
    pub gate: Option<Arc<VersionGate>>,
    /// The owners already warned about as frozen (aged heartbeat, lock held), so the warning is logged once per owner.
    pub warned: Arc<std::sync::Mutex<std::collections::HashSet<Uuid>>>,
}

impl ClaimPolicy {
    /// No probe (an owner with a live row counts as live) and no stagger: tests, and the default of [`Recovery::new`].
    pub fn local() -> Self {
        Self {
            probe: Arc::new(NoProbe),
            preference: Arc::new(ClaimPreference::new(Duration::ZERO)),
            gate: None,
            warned: Default::default(),
        }
    }

    /// The process's shared `probe`, without the stagger (single mode: there is no other replica to prefer).
    pub fn probing(probe: Arc<dyn LockProbe>) -> Self {
        Self {
            probe,
            preference: Arc::new(ClaimPreference::new(Duration::ZERO)),
            gate: None,
            warned: Default::default(),
        }
    }

    /// Active mode: the shared `probe`, the [`CLAIM_STAGGER`] and the version gate of this replica.
    pub fn active(probe: Arc<dyn LockProbe>, me: ReplicaVersion) -> Self {
        Self {
            probe,
            preference: Arc::new(ClaimPreference::new(CLAIM_STAGGER)),
            gate: Some(Arc::new(VersionGate::new(me))),
            warned: Default::default(),
        }
    }

    /// Who is dead, and whether resumable `running` rows are to be left to a newer replica. An error (the owner list, the peer list)
    /// is the attempt's error.
    async fn verdict(&self, pool: &PgPool, me: Uuid) -> anyhow::Result<(Vec<Uuid>, bool)> {
        let dead = dead_owners(pool, self.probe.as_ref(), &self.warned, me).await?;
        let hold = match &self.gate {
            Some(g) => g.hold_now(pool).await?,
            None => false,
        };
        Ok((dead, hold))
    }
}

/// What one pass settled. `released` (a resumed row whose dequeue gate failed) is decided later by the detached task, so it is only in
/// the metric, never here.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryCounts {
    pub resumed: u64,
    pub interrupted: u64,
    pub expired: u64,
}

/// A row ended by this pass whose End is still to be sent. `label` is the `kubeclaw_turn_resumes_total` outcome of a startup-decided
/// `running` row (none for the periodic pass and for queued rows).
struct Settled {
    row: TurnRow,
    reason: EndReason,
    label: Option<Outcome>,
    /// Whether the coded End is sent. False only for an orphan of the sweep that no recovery took over: its End (if it ever had one)
    /// went out live, and a second one would be spurious (and a duplicate `channel_outbound` row on an `acks` instance).
    send: bool,
    /// The End carries `lease_lost` instead of `coordinator_restarted`: an orphan of this very process whose turn stopped itself
    /// because its renewals stalled and whose own row check could not reach the database (`LiveTurns::note_locally_fenced`).
    lease_lost: bool,
}

fn end_error(reason: EndReason, lease_lost: bool) -> WireError {
    if lease_lost {
        return WireError {
            code: super::LEASE_LOST_CODE.to_string(),
            message: super::LEASE_LOST_MESSAGE.to_string(),
        };
    }
    // A cancel flag that outlived its owner (the resume gate): the same code a live cancel ends with.
    if reason == EndReason::Cancelled {
        return WireError {
            code: super::TURN_CANCELLED_CODE.to_string(),
            message: super::TURN_CANCELLED_MESSAGE.to_string(),
        };
    }
    WireError {
        code: RESTARTED_CODE.to_string(),
        message: match reason {
            EndReason::Interrupted => INTERRUPTED_MESSAGE,
            _ => EXPIRED_MESSAGE,
        }
        .to_string(),
    }
}

/// What one claimed row turned into (before the commit).
enum RowOutcome {
    /// A queued inbound row, taken over to run its message.
    Resume(Box<(TurnRow, InboundTurnPayload)>),
    /// A `running` row taken over to be resumed from its transcript (startup pass only); `row.resume_count` is the new value.
    Resumed(Box<(TurnRow, ResumeRecord)>),
    Settled(Box<Settled>),
    /// The row ended before recovery could take it over: nothing to end, run or send.
    Skipped,
}

/// The fence of a row recovery took over in `claim_batch` (`settle_row` bumped `row.execution` to the table's value, the owner is `me`).
pub(super) fn taken_fence(me: Uuid, row: &TurnRow) -> Fence {
    Fence {
        turn: row.id,
        owner: me,
        execution: row.execution,
    }
}

/// Takes a queued inbound row over for `me`. Active mode claims it as the database slot's compare-and-set does (owner and execution as
/// read, `admitted_by = me`), so a former holder's promotion is fenced; single mode keeps the plain takeover.
async fn take_queued(
    conn: &mut sqlx::PgConnection,
    rec: &Recovery,
    row: &TurnRow,
    me: Uuid,
) -> Result<bool, sqlx::Error> {
    if rec.deps.turn_control.db_slots().is_none() {
        return store::take_over(conn, row.id, me, LEASE).await;
    }
    // The claim query's `FOR UPDATE SKIP LOCKED` still holds the row, so the compare-and-set below cannot lose to another replica.
    kubeclaw_store::turn_slot::claim_queued(conn, &Fence::of(row), me, LEASE).await
}

/// A dead owner's maintenance row (a delete, erase, retention or heal holder that never finished): taken over and ended `interrupted`
/// with no End frame (it has no channel turn), no heal and no approval work, so the key it blocked admits again.
async fn settle_maintenance(
    conn: &mut sqlx::PgConnection,
    me: Uuid,
    mut row: TurnRow,
) -> Result<RowOutcome, sqlx::Error> {
    if !store::take_over(&mut *conn, row.id, me, LEASE).await? {
        return Ok(RowOutcome::Skipped);
    }
    row.execution += 1;
    store::end(&mut *conn, &taken_fence(me, &row), EndReason::Interrupted)
        .await
        .map_err(kubeclaw_store::fence::FenceError::into_sqlx)?;
    Ok(RowOutcome::Settled(Box::new(Settled {
        row,
        reason: EndReason::Interrupted,
        label: None,
        send: false,
        lease_lost: false,
    })))
}

/// Settles one claimed row inside `conn` (a savepoint): the writes only, no I/O outside the database.
async fn settle_row(
    conn: &mut sqlx::PgConnection,
    rec: &Recovery,
    row: TurnRow,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<RowOutcome, sqlx::Error> {
    let me = rec.deps.background.instance_id();
    let young = row
        .created_at
        .checked_add_signed(
            chrono::Duration::from_std(rec.max_age).unwrap_or(chrono::Duration::MAX),
        )
        .is_some_and(|deadline| deadline >= now);
    let mut label = None;
    let reason = match (row.kind, row.state) {
        (TurnKind::Maintenance, _) => return settle_maintenance(conn, me, row).await,
        // The resume gate (HA-D10): a flag that outlived its owner ends the row, whatever its state; a flagged `running` row is never
        // resumed and a flagged `queued` row is never run.
        _ if row.cancel_requested_at.is_some() => EndReason::Cancelled,
        // Every pass decides every `running` row (spec 8; HA-D5).
        (_, TurnState::Running) => {
            let facts = DbFacts {
                deps: &rec.deps,
                row: &row,
            };
            match decide(&row, &rec.resume, now, &facts).await {
                Ok(record) => {
                    // `resume_count < max` is re-checked by the update itself; a row it refuses has no resume left.
                    let max = i32::try_from(rec.resume.max_resumes).unwrap_or(i32::MAX);
                    if store::take_over_for_resume(&mut *conn, row.id, me, LEASE, max).await? {
                        let id = row.id.to_string();
                        kubeclaw_store::approval_request::cancel_pending_for_turn(&mut *conn, &id)
                            .await?;
                        let mut row = row;
                        row.resume_count += 1;
                        row.execution += 1;
                        return Ok(RowOutcome::Resumed(Box::new((row, record))));
                    }
                    label = Some(Outcome::Exhausted);
                }
                // A fact read that failed says nothing about the row: it stays as it is (the savepoint rolls back) and the startup
                // pass retries it; it is never ended on the strength of an error (S3-2).
                Err(Outcome::Failed) => {
                    return Err(sqlx::Error::Protocol(
                        "reading the facts of a resumable turn failed".into(),
                    ))
                }
                Err(outcome) => label = Some(outcome),
            }
            EndReason::Interrupted
        }
        (TurnKind::Inbound, TurnState::Queued) if !rec.max_age.is_zero() && young => {
            let payload = row
                .payload
                .clone()
                .and_then(|v| serde_json::from_value::<InboundTurnPayload>(v).ok());
            match payload {
                Some(p) => {
                    // A refused claim means the row ended or another claimant took it meanwhile: nothing of ours to end or run.
                    if !take_queued(&mut *conn, rec, &row, me).await? {
                        return Ok(RowOutcome::Skipped);
                    }
                    let mut row = row;
                    row.execution += 1;
                    return Ok(RowOutcome::Resume(Box::new((row, p))));
                }
                // No readable payload (cannot happen: it is nulled only with the user row or at the end): nothing to run.
                None => EndReason::Expired,
            }
        }
        (_, TurnState::Queued) => EndReason::Expired,
        (_, _) => EndReason::Interrupted,
    };
    // HA-D2: recovery ends a row only after taking it over (a new execution), then with the fence that takeover returns, so the dead
    // owner's stale writes are fenced from this transaction on. `false`: the row ended meanwhile; nothing to end or send.
    if !store::take_over(&mut *conn, row.id, me, LEASE).await? {
        return Ok(RowOutcome::Skipped);
    }
    let mut row = row;
    row.execution += 1;
    let fence = taken_fence(me, &row);
    if matches!(reason, EndReason::Interrupted | EndReason::Cancelled)
        && row.state == TurnState::Running
        && end_already_routed(&mut *conn, &row).await?
    {
        // The turn's own End already went out (or is stored for an `acks` instance) and the process died before the row write: the turn
        // completed, and a coded `coordinator_restarted` End would contradict the reply the user has (S3-4).
        store::end(&mut *conn, &fence, EndReason::Completed)
            .await
            .map_err(kubeclaw_store::fence::FenceError::into_sqlx)?;
        return Ok(RowOutcome::Settled(Box::new(Settled {
            row,
            reason: EndReason::Completed,
            label,
            send: false,
            lease_lost: false,
        })));
    }
    store::end(&mut *conn, &fence, reason)
        .await
        .map_err(kubeclaw_store::fence::FenceError::into_sqlx)?;
    if matches!(reason, EndReason::Interrupted | EndReason::Cancelled) {
        // The turn's pending, non-parked approvals can never be decided now (no live registry holds them).
        kubeclaw_store::approval_request::cancel_pending_for_turn(&mut *conn, &row.id.to_string())
            .await?;
    }
    Ok(RowOutcome::Settled(Box::new(Settled {
        row,
        reason,
        label,
        send: true,
        lease_lost: false,
    })))
}

/// Whether the End of a `running` row was already handed to the End path: `end_routed_at` is set, or an `acks` instance holds a stored
/// `channel_outbound` row for the turn (the state-2 test of a resume, `resume::end_already_routed`, in one transaction).
async fn end_already_routed(
    conn: &mut sqlx::PgConnection,
    row: &TurnRow,
) -> Result<bool, sqlx::Error> {
    if row.end_routed_at.is_some() {
        return Ok(true);
    }
    kubeclaw_store::channel_outbound::exists_for_turn(
        &mut *conn,
        &row.channel_instance_id,
        &row.id.to_string(),
    )
    .await
    .map_err(|e| sqlx::Error::Protocol(e.to_string()))
}

/// What one claim transaction produced, in claim order.
struct Claimed {
    /// Rows to run: queued inbound messages and (startup only) rows to resume, in `created_at` order.
    runs: Vec<Run>,
    settled: Vec<Settled>,
    /// How many rows the claim returned (settled or not).
    fetched: i64,
    /// Rows whose savepoint rolled back: left for the next pass, and kept out of this pass's later batches.
    failed: Vec<Uuid>,
    /// Rows the claim preference holds back (a replica with no session of the row's channel instance waits one stagger): untouched,
    /// kept out of this pass's later batches, and never a reason to retry.
    deferred: Vec<Uuid>,
}

enum Run {
    Queued(TurnRow, InboundTurnPayload),
    Resumed(TurnRow, ResumeRecord),
}

impl Run {
    fn row(&self) -> &TurnRow {
        match self {
            Run::Queued(row, _) | Run::Resumed(row, _) => row,
        }
    }

    fn into_row(self) -> TurnRow {
        match self {
            Run::Queued(row, _) | Run::Resumed(row, _) => row,
        }
    }
}

/// One claim transaction of a pass: claims up to `limit` rows (those of the `dead` owners whatever their lease, and the lapsed ones),
/// settles each in a savepoint and commits. A row `pref` holds back is left untouched. `Err` only when the transaction itself failed
/// (nothing of it is applied); a per-row problem rolls back that row's savepoint alone, is logged by row id, and leaves the row for the
/// next pass.
async fn claim_batch(
    rec: &Recovery,
    (dead, hold): (&[Uuid], bool),
    pref: &ClaimPreference,
    limit: i64,
    exclude: &[Uuid],
) -> anyhow::Result<Claimed> {
    let pool = &rec.deps.pool;
    let me = rec.deps.background.instance_id();
    let mut claimed = Claimed {
        runs: Vec::new(),
        settled: Vec::new(),
        fetched: 0,
        failed: Vec::new(),
        deferred: Vec::new(),
    };
    if rec.claim_fault.as_ref().is_some_and(|f| f()) {
        anyhow::bail!("injected claim failure");
    }
    let mut tx = pool.begin().await?;
    // HA-D2: a takeover waits behind a frozen writer's open `FOR SHARE` for at most this long; the savepoint of that row then rolls
    // back and the row is left for the next pass.
    store::set_take_over_lock_timeout(&mut tx).await?;
    let scope = store::ClaimScope {
        me,
        dead_owners: dead,
        hold_resumable: hold,
        // Active mode: queued rows nobody holds, and the stale head of a key, are claimable too (HA-D9).
        claimable_queued: rec.deps.turn_control.db_slots().map(|_| rec.max_age),
    };
    let rows = store::claim_recoverable_excluding(&mut tx, &scope, limit, exclude).await?;
    claimed.fetched = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    if rows.is_empty() {
        tx.commit().await?;
        return Ok(claimed);
    }
    let now = chrono::Utc::now();
    for row in rows {
        let id = row.id;
        let session = rec.sink.has_session(&row.channel_instance_id);
        if !pref.may_claim(id, session, Instant::now()) {
            claimed.deferred.push(id);
            continue;
        }
        let mut sp = tx.begin().await?;
        match settle_row(&mut sp, rec, row, now).await {
            Ok(outcome) => {
                sp.commit().await?;
                match outcome {
                    RowOutcome::Resume(r) => claimed.runs.push(Run::Queued(r.0, r.1)),
                    RowOutcome::Resumed(r) => claimed.runs.push(Run::Resumed(r.0, r.1)),
                    RowOutcome::Settled(s) => claimed.settled.push(*s),
                    RowOutcome::Skipped => {}
                }
            }
            Err(e) => {
                tracing::error!(error = %e, turn_id = %id, "recovery: settling a turn row failed; leaving it for the next pass");
                sp.rollback().await?;
                claimed.failed.push(id);
            }
        }
    }
    tx.commit().await?;
    Ok(claimed)
}

/// What phase 1 of a pass produced: every batch committed and its runs admitted (their slots reserved), in claim order.
struct Phase1 {
    spawns: Vec<Spawn>,
    /// Settled rows (and the rows refused at admission) whose Ends are still to be sent.
    settled: Vec<Settled>,
    /// A claim transaction failed after the batches before it were committed and admitted: the pass goes on with what it has (those
    /// rows are taken over and their slots held, so they must still be started) and returns this error at the end.
    err: Option<anyhow::Error>,
}

/// The claim of a pass, in batches of [`CLAIM_BATCH`] rows up to the pass's limit. Each batch commits, then its runs are admitted to the
/// `TurnControl` (`enter_recovered`) at once, so the reservation window of a taken-over row is short; batches run oldest first, so a
/// key's FIFO is kept across them. Every attempt starts by deciding who is dead (a probe error is the attempt's error, so the startup
/// pass retries it); afterwards the pending approvals of the dead owners are cancelled.
async fn claim_and_admit(rec: &Recovery, startup: bool, counts: &mut RecoveryCounts) -> Phase1 {
    let mut out = Phase1 {
        spawns: Vec::new(),
        settled: Vec::new(),
        err: None,
    };
    // Counted before the drain flag is read and held for the whole pass: the drain's final `admitted_by` clear waits for a claim that
    // started before the flag, so no claim lands after it (HA-D22). It waits on nothing itself.
    let _in_flight = rec.deps.turn_control.admissions_in_flight();
    // A draining replica claims nothing: its peers take every row (HA-D22).
    if rec.deps.turn_control.is_draining() {
        return out;
    }
    let mut remaining = if startup {
        STARTUP_CLAIM_LIMIT
    } else {
        CLAIM_LIMIT
    };
    // The periodic pass has the next tick as its retry; the startup pass retries a few times with doubling waits, because a restart
    // often meets a database that is still warming up and a row the startup pass leaves waits for the next tick (S3-2).
    let retries = if startup { STARTUP_CLAIM_RETRIES } else { 0 };
    // No stagger in the startup pass: the process has no peers' sessions to prefer yet.
    let startup_pref = ClaimPreference::new(Duration::ZERO);
    let pref: &ClaimPreference = if startup {
        &startup_pref
    } else {
        &rec.claims.preference
    };
    let mut dead_seen: Option<Vec<Uuid>> = None;
    let mut waiting: Vec<Uuid> = Vec::new();
    for attempt in 0..=retries {
        if attempt > 0 {
            let wait = rec.retry_base.saturating_mul(1u32 << (attempt - 1));
            tracing::warn!(
                attempt,
                wait_ms = wait.as_millis() as u64,
                "startup turn recovery: retrying the claim"
            );
            // The guard above is held through the wait: a drain that starts meanwhile ends it, and no retry follows (HA R11 fix wave M6).
            if !wait_unless_draining(&rec.deps.turn_control, wait).await {
                break;
            }
            out.err = None;
        }
        let me = rec.deps.background.instance_id();
        let (dead, hold) = match rec.claims.verdict(&rec.deps.pool, me).await {
            Ok(v) => v,
            Err(e) => {
                out.err = Some(e);
                continue;
            }
        };
        let mut failed: Vec<Uuid> = Vec::new();
        let mut deferred: Vec<Uuid> = Vec::new();
        let args = ((&dead[..], hold), pref);
        claim_batches(
            rec,
            args,
            counts,
            &mut out,
            &mut remaining,
            (&mut failed, &mut deferred),
        )
        .await;
        dead_seen = Some(dead);
        waiting = deferred;
        if out.err.is_none() && failed.is_empty() {
            break;
        }
    }
    pref.forget_except(&waiting);
    if let Some(dead) = dead_seen {
        // Never fatal: the claims above are committed, and the next tick repeats this.
        if let Err(e) = kubeclaw_store::approval_request::cancel_pending_for_dead_owners(
            &rec.deps.pool,
            &dead,
            kubeclaw_store::approval_request::STALE_PENDING_AFTER,
        )
        .await
        {
            tracing::warn!(error = %e, "recovery: cancelling the pending approvals of dead owners failed; the next pass repeats it");
        }
    }
    out
}

/// Waits `wait`, looking at the drain flag every [`DRAIN_LOOK_EVERY`]; `false` as soon as the replica drains.
async fn wait_unless_draining(control: &crate::turn::control::TurnControl, wait: Duration) -> bool {
    let until = tokio::time::Instant::now() + wait;
    loop {
        if control.is_draining() {
            return false;
        }
        let left = until.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            return true;
        }
        tokio::time::sleep(left.min(DRAIN_LOOK_EVERY)).await;
    }
}

/// How often a startup claim retry's wait looks at the drain flag.
const DRAIN_LOOK_EVERY: Duration = Duration::from_millis(100);

/// The batch loop of [`claim_and_admit`]; `rows.0` collects the rows whose savepoint rolled back, `rows.1` the rows the preference held.
async fn claim_batches(
    rec: &Recovery,
    (dead, pref): ((&[Uuid], bool), &ClaimPreference),
    counts: &mut RecoveryCounts,
    out: &mut Phase1,
    remaining: &mut i64,
    (failed, deferred): (&mut Vec<Uuid>, &mut Vec<Uuid>),
) {
    while *remaining > 0 {
        let take = (*remaining).min(CLAIM_BATCH);
        if rec.deps.turn_control.is_draining() {
            break;
        }
        if let Some((reached, release)) = &rec.claim_pause {
            reached.notify_one();
            release.notified().await;
        }
        let exclude: Vec<Uuid> = failed.iter().chain(deferred.iter()).copied().collect();
        let batch = match claim_batch(rec, dead, pref, take, &exclude).await {
            Ok(b) => b,
            Err(e) => {
                out.err = Some(e);
                break;
            }
        };
        let unsettled = batch.failed.len() + batch.deferred.len();
        *remaining -= batch.fetched - i64::try_from(unsettled).unwrap_or(0);
        failed.extend(batch.failed);
        deferred.extend(batch.deferred);
        out.settled.extend(batch.settled);
        let (spawns, over_cap) = admit_runs(rec, batch.runs, counts).await;
        out.spawns.extend(spawns);
        out.settled.extend(over_cap);
        if batch.fetched < take {
            break;
        }
    }
}

/// One recovery pass (see the module doc). `Err` only when a claim transaction itself failed or the owners' liveness could not be
/// decided; a per-row problem rolls back that row's savepoint alone, is logged by row id, and leaves the row for the next pass (the rows
/// behind it are still settled). The detached runs are started before anything that can fail or panic (the heal, the End sends): an
/// admitted run holds its slot and its row is taken over, so dropping it would leave the row unfinished for this process's life.
pub async fn recover_pass(rec: &Recovery) -> anyhow::Result<RecoveryCounts> {
    pass(rec, true).await
}

/// The claim-only pass of the short active-mode tick: [`recover_pass`] without the orphan sweep (whose two-pass confirmation is paced
/// by the full passes).
pub async fn recover_claims(rec: &Recovery) -> anyhow::Result<RecoveryCounts> {
    pass(rec, false).await
}

async fn pass(rec: &Recovery, sweep: bool) -> anyhow::Result<RecoveryCounts> {
    if !rec.startup_done.load(Ordering::SeqCst) {
        tracing::debug!("recovery: the startup pass has not returned; skipping this periodic pass");
        return Ok(RecoveryCounts::default());
    }
    let mut counts = RecoveryCounts::default();
    let Phase1 {
        spawns,
        mut settled,
        err,
    } = claim_and_admit(rec, false, &mut counts).await;
    start_runs(rec, spawns);
    if sweep {
        settled.extend(sweep_orphans(rec).await);
    }
    heal_interrupted(rec, &settled).await;
    // Ends go out only now, after the commits.
    send_settled(rec, settled, &mut counts).await;
    match err {
        Some(e) => Err(e),
        None => Ok(counts),
    }
}

/// The process's first pass (spec 7): phase 1 claims the rows of the dead owners (in batches), decides each `running` one and reserves
/// the slot of every row it will run, then fires the scheduler's gate (`signal`, which also fires on an error return or a panic); phase 2
/// starts the detached runs FIRST (they hold their slots and their rows are taken over), then heals the interrupted histories and sends
/// the Ends. `Err` only when a claim transaction itself failed. The returned counts leave out rows resumed from their transcript (they
/// are in `kubeclaw_turn_resumes_total`).
pub async fn recover_startup(
    rec: &Recovery,
    signal: Phase1Signal,
) -> anyhow::Result<RecoveryCounts> {
    let _done = StartupDone(rec.startup_done.clone());
    let mut counts = RecoveryCounts::default();
    // Phase 1: database only. Each batch is one transaction (claim, decisions, takeovers); its admissions follow its commit.
    let Phase1 {
        spawns,
        settled,
        err,
    } = claim_and_admit(rec, true, &mut counts).await;
    signal.fire();
    // Phase 2.
    start_runs(rec, spawns);
    heal_interrupted(rec, &settled).await;
    send_settled(rec, settled, &mut counts).await;
    match err {
        Some(e) => Err(e),
        None => Ok(counts),
    }
}

/// The orphan sweep of the periodic pass: a `running` row this process owns that no live turn holds is a row nothing will ever finish
/// (`renew_leases` renews it for ever and the claims skip own rows): a takeover whose run never started, or a turn whose end write
/// was lost. Such a row, started more than one lease ago and found not live at two consecutive passes (so a turn that is just starting
/// or just ending is never caught), ends `interrupted`; its heal and (for a takeover only) its End are the caller's. Skipped while the process drains: rows then stay
/// `running` on purpose.
async fn sweep_orphans(rec: &Recovery) -> Vec<Settled> {
    let control = &rec.deps.turn_control;
    // A draining replica's handed rows are `queued` with no waiter on purpose: the sweep must not end them.
    if control.is_shut_down() || control.is_draining() {
        return Vec::new();
    }
    let pool = &rec.deps.pool;
    let me = rec.deps.background.instance_id();
    // The live turns are left out in SQL, before the limit: a crowd of live old rows must not hide an orphan behind it.
    let live: Vec<Uuid> = control
        .live_ids()
        .iter()
        .filter_map(|id| id.parse().ok())
        .collect();
    let rows = match store::list_running_owned_older_than(pool, me, LEASE, &live, CLAIM_LIMIT).await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(error = %e, "recovery: listing this process's running rows for the orphan sweep failed");
            return Vec::new();
        }
    };
    let queued = list_unwaited_queued(rec, &live).await;
    let orphans: HashSet<Uuid> = rows
        .iter()
        .filter(|r| !control.is_live(&r.id.to_string()))
        .map(|r| r.id)
        .chain(queued.iter().map(|r| r.id))
        .collect();
    let confirmed: HashSet<Uuid> = {
        let mut seen = rec.orphan_seen.lock().unwrap_or_else(|e| e.into_inner());
        let confirmed = orphans.intersection(&seen).copied().collect();
        *seen = orphans;
        confirmed
    };
    let mut out = Vec::new();
    for row in rows.into_iter().filter(|r| confirmed.contains(&r.id)) {
        if let Some(hook) = &rec.sweep_hook {
            hook();
        }
        // Re-checked right before the write: a turn that took the row meanwhile wins.
        if control.is_live(&row.id.to_string()) {
            continue;
        }
        // The row is this process's own (`list_running_owned_older_than`): its row is the fence.
        let ended = store::end(pool, &Fence::of(&row), EndReason::Interrupted)
            .await
            .map_err(kubeclaw_store::fence::FenceError::into_sqlx);
        match ended {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(error = %e, turn_id = %row.id, "recovery: ending an orphaned turn row failed; retrying at the next pass");
                continue;
            }
        }
        tracing::warn!(turn_id = %row.id, "recovery: a running turn row of this process has no live turn; ending it interrupted");
        if let Err(e) =
            kubeclaw_store::approval_request::cancel_pending_for_turn(pool, &row.id.to_string())
                .await
        {
            tracing::error!(error = %e, turn_id = %row.id, "recovery: cancelling an orphaned turn's approvals failed");
        }
        // A row recovery took over (`resume_count > 0`: a takeover whose run never started) was cut with no End of its own, so it gets
        // the coded one. Any other orphan is a normal turn whose end write was lost (its reply and End already went out live): it is
        // ended and healed only.
        // An orphan this process stopped itself (its turn took `LeaseLost`, and the database never answered the row check) also gets
        // an End: the turn sent none, and the user would be left in silence. It carries `lease_lost`.
        let locally_fenced = rec.deps.live_turns.take_locally_fenced(&row.id.to_string());
        let send = row.resume_count > 0 || locally_fenced;
        let lease_lost = locally_fenced && row.resume_count == 0;
        out.push(Settled {
            row,
            reason: EndReason::Interrupted,
            label: None,
            send,
            lease_lost,
        });
    }
    for row in queued.into_iter().filter(|r| confirmed.contains(&r.id)) {
        out.extend(end_unwaited_queued(rec, row).await);
    }
    out
}

/// The `queued` rows this process owns, older than one lease, that no wait holds: active mode only (a row waits in the database, and
/// its waiter is the only thing that promotes or ends it). The live turns and the waits in flight are left out in SQL.
async fn list_unwaited_queued(rec: &Recovery, live: &[Uuid]) -> Vec<TurnRow> {
    let Some(slots) = rec.deps.turn_control.db_slots() else {
        return Vec::new();
    };
    let mut exclude = live.to_vec();
    exclude.extend(slots.waiting_ids());
    let me = rec.deps.background.instance_id();
    match store::list_queued_owned_older_than(&rec.deps.pool, me, LEASE, &exclude, CLAIM_LIMIT)
        .await
    {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| !slots.is_waiting(r.id))
            .collect(),
        Err(e) => {
            tracing::warn!(error = %e, "recovery: listing this process's queued rows for the orphan sweep failed");
            Vec::new()
        }
    }
}

/// Ends a queued row of this process that has had no waiter for two passes (its task was aborted or lost, so nothing would ever promote
/// or end it, and every later row of the key and every delete would wait behind it): `interrupted` under the row's own fence, its
/// dedupe key released so the platform's redelivery is not suppressed, and the coded End sent (the user is told, as for any
/// interrupted turn). A wait that started or a row that left the state since the listing wins.
async fn end_unwaited_queued(rec: &Recovery, row: TurnRow) -> Option<Settled> {
    let pool = &rec.deps.pool;
    let id = row.id.to_string();
    if rec.deps.turn_control.is_live(&id)
        || rec
            .deps
            .turn_control
            .db_slots()
            .is_some_and(|s| s.is_waiting(row.id))
    {
        return None;
    }
    match store::end(pool, &Fence::of(&row), EndReason::Interrupted).await {
        Ok(true) => {}
        Ok(false) | Err(kubeclaw_store::fence::FenceError::Fenced) => return None,
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %row.id, "recovery: ending a queued turn row without a waiter failed; retrying at the next pass");
            return None;
        }
    }
    tracing::warn!(turn_id = %row.id, "recovery: a queued turn row of this process has no waiter; ending it interrupted");
    let idem = row
        .payload
        .clone()
        .and_then(|v| serde_json::from_value::<InboundTurnPayload>(v).ok())
        .and_then(|p| p.idem);
    if let Some(key) = idem {
        if let Err(e) =
            kubeclaw_store::inbound::release_inbound_seen(pool, &row.channel_instance_id, &key)
                .await
        {
            tracing::error!(error = %e, turn_id = %row.id, "recovery: releasing the dedupe key of an unwaited queued turn failed");
        }
    }
    Some(Settled {
        row,
        reason: EndReason::Interrupted,
        label: None,
        send: true,
        lease_lost: false,
    })
}

/// Best effort after a failed write on a row this process took over: parks it under the nil owner with a lapsed lease so the periodic pass
/// claims and settles it (otherwise `renew_leases` would keep it alive for ever). A failure is only logged: the orphan sweep is the
/// backstop.
async fn release_for_reclaim(pool: &sqlx::PgPool, me: Uuid, id: Uuid) {
    if let Err(e) = store::release_for_reclaim(pool, id, me).await {
        tracing::error!(error = %e, turn_id = %id, "recovery: releasing a row for the next pass failed; the orphan sweep will settle it");
    }
}

/// What a run needs once admitted.
struct Spawn {
    row: TurnRow,
    run: SpawnKind,
}

enum SpawnKind {
    Queued(Waiting),
    Resumed(Box<(ResumeRecord, super::control::SlotGuard)>),
}

/// Admits every run to the `TurnControl` in order (`enter_recovered`: per-key FIFO and cap, no owner cap). A queued message that finds no
/// room ends `expired`; a taken-over `running` row whose key is busy (or duplicate) ends `interrupted` with the outcome `refused`: both
/// come back as settled rows whose End is still to be sent.
async fn admit_runs(
    rec: &Recovery,
    runs: Vec<Run>,
    counts: &mut RecoveryCounts,
) -> (Vec<Spawn>, Vec<Settled>) {
    let pool = &rec.deps.pool;
    let mut spawns = Vec::new();
    let mut over_cap = Vec::new();
    for run in runs {
        let key = SlotKey::new(&run.row().channel_instance_id, &run.row().conversation_ref);
        let adm = match &run {
            Run::Queued(row, payload) => Admission {
                turn_id: row.id.to_string(),
                owner: payload.owner(),
                idempotency_key: payload.idem.clone(),
            },
            Run::Resumed(row, record) => Admission {
                turn_id: row.id.to_string(),
                owner: Owner::from_parts(
                    kubeclaw_store::PrincipalId(row.principal_id),
                    record.owner_anon_subject.clone(),
                ),
                idempotency_key: None,
            },
        };
        // Active mode: a recovered queued row waits for its slot in the database (queue order, no per-key cap: the row was admitted
        // once), whatever order the rows were claimed in.
        if let (Run::Queued(..), Some(slots)) = (&run, rec.deps.turn_control.db_slots()) {
            counts.resumed += 1;
            note_recovered("resumed", 1);
            let me = rec.deps.background.instance_id();
            let wait = super::db_slots::DbWait::row(
                slots.clone(),
                rec.deps.turn_control.clone(),
                key,
                taken_fence(me, run.row()),
                adm,
            );
            spawns.push(Spawn {
                row: run.into_row(),
                run: SpawnKind::Queued(Waiting::Db(wait)),
            });
            continue;
        }
        let entered = rec.deps.turn_control.enter_recovered(key, adm);
        match run {
            Run::Queued(row, _) => match entered {
                Entered::Running(guard) => {
                    counts.resumed += 1;
                    note_recovered("resumed", 1);
                    spawns.push(Spawn {
                        row,
                        run: SpawnKind::Queued(Waiting::Granted(guard)),
                    });
                }
                Entered::Queued(waiter) => {
                    counts.resumed += 1;
                    note_recovered("resumed", 1);
                    spawns.push(Spawn {
                        row,
                        run: SpawnKind::Queued(Waiting::Queued(waiter)),
                    });
                }
                // The key's queue is full (or the same key is somehow already held): the row cannot run.
                Entered::Busy(_) | Entered::Duplicate => {
                    tracing::warn!(turn_id = %row.id, "recovery: no queue room for a recovered turn; ending it expired");
                    let me = rec.deps.background.instance_id();
                    let ended = store::end(pool, &taken_fence(me, &row), EndReason::Expired)
                        .await
                        .map_err(kubeclaw_store::fence::FenceError::into_sqlx);
                    if let Err(e) = ended {
                        tracing::error!(error = %e, turn_id = %row.id, "recovery: ending an over-cap turn row failed");
                        release_for_reclaim(pool, rec.deps.background.instance_id(), row.id).await;
                        continue;
                    }
                    over_cap.push(Settled {
                        row,
                        reason: EndReason::Expired,
                        label: None,
                        send: true,
                        lease_lost: false,
                    });
                }
                // Shutting down: the row stays owned by this process and its lease is released at the end of `serve`.
                Entered::Shutdown => {
                    tracing::info!(turn_id = %row.id, "recovery: shutting down; leaving a recovered turn for the next process")
                }
            },
            Run::Resumed(row, record) => {
                // The takeover is the `resumed` outcome (spec 8.2); a refusal below counts again under `refused`.
                note_resume(row.kind.as_str(), Outcome::Resumed.as_str());
                match entered {
                    Entered::Running(guard) => {
                        tracing::info!(
                            turn_id = %row.id,
                            kind = row.kind.as_str(),
                            resume_count = row.resume_count,
                            "turn resumed after a coordinator restart"
                        );
                        spawns.push(Spawn {
                            row,
                            run: SpawnKind::Resumed(Box::new((record, guard))),
                        });
                    }
                    // Another row already holds the key (only an inconsistent database gets here): dropping the waiter leaves the queue.
                    Entered::Queued(_) | Entered::Busy(_) | Entered::Duplicate => {
                        tracing::warn!(turn_id = %row.id, "recovery: no free slot for a turn to resume; ending it interrupted");
                        if let Err(e) =
                            settle_refused_row(pool, rec.deps.background.instance_id(), &row).await
                        {
                            tracing::error!(error = %e, turn_id = %row.id, "recovery: ending a refused resume row failed");
                            release_for_reclaim(pool, rec.deps.background.instance_id(), row.id)
                                .await;
                            continue;
                        }
                        over_cap.push(Settled {
                            row,
                            reason: EndReason::Interrupted,
                            label: Some(Outcome::Refused),
                            send: true,
                            lease_lost: false,
                        });
                    }
                    Entered::Shutdown => {
                        tracing::info!(turn_id = %row.id, "recovery: shutting down; leaving a resumed turn for the next process")
                    }
                }
            }
        }
    }
    (spawns, over_cap)
}

/// Ends a taken-over row `interrupted` and cancels its pending approvals (the database half of [`end_resume_refused`]).
async fn settle_refused_row(
    pool: &sqlx::PgPool,
    me: Uuid,
    row: &TurnRow,
) -> Result<(), sqlx::Error> {
    store::end(pool, &taken_fence(me, row), EndReason::Interrupted)
        .await
        .map_err(kubeclaw_store::fence::FenceError::into_sqlx)?;
    kubeclaw_store::approval_request::cancel_pending_for_turn(pool, &row.id.to_string()).await?;
    Ok(())
}

/// A resumed turn that cannot run after all (a body-entry refusal, spec 8.2 last paragraph): ends the row `interrupted`, sends the coded
/// `coordinator_restarted` End, counts `kubeclaw_turn_resumes_total{outcome}` and `kubeclaw_turns_recovered_total{interrupted}`.
pub async fn end_resume_refused(
    deps: &Arc<TurnDeps>,
    sink: &RegistryOutboundSink,
    row: &TurnRow,
    outcome: Outcome,
) {
    if let Err(e) = settle_refused_row(&deps.pool, deps.background.instance_id(), row).await {
        tracing::error!(error = %e, turn_id = %row.id, "recovery: ending a refused resumed turn failed");
        release_for_reclaim(&deps.pool, deps.background.instance_id(), row.id).await;
        return;
    }
    note_recovered("interrupted", 1);
    note_resume(row.kind.as_str(), outcome.as_str());
    send_end(deps, sink, row, EndReason::Interrupted, false).await;
}

/// Whether a settled row's history is healed: an interrupted turn, or a `running` one the resume gate ended cancelled (it was cut
/// mid-turn just the same; a cancelled `queued` row never ran).
fn needs_heal(s: &Settled) -> bool {
    (s.reason == EndReason::Interrupted && s.row.state != TurnState::Queued)
        || (s.reason == EndReason::Cancelled && s.row.state == TurnState::Running)
}

/// Audits a row the resume gate ended cancelled, naming the requester as the live cancel paths do (`audit_turn_cancel`): a flag with no
/// requester (the erase's) names the row's channel instance.
async fn audit_gate_cancel(rec: &Recovery, row: &TurnRow) {
    let by = super::db_slots::canceller_of(
        row.cancel_requested_by,
        kubeclaw_store::PrincipalId(row.principal_id),
        &row.channel_instance_id,
    );
    tracing::info!(turn_id = %row.id, requested_by = ?row.cancel_requested_by, "recovery: a cancel flag outlived its owner; ended the row cancelled");
    super::audit_turn_cancel(&rec.deps.pool, &row.id.to_string(), &by).await;
}

/// Eager heal of the interrupted turns' histories, AFTER the claim transaction (so the row locks are not held across it), HOLDING
/// the conversation's slot: a live turn that started meanwhile cannot then be handed a synthetic `tool_result` for its own in-flight
/// `tool_use`. A busy slot skips the heal (the next turn's lazy heal covers it; a key reserved by a resumed row is skipped the same way,
/// its body closes its own dangling calls). Idempotent; a failure only leaves the lazy heal.
/// The slot is held under a fresh synthetic turn id that never runs: while held it counts in `TurnControl::counts()` (the in-flight
/// gauge) and `snapshot()` (the admin turn list), and the scheduler and delivery `try_start` see the key as busy, for the heal only.
async fn heal_interrupted(rec: &Recovery, settled: &[Settled]) {
    let pool = &rec.deps.pool;
    for s in settled.iter().filter(|s| needs_heal(s)) {
        let Some(conv) = s.row.conversation_id else {
            continue;
        };
        let key = SlotKey::new(&s.row.channel_instance_id, &s.row.conversation_ref);
        let Some(slot) =
            super::maintenance::acquire(&rec.deps.turn_control, &key, "heal", false).await
        else {
            tracing::debug!(turn_id = %s.row.id, "recovery: a live turn or an admission in flight holds the conversation; the orphan tool_use heal is left to its next turn");
            continue;
        };
        match super::heal_orphan_tool_uses(pool, kubeclaw_store::conversation::ConversationId(conv))
            .await
        {
            Ok(n) => {
                tracing::info!(turn_id = %s.row.id, synthetic_results = n, "recovery: interrupted turn's history healed")
            }
            Err(e) => {
                tracing::error!(error = ?e, turn_id = %s.row.id, "recovery: healing an interrupted turn's history failed")
            }
        }
        slot.finish().await;
    }
}

/// Counts and sends the Ends of the settled rows (only after the transaction committed).
async fn send_settled(rec: &Recovery, settled: Vec<Settled>, counts: &mut RecoveryCounts) {
    for s in settled {
        match s.reason {
            EndReason::Interrupted => {
                counts.interrupted += 1;
                note_recovered("interrupted", 1);
            }
            // A row whose End had already gone out: settled, nothing sent, not an interruption.
            EndReason::Completed => {}
            // The resume gate's cancel is audited below, after its End (only a newly stored End is audited), and counted nowhere (it was
            // neither cut nor expired).
            EndReason::Cancelled => {}
            _ => {
                counts.expired += 1;
                note_recovered("expired", 1);
            }
        }
        if let Some(outcome) = s.label {
            note_resume(s.row.kind.as_str(), outcome.as_str());
        }
        let ended = if s.send {
            Some(send_end(&rec.deps, &rec.sink, &s.row, s.reason, s.lease_lost).await)
        } else {
            None
        };
        // An End that already existed (plan decision 11: the first End of a turn wins) means the cancel was audited with it.
        if s.reason == EndReason::Cancelled && ended != Some(RouteOutcome::Deduped) {
            audit_gate_cancel(rec, &s.row).await;
        }
    }
}

/// Starts the detached run of every admitted row.
fn start_runs(rec: &Recovery, spawns: Vec<Spawn>) {
    for Spawn { row, run } in spawns {
        // Every started run is a re-execution under its turn id: its registration takes the row's new execution epoch, which the
        // turn-mode tokens it mints carry (S3-1, T1).
        rec.deps
            .live_turns
            .expect_epoch(&row.id.to_string(), row.execution);
        match run {
            SpawnKind::Queued(waiting) => spawn_run(rec, row, waiting),
            SpawnKind::Resumed(r) => {
                let (record, slot) = *r;
                spawn_resume_run(rec, ResumedTurn { row, record, slot })
            }
        }
    }
}

/// What a detached run waits on.
enum Waiting {
    Granted(super::control::SlotGuard),
    Queued(super::control::Waiter),
    /// Active mode: the row waits in the database.
    Db(super::db_slots::DbWait),
}

/// Runs one resumed row on a detached task: waits for the slot, then the shared gates-and-run function. A panic ends the row `failed`.
fn spawn_run(rec: &Recovery, row: TurnRow, waiting: Waiting) {
    let deps = rec.deps.clone();
    let sink = rec.sink.clone();
    let id = row.id;
    // Detached and untracked on purpose: a recovered turn is cut at process exit like any in-flight turn (T9: `serve` ends without
    // draining them), and its row is settled by the next process's recovery (`interrupted`, or resumed again if still queued).
    tokio::spawn(async move {
        let run = async {
            let grant = match waiting {
                Waiting::Granted(g) => Ok(g),
                Waiting::Queued(w) => w.wait().await,
                Waiting::Db(w) => w.wait().await,
            };
            crate::channel::run_recovered_inbound(&deps, &sink, row, grant).await
        };
        match AssertUnwindSafe(run).catch_unwind().await {
            // `resumed` was counted at admission; a gate that refused the row is the `released` outcome.
            Ok(Dequeued::Released) => note_recovered("released", 1),
            // `Failed` (an unreadable payload, defence in depth) is not a released row: it stays counted as `resumed` only.
            Ok(_) => {}
            Err(panic) => {
                tracing::error!(
                    turn_id = %id,
                    panic = %crate::panic_message(&*panic),
                    "PANIC while running a recovered turn -- recovered; investigate the root cause."
                );
                super::durable::end_row(&deps, &id.to_string(), EndReason::Failed).await;
                sink.forget_turn(&id.to_string());
            }
        }
        // A run that bailed or panicked before it registered must not leave its announced epoch behind.
        deps.live_turns.clear_expected(&id.to_string());
    });
}

/// Runs one resumed `running` row on a detached task through the body entry of turn resume T3 ([`super::resume::run_resumed`]). A
/// panic ends the row `failed` and sends the generic error End (as a live inbound turn's panic does), unless the process is shutting down
/// (the shutdown flag, spec 11: the row stays `running` for the next process, which resumes it again).
fn spawn_resume_run(rec: &Recovery, run: ResumedTurn) {
    let deps = rec.deps.clone();
    let sink = rec.sink.clone();
    let fault = rec.resume_fault.clone();
    let row = run.row.clone();
    tokio::spawn(async move {
        let guarded = async {
            if let Some(f) = &fault {
                f();
            }
            super::resume::run_resumed(&deps, &sink, run).await
        };
        if let Err(panic) = AssertUnwindSafe(guarded).catch_unwind().await {
            tracing::error!(
                turn_id = %row.id,
                panic = %crate::panic_message(&*panic),
                "PANIC while running a resumed turn -- recovered; investigate the root cause."
            );
            end_after_resume_panic(&deps, &sink, &row).await;
        }
        // A run refused or cut before it registered must not leave its announced epoch behind.
        deps.live_turns.clear_expected(&row.id.to_string());
    });
}

/// The panic arm of [`spawn_resume_run`] (S3-3): ends the row `failed`, sends the generic error End the adapter's open Start is waiting for
/// (same text as `channel::handle_inbound`'s panic path; the detail stays in the log) and settles a scheduled row's pending delivery.
/// While the process drains nothing is written or sent: the row stays `running` and the next process resumes it.
async fn end_after_resume_panic(deps: &TurnDeps, sink: &RegistryOutboundSink, row: &TurnRow) {
    use super::OutboundSink as _;
    let turn_id = row.id.to_string();
    if !deps.turn_control.is_shut_down() {
        super::durable::end_row(deps, &turn_id, EndReason::Failed).await;
        // A turn that already sent its End is unbound, so a second End is unroutable (a no-op).
        let outcome = sink
            .send_end(
                &turn_id,
                "",
                Some("internal error".to_string()),
                crate::turn::OutboundRich::default(),
            )
            .await;
        if let (Ok(outcome), TurnKind::Scheduled) = (outcome, row.kind) {
            settle_scheduled_pending(
                deps,
                sink,
                &turn_id,
                &row.channel_instance_id,
                outcome,
                Some(&taken_fence(deps.background.instance_id(), row)),
            )
            .await;
        }
    }
    sink.forget_turn(&turn_id);
}

/// Clears a scheduled turn's `pending_delivery` after its End went out (spec 12): when the End was delivered, or the instance is not an
/// `acks` one (a non-acks instance buffers in memory only, so the End can never be redelivered). On an acks instance the `last_turn_id`
/// redelivery hook clears it when the buffered End is delivered. Shared by [`send_end`] and the resumed scheduled runner.
///
/// HA-D2 (W48): a turn whose row another process holds (`fence` is `Lost`) clears nothing: the flag belongs to the new owner's End.
pub async fn settle_scheduled_pending(
    deps: &TurnDeps,
    sink: &RegistryOutboundSink,
    turn_id: &str,
    instance_id: &str,
    outcome: RouteOutcome,
    fence: Option<&Fence>,
) {
    if let Some(f) = fence {
        if matches!(
            kubeclaw_store::fence::state(&deps.pool, f).await,
            Ok(kubeclaw_store::fence::FenceState::Lost)
        ) {
            tracing::info!(turn_id = %turn_id, "recovery: a fenced scheduled turn does not clear its pending_delivery");
            return;
        }
    }
    if outcome == RouteOutcome::Delivered || !sink.instance_acks(instance_id) {
        if let Err(e) =
            kubeclaw_store::schedule::clear_pending_delivery_by_last_turn_id(&deps.pool, turn_id)
                .await
        {
            tracing::error!(error = %e, turn_id = %turn_id, "recovery: clearing a scheduled turn's pending_delivery failed");
        }
    }
}

/// Sends the coded End of an ended row, records that the End path took it and returns the route outcome (`Deduped`: an End of the turn
/// already existed). A scheduled turn's pending delivery is cleared when its End was delivered or cannot be redelivered (a non-acks
/// instance buffers in memory only), so a lost End never wedges the schedule.
async fn send_end(
    deps: &TurnDeps,
    sink: &RegistryOutboundSink,
    row: &TurnRow,
    reason: EndReason,
    lease_lost: bool,
) -> RouteOutcome {
    let turn_id = row.id.to_string();
    let outcome = sink
        .end_recovered(
            &row.channel_instance_id,
            &turn_id,
            &row.conversation_ref,
            end_error(reason, lease_lost),
        )
        .await;
    // Defence in depth: a `turn` row references `channel_instance` (ON DELETE CASCADE), so a claimed row's instance exists; this only
    // covers an instance deleted between the claim and the End, and then the row is simply left for retention.
    if outcome == RouteOutcome::UnknownInstance {
        tracing::warn!(turn_id = %turn_id, instance_id = %row.channel_instance_id, "recovery: the End of a recovered turn found no instance; leaving end_routed_at unset");
        return outcome;
    }
    if row.kind == TurnKind::Scheduled
        && matches!(reason, EndReason::Interrupted | EndReason::Cancelled)
    {
        settle_scheduled_pending(
            deps,
            sink,
            &turn_id,
            &row.channel_instance_id,
            outcome.clone(),
            Some(&taken_fence(deps.background.instance_id(), row)),
        )
        .await;
    }
    let recorded =
        store::set_end_routed(&deps.pool, &taken_fence(deps.background.instance_id(), row))
            .await
            .map_err(kubeclaw_store::fence::FenceError::into_sqlx);
    if let Err(e) = recorded {
        tracing::warn!(error = %e, turn_id = %turn_id, "recovery: recording end_routed_at failed");
    }
    outcome
}

/// Whether a tick runs the full pass: `since_last_full` has reached [`FULL_PASS_EVERY`], with half a tick of tolerance (the interval
/// delivers ticks a little late, so the sixth 5 s tick would otherwise land just short of 30 s and the full pass would wait for the
/// seventh), or `tick` is at least that long.
fn full_pass_due(tick: Duration, since_last_full: Duration) -> bool {
    tick >= FULL_PASS_EVERY || since_last_full >= FULL_PASS_EVERY.saturating_sub(tick / 2)
}

/// The `turn_recovery` loop: a pass every `tick` (the first one a tick after start; the startup pass is `serve`'s own). A tick runs the
/// full pass ([`recover_pass`]) once [`FULL_PASS_EVERY`] has passed since the last one, or whenever `tick` is at least that long; the
/// ticks between run [`recover_claims`]. It ends on the shutdown signal.
pub fn spawn_recovery_loop(
    rec: Recovery,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
    tick: Duration,
) -> tokio::task::JoinHandle<()> {
    use crate::supervise::{self, FailureEpisode, PassResult, Transition};
    supervise::spawn_loop("turn_recovery", move |handle| async move {
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + tick, tick);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_full = Instant::now();
        let stop = shutdown.wait();
        tokio::pin!(stop);
        let mut episode = FailureEpisode::default();
        loop {
            tokio::select! {
                biased;
                () = &mut stop => {
                    handle.finish(); // the shutdown signal: a normal end
                    return;
                }
                _ = interval.tick() => {}
            }
            let full = full_pass_due(tick, last_full.elapsed());
            if full {
                last_full = Instant::now();
            }
            let pass = async {
                if full {
                    recover_pass(&rec).await
                } else {
                    recover_claims(&rec).await
                }
            };
            let result = AssertUnwindSafe(pass).catch_unwind().await;
            let failed = !matches!(result, Ok(Ok(_)));
            match episode.observe(failed) {
                Transition::Failed => {
                    tracing::warn!(result = ?result.as_ref().map(|r| r.as_ref().err()), "turn recovery pass failed; retrying at the next tick")
                }
                Transition::Recovered => tracing::info!("turn recovery recovered"),
                Transition::Unchanged => {}
            }
            handle.pass(match result {
                Ok(Ok(c)) => {
                    if c != RecoveryCounts::default() {
                        tracing::info!(?c, "turn recovery pass settled rows");
                    }
                    PassResult::Ok
                }
                Ok(Err(_)) => PassResult::Failed,
                Err(_) => PassResult::Panicked,
            });
        }
    })
}

#[cfg(test)]
mod end_code_tests {
    use super::*;

    #[test]
    fn the_full_pass_fires_on_the_sixth_five_second_tick_and_not_the_fifth() {
        let tick = RECOVERY_TICK_ACTIVE;
        // Ticks arrive a little late; the sixth is a hair short of 30 s since the last full pass when measured at its start.
        assert!(!full_pass_due(tick, Duration::from_millis(25_050)));
        assert!(full_pass_due(tick, Duration::from_millis(29_980)));
        assert!(full_pass_due(tick, Duration::from_secs(30)));
        assert!(full_pass_due(FULL_PASS_EVERY, Duration::ZERO));
        assert!(!full_pass_due(
            Duration::from_secs(10),
            Duration::from_secs(10)
        ));
    }

    #[test]
    fn a_locally_fenced_orphan_gets_the_lease_lost_code_and_every_other_end_the_restart_code() {
        let e = end_error(EndReason::Interrupted, true);
        assert_eq!(
            (e.code.as_str(), e.message.as_str()),
            (
                super::super::LEASE_LOST_CODE,
                super::super::LEASE_LOST_MESSAGE
            )
        );
        assert_eq!(
            end_error(EndReason::Interrupted, false).code,
            RESTARTED_CODE
        );
        assert_eq!(
            end_error(EndReason::Expired, false).message,
            EXPIRED_MESSAGE
        );
    }
}
