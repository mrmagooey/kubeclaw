//! Arrival-order gate for one channel session
//! (docs/specs/2026-10-05-v2-turn-control.md R1). The session read loop `reserve`s a
//! `SeqSlot` for every `Inbound` in arrival order, BEFORE spawning the task that
//! verifies it; the task calls `wait_turn` before it touches the turn-control registry
//! or the wire, so the ordered section runs in arrival order even when one message's
//! verification is slower than the next one's. A slot is released by DROP: a task that
//! panics, is aborted, or never runs still releases its successors.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

struct Shared {
    /// The lowest sequence number whose slot has not been dropped yet.
    front: watch::Sender<u64>,
    done: Mutex<BTreeSet<u64>>,
}

pub struct SeqGate {
    next: Mutex<u64>,
    shared: Arc<Shared>,
}

impl Default for SeqGate {
    fn default() -> Self {
        let (front, _rx) = watch::channel(0u64);
        SeqGate {
            next: Mutex::new(0),
            shared: Arc::new(Shared {
                front,
                done: Mutex::new(BTreeSet::new()),
            }),
        }
    }
}

impl SeqGate {
    /// Takes the next sequence number. Synchronous, so the read loop's order IS the
    /// sequence order.
    pub fn reserve(&self) -> SeqSlot {
        let mut next = self.next.lock().unwrap_or_else(|e| e.into_inner());
        let seq = *next;
        *next += 1;
        SeqSlot {
            seq,
            shared: self.shared.clone(),
        }
    }
}

pub struct SeqSlot {
    seq: u64,
    shared: Arc<Shared>,
}

impl SeqSlot {
    /// Resolves when every lower-numbered slot has been dropped.
    pub async fn wait_turn(&self) {
        let mut rx = self.shared.front.subscribe();
        // `Err` only when the sender is gone; `Shared` outlives every slot.
        let _ = rx.wait_for(|front| *front >= self.seq).await;
    }
}

impl Drop for SeqSlot {
    fn drop(&mut self) {
        let mut done = self.shared.done.lock().unwrap_or_else(|e| e.into_inner());
        done.insert(self.seq);
        let mut front = *self.shared.front.borrow();
        while done.remove(&front) {
            front += 1;
        }
        self.shared.front.send_replace(front);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_slot_waits_for_every_lower_slot_to_be_dropped() {
        let gate = SeqGate::default();
        let s0 = gate.reserve();
        let s1 = gate.reserve();
        let s2 = gate.reserve();
        let mut w0 = Box::pin(s0.wait_turn());
        assert!(
            futures::poll!(&mut w0).is_ready(),
            "positive control: the first slot never waits"
        );
        let mut w1 = Box::pin(s1.wait_turn());
        let mut w2 = Box::pin(s2.wait_turn());
        assert!(futures::poll!(&mut w1).is_pending());
        assert!(futures::poll!(&mut w2).is_pending());
        drop(w0);
        drop(s0);
        assert!(futures::poll!(&mut w1).is_ready());
        assert!(
            futures::poll!(&mut w2).is_pending(),
            "slot 2 still waits for slot 1"
        );
        drop(w1);
        drop(s1);
        assert!(futures::poll!(&mut w2).is_ready());
    }

    #[tokio::test]
    async fn a_slot_dropped_without_ever_waiting_still_releases_its_successors() {
        let gate = SeqGate::default();
        let s0 = gate.reserve();
        let s1 = gate.reserve();
        let s2 = gate.reserve();
        drop(s1); // the task of slot 1 died before it ran
        let mut w2 = Box::pin(s2.wait_turn());
        assert!(futures::poll!(&mut w2).is_pending(), "slot 0 is still held");
        drop(s0);
        assert!(
            futures::poll!(&mut w2).is_ready(),
            "slot 1 was already gone, so 0's release frees 2"
        );
    }
}
