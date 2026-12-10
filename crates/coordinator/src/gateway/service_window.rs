//! C11 D12: the service-mode call rate window. A fixed 60 s window per (`sub`, `via`), in memory, shared by every charged call kind
//! (LLM, embeddings, chat and `/mcp` `tools/call`). Single replica, like the other gateway limiters: a restart empties it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The window length (spec D12).
pub const WINDOW: Duration = Duration::from_secs(60);
/// The most (`sub`, `via`) pairs tracked. At the cap, expired windows go first, then the oldest, so a flood of distinct pairs cannot
/// grow memory without bound.
const CAP: usize = 10_000;

pub struct ServiceWindow {
    clock: super::exchange::Clock,
    /// (`sub`, `via`) to (window start, admitted calls in it).
    windows: Mutex<HashMap<(String, String), (Instant, u32)>>,
}

impl ServiceWindow {
    pub fn new(clock: super::exchange::Clock) -> Self {
        Self {
            clock,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Admits one call of (`sub`, `via`) when the window holds fewer than `limit`, and counts it. `Err(secs)` is the whole seconds left in
    /// the window (at least 1); a refused call counts nothing.
    pub fn admit(&self, sub: &str, via: &str, limit: u32) -> Result<(), u64> {
        self.admit_at((self.clock)(), sub, via, limit)
    }

    /// A non-consuming `admit`: what the next call would be told.
    pub fn check(&self, sub: &str, via: &str, limit: u32) -> Result<(), u64> {
        let now = (self.clock)();
        let windows = self.windows.lock().unwrap_or_else(|p| p.into_inner());
        match windows.get(&(sub.to_string(), via.to_string())) {
            Some(&(start, count))
                if now.saturating_duration_since(start) < WINDOW && count >= limit =>
            {
                Err(retry_after(start, now))
            }
            _ => Ok(()),
        }
    }

    pub(crate) fn admit_at(
        &self,
        now: Instant,
        sub: &str,
        via: &str,
        limit: u32,
    ) -> Result<(), u64> {
        let mut windows = self.windows.lock().unwrap_or_else(|p| p.into_inner());
        let key = (sub.to_string(), via.to_string());
        if !windows.contains_key(&key) && windows.len() >= CAP {
            windows.retain(|_, (start, _)| now.saturating_duration_since(*start) < WINDOW);
            if windows.len() >= CAP {
                if let Some(oldest) = windows
                    .iter()
                    .min_by_key(|(_, (start, _))| *start)
                    .map(|(k, _)| k.clone())
                {
                    windows.remove(&oldest);
                }
            }
        }
        let entry = windows.entry(key).or_insert((now, 0));
        if now.saturating_duration_since(entry.0) >= WINDOW {
            *entry = (now, 0);
        }
        if entry.1 >= limit {
            return Err(retry_after(entry.0, now));
        }
        entry.1 += 1;
        Ok(())
    }

    /// Test accessor: the admitted calls in (`sub`, `via`)'s current window.
    #[cfg(test)]
    fn count(&self, sub: &str, via: &str) -> u32 {
        self.windows
            .lock()
            .unwrap()
            .get(&(sub.to_string(), via.to_string()))
            .map_or(0, |e| e.1)
    }
}

/// The whole seconds left in the window that began at `start`, rounded up, at least 1.
fn retry_after(start: Instant, now: Instant) -> u64 {
    let left = WINDOW.saturating_sub(now.saturating_duration_since(start));
    left.as_secs()
        .saturating_add(u64::from(left.subsec_nanos() > 0))
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win() -> (ServiceWindow, Instant) {
        let w = ServiceWindow::new(super::super::exchange::system_clock());
        (w, Instant::now())
    }

    #[test]
    fn the_boundary_admits_exactly_the_limit_then_refuses_with_the_seconds_left() {
        let (w, t0) = win();
        for n in 0..3 {
            assert_eq!(
                w.admit_at(t0 + Duration::from_secs(n), "s", "capability:a", 3),
                Ok(()),
                "call {n}"
            );
        }
        assert_eq!(
            w.admit_at(t0 + Duration::from_secs(10), "s", "capability:a", 3),
            Err(50)
        );
        // rounded up, never 0
        assert_eq!(
            w.admit_at(t0 + Duration::from_millis(10_300), "s", "capability:a", 3),
            Err(50)
        );
        assert_eq!(
            w.admit_at(t0 + Duration::from_millis(59_999), "s", "capability:a", 3),
            Err(1)
        );
    }

    #[test]
    fn a_refused_call_counts_nothing() {
        let (w, t0) = win();
        assert!(w.admit_at(t0, "s", "v", 1).is_ok());
        for _ in 0..5 {
            assert!(w.admit_at(t0, "s", "v", 1).is_err());
        }
        assert_eq!(
            w.count("s", "v"),
            1,
            "only the admitted call is in the window"
        );
    }

    #[test]
    fn the_window_resets_sixty_seconds_after_its_first_call() {
        let (w, t0) = win();
        assert!(w.admit_at(t0, "s", "v", 2).is_ok());
        assert!(w
            .admit_at(t0 + Duration::from_secs(30), "s", "v", 2)
            .is_ok());
        assert!(
            w.admit_at(t0 + Duration::from_secs(59), "s", "v", 2)
                .is_err(),
            "still the first window"
        );
        assert!(
            w.admit_at(t0 + Duration::from_secs(60), "s", "v", 2)
                .is_ok(),
            "a new window begins at 60 s"
        );
        assert_eq!(w.count("s", "v"), 1, "the count restarted");
        assert!(w
            .admit_at(t0 + Duration::from_secs(61), "s", "v", 2)
            .is_ok());
        assert!(w
            .admit_at(t0 + Duration::from_secs(62), "s", "v", 2)
            .is_err());
    }

    #[test]
    fn each_sub_and_via_pair_has_its_own_window() {
        let (w, t0) = win();
        assert!(w.admit_at(t0, "s1", "capability:a", 1).is_ok());
        assert!(w.admit_at(t0, "s1", "capability:a", 1).is_err());
        assert!(
            w.admit_at(t0, "s2", "capability:a", 1).is_ok(),
            "another sub"
        );
        assert!(
            w.admit_at(t0, "s1", "capability:b", 1).is_ok(),
            "another via"
        );
    }

    #[test]
    fn check_never_counts() {
        let (w, t0) = win();
        assert!(w.admit_at(t0, "s", "v", 1).is_ok());
        for _ in 0..3 {
            assert!(
                w.check("s", "v", 2).is_ok(),
                "one slot left under a limit of 2"
            );
        }
        assert_eq!(w.count("s", "v"), 1);
        assert!(w.check("s", "v", 1).is_err());
        assert!(w.check("other", "v", 1).is_ok());
    }

    #[test]
    fn memory_is_bounded_and_the_oldest_pair_goes_first() {
        let (w, t0) = win();
        for i in 0..CAP {
            assert!(w
                .admit_at(
                    t0 + Duration::from_millis(i as u64),
                    &format!("s{i}"),
                    "v",
                    1
                )
                .is_ok());
        }
        assert!(w
            .admit_at(t0 + Duration::from_secs(1), "new", "v", 1)
            .is_ok());
        assert_eq!(w.windows.lock().unwrap().len(), CAP);
        assert_eq!(w.count("s0", "v"), 0, "the oldest was evicted");
        assert_eq!(w.count("s1", "v"), 1);
    }
}
