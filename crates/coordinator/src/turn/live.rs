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

/// The turn id is already registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DuplicateTurn;

impl std::fmt::Display for DuplicateTurn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("turn id is already live")
    }
}

impl std::error::Error for DuplicateTurn {}

impl LiveTurns {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, u32>> {
        // A panic while holding the lock must not take the whole gateway down.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a live turn. A turn id that is ALREADY live is refused (in every
    /// build): overwriting would reset the first turn's budget and let its guard's
    /// drop revoke the second's registration. The existing entry is left untouched.
    pub fn register(self: &Arc<Self>, turn_id: &str) -> Result<LiveTurnGuard, DuplicateTurn> {
        match self.lock().entry(turn_id.to_string()) {
            std::collections::hash_map::Entry::Occupied(_) => {
                tracing::error!(
                    turn_id,
                    "live-turn registration refused: the id is already live"
                );
                Err(DuplicateTurn)
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(0);
                Ok(LiveTurnGuard {
                    turns: self.clone(),
                    turn_id: turn_id.to_string(),
                })
            }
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
        let g = turns.register("t1").unwrap();
        assert!(turns.is_live("t1"));
        assert!(!turns.is_live("t2"), "a different id is not live");
        drop(g);
        assert!(!turns.is_live("t1"));
    }

    #[test]
    fn a_duplicate_turn_id_is_refused_and_leaves_the_first_registration_intact() {
        let turns = Arc::new(LiveTurns::default());
        // Positive control: distinct ids both register.
        let first = turns.register("t").unwrap();
        let _other = turns.register("u").unwrap();
        assert_eq!(
            turns.consume_budget("t", 5),
            BudgetOutcome::Allowed { used: 1 }
        );
        assert!(turns.register("t").is_err(), "same id refused");
        assert_eq!(
            turns.consume_budget("t", 5),
            BudgetOutcome::Allowed { used: 2 },
            "the refused registration did not reset the counter"
        );
        drop(first);
        assert!(!turns.is_live("t"));
        assert!(
            turns.register("t").is_ok(),
            "free again after the guard drops"
        );
    }

    #[test]
    fn the_guard_removes_the_turn_even_on_panic() {
        let turns = Arc::new(LiveTurns::default());
        let t = turns.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _g = t.register("t-panic").unwrap();
            panic!("boom");
        }));
        assert!(r.is_err());
        assert!(!turns.is_live("t-panic"));
        // Positive control: a normal register still works afterwards (lock not poisoned for good).
        let _g = turns.register("t-ok").unwrap();
        assert!(turns.is_live("t-ok"));
    }

    #[test]
    fn the_budget_is_per_turn_and_exceeds_strictly_after_max() {
        let turns = Arc::new(LiveTurns::default());
        let _a = turns.register("a").unwrap();
        let _b = turns.register("b").unwrap();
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
        let _g = turns.register("t").unwrap();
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
