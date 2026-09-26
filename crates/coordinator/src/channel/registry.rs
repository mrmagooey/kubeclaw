use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{
    coordinator_msg::Payload as CoordinatorPayload, CoordinatorMsg, Features, OutboundChunk,
    OutboundEnd, OutboundStart,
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
const MAX_PENDING_PER_INSTANCE: usize = 256;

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

struct InstanceState {
    sender: Option<mpsc::Sender<Reply>>,
    /// (W2, review follow-up) The current live session's own cancellation
    /// token, set fresh by every `attach`. The session's read loop selects
    /// on this and exits once it is cancelled -- this is the mechanism, not
    /// the identity used to decide WHETHER to cancel; see `verified_hash`
    /// and `revoke` below for that (fix round 1: token identity alone was
    /// provably unsafe against a verify-then-attach race -- see `revoke`'s
    /// doc comment).
    cancel: Option<Arc<CancellationToken>>,
    /// (W2 fix round 1, review follow-up) The SHA-256 hex digest of the
    /// credential this session was actually verified against --
    /// `kubeclaw_store::registry::hash_credential(presented)`, the exact
    /// value `auth::verify_channel_credential` compared -- recorded at
    /// `attach` time. `revoke` keys on THIS, not on token identity: a
    /// session's hash is a durable fact about what it proved at connect
    /// time, whereas a token's identity only tells you "is this the same
    /// attach call", which a caller can observe stale (see `revoke`'s doc
    /// comment for the exact race this closes).
    verified_hash: Option<String>,
    features: Features,
    pending: VecDeque<(MsgKey, CoordinatorMsg)>,
    delivered: HashSet<MsgKey>,
}

impl InstanceState {
    fn new(features: Features) -> Self {
        InstanceState {
            sender: None,
            cancel: None,
            verified_hash: None,
            features,
            pending: VecDeque::new(),
            delivered: HashSet::new(),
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
        }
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
        let mut instances = self.instances.lock().unwrap();
        let state = instances
            .entry(instance_id)
            .or_insert_with(|| InstanceState::new(features));
        state.features = features;
        state.sender = Some(sender.clone());
        state.verified_hash = Some(verified_hash);
        let token = Arc::new(CancellationToken::new());
        state.cancel = Some(token.clone());

        while let Some((key, msg)) = state.pending.pop_front() {
            // best-effort: try_send rather than an async send while holding
            // the lock. A full channel here means the brand-new connection
            // is already overwhelmed; the message stays dropped rather than
            // this call blocking every other instance's routing.
            if sender.try_send(Ok(msg)).is_ok() {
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
        token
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
        let Some(current_hash) = state.verified_hash.as_deref() else {
            return false; // nothing has ever attached -- nothing to revoke
        };
        let should_cancel = match new_hash {
            None => true, // delete: always end whatever is live
            Some(h) => current_hash != h,
        };
        if !should_cancel {
            return false;
        }
        Self::cancel_and_detach(state);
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
    /// Returns `true` iff this session was still the live one and was
    /// cancelled; `false` means a newer session already replaced it, in
    /// which case there is nothing left for this call to do.
    pub fn revoke_self(&self, instance_id: &str, hash: &str, reason: &str) -> bool {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return false;
        };
        if state.verified_hash.as_deref() != Some(hash) {
            return false;
        }
        Self::cancel_and_detach(state);
        tracing::info!(instance_id, reason, "revoking live channel session");
        true
    }

    /// Shared by `revoke` and `revoke_self`: cancels the live token (which
    /// the session's own read loop selects on and exits from) and detaches
    /// the sender and hash immediately, so no further routing reaches it
    /// while its task unwinds.
    fn cancel_and_detach(state: &mut InstanceState) {
        if let Some(token) = state.cancel.take() {
            token.cancel();
        }
        state.sender = None;
        state.verified_hash = None;
    }

    /// Called when a `Session` stream ends (client disconnect, transport
    /// error, or the coordinator closing it). Leaves the instance's
    /// `pending`/`delivered` history intact so a later `attach` can still
    /// redeliver and dedup correctly; only the now-dead sender is cleared.
    pub fn disconnect(&self, instance_id: &str) {
        if let Some(state) = self.instances.lock().unwrap().get_mut(instance_id) {
            state.sender = None;
        }
    }

    pub fn features(&self, instance_id: &str) -> Option<Features> {
        self.instances
            .lock()
            .unwrap()
            .get(instance_id)
            .map(|s| s.features)
    }

    pub fn route_start(&self, instance_id: &str, msg: OutboundStart) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        self.route(
            instance_id,
            (turn_id, START_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundStart(msg)),
            },
        )
    }

    pub fn route_end(&self, instance_id: &str, msg: OutboundEnd) -> RouteOutcome {
        let turn_id = msg.turn_id.clone();
        self.route(
            instance_id,
            (turn_id, END_KIND),
            CoordinatorMsg {
                payload: Some(CoordinatorPayload::OutboundEnd(msg)),
            },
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
        let instances = self.instances.lock().unwrap();
        let Some(state) = instances.get(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        match &state.sender {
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

    fn route(&self, instance_id: &str, key: MsgKey, msg: CoordinatorMsg) -> RouteOutcome {
        let mut instances = self.instances.lock().unwrap();
        let Some(state) = instances.get_mut(instance_id) else {
            return RouteOutcome::UnknownInstance;
        };
        if state.delivered.contains(&key) || state.pending.iter().any(|(k, _)| k == &key) {
            return RouteOutcome::Deduped;
        }
        if let Some(sender) = &state.sender {
            if sender.try_send(Ok(msg.clone())).is_ok() {
                state.delivered.insert(key);
                return RouteOutcome::Delivered;
            }
        }
        if state.pending.len() >= MAX_PENDING_PER_INSTANCE {
            state.pending.pop_front();
        }
        state.pending.push_back((key, msg));
        RouteOutcome::Buffered
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_proto::channel::{
        coordinator_msg::Payload as CoordinatorPayload, OutboundChunk, OutboundEnd,
    };

    fn features() -> Features {
        Features {
            streaming: true,
            attachments: false,
            threads: false,
            reactions: false,
            max_message_bytes: 65_536,
        }
    }

    fn end(turn_id: &str) -> OutboundEnd {
        OutboundEnd {
            turn_id: turn_id.to_string(),
            text: format!("reply for {turn_id}"),
            attachments: vec![],
            error: None,
        }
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
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1");
        drop(rx); // the old stream is really gone

        let outcome = registry.route_end("chan-1", end("t1"));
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
            Some(CoordinatorPayload::OutboundEnd(e)) => assert_eq!(e.turn_id, "t1"),
            other => panic!("expected OutboundEnd, got {other:?}"),
        }
    }

    #[test]
    fn redelivery_is_deduplicated_by_turn_id() {
        let registry = ConnectionRegistry::new();
        let (tx, rx) = mpsc::channel(4);
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1");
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
        registry.attach(
            "chan-1".to_string(),
            features(),
            tx,
            "test-hash".to_string(),
        );
        registry.disconnect("chan-1");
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
            !registry.revoke_self("chan-1", "hash-a", "test"),
            "a stale self-check for hash-a must not touch a session now holding hash-b"
        );
        assert!(!token1.is_cancelled());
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
}
