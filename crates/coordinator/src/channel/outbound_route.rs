//! The outbox as the delivery path of active mode (HA R9, docs/specs/2026-12-11-v2-coordinator-ha.md HA-D16). Every must-deliver frame
//! (Start, End, ApprovalRequest, ApprovalResolved, Redact) is a `channel_outbound` row with an effective TARGET session: the session the
//! turn arrived on (`origin_session`) while its replica is alive, else the instance's CURRENT session (the alive one with the highest
//! `attach_seq`). The replica that holds a row's target sends it, on that session, in `id` order per target, and stops at the first row of
//! a target it cannot send (a row for another target never blocks it). Best-effort frames (chunk, thinking, presence, tool activity)
//! never become rows: they go live to the owner's own session, and only after that session took the turn's Start.
//!
//! Delivery guarantees (plan decisions 2 and 3): a row is sent while a slot of the target session's channel is held (`reserve_session`), so a
//! full channel leaves it untouched. A `redeliver` End (an `acks` instance) on a session that declared `acks` is sent, then recorded
//! with `mark_sent`, and stays pending until the adapter acks it (at-least-once). Every other row is claimed (`claim`, a CAS) after the
//! slot is held and before the send (at-most-once: a crash after the claim loses the frame). Single mode never builds an
//! [`ActiveOutbound`]; the sink takes today's branch first.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;

use chrono::{DateTime, Utc};
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_proto::channel::{
    coordinator_msg::Payload as CoordinatorPayload, ApprovalRequest, ApprovalResolved,
    CoordinatorMsg, Features, OutboundEnd, OutboundOrigin, OutboundStart, Redact,
};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::{self, Enqueued, FrameKind, FrameRow, NewFrame, ResendRow};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::signal_bus::{OutboxTopic, SignalBus, Wake};
use crate::supervise::PassResult;

use super::presence::{LocalSession, SessionPresence};
use super::registry::{ConnectionRegistry, RouteOutcome, SessionId};
use super::session_watch::SessionWatch;
use super::sink::{apply_features, EndParts, RegistryOutboundSink, StoreEndError};

/// Rows one drain reads at a time.
pub const DRAIN_BATCH: i64 = 64;

/// Due rows one resend pass reads.
const RESEND_BATCH: i64 = 1000;
/// How long a due schedule of an instance with no session anywhere waits before any replica fires it (HA-D17).
pub const NO_SESSION_FIRE_DELAY: std::time::Duration = std::time::Duration::from_secs(10);

/// Whether a frame is stored and delivered in order, or sent live to one session and dropped otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameClass {
    MustDeliver,
    BestEffort,
}

/// The class of a frame. `Registered` is the first frame of a session, written to that session's own stream, never queued.
pub fn class_of_payload(payload: &CoordinatorPayload) -> FrameClass {
    match payload {
        CoordinatorPayload::OutboundStart(_)
        | CoordinatorPayload::OutboundEnd(_)
        | CoordinatorPayload::ApprovalRequest(_)
        | CoordinatorPayload::ApprovalResolved(_)
        | CoordinatorPayload::Redact(_) => FrameClass::MustDeliver,
        CoordinatorPayload::OutboundChunk(_)
        | CoordinatorPayload::ThinkingDelta(_)
        | CoordinatorPayload::Presence(_)
        | CoordinatorPayload::ToolActivityEvent(_)
        | CoordinatorPayload::Registered(_) => FrameClass::BestEffort,
    }
}

/// A frame to store (`ActiveOutbound::enqueue` takes the same fields one by one).
pub struct Outgoing<'a> {
    pub instance: &'a str,
    pub turn_id: &'a str,
    pub conversation_ref: &'a str,
    pub kind: FrameKind,
    pub frame: &'a [u8],
    /// Store nothing unless a session of an alive replica exists (the text prompt and `approval_request`, plan decision 6).
    pub require_session: bool,
    /// Store nothing unless the frame's effective target session declared `approvals` (the structured approval request).
    pub require_approvals: bool,
    /// The `channel_session` row of the session the frame's turn arrived on ([`ActiveOutbound::origin_of`]); `None` for unsolicited work.
    pub origin: Option<Uuid>,
}

/// What one drain did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainReport {
    /// Rows sent on this replica (claimed and sent, or sent and marked), not the ones dropped for a missing feature.
    pub sent: usize,
    /// The ids of the rows counted in `sent`.
    pub sent_ids: Vec<i64>,
    /// `(turn_id, session)` of every Start this drain sent: the sink pins that turn's best-effort frames to the session.
    pub started: Vec<(String, SessionId)>,
    /// Rows still unsent in the batch when the drain stopped at one it could not send (a lower bound: later batches are not counted).
    pub waiting: usize,
}

/// Where a turn's best-effort frames go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamState {
    /// The turn's Start row is written (or about to be) and no drain of this replica has sent it yet: nothing streams. Whichever drain of
    /// this replica sends the Start (the sink's own, the loop's, a poll's) turns it into `Own`.
    Pending,
    /// This replica sent the turn's Start on this local session.
    Own(SessionId),
}

/// What the sink does with a best-effort frame of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamTarget {
    /// Send it live, pinned to this session (`None`: the instance's current session, as in single mode).
    Route(Option<SessionId>),
    /// Drop it without asking anyone.
    Drop,
}

/// The per-turn streaming state of the owner's sink (plan decision 5), shared by every drain path of the replica: no entry until the sink
/// registers the turn, [`StreamState::Pending`] from then until a drain of this replica sends the Start on a local session, then `Own`.
/// A Start sent by another replica never turns it `Own`. The End releases it. `ends` watches the End rows the sink is waiting on, so the
/// sink learns that SOME drain of this replica sent its End (the caller's own drain may have found the row already gone).
#[derive(Default)]
pub struct StreamStates {
    turns: Mutex<HashMap<String, StreamState>>,
    ends: Mutex<HashMap<String, bool>>,
}

impl StreamStates {
    /// Registers the turn before its Start is enqueued; an existing state (a repeated Start) is kept.
    pub fn begin(&self, turn_id: &str) {
        self.turns
            .lock()
            .unwrap()
            .entry(turn_id.to_string())
            .or_insert(StreamState::Pending);
    }

    /// A drain of this replica sent the Start of `turn_id` on `session`: a registered turn streams from now on.
    fn started(&self, turn_id: &str, session: SessionId) {
        if let Some(state) = self.turns.lock().unwrap().get_mut(turn_id) {
            *state = StreamState::Own(session);
        }
    }

    /// A conversation-less Start was delivered live on `session`.
    pub fn own(&self, turn_id: &str, session: SessionId) {
        self.turns
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), StreamState::Own(session));
    }

    pub fn target(&self, turn_id: &str) -> StreamTarget {
        match self.turns.lock().unwrap().get(turn_id) {
            Some(StreamState::Own(s)) => StreamTarget::Route(Some(*s)),
            _ => StreamTarget::Drop,
        }
    }

    pub fn release(&self, turn_id: &str) {
        self.turns.lock().unwrap().remove(turn_id);
    }

    /// The sink starts waiting for the End of `turn_id` to be sent by this replica. The returned guard stops the watch when it is
    /// finished or dropped, so a turn that is aborted mid-send cannot leak the entry.
    fn watch_end<'a>(&'a self, turn_id: &'a str) -> EndWatch<'a> {
        self.ends.lock().unwrap().insert(turn_id.to_string(), false);
        EndWatch {
            streams: self,
            turn_id,
        }
    }

    fn end_sent(&self, turn_id: &str) {
        if let Some(sent) = self.ends.lock().unwrap().get_mut(turn_id) {
            *sent = true;
        }
    }

    /// Stops watching; whether some drain of this replica sent the End meanwhile.
    fn unwatch_end(&self, turn_id: &str) -> bool {
        self.ends.lock().unwrap().remove(turn_id).unwrap_or(false)
    }
}

/// The watch of one turn's End row ([`StreamStates::watch_end`]): ends with [`EndWatch::finish`], or on drop when the turn is aborted.
struct EndWatch<'a> {
    streams: &'a StreamStates,
    turn_id: &'a str,
}

impl EndWatch<'_> {
    /// Stops watching; whether some drain of this replica sent the End meanwhile.
    fn finish(self) -> bool {
        self.streams.unwatch_end(self.turn_id)
    }
}

impl Drop for EndWatch<'_> {
    fn drop(&mut self) {
        self.streams.unwatch_end(self.turn_id);
    }
}

/// `Delivered` only for a stored must-deliver enqueue (plan decision 7, the approval gate's contract): no session, no conversation and every
/// error are `Dropped`, so the gate withdraws; an existing row is `Deduped`.
pub fn must_deliver_outcome(stored: &anyhow::Result<Enqueued>) -> RouteOutcome {
    match stored {
        Ok(Enqueued::Stored { .. }) => RouteOutcome::Delivered,
        Ok(Enqueued::Existing) => RouteOutcome::Deduped,
        Ok(Enqueued::NoConversation) | Ok(Enqueued::NoSession) | Err(_) => RouteOutcome::Dropped,
    }
}

/// Makes the sink an active-mode sink: the replica's session presence (the registry's, or a new one), the outbox path and the sink switch.
/// Idempotent. Called from wiring before any turn, recovery or listener can produce a frame.
pub fn install_active(
    pool: &PgPool,
    registry: &Arc<ConnectionRegistry>,
    sink: &RegistryOutboundSink,
    me: Uuid,
) -> Arc<ActiveOutbound> {
    if let Some(active) = sink.active() {
        return active.clone();
    }
    let presence = match registry.presence() {
        Some(p) => p.clone(),
        None => {
            let p = SessionPresence::new(pool.clone(), me);
            registry.set_presence(p.clone());
            p
        }
    };
    let active = ActiveOutbound::new(pool.clone(), me, registry.clone(), presence);
    sink.set_active(active.clone());
    active
}

enum Step {
    Next,
    Stop,
}

/// The wire message of a stored frame for a session with `features`, or the reason it is not sent.
enum Built {
    Send(Box<CoordinatorMsg>),
    Drop(&'static str),
}

fn build_msg(row: &FrameRow, features: &Features) -> Built {
    fn msg(p: CoordinatorPayload) -> Built {
        Built::Send(Box::new(CoordinatorMsg { payload: Some(p) }))
    }
    let bytes = row.frame.as_slice();
    match row.kind {
        FrameKind::Start => match OutboundStart::decode(bytes) {
            Ok(m) => msg(CoordinatorPayload::OutboundStart(m)),
            Err(_) => Built::Drop("undecodable"),
        },
        FrameKind::End => match OutboundEnd::decode(bytes) {
            Ok(m) => msg(CoordinatorPayload::OutboundEnd(apply_features(m, features))),
            Err(_) => Built::Drop("undecodable"),
        },
        FrameKind::ApprovalRequest if !features.approvals => {
            Built::Drop("session declared no approvals")
        }
        FrameKind::ApprovalResolved if !features.approvals => {
            Built::Drop("session declared no approvals")
        }
        FrameKind::Redact if !features.redaction => Built::Drop("session declared no redaction"),
        FrameKind::ApprovalRequest => match ApprovalRequest::decode(bytes) {
            Ok(m) => msg(CoordinatorPayload::ApprovalRequest(m)),
            Err(_) => Built::Drop("undecodable"),
        },
        FrameKind::ApprovalResolved => match ApprovalResolved::decode(bytes) {
            Ok(m) => msg(CoordinatorPayload::ApprovalResolved(m)),
            Err(_) => Built::Drop("undecodable"),
        },
        FrameKind::Redact => match Redact::decode(bytes) {
            Ok(m) => msg(CoordinatorPayload::Redact(m)),
            Err(_) => Built::Drop("undecodable"),
        },
    }
}

/// The outbox as the delivery path of one active replica.
pub struct ActiveOutbound {
    pool: PgPool,
    me: Uuid,
    registry: Arc<ConnectionRegistry>,
    presence: Arc<SessionPresence>,
    /// One drain per instance at a time (in this process); two replicas can still race, which the claim CAS settles.
    drains: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    pub streams: StreamStates,
    /// Set by the drain (HA-D22); read by the unsolicited-work gates ([`Self::session_here`], [`Self::may_fire_schedule`]).
    draining: std::sync::atomic::AtomicBool,
    /// Test hook: the next outbox drain stops after reading its rows (see [`Self::pause_drain_after_read`]).
    drain_pause: Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
}

impl ActiveOutbound {
    pub fn new(
        pool: PgPool,
        me: Uuid,
        registry: Arc<ConnectionRegistry>,
        presence: Arc<SessionPresence>,
    ) -> Arc<Self> {
        Arc::new(ActiveOutbound {
            pool,
            me,
            registry,
            presence,
            drains: Mutex::new(HashMap::new()),
            streams: StreamStates::default(),
            draining: std::sync::atomic::AtomicBool::new(false),
            drain_pause: Mutex::new(None),
        })
    }

    /// The replica drains: no unsolicited work is started from now on. Never cleared.
    pub fn set_draining(&self) {
        self.draining
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Stores one unsolicited frame (no origin session: it goes to the instance's current session) in its own transaction (`redeliver` is
    /// set for an `End` of an instance whose adapter declared `acks`). The row is durable when this returns `Stored`; a `kc_outbox` notify
    /// went out with the commit. Nothing is sent here: call [`Self::drain`].
    pub async fn enqueue(
        &self,
        instance: &str,
        turn_id: &str,
        conversation_ref: &str,
        kind: FrameKind,
        frame: Vec<u8>,
        require_session: bool,
    ) -> anyhow::Result<Enqueued> {
        let out = Outgoing {
            instance,
            turn_id,
            conversation_ref,
            kind,
            frame: &frame,
            require_session,
            require_approvals: false,
            origin: None,
        };
        self.enqueue_in_own_tx(&out).await
    }

    /// [`Self::enqueue`] for a borrowed frame.
    pub async fn enqueue_in_own_tx(&self, out: &Outgoing<'_>) -> anyhow::Result<Enqueued> {
        let mut tx = self.pool.begin().await?;
        let stored = self.enqueue_in(&mut tx, out).await?;
        tx.commit().await?;
        Ok(stored)
    }

    /// [`Self::enqueue`] inside the caller's transaction (the fenced End shares one with the turn row's end). The caller commits.
    pub async fn enqueue_in(
        &self,
        conn: &mut PgConnection,
        out: &Outgoing<'_>,
    ) -> anyhow::Result<Enqueued> {
        let redeliver = out.kind == FrameKind::End && self.registry.instance_acks(out.instance);
        self.enqueue_with(conn, out, redeliver).await
    }

    /// [`Self::enqueue_in`] with `redeliver` chosen by the caller (the End of an ephemeral reply is never resent).
    async fn enqueue_with(
        &self,
        conn: &mut PgConnection,
        out: &Outgoing<'_>,
        redeliver: bool,
    ) -> anyhow::Result<Enqueued> {
        channel_outbound::enqueue_frame(
            conn,
            &NewFrame {
                instance: out.instance,
                turn_id: out.turn_id,
                kind: out.kind,
                conversation_ref: out.conversation_ref,
                frame: out.frame,
                redeliver,
                require_session: out.require_session,
                require_approvals: out.require_approvals,
                origin_session: out.origin,
            },
        )
        .await
    }

    /// The table row of the local session a turn is pinned to (the session its inbound arrived on): the frame's `origin_session`. `None`
    /// for an unpinned turn or a session this replica has no row for.
    pub fn origin_of(&self, pin: Option<SessionId>) -> Option<Uuid> {
        pin.and_then(|s| self.presence.uuid_of(s))
    }

    /// An End row was sent here: the sink waiting on it learns that, and the schedule that produced the turn clears its `pending_delivery`
    /// (the registry's `on_redelivered` hook, which the in-memory buffer fired on a redelivered End; keyed by turn id, so it works for an
    /// End sent on a replica other than the one that ran the turn).
    fn end_was_sent(&self, turn_id: &str) {
        self.streams.end_sent(turn_id);
        self.registry.fire_redelivered(turn_id);
    }

    /// Whether the End of `turn_id` is stored in the outbox (any state: an acked End leaves a tombstone). A failed read says no.
    pub async fn end_stored(&self, instance: &str, turn_id: &str) -> bool {
        match channel_outbound::exists_for_turn(&self.pool, instance, turn_id).await {
            Ok(stored) => stored,
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, turn_id, "reading whether the End is stored failed");
                false
            }
        }
    }

    /// Whether the instance's current session is on this replica (HA-D17); an error reads as no.
    /// A draining replica answers no: it starts no unsolicited work (HA-D22), so a peer holding the current session does.
    pub async fn session_here(&self, instance: &str) -> bool {
        if self.is_draining() {
            return false;
        }
        self.presence
            .current_local(&self.registry, instance)
            .await
            .is_some()
    }

    /// Where the instance's current session is for a task delivery (HA-D17, HA R11), from one read of the table. A draining replica answers
    /// elsewhere: it starts no unsolicited work (HA-D22) and must not count attempts for a peer. An error reads as elsewhere too, as
    /// `may_fire_schedule` reads an error as "may not fire": the row is left untouched (no attempt without a delivery failure behind it),
    /// and the 24 h age cap still bounds it on any replica.
    pub async fn session_place(&self, instance: &str) -> crate::turn::SessionPlace {
        use super::presence::CurrentPlace;
        use crate::turn::SessionPlace;
        if self.is_draining() {
            return SessionPlace::Elsewhere;
        }
        match self
            .presence
            .try_current_place(&self.registry, instance)
            .await
        {
            Ok(CurrentPlace::Here(_)) => SessionPlace::Here,
            Ok(CurrentPlace::Elsewhere) => SessionPlace::Elsewhere,
            Ok(CurrentPlace::Nowhere) => SessionPlace::Nowhere,
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, "reading the current channel session failed");
                SessionPlace::Elsewhere
            }
        }
    }

    /// The schedule firing rule (HA-D17), decided on the database clock in one statement; an error reads as "may not fire".
    pub async fn may_fire_schedule(&self, instance: &str, due_since: DateTime<Utc>) -> bool {
        if self.is_draining() {
            return false;
        }
        let secs = NO_SESSION_FIRE_DELAY.as_secs() as i64;
        match kubeclaw_store::channel_session::may_fire(
            &self.pool, instance, self.me, due_since, secs,
        )
        .await
        {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, "reading the firing rule failed");
                false
            }
        }
    }

    /// The declared features of the instance's current session wherever it is ([`Self::target_features`] with no origin).
    pub async fn current_features(&self, instance: &str) -> Option<Features> {
        self.target_features(instance, None).await
    }

    /// The declared features of the effective target session of a frame whose origin session row is `origin`: the origin session while its
    /// replica is alive, else the instance's current session. This replica's own session is authoritative when the target is local, else
    /// the row's stored features (plan decision 12). `None` with no alive session or on an error.
    pub async fn target_features(&self, instance: &str, origin: Option<Uuid>) -> Option<Features> {
        // The table query comes before the local fast path, also when the target is local: only the table says which session is effective
        // (the origin while alive, else the highest `attach_seq`). The local registry then only supplies that session's features.
        let row = match kubeclaw_store::channel_session::effective(&self.pool, instance, origin)
            .await
        {
            Ok(row) => row?,
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, "reading the target channel session failed");
                return None;
            }
        };
        if row.instance == self.me {
            let local = self
                .presence
                .locals()
                .into_iter()
                .find(|s| s.row == row.session_id);
            if let Some(f) = local.and_then(|s| self.registry.session_features(instance, s.local)) {
                return Some(f);
            }
        }
        super::presence::features_of(&row.features)
    }

    pub fn presence(&self) -> &Arc<SessionPresence> {
        &self.presence
    }

    fn drain_lock(&self, instance: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.drains
            .lock()
            .unwrap()
            .entry(instance.to_string())
            .or_default()
            .clone()
    }

    /// Sends the instance's unsent rows whose effective target session is one of this replica's sessions, each on its target, in `id`
    /// order per target; returns at once when this replica holds no session of the instance. Stops at the first row of a target it cannot
    /// send (a full or gone channel), never skipping ahead on that target: a newer Start is not sent while an older row of its target
    /// waits. A row for another target never blocks this one. An error is logged and ends the drain (the next signal or poll retries).
    pub async fn drain(&self, instance: &str) -> DrainReport {
        // Cheap: no local session of the instance, nothing to send (and no query).
        if self.presence.locals_of(instance).is_empty() {
            return DrainReport::default();
        }
        let lock = self.drain_lock(instance);
        let _one_at_a_time = lock.lock().await;
        self.drain_locked(instance).await
    }

    /// The body of [`Self::drain`]; the caller holds the instance's drain lock.
    async fn drain_locked(&self, instance: &str) -> DrainReport {
        let mut report = DrainReport::default();
        let locals = self.presence.locals_of(instance);
        if let Err(e) = self.drain_rows(instance, locals, &mut report).await {
            tracing::warn!(error = ?e, instance_id = instance, "draining the channel outbox failed");
        }
        report
    }

    /// Holds the instance's drain lock, as a drain in flight does (a forced race in a test).
    #[doc(hidden)]
    pub async fn hold_drain_for_test(&self, instance: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.drain_lock(instance).lock_owned().await
    }

    /// A drain that runs while the test holds the lock (the loop's drain winning the race against the sink's own).
    #[doc(hidden)]
    pub async fn drain_while_held_for_test(
        &self,
        instance: &str,
        _held: &tokio::sync::OwnedMutexGuard<()>,
    ) -> DrainReport {
        self.drain_locked(instance).await
    }

    /// Test hook: the next outbox drain stops after it read its rows, before it sends any. `(reached, release)`: `reached` is notified
    /// when it is parked, it goes on once `release` is notified (both `notify_one`).
    #[doc(hidden)]
    pub fn pause_drain_after_read(&self) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
        let pair = (
            Arc::new(tokio::sync::Notify::new()),
            Arc::new(tokio::sync::Notify::new()),
        );
        *self.drain_pause.lock().unwrap() = Some(pair.clone());
        pair
    }

    async fn drain_pause_point(&self) {
        let pause = self.drain_pause.lock().unwrap().take();
        if let Some((reached, release)) = pause {
            reached.notify_one();
            release.notified().await;
        }
    }

    /// [`Self::drain`] of every instance this replica holds a session of; returns the number of rows sent.
    pub async fn drain_here(&self) -> usize {
        let instances: BTreeSet<String> = self
            .presence
            .locals()
            .into_iter()
            .map(|s| s.instance_id)
            .collect();
        let mut sent = 0;
        for instance in instances {
            sent += self.drain(&instance).await.sent;
        }
        sent
    }

    /// Reads the unsent rows of `locals` (this replica's sessions of the instance) and sends them. A target that could not take a row is
    /// left out of the next read, so rows behind it wait while the other targets go on.
    async fn drain_rows(
        &self,
        instance: &str,
        mut open: Vec<LocalSession>,
        report: &mut DrainReport,
    ) -> anyhow::Result<()> {
        while !open.is_empty() {
            let targets: Vec<Uuid> = open.iter().map(|l| l.row).collect();
            let rows =
                channel_outbound::unsent_for_sessions(&self.pool, instance, &targets, DRAIN_BATCH)
                    .await?;
            let batch = rows.len() as i64;
            self.drain_pause_point().await;
            let mut stopped: HashSet<Uuid> = HashSet::new();
            for row in rows {
                let Some(target) = row.target else { continue };
                if stopped.contains(&target) {
                    report.waiting += 1;
                    continue;
                }
                let Some(local) = open.iter().find(|l| l.row == target).map(|l| l.local) else {
                    continue;
                };
                // The snapshot can be older than the session (a drain closed it meanwhile): a row whose target is gone is a peer's.
                if self.presence.uuid_of(local) != Some(target) {
                    continue;
                }
                if let Step::Stop = self.send_row(instance, local, row, report).await? {
                    report.waiting += 1;
                    stopped.insert(target);
                }
            }
            open.retain(|l| !stopped.contains(&l.row));
            if batch < DRAIN_BATCH {
                return Ok(());
            }
        }
        Ok(())
    }

    /// One row: the slot first, then claim (or, for an `acks` End, send and mark), so a full channel leaves the row untouched.
    async fn send_row(
        &self,
        instance: &str,
        local: SessionId,
        row: FrameRow,
        report: &mut DrainReport,
    ) -> anyhow::Result<Step> {
        let Some(target) = row.target else {
            return Ok(Step::Next);
        };
        // The row's own target session, not the registry's routing pointer (the most recent local attach), which can differ from the table.
        let Some(slot) = self.registry.reserve_session(instance, local) else {
            return Ok(Step::Stop);
        };
        let msg = match build_msg(&row, &slot.features) {
            Built::Send(msg) => msg,
            Built::Drop(why) => {
                tracing::debug!(instance_id = instance, turn_id = %row.turn_id, kind = row.kind.as_str(), why, "a stored channel frame is dropped, not sent");
                channel_outbound::claim_on_session(&self.pool, row.id, self.me, target).await?;
                return Ok(Step::Next);
            }
        };
        if row.redeliver && slot.features.acks {
            // No session fence here: if the stream closes between the local check and the send, the frame is lost on this replica, but
            // `mark_sent` leaves the row `pending` with `next_resend_at` set, and the resend pass sends it on the session that is then
            // current (a peer's), at most one resend backoff late. At least once, never lost.
            slot.permit.send(Ok(*msg));
            channel_outbound::mark_sent(&self.pool, row.id).await?;
        } else {
            if channel_outbound::claim_on_session(&self.pool, row.id, self.me, target)
                .await?
                .is_none()
            {
                // Another drain (another replica, during a move) took it, or the session closed: not ours to send.
                return Ok(Step::Next);
            }
            slot.permit.send(Ok(*msg));
        }
        report.sent += 1;
        report.sent_ids.push(row.id);
        match row.kind {
            FrameKind::Start => {
                self.streams.started(&row.turn_id, slot.session);
                report.started.push((row.turn_id, slot.session));
            }
            FrameKind::End => self.end_was_sent(&row.turn_id),
            _ => {}
        }
        Ok(Step::Next)
    }

    /// Resends the `acks` Ends that were sent and not acked and are due at `now`, on their effective target session when this replica holds
    /// it and it declared `acks` (the unsent rows are the drain's: the two never send one row). Returns how many were resent.
    pub async fn resend_due(&self, now: DateTime<Utc>) -> anyhow::Result<usize> {
        let locals = self.presence.locals();
        if locals.is_empty() {
            return Ok(0);
        }
        let targets: Vec<Uuid> = locals.iter().map(|l| l.row).collect();
        let rows =
            channel_outbound::due_sent_resends_to(&self.pool, &targets, now, RESEND_BATCH).await?;
        let (mut resent, mut skip) = (0, HashSet::new());
        for row in rows {
            let Some(local) = locals.iter().find(|l| l.row == row.target) else {
                continue;
            };
            if skip.contains(&row.target) {
                continue;
            }
            match self
                .resend_one(&local.instance_id, local.local, &row)
                .await?
            {
                Some(true) => resent += 1,
                Some(false) => {}
                None => {
                    skip.insert(row.target);
                }
            }
        }
        Ok(resent)
    }

    /// `Some(true)` sent, `Some(false)` the row was dealt with without a send, `None` the target cannot take a resend now.
    async fn resend_one(
        &self,
        instance: &str,
        local: SessionId,
        row: &ResendRow,
    ) -> anyhow::Result<Option<bool>> {
        let Some(slot) = self.registry.reserve_session(instance, local) else {
            return Ok(None);
        };
        if !slot.features.acks {
            return Ok(None);
        }
        let Ok(end) = OutboundEnd::decode(row.end_frame.as_slice()) else {
            tracing::warn!(instance_id = instance, turn_id = %row.turn_id, "stored channel end does not decode; marking it failed");
            if channel_outbound::fail(&self.pool, instance, &row.turn_id, "undecodable", "").await?
            {
                crate::outbox_metrics::note_gave_up("channel_outbound", 1);
            }
            return Ok(Some(false));
        };
        let end = apply_features(end, &slot.features);
        slot.permit.send(Ok(CoordinatorMsg {
            payload: Some(CoordinatorPayload::OutboundEnd(end)),
        }));
        channel_outbound::mark_sent(&self.pool, row.id).await?;
        self.registry.fire_redelivered(&row.turn_id);
        Ok(Some(true))
    }
}

impl ActiveOutbound {
    /// Starts the supervised `channel_outbox_drain` loop. It drains every instance this replica holds a session of at the start (the
    /// watch's change feed has no replay), then on every wake: a `kc_outbox` signal drains that instance when a session of it is local; a
    /// poll or resync drains them all; a change of the instance's local current session or of its set of alive sessions (an attach, a
    /// promotion, a session ending, a peer going silent) drains that instance, and a lagged feed drains them all.
    pub fn spawn_drain(
        self: &Arc<Self>,
        watch: Arc<SessionWatch>,
        bus: &Arc<SignalBus>,
        poll: Duration,
        shutdown: Shutdown,
    ) {
        let this = self.clone();
        let mut sub = bus.subscribe::<OutboxTopic>();
        let mut changed = Some(watch.subscribe_current());
        crate::supervise::spawn_loop("channel_outbox_drain", move |handle| async move {
            // Held for the life of the loop: its change feed never closes under the receiver.
            let _watch = watch;
            let mut stop = Box::pin(shutdown.wait());
            this.drain_here().await;
            handle.pass(PassResult::Ok);
            loop {
                tokio::select! {
                    _ = &mut stop => {
                        handle.finish();
                        return;
                    }
                    moved = next_change(&mut changed) => match moved {
                        Ok(instance) => {
                            this.drain(&instance).await;
                        }
                        // The feed has no replay: a lagged receiver scans everything.
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            this.drain_here().await;
                        }
                        // The feed is gone for good: stop listening on it (the signal and the poll still drain), never spin on it.
                        Err(broadcast::error::RecvError::Closed) => {
                            changed = None;
                            this.drain_here().await;
                        }
                    },
                    wake = sub.wait(poll) => match wake {
                        Wake::Signal(instance) => {
                            this.drain(&instance).await;
                        }
                        Wake::Poll | Wake::Resync => {
                            this.drain_here().await;
                        }
                    },
                }
                handle.pass(PassResult::Ok);
            }
        });
    }
}

/// The next change of the local current session, or never once the feed is closed.
async fn next_change(
    rx: &mut Option<broadcast::Receiver<String>>,
) -> Result<String, broadcast::error::RecvError> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

impl RegistryOutboundSink {
    /// The Start of a turn in active mode: stored, then drained at once; the turn streams on the session that took it, if this replica sent
    /// it. A conversation-less Start stays live (plan decision 17). No error reaches the turn: a Start that is not delivered only turns
    /// streaming off, and the End still goes through the outbox.
    pub(super) async fn start_active(
        &self,
        active: &Arc<ActiveOutbound>,
        turn_id: &str,
        conversation_ref: &str,
    ) {
        let Some((instance, start, target)) = self.shape_start(turn_id, conversation_ref) else {
            return;
        };
        let frame = start.encode_to_vec();
        // Registered BEFORE the row exists, so whichever drain of this replica sends it (this call's, the loop's) finds the turn.
        active.streams.begin(turn_id);
        let out = Outgoing {
            instance: &instance,
            turn_id,
            conversation_ref,
            kind: FrameKind::Start,
            frame: &frame,
            require_session: false,
            require_approvals: false,
            origin: active.origin_of(target),
        };
        match active.enqueue_in_own_tx(&out).await {
            Ok(Enqueued::Stored { .. }) => {
                active.drain(&instance).await;
            }
            Ok(Enqueued::NoConversation) => {
                if self
                    .registry
                    .route_start_unbuffered_to(&instance, start, target)
                    == RouteOutcome::Delivered
                {
                    if let Some(session) =
                        target.or_else(|| self.registry.current_session_id(&instance))
                    {
                        active.streams.own(turn_id, session);
                    }
                }
            }
            Ok(Enqueued::Existing) | Ok(Enqueued::NoSession) => {}
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = %instance, turn_id, "storing a channel start failed; the turn does not stream");
            }
        }
    }

    /// The End of a turn in active mode (plan decisions 7, 10, 11, 17): stored (with the turn row's fenced end in one transaction when one is
    /// staged), then drained. `Delivered` only when THIS drain sent it; `Buffered` when it is stored and waits for a session (here or on
    /// another replica); `Deduped` when an End of the turn already exists; a conversation-less End is live or dropped, never a row; a database
    /// error takes today's in-memory path.
    pub(super) async fn finish_active(
        &self,
        active: &Arc<ActiveOutbound>,
        turn_id: &str,
        parts: &EndParts,
        end: OutboundEnd,
        staged: Option<(
            kubeclaw_store::fence::Fence,
            kubeclaw_store::turn::EndReason,
        )>,
    ) -> RouteOutcome {
        let instance = parts.instance_id.as_str();
        let frame = end.encode_to_vec();
        let out = Outgoing {
            instance,
            turn_id,
            conversation_ref: &parts.conversation_ref,
            kind: FrameKind::End,
            frame: &frame,
            require_session: false,
            require_approvals: false,
            origin: active.origin_of(parts.target),
        };
        let watch = active.streams.watch_end(turn_id);
        let stored = match staged {
            Some((fence, reason)) => self.enqueue_staged_end(active, &out, fence, reason).await,
            None => active
                .enqueue_in_own_tx(&out)
                .await
                .map_err(StoreEndError::Other),
        };
        if matches!(stored, Ok(Enqueued::Stored { .. })) {
            active.drain(instance).await;
        }
        // Whichever drain of this replica sent the End (this one, or the loop's that got there first) counts.
        let sent_here = watch.finish();
        match stored {
            Ok(Enqueued::Stored { .. }) => {
                if sent_here {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Buffered
                }
            }
            Ok(Enqueued::Existing) => RouteOutcome::Deduped,
            Ok(Enqueued::NoSession) => RouteOutcome::Buffered,
            Ok(Enqueued::NoConversation) => {
                self.route_unstored_end(instance, turn_id, end, parts.target)
            }
            Err(StoreEndError::Fenced) => {
                tracing::warn!(
                    instance_id = instance,
                    turn_id,
                    "a fenced turn's End was not stored: another process holds the turn row"
                );
                self.fenced_ends.lock().unwrap().insert(turn_id.to_string());
                RouteOutcome::Dropped
            }
            Err(StoreEndError::Other(e)) => {
                tracing::warn!(error = ?e, instance_id = instance, turn_id, "storing a channel end failed; using the in-memory path");
                // No row is known to exist, but one may (the error can follow the commit): the drain then sends it too, so the adapter can
                // see this End twice, live now and from the row. That is the at-least-once of a failed store.
                self.route_end_in_memory(instance, end, parts.target)
            }
        }
    }

    /// The fenced `turn::end` and the End row in ONE transaction: both commit or neither does. A conversation-less End rolls both back
    /// (the row ends through the turn's own fallback), as single mode does.
    async fn enqueue_staged_end(
        &self,
        active: &Arc<ActiveOutbound>,
        out: &Outgoing<'_>,
        fence: kubeclaw_store::fence::Fence,
        reason: kubeclaw_store::turn::EndReason,
    ) -> Result<Enqueued, StoreEndError> {
        let mut tx = self.fenced_end_tx(&active.pool, &fence, reason).await?;
        let stored = active
            .enqueue_in(&mut tx, out)
            .await
            .map_err(StoreEndError::Other)?;
        if matches!(stored, Enqueued::Stored { .. } | Enqueued::Existing) {
            tx.commit()
                .await
                .map_err(|e| StoreEndError::Other(e.into()))?;
        }
        Ok(stored)
    }
}

impl RegistryOutboundSink {
    /// The declared features of the session `turn_id`'s frames are sent to, wherever it is (the effective target: the session the turn arrived
    /// on while its replica is alive, else the instance's current session).
    pub(super) async fn turn_features_active(
        &self,
        active: &Arc<ActiveOutbound>,
        turn_id: &str,
        instance: &str,
    ) -> Option<Features> {
        let origin = active.origin_of(self.target_of(turn_id));
        active.target_features(instance, origin).await
    }

    /// Active `approvals_enabled_for`: the declared `approvals` of the effective target session of the turn's frames, wherever it is: the
    /// session the turn arrived on while its replica is alive, else the instance's current session (fix wave A of R9: the drain sends a
    /// turn's frames to its origin session). An unbound turn or no alive session fails closed.
    pub(super) async fn approvals_enabled_active(
        &self,
        active: &Arc<ActiveOutbound>,
        turn_id: &str,
    ) -> bool {
        let Some(instance) = self.instance_for(turn_id) else {
            return false;
        };
        self.turn_features_active(active, turn_id, &instance)
            .await
            .is_some_and(|f| f.approvals)
    }

    /// Active `send_approval_request`: stored only while a session of an alive replica exists, then drained. `Delivered` means the row is
    /// stored (plan decision 7), whoever sends it; every other answer is `Dropped` or `Deduped` and the gate withdraws the approval.
    pub(super) async fn approval_request_active(
        &self,
        active: &Arc<ActiveOutbound>,
        instance: &str,
        running_turn_id: &str,
        msg: ApprovalRequest,
    ) -> RouteOutcome {
        let conversation_ref = msg
            .approval
            .as_ref()
            .map(|a| a.conversation_ref.clone())
            .unwrap_or_default();
        let frame = msg.encode_to_vec();
        let out = Outgoing {
            instance,
            turn_id: running_turn_id,
            conversation_ref: &conversation_ref,
            kind: FrameKind::ApprovalRequest,
            frame: &frame,
            require_session: true,
            // Decided in the insert statement: a target session without the feature stores nothing, so the gate withdraws.
            require_approvals: true,
            origin: active.origin_of(self.target_of(running_turn_id)),
        };
        let stored = active.enqueue_in_own_tx(&out).await;
        let outcome = must_deliver_outcome(&stored);
        if let Err(e) = &stored {
            tracing::warn!(error = ?e, instance_id = instance, turn_id = running_turn_id, "storing an approval request failed");
        }
        if outcome == RouteOutcome::Delivered {
            active.drain(instance).await;
        }
        outcome
    }

    /// Active `send_approval_resolved` (owner only, plan decision 9): stored whether or not a session is alive; the drain drops it for a
    /// session that declared no approvals. The caller ignores the result.
    pub(super) async fn approval_resolved_active(
        &self,
        active: &Arc<ActiveOutbound>,
        instance: &str,
        running_turn_id: &str,
        msg: ApprovalResolved,
    ) {
        let frame = msg.encode_to_vec();
        let out = Outgoing {
            instance,
            turn_id: running_turn_id,
            conversation_ref: &msg.conversation_ref,
            kind: FrameKind::ApprovalResolved,
            frame: &frame,
            require_session: false,
            require_approvals: false,
            origin: active.origin_of(self.target_of(running_turn_id)),
        };
        match active.enqueue_in_own_tx(&out).await {
            Ok(Enqueued::Stored { .. }) => {
                active.drain(instance).await;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, turn_id = running_turn_id, "storing an approval resolution failed")
            }
        }
    }

    /// Active `send_redact`: stored (no session required), keyed by the message it redacts and addressed to `origin`, the session the
    /// message arrived on; the drain applies the `redaction` feature of the session that sends it. Redaction never gates storage, so only
    /// the row's fate is reported.
    pub(super) async fn redact_active(
        &self,
        active: &Arc<ActiveOutbound>,
        instance: &str,
        conversation_ref: &str,
        native_message_id: &str,
        origin: Option<Uuid>,
    ) -> RouteOutcome {
        let frame = Redact {
            conversation_ref: conversation_ref.to_string(),
            native_message_id: native_message_id.to_string(),
        };
        let key = format!("redact:{native_message_id}");
        let bytes = frame.encode_to_vec();
        let out = Outgoing {
            instance,
            turn_id: &key,
            conversation_ref,
            kind: FrameKind::Redact,
            frame: &bytes,
            require_session: false,
            require_approvals: false,
            origin,
        };
        let stored = active.enqueue_in_own_tx(&out).await;
        if let Ok(Enqueued::Stored { .. }) = stored {
            active.drain(instance).await;
        }
        if let Err(e) = &stored {
            tracing::warn!(error = ?e, instance_id = instance, "storing a redact failed");
        }
        must_deliver_outcome(&stored)
    }

    /// Active `send_ephemeral_reply`: the Start and the End of `fresh_turn_id` are two rows of one transaction (neither `redeliver`), stored
    /// only while a session of an alive replica exists. `Delivered` only when both are stored (plan decision 7); a pair that fails to store
    /// leaves nothing behind.
    pub(super) async fn ephemeral_reply_active(
        &self,
        active: &Arc<ActiveOutbound>,
        instance: &str,
        fresh_turn_id: &str,
        conversation_ref: &str,
        text: &str,
        origin: Option<Uuid>,
    ) -> RouteOutcome {
        let outcome = match self
            .store_ephemeral_pair(
                active,
                instance,
                fresh_turn_id,
                conversation_ref,
                text,
                origin,
            )
            .await
        {
            Ok(stored) => must_deliver_outcome(&Ok(stored)),
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = instance, turn_id = fresh_turn_id, "storing an ephemeral reply failed");
                RouteOutcome::Dropped
            }
        };
        if outcome == RouteOutcome::Delivered {
            active.drain(instance).await;
        }
        outcome
    }

    /// The pair in one transaction: the End's answer when both stored (committed), else the first answer that was not `Stored` (rolled back).
    async fn store_ephemeral_pair(
        &self,
        active: &Arc<ActiveOutbound>,
        instance: &str,
        fresh_turn_id: &str,
        conversation_ref: &str,
        text: &str,
        origin: Option<Uuid>,
    ) -> anyhow::Result<Enqueued> {
        let start = OutboundStart {
            turn_id: fresh_turn_id.to_string(),
            conversation_ref: conversation_ref.to_string(),
            origin: OutboundOrigin::OriginReply as i32,
            ..Default::default()
        }
        .encode_to_vec();
        let end = OutboundEnd {
            turn_id: fresh_turn_id.to_string(),
            text: text.to_string(),
            conversation_ref: conversation_ref.to_string(),
            ..Default::default()
        }
        .encode_to_vec();
        let row = |kind, frame| Outgoing {
            instance,
            turn_id: fresh_turn_id,
            conversation_ref,
            kind,
            frame,
            require_session: true,
            require_approvals: false,
            origin,
        };
        let mut tx = active.pool.begin().await?;
        let first = active
            .enqueue_with(&mut tx, &row(FrameKind::Start, &start), false)
            .await?;
        if !matches!(first, Enqueued::Stored { .. }) {
            return Ok(first);
        }
        let second = active
            .enqueue_with(&mut tx, &row(FrameKind::End, &end), false)
            .await?;
        if matches!(second, Enqueued::Stored { .. }) {
            tx.commit().await?;
        }
        Ok(second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_proto::channel::{
        OutboundChunk, Presence, Registered, ThinkingDelta, ToolActivityEvent,
    };

    #[test]
    fn frame_classes_match_the_spec_list() {
        use CoordinatorPayload as P;
        let must = [
            P::OutboundStart(Default::default()),
            P::OutboundEnd(Default::default()),
            P::ApprovalRequest(Default::default()),
            P::ApprovalResolved(Default::default()),
            P::Redact(Default::default()),
        ];
        for p in &must {
            assert_eq!(class_of_payload(p), FrameClass::MustDeliver, "{p:?}");
        }
        let best = [
            P::OutboundChunk(OutboundChunk::default()),
            P::ThinkingDelta(ThinkingDelta::default()),
            P::Presence(Presence::default()),
            P::ToolActivityEvent(ToolActivityEvent::default()),
            P::Registered(Registered::default()),
        ];
        for p in &best {
            assert_eq!(class_of_payload(p), FrameClass::BestEffort, "{p:?}");
        }
    }

    #[test]
    fn the_stream_state_is_pending_until_a_drain_of_this_replica_sends_the_start() {
        let streams = StreamStates::default();
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        // A Start of a turn nobody registered (another replica's turn) never creates a state.
        streams.started("t", SessionId(1));
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        streams.begin("t");
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        streams.started("t", SessionId(4));
        assert_eq!(streams.target("t"), StreamTarget::Route(Some(SessionId(4))));
        streams.begin("t");
        assert_eq!(streams.target("t"), StreamTarget::Route(Some(SessionId(4))));
        streams.release("t");
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        let watch = streams.watch_end("t");
        streams.end_sent("t");
        assert!(watch.finish());
        assert!(!streams.unwatch_end("t"));
    }

    #[test]
    fn an_end_watch_that_is_dropped_leaves_no_entry() {
        let streams = StreamStates::default();
        {
            let _aborted = streams.watch_end("t");
            assert_eq!(streams.ends.lock().unwrap().len(), 1);
        }
        assert!(streams.ends.lock().unwrap().is_empty(), "no leaked entry");
        let finished = streams.watch_end("u");
        assert!(!finished.finish(), "no End was sent meanwhile");
        assert!(streams.ends.lock().unwrap().is_empty());
    }
}
