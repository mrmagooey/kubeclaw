//! The outbox as the delivery path of active mode (HA R9, docs/specs/2026-12-11-v2-coordinator-ha.md HA-D16). Every must-deliver frame
//! (Start, End, ApprovalRequest, ApprovalResolved, Redact) is a `channel_outbound` row; the replica that holds the instance's CURRENT
//! session sends the rows in `id` order and stops at the first it cannot send. Best-effort frames (chunk, thinking, presence, tool
//! activity) never become rows: they go live to the owner's own session, and only after that session took the turn's Start.
//!
//! Delivery guarantees (plan decisions 2 and 3): a row is sent while a slot of the session's channel is held (`reserve_current`), so a
//! full channel leaves it untouched. A `redeliver` End (an `acks` instance) on a session that declared `acks` is sent, then recorded
//! with `mark_sent`, and stays pending until the adapter acks it (at-least-once). Every other row is claimed (`claim`, a CAS) after the
//! slot is held and before the send (at-most-once: a crash after the claim loses the frame). Single mode never builds an
//! [`ActiveOutbound`]; the sink takes today's branch first.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_proto::channel::{
    coordinator_msg::Payload as CoordinatorPayload, ApprovalRequest, ApprovalResolved,
    CoordinatorMsg, Features, OutboundEnd, OutboundStart, Redact,
};
use kubeclaw_proto::prost::Message;
use kubeclaw_store::channel_outbound::{self, Enqueued, FrameKind, FrameRow, NewFrame};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::signal_bus::{OutboxTopic, SignalBus, Wake};
use crate::supervise::PassResult;

use super::presence::SessionPresence;
use super::registry::{ConnectionRegistry, RouteOutcome, SessionId};
use super::session_watch::SessionWatch;
use super::sink::{apply_features, EndParts, RegistryOutboundSink, StoreEndError};

/// Rows one drain reads at a time.
pub const DRAIN_BATCH: i64 = 64;

/// Due rows one resend pass reads.
const RESEND_BATCH: i64 = 1000;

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
    /// This replica sent the turn's Start on this local session.
    Own(SessionId),
    /// The Start was stored but not sent here (another replica holds the session, or none does): nothing streams.
    Off,
}

/// What the sink does with a best-effort frame of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamTarget {
    /// Send it live, pinned to this session (`None`: the instance's current session, as in single mode).
    Route(Option<SessionId>),
    /// Drop it without asking anyone.
    Drop,
}

/// The per-turn streaming state of the owner's sink (plan decision 5): `Unknown` (no entry) until the Start row was drained, then
/// [`StreamState`]. The End releases it.
#[derive(Default)]
pub struct StreamStates(Mutex<HashMap<String, StreamState>>);

impl StreamStates {
    fn set(&self, turn_id: &str, state: StreamState) {
        self.0.lock().unwrap().insert(turn_id.to_string(), state);
    }

    /// Records the outcome of a drain that followed the turn's Start enqueue: `Own` when that drain sent the Start here, else `Off`.
    pub fn record(&self, turn_id: &str, report: &DrainReport) {
        let state = report
            .started
            .iter()
            .find(|(t, _)| t == turn_id)
            .map_or(StreamState::Off, |(_, s)| StreamState::Own(*s));
        self.set(turn_id, state);
    }

    /// Marks the turn `Off` unless it already has a state (a repeated Start never turns streaming off).
    pub fn off_unless_known(&self, turn_id: &str) {
        self.0
            .lock()
            .unwrap()
            .entry(turn_id.to_string())
            .or_insert(StreamState::Off);
    }

    pub fn own(&self, turn_id: &str, session: SessionId) {
        self.set(turn_id, StreamState::Own(session));
    }

    pub fn target(&self, turn_id: &str) -> StreamTarget {
        match self.0.lock().unwrap().get(turn_id) {
            Some(StreamState::Own(s)) => StreamTarget::Route(Some(*s)),
            _ => StreamTarget::Drop,
        }
    }

    pub fn release(&self, turn_id: &str) {
        self.0.lock().unwrap().remove(turn_id);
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
        })
    }

    /// Stores one frame in its own transaction (`redeliver` is set for an `End` of an instance whose adapter declared `acks`). The row is
    /// durable when this returns `Stored`; a `kc_outbox` notify went out with the commit. Nothing is sent here: call [`Self::drain`].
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
            },
        )
        .await
    }

    fn drain_lock(&self, instance: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.drains
            .lock()
            .unwrap()
            .entry(instance.to_string())
            .or_default()
            .clone()
    }

    /// Every instance whose current session is held by this replica, with that session.
    pub async fn current_here(&self) -> Vec<(String, SessionId)> {
        let instances: BTreeSet<String> = self
            .presence
            .locals()
            .into_iter()
            .map(|s| s.instance_id)
            .collect();
        let mut here = Vec::new();
        for instance in instances {
            if let Some(session) = self.presence.current_local(&self.registry, &instance).await {
                here.push((instance, session));
            }
        }
        here
    }

    /// Sends the instance's unsent rows, in `id` order, when the instance's current session is local; returns at once otherwise. Stops at the
    /// first row it cannot send (a full or gone channel), never skipping ahead: a newer Start is not sent while an older row waits. An error
    /// is logged and ends the drain (the next signal or poll retries).
    pub async fn drain(&self, instance: &str) -> DrainReport {
        let lock = self.drain_lock(instance);
        let _one_at_a_time = lock.lock().await;
        let mut report = DrainReport::default();
        let Some(local) = self.presence.current_local(&self.registry, instance).await else {
            return report;
        };
        if let Err(e) = self.drain_rows(instance, local, &mut report).await {
            tracing::warn!(error = ?e, instance_id = instance, "draining the channel outbox failed");
        }
        report
    }

    /// [`Self::drain`] of every instance whose current session is here; returns the number of rows sent.
    pub async fn drain_here(&self) -> usize {
        let mut sent = 0;
        for (instance, _) in self.current_here().await {
            sent += self.drain(&instance).await.sent;
        }
        sent
    }

    async fn drain_rows(
        &self,
        instance: &str,
        local: SessionId,
        report: &mut DrainReport,
    ) -> anyhow::Result<()> {
        loop {
            let rows =
                channel_outbound::unsent_for_instance(&self.pool, instance, DRAIN_BATCH).await?;
            let batch = rows.len();
            for (i, row) in rows.into_iter().enumerate() {
                if let Step::Stop = self.send_row(instance, local, row, report).await? {
                    report.waiting = batch - i;
                    return Ok(());
                }
            }
            if (batch as i64) < DRAIN_BATCH {
                return Ok(());
            }
        }
    }

    /// One row: the slot first, then claim (or, for an `acks` End, send and mark), so a full channel leaves the row untouched.
    async fn send_row(
        &self,
        instance: &str,
        local: SessionId,
        row: FrameRow,
        report: &mut DrainReport,
    ) -> anyhow::Result<Step> {
        let Some(slot) = self.registry.reserve_current(instance) else {
            return Ok(Step::Stop);
        };
        // The registry's routing target and the table's current session must be the same one (an attach that has not registered yet is not).
        if slot.session != local {
            return Ok(Step::Stop);
        }
        let msg = match build_msg(&row, &slot.features) {
            Built::Send(msg) => msg,
            Built::Drop(why) => {
                tracing::debug!(instance_id = instance, turn_id = %row.turn_id, kind = row.kind.as_str(), why, "a stored channel frame is dropped, not sent");
                channel_outbound::claim(&self.pool, row.id, self.me).await?;
                return Ok(Step::Next);
            }
        };
        if row.redeliver && slot.features.acks {
            slot.permit.send(Ok(*msg));
            channel_outbound::mark_sent(&self.pool, row.id).await?;
        } else {
            if channel_outbound::claim(&self.pool, row.id, self.me)
                .await?
                .is_none()
            {
                // Another drain (another replica, during a move) took it: not ours to send.
                return Ok(Step::Next);
            }
            slot.permit.send(Ok(*msg));
        }
        report.sent += 1;
        report.sent_ids.push(row.id);
        if row.kind == FrameKind::Start {
            report.started.push((row.turn_id, slot.session));
        }
        Ok(Step::Next)
    }

    /// Resends the `acks` Ends that were sent and not acked and are due at `now`, for the instances whose current session is here and
    /// declared `acks` (the unsent rows are the drain's: the two never send one row). Returns how many were resent.
    pub async fn resend_due(&self, now: DateTime<Utc>) -> anyhow::Result<usize> {
        let here: HashMap<String, SessionId> = self.current_here().await.into_iter().collect();
        if here.is_empty() {
            return Ok(0);
        }
        let names: Vec<String> = here.keys().cloned().collect();
        let rows =
            channel_outbound::due_sent_resends_for(&self.pool, &names, now, RESEND_BATCH).await?;
        let (mut resent, mut skip) = (0, HashSet::new());
        for row in rows {
            let instance = row.channel_instance_id.as_str();
            if skip.contains(instance) {
                continue;
            }
            match self.resend_one(instance, here[instance], &row).await? {
                Some(true) => resent += 1,
                Some(false) => {}
                None => {
                    skip.insert(instance.to_string());
                }
            }
        }
        Ok(resent)
    }

    /// `Some(true)` sent, `Some(false)` the row was dealt with without a send, `None` the instance cannot take a resend now.
    async fn resend_one(
        &self,
        instance: &str,
        local: SessionId,
        row: &channel_outbound::OutboundRow,
    ) -> anyhow::Result<Option<bool>> {
        let Some(slot) = self.registry.reserve_current(instance) else {
            return Ok(None);
        };
        if slot.session != local || !slot.features.acks {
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
        Ok(Some(true))
    }
}

impl ActiveOutbound {
    /// Starts the supervised `channel_outbox_drain` loop. It drains every instance whose current session is here at the start (the watch's
    /// change feed has no replay), then on every wake: a `kc_outbox` signal drains that instance when its current session is local; a poll
    /// or resync drains them all; a change of the local current session (an attach, a promotion, a peer going silent) drains that instance,
    /// and a lagged feed drains them all.
    pub fn spawn_drain(
        self: &Arc<Self>,
        watch: Arc<SessionWatch>,
        bus: &Arc<SignalBus>,
        poll: Duration,
        shutdown: Shutdown,
    ) {
        let this = self.clone();
        let mut sub = bus.subscribe::<OutboxTopic>();
        let mut changed = watch.subscribe_current();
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
                    moved = changed.recv() => match moved {
                        Ok(instance) => {
                            this.drain(&instance).await;
                        }
                        Err(_) => {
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
        match active
            .enqueue(
                &instance,
                turn_id,
                conversation_ref,
                FrameKind::Start,
                frame,
                false,
            )
            .await
        {
            Ok(Enqueued::Stored { .. }) => active
                .streams
                .record(turn_id, &active.drain(&instance).await),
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
                } else {
                    active.streams.off_unless_known(turn_id);
                }
            }
            Ok(Enqueued::Existing) | Ok(Enqueued::NoSession) => {
                active.streams.off_unless_known(turn_id)
            }
            Err(e) => {
                tracing::warn!(error = ?e, instance_id = %instance, turn_id, "storing a channel start failed; the turn does not stream");
                active.streams.off_unless_known(turn_id);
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
        };
        let stored = match staged {
            Some((fence, reason)) => self.enqueue_staged_end(active, &out, fence, reason).await,
            None => active
                .enqueue_in_own_tx(&out)
                .await
                .map_err(StoreEndError::Other),
        };
        match stored {
            Ok(Enqueued::Stored { id }) => {
                if active.drain(instance).await.sent_ids.contains(&id) {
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
    fn the_stream_state_is_unknown_until_a_report_and_off_when_the_start_was_not_sent_here() {
        let streams = StreamStates::default();
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        streams.record("t", &DrainReport::default());
        assert_eq!(streams.target("t"), StreamTarget::Drop);
        let report = DrainReport {
            started: vec![("t".into(), SessionId(4))],
            ..Default::default()
        };
        streams.record("t", &report);
        assert_eq!(streams.target("t"), StreamTarget::Route(Some(SessionId(4))));
        streams.off_unless_known("t");
        assert_eq!(streams.target("t"), StreamTarget::Route(Some(SessionId(4))));
        streams.release("t");
        assert_eq!(streams.target("t"), StreamTarget::Drop);
    }
}
