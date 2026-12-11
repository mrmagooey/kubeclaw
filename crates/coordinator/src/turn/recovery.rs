//! Restart recovery of durable turn rows (docs/specs/2026-11-30-v2-durable-turns.md T5-T8, T15).
//!
//! [`recover_pass`] claims the unfinished `turn` rows another process owned whose lease lapsed (`kubeclaw_store::turn::claim_lapsed`:
//! `FOR UPDATE SKIP LOCKED`, never this process's own) in batches of `CLAIM_BATCH` rows, one transaction per batch, and settles each:
//!
//! * `queued` inbound, young enough (`KUBECLAW_TURN_RECOVERY_MAX_AGE_SECS`): taken over (owner and lease) and, after the commit, admitted
//!   to the `TurnControl` in `created_at` order through `enter_recovered` (per-key FIFO and cap, no owner cap) and run by a detached task
//!   through the SAME function the live waiter path uses after its wait (`channel::run_recovered_inbound` -> `run_dequeued`: the three
//!   dequeue gates, then `run_accepted` under the ORIGINAL turn id). A key whose queue is full ends `expired`.
//! * `queued` older than the max age, or `0` (never resume): ended `expired`, with a coded End.
//! * `running` (any kind): ended `interrupted`, its history healed and its pending approvals cancelled, then a coded End. The periodic
//!   pass never resumes a running row; a follow-up's task is still `pending` and the delivery loop redelivers it as a new turn.
//!
//! [`recover_startup`] is the process's first pass (docs/specs/2026-12-01-v2-turn-resume.md sections 7 to 9): it claims EVERY unfinished row
//! of another owner whatever its lease (`startup_claim_all`; lapsed-only for tests that run two `Wiring`s on one database) and decides per
//! `running` row, by `resume_decide::decide`, whether to continue it from its durable transcript (`take_over_for_resume` plus a slot
//! reserved through `enter_recovered`) or end it `interrupted` as today. Phase 1 is database work only and fires the scheduler's gate on
//! EVERY exit; phase 2 starts the detached runs first, then heals and sends the Ends, in the background.
//!
//! The periodic pass also sweeps orphans (`sweep_orphans`): a `running` row of THIS process that no live turn holds, at two consecutive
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
use std::time::Duration;

use futures::FutureExt;
use kubeclaw_proto::channel::Error as WireError;
use kubeclaw_store::fence::Fence;
use kubeclaw_store::turn::{self as store, EndReason, ResumeRecord, TurnKind, TurnRow, TurnState};
use kubeclaw_store::PrincipalId;
use sqlx::Acquire;
use uuid::Uuid;

use super::control::{Admission, Entered, Owner, SlotKey};
use super::durable::{InboundTurnPayload, Phase1Signal, LEASE};
use super::metrics::{note_recovered, note_resume};
use super::resume::ResumedTurn;
use super::resume_decide::{decide, DbFacts, Outcome, ResumeCfg};
use super::TurnDeps;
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
/// gives the rest to the periodic pass, which never resumes (S3-2). The waits double from [`STARTUP_RETRY_BASE`]: 1 s, 2 s, 4 s.
pub const STARTUP_CLAIM_RETRIES: u32 = 3;
/// The first wait before a startup claim retry.
pub const STARTUP_RETRY_BASE: Duration = Duration::from_secs(1);
/// How often the `turn_recovery` loop runs a pass (the startup pass runs from `serve`).
pub const PASS_EVERY: Duration = Duration::from_secs(30);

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
    /// [`recover_startup`] claims every foreign unfinished row whatever its lease (`CoordinatorConfig::startup_claim_all`).
    pub claim_all: bool,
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
            // Resume off until `with_resume` says otherwise: the periodic pass never resumes, and a caller that only runs it needs no knobs.
            resume: ResumeCfg {
                max_resumes: 0,
                max_age: Duration::from_secs(3600),
            },
            claim_all: true,
            orphan_seen: Arc::default(),
            startup_done: Arc::new(AtomicBool::new(true)),
            sweep_hook: None,
            resume_fault: None,
            claim_fault: None,
            retry_base: STARTUP_RETRY_BASE,
        }
    }

    /// Makes [`recover_pass`] a no-op until [`recover_startup`] has returned (see the field). `serve` calls it on the one value its
    /// startup task and its periodic loop share.
    pub fn await_startup(mut self) -> Self {
        self.startup_done = Arc::new(AtomicBool::new(false));
        self
    }

    /// Sets the resume bounds and the claim mode of the startup pass (see the fields).
    pub fn with_resume(
        mut self,
        max_resumes: u32,
        resume_max_age: Duration,
        claim_all: bool,
    ) -> Self {
        self.resume = ResumeCfg {
            max_resumes,
            max_age: resume_max_age,
        };
        self.claim_all = claim_all;
        self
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

/// Settles one claimed row inside `conn` (a savepoint): the writes only, no I/O outside the database.
async fn settle_row(
    conn: &mut sqlx::PgConnection,
    rec: &Recovery,
    row: TurnRow,
    now: chrono::DateTime<chrono::Utc>,
    startup: bool,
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
        // The startup pass decides every `running` row (spec 8); the periodic pass never resumes.
        (_, TurnState::Running) if startup => {
            let facts = DbFacts {
                deps: &rec.deps,
                row: &row,
            };
            match decide(&row, &rec.resume, now, &facts).await {
                Ok(record) => {
                    // `resume_count < max` is re-checked by the update itself; a row it refuses has no resume left.
                    let max = i32::try_from(rec.resume.max_resumes).unwrap_or(i32::MAX);
                    if store::take_over_for_resume(&mut *conn, row.id, me, LEASE, max).await? {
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
                Some(p) if store::take_over(&mut *conn, row.id, me, LEASE).await? => {
                    let mut row = row;
                    row.execution += 1;
                    return Ok(RowOutcome::Resume(Box::new((row, p))));
                }
                // No readable payload (cannot happen: it is nulled only with the user row or at the end): nothing to run.
                _ => EndReason::Expired,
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
    if reason == EndReason::Interrupted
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
    if reason == EndReason::Interrupted {
        // The turn's pending, non-parked approvals can never be decided now (no live registry holds them): at startup
        // `sweep_on_start` already cancelled every one; this is the per-turn form for the 30 s loop.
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
}

/// One claim transaction of a pass: claims up to `limit` rows (`startup`: every unfinished row of another owner when `claim_all`, else
/// the lapsed ones; the periodic pass: the lapsed ones), settles each in a savepoint and commits. `Err` only when the transaction itself
/// failed (nothing of it is applied); a per-row problem rolls back that row's savepoint alone, is logged by row id, and leaves the row
/// for the next pass.
async fn claim_batch(
    rec: &Recovery,
    startup: bool,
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
    };
    if rec.claim_fault.as_ref().is_some_and(|f| f()) {
        anyhow::bail!("injected claim failure");
    }
    let mut tx = pool.begin().await?;
    // HA-D2: a takeover waits behind a frozen writer's open `FOR SHARE` for at most this long; the savepoint of that row then rolls
    // back and the row is left for the next pass.
    store::set_take_over_lock_timeout(&mut tx).await?;
    let rows = if startup && rec.claim_all {
        store::claim_all_foreign_unfinished_excluding(&mut tx, me, limit, exclude).await?
    } else {
        store::claim_lapsed_excluding(&mut tx, me, limit, exclude).await?
    };
    claimed.fetched = i64::try_from(rows.len()).unwrap_or(i64::MAX);
    if rows.is_empty() {
        tx.commit().await?;
        return Ok(claimed);
    }
    let now = chrono::Utc::now();
    for row in rows {
        let id = row.id;
        let mut sp = tx.begin().await?;
        match settle_row(&mut sp, rec, row, now, startup).await {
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
/// key's FIFO is kept across them.
async fn claim_and_admit(rec: &Recovery, startup: bool, counts: &mut RecoveryCounts) -> Phase1 {
    let mut out = Phase1 {
        spawns: Vec::new(),
        settled: Vec::new(),
        err: None,
    };
    let mut remaining = if startup {
        STARTUP_CLAIM_LIMIT
    } else {
        CLAIM_LIMIT
    };
    // The periodic pass has the next tick as its retry; the startup pass retries a few times with doubling waits, because a restart
    // often meets a database that is still warming up and the periodic pass ends (never resumes) what the startup pass leaves (S3-2).
    let retries = if startup { STARTUP_CLAIM_RETRIES } else { 0 };
    for attempt in 0..=retries {
        if attempt > 0 {
            let wait = rec.retry_base.saturating_mul(1u32 << (attempt - 1));
            tracing::warn!(
                attempt,
                wait_ms = wait.as_millis() as u64,
                "startup turn recovery: retrying the claim"
            );
            tokio::time::sleep(wait).await;
            out.err = None;
        }
        let mut failed: Vec<Uuid> = Vec::new();
        claim_batches(rec, startup, counts, &mut out, &mut remaining, &mut failed).await;
        if out.err.is_none() && failed.is_empty() {
            break;
        }
    }
    out
}

/// The batch loop of [`claim_and_admit`]; `failed` collects the rows whose savepoint rolled back.
async fn claim_batches(
    rec: &Recovery,
    startup: bool,
    counts: &mut RecoveryCounts,
    out: &mut Phase1,
    remaining: &mut i64,
    failed: &mut Vec<Uuid>,
) {
    while *remaining > 0 {
        let take = (*remaining).min(CLAIM_BATCH);
        let batch = match claim_batch(rec, startup, take, failed).await {
            Ok(b) => b,
            Err(e) => {
                out.err = Some(e);
                break;
            }
        };
        *remaining -= batch.fetched - i64::try_from(batch.failed.len()).unwrap_or(0);
        failed.extend(batch.failed);
        out.settled.extend(batch.settled);
        let (spawns, over_cap) = admit_runs(rec, batch.runs, counts).await;
        out.spawns.extend(spawns);
        out.settled.extend(over_cap);
        if batch.fetched < take {
            break;
        }
    }
}

/// One recovery pass (see the module doc). `Err` only when a claim transaction itself failed; a per-row problem rolls back that row's
/// savepoint alone, is logged by row id, and leaves the row for the next pass (the rows behind it are still settled). The detached runs
/// are started before anything that can fail or panic (the heal, the End sends): an admitted run holds its slot and its row is taken
/// over, so dropping it would leave the row unfinished for this process's life.
pub async fn recover_pass(rec: &Recovery) -> anyhow::Result<RecoveryCounts> {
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
    settled.extend(sweep_orphans(rec).await);
    heal_interrupted(rec, &settled).await;
    // Ends go out only now, after the commits.
    send_settled(rec, settled, &mut counts).await;
    match err {
        Some(e) => Err(e),
        None => Ok(counts),
    }
}

/// The process's first pass (spec 7): phase 1 claims every foreign unfinished row (in batches), decides each `running` one and reserves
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
    if control.is_shut_down() {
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
    let orphans: HashSet<Uuid> = rows
        .iter()
        .filter(|r| !control.is_live(&r.id.to_string()))
        .map(|r| r.id)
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
    out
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

/// Eager heal of the interrupted turns' histories, AFTER the claim transaction (so the row locks are not held across it), HOLDING
/// the conversation's slot: a live turn that started meanwhile cannot then be handed a synthetic `tool_result` for its own in-flight
/// `tool_use`. A busy slot skips the heal (the next turn's lazy heal covers it; a key reserved by a resumed row is skipped the same way,
/// its body closes its own dangling calls). Idempotent; a failure only leaves the lazy heal.
/// The slot is held under a fresh synthetic turn id that never runs: while held it counts in `TurnControl::counts()` (the in-flight
/// gauge) and `snapshot()` (the admin turn list), and the scheduler and delivery `try_start` see the key as busy, for the heal only.
async fn heal_interrupted(rec: &Recovery, settled: &[Settled]) {
    let pool = &rec.deps.pool;
    for s in settled
        .iter()
        .filter(|s| s.reason == EndReason::Interrupted)
    {
        let Some(conv) = s.row.conversation_id else {
            continue;
        };
        let adm = Admission {
            turn_id: Uuid::new_v4().to_string(),
            owner: Owner::new(PrincipalId(s.row.principal_id), ""),
            idempotency_key: None,
        };
        let key = SlotKey::new(&s.row.channel_instance_id, &s.row.conversation_ref);
        let Some(_slot) = rec.deps.turn_control.try_start(key, adm) else {
            tracing::debug!(turn_id = %s.row.id, "recovery: a live turn holds the conversation; the orphan tool_use heal is left to its next turn");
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
            _ => {
                counts.expired += 1;
                note_recovered("expired", 1);
            }
        }
        if let Some(outcome) = s.label {
            note_resume(s.row.kind.as_str(), outcome.as_str());
        }
        if s.send {
            send_end(&rec.deps, &rec.sink, &s.row, s.reason, s.lease_lost).await;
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
    outcome: crate::channel::registry::RouteOutcome,
    fence: Option<&Fence>,
) {
    use crate::channel::registry::RouteOutcome;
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

/// Sends the coded End of an ended row and records that the End path took it. A scheduled turn's pending delivery is cleared when its End
/// was delivered or cannot be redelivered (a non-acks instance buffers in memory only), so a lost End never wedges the schedule.
async fn send_end(
    deps: &TurnDeps,
    sink: &RegistryOutboundSink,
    row: &TurnRow,
    reason: EndReason,
    lease_lost: bool,
) {
    let turn_id = row.id.to_string();
    let outcome = sink
        .end_recovered(
            &row.channel_instance_id,
            &turn_id,
            &row.conversation_ref,
            end_error(reason, lease_lost),
        )
        .await;
    use crate::channel::registry::RouteOutcome;
    // Defence in depth: a `turn` row references `channel_instance` (ON DELETE CASCADE), so a claimed row's instance exists; this only
    // covers an instance deleted between the claim and the End, and then the row is simply left for retention.
    if outcome == RouteOutcome::UnknownInstance {
        tracing::warn!(turn_id = %turn_id, instance_id = %row.channel_instance_id, "recovery: the End of a recovered turn found no instance; leaving end_routed_at unset");
        return;
    }
    if row.kind == TurnKind::Scheduled && reason == EndReason::Interrupted {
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
    let recorded =
        store::set_end_routed(&deps.pool, &taken_fence(deps.background.instance_id(), row))
            .await
            .map_err(kubeclaw_store::fence::FenceError::into_sqlx);
    if let Err(e) = recorded {
        tracing::warn!(error = %e, turn_id = %turn_id, "recovery: recording end_routed_at failed");
    }
}

/// The `turn_recovery` loop: a pass every [`PASS_EVERY`] (the first one a period after start; the startup pass is `serve`'s own). It
/// ends on the shutdown signal.
pub fn spawn_recovery_loop(
    rec: Recovery,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
) -> tokio::task::JoinHandle<()> {
    use crate::supervise::{self, FailureEpisode, PassResult, Transition};
    supervise::spawn_loop("turn_recovery", move |handle| async move {
        let mut interval =
            tokio::time::interval_at(tokio::time::Instant::now() + PASS_EVERY, PASS_EVERY);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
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
            let result = AssertUnwindSafe(recover_pass(&rec)).catch_unwind().await;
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
