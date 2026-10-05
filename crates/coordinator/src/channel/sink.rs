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

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use kubeclaw_proto::channel::{Error as WireError, OutboundChunk, OutboundEnd, OutboundStart};

use super::registry::{ConnectionRegistry, RouteOutcome};
use crate::turn::OutboundSink;

pub struct RegistryOutboundSink {
    registry: Arc<ConnectionRegistry>,
    turn_instances: Mutex<HashMap<String, String>>,
}

impl RegistryOutboundSink {
    pub fn new(registry: Arc<ConnectionRegistry>) -> Self {
        RegistryOutboundSink {
            registry,
            turn_instances: Mutex::new(HashMap::new()),
        }
    }

    fn instance_for(&self, turn_id: &str) -> Option<String> {
        self.turn_instances.lock().unwrap().get(turn_id).cloned()
    }
}

#[async_trait::async_trait]
impl OutboundSink for RegistryOutboundSink {
    /// Must be called before the turn this `turn_id` belongs to starts
    /// producing any outbound message -- see `channel::mod`'s
    /// `handle_inbound` and `schedule::fire_one`, its two callers.
    fn bind_turn(&self, turn_id: &str, instance_id: &str) {
        self.turn_instances
            .lock()
            .unwrap()
            .insert(turn_id.to_string(), instance_id.to_string());
    }

    async fn send_start(&self, turn_id: &str, conversation_ref: &str) -> anyhow::Result<()> {
        if let Some(instance_id) = self.instance_for(turn_id) {
            self.registry.route_start(
                &instance_id,
                OutboundStart {
                    turn_id: turn_id.to_string(),
                    conversation_ref: conversation_ref.to_string(),
                },
            );
        }
        Ok(())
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
            let streams = self
                .registry
                .features(&instance_id)
                .map(|f| f.streaming)
                // An instance we have no features for is one we never saw a
                // `Register` from. Defaulting to "stream" matches the
                // pre-existing behaviour for that case and keeps this change
                // strictly about channels that explicitly said `false`.
                .unwrap_or(true);
            if !streams {
                return Ok(());
            }
            self.registry.route_chunk(
                &instance_id,
                OutboundChunk {
                    turn_id: turn_id.to_string(),
                    text_delta: text_delta.to_string(),
                },
            );
        }
        Ok(())
    }

    async fn send_end(
        &self,
        turn_id: &str,
        text: &str,
        error: Option<String>,
    ) -> anyhow::Result<RouteOutcome> {
        // Released here, not resolved via `instance_for`: this is the
        // turn's terminal message, so there is nothing left for this
        // `turn_id` to route after it -- leaving the entry behind would
        // leak one map entry per turn for the life of the process.
        let instance_id = self.turn_instances.lock().unwrap().remove(turn_id);
        let Some(instance_id) = instance_id else {
            // Never bound (e.g. `bind_turn` was never called for this
            // `turn_id`) -- there is no instance to route to, which is the
            // same "nothing received this" fact `UnknownInstance` already
            // names on the registry's own side of this call.
            return Ok(RouteOutcome::UnknownInstance);
        };
        Ok(self.registry.route_end(
            &instance_id,
            OutboundEnd {
                turn_id: turn_id.to_string(),
                text: text.to_string(),
                attachments: vec![],
                error: error.map(|message| WireError {
                    code: "turn_error".to_string(),
                    message,
                }),
                ..Default::default()
            },
        ))
    }
}

#[cfg(test)]
mod tests {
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
        sink.send_end("turn-1", "hello world", None).await.unwrap();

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

    #[tokio::test]
    async fn an_unbound_turn_id_routes_nowhere_instead_of_panicking() {
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = RegistryOutboundSink::new(registry);
        // Never bound -- must be a quiet no-op, not a panic on an
        // unwrap()'d missing map entry.
        sink.send_end("turn-never-bound", "text", None)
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
        sink.send_end("turn-1", "done", None).await.unwrap();
        assert!(sink.instance_for("turn-1").is_none());
    }
}
