//! The `OutboundSink` that routes a turn's `OutboundStart`/`OutboundChunk`/
//! `OutboundEnd` back to whichever channel instance's live gRPC connection
//! originated it -- the real implementation `turn::run_turn` drives in
//! production, over the same `ConnectionRegistry` Task 1 built.
//!
//! `OutboundSink`'s methods carry a `turn_id` but no `instance_id` (the
//! turn loop never sees a wire concept like a channel instance) -- so this
//! type is what closes that gap: `bind_turn` records the mapping the
//! moment a turn starts, every `send_*` call resolves it back out, and
//! `send_end` releases it once the turn is over.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{
    Error as WireError, Features, OutboundChunk, OutboundEnd, OutboundOrigin, OutboundStart, Redact,
};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::EnqueueOutcome;
use sqlx::PgPool;

use super::outbound_route::{ActiveOutbound, StreamTarget};
use super::registry::{ConnectionRegistry, RouteOutcome, SessionId};
use crate::turn::{rich::no_attachments_note, OutboundRich, OutboundSink};

/// The correlation fields of one turn's `OutboundStart` (everything but turn id and conversation ref).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartMeta {
    pub idempotency_key: String,
    pub native_message_id: String,
    pub origin: OutboundOrigin,
    pub queued: bool,
}

impl StartMeta {
    /// A reply to an Inbound: echoes that Inbound's key and native id verbatim.
    pub fn reply(idempotency_key: &str, native_message_id: &str) -> Self {
        StartMeta {
            idempotency_key: idempotency_key.to_string(),
            native_message_id: native_message_id.to_string(),
            origin: OutboundOrigin::OriginReply,
            queued: false,
        }
    }

    /// Not a reply to any Inbound (scheduled or background follow-up, task delivery): empty key and native id.
    pub fn unsolicited() -> Self {
        StartMeta {
            idempotency_key: String::new(),
            native_message_id: String::new(),
            origin: OutboundOrigin::OriginUnsolicited,
            queued: false,
        }
    }
}

pub struct RegistryOutboundSink {
    pub(super) registry: Arc<ConnectionRegistry>,
    turn_instances: Mutex<HashMap<String, String>>,
    /// Per-turn Start correlation fields, set by the Inbound path before its Start. A turn with none
    /// recorded (a scheduled or background one) starts UNSOLICITED.
    start_meta: Mutex<HashMap<String, StartMeta>>,
    /// Per-turn conversation, recorded by `send_start` and stamped on the turn's End (`OutboundEnd.conversation_ref`).
    turn_conversations: Mutex<HashMap<String, String>>,
    /// Turns answering an Inbound intercepted as `/secret`; read by `send_start` and `finish`.
    consumed: Mutex<HashSet<String>>,
    /// Per-turn originating session (S6, #54), set by the Inbound path. A turn with none recorded (scheduled, task delivery,
    /// follow-up) follows the instance's current session. Released by `forget_turn`, which `finish` calls.
    turn_sessions: Mutex<HashMap<String, SessionId>>,
    /// #155: where ends of `acks` instances are stored. Unset (tests, or before wiring) = every end takes the in-memory path.
    pool: std::sync::OnceLock<PgPool>,
    /// HA-D11 rule 0b (W32): the live-turn set whose owner admission gates the stored End. Unset (tests, or before wiring) = no gate.
    live: std::sync::OnceLock<Arc<crate::turn::live::LiveTurns>>,
    /// Row ends staged by `stage_end` for `acks` instances: `finish` writes the fenced `end` and the stored End in ONE transaction.
    staged_ends: Mutex<HashMap<String, (kubeclaw_store::fence::Fence, kubeclaw_store::turn::EndReason)>>,
    /// Turns whose staged end or admission was refused as fenced (read once by `take_end_fenced`).
    pub(super) fenced_ends: Mutex<HashSet<String>>,
    /// Active mode only (HA R9): every must-deliver frame goes through the outbox. Unset (single mode, tests) = today's paths, taken first.
    active: std::sync::OnceLock<Arc<ActiveOutbound>>,
}

/// Why `store_end` stored nothing.
pub(super) enum StoreEndError {
    /// The staged fence is stale: another owner or execution holds the row.
    Fenced,
    Other(anyhow::Error),
}

/// What `take_end_parts` releases about a turn at its terminal message.
pub(super) struct EndParts {
    pub(super) instance_id: String,
    pub(super) conversation_ref: String,
    consumed_secret: bool,
    pub(super) target: Option<SessionId>,
}

impl RegistryOutboundSink {
    pub fn new(registry: Arc<ConnectionRegistry>) -> Self {
        RegistryOutboundSink {
            pool: std::sync::OnceLock::new(),
            live: std::sync::OnceLock::new(),
            staged_ends: Mutex::new(HashMap::new()),
            fenced_ends: Mutex::new(HashSet::new()),
            active: std::sync::OnceLock::new(),
            registry,
            turn_instances: Mutex::new(HashMap::new()),
            start_meta: Mutex::new(HashMap::new()),
            turn_conversations: Mutex::new(HashMap::new()),
            consumed: Mutex::new(Default::default()),
            turn_sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Gives the sink the pool it stores `acks` instances' ends in. The first call wins; later ones are ignored.
    pub fn set_pool(&self, pool: PgPool) {
        let _ = self.pool.set(pool);
    }

    /// The outbox path, in active mode.
    pub fn active(&self) -> Option<&Arc<ActiveOutbound>> {
        self.active.get()
    }

    /// Switches the sink to the outbox delivery path (active mode, once at wiring); the first call wins.
    pub fn set_active(&self, active: Arc<ActiveOutbound>) {
        let _ = self.active.set(active);
    }

    /// Gives the sink the live-turn set whose owner admission gates a live turn's stored End (W32). The first call wins.
    pub fn set_live_turns(&self, live: Arc<crate::turn::live::LiveTurns>) {
        let _ = self.live.set(live);
    }

    /// Owner admission immediately before the End is enqueued: `false` when the live turn was fenced or its lease clock is stale. A turn
    /// with no live registration (recovery's End of a row it took over, W32b) passes.
    fn admits_end(&self, turn_id: &str) -> bool {
        let Some(live) = self.live.get() else { return true };
        live.admit(turn_id, Some(live.announced_epoch(turn_id))) != crate::turn::live::Admission::Fenced
    }

    /// Writes the stored End. With a staged row end (`stage_end`) the fenced `end` and the `enqueue` are ONE transaction: both commit or
    /// neither does (a crash leaves the row `running` for recovery, which resends nothing it could lose), and a stale fence stores no End.
    async fn store_end(
        &self,
        pool: &PgPool,
        instance_id: &str,
        turn_id: &str,
        conversation_ref: &str,
        frame: &[u8],
        staged: Option<(kubeclaw_store::fence::Fence, kubeclaw_store::turn::EndReason)>,
    ) -> Result<EnqueueOutcome, StoreEndError> {
        let Some((fence, reason)) = staged else {
            return kubeclaw_store::channel_outbound::enqueue(pool, instance_id, turn_id, conversation_ref, frame)
                .await
                .map_err(StoreEndError::Other);
        };
        let mut tx = self.fenced_end_tx(pool, &fence, reason).await?;
        let outcome = kubeclaw_store::channel_outbound::enqueue(&mut *tx, instance_id, turn_id, conversation_ref, frame)
            .await
            .map_err(StoreEndError::Other)?;
        if outcome == EnqueueOutcome::Stored {
            tx.commit().await.map_err(|e| StoreEndError::Other(e.into()))?;
        }
        // Not stored (no conversation): the transaction rolls back on drop and the row ends through the turn's own fallback.
        Ok(outcome)
    }

    /// Opens a transaction holding the turn row's fenced `end`: the caller stores the End in it and commits, or drops it (a rollback).
    pub(super) async fn fenced_end_tx(
        &self,
        pool: &PgPool,
        fence: &kubeclaw_store::fence::Fence,
        reason: kubeclaw_store::turn::EndReason,
    ) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, StoreEndError> {
        let mut tx = pool.begin().await.map_err(|e| StoreEndError::Other(e.into()))?;
        match kubeclaw_store::turn::end(&mut *tx, fence, reason).await {
            Ok(_) => Ok(tx),
            Err(kubeclaw_store::fence::FenceError::Fenced) => Err(StoreEndError::Fenced),
            // A timeout is only fenced when the row says so; the transaction is dropped (rolled back) either way.
            Err(e @ kubeclaw_store::fence::FenceError::TimedOut(_)) => {
                drop(tx);
                Err(match kubeclaw_store::fence::settle_timeout(pool, fence, e).await {
                    kubeclaw_store::fence::FenceError::Db(e) => StoreEndError::Other(e.into()),
                    _ => StoreEndError::Fenced,
                })
            }
            Err(kubeclaw_store::fence::FenceError::Db(e)) => Err(StoreEndError::Other(e.into())),
        }
    }

    /// Records how `turn_id`'s Start is to be correlated; read (not consumed) by `send_start`, so a repeated Start
    /// from the turn loop carries the same fields. Released by `finish` or `forget_turn`.
    pub fn set_start_meta(&self, turn_id: &str, meta: StartMeta) {
        self.start_meta
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), meta);
    }

    /// Marks the turn as the reply to an Inbound intercepted as `/secret` (consumed, refused or unconfigured): its Start
    /// and End carry `inbound_consumed_secret` so the adapter can delete its stored copy.
    pub fn mark_consumed_secret(&self, turn_id: &str) {
        self.consumed.lock().unwrap().insert(turn_id.to_string());
    }

    fn is_consumed_secret(&self, turn_id: &str) -> bool {
        self.consumed.lock().unwrap().contains(turn_id)
    }

    /// Marks the turn's Start `queued` (accepted, waiting behind a running turn on its conversation).
    pub fn mark_queued(&self, turn_id: &str) {
        if let Some(m) = self.start_meta.lock().unwrap().get_mut(turn_id) {
            m.queued = true;
        }
    }

    /// Whether this process holds a live session of the channel instance (the claim preference of dead-owner recovery).
    pub fn has_session(&self, instance_id: &str) -> bool {
        self.registry.has_session(instance_id)
    }

    /// Whether the instance's adapter declared `acks` (its Ends are stored in `channel_outbound`).
    pub fn instance_acks(&self, instance_id: &str) -> bool {
        self.registry.instance_acks(instance_id)
    }

    /// docs/specs/2026-11-30-v2-durable-turns.md T7: the End of a turn another process started and recovery ended. Binds the turn to
    /// `instance_id`, records `conversation_ref` (from the turn row; no Start of this process ever recorded it) and calls the ordinary
    /// terminal step [`Self::finish`]: an `acks` instance stores the End in `channel_outbound` (resent on attach), any other buffers
    /// it, and a turn whose conversation has no row takes the existing no-conversation best-effort path.
    pub async fn end_recovered(
        &self,
        instance_id: &str,
        turn_id: &str,
        conversation_ref: &str,
        error: WireError,
    ) -> RouteOutcome {
        self.registry.ensure_instance(instance_id);
        self.bind_turn(turn_id, instance_id);
        self.turn_conversations
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), conversation_ref.to_string());
        self.finish(turn_id, "", Some(error), OutboundRich::default()).await
    }

    /// Binds a RESUMED turn (turn resume T3) to its instance. A resumed turn runs in a process that may not have seen the adapter attach
    /// yet, so the instance is made known to the registry first (as [`Self::end_recovered`] does); without it the turn's End finds no
    /// instance entry (`UnknownInstance`) and is dropped instead of buffered or stored for the next attach (HA R7 carry a).
    pub fn bind_resumed(&self, turn_id: &str, instance_id: &str) {
        self.registry.ensure_instance(instance_id);
        self.bind_turn(turn_id, instance_id);
    }

    /// Drops a turn's recorded Start fields; for turns that ended without a terminal message through the sink.
    pub fn forget_turn(&self, turn_id: &str) {
        self.start_meta.lock().unwrap().remove(turn_id);
        self.turn_conversations.lock().unwrap().remove(turn_id);
        self.consumed.lock().unwrap().remove(turn_id);
        self.turn_sessions.lock().unwrap().remove(turn_id);
        self.staged_ends.lock().unwrap().remove(turn_id);
        self.fenced_ends.lock().unwrap().remove(turn_id);
        if let Some(active) = self.active.get() {
            active.streams.release(turn_id);
        }
    }

    pub(super) fn target_of(&self, turn_id: &str) -> Option<SessionId> {
        self.turn_sessions.lock().unwrap().get(turn_id).copied()
    }

    /// Where a best-effort frame of `turn_id` goes. Single mode: the turn's pin. Active mode: only the local session that took the turn's
    /// Start (plan decision 5); until then, and when another replica took it, nothing streams.
    fn stream_target(&self, turn_id: &str) -> StreamTarget {
        match self.active.get() {
            Some(active) => active.streams.target(turn_id),
            None => StreamTarget::Route(self.target_of(turn_id)),
        }
    }

    /// Did the session this turn is pinned to (else the instance's current features) declare `Features.redaction`?
    pub fn redaction_declared_for_turn(&self, turn_id: &str, instance_id: &str) -> bool {
        self.registry
            .features_for(instance_id, self.target_of(turn_id))
            .map(|f| f.redaction)
            .unwrap_or(false)
    }

    /// [`Self::redaction_declared_for_turn`] for the caller that can wait: in active mode the declared `redaction` of the session the turn's
    /// frames are sent to (the session it arrived on while alive, else the instance's current session), wherever it is.
    pub async fn redaction_declared_for_turn_for(&self, turn_id: &str, instance_id: &str) -> bool {
        match self.active.get() {
            Some(active) => self
                .turn_features_active(active, turn_id, instance_id)
                .await
                .is_some_and(|f| f.redaction),
            None => self.redaction_declared_for_turn(turn_id, instance_id),
        }
    }

    /// The Start frame of `turn_id` (recording its conversation), its instance and pinned session; `None` = never bound.
    pub(super) fn shape_start(&self, turn_id: &str, conversation_ref: &str) -> Option<(String, OutboundStart, Option<SessionId>)> {
        let instance_id = self.instance_for(turn_id)?;
        self.turn_conversations
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), conversation_ref.to_string());
        let meta = self
            .start_meta
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_else(StartMeta::unsolicited);
        let start = OutboundStart {
            turn_id: turn_id.to_string(),
            conversation_ref: conversation_ref.to_string(),
            idempotency_key: meta.idempotency_key,
            native_message_id: meta.native_message_id,
            origin: meta.origin as i32,
            inbound_consumed_secret: self.is_consumed_secret(turn_id),
            queued: meta.queued,
        };
        Some((instance_id, start, self.target_of(turn_id)))
    }

    pub(super) fn instance_for(&self, turn_id: &str) -> Option<String> {
        self.turn_instances.lock().unwrap().get(turn_id).cloned()
    }

    /// Best-effort `Redact` of the message a `/secret` command arrived in, to the turn's pinned session. Declared-only (an
    /// adapter that did not declare the feature never receives the frame). The caller ignores the outcome: redaction never
    /// gates storage.
    pub async fn send_redact(
        &self,
        turn_id: &str,
        instance_id: &str,
        conversation_ref: &str,
        native_message_id: &str,
    ) -> RouteOutcome {
        if let Some(active) = self.active.get() {
            let origin = active.origin_of(self.target_of(turn_id));
            return self.redact_active(active, instance_id, conversation_ref, native_message_id, origin).await;
        }
        if !self.redaction_declared_for_turn(turn_id, instance_id) {
            return RouteOutcome::Dropped;
        }
        self.registry.route_redact_to(
            instance_id,
            Redact {
                conversation_ref: conversation_ref.to_string(),
                native_message_id: native_message_id.to_string(),
            },
            self.target_of(turn_id),
        )
    }
}

#[async_trait::async_trait]
impl OutboundSink for RegistryOutboundSink {
    fn stage_end(&self, turn_id: &str, fence: kubeclaw_store::fence::Fence, reason: kubeclaw_store::turn::EndReason) -> bool {
        let Some(instance) = self.instance_for(turn_id) else { return false };
        if self.pool.get().is_none() || !self.registry.instance_acks(&instance) {
            return false;
        }
        self.staged_ends.lock().unwrap().insert(turn_id.to_string(), (fence, reason));
        true
    }

    fn take_end_fenced(&self, turn_id: &str) -> bool {
        self.fenced_ends.lock().unwrap().remove(turn_id)
    }

    /// Must be called before the turn this `turn_id` belongs to starts
    /// producing any outbound message -- see `channel::mod`'s
    /// `handle_inbound` and `schedule::fire_one`, its two callers.
    fn bind_turn(&self, turn_id: &str, instance_id: &str) {
        self.turn_instances
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), instance_id.to_string());
    }

    fn instance_acks(&self, instance_id: &str) -> bool {
        RegistryOutboundSink::instance_acks(self, instance_id)
    }

    fn release_turn(&self, turn_id: &str) {
        self.turn_instances.lock().unwrap().remove(turn_id);
        self.forget_turn(turn_id);
    }

    fn pin_turn(&self, turn_id: &str, session: SessionId) {
        self.turn_sessions
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), session);
    }

    fn has_session(&self, instance_id: &str) -> bool {
        self.registry.has_session(instance_id)
    }

    async fn session_here(&self, instance_id: &str) -> bool {
        match self.active.get() {
            Some(active) => active.session_here(instance_id).await,
            None => self.registry.has_session(instance_id),
        }
    }

    async fn session_place(&self, instance_id: &str) -> crate::turn::SessionPlace {
        match self.active.get() {
            Some(active) => active.session_place(instance_id).await,
            None if self.registry.has_session(instance_id) => crate::turn::SessionPlace::Here,
            None => crate::turn::SessionPlace::Nowhere,
        }
    }

    async fn may_fire_schedule(&self, instance_id: &str, due_since: chrono::DateTime<chrono::Utc>) -> bool {
        match self.active.get() {
            Some(active) => active.may_fire_schedule(instance_id, due_since).await,
            None => true,
        }
    }

    fn accepts_attachments(&self, turn_id: &str, instance_id: &str) -> bool {
        self.registry
            .features_for(instance_id, self.target_of(turn_id))
            .is_some_and(|f| f.attachments)
    }

    async fn end_is_stored(&self, instance_id: &str, turn_id: &str) -> bool {
        match self.active.get() {
            Some(active) => active.end_stored(instance_id, turn_id).await,
            None => false,
        }
    }

    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()> {
        if let Some(active) = self.active.get() {
            self.start_active(active, turn_id, conversation_ref).await;
            return Ok(());
        }
        if let Some((instance_id, start, target)) = self.shape_start(turn_id, conversation_ref) {
            self.registry.route_start_to(&instance_id, start, target);
        }
        Ok(())
    }

    async fn presence_enabled_for(&self, turn_id: &str) -> bool {
        match (self.active.get(), self.instance_for(turn_id)) {
            (Some(active), Some(instance)) => self
                .turn_features_active(active, turn_id, &instance)
                .await
                .is_some_and(|f| f.presence),
            _ => self.presence_enabled(turn_id),
        }
    }

    async fn declared_features_for(&self, turn_id: &str) -> Option<Features> {
        match self.active.get() {
            Some(active) => {
                let instance = self.instance_for(turn_id)?;
                self.turn_features_active(active, turn_id, &instance).await
            }
            None => self.declared_features(turn_id),
        }
    }

    async fn accepts_attachments_for(&self, turn_id: &str, instance_id: &str) -> bool {
        match self.active.get() {
            Some(active) => self
                .turn_features_active(active, turn_id, instance_id)
                .await
                .is_some_and(|f| f.attachments),
            None => self.accepts_attachments(turn_id, instance_id),
        }
    }

    fn presence_enabled(&self, turn_id: &str) -> bool {
        self.instance_for(turn_id).is_some_and(|i| {
            self.registry
                .features_for(&i, self.target_of(turn_id))
                .is_some_and(|f| f.presence)
        })
    }

    async fn send_presence(&self, turn_id: &str, typing: bool) -> anyhow::Result<()> {
        let Some(instance_id) = self.instance_for(turn_id) else {
            return Ok(());
        };
        let StreamTarget::Route(target) = self.stream_target(turn_id) else {
            return Ok(());
        };
        if !self
            .registry
            .features_for(&instance_id, target)
            .is_some_and(|f| f.presence)
        {
            return Ok(());
        }
        let conversation_ref = self
            .turn_conversations
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_default();
        self.registry.route_presence_to(
            &instance_id,
            kubeclaw_proto::channel::Presence {
                conversation_ref,
                typing,
                turn_id: turn_id.to_string(),
            },
            target,
        );
        Ok(())
    }

    fn declared_features(&self, turn_id: &str) -> Option<Features> {
        let instance_id = self.instance_for(turn_id)?;
        self.registry.features_for(&instance_id, self.target_of(turn_id))
    }

    async fn send_tool_activity(&self, turn_id: &str, level: kubeclaw_store::ToolLevel, event: kubeclaw_proto::channel::ToolActivityEvent) {
        let Some(instance_id) = self.instance_for(turn_id) else {
            return;
        };
        let StreamTarget::Route(target) = self.stream_target(turn_id) else {
            return;
        };
        self.registry.route_tool_activity_to(&instance_id, event, level, target);
    }

    async fn send_thinking(&self, turn_id: &str, frame: kubeclaw_proto::channel::ThinkingDelta) {
        let Some(instance_id) = self.instance_for(turn_id) else {
            return;
        };
        let StreamTarget::Route(target) = self.stream_target(turn_id) else {
            return;
        };
        self.registry.route_thinking_to(&instance_id, frame, target);
    }

    async fn send_chunk(&self, turn_id: &str, text_delta: &str) -> anyhow::Result<()> {
        if let Some(instance_id) = self.instance_for(turn_id) {
            // Architecture spec §6.1: a channel that declared `streaming:
            // false` receives one buffered `OutboundEnd` rather than each
            // adapter faking it. Suppressing here rather than in every
            // adapter is the whole point of the declaration -- otherwise
            // each adapter reimplements the same discard, and any that
            // forgets leaks chunks to a channel that cannot render them.
            //
            // Nothing is buffered: `send_end` already carries the full
            // text, so dropping the deltas loses nothing.
            //
            // Note `features()` had NO production caller before this --
            // `ConnectionRegistry` recorded what every channel negotiated
            // and then no code ever asked. That is exactly how this stayed
            // dead through M2a while looking implemented.
            let StreamTarget::Route(target) = self.stream_target(turn_id) else {
                return Ok(());
            };
            let streams = self
                .registry
                .features_for(&instance_id, target)
                .map(|f| f.streaming)
                // An instance we have no features for is one we never saw a
                // `Register` from. Defaulting to "stream" matches the
                // pre-existing behaviour for that case and keeps this change
                // strictly about channels that explicitly said `false`.
                .unwrap_or(true);
            if !streams {
                return Ok(());
            }
            self.registry.route_chunk_to(
                &instance_id,
                OutboundChunk {
                    turn_id: turn_id.to_string(),
                    text_delta: text_delta.to_string(),
                },
                target,
            );
        }
        Ok(())
    }

    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
        rich: OutboundRich,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(self
            .finish(
                turn_id,
                text,
                error.map(|message| WireError {
                    code: crate::turn::TURN_ERROR_CODE.to_string(),
                    message,
                }),
                rich,
            )
            .await)
    }

    async fn send_end_coded(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
    ) -> anyhow::Result<RouteOutcome> {
        self.send_end_coded_with_failures(turn_id, code, message, Vec::new())
            .await
    }

    async fn send_end_coded_with_failures(
        &self,
        turn_id: &str,
        code: &str,
        message: &str,
        tool_failures: Vec<kubeclaw_proto::channel::ToolFailure>,
    ) -> anyhow::Result<RouteOutcome> {
        Ok(self
            .finish(
                turn_id,
                "",
                Some(WireError {
                    code: code.to_string(),
                    message: message.to_string(),
                }),
                OutboundRich {
                    tool_failures,
                    ..Default::default()
                },
            )
            .await)
    }

    /// Spec 4.4: Start + End on `fresh_turn_id`, live only (`route_end_unbuffered_to`, never `channel_outbound`), pinned to
    /// the session the running turn arrived on. The running turn's own bindings are untouched.
    async fn send_ephemeral_reply(
        &self,
        running_turn_id: &str,
        fresh_turn_id: &str,
        conversation_ref: &str,
        text: &str,
    ) -> RouteOutcome {
        let Some(instance_id) = self.instance_for(running_turn_id) else {
            return RouteOutcome::UnknownInstance;
        };
        if let Some(active) = self.active.get() {
            let origin = active.origin_of(self.target_of(running_turn_id));
            return self.ephemeral_reply_active(active, &instance_id, fresh_turn_id, conversation_ref, text, origin).await;
        }
        // Cheap early out (no state to set up when nobody is attached); correctness does not rely on it, the Start below
        // is unbuffered.
        if !self.registry.has_session(&instance_id) {
            return RouteOutcome::Dropped;
        }
        let target = self.target_of(running_turn_id);
        self.bind_turn(fresh_turn_id, &instance_id);
        if let Some(session) = target {
            self.pin_turn(fresh_turn_id, session);
        }
        self.set_start_meta(
            fresh_turn_id,
            StartMeta {
                idempotency_key: String::new(),
                native_message_id: String::new(),
                origin: OutboundOrigin::OriginReply,
                queued: false,
            },
        );
        // Live only: unbuffered, so a session that vanished since the check above leaves no Start to replay later.
        if let Some((instance_id, start, target)) = self.shape_start(fresh_turn_id, conversation_ref) {
            self.registry.route_start_unbuffered_to(&instance_id, start, target);
        }
        // Releases the fresh turn's instance binding and state (`forget_turn`).
        let Some(parts) = self.take_end_parts(fresh_turn_id) else {
            return RouteOutcome::UnknownInstance;
        };
        let features = self
            .registry
            .features_for(&instance_id, parts.target)
            .unwrap_or_default();
        let end = Self::shape_end(fresh_turn_id, text, None, OutboundRich::default(), &parts);
        let end = apply_features(end, &features);
        self.registry.route_end_unbuffered_to(&instance_id, end, parts.target)
    }

    fn approvals_enabled(&self, running_turn_id: &str) -> bool {
        self.instance_for(running_turn_id).is_some_and(|i| {
            self.registry
                .features_for(&i, self.target_of(running_turn_id))
                .is_some_and(|f| f.approvals)
        })
    }

    async fn approvals_enabled_for(&self, running_turn_id: &str) -> bool {
        match self.active.get() {
            Some(active) => self.approvals_enabled_active(active, running_turn_id).await,
            None => self.approvals_enabled(running_turn_id),
        }
    }

    /// Spec 4.4: one `ApprovalRequest` frame, live only, pinned to the session the running turn arrived on. A frame has no
    /// turn binding to set up or release, so `fresh_turn_id` is unused.
    async fn send_approval_request(
        &self,
        running_turn_id: &str,
        fresh_turn_id: &str,
        msg: kubeclaw_proto::channel::ApprovalRequest,
    ) -> RouteOutcome {
        let _ = fresh_turn_id;
        let Some(instance_id) = self.instance_for(running_turn_id) else {
            return RouteOutcome::UnknownInstance;
        };
        if let Some(active) = self.active.get() {
            return self.approval_request_active(active, &instance_id, running_turn_id, msg).await;
        }
        self.registry
            .route_approval_request_to(&instance_id, msg, self.target_of(running_turn_id))
    }

    async fn send_approval_resolved(&self, running_turn_id: &str, msg: kubeclaw_proto::channel::ApprovalResolved) {
        let Some(instance_id) = self.instance_for(running_turn_id) else {
            return;
        };
        if let Some(active) = self.active.get() {
            self.approval_resolved_active(active, &instance_id, running_turn_id, msg).await;
            return;
        }
        self.registry
            .route_approval_resolved_to(&instance_id, msg, self.target_of(running_turn_id));
    }
}

impl RegistryOutboundSink {
    /// Releases the turn's bindings at its terminal message (so a second End for the same turn is unroutable: one End
    /// by construction). `None` = never bound.
    fn take_end_parts(&self, turn_id: &str) -> Option<EndParts> {
        // Released here, not resolved via `instance_for`: this is the turn's terminal message, so there is nothing
        // left for this `turn_id` to route after it -- leaving the entry behind would leak one map entry per turn.
        let instance_id = self.turn_instances.lock().unwrap().remove(turn_id);
        let conversation_ref = self
            .turn_conversations
            .lock()
            .unwrap()
            .get(turn_id)
            .cloned()
            .unwrap_or_default();
        let consumed_secret = self.is_consumed_secret(turn_id);
        // read BEFORE `forget_turn` releases the pin
        let target = self.target_of(turn_id);
        self.forget_turn(turn_id);
        // Never bound (e.g. `bind_turn` was never called) has no instance to route to: the same "nothing received
        // this" fact `UnknownInstance` names on the registry's side.
        instance_id.map(|instance_id| EndParts {
            instance_id,
            conversation_ref,
            consumed_secret,
            target,
        })
    }

    /// Builds the End with its rich content intact. An error end drops attachments and links whatever the caller passed
    /// (spec §6.3) but keeps `tool_failures`. The declared `Features` gate (`apply_features`) is applied separately, at
    /// send time.
    fn shape_end(
        turn_id: &str,
        text: &str,
        error: Option<WireError>,
        rich: OutboundRich,
        parts: &EndParts,
    ) -> OutboundEnd {
        let rich = if error.is_some() {
            OutboundRich {
                tool_failures: rich.tool_failures,
                ..Default::default()
            }
        } else {
            rich
        };
        OutboundEnd {
            turn_id: turn_id.to_string(),
            text: text.to_string(),
            attachments: rich.attachments,
            error,
            consulted_links: rich.consulted_links,
            inbound_consumed_secret: parts.consumed_secret,
            conversation_ref: parts.conversation_ref.clone(),
            tool_failures: rich.tool_failures,
        }
    }

    /// The shared terminal step: releases the turn's binding, gates rich content by the declared `Features`, routes.
    /// For an instance whose adapter declared `acks` the end is stored first, with its rich content intact (#155,
    /// spec §6); the gate is then applied by the registry per destination session.
    async fn finish(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<WireError>,
        rich: OutboundRich,
    ) -> RouteOutcome {
        // Taken before the parts: releasing the turn's binding (`forget_turn`) drops everything staged for it.
        let staged = self.staged_ends.lock().unwrap().remove(turn_id);
        let Some(parts) = self.take_end_parts(turn_id) else {
            return RouteOutcome::UnknownInstance;
        };
        let instance_id = parts.instance_id.as_str();
        // W32: owner admission before the End leaves this process, a stored one (first-frame-wins `enqueue`: a fenced zombie's End must
        // never land ahead of the new owner's) and a live one alike.
        if !self.admits_end(turn_id) {
            tracing::warn!(instance_id, turn_id, "a fenced turn's End was not sent: this process no longer owns the turn");
            self.fenced_ends.lock().unwrap().insert(turn_id.to_string());
            return RouteOutcome::Dropped;
        }
        let pinned_features = || {
            self.registry
                .features_for(instance_id, parts.target)
                .unwrap_or_default()
        };
        let end = Self::shape_end(turn_id, text, error, rich, &parts);
        if let Some(active) = self.active.get() {
            return self.finish_active(active, turn_id, &parts, end, staged).await;
        }
        let store_in = self
            .pool
            .get()
            .filter(|_| self.registry.instance_acks(instance_id));
        let Some(pool) = store_in else {
            let end = apply_features(end, &pinned_features());
            return self.registry.route_end_to(instance_id, end, parts.target);
        };
        let frame = end.encode_to_vec();
        let stored = match self.store_end(pool, instance_id, turn_id, &parts.conversation_ref, &frame, staged).await {
            Ok(outcome) => Ok(outcome),
            Err(StoreEndError::Fenced) => {
                tracing::warn!(instance_id, turn_id, "a fenced turn's End was not stored: another process holds the turn row");
                self.fenced_ends.lock().unwrap().insert(turn_id.to_string());
                return RouteOutcome::Dropped;
            }
            Err(StoreEndError::Other(e)) => Err(e),
        };
        match stored {
            Ok(EnqueueOutcome::Stored) => {
                // Accepted race: the row is inserted with `next_resend_at = now()`, and `mark_sent_by_turn` below runs
                // only after the live send. A resend tick landing in that window resends the End just sent, so an
                // adapter can occasionally see the same End twice right after it was first sent (it dedupes by turn_id).
                let outcome = self.registry.route_stored_end(instance_id, end, parts.target);
                if outcome == RouteOutcome::Delivered {
                    // A live send counts as a send: back the resend worker off from it.
                    if let Err(e) = kubeclaw_store::channel_outbound::mark_sent_by_turn(
                        pool,
                        instance_id,
                        turn_id,
                    )
                    .await
                    {
                        tracing::warn!(error = %e, instance_id, turn_id, "recording a live end send failed");
                    }
                }
                outcome
            }
            Ok(EnqueueOutcome::NoConversation) => self.route_unstored_end(instance_id, turn_id, end, parts.target),
            Err(e) => {
                tracing::warn!(error = %e, instance_id, turn_id, "storing a channel end failed; using the in-memory path");
                self.route_end_in_memory(instance_id, end, parts.target)
            }
        }
    }

    /// An End that is not durable by design (refusal, duplicate or auth-refusal end for a conversation that was never created, or an
    /// erased one): live to the originating session if any, else dropped.
    pub(super) fn route_unstored_end(&self, instance_id: &str, turn_id: &str, end: OutboundEnd, target: Option<SessionId>) -> RouteOutcome {
        let features = self.registry.features_for(instance_id, target).unwrap_or_default();
        let outcome = self
            .registry
            .route_end_unbuffered_to(instance_id, apply_features(end, &features), target);
        if outcome == RouteOutcome::Dropped {
            tracing::debug!(
                instance_id,
                turn_id,
                "end of a conversation with no stored state dropped: no live session"
            );
        }
        outcome
    }

    /// The in-memory path of an End whose store failed: delivered live or buffered for the next attach.
    pub(super) fn route_end_in_memory(&self, instance_id: &str, end: OutboundEnd, target: Option<SessionId>) -> RouteOutcome {
        let features = self.registry.features_for(instance_id, target).unwrap_or_default();
        self.registry
            .route_end_to(instance_id, apply_features(end, &features), target)
    }
}

/// Spec §6.3 / R8: the ONE place declared Features decide what extras a channel receives. No recorded features == none
/// declared (fail closed). Attachments the session cannot take become a note appended to the text; links are dropped
/// unless `consulted_links` was declared; tool failures are dropped unless `tool_events` was declared.
pub(super) fn apply_features(mut end: OutboundEnd, features: &Features) -> OutboundEnd {
    if !end.attachments.is_empty() && !features.attachments {
        let note = no_attachments_note(end.attachments.len());
        end.attachments.clear();
        end.text = append_note(&end.text, &note);
    }
    if !features.consulted_links {
        end.consulted_links.clear();
    }
    if !features.tool_events {
        end.tool_failures.clear();
    }
    end
}

/// The note alone when there is no text, else the text, a blank line, the note.
fn append_note(text: &str, note: &str) -> String {
    if text.is_empty() {
        note.to_string()
    } else {
        format!("{text}\n\n{note}")
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_task_output_ref_becomes_the_not_shown_note_when_the_channel_does_not_declare_attachments() {
        let r = kubeclaw_proto::channel::AttachmentRef {
            uri: "blob:sha256:aa".into(),
            name: "output.txt".into(),
            mime: "text/plain".into(),
            size: 9,
            sha256: "aa".into(),
        };
        let end = OutboundEnd { turn_id: "t".into(), text: "scan done".into(), attachments: vec![r.clone()], ..Default::default() };
        let stripped = apply_features(end.clone(), &features()); // attachments: false
        assert!(stripped.attachments.is_empty());
        assert!(stripped.text.starts_with("scan done\n\n") && stripped.text.ends_with(&no_attachments_note(1)), "{}", stripped.text);
        let kept = apply_features(end, &Features { attachments: true, ..features() });
        assert_eq!(kept.attachments, vec![r], "positive control: a declaring channel gets the ref");
    }
    use super::*;
    use kubeclaw_proto::channel::{coordinator_msg::Payload as CoordinatorPayload, Features};
    use tokio::sync::mpsc;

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

    #[tokio::test]
    async fn routes_a_turns_messages_to_the_instance_it_was_bound_to() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );

        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("turn-1", "chan-1");
        sink.send_start("turn-1", "conv-a").await.unwrap();
        sink.send_chunk("turn-1", "hello").await.unwrap();
        sink.send_end("turn-1", "hello world", None, OutboundRich::default())
            .await
            .unwrap();

        let mut kinds = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            match msg.unwrap().payload {
                Some(CoordinatorPayload::OutboundStart(_)) => kinds.push("start"),
                Some(CoordinatorPayload::OutboundChunk(_)) => kinds.push("chunk"),
                Some(CoordinatorPayload::OutboundEnd(e)) => {
                    assert_eq!(e.text, "hello world");
                    kinds.push("end")
                }
                _ => {}
            }
        }
        assert_eq!(kinds, vec!["start", "chunk", "end"]);
    }

    fn first_start(
        rx: &mut mpsc::Receiver<Result<kubeclaw_proto::channel::CoordinatorMsg, tonic::Status>>,
    ) -> OutboundStart {
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::OutboundStart(s)) => s,
            other => panic!("expected a Start, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_marked_turn_stamps_start_and_end_and_an_unmarked_turn_neither() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".into(), features(), tx, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        for (turn, marked) in [("t-secret", true), ("t-plain", false)] {
            sink.bind_turn(turn, "chan-1");
            sink.set_start_meta(turn, StartMeta::reply("k", "n"));
            if marked {
                sink.mark_consumed_secret(turn);
            }
            sink.send_start(turn, "conv").await.unwrap();
            sink.send_end(turn, "ack", None, OutboundRich::default())
                .await
                .unwrap();
            let start = first_start(&mut rx);
            let end = match rx.try_recv().unwrap().unwrap().payload {
                Some(CoordinatorPayload::OutboundEnd(e)) => e,
                o => panic!("{o:?}"),
            };
            assert_eq!(
                (start.inbound_consumed_secret, end.inbound_consumed_secret),
                (marked, marked),
                "{turn}"
            );
        }
    }

    #[tokio::test]
    async fn the_flag_survives_buffering_while_the_adapter_is_away_and_is_replayed_on_both_frames()
    {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx0, rx0) = mpsc::channel(1);
        let token = registry.attach("chan-1".into(), features(), tx0, "h".into());
        registry.disconnect("chan-1", &token);
        drop(rx0);
        let sink = RegistryOutboundSink::new(registry.clone());
        sink.bind_turn("t1", "chan-1");
        sink.set_start_meta("t1", StartMeta::reply("k", "n"));
        sink.mark_consumed_secret("t1");
        sink.send_start("t1", "conv").await.unwrap();
        sink.send_end("t1", "ack", None, OutboundRich::default())
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".into(), features(), tx, "h".into());
        assert!(
            first_start(&mut rx).inbound_consumed_secret,
            "the replayed Start carries the flag"
        );
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::OutboundEnd(e)) => {
                assert!(e.inbound_consumed_secret, "the replayed End carries it too")
            }
            o => panic!("{o:?}"),
        }
    }

    #[tokio::test]
    async fn a_turn_with_recorded_meta_starts_as_a_reply_and_one_without_starts_unsolicited() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".to_string(), features(), tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);

        sink.bind_turn("t-reply", "chan-1");
        sink.set_start_meta("t-reply", StartMeta::reply("key-1", "$evt"));
        sink.mark_queued("t-reply");
        sink.send_start("t-reply", "conv").await.unwrap();
        let s = first_start(&mut rx);
        assert_eq!(
            (
                s.idempotency_key.as_str(),
                s.native_message_id.as_str(),
                s.queued
            ),
            ("key-1", "$evt", true)
        );
        assert_eq!(s.origin, OutboundOrigin::OriginReply as i32);

        sink.bind_turn("t-follow", "chan-1");
        sink.send_start("t-follow", "conv").await.unwrap();
        let s = first_start(&mut rx);
        assert_eq!(s.origin, OutboundOrigin::OriginUnsolicited as i32);
        assert_eq!(
            (
                s.idempotency_key.as_str(),
                s.native_message_id.as_str(),
                s.queued
            ),
            ("", "", false)
        );
    }

    #[tokio::test]
    async fn the_terminal_end_releases_the_recorded_start_meta() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(8);
        registry.attach("chan-1".to_string(), features(), tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan-1");
        sink.set_start_meta("t", StartMeta::reply("k", ""));
        sink.send_end("t", "x", None, OutboundRich::default())
            .await
            .unwrap();
        assert!(sink.start_meta.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unbound_turn_id_routes_nowhere_instead_of_panicking() {
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = RegistryOutboundSink::new(registry);
        // Never bound -- must be a quiet no-op, not a panic on an
        // unwrap()'d missing map entry.
        sink.send_end("turn-never-bound", "text", None, OutboundRich::default())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_end_releases_the_binding_so_the_map_does_not_grow_unbounded() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(8);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );

        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("turn-1", "chan-1");
        sink.send_end("turn-1", "done", None, OutboundRich::default())
            .await
            .unwrap();
        assert!(sink.instance_for("turn-1").is_none());
    }

    /// Every End constructor stamps the turn's conversation (recorded at Start); with no Start there is nothing to stamp.
    #[tokio::test]
    async fn every_end_constructor_carries_the_conversation_ref_from_the_start() {
        for which in 0..3 {
            let registry = Arc::new(ConnectionRegistry::new());
            let (tx, mut rx) = mpsc::channel(8);
            registry.attach("chan-1".to_string(), features(), tx, "h".to_string());
            let sink = RegistryOutboundSink::new(registry);
            sink.bind_turn("t", "chan-1");
            sink.send_start("t", "conv-a").await.unwrap();
            match which {
                0 => sink
                    .send_end("t", "x", None, OutboundRich::default())
                    .await
                    .map(|_| ()),
                1 => sink
                    .send_end("t", "", Some("boom".into()), OutboundRich::default())
                    .await
                    .map(|_| ()),
                _ => sink.send_end_coded("t", "c", "m").await.map(|_| ()),
            }
            .unwrap();
            let _start = rx.try_recv().unwrap();
            assert_eq!(
                next_end(&mut rx).conversation_ref,
                "conv-a",
                "constructor {which}"
            );
            assert!(
                sink.turn_conversations.lock().unwrap().is_empty(),
                "released"
            );
        }
        // No Start: the End is still sent, with an empty ref.
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".to_string(), features(), tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan-1");
        sink.send_end("t", "x", None, OutboundRich::default())
            .await
            .unwrap();
        assert_eq!(next_end(&mut rx).conversation_ref, "");
    }

    use kubeclaw_proto::channel::{AttachmentRef, Link};

    fn rich_fixture() -> OutboundRich {
        OutboundRich {
            attachments: vec![
                AttachmentRef {
                    uri: format!("blob:sha256:{}", "a".repeat(64)),
                    name: String::new(),
                    mime: "image/png".into(),
                    size: 3,
                    sha256: "a".repeat(64),
                },
                AttachmentRef {
                    uri: format!("blob:sha256:{}", "b".repeat(64)),
                    name: String::new(),
                    mime: "text/plain".into(),
                    size: 5,
                    sha256: "b".repeat(64),
                },
            ],
            consulted_links: vec![Link {
                uri: "https://example.com/a".into(),
                title: "A".into(),
            }],
            ..Default::default()
        }
    }

    fn next_end(
        rx: &mut mpsc::Receiver<Result<kubeclaw_proto::channel::CoordinatorMsg, tonic::Status>>,
    ) -> OutboundEnd {
        loop {
            match rx
                .try_recv()
                .expect("an OutboundEnd was sent")
                .unwrap()
                .payload
            {
                Some(CoordinatorPayload::OutboundEnd(e)) => return e,
                _ => continue,
            }
        }
    }

    const NOTE: &str = "[2 attachment(s) not shown: this channel does not support attachments]";

    #[test]
    fn accepts_attachments_follows_the_declared_feature_and_an_unknown_instance_declares_nothing() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(8);
        registry.attach("with".to_string(), Features { attachments: true, ..features() }, tx, "h".to_string());
        let (tx, _rx2) = mpsc::channel(8);
        registry.attach("without".to_string(), Features { attachments: false, ..features() }, tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);
        assert!(sink.accepts_attachments("t", "with"));
        assert!(!sink.accepts_attachments("t", "without"));
        assert!(!sink.accepts_attachments("t", "unknown"));
    }

    /// The whole gating table: (attachments feature) x (links feature).
    #[tokio::test]
    async fn features_gate_attachments_links_and_the_note() {
        for (att, lnk) in [(false, false), (true, false), (false, true), (true, true)] {
            let registry = Arc::new(ConnectionRegistry::new());
            let (tx, mut rx) = mpsc::channel(8);
            registry.attach(
                "chan-1".to_string(),
                Features {
                    attachments: att,
                    consulted_links: lnk,
                    ..features()
                },
                tx,
                "h".to_string(),
            );
            let sink = RegistryOutboundSink::new(registry);
            sink.bind_turn("t", "chan-1");
            sink.send_end("t", "body", None, rich_fixture())
                .await
                .unwrap();
            let end = next_end(&mut rx);
            assert_eq!(end.attachments.len(), if att { 2 } else { 0 }, "att={att}");
            assert_eq!(
                end.consulted_links.len(),
                if lnk { 1 } else { 0 },
                "lnk={lnk}"
            );
            let want_text = if att {
                "body".to_string()
            } else {
                format!("body\n\n{NOTE}")
            };
            assert_eq!(end.text, want_text, "att={att}");
        }
    }

    #[tokio::test]
    async fn the_note_stands_alone_on_empty_text_and_is_absent_without_attachments() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach(
            "chan-1".into(),
            Features {
                attachments: false,
                ..features()
            },
            tx,
            "h".into(),
        );
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t1", "chan-1");
        sink.send_end("t1", "", None, rich_fixture()).await.unwrap();
        assert_eq!(next_end(&mut rx).text, NOTE);
        // Positive control: the same channel, no attachments => no note at all.
        sink.bind_turn("t2", "chan-1");
        sink.send_end("t2", "plain", None, OutboundRich::default())
            .await
            .unwrap();
        assert_eq!(next_end(&mut rx).text, "plain");
    }

    /// An error end DROPS rich content the caller passed (attachments, links and the note),
    /// on a channel that would otherwise receive all three.
    #[tokio::test]
    async fn an_error_end_drops_rich_content_and_adds_no_note() {
        for att in [true, false] {
            let registry = Arc::new(ConnectionRegistry::new());
            let (tx, mut rx) = mpsc::channel(8);
            registry.attach(
                "chan-1".into(),
                Features {
                    attachments: att,
                    consulted_links: true,
                    ..features()
                },
                tx,
                "h".into(),
            );
            let sink = RegistryOutboundSink::new(registry);
            sink.bind_turn("t", "chan-1");
            sink.send_end("t", "", Some("boom".into()), rich_fixture())
                .await
                .unwrap();
            let end = next_end(&mut rx);
            assert!(
                end.attachments.is_empty() && end.consulted_links.is_empty(),
                "att={att}"
            );
            assert_eq!(end.text, "", "no note on an error end (att={att})");
            assert_eq!(end.error.unwrap().message, "boom");
        }
        // Positive control: the same channel, same rich content, NO error: delivered.
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach(
            "chan-1".into(),
            Features {
                attachments: true,
                consulted_links: true,
                ..features()
            },
            tx,
            "h".into(),
        );
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t2", "chan-1");
        sink.send_end("t2", "ok", None, rich_fixture())
            .await
            .unwrap();
        let end = next_end(&mut rx);
        assert_eq!((end.attachments.len(), end.consulted_links.len()), (2, 1));
    }

    // R8's `unwrap_or_default()` on the instance's features is DEFENSIVE only:
    // an instance with no recorded features has never attached, so `route_end`
    // answers `UnknownInstance` and nothing is sent either way. A channel that
    // registered with `features` absent decodes to the all-false default, which
    // the (false, false) row of the gating table above already pins.

    #[tokio::test]
    async fn send_end_coded_carries_its_code_and_a_second_end_for_the_turn_is_unroutable() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".to_string(), features(), tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t1", "chan-1");
        let first = sink
            .send_end_coded("t1", "turn_cancelled", "this turn was cancelled")
            .await
            .unwrap();
        assert_eq!(first, RouteOutcome::Delivered);
        let end = next_end(&mut rx);
        let err = end.error.expect("a coded error");
        assert_eq!(
            (err.code.as_str(), err.message.as_str()),
            ("turn_cancelled", "this turn was cancelled")
        );
        assert!(end.text.is_empty());
        // The binding was released: a second End for the same turn goes nowhere.
        let second = sink
            .send_end_coded("t1", "turn_timed_out", "x")
            .await
            .unwrap();
        assert_eq!(second, RouteOutcome::UnknownInstance);
        assert!(rx.try_recv().is_err(), "nothing further was delivered");
        // The plain `send_end` error still renders the legacy code (regression).
        sink.bind_turn("t2", "chan-1");
        sink.send_end("t2", "", Some("boom".into()), OutboundRich::default())
            .await
            .unwrap();
        assert_eq!(next_end(&mut rx).error.unwrap().code, "turn_error");
    }

    #[tokio::test]
    async fn presence_is_sent_only_to_an_adapter_that_declared_it() {
        for declared in [false, true] {
            let registry = Arc::new(ConnectionRegistry::new());
            let (tx, mut rx) = mpsc::channel(8);
            registry.attach(
                "chan-1".into(),
                Features {
                    presence: declared,
                    ..features()
                },
                tx,
                "h".into(),
            );
            let sink = RegistryOutboundSink::new(registry);
            sink.bind_turn("t1", "chan-1");
            sink.send_start("t1", "conv-a").await.unwrap();
            let _start = rx.try_recv().unwrap();
            assert_eq!(sink.presence_enabled("t1"), declared);
            sink.send_presence("t1", true).await.unwrap();
            match rx.try_recv() {
                Ok(Ok(m)) => {
                    assert!(declared);
                    match m.payload {
                        Some(CoordinatorPayload::Presence(p)) => assert_eq!(
                            (p.conversation_ref.as_str(), p.typing, p.turn_id.as_str()),
                            ("conv-a", true, "t1")
                        ),
                        other => panic!("{other:?}"),
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    assert!(!declared, "an undeclared adapter receives nothing")
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    fn approval_msg() -> kubeclaw_proto::channel::ApprovalRequest {
        kubeclaw_proto::channel::ApprovalRequest {
            approval: Some(kubeclaw_proto::channel::Approval {
                id: "a-1".into(),
                ..Default::default()
            }),
            arguments_json: "{}".into(),
            prompt_text: "Approve? CODE12".into(),
        }
    }

    fn approvals_features() -> Features {
        Features {
            approvals: true,
            ..features()
        }
    }

    #[tokio::test]
    async fn approvals_enabled_follows_the_pinned_sessions_declared_feature() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, _rx_b) = mpsc::channel(8);
        // A (pinned) does not declare approvals; B (current) does.
        let (_ta, a) = registry.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, _b) = registry.attach_session("chan".into(), approvals_features(), tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        assert!(!sink.approvals_enabled("t"), "the pinned session did not declare approvals");
        sink.bind_turn("u", "chan");
        assert!(sink.approvals_enabled("u"), "an unpinned turn reads the current session");
        assert!(!sink.approvals_enabled("never-bound"), "an unknown turn fails closed");
    }

    #[tokio::test]
    async fn approval_request_is_not_sent_to_a_session_without_the_feature() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan".into(), features(), tx, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan");
        assert_eq!(
            sink.send_approval_request("t", "fresh", approval_msg()).await,
            RouteOutcome::Dropped
        );
        sink.send_approval_resolved("t", kubeclaw_proto::channel::ApprovalResolved::default()).await;
        assert!(rx.try_recv().is_err(), "no frame was sent");
    }

    #[tokio::test]
    async fn approval_request_is_delivered_unbuffered_to_the_pinned_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (ta, a) = registry.attach_session("chan".into(), approvals_features(), tx_a, "h".into());
        let (tb, _b) = registry.attach_session("chan".into(), approvals_features(), tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry.clone());
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        assert_eq!(
            sink.send_approval_request("t", "fresh", approval_msg()).await,
            RouteOutcome::Delivered
        );
        match rx_a.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::ApprovalRequest(r)) => assert_eq!(r.prompt_text, "Approve? CODE12"),
            other => panic!("{other:?}"),
        }
        assert!(rx_a.try_recv().is_err(), "exactly one frame, no Start/End pair");
        assert!(rx_b.try_recv().is_err(), "the other session got nothing");
        // Unbuffered: with the instance gone the frame is not queued for a reconnect.
        registry.disconnect("chan", &ta);
        registry.disconnect("chan", &tb);
        assert_ne!(
            sink.send_approval_request("t", "fresh2", approval_msg()).await,
            RouteOutcome::Delivered
        );
        let (tx_c, mut rx_c) = mpsc::channel(8);
        registry.attach("chan".into(), approvals_features(), tx_c, "h".into());
        assert!(rx_c.try_recv().is_err(), "nothing replayed after a reconnect");
    }

    #[tokio::test]
    async fn approval_resolved_is_live_only() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (token, _s) = registry.attach_session("chan".into(), approvals_features(), tx, "h".into());
        let sink = RegistryOutboundSink::new(registry.clone());
        sink.bind_turn("t", "chan");
        let resolved = kubeclaw_proto::channel::ApprovalResolved {
            approval_id: "a-1".into(),
            state: "approved".into(),
            resolution: "api".into(),
            conversation_ref: "conv".into(),
        };
        sink.send_approval_resolved("t", resolved.clone()).await;
        match rx.try_recv().unwrap().unwrap().payload {
            Some(CoordinatorPayload::ApprovalResolved(r)) => assert_eq!(r, resolved),
            other => panic!("{other:?}"),
        }
        registry.disconnect("chan", &token);
        sink.send_approval_resolved("t", resolved).await;
        let (tx2, mut rx2) = mpsc::channel(8);
        registry.attach("chan".into(), approvals_features(), tx2, "h".into());
        assert!(rx2.try_recv().is_err(), "a missed ApprovalResolved is never replayed");
    }

    #[tokio::test]
    async fn approval_resolved_follows_the_pinned_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (_ta, a) = registry.attach_session("chan".into(), approvals_features(), tx_a, "h".into());
        let (_tb, _b) = registry.attach_session("chan".into(), approvals_features(), tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        sink.send_approval_resolved("t", kubeclaw_proto::channel::ApprovalResolved::default()).await;
        assert!(matches!(
            rx_a.try_recv().unwrap().unwrap().payload,
            Some(CoordinatorPayload::ApprovalResolved(_))
        ));
        assert!(rx_b.try_recv().is_err(), "the current session got nothing");
    }

    #[tokio::test]
    async fn redaction_is_sent_only_where_it_was_declared() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_yes, mut rx_yes) = mpsc::channel(8);
        let (tx_no, mut rx_no) = mpsc::channel(8);
        registry.attach(
            "yes".to_string(),
            Features {
                redaction: true,
                ..features()
            },
            tx_yes,
            "h1".to_string(),
        );
        registry.attach("no".to_string(), features(), tx_no, "h2".to_string());
        let sink = RegistryOutboundSink::new(registry);
        assert!(sink.redaction_declared_for_turn("t", "yes"));
        assert!(!sink.redaction_declared_for_turn("t", "no"));
        assert!(!sink.redaction_declared_for_turn("t", "never-registered"));
        assert_eq!(
            sink.send_redact("t", "yes", "conv", "evt-1").await,
            RouteOutcome::Delivered
        );
        assert!(matches!(
            rx_yes.try_recv().unwrap().unwrap().payload,
            Some(CoordinatorPayload::Redact(r)) if r.native_message_id == "evt-1" && r.conversation_ref == "conv"
        ));
        assert_eq!(
            sink.send_redact("t", "no", "conv", "evt-2").await,
            RouteOutcome::Dropped
        );
        assert!(rx_no.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_pinned_turn_is_routed_to_its_session_gated_by_that_sessions_features_and_an_unpinned_one_to_the_current(
    ) {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let (_ta, a) = registry.attach_session(
            "chan".into(),
            Features {
                presence: true,
                ..features()
            },
            tx_a,
            "h".into(),
        );
        let (_tb, _b) = registry.attach_session("chan".into(), features(), tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("pinned", "chan");
        sink.pin_turn("pinned", a);
        sink.send_start("pinned", "conv").await.unwrap();
        assert!(sink.presence_enabled("pinned"), "A declared presence");
        sink.send_presence("pinned", true).await.unwrap();
        sink.send_chunk("pinned", "hi").await.unwrap();
        sink.send_end("pinned", "done", None, OutboundRich::default())
            .await
            .unwrap();
        let kinds: Vec<&str> = std::iter::from_fn(|| rx_a.try_recv().ok())
            .map(|m| match m.unwrap().payload {
                Some(CoordinatorPayload::OutboundStart(_)) => "start",
                Some(CoordinatorPayload::Presence(_)) => "presence",
                Some(CoordinatorPayload::OutboundChunk(_)) => "chunk",
                Some(CoordinatorPayload::OutboundEnd(_)) => "end",
                _ => "other",
            })
            .collect();
        assert_eq!(kinds, vec!["start", "presence", "chunk", "end"]);
        assert!(
            rx_b.try_recv().is_err(),
            "nothing for the pinned turn reached the newest session"
        );
        sink.bind_turn("scheduled", "chan");
        sink.send_start("scheduled", "conv").await.unwrap();
        assert!(
            rx_b.try_recv().is_ok(),
            "an unsolicited turn keeps the current-session rule"
        );
    }

    #[tokio::test]
    async fn presence_gate_reads_the_pinned_sessions_features_not_the_instances() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, _rx_b) = mpsc::channel(8);
        // A (pinned) does not declare presence; B (current) does.
        let (_ta, a) = registry.attach_session("chan".into(), features(), tx_a, "h".into());
        let (_tb, _b) = registry.attach_session(
            "chan".into(),
            Features {
                presence: true,
                ..features()
            },
            tx_b,
            "h".into(),
        );
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        assert!(
            !sink.presence_enabled("t"),
            "the pinned session did not declare presence"
        );
        sink.bind_turn("u", "chan");
        assert!(
            sink.presence_enabled("u"),
            "an unpinned turn reads the current session"
        );
    }

    #[tokio::test]
    async fn a_dead_pin_drops_presence_and_chunks_but_the_end_falls_back() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, _rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let pres = Features {
            presence: true,
            ..features()
        };
        let (ta, a) = registry.attach_session("chan".into(), pres, tx_a, "h".into());
        let (_tb, _b) = registry.attach_session("chan".into(), pres, tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry.clone());
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        registry.disconnect("chan", &ta);
        sink.send_presence("t", true).await.unwrap();
        sink.send_chunk("t", "x").await.unwrap();
        assert!(
            rx_b.try_recv().is_err(),
            "live-only frames are dropped, not redirected"
        );
        sink.send_end("t", "done", None, OutboundRich::default())
            .await
            .unwrap();
        assert!(matches!(
            rx_b.try_recv().unwrap().unwrap().payload,
            Some(CoordinatorPayload::OutboundEnd(_))
        ));
    }

    #[tokio::test]
    async fn the_turn_session_map_is_empty_after_a_turn_ends_or_is_forgotten() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(8);
        let (_t, s) = registry.attach_session("chan".into(), features(), tx, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("ended", "chan");
        sink.pin_turn("ended", s);
        sink.send_end("ended", "done", None, OutboundRich::default())
            .await
            .unwrap();
        sink.bind_turn("forgotten", "chan");
        sink.pin_turn("forgotten", s);
        sink.forget_turn("forgotten");
        assert!(sink.turn_sessions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn release_turn_drops_a_bound_turn_that_never_ended() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, _rx) = mpsc::channel(8);
        let (_t, _s) = registry.attach_session("chan".into(), features(), tx, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("stuck", "chan");
        sink.send_start("stuck", "conv").await.unwrap();
        assert!(sink.instance_for("stuck").is_some());
        assert!(!sink.turn_conversations.lock().unwrap().is_empty());
        sink.release_turn("stuck");
        assert!(sink.turn_instances.lock().unwrap().is_empty());
        assert!(sink.turn_conversations.lock().unwrap().is_empty());
        assert!(sink.start_meta.lock().unwrap().is_empty());
        sink.release_turn("stuck"); // idempotent
    }

    #[tokio::test]
    async fn redact_follows_the_inbounds_session() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx_a, mut rx_a) = mpsc::channel(8);
        let (tx_b, mut rx_b) = mpsc::channel(8);
        let red = Features {
            redaction: true,
            ..features()
        };
        let (_ta, a) = registry.attach_session("chan".into(), red, tx_a, "h".into());
        let (_tb, _b) = registry.attach_session("chan".into(), red, tx_b, "h".into());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t", "chan");
        sink.pin_turn("t", a);
        sink.send_redact("t", "chan", "conv", "native-1").await;
        assert!(matches!(
            rx_a.try_recv().unwrap().unwrap().payload,
            Some(CoordinatorPayload::Redact(_))
        ));
        assert!(rx_b.try_recv().is_err());
    }

    fn failure(tool: &str) -> kubeclaw_proto::channel::ToolFailure {
        kubeclaw_proto::channel::ToolFailure {
            tool: tool.into(),
            code: "tool_error".into(),
            message: "the tool reported an error".into(),
        }
    }

    #[test]
    fn apply_features_clears_tool_failures_unless_tool_events_was_declared() {
        let end = OutboundEnd { turn_id: "t".into(), tool_failures: vec![failure("a")], ..Default::default() };
        assert!(apply_features(end.clone(), &features()).tool_failures.is_empty(), "not declared: cleared");
        let kept = apply_features(end, &Features { tool_events: true, ..features() });
        assert_eq!(kept.tool_failures, vec![failure("a")], "declared: kept (positive control)");
    }

    #[test]
    fn shape_end_keeps_failures_on_an_error_end_but_drops_attachments_and_links() {
        let parts = EndParts { instance_id: "chan-1".into(), conversation_ref: "c".into(), consumed_secret: false, target: None };
        let rich = OutboundRich { tool_failures: vec![failure("a")], ..rich_fixture() };
        let err = Some(WireError { code: "turn_error".into(), message: "boom".into() });
        let end = RegistryOutboundSink::shape_end("t", "", err, rich.clone(), &parts);
        assert_eq!(end.tool_failures, vec![failure("a")]);
        assert!(end.attachments.is_empty() && end.consulted_links.is_empty(), "rich content stays dropped on an error End");
        let ok = RegistryOutboundSink::shape_end("t", "x", None, rich, &parts);
        assert_eq!((ok.attachments.len(), ok.consulted_links.len(), ok.tool_failures.len()), (2, 1, 1), "positive control");
    }

    #[tokio::test]
    async fn send_end_coded_with_failures_delivers_the_code_and_the_failures_to_a_declaring_session_only() {
        for (declared, want) in [(true, 1usize), (false, 0usize)] {
            let registry = Arc::new(ConnectionRegistry::new());
            let (tx, mut rx) = mpsc::channel(8);
            registry.attach("chan-1".to_string(), Features { tool_events: declared, ..features() }, tx, "h".to_string());
            let sink = RegistryOutboundSink::new(registry);
            sink.bind_turn("t1", "chan-1");
            let outcome = sink
                .send_end_coded_with_failures("t1", "turn_cancelled", "this turn was cancelled", vec![failure("a")])
                .await
                .unwrap();
            assert_eq!(outcome, RouteOutcome::Delivered);
            let end = next_end(&mut rx);
            assert_eq!(end.error.unwrap().code, "turn_cancelled");
            assert_eq!(end.tool_failures.len(), want, "declared={declared}");
        }
    }

    #[tokio::test]
    async fn send_end_coded_is_unchanged_on_the_wire_and_carries_no_failures() {
        let registry = Arc::new(ConnectionRegistry::new());
        let (tx, mut rx) = mpsc::channel(8);
        registry.attach("chan-1".to_string(), Features { tool_events: true, ..features() }, tx, "h".to_string());
        let sink = RegistryOutboundSink::new(registry);
        sink.bind_turn("t1", "chan-1");
        sink.send_end_coded("t1", "turn_timed_out", "x").await.unwrap();
        let end = next_end(&mut rx);
        assert_eq!(end.error.unwrap().code, "turn_timed_out");
        assert!(end.tool_failures.is_empty() && end.text.is_empty());
    }
}
