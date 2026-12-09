//! Aggregation per (pod, `ip:port`) over a window, with the leading-edge flush (plan ruling R2) and the per-node cap.
//!
//! * The first drop of a key in a window is emitted at once with count 1 (E2 tags a Job's pods for 1.5 s only: a trailing 10 s
//!   window alone would always miss it).
//! * Later drops of the key in the same window are summed and emitted when the window closes.
//! * At most `cap` events are emitted per window (leading and closing together); the excess is counted, not emitted. The cap and
//!   `events_dropped_total{kind="cap"}` count EVENTS (one per leading or closing emit), not flows: a refused closing event may
//!   stand for many folded drops.
//! * The map never holds more than `max_keys` keys: a key that would not fit is counted and not tracked. A key is only tracked
//!   when its leading event was emitted, so the map is also bounded by `cap` per window.
//!
//! A window opens at the first drop after the previous one closed and lasts [`WINDOW`]. Time is passed in, so tests need no clock.

use crate::select::Denied;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};
use tokio::time::Instant;

/// The aggregation window (spec V11).
pub const WINDOW: Duration = Duration::from_secs(10);
/// Events per node per window (plan ruling R2).
pub const NODE_CAP: usize = 200;
/// Keys tracked at once.
pub const MAX_KEYS: usize = 1024;

/// One event to report: `count` drops of `pod` towards `dest`, the last at `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Emit {
    pub pod: String,
    pub dest: String,
    pub count: u32,
    pub at: SystemTime,
}

struct Pending {
    /// Drops since the leading event, not yet emitted.
    count: u32,
    last_at: SystemTime,
}

pub struct Aggregator {
    window: Duration,
    cap: usize,
    max_keys: usize,
    started: Option<Instant>,
    emitted: usize,
    keys: BTreeMap<(String, String), Pending>,
    over_cap: u64,
    window_full: u64,
}

impl Default for Aggregator {
    fn default() -> Self {
        Self::new(WINDOW, NODE_CAP, MAX_KEYS)
    }
}

impl Aggregator {
    pub fn new(window: Duration, cap: usize, max_keys: usize) -> Self {
        Aggregator {
            window,
            cap,
            max_keys,
            started: None,
            emitted: 0,
            keys: BTreeMap::new(),
            over_cap: 0,
            window_full: 0,
        }
    }

    /// Keys tracked now.
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// `(over the cap, map full)` since the last call.
    pub fn take_dropped(&mut self) -> (u64, u64) {
        (
            std::mem::take(&mut self.over_cap),
            std::mem::take(&mut self.window_full),
        )
    }

    /// When the open window closes, if one is open.
    pub fn deadline(&self) -> Option<Instant> {
        self.started.map(|s| s + self.window)
    }

    /// Closes the window when it is over and returns the summed repeats of its keys.
    pub fn tick(&mut self, now: Instant) -> Vec<Emit> {
        let Some(deadline) = self.deadline() else {
            return Vec::new();
        };
        if now < deadline {
            return Vec::new();
        }
        let mut out = Vec::new();
        for ((pod, dest), p) in std::mem::take(&mut self.keys) {
            if p.count == 0 {
                continue;
            }
            if self.emitted >= self.cap {
                self.over_cap += 1;
                continue;
            }
            self.emitted += 1;
            out.push(Emit {
                pod,
                dest,
                count: p.count,
                at: p.last_at,
            });
        }
        self.started = None;
        self.emitted = 0;
        out
    }

    /// Records one drop. Returns what is due now: the closing window's repeats when this drop starts a new window, then this
    /// drop's own leading event when it is the first of its key.
    pub fn observe(&mut self, now: Instant, d: Denied) -> Vec<Emit> {
        let mut out = self.tick(now);
        self.started.get_or_insert(now);
        let key = (d.pod, d.dest);
        if let Some(p) = self.keys.get_mut(&key) {
            p.count = p.count.saturating_add(1);
            p.last_at = d.at;
            return out;
        }
        if self.emitted >= self.cap {
            self.over_cap += 1;
            return out;
        }
        if self.keys.len() >= self.max_keys {
            self.window_full += 1;
            return out;
        }
        self.emitted += 1;
        out.push(Emit {
            pod: key.0.clone(),
            dest: key.1.clone(),
            count: 1,
            at: d.at,
        });
        self.keys.insert(
            key,
            Pending {
                count: 0,
                last_at: d.at,
            },
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn d(pod: &str, dest: &str) -> Denied {
        Denied {
            pod: pod.into(),
            dest: dest.into(),
            at: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn first_drop_of_a_key_is_posted_at_once_and_repeats_are_summed_per_window() {
        let mut a = Aggregator::default();
        let t0 = Instant::now();
        let first = a.observe(t0, d("p1", "10.0.0.1:80"));
        assert_eq!(first.len(), 1);
        assert_eq!(
            (
                first[0].pod.as_str(),
                first[0].dest.as_str(),
                first[0].count
            ),
            ("p1", "10.0.0.1:80", 1)
        );
        // Four repeats and one other key within the window: only the other key's leading event goes out now.
        for i in 1..=4 {
            assert!(a
                .observe(t0 + Duration::from_secs(i), d("p1", "10.0.0.1:80"))
                .is_empty());
        }
        let other = a.observe(t0 + Duration::from_secs(5), d("p1", "10.0.0.2:80"));
        assert_eq!(other.len(), 1);
        assert!(
            a.tick(t0 + Duration::from_secs(9)).is_empty(),
            "the window is still open"
        );
        let closed = a.tick(t0 + WINDOW);
        assert_eq!(closed.len(), 1, "the other key had no repeats");
        assert_eq!(
            (closed[0].dest.as_str(), closed[0].count),
            ("10.0.0.1:80", 4)
        );
        assert!(a.is_empty());
        // The next drop opens a new window and is a leading event again.
        let again = a.observe(t0 + Duration::from_secs(11), d("p1", "10.0.0.1:80"));
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].count, 1);
        // A drop arriving after the window closed flushes it first.
        let mut a = Aggregator::default();
        a.observe(t0, d("p", "1.1.1.1:1"));
        a.observe(t0 + Duration::from_secs(1), d("p", "1.1.1.1:1"));
        let out = a.observe(t0 + Duration::from_secs(20), d("q", "2.2.2.2:2"));
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].pod.as_str(), out[0].count), ("p", 1));
        assert_eq!((out[1].pod.as_str(), out[1].count), ("q", 1));
    }

    #[tokio::test(start_paused = true)]
    async fn per_node_cap_counts_excess() {
        let mut a = Aggregator::new(WINDOW, 200, 4096);
        let t0 = Instant::now();
        let mut emitted = 0;
        // One pod scans 10 000 destinations in one window.
        for i in 0..10_000 {
            emitted += a
                .observe(
                    t0,
                    d("scanner", &format!("10.1.{}.{}:80", i / 250, i % 250)),
                )
                .len();
        }
        assert_eq!(emitted, 200);
        assert_eq!(a.take_dropped(), (9_800, 0));
        assert_eq!(a.take_dropped(), (0, 0), "taking resets");
        assert!(a.len() <= 200);
        // A new window has a fresh cap.
        assert_eq!(a.observe(t0 + WINDOW, d("scanner", "9.9.9.9:80")).len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn closing_events_count_against_the_cap() {
        let mut a = Aggregator::new(WINDOW, 3, 100);
        let t0 = Instant::now();
        for k in 0..3 {
            a.observe(t0, d("p", &format!("1.1.1.{k}:1")));
        }
        for k in 0..3 {
            a.observe(t0, d("p", &format!("1.1.1.{k}:1"))); // repeats
        }
        let out = a.tick(t0 + WINDOW);
        assert!(out.is_empty(), "the window already used its 3 events");
        assert_eq!(a.take_dropped(), (3, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn window_map_is_bounded() {
        let mut a = Aggregator::new(WINDOW, 10_000, 50);
        let t0 = Instant::now();
        let mut emitted = 0;
        for i in 0..500 {
            emitted += a
                .observe(t0, d("p", &format!("10.0.{}.{}:1", i / 250, i % 250)))
                .len();
        }
        assert_eq!(a.len(), 50);
        assert_eq!(emitted, 50);
        assert_eq!(a.take_dropped(), (0, 450));
        // The default configuration is bounded by its cap too.
        let mut a = Aggregator::default();
        for i in 0..50_000 {
            a.observe(t0, d(&format!("pod-{i}"), "10.0.0.1:80"));
        }
        assert!(a.len() <= NODE_CAP.min(MAX_KEYS));
    }
}
