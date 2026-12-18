use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{
    coordinator_msg::Payload as CoordinatorPayload, ApprovalRequest, ApprovalResolved, CoordinatorMsg, Features,
    OutboundChunk,
    OutboundEnd, OutboundStart, Presence, Redact, ThinkingDelta, ToolActivityEvent,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tonic::Status;

type Reply = Result<CoordinatorMsg, Status>;

/// Bound on how many undelivered (turn_id, message) pairs a disconnected
/// instance accumulates before the oldest is dropped. Unbounded buffering
/// for a channel that never reconnects would leak memory forever; this caps
/// it. Not sized from measurement -- raise it if a real workload needs more
/// in-flight turns than this per disconnected instance.
pub const MAX_PENDING_PER_INSTANCE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteOutcome {
    /// Sent immediately on a live connection.
    Delivered,
    /// No live connection right now; queued for the next `attach`.
    Buffered,
    /// This turn_id was already delivered or is already queued; this call
    /// was a no-op (architecture spec §7.2: redelivery is deduplicated by
    /// turn_id).
    Deduped,
    /// No instance has ever registered under this id.
    UnknownInstance,
    /// `route_chunk` only: no live connection, so the chunk was dropped per
    /// architecture spec §6.1 -- a stalled stream's chunks are dropped past
    /// the buffer, never queued; only `OutboundEnd` carries the complete
    /// text back on reconnect.
    Dropped,
}

/// Dedup/buffer key: `turn_id` alone is not enough, because `OutboundStart`
/// and `OutboundEnd` for the *same* turn are two distinct messages, not a
/// redelivery of each other. Keying on `(turn_id, kind)` instead (Task 10
/// fix) is what stops a delivered `OutboundStart` from making the turn's
/// own later `OutboundEnd` look like a duplicate and get silently dropped
/// -- a bug nothing caught before Task 10 because no earlier test ever
/// routed both message kinds for one turn through a live `ConnectionRegistry`
/// in the same test.
type MsgKey = (String, &'static str);

const START_KIND: &str = "start";
const END_KIND: &str = "end";

/// The redelivery observer's type -- factored out purely so
/// `ConnectionRegistry`'s own field declaration doesn't trip clippy's
/// `type_complexity` lint.
type RedeliveredHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Observer fired (under the registry lock, so it must only spawn) when a session that declared `Features.acks` becomes
/// the instance's routing target by `attach_session` or by promotion: the stored ends are redelivered to it (#155).
type AcksSessionHook = Arc<dyn Fn(&str, SessionId) + Send + Sync>;

/// What `redeliver_stored_end` / `resend_stored_end` did with one stored end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredSend {
    /// Written to a live `acks` session's channel.
    Sent,
    /// `(turn_id, "end")` was already delivered by this process; nothing was sent (redelivery only).
    Deduped,
    /// The target's channel is full: stop and let the resend worker continue later.
    Full,
    /// No live `acks` session to send to (none attached, or the named one is gone / did not declare `acks`).
    NoAcksSession,
    /// No state for this instance in this process.
    UnknownInstance,
}

/// One reserved slot in a session's channel ([`ConnectionRegistry::reserve_current`]): the session, the features it declared and the permit.
pub struct Reserved {
    pub session: SessionId,
    pub features: Features,
    pub permit: mpsc::OwnedPermit<Reply>,
}

/// Identifies one live `Session` stream of an instance, so a reply can be pinned to the session its message came from (#54).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(pub u64);

/// One live `Session` stream's own routing handles (spec §8.1). Routing goes
/// to the CURRENT session (`InstanceState.sender`, a copy of one of these);
/// the rest are kept so one of them can be PROMOTED when the current one ends.
struct LiveSession {
    id: SessionId,
    token: Arc<CancellationToken>,
    /// The credential hash this session proved at `attach`.
    hash: String,
    sender: mpsc::Sender<Reply>,
    features: Features,
}

/// A buffered frame. `target` is the session it was pinned to (None: the current session); a pinned frame whose session is
/// gone drains to the current session.
struct Pending {
    key: MsgKey,
    msg: CoordinatorMsg,
    target: Option<SessionId>,
}

struct InstanceState {
    sender: Option<mpsc::Sender<Reply>>,
    /// (W2, review follow-up) The current live session's own cancellation
    /// token, set fresh by every `attach`. The session's read loop selects
    /// on this and exits once it is cancelled -- this is the mechanism, not
    /// the identity used to decide WHETHER to cancel; see the per-session
    /// verified hashes in `sessions` and `revoke` below for that (fix round
    /// 1: token identity alone was provably unsafe against a
    /// verify-then-attach race -- see `revoke`'s doc comment).
    cancel: Option<Arc<CancellationToken>>,
    /// EVERY live session for this instance, oldest first -- not just the
    /// latest. `attach` never cancels its predecessor (two replicas of one
    /// adapter must not kick each other), so a superseded session stays live
    /// and keeps handling inbound frames; a revoke (instance delete /
    /// credential rotation) must therefore reach all of them, not only the
    /// current slot. Each carries its own sender/features so routing can fall
    /// back to one of them (G8): when the current session ends, the most
    /// recently attached surviving session is promoted. Revoked sessions are
    /// removed from this list before any promotion, so they are never
    /// candidates.
    sessions: Vec<LiveSession>,
    features: Features,
    pending: VecDeque<Pending>,
    delivered: HashSet<MsgKey>,
    /// #155: stored ends already sent, keyed by `(turn_id, session)`, so a NEW session gets an end that an earlier,
    /// now-gone session was sent but never acked.
    stored_sent: HashSet<(String, SessionId)>,
}

impl InstanceState {
    /// The sender of `target` when that session is live (open and not cancelled); `None` otherwise.
    fn live_sender(&self, target: Option<SessionId>) -> Option<mpsc::Sender<Reply>> {
        let t = target?;
        self.live_session(t).map(|s| s.sender.clone())
    }

    /// `target`'s session when it is live (open and not cancelled).
    fn live_session(&self, t: SessionId) -> Option<&LiveSession> {
        self.sessions
            .iter()
            .find(|s| s.id == t && !s.sender.is_closed() && !s.token.is_cancelled())
    }

    fn new(features: Features) -> Self {
        InstanceState {
            sender: None,
            cancel: None,
            sessions: Vec::new(),
            features,
            pending: VecDeque::new(),
            delivered: HashSet::new(),
            stored_sent: HashSet::new(),
        }
    }
}

/// Live channel connections, keyed by `instance_id`. One `Session` gRPC
/// call attaches here once its `Register` frame arrives; routing
/// `OutboundStart`/`OutboundChunk`/`OutboundEnd` back to the right adapter
/// is entirely through this map, never by holding a stream reference
/// anywhere else -- this is what lets fire-time schedule delivery (a later
/// task) reach a channel it did not itself accept the connection for.
pub struct ConnectionRegistry {
    instances: Mutex<HashMap<String, InstanceState>>,
    /// Fix A (final review round): fired from `attach`'s drain loop when it
    /// successfully redelivers a buffered *terminal* (`OutboundEnd`)
    /// message on reconnect -- never on the immediate-delivery path, which
    /// `fire_one`'s own `RouteOutcome::Delivered` check already handles.
    /// `attach` is a plain, synchronous, lock-holding call, so the hook
    /// itself must return immediately (e.g. by `tokio::spawn`ing whatever
    /// async DB work it needs) rather than doing that work inline. `None`
    /// by default -- a registry with nothing wired in (every test in this
    /// module) just skips the call.
    on_redelivered: Mutex<Option<RedeliveredHook>>,
    /// #155: per-instance copy of `channel_instance.acks` (loaded at startup, updated on every `Register`), so the end
    /// path never queries the database to decide whether to store. Never held together with `instances`.
    acks_flags: Mutex<HashMap<String, bool>>,
    on_acks_session: Mutex<Option<AcksSessionHook>>,
    next_session: std::sync::atomic::AtomicU64,
    /// Active mode only (HA R9): the replica's session presence; never set in single mode.
    presence: std::sync::OnceLock<Arc<super::presence::SessionPresence>>,
}

impl Default for ConnectionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionRegistry {
    pub fn new() -> Self {
        ConnectionRegistry {
            instances: Mutex::new(HashMap::new()),
            on_redelivered: Mutex::new(None),
            acks_flags: Mutex::new(HashMap::new()),
            on_acks_session: Mutex::new(None),
            next_session: std::sync::atomic::AtomicU64::new(1),
            presence: std::sync::OnceLock::new(),
        }
    }

    /// Installs the session presence (active mode, once at wiring); a second call is ignored.
    pub fn set_presence(&self, presence: Arc<super::presence::SessionPresence>) {
        let _ = self.presence.set(presence);
    }

    /// The session presence, `None` in single mode.
    pub fn presence(&self) -> Option<&Arc<super::presence::SessionPresence>> {
        self.presence.get()
    }

    /// Ends one local session whose own presence row is gone (and only that one): cancels its token, removes it, and when it was the
    /// routing target promotes the newest survivor, draining as a revoke does. `true` iff the session was tracked.
    pub fn close_session(&self, instance_id: &str, session: SessionId, reason: &str) -> bool {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return false;
        };
        if !self.cancel_sessions(instance_id, state, |s| s.id == session) {
            return false;
        }
        tracing::info!(instance_id, reason, "closing a live channel session");
        true
    }

    /// Closes every local session whose instance is not in `busy` (the drain, HA-D22): each session's presence row is removed before its
    /// stream is closed, so peers stop routing to it first. Returns how many were closed. Touches no database pool connection beyond the
    /// row deletes, which share one [`crate::replica::HEARTBEAT_BOUND`] (see [`Self::close_sessions_except_by`]).
    pub async fn close_sessions_except(&self, busy: &std::collections::HashSet<String>, reason: &str) -> usize {
        let rows_by = tokio::time::Instant::now() + crate::replica::HEARTBEAT_BOUND;
        self.close_sessions_except_by(busy, reason, rows_by).await
    }

    /// [`Self::close_sessions_except`] with the row deletes bounded by `rows_by` (HA R11 fix wave I3): a delete still running then is
    /// abandoned and the stream closed anyway; the local mapping is already gone, and the session watch removes the ghost row.
    pub async fn close_sessions_except_by(
        &self,
        busy: &std::collections::HashSet<String>,
        reason: &str,
        rows_by: tokio::time::Instant,
    ) -> usize {
        let targets: Vec<(String, SessionId)> = {
            let instances = self.instances.lock().unwrap();
            instances
                .iter()
                .filter(|(id, _)| !busy.contains(*id))
                .flat_map(|(id, st)| st.sessions.iter().map(|s| (id.clone(), s.id)))
                .collect()
        };
        let mut closed = 0;
        for (instance, session) in targets {
            if let Some(p) = self.presence() {
                if tokio::time::timeout_at(rows_by, p.unregister_now(session))
                    .await
                    .is_err()
                {
                    tracing::warn!(instance_id = %instance, ?session, "removing a closing session's row timed out; the session watch removes the ghost row");
                }
            }
            if self.close_session(&instance, session, reason) {
                closed += 1;
            }
        }
        closed
    }

    /// The local routing target's id, `None` when no session is attached.
    pub fn current_session_id(&self, instance_id: &str) -> Option<SessionId> {
        let instances = self.instances.lock().unwrap();
        let state = instances.get(instance_id)?;
        let cur = state.cancel.as_ref()?;
        state
            .sessions
            .iter()
            .find(|s| Arc::ptr_eq(&s.token, cur))
            .map(|s| s.id)
    }

    /// Every live session of the instance, oldest first.
    pub fn session_ids(&self, instance_id: &str) -> Vec<SessionId> {
        let instances = self.instances.lock().unwrap();
        instances
            .get(instance_id)
            .map(|s| s.sessions.iter().map(|x| x.id).collect())
            .unwrap_or_default()
    }

    /// The features one live session declared.
    pub fn session_features(&self, instance_id: &str, session: SessionId) -> Option<Features> {
        let instances = self.instances.lock().unwrap();
        instances
            .get(instance_id)?
            .sessions
            .iter()
            .find(|s| s.id == session)
            .map(|s| s.features)
    }

    /// Fires the `on_redelivered` hook for `turn_id` (clears the schedule's `pending_delivery` that names it). The outbox drain calls it for
    /// an End row it sent, as the in-memory buffer did for a redelivered End.
    pub fn fire_redelivered(&self, turn_id: &str) {
        if let Some(hook) = self.on_redelivered.lock().unwrap().as_ref() {
            hook(turn_id);
        }
    }

    /// Reserves one slot in the routing target's channel without blocking (HA R9 outbox drain): the permit sends one frame to exactly
    /// that session, so a caller can claim a row between the reservation and the send. `None` when no session is attached, the target's
    /// channel is full or closed, or its token is cancelled.
    pub fn reserve_current(&self, instance_id: &str) -> Option<Reserved> {
        let instances = self.instances.lock().unwrap();
        let state = instances.get(instance_id)?;
        let cur = state.cancel.as_ref()?;
        let s = state.sessions.iter().find(|s| Arc::ptr_eq(&s.token, cur))?;
        Self::reserve_live(s)
    }

    /// [`Self::reserve_current`] for one named live session of the instance, whichever one routing would pick: the outbox drain sends a
    /// stored frame on the session the table says it belongs to (its origin session, else the table's current one), and this process's
    /// routing pointer (the most recent local attach) can differ from that. `None` when the session is not attached, its channel is full
    /// or closed, or its token is cancelled.
    pub fn reserve_session(&self, instance_id: &str, session: SessionId) -> Option<Reserved> {
        let instances = self.instances.lock().unwrap();
        let s = instances
            .get(instance_id)?
            .sessions
            .iter()
            .find(|s| s.id == session)?;
        Self::reserve_live(s)
    }

    fn reserve_live(s: &LiveSession) -> Option<Reserved> {
        if s.token.is_cancelled() {
            return None;
        }
        let permit = s.sender.clone().try_reserve_owned().ok()?;
        Some(Reserved {
            session: s.id,
            features: s.features,
            permit,
        })
    }

    /// Registers the observer `attach` calls on every successful
    /// redelivery of a buffered `OutboundEnd`. Wired once, at process
    /// startup (`kubeclaw-coordinator`'s `run_server`), to clear
    /// `pending_delivery` for whichever schedule's `last_turn_id` names the
    /// redelivered turn -- see `kubeclaw_store::schedule::
    /// clear_pending_delivery_by_last_turn_id`. A later call replaces
    /// rather than combines with an earlier one; production wires exactly
    /// one.
    pub fn set_on_redelivered(&self, hook: RedeliveredHook) {
        *self.on_redelivered.lock().unwrap() = Some(hook);
    }

    /// Registers the observer fired when an `acks` session becomes an instance's routing target (attach or promotion).
    /// It runs under the registry lock and must return immediately (spawn the database work).
    pub fn set_on_acks_session(&self, hook: AcksSessionHook) {
        *self.on_acks_session.lock().unwrap() = Some(hook);
    }

    fn notify_acks_session(&self, instance_id: &str, session: SessionId) {
        if let Some(hook) = self.on_acks_session.lock().unwrap().as_ref() {
            hook(instance_id, session);
        }
    }

    /// Loads the persisted `acks` flags (startup). Replaces nothing a `Register` already set.
    pub fn load_acks_flags(&self, flags: impl IntoIterator<Item = (String, bool)>) {
        let mut cache = self.acks_flags.lock().unwrap();
        for (instance, acks) in flags {
            cache.entry(instance).or_insert(acks);
        }
    }

    /// Replaces the cached flags wholesale with `flags` (the generation poller: another replica's `set_acks` or a deleted instance),
    /// EXCEPT an instance with a live session that declared `Features.acks` in this process: its value was set by the `Register` just
    /// handled and the stored row may not have caught up yet.
    pub fn replace_acks_flags(&self, flags: impl IntoIterator<Item = (String, bool)>) {
        let held: HashSet<String> = self.acks_session_instances().into_iter().collect();
        let mut cache = self.acks_flags.lock().unwrap();
        let kept: Vec<(String, bool)> = cache.iter().filter(|(k, _)| held.contains(*k)).map(|(k, v)| (k.clone(), *v)).collect();
        *cache = flags.into_iter().filter(|(k, _)| !held.contains(k)).collect();
        cache.extend(kept);
    }

    /// Records the `acks` value a `Register` declared (latest wins); returns the previous cached value.
    pub fn set_instance_acks(&self, instance_id: &str, acks: bool) -> Option<bool> {
        self.acks_flags
            .lock()
            .unwrap()
            .insert(instance_id.to_string(), acks)
    }

    /// Whether the instance's ends are stored (the cached `channel_instance.acks`).
    pub fn instance_acks(&self, instance_id: &str) -> bool {
        self.acks_flags
            .lock()
            .unwrap()
            .get(instance_id)
            .copied()
            .unwrap_or(false)
    }

    /// Whether the instance has at least one live session that declared `Features.acks`.
    pub fn has_acks_session(&self, instance_id: &str) -> bool {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .is_some_and(|s| Self::acks_dest(s, None, "").is_some())
    }

    /// Instances that currently have a live `acks` session.
    pub fn acks_session_instances(&self) -> Vec<String> {
        self.instances
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, s)| Self::acks_dest(s, None, "").is_some())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Whether session `session` of `instance_id` declared `Features.acks` (false for an unknown or ended session).
    pub fn session_declared_acks(&self, instance_id: &str, session: SessionId) -> bool {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .is_some_and(|s| {
                s.sessions
                    .iter()
                    .any(|l| l.id == session && l.features.acks)
            })
    }

    /// Whether session `session` of `instance_id` declared `Features.roster` (false for an unknown or ended session).
    pub fn session_declared_roster(&self, instance_id: &str, session: SessionId) -> bool {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .is_some_and(|s| {
                s.sessions
                    .iter()
                    .any(|l| l.id == session && l.features.roster)
            })
    }

    /// The live `acks` session a stored end goes to: `session` when named (it must be live and have declared `acks`),
    /// else (the resend) the most recently attached one that already holds a sent-mark for `turn_id`, so a resend
    /// goes back to the session the end was first sent to (#54), else the most recently attached. Callers choose:
    /// the live send prefers the originating session, redelivery names the attaching session.
    fn acks_dest<'a>(
        state: &'a InstanceState,
        session: Option<SessionId>,
        turn_id: &str,
    ) -> Option<&'a LiveSession> {
        let live = |s: &&LiveSession| !s.sender.is_closed() && !s.token.is_cancelled();
        match session {
            Some(id) => state
                .sessions
                .iter()
                .find(|s| s.id == id)
                .filter(live)
                .filter(|s| s.features.acks),
            None => {
                let mut acking = state.sessions.iter().rev().filter(live).filter(|s| s.features.acks);
                let mut first = None;
                for s in acking.by_ref() {
                    if state.stored_sent.contains(&(turn_id.to_string(), s.id)) {
                        return Some(s);
                    }
                    first.get_or_insert(s);
                }
                first
            }
        }
    }

    fn send_stored(
        &self,
        instance_id: &str,
        end: OutboundEnd,
        session: Option<SessionId>,
        bypass_delivered: bool,
        fire_redelivered: bool,
        defer_to_holder: bool,
    ) -> StoredSend {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return StoredSend::UnknownInstance;
        };
        let Some(dest) = Self::acks_dest(state, session, &end.turn_id) else {
            return StoredSend::NoAcksSession;
        };
        let (dest_id, sender, features) = (dest.id, dest.sender.clone(), dest.features);
        let key = (end.turn_id.clone(), dest_id);
        // Another live acks session already holds this end: it is that session's to ack and the resend worker resends
        // there, so a newly attached session is not sent a second copy.
        if defer_to_holder {
            let live = |s: &&LiveSession| !s.sender.is_closed() && !s.token.is_cancelled();
            let held = state.sessions.iter().filter(live).any(|s| {
                s.id != dest_id
                    && s.features.acks
                    && state.stored_sent.contains(&(end.turn_id.clone(), s.id))
            });
            if held {
                return StoredSend::Deduped;
            }
        }
        if !bypass_delivered && state.stored_sent.contains(&key) {
            return StoredSend::Deduped;
        }
        // The stored end keeps its rich content; the destination's declared features gate it here, at send time.
        let end = super::sink::apply_features(end, &features);
        let msg = CoordinatorMsg {
            payload: Some(CoordinatorPayload::OutboundEnd(end)),
        };
        match sender.try_send(Ok(msg)) {
            Ok(()) => {
                let turn_id = key.0.clone();
                state.stored_sent.insert(key);
                if fire_redelivered {
                    if let Some(hook) = self.on_redelivered.lock().unwrap().as_ref() {
                        hook(&turn_id);
                    }
                }
                StoredSend::Sent
            }
            Err(mpsc::error::TrySendError::Full(_)) => StoredSend::Full,
            Err(_) => StoredSend::NoAcksSession,
        }
    }

    /// Forgets the per-process sent-marks of `turn_id` once its stored row is acked, failed or expired, so `stored_sent`
    /// does not grow for the life of the process.
    pub fn forget_stored_sends(&self, instance_id: &str, turn_id: &str) {
        if let Some(state) = self.instances.lock().unwrap().get_mut(instance_id) {
            state.stored_sent.retain(|(t, _)| t != turn_id);
        }
    }

    /// Number of stored-send marks held for `instance_id` (tests).
    pub fn stored_sent_len(&self, instance_id: &str) -> usize {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .map_or(0, |s| s.stored_sent.len())
    }

    /// Live send of an end that is already stored (#155): to the originating session `target` when it is live and
    /// declared `acks` (#54), else to the most recent live `acks` session; deduplicated by `(turn_id, session)`.
    /// `Buffered` means "stored, nothing sent now": the attach/promote redelivery or the resend worker will send it.
    /// Never touches the in-memory `pending` queue.
    pub fn route_stored_end(
        &self,
        instance_id: &str,
        end: OutboundEnd,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let pinned = target.filter(|id| {
            self.instances
                .lock()
                .unwrap()
                .get(instance_id)
                .is_some_and(|s| Self::acks_dest(s, Some(*id), "").is_some())
        });
        match self.send_stored(instance_id, end, pinned, false, false, false) {
            StoredSend::Sent => RouteOutcome::Delivered,
            StoredSend::Deduped => RouteOutcome::Deduped,
            StoredSend::Full | StoredSend::NoAcksSession | StoredSend::UnknownInstance => {
                RouteOutcome::Buffered
            }
        }
    }

    /// Redelivery of a stored end to `session` (the `acks` session that just attached or was promoted), deduplicated
    /// against ends this process already delivered, and `Deduped` while a DIFFERENT live `acks` session already holds
    /// the sent-mark for the turn (#54: it is that session's to ack and the resend worker resends there; once that
    /// session is gone `session` gets it). Fires `on_redelivered`, as a redelivered buffered end always has.
    pub fn redeliver_stored_end(
        &self,
        instance_id: &str,
        session: SessionId,
        end: OutboundEnd,
    ) -> StoredSend {
        self.send_stored(instance_id, end, Some(session), false, true, true)
    }

    /// Resend of a stored end, BYPASSING the `delivered` set (the adapter did not ack the earlier send): to the live
    /// `acks` session that already holds a sent-mark for the turn (the most recent such; #54, so a resend tick before
    /// the ack never hands the reply to another session), else to the instance's most recent live `acks` session.
    /// Fires `on_redelivered`.
    pub fn resend_stored_end(&self, instance_id: &str, end: OutboundEnd) -> StoredSend {
        self.send_stored(instance_id, end, None, true, true, false)
    }

    /// Like `route_end_to` but never buffers: a durable-incapable end (no conversation to store it under) is delivered
    /// to a live session or `Dropped`.
    pub fn route_end_unbuffered_to(
        &self,
        instance_id: &str,
        msg: OutboundEnd,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        self.route(
            instance_id,
            (turn_id, END_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundEnd(msg)),
            },
            target,
            false,
        )
    }

    /// Drains `state.pending` into `sender`, in queue order, each delivered at
    /// most once. Shared by `attach` (a new session) and `promote` (G8). The
    /// redelivery hook fires only for a terminal `OutboundEnd`. A FULL channel
    /// stops the drain and leaves the rest queued, in order; the retry trigger
    /// is the next `route` call (which drains before sending anything new).
    fn drain_pending(&self, state: &mut InstanceState, sender: &mpsc::Sender<Reply>) {
        // Head-of-line blocking is per resolved destination: a Full (or closed) channel blocks only the frames that
        // resolve to it; frames for other sessions still go out. Frames for one destination never overtake each other.
        let mut blocked: Vec<mpsc::Sender<Reply>> = Vec::new();
        let mut kept = VecDeque::new();
        while let Some(Pending { key, msg, target }) = state.pending.pop_front() {
            // A pinned frame goes to its own session while that is live, else to the current one.
            let dest = state.live_sender(target).unwrap_or_else(|| sender.clone());
            if blocked.iter().any(|b| b.same_channel(&dest)) {
                kept.push_back(Pending { key, msg, target });
                continue;
            }
            // best-effort: try_send rather than an async send while holding
            // the lock, so this call never blocks every other instance's
            // routing. A full or closed channel keeps the message (and that
            // destination's later frames) queued, in order.
            match dest.try_send(Ok(msg)) {
                Ok(()) => {}
                // Full: keep the message and its order; the next `route` retries. Closed: this session's stream is
                // gone; keep it for the next live session (attach, promotion or route) rather than discarding it.
                Err(mpsc::error::TrySendError::Full(Ok(msg)))
                | Err(mpsc::error::TrySendError::Closed(Ok(msg))) => {
                    blocked.push(dest);
                    kept.push_back(Pending { key, msg, target });
                    continue;
                }
                // Unreachable: only `Ok(msg)` is ever sent here.
                Err(_) => {
                    blocked.push(dest);
                    continue;
                }
            }
            {
                // Fix A: this is *redelivery* of a message this instance
                // was already disconnected for -- the immediate-delivery
                // path in `route`/`route_end` never reaches this loop at
                // all. Only the terminal kind matters: `pending_delivery`
                // (the thing the hook clears) is keyed on a turn's
                // OutboundEnd, never its OutboundStart.
                let is_redelivered_end = key.1 == END_KIND;
                let turn_id = key.0.clone();
                state.delivered.insert(key);
                if is_redelivered_end {
                    if let Some(hook) = self.on_redelivered.lock().unwrap().as_ref() {
                        hook(&turn_id);
                    }
                }
            }
        }
        state.pending = kept;
    }

    /// Called ONLY when the current routing slot has just become empty
    /// (`cancel_sessions`, `disconnect`). Makes the most recently attached
    /// session STILL IN `state.sessions` -- i.e. one that survived the removal
    /// of every revoked session, which already happened -- the current one
    /// (sender, token, features) and flushes `pending` to it. A session whose
    /// sender is closed (its stream died; its own `disconnect` has not run) is
    /// skipped. Returns whether one was promoted; if not, routing buffers as
    /// before.
    fn promote(&self, instance_id: &str, state: &mut InstanceState) -> bool {
        // `is_cancelled()` is defence in depth: the `retain` in `cancel_sessions`
        // already removed revoked sessions, but a token cancelled by any other
        // route must never become the routing target either.
        // Window: a session revoked in the DB whose `cancel_sessions` has not
        // run yet can be promoted here; `cancel_sessions` then removes it and
        // re-promotes, so it is not routed to once the revoke lands.
        let Some(idx) = state
            .sessions
            .iter()
            .rposition(|s| !s.sender.is_closed() && !s.token.is_cancelled())
        else {
            state.cancel = None;
            return false;
        };
        let s = &state.sessions[idx];
        let (token, sender, features, id) = (s.token.clone(), s.sender.clone(), s.features, s.id);
        state.cancel = Some(token);
        state.sender = Some(sender.clone());
        state.features = features;
        self.drain_pending(state, &sender);
        if features.acks {
            self.notify_acks_session(instance_id, id);
        }
        tracing::info!(instance_id, "promoted live channel session");
        true
    }

    /// Called when a `Session` stream's first message (`Register`) arrives,
    /// AFTER `auth::verify_channel_credential` has already accepted
    /// `verified_hash` against this instance's stored credential.
    /// `verified_hash` must be exactly what verification compared --
    /// `kubeclaw_store::registry::hash_credential(presented)` -- so
    /// `revoke` below can later tell "this session proved the OLD
    /// credential" from "this session proved the NEW one" (W2 fix round 1:
    /// this is the whole fix for the race token-identity alone could not
    /// close). Records the declared `Features` and attaches the reply
    /// sender, draining any messages buffered while this instance was
    /// disconnected -- in queue order, each delivered at most once. Returns
    /// a fresh `CancellationToken` that this call's own session must select
    /// on for the rest of its life: it is what lets `revoke` force a live
    /// session to end -- e.g. after a credential rotation or instance
    /// delete -- rather than only ever stopping outbound routing while the
    /// inbound read loop keeps running forever on the old, now-invalid
    /// credential.
    pub fn attach(
        &self,
        instance_id: String,
        features: Features,
        sender: mpsc::Sender<Reply>,
        verified_hash: String,
    ) -> Arc<CancellationToken> {
        self.attach_session(instance_id, features, sender, verified_hash)
            .0
    }

    /// Creates the (empty, never attached) entry for `instance_id` when there is none, so a frame routed to it BEFORE its adapter's first
    /// attach in this process is buffered for that attach instead of being refused as `UnknownInstance`. Restart recovery needs it: the
    /// Ends of the previous process's turns are routed at startup, before any adapter has reconnected. An existing entry is untouched.
    pub fn ensure_instance(&self, instance_id: &str) {
        self.instances
            .lock()
            .unwrap()
            .entry(instance_id.to_string())
            .or_insert_with(|| InstanceState::new(Features::default()));
    }

    /// `attach`, also returning the new session's id so replies can be pinned to it.
    pub fn attach_session(
        &self,
        instance_id: String,
        features: Features,
        sender: mpsc::Sender<Reply>,
        verified_hash: String,
    ) -> (Arc<CancellationToken>, SessionId) {
        let id = SessionId(
            self.next_session
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        let instance_id_for_hook = instance_id.clone();
        let mut instances = self.instances.lock().unwrap();
        let state = instances
            .entry(instance_id)
            .or_insert_with(|| InstanceState::new(features));
        state.features = features;
        state.sender = Some(sender.clone());
        let token = Arc::new(CancellationToken::new());
        state.cancel = Some(token.clone());
        state.sessions.push(LiveSession {
            id,
            token: token.clone(),
            hash: verified_hash,
            sender: sender.clone(),
            features,
        });
        self.drain_pending(state, &sender);
        if features.acks {
            self.notify_acks_session(&instance_id_for_hook, id);
        }
        (token, id)
    }

    /// Ends the instance's live session -- cancels its token (which the
    /// session's own read loop selects on and exits from) and detaches the
    /// sender immediately, so no further routing reaches it while its task
    /// unwinds. Used after a credential rotation or instance delete
    /// commits, to force the connected adapter to reconnect and re-verify
    /// (W2, review follow-up) rather than keep working indefinitely on a
    /// credential that is no longer valid.
    ///
    /// `new_hash` is `Some(hash_credential(new_credential))` for a
    /// rotation, `None` for a delete (there is no "new credential" to
    /// compare against -- an instance delete always ends whatever is live).
    /// For a rotation: cancels the live session UNLESS its own
    /// `verified_hash` already equals `new_hash` -- i.e. it already
    /// reconnected with the freshly rotated credential, in which case this
    /// is a no-op and the session is left running.
    ///
    /// (W2 fix round 1, review follow-up) This used to key on token
    /// IDENTITY instead: the caller snapshotted the live token BEFORE its
    /// DB write and passed that snapshot back in here AFTER the write
    /// committed, on the theory that a session which had reconnected in
    /// between would carry a different (therefore non-matching) token.
    /// That reasoning had a hole: an adapter holding the OLD credential can
    /// call `verify_channel_credential` (reading the OLD, still-committed
    /// hash) an instant before the rotation commits, and complete `attach`
    /// an instant AFTER it commits -- squarely inside the caller's
    /// snapshot-to-revoke-call window. That `attach` mints a FRESH token,
    /// so the snapshot no longer matched it, and the old-credential session
    /// survived the rotation it was supposed to be killed by: the exact
    /// defect W2 exists to close, reopened. Keying on the CREDENTIAL HASH
    /// the session actually proved, not on which `attach` call produced it,
    /// closes that hole: that old-credential session's `verified_hash` is
    /// the OLD hash regardless of when its `attach` happened to land, so it
    /// is still cancelled here; a session that genuinely proved the NEW
    /// hash (a legitimate post-rotation reconnect) is still left alone; and
    /// a session attaching with the OLD credential AFTER this call runs
    /// cannot happen at all, because `verify_channel_credential` by then
    /// reads the committed new hash and rejects it outright.
    ///
    /// Returns `true` iff a session was actually revoked (for tests and
    /// audit-adjacent logging elsewhere to distinguish "revoked a live
    /// session" from "nothing to do -- already superseded or never
    /// connected").
    pub fn revoke(&self, instance_id: &str, new_hash: Option<&str>, reason: &str) -> bool {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return false;
        };
        // Every live session, not just the current slot: a superseded
        // session (rolling-update overlap, or a second connection with the
        // same credential) is still running and must not survive a delete or
        // a rotation that invalidated its credential.
        let revoked = self.cancel_sessions(instance_id, state, |s| match new_hash {
            None => true, // delete: always end whatever is live
            Some(h) => s.hash != h,
        });
        if !revoked {
            return false;
        }
        tracing::info!(instance_id, reason, "revoking live channel session");
        true
    }

    /// (W2 fix round 2, review follow-up) A session's own post-attach
    /// self-check (`channel::mod::handle_connection_body`, right after
    /// `attach`) calls this when `auth::verified_hash_still_current`
    /// reports its just-attached `hash` is already stale -- closing the
    /// ordering gap where that session's `attach` landed strictly AFTER
    /// the rotate/delete write that should have revoked it (and that
    /// write's own `revoke` call, finding nothing attached yet, cancelled
    /// nothing).
    ///
    /// Deliberately NOT the same comparison `revoke` above makes: `revoke`
    /// cancels a session whose hash DIFFERS from a freshly-written one
    /// (the rotate/delete caller knows what's now current and wants to end
    /// anything that ISN'T that). This cancels a session whose hash still
    /// EQUALS `hash` -- the caller here only knows its OWN hash is stale,
    /// not what (if anything) is now current, so it must only ever cancel
    /// itself, never a different, newer session that has since taken over
    /// the live slot (e.g. a fresh reconnect that raced this same check).
    ///
    /// Returns `true` iff at least one session holding that hash was
    /// cancelled; `false` means none was left (e.g. it already ended or was
    /// revoked), so there is nothing for this call to do.
    pub fn revoke_self(&self, instance_id: &str, hash: &str, reason: &str) -> bool {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return false;
        };
        // Cancels every session that proved exactly `hash` (and only those:
        // never a newer session holding a different, current hash).
        if !self.cancel_sessions(instance_id, state, |s| s.hash == hash) {
            return false;
        }
        tracing::info!(instance_id, reason, "revoking live channel session");
        true
    }

    /// Shared by `revoke` and `revoke_self`: cancels every tracked session
    /// whose verified hash satisfies `should_cancel` (each session's read
    /// loop selects on its token and ends with the same `Unauthenticated`
    /// error as ever) and drops it from the list. If the CURRENT session
    /// (the routing target) is among them, the sender and hash are detached
    /// immediately so no further routing reaches it, and (G8) the most
    /// recently attached SURVIVING session is promoted in its place -- only
    /// after every revoked session has been removed from the list, so a
    /// revoked session is never a promotion candidate (`revoke(None)` removes
    /// them all, so nothing is promoted). Returns whether any session was
    /// cancelled.
    fn cancel_sessions(
        &self,
        instance_id: &str,
        state: &mut InstanceState,
        should_cancel: impl Fn(&LiveSession) -> bool,
    ) -> bool {
        let mut any = false;
        let mut current_cancelled = false;
        state.sessions.retain(|s| {
            if !should_cancel(s) {
                return true;
            }
            s.token.cancel();
            any = true;
            if state
                .cancel
                .as_ref()
                .is_some_and(|cur| Arc::ptr_eq(cur, &s.token))
            {
                current_cancelled = true;
            }
            false
        });
        if current_cancelled {
            state.cancel = None;
            state.sender = None;
            // G8: ONLY after the revoked sessions are out of the list.
            self.promote(instance_id, state);
        }
        any
    }

    /// Called when a `Session` stream ends (client disconnect, transport
    /// error, or the coordinator closing it). Leaves the instance's
    /// `pending`/`delivered` history intact so a later `attach` can still
    /// redeliver and dedup correctly; only the now-dead sender is cleared.
    ///
    /// Session-aware: `session` is the token `attach` returned to the ENDING
    /// session, and the sender is cleared only if that session is still the
    /// attached one (`Arc::ptr_eq` on `state.cancel`). A newer session that
    /// attached while this one was still winding down (an adapter rolling
    /// update: the new pod attaches before the old pod's stream ends) owns
    /// the slot, and the old session ending must not erase its sender --
    /// that would buffer every later reply forever. The ending session's own
    /// entry is always dropped from the live-session list. `attach` itself
    /// does not cancel the superseded session (it just overwrites the
    /// slot), and a `revoke`d session has already had its slot taken, so in
    /// both cases the sender clearing is correctly a no-op.
    ///
    /// G8: when the current session ends while an older one is still live,
    /// routing falls back to the most recently attached surviving session
    /// (`promote`), which also receives any buffered replies; with no
    /// survivor, replies buffer until the next `attach`, then redeliver.
    /// Idempotent, so it is safe to call from a drop guard.
    pub fn disconnect(&self, instance_id: &str, session: &Arc<CancellationToken>) {
        if let Some(state) = self.instances.lock().unwrap().get_mut(instance_id) {
            state.sessions.retain(|s| !Arc::ptr_eq(&s.token, session));
            if state
                .cancel
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, session))
            {
                state.sender = None;
                self.promote(instance_id, state);
            }
        }
    }

    /// Number of live sessions tracked for `instance_id` (test/diagnostic).
    #[doc(hidden)]
    pub fn live_session_count(&self, instance_id: &str) -> usize {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .map_or(0, |s| s.sessions.len())
    }

    /// Whether `instance_id` has at least one live session now (a never-registered instance, or one whose
    /// sessions all ended, has none).
    pub fn has_session(&self, instance_id: &str) -> bool {
        self.live_session_count(instance_id) > 0
    }

    pub fn features(&self, instance_id: &str) -> Option<Features> {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .map(|s| s.features)
    }

    /// The declared features of EVERY live session of the instance (empty when none is live).
    pub fn all_features(&self, instance_id: &str) -> Vec<Features> {
        let instances = self.instances.lock().unwrap();
        instances.get(instance_id).map_or_else(Vec::new, |st| {
            st.sessions
                .iter()
                .filter(|s| !s.sender.is_closed() && !s.token.is_cancelled())
                .map(|s| s.features)
                .collect()
        })
    }

    /// The pinned session's declared features when it is live, else the instance's current features.
    pub fn features_for(&self, instance_id: &str, target: Option<SessionId>) -> Option<Features> {
        let instances = self.instances.lock().unwrap();
        let state = instances.get(instance_id)?;
        let pinned = target.and_then(|t| state.live_session(t).map(|s| s.features));
        Some(pinned.unwrap_or(state.features))
    }

    pub fn route_start(&self, instance_id: &str, msg: OutboundStart) -> RouteOutcome {
        self.route_start_to(instance_id, msg, None)
    }

    /// `route_start`, pinned to `target` while that session is live (`None`: the current session).
    pub fn route_start_to(
        &self,
        instance_id: &str,
        msg: OutboundStart,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        // #155: an `acks` instance never queues a Start in memory (its End is stored and carries the conversation_ref).
        let buffer = !self.instance_acks(instance_id);
        self.route(
            instance_id,
            (turn_id, START_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundStart(msg)),
            },
            target,
            buffer,
        )
    }

    /// `route_start_to` that never buffers (not even for a non-`acks` instance): live to a session or `Dropped`.
    pub fn route_start_unbuffered_to(
        &self,
        instance_id: &str,
        msg: OutboundStart,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        self.route(
            instance_id,
            (turn_id, START_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundStart(msg)),
            },
            target,
            false,
        )
    }

    pub fn route_end(&self, instance_id: &str, msg: OutboundEnd) -> RouteOutcome {
        self.route_end_to(instance_id, msg, None)
    }

    /// `route_end`, pinned to `target` while live; a gone session falls back to the current one.
    pub fn route_end_to(
        &self,
        instance_id: &str,
        msg: OutboundEnd,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        self.route(
            instance_id,
            (turn_id, END_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundEnd(msg)),
            },
            target,
            true,
        )
    }

    /// `OutboundChunk` is a streaming delta, not a redeliverable result:
    /// architecture spec §6.1 says a stalled stream's chunks are dropped
    /// past a bounded buffer and the complete text arrives in
    /// `OutboundEnd`. Buffering chunks for later redelivery would mean
    /// replaying a partial, stale rendering of a turn that has already
    /// moved on -- so this only ever sends best-effort on a live
    /// connection; there is no pending queue for chunks.
    pub fn route_chunk(&self, instance_id: &str, msg: OutboundChunk) -> RouteOutcome {
        self.route_chunk_to(instance_id, msg, None)
    }

    /// `route_chunk`, pinned: a chunk whose pinned session is gone is dropped, never redirected.
    pub fn route_chunk_to(
        &self,
        instance_id: &str,
        msg: OutboundChunk,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        match Self::live_dest(state, target, false) {
            Some(sender) => {
                let payload = CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundChunk(msg)),
                };
                if sender.try_send(Ok(payload)).is_ok() {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Dropped
                }
            }
            None => RouteOutcome::Dropped,
        }
    }

    /// Destination of a live-only frame: the pinned session when live; else the current session when unpinned or
    /// `fall_back`; else none (a pinned frame is never redirected, D40).
    fn live_dest(
        state: &InstanceState,
        target: Option<SessionId>,
        fall_back: bool,
    ) -> Option<mpsc::Sender<Reply>> {
        state.live_sender(target).or_else(|| {
            if target.is_none() || fall_back {
                state.sender.clone()
            } else {
                None
            }
        })
    }

    /// The shared live-only path (`Redact`, `Presence`): the current session's channel or `Dropped`, never buffered, never
    /// replayed, never blocking (`try_send`).
    fn route_live(
        &self,
        instance_id: &str,
        payload: CoordinatorPayload,
        target: Option<SessionId>,
        fall_back: bool,
    ) -> RouteOutcome {
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        match Self::live_dest(state, target, fall_back) {
            Some(sender) => {
                let msg = CoordinatorMsg {
                    payload: Some(payload),
                };
                if sender.try_send(Ok(msg)).is_ok() {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Dropped
                }
            }
            None => RouteOutcome::Dropped,
        }
    }

    /// `Redact` (spec 5.3) is best-effort and live-only, like a chunk: replaying a redaction after a reconnect would delete a
    /// message the user may have re-sent legitimately, and the storage it accompanies never depends on it. No pending queue.
    pub fn route_redact(&self, instance_id: &str, msg: Redact) -> RouteOutcome {
        self.route_redact_to(instance_id, msg, None)
    }

    /// `route_redact`, pinned to `target` while live; a gone session falls back to the current one.
    pub fn route_redact_to(
        &self,
        instance_id: &str,
        msg: Redact,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        self.route_live(instance_id, CoordinatorPayload::Redact(msg), target, true)
    }

    /// `Presence` (typing indicator): live-only, exactly like `route_redact` -- sent to the current session or dropped, never
    /// buffered, never replayed after a reconnect.
    pub fn route_presence(&self, instance_id: &str, msg: Presence) -> RouteOutcome {
        self.route_presence_to(instance_id, msg, None)
    }

    /// `route_presence`, pinned: dropped (never redirected) when the pinned session is gone.
    pub fn route_presence_to(
        &self,
        instance_id: &str,
        msg: Presence,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        self.route_live(instance_id, CoordinatorPayload::Presence(msg), target, false)
    }

    /// `ApprovalRequest` (spec 4.4): one frame, live only, never buffered or replayed. Sent only when the target session
    /// (else the instance) declared `Features.approvals`; otherwise `Dropped`. A gone pin falls back to the current session,
    /// like `route_start_unbuffered_to`.
    pub fn route_approval_request_to(
        &self,
        instance_id: &str,
        msg: ApprovalRequest,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        self.route_approval_frame(instance_id, CoordinatorPayload::ApprovalRequest(msg), target)
    }

    /// `ApprovalResolved` (spec 4.4): the same live-only routing and feature gate as `route_approval_request_to`.
    pub fn route_approval_resolved_to(
        &self,
        instance_id: &str,
        msg: ApprovalResolved,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        self.route_approval_frame(instance_id, CoordinatorPayload::ApprovalResolved(msg), target)
    }

    /// `ToolActivityEvent` (docs/specs/2026-11-27-v2-channel-output.md O10): live-only like `Presence` (a gone pin drops it, it is never
    /// redirected, buffered or replayed). One lock acquisition resolves the destination and re-checks THAT session's own declared
    /// `tool_activity` against `needs`, so an event is never delivered to a session that declared less (a session that re-declares lower
    /// mid-turn simply stops receiving the frames it no longer allows).
    pub fn route_tool_activity_to(&self, instance_id: &str, msg: ToolActivityEvent, needs: kubeclaw_store::ToolLevel, target: Option<SessionId>) -> RouteOutcome {
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        let dest = match target {
            Some(t) => state.live_session(t).map(|s| (s.sender.clone(), s.features.tool_activity)),
            None => state.sender.clone().map(|s| (s, state.features.tool_activity)),
        };
        match dest {
            Some((sender, level)) if needs > kubeclaw_store::ToolLevel::None && crate::channel::output::declared_tool(level) >= needs => {
                let msg = CoordinatorMsg { payload: Some(CoordinatorPayload::ToolActivityEvent(msg)) };
                if sender.try_send(Ok(msg)).is_ok() {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Dropped
                }
            }
            _ => RouteOutcome::Dropped,
        }
    }

    /// `ThinkingDelta` (docs/specs/2026-11-27-v2-thinking.md T7): routed exactly like `route_tool_activity_to` (live-only, a gone
    /// pin drops it, never buffered or replayed, non-blocking `try_send`), and the destination's OWN declared `thinking` is
    /// re-checked under the same lock, so a session that did not declare STREAM never receives one.
    pub fn route_thinking_to(&self, instance_id: &str, msg: ThinkingDelta, target: Option<SessionId>) -> RouteOutcome {
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        let dest = match target {
            Some(t) => state.live_session(t).map(|s| (s.sender.clone(), s.features.thinking)),
            None => state.sender.clone().map(|s| (s, state.features.thinking)),
        };
        match dest {
            Some((sender, level)) if crate::channel::output::declared_thinking(level) == kubeclaw_store::ThinkingLevel::Stream => {
                let msg = CoordinatorMsg { payload: Some(CoordinatorPayload::ThinkingDelta(msg)) };
                if sender.try_send(Ok(msg)).is_ok() {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Dropped
                }
            }
            _ => RouteOutcome::Dropped,
        }
    }

    /// One lock acquisition resolves the destination (the pinned session when live, else the current one) and checks THAT
    /// session's own declared `approvals`, so a pin that disconnects mid-route can never redirect the frame to a session
    /// that did not declare it.
    fn route_approval_frame(
        &self,
        instance_id: &str,
        payload: CoordinatorPayload,
        target: Option<SessionId>,
    ) -> RouteOutcome {
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        let dest = match target.and_then(|t| state.live_session(t)) {
            Some(s) => Some((s.sender.clone(), s.features.approvals)),
            None => state.sender.clone().map(|s| (s, state.features.approvals)),
        };
        match dest {
            Some((sender, true)) => {
                let msg = CoordinatorMsg {
                    payload: Some(payload),
                };
                if sender.try_send(Ok(msg)).is_ok() {
                    RouteOutcome::Delivered
                } else {
                    RouteOutcome::Dropped
                }
            }
            _ => RouteOutcome::Dropped,
        }
    }

    fn route(
        &self,
        instance_id: &str,
        key: MsgKey,
        msg: CoordinatorMsg,
        target: Option<SessionId>,
        buffer: bool,
    ) -> RouteOutcome {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        if state.delivered.contains(&key) || state.pending.iter().any(|p| p.key == key) {
            return RouteOutcome::Deduped;
        }
        // Retry any backlog first (a full channel earlier left it queued) so
        // a new message can never overtake queued ones.
        if let Some(sender) = state.live_sender(target).or_else(|| state.sender.clone()) {
            if !state.pending.is_empty() && !sender.is_closed() {
                // Frames whose own session is gone drain to the CURRENT session, not to this frame's pin.
                let current = state.sender.clone().unwrap_or_else(|| sender.clone());
                self.drain_pending(state, &current);
            }
            // It may go straight out only if no older buffered frame resolves to the same destination.
            // Defence in depth for ordering: unobservable today, because a surviving older frame implies the destination is Full.
            let current = state.sender.clone().unwrap_or_else(|| sender.clone());
            let older_for_dest = state.pending.iter().any(|p| {
                state
                    .live_sender(p.target)
                    .unwrap_or_else(|| current.clone())
                    .same_channel(&sender)
            });
            if !older_for_dest && sender.try_send(Ok(msg.clone())).is_ok() {
                state.delivered.insert(key);
                return RouteOutcome::Delivered;
            }
        }
        if !buffer {
            return RouteOutcome::Dropped;
        }
        if state.pending.len() >= MAX_PENDING_PER_INSTANCE {
            state.pending.pop_front();
        }
        state.pending.push_back(Pending { key, msg, target });
        RouteOutcome::Buffered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_proto::channel::{
        coordinator_msg::Payload as CoordinatorPayload, OutboundChunk, OutboundEnd, OutboundStart,
    };

    fn features() -> Features {
        Features {
            streaming: true,
            attachments: false,
            threads: false,
            reactions: false,
            max_message_bytes: 65_536,
            ..Default::default()
        }
    }

    fn end(turn_id: &str) -> OutboundEnd {
        OutboundEnd {
            turn_id: turn_id.to_string(),
            text: format!("reply for {turn_id}"),
            attachments: vec![],
            error: None,
            ..Default::default()
        }
    }

    #[test]
    fn an_end_flag_survives_when_its_start_was_evicted_from_the_buffer() {
        let registry = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(1);
        let token = registry.attach("chan-1".into(), features(), tx, "h".into());
        registry.disconnect("chan-1", &token);
        drop(rx);
        registry.route_start(
            "chan-1",
            OutboundStart {
                turn_id: "t-secret".into(),
                inbound_consumed_secret: true,
                ..Default::default()
            },
        );
        registry.route_end(
            "chan-1",
            OutboundEnd {
                turn_id: "t-secret".into(),
                inbound_consumed_secret: true,
                ..Default::default()
            },
        );
        for i in 0..MAX_PENDING_PER_INSTANCE - 1 {
            registry.route_start(
                "chan-1",
                OutboundStart {
                    turn_id: format!("filler-{i}"),
                    ..Default::default()
                },
            );
        }
        let (tx2, mut rx2) = mpsc::channel(MAX_PENDING_PER_INSTANCE + 8);
        registry.attach("chan-1".into(), features(), tx2, "h".into());
        let mut secret_start_seen = false;
        let mut end_flag = None;
        while let Ok(Ok(m)) = rx2.try_recv() {
            match m.payload {
                Some(CoordinatorPayload::OutboundStart(s)) if s.turn_id == "t-secret" => {
                    secret_start_seen = true
                }
                Some(CoordinatorPayload::OutboundEnd(e)) if e.turn_id == "t-secret" => {
                    end_flag = Some(e.inbound_consumed_secret)
                }
                _ => {}
            }
        }
        assert!(!secret_start_seen, "the Start was evicted (oldest first)");
        assert_eq!(end_flag, Some(true), "the End survived and still carries the flag");
    }

    #[test]
    fn routing_to_an_unknown_instance_is_reported_not_silently_dropped() {
        let registry = ConnectionRegistry::new();
        let outcome = registry.route_end("never-registered", end("t1"));
        assert_eq!(outcome, RouteOutcome::UnknownInstance);
    }

    #[test]
    fn delivers_to_a_live_connection() {
        let registry = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );

        let outcome = registry.route_end("chan-1", end("t1"));
        assert_eq!(outcome, RouteOutcome::Delivered);

        let msg = rx
            .try_recv()
            .expect("message must be delivered immediately");
        match msg.unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => assert_eq!(e.turn_id, "t1"),
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    #[test]
    fn a_start_then_an_end_for_the_same_turn_id_are_both_delivered_not_deduped() {
        // Regression test (Task 10): `route_start` and `route_end` used to
        // share one dedup key ("turn_id" alone), so a delivered
        // OutboundStart made the turn's own later OutboundEnd for the
        // identical turn_id look like a duplicate and get silently
        // swallowed -- every real turn calls both for one turn_id, so this
        // broke every turn that ever reached a live connection.
        let registry = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );

        let start_outcome = registry.route_start(
            "chan-1",
            OutboundStart {
                turn_id: "t1".to_string(),
                conversation_ref: "conv-1".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(start_outcome, RouteOutcome::Delivered);

        let end_outcome = registry.route_end("chan-1", end("t1"));
        assert_eq!(
            end_outcome,
            RouteOutcome::Delivered,
            "OutboundEnd must not be deduped against the OutboundStart for the same turn_id"
        );

        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::OutboundStart(s)) => assert_eq!(s.turn_id, "t1"),
            other => panic!("expected OutboundStart first, got {other:?}"),
        }
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => assert_eq!(e.turn_id, "t1"),
            other => panic!("expected OutboundEnd second, got {other:?}"),
        }
    }

    #[test]
    fn buffers_while_disconnected_and_redelivers_on_attach() {
        let registry = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(4);
        let token = registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1", &token);
        drop(rx); // the old stream is really gone

        let mut buffered = end("t1");
        buffered.conversation_ref = "conv-9".to_string();
        let outcome = registry.route_end("chan-1", buffered);
        assert_eq!(outcome, RouteOutcome::Buffered);

        // Reconnect: a fresh sender for the same instance_id.
        let (tx2, mut rx2) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx2,
            "test-hash".to_string(),
        );

        let msg = rx2
            .try_recv()
            .expect("the buffered OutboundEnd must be redelivered on reconnect");
        match msg.unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => {
                assert_eq!(e.turn_id, "t1");
                assert_eq!(e.conversation_ref, "conv-9", "a replayed End keeps its ref");
            }
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    #[test]
    fn redelivery_is_deduplicated_by_turn_id() {
        let registry = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(4);
        let token = registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1", &token);
        drop(rx);

        // The same turn's result routed twice while disconnected -- e.g. a
        // retried delivery attempt -- must be queued once, not twice.
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Deduped
        );

        let (tx2, mut rx2) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx2,
            "test-hash".to_string(),
        );

        assert!(
            rx2.try_recv().is_ok(),
            "the one buffered copy must still arrive"
        );
        assert!(
            rx2.try_recv().is_err(),
            "turn_id t1 must not be delivered twice"
        );
    }

    #[test]
    fn chunks_are_dropped_not_buffered_while_disconnected() {
        let registry = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(4);
        let token = registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1", &token);
        drop(rx);

        let outcome = registry.route_chunk(
            "chan-1",
            OutboundChunk {
                turn_id: "t1".to_string(),
                text_delta: "partial".to_string(),
            },
        );
        // architecture spec §6.1: a stalled stream's chunks are dropped past
        // the buffer, never queued for redelivery -- only OutboundEnd
        // carries the complete text back.
        assert_eq!(outcome, RouteOutcome::Dropped);

        let (tx2, mut rx2) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx2,
            "test-hash".to_string(),
        );
        assert!(
            rx2.try_recv().is_err(),
            "a dropped chunk must never resurface on reconnect"
        );
    }

    #[test]
    fn attach_records_declared_features() {
        let registry = ConnectionRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        assert_eq!(
            registry.features("chan-1").unwrap().max_message_bytes,
            65_536
        );
    }

    // -- W2 (review follow-up), fix round 1: hash-keyed `revoke` --

    #[test]
    fn revoke_cancels_a_session_verified_with_the_old_hash() {
        let registry = ConnectionRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        let token = registry.attach("chan-1".to_string(), features(), tx, "hash-a".to_string());
        assert!(!token.is_cancelled());

        assert!(
            registry.revoke("chan-1", Some("hash-b"), "test"),
            "a session verified with the OLD hash must be cancelled when the credential \
             rotates to a different (new) hash"
        );
        assert!(
            token.is_cancelled(),
            "the session's own token must observe the cancellation"
        );

        // Detached immediately: no further routing reaches the dead sender.
        assert_eq!(
            registry.route_end(
                "chan-1",
                OutboundEnd {
                    turn_id: "t1".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                    ..Default::default()
                },
            ),
            RouteOutcome::Buffered,
            "a revoked instance's sender must be cleared, not still live"
        );
    }

    /// The exact race fix round 1 closes: an adapter that verified against
    /// the OLD hash just before rotation's commit can `attach` just after
    /// it -- landing squarely inside the caller's write-then-revoke window
    /// -- but by the time it does, it has necessarily proven the NEW
    /// credential (verification always reads the just-committed row), so
    /// its OWN `verified_hash` is already the new one. Keying `revoke` on
    /// that hash, not on which `attach` call produced the live token, is
    /// what makes this session survive a revoke call that runs after it.
    #[test]
    fn revoke_leaves_a_session_already_verified_with_the_new_hash_alone() {
        let registry = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        let token = registry.attach("chan-1".to_string(), features(), tx, "hash-b".to_string());

        assert!(
            !registry.revoke("chan-1", Some("hash-b"), "test"),
            "revoke must be a no-op once the live session already proved the new hash"
        );
        assert!(
            !token.is_cancelled(),
            "a session that already reconnected with the new credential must survive"
        );

        // Still fully live and routable.
        assert_eq!(
            registry.route_end(
                "chan-1",
                OutboundEnd {
                    turn_id: "t1".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                    ..Default::default()
                },
            ),
            RouteOutcome::Delivered,
            "the session must still receive routed messages after the stale revoke"
        );
        assert!(rx.try_recv().is_ok());
    }

    #[test]
    fn revoke_with_no_new_hash_always_cancels() {
        // `new_hash: None` is the delete case -- there is no "new
        // credential" to compare against, so whatever is live must always
        // be ended, regardless of which hash it was verified with.
        let registry = ConnectionRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        let token = registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "whatever-hash".to_string(),
        );
        assert!(registry.revoke("chan-1", None, "test"));
        assert!(token.is_cancelled());
    }

    #[test]
    fn revoke_on_an_unknown_instance_is_a_noop() {
        let registry = ConnectionRegistry::new();
        assert!(!registry.revoke("never-registered", None, "test"));
        assert!(!registry.revoke("never-registered", Some("any-hash"), "test"));
    }

    // -- W2 fix round 2 (review follow-up): `revoke_self` --

    #[test]
    fn revoke_self_cancels_a_session_that_still_holds_the_given_hash() {
        let registry = ConnectionRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        let token = registry.attach("chan-1".to_string(), features(), tx, "hash-a".to_string());

        assert!(registry.revoke_self("chan-1", "hash-a", "test"));
        assert!(token.is_cancelled());
        assert_eq!(
            registry.route_end(
                "chan-1",
                OutboundEnd {
                    turn_id: "t1".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                    ..Default::default()
                },
            ),
            RouteOutcome::Buffered,
            "a self-revoked instance's sender must be cleared, not still live"
        );
    }

    /// The property `revoke_self` exists to preserve, distinct from
    /// `revoke`'s own race safety: a session's self-check only knows its
    /// OWN hash is stale, never what (if anything) has since taken over
    /// the live slot -- so it must cancel ONLY a session that still holds
    /// exactly that hash, never a different, newer session that raced
    /// ahead of it (e.g. a fresh, legitimate reconnect).
    #[test]
    fn revoke_self_does_not_cancel_a_different_newer_session() {
        let registry = ConnectionRegistry::new();
        let (tx1, _rx1) = mpsc::channel(4);
        let token1 = registry.attach("chan-1".to_string(), features(), tx1, "hash-a".to_string());

        let (tx2, mut rx2) = mpsc::channel(4);
        let token2 = registry.attach("chan-1".to_string(), features(), tx2, "hash-b".to_string());

        assert!(
            registry.revoke_self("chan-1", "hash-a", "test"),
            "the superseded session still holding hash-a is cancelled"
        );
        assert!(token1.is_cancelled());
        assert!(
            !token2.is_cancelled(),
            "the newer session must survive a stale self-check racing against it"
        );
        assert_eq!(
            registry.route_end(
                "chan-1",
                OutboundEnd {
                    turn_id: "t1".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                    ..Default::default()
                },
            ),
            RouteOutcome::Delivered,
            "the newer session must still receive routed messages"
        );
        assert!(rx2.try_recv().is_ok());
    }

    #[test]
    fn revoke_self_on_an_unknown_instance_is_a_noop() {
        let registry = ConnectionRegistry::new();
        assert!(!registry.revoke_self("never-registered", "any-hash", "test"));
    }

    fn attach_one(
        registry: &ConnectionRegistry,
    ) -> (Arc<CancellationToken>, mpsc::Receiver<Reply>) {
        let (tx, rx) = mpsc::channel(4);
        let token = registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        (token, rx)
    }

    /// Adapter rolling update: the new session (B) attaches while the old
    /// one (A) is still winding down; A ending must not detach B.
    #[test]
    fn an_older_sessions_disconnect_does_not_detach_the_newer_session() {
        let registry = ConnectionRegistry::new();
        let (a, _rx_a) = attach_one(&registry);
        let (b, mut rx_b) = attach_one(&registry);

        registry.disconnect("chan-1", &a);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(rx_b.try_recv().is_ok(), "B must receive the reply");

        // B's own end still detaches.
        registry.disconnect("chan-1", &b);
        assert_eq!(
            registry.route_end("chan-1", end("t2")),
            RouteOutcome::Buffered
        );
    }

    fn attach_hash(
        registry: &ConnectionRegistry,
        hash: &str,
    ) -> (Arc<CancellationToken>, mpsc::Receiver<Reply>) {
        let (tx, rx) = mpsc::channel(4);
        let token = registry.attach("chan-1".to_string(), features(), tx, hash.to_string());
        (token, rx)
    }

    /// Instance delete: a superseded session is still live and must be
    /// cancelled too, not only the current slot.
    #[test]
    fn revoke_none_cancels_every_live_session() {
        let registry = ConnectionRegistry::new();
        let (a, _ra) = attach_hash(&registry, "h");
        let (b, _rb) = attach_hash(&registry, "h");
        assert!(registry.revoke("chan-1", None, "test"));
        assert!(a.is_cancelled() && b.is_cancelled());
        assert!(!registry.revoke("chan-1", None, "test"), "nothing left");
    }

    /// Rotation: the old-credential session survives only if it is
    /// already on the new hash -- even when it is NOT the latest session.
    #[test]
    fn rotation_cancels_the_older_session_on_the_old_hash_but_not_the_newer_on_the_new() {
        let registry = ConnectionRegistry::new();
        let (a, _ra) = attach_hash(&registry, "old");
        let (b, mut rb) = attach_hash(&registry, "new");
        assert!(registry.revoke("chan-1", Some("new"), "test"));
        assert!(a.is_cancelled());
        assert!(!b.is_cancelled());
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(rb.try_recv().is_ok());
    }

    #[test]
    fn revoke_self_cancels_every_session_holding_that_hash_and_no_other() {
        let registry = ConnectionRegistry::new();
        let (a, _ra) = attach_hash(&registry, "stale");
        let (b, _rb) = attach_hash(&registry, "fresh");
        let (c, _rc) = attach_hash(&registry, "stale");
        assert!(registry.revoke_self("chan-1", "stale", "test"));
        assert!(a.is_cancelled() && c.is_cancelled());
        assert!(!b.is_cancelled());
    }

    /// disconnect removes only its own entry: after A disconnects, a
    /// delete still reaches B (and not A's already-removed token).
    #[test]
    fn disconnect_removes_only_its_own_session_entry() {
        let registry = ConnectionRegistry::new();
        let (a, _ra) = attach_hash(&registry, "h");
        let (b, _rb) = attach_hash(&registry, "h");
        registry.disconnect("chan-1", &a);
        assert!(registry.revoke("chan-1", None, "test"));
        assert!(b.is_cancelled());
        assert!(
            !a.is_cancelled(),
            "A removed itself; revoke must not touch it"
        );
    }

    /// Reverse order: the newer session ends first while the older is still
    /// live. G8: the older one is PROMOTED (risk 130 resolved), and a late
    /// disconnect of a stale token still cannot detach a newer session.
    #[test]
    fn disconnect_in_the_reverse_order_promotes_the_older_and_the_stale_token_stays_inert() {
        let registry = ConnectionRegistry::new();
        let (a, mut rx_a) = attach_one(&registry);
        let (b, _rx_b) = attach_one(&registry);

        registry.disconnect("chan-1", &b);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(rx_a.try_recv().is_ok(), "A was promoted and received t1");

        // A reconnect C attaches; A's late disconnect must not detach C.
        let (_c, mut rx_c) = attach_one(&registry);
        registry.disconnect("chan-1", &a);
        assert_eq!(
            registry.route_end("chan-1", end("t2")),
            RouteOutcome::Delivered
        );
        assert!(
            rx_c.try_recv().is_ok(),
            "C, the newest, still owns the slot"
        );
    }

    /// Reverse rotation: the LATEST session is the stale one. It is cancelled
    /// and the older, new-hash session is promoted and receives the reply.
    #[test]
    fn rotation_cancels_a_stale_latest_session_and_promotes_the_older_current_one() {
        let registry = ConnectionRegistry::new();
        let (a, mut ra) = attach_hash(&registry, "new");
        let (b, _rb) = attach_hash(&registry, "old");
        assert!(registry.revoke("chan-1", Some("new"), "test"));
        assert!(!a.is_cancelled());
        assert!(b.is_cancelled());
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(ra.try_recv().is_ok());
    }

    /// The MOST RECENTLY attached survivor is promoted, not the oldest.
    #[test]
    fn disconnect_of_the_current_session_promotes_the_most_recent_survivor() {
        let registry = ConnectionRegistry::new();
        let (_a, mut ra) = attach_hash(&registry, "h");
        let (_b, mut rb) = attach_hash(&registry, "h");
        let (c, _rc) = attach_hash(&registry, "h");
        registry.disconnect("chan-1", &c);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(rb.try_recv().is_ok(), "B is the most recent survivor");
        assert!(ra.try_recv().is_err(), "A is not promoted");
    }

    /// Replies buffered while the current session's stream was dead are flushed
    /// to the promoted one, and the redelivery hook fires for the OutboundEnd.
    #[test]
    fn promotion_flushes_pending_to_the_promoted_session() {
        let registry = ConnectionRegistry::new();
        let redelivered = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = redelivered.clone();
        registry.set_on_redelivered(Arc::new(move |t: &str| {
            seen.lock().unwrap().push(t.to_string())
        }));
        let (_a, mut ra) = attach_hash(&registry, "h");
        let (b, rb) = attach_hash(&registry, "h");
        drop(rb); // B's stream is dead but its disconnect has not run yet
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        registry.disconnect("chan-1", &b);
        match ra.try_recv().expect("t1 flushed to A").unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => assert_eq!(e.turn_id, "t1"),
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
        assert_eq!(*redelivered.lock().unwrap(), vec!["t1".to_string()]);
        // Dedup bookkeeping survived: the same turn id is not delivered twice.
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Deduped
        );
    }

    /// The promoted session's own declared features become the instance's.
    #[test]
    fn promotion_adopts_the_promoted_sessions_features() {
        let registry = ConnectionRegistry::new();
        let (tx_a, _ra) = mpsc::channel(4);
        let mut fa = features();
        fa.attachments = false;
        registry.attach("chan-1".into(), fa, tx_a, "h".into());
        let (tx_b, _rb) = mpsc::channel(4);
        let mut fb = features();
        fb.attachments = true;
        let b = registry.attach("chan-1".into(), fb, tx_b, "h".into());
        assert!(registry.features("chan-1").unwrap().attachments);
        registry.disconnect("chan-1", &b);
        assert!(
            !registry.features("chan-1").unwrap().attachments,
            "A's features now apply"
        );
    }

    #[test]
    fn rotation_promotes_the_surviving_new_hash_session_when_the_current_one_is_revoked() {
        let registry = ConnectionRegistry::new();
        let (_a, mut ra) = attach_hash(&registry, "new");
        let (_b, _rb) = attach_hash(&registry, "old"); // current, stale
        assert!(registry.revoke("chan-1", Some("new"), "test"));
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(ra.try_recv().is_ok());
    }

    /// A revoked session is never promoted, even when it is the only other session.
    #[test]
    fn a_revoked_session_is_never_promoted_even_when_it_is_the_only_other_session() {
        let registry = ConnectionRegistry::new();
        let (a, ra) = attach_hash(&registry, "old");
        let (b, rb) = attach_hash(&registry, "old");
        assert!(registry.revoke("chan-1", Some("new"), "test"));
        assert!(a.is_cancelled() && b.is_cancelled());
        assert_eq!(registry.live_session_count("chan-1"), 0);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        // Neither revoked session's receiver saw anything.
        let (mut ra, mut rb) = (ra, rb);
        assert!(ra.try_recv().is_err() && rb.try_recv().is_err());
        // Positive control: a session that attaches with the NEW hash gets the buffered reply.
        let (_c, mut rc) = attach_hash(&registry, "new");
        assert!(rc.try_recv().is_ok());
    }

    /// Instance delete clears every session and promotes nothing.
    #[test]
    fn revoke_none_promotes_nothing() {
        let registry = ConnectionRegistry::new();
        let (_a, _ra) = attach_hash(&registry, "h");
        let (_b, _rb) = attach_hash(&registry, "h");
        assert!(registry.revoke("chan-1", None, "test"));
        assert_eq!(registry.live_session_count("chan-1"), 0);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
    }

    #[test]
    fn revoke_self_promotes_a_survivor_holding_another_hash() {
        let registry = ConnectionRegistry::new();
        let (_a, mut ra) = attach_hash(&registry, "fresh");
        let (_b, _rb) = attach_hash(&registry, "stale"); // current
        assert!(registry.revoke_self("chan-1", "stale", "test"));
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Delivered
        );
        assert!(ra.try_recv().is_ok());
    }

    /// Defence in depth: a session whose token was cancelled by some other route
    /// (here, directly) is skipped even though it is still in the list.
    #[test]
    fn a_cancelled_token_still_in_the_list_is_never_promoted() {
        let registry = ConnectionRegistry::new();
        let (a, mut ra) = attach_hash(&registry, "h");
        let (b, _rb) = attach_hash(&registry, "h");
        a.cancel(); // cancelled outside revoke(): still in `sessions`
        registry.disconnect("chan-1", &b);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        assert!(ra.try_recv().is_err());
    }

    /// A survivor whose stream is already dead is skipped, not promoted.
    #[test]
    fn a_survivor_with_a_closed_sender_is_not_promoted() {
        let registry = ConnectionRegistry::new();
        let (_a, ra) = attach_hash(&registry, "h");
        let (b, _rb) = attach_hash(&registry, "h");
        drop(ra);
        registry.disconnect("chan-1", &b);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        assert_eq!(
            registry.live_session_count("chan-1"),
            1,
            "A stays until its own disconnect"
        );
    }

    fn turn_of(m: Reply) -> String {
        match m.unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id,
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    /// A full channel at attach must not lose the overflow: it stays queued in
    /// order and the next `route` retries the drain before sending anything new.
    #[test]
    fn attach_into_a_full_channel_keeps_the_overflow_queued_in_order() {
        let registry = ConnectionRegistry::new();
        let (tx0, rx0) = mpsc::channel(1);
        let t0 = registry.attach("chan-1".into(), features(), tx0, "h".into());
        registry.disconnect("chan-1", &t0);
        drop(rx0);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        assert_eq!(
            registry.route_end("chan-1", end("t2")),
            RouteOutcome::Buffered
        );
        let (tx, mut rx) = mpsc::channel(1);
        registry.attach("chan-1".into(), features(), tx, "h".into());
        assert_eq!(turn_of(rx.try_recv().unwrap()), "t1");
        // t2 hit Full: still queued (not lost, not marked delivered).
        assert_eq!(
            registry.route_end("chan-1", end("t2")),
            RouteOutcome::Deduped
        );
        // Retry trigger: the next route drains first, so t3 cannot overtake t2.
        assert_eq!(
            registry.route_end("chan-1", end("t3")),
            RouteOutcome::Buffered
        );
        assert_eq!(turn_of(rx.try_recv().unwrap()), "t2");
        assert_eq!(
            registry.route_end("chan-1", end("t4")),
            RouteOutcome::Buffered
        );
        assert_eq!(turn_of(rx.try_recv().unwrap()), "t3");
    }

    /// A receiver that is gone when the drain runs must not swallow the backlog:
    /// the unsent message goes back to the front and the rest stay queued, so the
    /// next live session still receives everything, in order.
    #[test]
    fn a_closed_receiver_mid_drain_keeps_the_backlog_queued() {
        let registry = ConnectionRegistry::new();
        let (tx0, rx0) = mpsc::channel(1);
        let t0 = registry.attach("chan-1".into(), features(), tx0, "h".into());
        registry.disconnect("chan-1", &t0);
        drop(rx0);
        for t in ["t1", "t2", "t3"] {
            assert_eq!(registry.route_end("chan-1", end(t)), RouteOutcome::Buffered);
        }
        // A session whose receiver is already dropped: the drain hits Closed.
        let (dead, dead_rx) = mpsc::channel(8);
        drop(dead_rx);
        registry.attach("chan-1".into(), features(), dead, "h".into());
        // A healthy session then gets the whole backlog, in order.
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".into(), features(), tx, "h".into());
        let got: Vec<String> = (0..3).map(|_| turn_of(rx.try_recv().unwrap())).collect();
        assert_eq!(got, ["t1", "t2", "t3"]);
    }

    /// Same for a promoted session whose channel is full.
    #[test]
    fn promotion_into_a_full_channel_keeps_the_overflow_queued_in_order() {
        let registry = ConnectionRegistry::new();
        let (ta, mut ra) = mpsc::channel(1);
        registry.attach("chan-1".into(), features(), ta, "h".into());
        let (tb, rb) = mpsc::channel(4);
        let b = registry.attach("chan-1".into(), features(), tb, "h".into());
        drop(rb);
        assert_eq!(
            registry.route_end("chan-1", end("t1")),
            RouteOutcome::Buffered
        );
        assert_eq!(
            registry.route_end("chan-1", end("t2")),
            RouteOutcome::Buffered
        );
        registry.disconnect("chan-1", &b);
        assert_eq!(turn_of(ra.try_recv().unwrap()), "t1");
        assert_eq!(
            registry.route_end("chan-1", end("t3")),
            RouteOutcome::Buffered
        );
        assert_eq!(turn_of(ra.try_recv().unwrap()), "t2");
        assert_eq!(
            registry.route_end("chan-1", end("t4")),
            RouteOutcome::Buffered
        );
        assert_eq!(turn_of(ra.try_recv().unwrap()), "t3");
    }

    /// With no survivor, the slot's token is cleared too (no stale `cancel`).
    #[test]
    fn disconnect_with_no_survivor_clears_the_current_token() {
        let registry = ConnectionRegistry::new();
        let (a, _ra) = attach_one(&registry);
        registry.disconnect("chan-1", &a);
        let instances = registry.instances.lock().unwrap();
        let st = instances.get("chan-1").unwrap();
        assert!(st.cancel.is_none() && st.sender.is_none());
    }

    #[test]
    fn presence_is_delivered_live_never_buffered_and_dropped_without_a_session() {
        let registry = ConnectionRegistry::new();
        let p = Presence {
            conversation_ref: "c".into(),
            typing: true,
            turn_id: "t".into(),
        };
        assert_eq!(
            registry.route_presence("never", p.clone()),
            RouteOutcome::UnknownInstance
        );
        let (tx, mut rx) = mpsc::channel(4);
        let token = registry.attach("chan-1".into(), features(), tx, "h".into());
        assert_eq!(
            registry.route_presence("chan-1", p.clone()),
            RouteOutcome::Delivered
        );
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::Presence(got)) => assert_eq!(got, p),
            other => panic!("expected Presence, got {other:?}"),
        }
        registry.disconnect("chan-1", &token);
        assert_eq!(registry.route_presence("chan-1", p), RouteOutcome::Dropped);
        // a reconnect does NOT replay it: a stale typing frame would be wrong
        let (tx2, mut rx2) = mpsc::channel(4);
        registry.attach("chan-1".into(), features(), tx2, "h".into());
        assert!(rx2.try_recv().is_err(), "presence is never buffered");
    }

    #[tokio::test]
    async fn presence_to_a_full_outbound_channel_is_dropped_without_blocking() {
        let registry = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(1);
        registry.attach("chan-f".into(), features(), tx, "h".into());
        let p = Presence {
            conversation_ref: "c".into(),
            typing: true,
            turn_id: "t".into(),
        };
        assert_eq!(
            registry.route_presence("chan-f", p.clone()),
            RouteOutcome::Delivered
        );
        let out = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            registry.route_presence("chan-f", p)
        })
        .await
        .expect("route_presence must not block on a full channel");
        assert_eq!(out, RouteOutcome::Dropped);
        // only the first frame is queued; the dropped one was not buffered
        assert!(rx.try_recv().is_ok());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn route_redact_is_delivered_live_and_never_buffered() {
        use kubeclaw_proto::channel::Redact;
        let registry = ConnectionRegistry::new();
        assert_eq!(
            registry.route_redact(
                "nobody",
                Redact {
                    conversation_ref: "c".into(),
                    native_message_id: "m".into()
                }
            ),
            RouteOutcome::UnknownInstance
        );
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-r".to_string(), features(), tx, "h".to_string());
        let out = registry.route_redact(
            "chan-r",
            Redact {
                conversation_ref: "conv-1".into(),
                native_message_id: "evt-9".into(),
            },
        );
        assert_eq!(out, RouteOutcome::Delivered);
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::Redact(r)) => {
                assert_eq!(r.conversation_ref, "conv-1");
                assert_eq!(r.native_message_id, "evt-9");
            }
            other => panic!("expected a Redact, got {other:?}"),
        }
        drop(rx);
        let out = registry.route_redact(
            "chan-r",
            Redact {
                conversation_ref: "conv-1".into(),
                native_message_id: "evt-10".into(),
            },
        );
        assert_eq!(out, RouteOutcome::Dropped);
    }

    use kubeclaw_proto::channel::{Presence, Redact};

    fn two_sessions() -> (ConnectionRegistry, SessionId, SessionId, mpsc::Receiver<Reply>, mpsc::Receiver<Reply>, Arc<CancellationToken>) {
        let r = ConnectionRegistry::new();
        let (tx_a, rx_a) = mpsc::channel(8);
        let (tx_b, rx_b) = mpsc::channel(8);
        let (tok_a, a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tok_b, b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        (r, a, b, rx_a, rx_b, tok_a)
    }
    fn start(t: &str) -> OutboundStart { OutboundStart { turn_id: t.into(), ..Default::default() } }

    #[test]
    fn pin_to_a_live_non_current_session() {
        let (r, a, _b, mut rx_a, mut rx_b, _t) = two_sessions();
        assert_eq!(r.route_start_to("chan", start("t1"), Some(a)), RouteOutcome::Delivered);
        assert!(rx_a.try_recv().is_ok(), "the OLDER pinned session received it");
        assert!(rx_b.try_recv().is_err(), "the current (newest) session did not");
        assert_eq!(r.route_start_to("chan", start("t2"), None), RouteOutcome::Delivered);
        assert!(rx_b.try_recv().is_ok(), "None keeps today's rule: the current session");
    }

    #[test]
    fn pinned_session_dies_end_falls_back_chunks_dropped() {
        let (r, a, _b, rx_a, mut rx_b, tok_a) = two_sessions();
        r.disconnect("chan", &tok_a); // the pinned (older) session ends mid-turn
        drop(rx_a);
        assert_eq!(r.route_chunk_to("chan", OutboundChunk { turn_id: "t".into(), text_delta: "x".into() }, Some(a)), RouteOutcome::Dropped);
        assert_eq!(r.route_presence_to("chan", Presence { turn_id: "t".into(), ..Default::default() }, Some(a)), RouteOutcome::Dropped);
        assert!(rx_b.try_recv().is_err(), "live-only frames are dropped, not redirected");
        assert_eq!(r.route_end_to("chan", end("t"), Some(a)), RouteOutcome::Delivered, "End falls back to the current session");
        match rx_b.try_recv().unwrap().unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => assert_eq!(e.turn_id, "t"), o => panic!("{o:?}") }
    }

    #[test]
    fn a_revoked_pinned_session_is_never_routed_to() {
        let (r, a, _b, mut rx_a, mut rx_b, _t) = two_sessions();
        r.revoke_self("chan", "h", "test"); // both sessions proved hash "h": both end
        let (tx_c, mut rx_c) = mpsc::channel(8);
        r.attach_session("chan".into(), features(), tx_c, "h2".into());
        assert_eq!(r.route_end_to("chan", end("t"), Some(a)), RouteOutcome::Delivered);
        assert!(rx_a.try_recv().is_err() && rx_b.try_recv().is_err());
        assert!(rx_c.try_recv().is_ok());
    }

    #[test]
    fn a_full_pinned_channel_buffers_tagged_and_drains_to_that_session_else_the_current_one() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(1);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (_ta, a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, _b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        assert_eq!(r.route_start_to("chan", start("fills-a"), Some(a)), RouteOutcome::Delivered);
        assert_eq!(r.route_end_to("chan", end("t1"), Some(a)), RouteOutcome::Buffered, "A's channel is full");
        let _ = rx_a.try_recv(); // A drains; the next route retries the backlog first
        // t1 drains into A's single slot first, so t2 queues behind it (order preserved).
        assert_eq!(r.route_end_to("chan", end("t2"), Some(a)), RouteOutcome::Buffered);
        let order: Vec<String> = std::iter::from_fn(|| rx_a.try_recv().ok()).map(|m| match m.unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id, o => format!("{o:?}") }).collect();
        assert_eq!(order, vec!["t1"], "t1 drained to A first (order preserved)");
        let _ = r.route_end_to("chan", end("t3"), Some(a)); // next poll drains t2 to A
        let order: Vec<String> = std::iter::from_fn(|| rx_a.try_recv().ok()).map(|m| match m.unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id, o => format!("{o:?}") }).collect();
        assert_eq!(order, vec!["t2"]);
        assert!(rx_b.try_recv().is_err(), "nothing leaked to the current session while A was live");
    }

    #[test]
    fn a_buffered_pinned_frame_for_a_session_that_died_drains_to_the_current_session() {
        let r = ConnectionRegistry::new();
        let (tx_a, rx_a) = mpsc::channel(1);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (tok_a, a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, _b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        r.route_start_to("chan", start("x"), Some(a));
        assert_eq!(r.route_end_to("chan", end("t1"), Some(a)), RouteOutcome::Buffered);
        r.disconnect("chan", &tok_a);
        drop(rx_a);
        let _ = r.route_start_to("chan", start("poke"), None); // a new route retries the backlog toward the current session
        let mut ids = Vec::new();
        while let Ok(Ok(m)) = rx_b.try_recv() { if let Some(CoordinatorPayload::OutboundEnd(e)) = m.payload { ids.push(e.turn_id); } }
        assert_eq!(ids, vec!["t1"]);
    }

    #[test]
    fn unsolicited_none_target_keeps_the_current_session_rule_and_buffer_order_is_preserved() {
        let r = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(8);
        let token = r.attach("chan".into(), features(), tx, "h".into());
        r.disconnect("chan", &token);
        for i in 0..3 { r.route_end_to("chan", end(&format!("t{i}")), None); }
        let (tx2, mut rx2) = mpsc::channel(8);
        r.attach("chan".into(), features(), tx2, "h".into());
        let got: Vec<String> = std::iter::from_fn(|| rx2.try_recv().ok()).map(|m| match m.unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id, o => format!("{o:?}") }).collect();
        assert_eq!(got, vec!["t0", "t1", "t2"]);
        let _ = rx.try_recv();
    }

    #[test]
    fn redact_goes_to_the_pinned_session_and_falls_back_to_the_current_one() {
        let (r, a, _b, mut rx_a, mut rx_b, tok_a) = two_sessions();
        let red = Redact { conversation_ref: "c".into(), native_message_id: "n".into() };
        assert_eq!(r.route_redact_to("chan", red.clone(), Some(a)), RouteOutcome::Delivered);
        assert!(rx_a.try_recv().is_ok() && rx_b.try_recv().is_err(), "pinned session got it, live-only");
        r.disconnect("chan", &tok_a);
        drop(rx_a);
        assert_eq!(r.route_redact_to("chan", red, Some(a)), RouteOutcome::Delivered, "pinned session gone: current session");
        assert!(rx_b.try_recv().is_ok());
    }

    #[test]
    fn features_for_prefers_the_pinned_sessions_declaration() {
        let r = ConnectionRegistry::new();
        let (tx_a, _ra) = mpsc::channel(1);
        let (tx_b, _rb) = mpsc::channel(1);
        let (_ta, a) = r.attach_session("chan".into(), Features { presence: true, ..features() }, tx_a, "h".into());
        let (_tb, _b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        assert!(r.features_for("chan", Some(a)).unwrap().presence);
        assert!(!r.features_for("chan", None).unwrap().presence, "the current session did not declare it");
    }

    #[test]
    fn a_wedged_replica_does_not_block_another_replicas_frames_and_order_is_per_target() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(1);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (_ta, a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        assert_eq!(r.route_start_to("chan", start("fill"), Some(a)), RouteOutcome::Delivered);
        assert_eq!(r.route_end_to("chan", end("a1"), Some(a)), RouteOutcome::Buffered);
        assert_eq!(r.route_end_to("chan", end("a2"), Some(a)), RouteOutcome::Buffered);
        // B is live: its frames go out despite A's backlog, in order.
        assert_eq!(r.route_end_to("chan", end("b1"), Some(b)), RouteOutcome::Delivered);
        assert_eq!(r.route_end_to("chan", end("b2"), Some(b)), RouteOutcome::Delivered);
        let got: Vec<String> = std::iter::from_fn(|| rx_b.try_recv().ok()).map(|m| turn_of(m)).collect();
        assert_eq!(got, vec!["b1", "b2"]);
        // A's frames stay buffered in order and drain once A has room.
        let _ = rx_a.try_recv();
        let _ = r.route_end_to("chan", end("poke1"), Some(b));
        assert_eq!(turn_of(rx_a.try_recv().unwrap()), "a1");
        let _ = r.route_end_to("chan", end("poke2"), Some(b));
        assert_eq!(turn_of(rx_a.try_recv().unwrap()), "a2");
    }

    #[test]
    fn two_buffered_frames_for_one_target_go_out_in_order_and_a_new_one_does_not_overtake() {
        let r = ConnectionRegistry::new();
        let (tx_a, _rx_a) = mpsc::channel(1);
        let (tx_b, mut rx_b) = mpsc::channel(1);
        let (_ta, _a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        assert_eq!(r.route_start_to("chan", start("fill"), Some(b)), RouteOutcome::Delivered);
        assert_eq!(r.route_end_to("chan", end("b1"), Some(b)), RouteOutcome::Buffered);
        assert_eq!(r.route_end_to("chan", end("b2"), Some(b)), RouteOutcome::Buffered);
        let mut got = Vec::new();
        for i in 0..4 {
            while let Ok(m) = rx_b.try_recv() { got.push(match m.unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id, _ => "fill".into() }); }
            let _ = r.route_end_to("chan", end(&format!("p{i}")), Some(b));
        }
        while let Ok(m) = rx_b.try_recv() { got.push(match m.unwrap().payload { Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id, _ => "fill".into() }); }
        let ends: Vec<&String> = got.iter().filter(|t| *t != "fill").collect();
        assert_eq!(&ends[..2], [&"b1".to_string(), &"b2".to_string()], "{got:?}");
    }

    #[test]
    fn a_buffered_frame_for_b_drains_past_a_wedged_frame_for_a() {
        let r = ConnectionRegistry::new();
        let (tx_a, _rx_a) = mpsc::channel(1);
        let (tx_b, mut rx_b) = mpsc::channel(1);
        let (_ta, a) = r.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, b) = r.attach_session("chan".into(), features(), tx_b, "h".into());
        r.route_start_to("chan", start("fa"), Some(a));
        r.route_start_to("chan", start("fb"), Some(b));
        assert_eq!(r.route_end_to("chan", end("a1"), Some(a)), RouteOutcome::Buffered);
        assert_eq!(r.route_end_to("chan", end("b1"), Some(b)), RouteOutcome::Buffered, "queued behind a1");
        let _ = rx_b.try_recv(); // B has room; A stays wedged
        let _ = r.route_end_to("chan", end("b2"), Some(b)); // triggers a drain
        assert_eq!(turn_of(rx_b.try_recv().unwrap()), "b1", "b1 is not blocked by A's a1");
    }
}

/// #155: stored ends for instances whose adapter declared `Features.acks`.
#[cfg(test)]
mod acks_tests {
    use super::*;

    fn plain() -> Features {
        Features {
            streaming: true,
            max_message_bytes: 65_536,
            ..Default::default()
        }
    }

    fn acking() -> Features {
        Features {
            acks: true,
            ..plain()
        }
    }

    fn end(t: &str) -> OutboundEnd {
        OutboundEnd {
            turn_id: t.into(),
            text: format!("reply {t}"),
            ..Default::default()
        }
    }

    fn start(t: &str) -> OutboundStart {
        OutboundStart {
            turn_id: t.into(),
            ..Default::default()
        }
    }

    fn end_turn(m: Reply) -> String {
        match m.unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => e.turn_id,
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    #[test]
    fn sessions_track_whether_they_declared_acks() {
        let r = ConnectionRegistry::new();
        assert!(!r.has_acks_session("chan"));
        let (tx_p, _rx_p) = mpsc::channel(4);
        let (_t, plain_id) = r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert!(!r.has_acks_session("chan"));
        assert!(!r.session_declared_acks("chan", plain_id));
        let (tx_a, _rx_a) = mpsc::channel(4);
        let (token_a, acks_id) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        assert!(r.has_acks_session("chan"));
        assert!(r.session_declared_acks("chan", acks_id));
        assert!(!r.session_declared_acks("chan", plain_id));
        assert!(
            !r.session_declared_acks("other", acks_id),
            "another instance's lookup is false"
        );
        r.disconnect("chan", &token_a);
        assert!(!r.has_acks_session("chan"));
        assert!(
            !r.session_declared_acks("chan", acks_id),
            "an ended session no longer counts"
        );
    }

    #[test]
    fn session_declared_roster_per_session() {
        let r = ConnectionRegistry::new();
        let (tx_p, _rx_p) = mpsc::channel(4);
        let (_t, plain_id) = r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert!(!r.session_declared_roster("chan", plain_id));
        let roster = kubeclaw_proto::channel::Features {
            roster: true,
            ..plain()
        };
        let (tx_r, _rx_r) = mpsc::channel(4);
        let (token_r, roster_id) = r.attach_session("chan".into(), roster, tx_r, "h".into());
        assert!(r.session_declared_roster("chan", roster_id));
        assert!(!r.session_declared_roster("chan", plain_id));
        assert!(!r.session_declared_roster("other", roster_id));
        r.disconnect("chan", &token_r);
        assert!(!r.session_declared_roster("chan", roster_id));
    }

    #[test]
    fn a_stored_end_goes_only_to_a_live_acks_session_never_to_a_newer_plain_one() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_p, mut rx_p) = mpsc::channel(4);
        r.attach_session("chan".into(), acking(), tx_a, "h".into());
        // The plain session attached last, so it is the current routing target.
        r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert_eq!(
            r.route_stored_end("chan", end("t1"), None),
            RouteOutcome::Delivered
        );
        assert_eq!(end_turn(rx_a.try_recv().unwrap()), "t1");
        assert!(
            rx_p.try_recv().is_err(),
            "a plain session never receives a stored end"
        );
    }

    #[test]
    fn a_stored_end_live_send_prefers_the_originating_acks_session() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (_ta, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        r.attach_session("chan".into(), acking(), tx_b, "h".into());
        // B attached last, but the reply is pinned to A (#54).
        assert_eq!(
            r.route_stored_end("chan", end("t1"), Some(a)),
            RouteOutcome::Delivered
        );
        assert_eq!(end_turn(rx_a.try_recv().unwrap()), "t1");
        assert!(rx_b.try_recv().is_err(), "the pinned reply never goes to another session");
    }

    #[test]
    fn a_resend_keeps_a_stored_end_on_the_session_it_was_first_sent_to() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (_ta, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        r.attach_session("chan".into(), acking(), tx_b, "h".into());
        assert_eq!(r.route_stored_end("chan", end("t1"), Some(a)), RouteOutcome::Delivered);
        assert_eq!(end_turn(rx_a.try_recv().unwrap()), "t1");
        // The resend tick fires before A's ack: it goes to A again, not to the newer B.
        assert_eq!(r.resend_stored_end("chan", end("t1")), StoredSend::Sent);
        assert_eq!(end_turn(rx_a.try_recv().unwrap()), "t1");
        assert!(rx_b.try_recv().is_err(), "the resend never reaches another session");
    }

    #[test]
    fn redelivery_to_a_new_session_is_deduped_while_another_live_session_holds_the_end() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (_ta, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        let (_tb, b) = r.attach_session("chan".into(), acking(), tx_b, "h".into());
        assert_eq!(r.route_stored_end("chan", end("t1"), Some(a)), RouteOutcome::Delivered);
        assert_eq!(end_turn(rx_a.try_recv().unwrap()), "t1");
        assert_eq!(r.redeliver_stored_end("chan", b, end("t1")), StoredSend::Deduped);
        assert!(rx_b.try_recv().is_err());
    }

    #[test]
    fn a_resend_falls_back_to_the_most_recent_session_when_the_holder_is_gone() {
        let r = ConnectionRegistry::new();
        let (tx_a, rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (ta, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        r.attach_session("chan".into(), acking(), tx_b, "h".into());
        assert_eq!(r.route_stored_end("chan", end("t1"), Some(a)), RouteOutcome::Delivered);
        r.disconnect("chan", &ta);
        drop(rx_a);
        assert_eq!(r.resend_stored_end("chan", end("t1")), StoredSend::Sent);
        assert_eq!(end_turn(rx_b.try_recv().unwrap()), "t1");
    }

    #[test]
    fn a_stored_end_live_send_falls_back_when_the_originating_session_is_gone_or_plain() {
        let r = ConnectionRegistry::new();
        let (tx_a, _rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        let (tx_p, mut rx_p) = mpsc::channel(4);
        let (token_a, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        let (_tb, _b) = r.attach_session("chan".into(), acking(), tx_b, "h".into());
        let (_tp, p) = r.attach_session("chan".into(), plain(), tx_p, "h".into());
        r.disconnect("chan", &token_a);
        assert_eq!(
            r.route_stored_end("chan", end("t1"), Some(a)),
            RouteOutcome::Delivered
        );
        assert_eq!(end_turn(rx_b.try_recv().unwrap()), "t1");
        assert_eq!(
            r.route_stored_end("chan", end("t2"), Some(p)),
            RouteOutcome::Delivered
        );
        assert_eq!(end_turn(rx_b.try_recv().unwrap()), "t2");
        assert!(rx_p.try_recv().is_err());
    }

    #[test]
    fn with_only_plain_sessions_live_a_stored_end_is_buffered_and_never_queued_in_memory() {
        let r = ConnectionRegistry::new();
        let (tx_p, mut rx_p) = mpsc::channel(4);
        r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert_eq!(
            r.route_stored_end("chan", end("t1"), None),
            RouteOutcome::Buffered
        );
        assert!(rx_p.try_recv().is_err());
        // The end lives only in the database: an acks session attaching later gets nothing from the in-memory drain.
        let (tx_a, mut rx_a) = mpsc::channel(4);
        r.attach_session("chan".into(), acking(), tx_a, "h".into());
        assert!(
            rx_a.try_recv().is_err(),
            "no in-memory pending queue for stored ends"
        );
        assert!(r.instances.lock().unwrap()["chan"].pending.is_empty());
    }

    #[test]
    fn a_stored_end_for_an_instance_this_process_never_saw_is_buffered() {
        let r = ConnectionRegistry::new();
        assert_eq!(
            r.route_stored_end("chan", end("t1"), None),
            RouteOutcome::Buffered
        );
    }

    #[test]
    fn an_acks_instance_drops_a_start_with_no_live_session_instead_of_queueing_it() {
        let r = ConnectionRegistry::new();
        r.set_instance_acks("chan", true);
        let (tx, rx) = mpsc::channel(4);
        let (token, _) = r.attach_session("chan".into(), acking(), tx, "h".into());
        r.disconnect("chan", &token);
        drop(rx);
        assert_eq!(r.route_start("chan", start("t1")), RouteOutcome::Dropped);
        let (tx2, mut rx2) = mpsc::channel(4);
        r.attach_session("chan".into(), acking(), tx2, "h".into());
        assert!(rx2.try_recv().is_err(), "the dropped Start is not replayed");
        // A live acks session still gets its Start.
        assert_eq!(r.route_start("chan", start("t2")), RouteOutcome::Delivered);
    }

    #[test]
    fn a_start_to_a_full_channel_of_an_acks_instance_is_dropped_not_buffered() {
        let r = ConnectionRegistry::new();
        r.set_instance_acks("chan", true);
        let (tx, mut rx) = mpsc::channel(1);
        r.attach_session("chan".into(), acking(), tx, "h".into());
        assert_eq!(r.route_start("chan", start("t1")), RouteOutcome::Delivered);
        assert_eq!(r.route_start("chan", start("t2")), RouteOutcome::Dropped);
        let _ = rx.try_recv();
        assert!(r.instances.lock().unwrap()["chan"].pending.is_empty());
    }

    #[test]
    fn replace_acks_flags_keeps_the_value_of_a_session_registered_in_this_process() {
        let r = ConnectionRegistry::new();
        r.set_instance_acks("live", true);
        r.set_instance_acks("gone", true);
        r.set_instance_acks("flipped", true);
        let (tx, _rx) = mpsc::channel(4);
        r.attach_session("live".into(), acking(), tx, "h".into());
        r.replace_acks_flags([("live".to_string(), false), ("flipped".to_string(), false), ("new".to_string(), true)]);
        assert!(r.instance_acks("live"), "a live acks session's value stands");
        assert!(!r.instance_acks("flipped"), "another replica's flip is applied");
        assert!(r.instance_acks("new"));
        assert!(!r.instance_acks("gone"), "an instance with no row any more is dropped");
    }

    #[test]
    fn a_non_acks_instance_still_buffers_a_start_unchanged() {
        let r = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(4);
        let (token, _) = r.attach_session("chan".into(), plain(), tx, "h".into());
        r.disconnect("chan", &token);
        drop(rx);
        assert_eq!(r.route_start("chan", start("t1")), RouteOutcome::Buffered);
    }

    #[test]
    fn a_live_send_and_the_attach_redelivery_of_the_same_end_deliver_once() {
        let r = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        let (_t, id) = r.attach_session("chan".into(), acking(), tx, "h".into());
        assert_eq!(
            r.route_stored_end("chan", end("t1"), None),
            RouteOutcome::Delivered
        );
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("t1")),
            StoredSend::Deduped
        );
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t1");
        assert!(rx.try_recv().is_err(), "exactly one copy");
        // The other order: redelivery first, then the live route.
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("t2")),
            StoredSend::Sent
        );
        assert_eq!(r.route_stored_end("chan", end("t2"), None), RouteOutcome::Deduped);
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t2");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn resend_bypasses_the_delivered_set() {
        let r = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        r.attach_session("chan".into(), acking(), tx, "h".into());
        assert_eq!(
            r.route_stored_end("chan", end("t1"), None),
            RouteOutcome::Delivered
        );
        assert_eq!(r.resend_stored_end("chan", end("t1")), StoredSend::Sent);
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t1");
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t1");
        // A resend never reaches a plain-only instance.
        let r2 = ConnectionRegistry::new();
        let (tx_p, mut rx_p) = mpsc::channel(4);
        r2.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert_eq!(
            r2.resend_stored_end("chan", end("t1")),
            StoredSend::NoAcksSession
        );
        assert!(rx_p.try_recv().is_err());
        assert_eq!(
            ConnectionRegistry::new().resend_stored_end("nope", end("t1")),
            StoredSend::UnknownInstance
        );
    }

    #[test]
    fn redelivery_stops_at_a_full_channel_and_a_later_retry_still_sends() {
        let r = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(1);
        let (_t, id) = r.attach_session("chan".into(), acking(), tx, "h".into());
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("t1")),
            StoredSend::Sent
        );
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("t2")),
            StoredSend::Full
        );
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t1");
        // Full did not poison the dedupe set: the retry sends.
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("t2")),
            StoredSend::Sent
        );
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t2");
    }

    #[test]
    fn redelivery_to_a_plain_or_ended_session_sends_nothing() {
        let r = ConnectionRegistry::new();
        let (tx_p, mut rx_p) = mpsc::channel(4);
        let (_t, plain_id) = r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert_eq!(
            r.redeliver_stored_end("chan", plain_id, end("t1")),
            StoredSend::NoAcksSession
        );
        assert!(rx_p.try_recv().is_err());
        let (tx_a, rx_a) = mpsc::channel(4);
        let (_t, acks_id) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        drop(rx_a);
        assert_eq!(
            r.redeliver_stored_end("chan", acks_id, end("t1")),
            StoredSend::NoAcksSession
        );
    }

    #[test]
    fn on_redelivered_fires_for_redelivered_and_resent_ends_but_not_the_live_send() {
        let r = ConnectionRegistry::new();
        let fired = Arc::new(Mutex::new(Vec::<String>::new()));
        let f = fired.clone();
        r.set_on_redelivered(Arc::new(move |t: &str| {
            f.lock().unwrap().push(t.to_string())
        }));
        let (tx, _rx) = mpsc::channel(8);
        let (_t, id) = r.attach_session("chan".into(), acking(), tx, "h".into());
        assert_eq!(
            r.route_stored_end("chan", end("live"), None),
            RouteOutcome::Delivered
        );
        assert!(fired.lock().unwrap().is_empty());
        assert_eq!(
            r.redeliver_stored_end("chan", id, end("again")),
            StoredSend::Sent
        );
        assert_eq!(r.resend_stored_end("chan", end("live")), StoredSend::Sent);
        assert_eq!(
            *fired.lock().unwrap(),
            vec!["again".to_string(), "live".to_string()]
        );
    }

    #[test]
    fn the_acks_session_hook_fires_on_attach_and_promotion_of_an_acks_session_only() {
        let r = ConnectionRegistry::new();
        let calls = Arc::new(Mutex::new(Vec::<(String, SessionId)>::new()));
        let c = calls.clone();
        r.set_on_acks_session(Arc::new(move |i: &str, s: SessionId| {
            c.lock().unwrap().push((i.to_string(), s))
        }));
        let (tx_p, _rx_p) = mpsc::channel(4);
        r.attach_session("chan".into(), plain(), tx_p, "h".into());
        assert!(
            calls.lock().unwrap().is_empty(),
            "a plain session triggers no redelivery"
        );
        let (tx_a, _rx_a) = mpsc::channel(4);
        let (_ta, a) = r.attach_session("chan".into(), acking(), tx_a, "h".into());
        assert_eq!(*calls.lock().unwrap(), vec![("chan".to_string(), a)]);
        // A newer plain session becomes current; when it ends the acks session is promoted and told.
        let (tx_p2, _rx_p2) = mpsc::channel(4);
        let (tp2, _) = r.attach_session("chan".into(), plain(), tx_p2, "h".into());
        calls.lock().unwrap().clear();
        r.disconnect("chan", &tp2);
        assert_eq!(*calls.lock().unwrap(), vec![("chan".to_string(), a)]);
    }

    #[test]
    fn the_acks_flag_cache_is_set_by_register_and_loaded_without_overriding_it() {
        let r = ConnectionRegistry::new();
        assert!(!r.instance_acks("chan"));
        r.load_acks_flags(vec![("chan".to_string(), true), ("b".to_string(), false)]);
        assert!(r.instance_acks("chan"));
        assert_eq!(r.set_instance_acks("chan", false), Some(true));
        r.load_acks_flags(vec![("chan".to_string(), true)]);
        assert!(
            !r.instance_acks("chan"),
            "a Register that already ran wins over the startup load"
        );
        assert_eq!(r.set_instance_acks("new", true), None);
    }

    fn end_with_attachment(t: &str) -> OutboundEnd {
        OutboundEnd {
            turn_id: t.into(),
            text: "see attached".into(),
            attachments: vec![kubeclaw_proto::channel::AttachmentRef {
                uri: "blob:x".into(),
                mime: "image/png".into(),
                ..Default::default()
            }],
            consulted_links: vec![kubeclaw_proto::channel::Link {
                uri: "https://e.test".into(),
                title: "t".into(),
            }],
            ..Default::default()
        }
    }

    fn only_end(rx: &mut mpsc::Receiver<Reply>) -> OutboundEnd {
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => e,
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    #[test]
    fn a_stored_end_is_gated_by_the_destination_sessions_declared_features_at_send_time() {
        let r = ConnectionRegistry::new();
        let (tx_no, mut rx_no) = mpsc::channel(4);
        let (_t, no) = r.attach_session("chan".into(), acking(), tx_no, "h".into());
        let sent = r.redeliver_stored_end("chan", no, end_with_attachment("t1"));
        assert_eq!(sent, StoredSend::Sent);
        let got = only_end(&mut rx_no);
        assert!(got.attachments.is_empty() && got.consulted_links.is_empty());
        assert!(got.text.starts_with("see attached\n\n"), "the note is appended: {:?}", got.text);
        // A stored end to a session that declared attachments and links goes out whole (another turn: a live session
        // holding the first one would defer redelivery of the same turn, #54).
        let (tx_yes, mut rx_yes) = mpsc::channel(4);
        let full = Features {
            attachments: true,
            consulted_links: true,
            ..acking()
        };
        let (_t2, yes) = r.attach_session("chan".into(), full, tx_yes, "h".into());
        assert_eq!(r.redeliver_stored_end("chan", yes, end_with_attachment("t2")), StoredSend::Sent);
        let got = only_end(&mut rx_yes);
        assert_eq!(got.attachments.len(), 1);
        assert_eq!(got.consulted_links.len(), 1);
        assert_eq!(got.text, "see attached");
    }

    #[test]
    fn a_stored_end_sent_to_a_gone_session_is_sent_again_to_a_new_one_but_not_twice_to_the_same() {
        let r = ConnectionRegistry::new();
        let (tx1, rx1) = mpsc::channel(4);
        let (t1, s1) = r.attach_session("chan".into(), acking(), tx1, "h".into());
        assert_eq!(r.route_stored_end("chan", end("t1"), None), RouteOutcome::Delivered);
        assert_eq!(r.redeliver_stored_end("chan", s1, end("t1")), StoredSend::Deduped);
        r.disconnect("chan", &t1);
        drop(rx1);
        let (tx2, mut rx2) = mpsc::channel(4);
        let (_t2, s2) = r.attach_session("chan".into(), acking(), tx2, "h".into());
        assert_eq!(r.redeliver_stored_end("chan", s2, end("t1")), StoredSend::Sent);
        assert_eq!(r.redeliver_stored_end("chan", s2, end("t1")), StoredSend::Deduped);
        assert_eq!(end_turn(rx2.try_recv().unwrap()), "t1");
        assert!(rx2.try_recv().is_err());
    }

    #[test]
    fn route_end_unbuffered_delivers_live_or_drops() {
        let r = ConnectionRegistry::new();
        let (tx, mut rx) = mpsc::channel(4);
        let (token, id) = r.attach_session("chan".into(), plain(), tx, "h".into());
        assert_eq!(
            r.route_end_unbuffered_to("chan", end("t1"), Some(id)),
            RouteOutcome::Delivered
        );
        assert_eq!(end_turn(rx.try_recv().unwrap()), "t1");
        r.disconnect("chan", &token);
        drop(rx);
        assert_eq!(
            r.route_end_unbuffered_to("chan", end("t2"), None),
            RouteOutcome::Dropped
        );
        assert!(r.instances.lock().unwrap()["chan"].pending.is_empty());
    }

    fn approval_frame() -> ApprovalRequest {
        ApprovalRequest {
            prompt_text: "p".into(),
            ..Default::default()
        }
    }

    fn approvals_on(on: bool) -> Features {
        Features {
            approvals: on,
            ..plain()
        }
    }

    #[test]
    fn approval_frame_with_pin_gone_follows_the_current_sessions_own_declaration() {
        for (current_declares, want) in [(true, RouteOutcome::Delivered), (false, RouteOutcome::Dropped)] {
            let r = ConnectionRegistry::new();
            let (tx_a, _rx_a) = mpsc::channel(8);
            let (tx_b, mut rx_b) = mpsc::channel(8);
            let (ta, a) = r.attach_session("chan".into(), approvals_on(true), tx_a, "h".into());
            let (_tb, _b) = r.attach_session("chan".into(), approvals_on(current_declares), tx_b, "h".into());
            r.disconnect("chan", &ta);
            assert_eq!(r.route_approval_request_to("chan", approval_frame(), Some(a)), want);
            assert_eq!(rx_b.try_recv().is_ok(), current_declares);
        }
    }

    #[test]
    fn approval_frame_goes_only_to_the_pinned_declaring_session_among_mixed_live_sessions() {
        let r = ConnectionRegistry::new();
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (_ta, a) = r.attach_session("chan".into(), approvals_on(true), tx_a, "h".into());
        let (_tb, _b) = r.attach_session("chan".into(), approvals_on(false), tx_b, "h".into());
        assert_eq!(
            r.route_approval_request_to("chan", approval_frame(), Some(a)),
            RouteOutcome::Delivered
        );
        assert!(matches!(
            rx_a.try_recv().unwrap().unwrap().payload,
            Some(CoordinatorPayload::ApprovalRequest(_))
        ));
        assert!(rx_b.try_recv().is_err());
        // The same pin on a session that did not declare it is dropped, not redirected.
        let (tx_c, _rx_c) = mpsc::channel(8);
        let (_tc, c) = r.attach_session("chan".into(), approvals_on(false), tx_c, "h".into());
        assert_eq!(
            r.route_approval_resolved_to("chan", ApprovalResolved::default(), Some(c)),
            RouteOutcome::Dropped
        );
        assert_eq!(
            r.route_approval_request_to("never", approval_frame(), None),
            RouteOutcome::UnknownInstance
        );
    }
}
