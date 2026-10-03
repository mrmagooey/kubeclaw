//! The coordinator's live-turn set (docs/specs/2026-10-02-v2-capability-composition.md
//! §4.7): a turn delegation token is valid only while its turn is registered
//! here. The per-turn nested-call counter lives in the same entry and is
//! dropped with it. In-memory by design (risk 111): a restart empties the set
//! and every outstanding turn token dies (fail closed).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Default)]
pub struct LiveTurns {
    inner: Mutex<HashMap<String, u32>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetOutcome {
    Allowed { used: u32 },
    Exceeded,
    NotLive,
}

impl LiveTurns {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, u32>> {
        // A panic while holding the lock must not take the whole gateway down.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn register(self: &Arc<Self>, turn_id: &str) -> LiveTurnGuard {
        let prev = self.lock().insert(turn_id.to_string(), 0);
        debug_assert!(prev.is_none(), "turn id {turn_id} registered twice");
        LiveTurnGuard {
            turns: self.clone(),
            turn_id: turn_id.to_string(),
        }
    }

    pub fn is_live(&self, turn_id: &str) -> bool {
        self.lock().contains_key(turn_id)
    }

    /// Increments the turn's shared nested-call counter (spec §4.7 step 8) and reports it.
    pub fn consume_budget(&self, turn_id: &str, max: u32) -> BudgetOutcome {
        match self.lock().get_mut(turn_id) {
            None => BudgetOutcome::NotLive,
            Some(used) => {
                *used = used.saturating_add(1);
                if *used > max {
                    BudgetOutcome::Exceeded
                } else {
                    BudgetOutcome::Allowed { used: *used }
                }
            }
        }
    }
}

/// Removes the turn on drop -- every exit path, including panic unwinding.
pub struct LiveTurnGuard {
    turns: Arc<LiveTurns>,
    turn_id: String,
}

impl Drop for LiveTurnGuard {
    fn drop(&mut self) {
        self.turns.lock().remove(&self.turn_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registered_turn_is_live_until_its_guard_drops() {
        let turns = Arc::new(LiveTurns::default());
        assert!(!turns.is_live("t1"), "never registered");
        let g = turns.register("t1");
        assert!(turns.is_live("t1"));
        assert!(!turns.is_live("t2"), "a different id is not live");
        drop(g);
        assert!(!turns.is_live("t1"));
    }

    #[test]
    fn the_guard_removes_the_turn_even_on_panic() {
        let turns = Arc::new(LiveTurns::default());
        let t = turns.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = t.register("t-panic");
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(!turns.is_live("t-panic"));
        // Positive control: a normal register still works afterwards (lock not poisoned for good).
        let _g = turns.register("t-ok");
        assert!(turns.is_live("t-ok"));
    }

    #[test]
    fn the_budget_is_per_turn_and_exceeds_strictly_after_max() {
        let turns = Arc::new(LiveTurns::default());
        let _a = turns.register("a");
        let _b = turns.register("b");
        for n in 1..=3 {
            assert_eq!(
                turns.consume_budget("a", 3),
                BudgetOutcome::Allowed { used: n }
            );
        }
        assert_eq!(
            turns.consume_budget("a", 3),
            BudgetOutcome::Exceeded,
            "4th call over max=3"
        );
        assert_eq!(
            turns.consume_budget("b", 3),
            BudgetOutcome::Allowed { used: 1 },
            "another turn has its own budget"
        );
        assert_eq!(turns.consume_budget("ghost", 3), BudgetOutcome::NotLive);
    }

    #[test]
    fn concurrent_consumption_never_overshoots() {
        let turns = Arc::new(LiveTurns::default());
        let _g = turns.register("t");
        let allowed = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let handles: Vec<_> = (0..64)
            .map(|_| {
                let (turns, allowed) = (turns.clone(), allowed.clone());
                std::thread::spawn(move || {
                    if matches!(turns.consume_budget("t", 32), BudgetOutcome::Allowed { .. }) {
                        allowed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(allowed.load(std::sync::atomic::Ordering::SeqCst), 32);
    }
}
