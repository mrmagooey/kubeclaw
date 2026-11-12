//! Synchronisation for the concurrency tests of `docs/specs/2026-11-08-v2-parallel-tool-calls.md` 12.3, used by `FakeCapability` and
//! `FakeJobRunner` (and by the test policy wrappers): a rendezvous that proves calls were in flight together, and a gate that fixes the
//! order in which they finish. Both are deterministic: they wait on each other, not on the clock. The only clock is a generous timeout
//! on the rendezvous, so a broken schedule FAILS the test's peak assertion instead of hanging it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Notify;

/// A one-way gate: `wait` returns once `open` has been called (at once if it already was).
#[derive(Default)]
pub struct Gate {
    opened: AtomicBool,
    changed: Notify,
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&self) {
        self.opened.store(true, Ordering::SeqCst);
        self.changed.notify_waiters();
    }

    pub fn is_open(&self) -> bool {
        self.opened.load(Ordering::SeqCst)
    }

    pub async fn wait(&self) {
        loop {
            // created BEFORE the check: `notify_waiters` after this line is never missed
            let notified = self.changed.notified();
            if self.is_open() {
                return;
            }
            notified.await;
        }
    }
}

#[derive(Default)]
struct RvState {
    in_flight: usize,
    peak: usize,
    cancelled: usize,
    /// The number of calls in flight (this one included) at the moment each call entered, in entry order.
    entry_levels: Vec<usize>,
}

/// Calls `enter` and wait until `target` calls are in flight at once, or `timeout` elapses. Once the target was reached it stays reached
/// (a later call passes at once), so one rendezvous can cover a whole batch. `peak()` is the highest number of calls ever in flight
/// together: every test that uses a rendezvous asserts it AFTER the run, on the timeout path too, so a timeout is never silently accepted.
pub struct Rendezvous {
    target: usize,
    timeout: Duration,
    state: Mutex<RvState>,
    changed: Notify,
}

/// One call in flight. Dropping it without `finish` (the call's future was dropped: a cancel, or a sibling's failure) counts as cancelled.
pub struct RvEntry<'a> {
    rv: &'a Rendezvous,
    finished: bool,
}

impl Rendezvous {
    pub fn new(target: usize, timeout: Duration) -> Self {
        Rendezvous { target, timeout, state: Mutex::new(RvState::default()), changed: Notify::new() }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RvState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The highest number of calls that were in flight at the same time.
    pub fn peak(&self) -> usize {
        self.lock().peak
    }

    /// How many calls were in flight (this one included) when each call entered, in entry order.
    pub fn entry_levels(&self) -> Vec<usize> {
        self.lock().entry_levels.clone()
    }

    /// How many calls entered and were dropped before `finish` (their futures were cancelled).
    pub fn cancelled(&self) -> usize {
        self.lock().cancelled
    }

    pub fn in_flight(&self) -> usize {
        self.lock().in_flight
    }

    pub async fn enter(&self) -> RvEntry<'_> {
        {
            let mut s = self.lock();
            s.in_flight += 1;
            s.peak = s.peak.max(s.in_flight);
            let level = s.in_flight;
            s.entry_levels.push(level);
        }
        self.changed.notify_waiters();
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            let notified = self.changed.notified();
            if self.lock().peak >= self.target {
                break;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                break;
            }
        }
        RvEntry { rv: self, finished: false }
    }
}

impl RvEntry<'_> {
    /// The call completed normally.
    pub fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for RvEntry<'_> {
    fn drop(&mut self) {
        {
            let mut s = self.rv.lock();
            s.in_flight = s.in_flight.saturating_sub(1);
            if !self.finished {
                s.cancelled += 1;
            }
        }
        self.rv.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn two_callers_meet_and_the_peak_is_two() {
        let rv = Arc::new(Rendezvous::new(2, Duration::from_secs(5)));
        let (a, b) = (rv.clone(), rv.clone());
        let (ra, rb) = tokio::join!(async move { a.enter().await.finish() }, async move { b.enter().await.finish() });
        let _ = (ra, rb);
        assert_eq!(rv.peak(), 2);
        assert_eq!(rv.entry_levels(), vec![1, 2]);
        assert_eq!((rv.in_flight(), rv.cancelled()), (0, 0));
    }

    #[tokio::test]
    async fn a_lone_caller_times_out_and_the_peak_says_so() {
        let rv = Rendezvous::new(2, Duration::from_millis(50));
        rv.enter().await.finish();
        assert_eq!(rv.peak(), 1, "the timeout path is visible to the test's peak assertion");
    }

    #[tokio::test]
    async fn once_reached_the_target_stays_reached_and_a_dropped_entry_counts_as_cancelled() {
        let rv = Rendezvous::new(2, Duration::from_secs(5));
        let (a, b) = tokio::join!(rv.enter(), rv.enter());
        a.finish();
        b.finish();
        rv.enter().await.finish(); // alone, but the target was reached: passes at once
        drop(rv.enter().await); // dropped without finish
        assert_eq!(rv.cancelled(), 1);
        assert_eq!(rv.peak(), 2);
    }

    #[tokio::test]
    async fn a_gate_releases_waiters_in_either_order() {
        let g = Arc::new(Gate::new());
        let waiter = { let g = g.clone(); tokio::spawn(async move { g.wait().await }) };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        g.open();
        waiter.await.unwrap();
        g.wait().await; // already open: returns at once
        assert!(g.is_open());
    }
}
