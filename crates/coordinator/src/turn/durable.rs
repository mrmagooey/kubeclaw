//! Durable turn records on the coordinator side (docs/specs/2026-11-30-v2-durable-turns.md T3-T5, T10-T12).
//!
//! The `turn` table itself lives in `kubeclaw_store::turn`; this module holds what the coordinator adds around it: the serde payload
//! of an admitted inbound ([`InboundTurnPayload`], the data fields of `channel::Accepted` plus the admitting credential's verified
//! hash), the row builders for the four turn sources, the best-effort end writes, the drop guard of `run_turn_inner`
//! ([`TurnRowGuard`]) and the `turn_lease` loop ([`spawn_lease_loop`]). Recovery (T3 of the plan) is added here later.
//!
//! A row write NEVER changes what a turn sends or blocks it: every write here logs a warning on a database error and carries on.

use std::time::Duration;

use kubeclaw_proto::channel::AttachmentRef;
use kubeclaw_store::fence::{Fence, FenceError, Fenced};
use kubeclaw_store::turn::{self as store, EndReason, NewTurn, TurnKind};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::control::Owner;
use super::lease;

/// How long a row's lease runs from each grant or renewal (T5).
pub const LEASE: Duration = Duration::from_secs(60);
/// How often the `turn_lease` loop renews this process's leases (T5): three renewals per lease.
pub const RENEW_EVERY: Duration = Duration::from_secs(20);

/// An attachment reference as stored in the payload (the proto type is not serde).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentPayload {
    pub uri: String,
    pub mime: String,
    pub size: u64,
    pub sha256: String,
    pub name: String,
}

impl From<&AttachmentRef> for AttachmentPayload {
    fn from(a: &AttachmentRef) -> Self {
        Self {
            uri: a.uri.clone(),
            mime: a.mime.clone(),
            size: a.size,
            sha256: a.sha256.clone(),
            name: a.name.clone(),
        }
    }
}

impl From<AttachmentPayload> for AttachmentRef {
    fn from(a: AttachmentPayload) -> Self {
        AttachmentRef {
            uri: a.uri,
            mime: a.mime,
            size: a.size,
            sha256: a.sha256,
            name: a.name,
        }
    }
}

/// T3: everything a recovered inbound turn needs that is data (nothing session-bound): the fields of `channel::Accepted` plus the
/// admitting credential's `verified_hash` (the dequeue gate re-checks it). Stored in `turn.payload` until the user `message` row exists
/// (T12). `Accepted` converts to and from it in `channel/mod.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboundTurnPayload {
    /// `Owner`: the principal and, for the anonymous principal only, the channel identity.
    pub owner_principal: Uuid,
    pub owner_anon_subject: Option<String>,
    pub principal: Uuid,
    pub idem: Option<String>,
    pub text: String,
    pub attachments: Vec<AttachmentPayload>,
    pub weak_sender: Option<String>,
    pub direct: bool,
    pub native_identity: String,
    pub conversation_kind: i32,
    pub native_message_id: String,
    pub claim: bool,
    pub verified_hash: String,
}

impl InboundTurnPayload {
    /// The `Owner` this payload was admitted under.
    pub fn owner(&self) -> Owner {
        Owner::from_parts(
            kubeclaw_store::PrincipalId(self.owner_principal),
            self.owner_anon_subject.clone(),
        )
    }
}

/// The row id of a turn id: `None` for a turn id that is not a uuid (a test's `"t1"`), which then has no row.
pub fn turn_uuid(turn_id: &str) -> Option<Uuid> {
    Uuid::parse_str(turn_id).ok()
}

/// The store link of a turn whose input a store write commits (`resume` record): `None` when `kind` is `None` or the turn id is not a
/// uuid (a test's `"t1"`), which has no row. The link carries the turn's own owner and execution ([`fence_of`]).
pub fn turn_link(
    deps: &super::TurnDeps,
    ctx: &super::TurnContext,
    kind: Option<TurnKind>,
) -> Option<kubeclaw_store::turn::TurnLink> {
    let f = fence_of(deps, &ctx.turn_id.0)?;
    Some(kubeclaw_store::turn::TurnLink {
        id: f.turn,
        kind: kind?,
        started_via: ctx.started_via.as_deref().map(str::to_string),
        owner: f.owner,
        execution: f.execution,
    })
}

/// Removes U+0000 from a text column value (`conversation_ref`, `source_ref`): Postgres TEXT cannot hold it, the same reason
/// [`scrub_nul`] cleans the payload. The slot key and the row then agree on the scrubbed form.
pub(crate) fn scrub_str(s: &str) -> String {
    s.replace('\0', "")
}

/// A row for an inbound turn (state is chosen by `admit_inbound_turn`).
pub fn inbound_row(
    owner: Uuid,
    turn_id: Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
    payload: &InboundTurnPayload,
) -> NewTurn {
    NewTurn {
        id: turn_id,
        kind: TurnKind::Inbound,
        channel_instance_id: channel_instance.to_string(),
        conversation_ref: scrub_str(conversation_ref),
        principal_id: principal,
        conversation_id: None,
        source_ref: None,
        // A plain data struct always serializes; the fallback only keeps this infallible.
        payload: serde_json::to_value(payload).ok().map(scrub_nul),
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        // The payload is nulled once the user message exists; `/stop` must still tell anonymous subjects apart.
        owner_subject: payload.owner_anon_subject.as_deref().map(scrub_str),
    }
}

/// jsonb cannot hold U+0000, and adapter-supplied strings can carry it. Removes it from every string of `v` (the user message row is
/// NUL-scrubbed the same way when the text is stored). Fields where the NUL changes the outcome (`native_message_id`,
/// `native_identity`) are made storable-or-empty by `Accepted::to_payload` BEFORE this runs.
fn scrub_nul(mut v: serde_json::Value) -> serde_json::Value {
    match &mut v {
        serde_json::Value::String(s) if s.contains('\0') => *s = s.replace('\0', ""),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| *x = scrub_nul(x.take())),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| *x = scrub_nul(x.take())),
        _ => {}
    }
    v
}

/// A row for a turn that holds its slot before it starts (scheduled T10, follow-ups T11): inserted `running`.
#[allow(clippy::too_many_arguments)]
pub fn running_row(
    owner: Uuid,
    kind: TurnKind,
    turn_id: Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    principal: Uuid,
    conversation: Uuid,
    source_ref: String,
) -> NewTurn {
    NewTurn {
        id: turn_id,
        kind,
        channel_instance_id: channel_instance.to_string(),
        conversation_ref: scrub_str(conversation_ref),
        principal_id: principal,
        conversation_id: Some(conversation),
        source_ref: Some(scrub_str(&source_ref)),
        payload: None,
        owner,
        lease: LEASE,
        resume: None,
        admitted_by: None,
        owner_subject: None,
    }
}

/// The fence of the turn `turn_id` as this process runs it (HA-D2): its row id, this instance as owner and the execution the turn was
/// registered (or announced by recovery) under. `None` for a turn id that is not a uuid, which has no row.
pub fn fence_of(deps: &super::TurnDeps, turn_id: &str) -> Option<Fence> {
    Some(Fence {
        turn: turn_uuid(turn_id)?,
        owner: deps.background.instance_id(),
        execution: deps.live_turns.announced_epoch(turn_id),
    })
}

/// Owner admission of a turn-attributed write that is not a turn-row or transcript write (quota, audit, notice, enqueue, egress
/// registration; class A of spec section 8 item 13): refused with [`Fenced`] when the turn was fenced or the lease clock is stale. A turn
/// that has no registration (a test, a direct call) passes: nothing is known against it.
pub fn admit(deps: &super::TurnDeps, ctx: &super::TurnContext) -> Result<(), Fenced> {
    admit_id(deps, &ctx.turn_id.0)
}

/// [`admit`] by turn id.
pub fn admit_id(deps: &super::TurnDeps, turn_id: &str) -> Result<(), Fenced> {
    match deps
        .live_turns
        .admit(turn_id, Some(deps.live_turns.announced_epoch(turn_id)))
    {
        super::live::Admission::Fenced => Err(Fenced),
        _ => Ok(()),
    }
}

/// Best-effort: ends the row of `turn_id` with `reason` for an owner-only fallback (the turn left the live set, so its execution is no
/// longer known in memory). A turn id that is not a uuid has no row; a database error is logged only. A row another instance holds is
/// left to it.
pub async fn end_row(deps: &super::TurnDeps, turn_id: &str, reason: EndReason) {
    let Some(id) = turn_uuid(turn_id) else { return };
    match store::end_if_owned(&deps.pool, id, deps.background.instance_id(), reason).await {
        Ok(_) => {}
        Err(FenceError::Fenced | FenceError::TimedOut(_)) => {
            tracing::info!(turn_id = %turn_id, reason = reason.as_str(), "the turn row is held elsewhere; not ending it")
        }
        Err(FenceError::Db(e)) => {
            tracing::warn!(error = %e, turn_id = %turn_id, reason = reason.as_str(), "ending the turn row failed; recovery will settle it")
        }
    }
}

/// T11: inserts a follow-up's row (`running`: its slot and lease are already held). Best-effort: a database error is logged and the
/// follow-up runs without a durable record, exactly as it ran before the table existed. The outcome is returned for a caller that
/// acts on a lost slot (HA R7: the slot index is the backstop of the admission lock); a caller that does not may ignore it.
pub async fn insert_followup_row(
    pool: &PgPool,
    row: NewTurn,
) -> Result<store::InsertRunning, sqlx::Error> {
    let id = row.id;
    let inserted = async {
        let mut conn = pool.acquire().await?;
        store::insert_running(&mut conn, &row).await
    }
    .await;
    log_followup_insert(id, &inserted);
    inserted
}

fn log_followup_insert(id: Uuid, inserted: &Result<store::InsertRunning, sqlx::Error>) {
    match inserted {
        Ok(store::InsertRunning::Inserted) => {}
        Ok(store::InsertRunning::SlotBusy) => {
            tracing::warn!(turn_id = %id, "the conversation slot row is held elsewhere; the follow-up runs without a durable record")
        }
        Err(e) => {
            tracing::warn!(error = %e, turn_id = %id, "recording a follow-up turn row failed; it runs without a durable record");
        }
    }
}

/// The admission lock a follow-up delivery holds in active mode (HA R7, HA-D9): taken without waiting, in a transaction that also
/// carries the follow-up's row insert, so a peer cannot take the slot between the check and the insert.
pub enum FollowupLock {
    /// Single mode: no lock, the process's in-memory slot is the whole story.
    NotNeeded,
    /// The lock is busy, or a `running` or `queued` row holds the key: defer, nothing consumed.
    Busy,
    /// The lock is held by this transaction (released at its commit or drop).
    Held(sqlx::Transaction<'static, sqlx::Postgres>),
}

/// Takes the admission lock of a follow-up's conversation in active mode and checks the key is free. A database error is the caller's
/// to treat as a deferral.
pub async fn lock_followup_slot(
    deps: &super::TurnDeps,
    instance: &str,
    conversation_ref: &str,
) -> Result<FollowupLock, sqlx::Error> {
    if !deps.background.singletons().is_active() {
        return Ok(FollowupLock::NotNeeded);
    }
    let mut tx = deps.pool.begin().await?;
    if !kubeclaw_store::turn_slot::try_lock_admission(&mut tx, instance, conversation_ref).await? {
        return Ok(FollowupLock::Busy);
    }
    if kubeclaw_store::turn_slot::occupied(&mut *tx, instance, conversation_ref).await? {
        return Ok(FollowupLock::Busy);
    }
    Ok(FollowupLock::Held(tx))
}

/// Records a follow-up's row under the lock of [`lock_followup_slot`]; `true` when the slot was lost to the unique index (the caller
/// drops its guard and defers). Any other failure is logged and the follow-up runs without a record, as without the lock.
pub async fn record_followup_row(deps: &super::TurnDeps, lock: FollowupLock, row: NewTurn) -> bool {
    let id = row.id;
    match lock {
        FollowupLock::Held(mut tx) => {
            let inserted = store::insert_running(&mut tx, &row).await;
            let committed = match inserted {
                Ok(store::InsertRunning::Inserted) => {
                    tx.commit().await.map(|()| store::InsertRunning::Inserted)
                }
                other => other,
            };
            log_followup_insert(id, &committed);
            matches!(committed, Ok(store::InsertRunning::SlotBusy))
        }
        // Single mode (no lock): a conflict is logged and the follow-up runs as it always did.
        _ => {
            let _ = insert_followup_row(&deps.pool, row).await;
            false
        }
    }
}

/// How long [`mark_running`] retries a `queued -> running` that the slot index refused (the previous holder's end write is in flight).
const MARK_RUNNING_RETRY: Duration = Duration::from_secs(2);
const MARK_RUNNING_STEP: Duration = Duration::from_millis(50);

/// Best-effort: `queued -> running` for the queued inbound path (T4). A write the slot index refuses (a row of the key still `running`:
/// the previous turn's panic-path end is in flight, or a dead owner's row is not yet recovered) is retried for a bounded time; if the
/// slot is still held the turn runs without a `running` record, as an admission that hit the same conflict does (`KeyOnly`).
pub async fn mark_running(deps: &super::TurnDeps, turn_id: &str) {
    let Some(f) = fence_of(deps, turn_id) else {
        return;
    };
    let deadline = tokio::time::Instant::now() + MARK_RUNNING_RETRY;
    loop {
        match store::mark_running(&deps.pool, &f, LEASE).await {
            Ok(_) => return,
            Err(FenceError::Fenced | FenceError::TimedOut(_)) => {
                tracing::info!(turn_id = %turn_id, "the turn row is held elsewhere; not marking it running");
                return;
            }
            Err(FenceError::Db(e)) if store::is_slot_violation(&e) => {
                if tokio::time::Instant::now() >= deadline {
                    tracing::warn!(error = %e, turn_id = %turn_id, "{}: the key's slot is still held in the database; running with the row still queued", store::SLOT_CONFLICT);
                    return;
                }
                tracing::debug!(turn_id = %turn_id, "{}: the key's slot is still held in the database; retrying", store::SLOT_CONFLICT);
                tokio::time::sleep(MARK_RUNNING_STEP).await;
            }
            Err(FenceError::Db(e)) => {
                tracing::warn!(error = %e, turn_id = %turn_id, "marking the turn row running failed");
                return;
            }
        }
    }
}

/// Best-effort: records the conversation of a turn once known.
pub async fn set_conversation(deps: &super::TurnDeps, turn_id: &str, conversation: Uuid) {
    let Some(f) = fence_of(deps, turn_id) else {
        return;
    };
    match store::set_conversation_id(&deps.pool, &f, conversation).await {
        Ok(_) => {}
        Err(FenceError::Fenced | FenceError::TimedOut(_)) => {
            tracing::info!(turn_id = %turn_id, "the turn row is held elsewhere; not recording its conversation")
        }
        Err(FenceError::Db(e)) => {
            tracing::warn!(error = %e, turn_id = %turn_id, "recording the turn row's conversation failed")
        }
    }
}

/// T4: held by `run_turn_inner` for the life of the turn. [`Self::end`] writes the row's end with an explicit reason (and disarms the
/// guard). A guard dropped without it (a panic, or a dropped future) SPAWNS a best-effort `failed` write: `Drop` never awaits
/// I/O. If the process is exiting the write may be lost; the row then stays `running` and recovery ends it `interrupted`, which is the
/// right outcome for a cut turn.
///
/// Shutdown flag (docs/specs/2026-12-01-v2-turn-resume.md section 11): once `TurnControl::shutdown` ran, the drop write is skipped, so a turn
/// cut by the drain keeps its row `running` and the next process resumes it.
pub struct TurnRowGuard {
    pool: PgPool,
    /// The turn's fence, captured at registration (`None`: no durable row, or the guard is disarmed).
    fence: Option<Fence>,
    control: std::sync::Arc<super::control::TurnControl>,
}

impl TurnRowGuard {
    /// `fence` is [`fence_of`] the turn, read after it registered (so it carries the registered execution); `None` for a turn id with
    /// no row.
    pub fn new(
        pool: &PgPool,
        control: &std::sync::Arc<super::control::TurnControl>,
        fence: Option<Fence>,
    ) -> Self {
        Self {
            pool: pool.clone(),
            fence,
            control: control.clone(),
        }
    }

    /// The fence the guard would end the row with (`None` once disarmed or ended).
    pub fn fence(&self) -> Option<Fence> {
        self.fence
    }

    /// Disarms the guard without writing: the row stays `running` (the shutdown flag's gate for a failing turn, spec 11 item 2).
    pub fn leave_running(&mut self) {
        self.fence = None;
    }

    /// Ends the row with `reason` under the turn's strict fence and disarms the drop guard. `Err(Fenced)`: another owner or execution
    /// holds the row, so nothing was written and the turn must write and send nothing more. A database error is logged only (recovery
    /// settles the row).
    pub async fn end(&mut self, reason: EndReason) -> Result<(), Fenced> {
        let Some(f) = self.fence.take() else {
            return Ok(());
        };
        let ended = match store::end(&self.pool, &f, reason).await {
            // A timeout is only fenced when the row says so (the row may still be ours, behind a slow database).
            Err(e @ FenceError::TimedOut(_)) => {
                Err(kubeclaw_store::fence::settle_timeout(&self.pool, &f, e).await)
            }
            other => other,
        };
        match ended {
            Ok(_) => Ok(()),
            Err(FenceError::Fenced | FenceError::TimedOut(_)) => Err(Fenced),
            Err(FenceError::Db(e)) => {
                tracing::warn!(error = %e, turn_id = %f.turn, reason = reason.as_str(), "ending the turn row failed; recovery will settle it");
                Ok(())
            }
        }
    }
}

impl Drop for TurnRowGuard {
    fn drop(&mut self) {
        let Some(f) = self.fence.take() else { return };
        // Spec 11 item 1: during the drain a cut turn keeps its row `running` for the next process to resume.
        if self.control.is_shut_down() {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let pool = self.pool.clone();
        rt.spawn(async move {
            match store::end(&pool, &f, EndReason::Failed).await {
                Ok(_) => {}
                Err(FenceError::Fenced | FenceError::TimedOut(_)) => tracing::info!(turn_id = %f.turn, "the turn row is held elsewhere; not ending it after an abnormal exit"),
                Err(FenceError::Db(e)) => tracing::warn!(error = %e, turn_id = %f.turn, "ending the turn row after an abnormal exit failed; recovery will settle it"),
            }
        });
    }
}

/// The startup recovery's phase-1 gate (docs/specs/2026-12-01-v2-turn-resume.md section 7): cloneable, fires once and stays fired. The
/// scheduler (and with it `task_tick`) waits on it; [`Phase1Signal`] fires it on EVERY exit of phase 1.
#[derive(Clone)]
pub struct Phase1Gate {
    tx: std::sync::Arc<tokio::sync::watch::Sender<bool>>,
}

impl Default for Phase1Gate {
    fn default() -> Self {
        Self::new()
    }
}

impl Phase1Gate {
    pub fn new() -> Self {
        Self {
            tx: std::sync::Arc::new(tokio::sync::watch::channel(false).0),
        }
    }

    /// Opens the gate (idempotent).
    pub fn fire(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_fired(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolves once the gate has fired (at once if it already has).
    pub async fn wait(&self) {
        let mut rx = self.tx.subscribe();
        // The sender lives in `self`, so the channel cannot close while this future exists.
        let _ = rx.wait_for(|fired| *fired).await;
    }

    /// The signal phase 1 holds: dropping it fires the gate.
    pub fn signal(&self) -> Phase1Signal {
        Phase1Signal(self.clone())
    }
}

/// A clone of the gate whose `Drop` fires it: held by the phase-1 task, so a success, an error return and a panic (unwinding drops it)
/// all open the gate.
pub struct Phase1Signal(Phase1Gate);

impl Phase1Signal {
    pub fn fire(&self) {
        self.0.fire();
    }
}

impl Drop for Phase1Signal {
    fn drop(&mut self) {
        self.0.fire();
    }
}

/// Waits for `gate` at most `cap`; on the cap fires it itself and returns `false` (`true` when phase 1 fired it in time).
pub async fn wait_gate_or_fire(gate: &Phase1Gate, cap: Duration) -> bool {
    if tokio::time::timeout(cap, gate.wait()).await.is_ok() {
        return true;
    }
    gate.fire();
    false
}

/// T5: the `turn_lease` loop. Every [`RENEW_EVERY`] it extends the lease of this process's unfinished rows (the first pass runs at
/// once). STOP DESIGN: it ends on the shutdown signal, between renewals (a renewal in flight is completed first), and the returned
/// handle resolves only after its last renewal, so a caller that awaits the handle can call `release_leases` knowing no later
/// renewal re-extends a released lease (T9 does this at the end of `serve`).
///
/// R2 (HA-D2): a renewal that succeeds confirms `live`'s lease clock by the instant taken before the statement; one that times out
/// ([`lease::RENEW_TIMEOUT`]) or fails confirms nothing, so the turns' own timers stop them before the lease lapses. A live turn the
/// statement did not renew whose row is held elsewhere is fenced (stopped locally).
pub fn spawn_lease_loop(
    pool: PgPool,
    owner: Uuid,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
    live: std::sync::Arc<super::live::LiveTurns>,
) -> tokio::task::JoinHandle<()> {
    spawn_lease_loop_with(pool, owner, shutdown, live, lease::LeaseTiming::default())
}

/// [`spawn_lease_loop`] with its own tick and renewal timeout (tests).
#[doc(hidden)]
pub fn spawn_lease_loop_with(
    pool: PgPool,
    owner: Uuid,
    shutdown: kubeclaw_broker::shutdown::Shutdown,
    live: std::sync::Arc<super::live::LiveTurns>,
    timing: lease::LeaseTiming,
) -> tokio::task::JoinHandle<()> {
    use crate::supervise::{self, FailureEpisode, PassResult, Transition};
    supervise::spawn_loop("turn_lease", move |handle| async move {
        let mut episode = FailureEpisode::default();
        let renew_pool = pool.clone();
        let judge_live = live.clone();
        run_lease_loop(
            timing,
            &live,
            shutdown.wait(),
            move || {
                let pool = renew_pool.clone();
                async move { store::renew_leases(&pool, owner, LEASE).await }
            },
            move |before, renewed| {
                let (pool, live) = (pool.clone(), judge_live.clone());
                async move { fence_lost_turns(&pool, owner, &live, before, &renewed, timing.timeout).await }
            },
            |error| {
                match episode.observe(error.is_some()) {
                    Transition::Failed => {
                        tracing::warn!(error = ?error, "renewing the turn row leases failed; retrying shortly")
                    }
                    Transition::Recovered => tracing::info!("renewing the turn row leases recovered"),
                    Transition::Unchanged => {}
                }
                handle.pass(if error.is_some() { PassResult::Failed } else { PassResult::Ok });
            },
        )
        .await;
        handle.finish(); // the shutdown signal: a normal end
    })
}

/// The renewal cadence without the database: `renew` is one renewal statement, `judge` runs after a healthy one on the turns that were
/// live before it (see [`fence_lost_turns`]), `on_pass` sees each pass's error. The first pass runs at once; a healthy one is followed by
/// the next [`lease::LeaseTiming::every`] after its START, a failed or timed-out one by [`lease::LeaseTiming::retry`] (HA-D2: one lost
/// renewal must not leave the turns a whole interval closer to their self-stop). Ends when `stop` resolves, between passes.
pub(crate) async fn run_lease_loop<R, RF, J, JF, P>(
    timing: lease::LeaseTiming,
    live: &super::live::LiveTurns,
    stop: impl std::future::Future<Output = ()>,
    mut renew: R,
    mut judge: J,
    mut on_pass: P,
) where
    R: FnMut() -> RF,
    RF: std::future::Future<Output = Result<Vec<(Uuid, i32)>, sqlx::Error>>,
    J: FnMut(Vec<(String, i32)>, Vec<(Uuid, i32)>) -> JF,
    JF: std::future::Future<Output = ()>,
    P: FnMut(Option<&anyhow::Error>),
{
    tokio::pin!(stop);
    let mut next = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            () = tokio::time::sleep_until(next) => {}
        }
        // The turns registered before the statement are judged by it; a later registration is not.
        let before = live.snapshot();
        let started = tokio::time::Instant::now();
        let result = match tokio::time::timeout(timing.timeout, renew()).await {
            Ok(r) => r.map_err(anyhow::Error::from),
            Err(_) => Err(anyhow::anyhow!(
                "the renewal timed out after {:?}",
                timing.timeout
            )),
        };
        match result {
            Ok(renewed) => {
                live.lease_clock().confirm(started);
                judge(before, renewed).await;
                on_pass(None);
                next = started + timing.every;
            }
            Err(e) => {
                on_pass(Some(&e));
                next = tokio::time::Instant::now() + timing.retry();
            }
        }
    }
}

/// Stops every live turn of `before` that `renewed` does not list and whose row is held elsewhere (`FenceState::Lost`). An absent row
/// (a turn without a durable record) or a row still ours changes nothing. The state read is bounded by `timeout` like the renewal: a
/// hung read judges nothing this tick.
async fn fence_lost_turns(
    pool: &PgPool,
    owner: Uuid,
    live: &super::live::LiveTurns,
    before: Vec<(String, i32)>,
    renewed: &[(Uuid, i32)],
    timeout: Duration,
) {
    use kubeclaw_store::fence::{self, FenceState};
    for (turn_id, execution) in before {
        let Some(id) = turn_uuid(&turn_id) else {
            continue;
        };
        if renewed.contains(&(id, execution)) {
            continue;
        }
        let f = Fence {
            turn: id,
            owner,
            execution,
        };
        match tokio::time::timeout(timeout, fence::state(pool, &f)).await {
            Ok(Ok(FenceState::Lost)) => {
                if live.fence_turn(&turn_id) {
                    tracing::warn!(turn_id = %turn_id, "a turn is no longer owned by this process (recovered elsewhere): stopping it");
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                tracing::warn!(error = %e, turn_id = %turn_id, "reading a turn row's fence state failed; the turn is not judged this tick")
            }
            Err(_) => {
                tracing::warn!(turn_id = %turn_id, "reading a turn row's fence state timed out; the turn is not judged this tick")
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_gate_stays_closed_until_fired_and_a_signal_fires_it_on_drop() {
        let gate = Phase1Gate::new();
        assert!(!gate.is_fired());
        assert!(tokio::time::timeout(Duration::from_millis(30), gate.wait())
            .await
            .is_err());
        drop(gate.signal());
        assert!(gate.is_fired());
        gate.wait().await;
        // A clone sees it too, and firing again is harmless.
        gate.clone().wait().await;
        gate.fire();
    }

    #[tokio::test]
    async fn the_gate_fires_on_success_error_and_panic_of_the_phase_1_task() {
        for how in ["success", "error", "panic"] {
            let gate = Phase1Gate::new();
            let signal = gate.signal();
            let task = tokio::spawn(async move {
                let _signal = signal;
                match how {
                    "panic" => panic!("phase 1 panicked"),
                    "error" => Err::<(), _>(anyhow::anyhow!("boom")),
                    _ => Ok(()),
                }
            });
            let _ = task.await;
            tokio::time::timeout(Duration::from_secs(2), gate.wait())
                .await
                .unwrap_or_else(|_| panic!("{how}: gate did not fire"));
        }
    }

    #[tokio::test]
    async fn the_cap_fires_the_gate_itself() {
        let gate = Phase1Gate::new();
        assert!(!wait_gate_or_fire(&gate, Duration::from_millis(20)).await);
        assert!(gate.is_fired());
        let fired = Phase1Gate::new();
        fired.fire();
        assert!(wait_gate_or_fire(&fired, Duration::from_millis(20)).await);
    }

    /// HA-D2 ruling: a failed or timed-out renewal is retried after 5 s, not after the full interval, so one lost renewal does not
    /// leave a turn's confirmation older than the 40 s self-stop allows.
    #[tokio::test(start_paused = true)]
    async fn a_timed_out_renewal_is_retried_after_five_seconds_and_does_not_stop_a_turn() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let live = std::sync::Arc::new(super::super::live::LiveTurns::default());
        let t0 = tokio::time::Instant::now();
        let mut guard = live
            .register("turn-1", kubeclaw_store::PrincipalId(Uuid::new_v4()), 0, 1)
            .unwrap();
        let stopped = tokio::spawn(async move { guard.stopped().await });
        let calls = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = calls.clone();
        let loop_live = live.clone();
        let lp = tokio::spawn(async move {
            run_lease_loop(
                lease::LeaseTiming::default(),
                &loop_live,
                std::future::pending::<()>(),
                move || {
                    let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
                    async move {
                        if n == 2 {
                            std::future::pending::<()>().await; // the second renewal hangs: it times out after 5 s
                        }
                        Ok(Vec::new())
                    }
                },
                |_, _| async {},
                |_| {},
            )
            .await
        });
        // Renewals start at 0 s, 20 s (hangs until 25 s) and, after the 5 s retry, 30 s.
        tokio::time::sleep(Duration::from_secs(31)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            live.lease_clock().last_confirmed() - t0,
            Duration::from_secs(30)
        );
        // The healthy cadence goes on, and the turn was never stopped.
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert!(
            !stopped.is_finished(),
            "one lost renewal must not stop the turn"
        );
        lp.abort();
        stopped.abort();
    }

    #[test]
    fn a_non_uuid_turn_id_has_no_row() {
        assert!(turn_uuid("t1").is_none());
        assert!(turn_uuid(&Uuid::new_v4().to_string()).is_some());
    }

    #[test]
    fn nul_is_scrubbed_from_every_string_of_a_payload() {
        let v =
            scrub_nul(serde_json::json!({"a": "x\u{0}y", "b": ["\u{0}z", 1], "c": {"d": "ok"}}));
        assert_eq!(
            v,
            serde_json::json!({"a": "xy", "b": ["z", 1], "c": {"d": "ok"}})
        );
    }

    #[test]
    fn nul_is_scrubbed_from_the_ref_columns() {
        let row = running_row(
            Uuid::new_v4(),
            TurnKind::Scheduled,
            Uuid::new_v4(),
            "chan",
            "ro\u{0}om",
            Uuid::new_v4(),
            Uuid::new_v4(),
            "s\u{0}1".into(),
        );
        assert_eq!(row.conversation_ref, "room");
        assert_eq!(row.source_ref.as_deref(), Some("s1"));
    }

    #[test]
    fn attachment_payload_round_trips() {
        let a = AttachmentRef {
            uri: "u".into(),
            mime: "m".into(),
            size: 7,
            sha256: "s".into(),
            name: "n".into(),
        };
        let back: AttachmentRef = AttachmentPayload::from(&a).into();
        assert_eq!(back, a);
    }
}
