use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{
    coordinator_msg::Payload as CoordinatorPayload, CoordinatorMsg, Features, OutboundChunk,
    OutboundEnd, OutboundStart,
};
use tokio::sync::mpsc;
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
    features: Features,
    pending: VecDeque<(MsgKey, CoordinatorMsg)>,
    delivered: HashSet<MsgKey>,
}

impl InstanceState {
    fn new(features: Features) -> Self {
        InstanceState {
            sender: None,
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

    /// Called when a `Session` stream's first message (`Register`) arrives.
    /// Records the declared `Features` and attaches the reply sender,
    /// draining any messages buffered while this instance was disconnected
    /// -- in queue order, each delivered at most once.
    pub fn attach(&self, instance_id: String, features: Features, sender: mpsc::Sender<Reply>) {
        let mut instances = self.instances.lock().unwrap();
        let state = instances
            .entry(instance_id)
            .or_insert_with(|| InstanceState::new(features));
        state.features = features;
        state.sender = Some(sender.clone());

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
        registry.attach("chan-1".to_string(), features(), tx);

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
        registry.attach("chan-1".to_string(), features(), tx);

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
        registry.attach("chan-1".to_string(), features(), tx);
        registry.disconnect("chan-1");
        drop(rx); // the old stream is really gone

        let outcome = registry.route_end("chan-1", end("t1"));
        assert_eq!(outcome, RouteOutcome::Buffered);

        // Reconnect: a fresh sender for the same instance_id.
        let (tx2, mut rx2) = mpsc::channel(4);
        registry.attach("chan-1".to_string(), features(), tx2);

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
        registry.attach("chan-1".to_string(), features(), tx);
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
        registry.attach("chan-1".to_string(), features(), tx2);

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
        registry.attach("chan-1".to_string(), features(), tx);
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
        registry.attach("chan-1".to_string(), features(), tx2);
        assert!(
            rx2.try_recv().is_err(),
            "a dropped chunk must never resurface on reconnect"
        );
    }

    #[test]
    fn attach_records_declared_features() {
        let registry = ConnectionRegistry::new();
        let (tx, _rx) = mpsc::channel(4);
        registry.attach("chan-1".to_string(), features(), tx);
        assert_eq!(
            registry.features("chan-1").unwrap().max_message_bytes,
            65_536
        );
    }
}
