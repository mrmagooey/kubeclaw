//! In-memory brute-force limiter for `POST /authenticate` (forgejo #2).
//!
//! Two independent counters: one per attempted username, one per source IP.
//! Each counts CONSECUTIVE failures; after `FREE_FAILURES` (5) the key is
//! backed off for 1 s, doubling with every further failure up to
//! `MAX_BACKOFF` (15 min). A success resets that username's counter and that
//! IP's counter -- and only those two. While a key is backed off the request
//! is refused before the authenticator runs (so a throttled attempt costs no
//! password check, and cannot itself extend the backoff).
//!
//! Trade-off (documented in INSTALL): the per-username counter is global, so
//! an attacker who keeps failing as `admin` from anywhere can keep the real
//! `admin` backed off from every IP -- but never for longer than the backoff
//! window (15 min) after the attacker's last failure, and the attacker must
//! keep spending failed attempts to extend it. State is per process and lost
//! on restart; the source IP is the TCP peer, so behind a proxy all clients
//! share the proxy's IP and the per-username limit is the effective one.
//!
//! Memory is bounded: entries idle for `IDLE_PRUNE` (15 min) are dropped on
//! every insert, and each map is capped at `MAX_ENTRIES`, evicting the
//! least-recently-seen key when full.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub(crate) const FREE_FAILURES: u32 = 5;
pub(crate) const INITIAL_BACKOFF: Duration = Duration::from_secs(1);
pub(crate) const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);
const IDLE_PRUNE: Duration = Duration::from_secs(15 * 60);
const MAX_ENTRIES: usize = 10_000;
/// Usernames are attacker-controlled; keys are cut to this many bytes so one
/// request cannot pin megabytes of memory.
const MAX_KEY_BYTES: usize = 256;

struct Entry {
    failures: u32,
    blocked_until: Instant,
    last_seen: Instant,
}

#[derive(Default)]
struct Table(HashMap<String, Entry>);

impl Table {
    fn remaining(&self, key: &str, now: Instant) -> Option<Duration> {
        let e = self.0.get(key)?;
        e.blocked_until
            .checked_duration_since(now)
            .filter(|d| !d.is_zero())
    }

    fn fail(&mut self, key: &str, now: Instant) {
        if !self.0.contains_key(key) {
            self.make_room(now);
        }
        let e = self.0.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            blocked_until: now,
            last_seen: now,
        });
        e.failures = e.failures.saturating_add(1);
        e.last_seen = now;
        if e.failures >= FREE_FAILURES {
            e.blocked_until = now + backoff(e.failures);
        }
    }

    fn make_room(&mut self, now: Instant) {
        self.0.retain(|_, e| {
            !now.checked_duration_since(e.last_seen)
                .is_some_and(|idle| idle > IDLE_PRUNE)
        });
        while self.0.len() >= MAX_ENTRIES {
            let oldest = self
                .0
                .iter()
                .min_by_key(|(_, e)| e.last_seen)
                .map(|(k, _)| k.clone());
            match oldest {
                Some(k) => self.0.remove(&k),
                None => break,
            };
        }
    }
}

/// 1 s at the 5th consecutive failure, doubling thereafter, capped.
fn backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(FREE_FAILURES).min(20);
    INITIAL_BACKOFF
        .saturating_mul(1u32 << doublings)
        .min(MAX_BACKOFF)
}

fn key(s: &str) -> &str {
    let mut end = s.len().min(MAX_KEY_BYTES);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[derive(Default)]
pub(crate) struct LoginLimiter {
    inner: Mutex<(Table, Table)>, // (by username, by ip)
}

impl LoginLimiter {
    /// `Some(wait)` when either key is backed off (the longer of the two).
    pub(crate) fn check(&self, username: &str, ip: &str) -> Option<Duration> {
        self.check_at(username, ip, Instant::now())
    }

    pub(crate) fn record_failure(&self, username: &str, ip: &str) {
        self.record_failure_at(username, ip, Instant::now())
    }

    /// Resets this username's counter and this IP's counter, nothing else.
    pub(crate) fn record_success(&self, username: &str, ip: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        g.0 .0.remove(key(username));
        g.1 .0.remove(key(ip));
    }

    fn check_at(&self, username: &str, ip: &str, now: Instant) -> Option<Duration> {
        let g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        match (
            g.0.remaining(key(username), now),
            g.1.remaining(key(ip), now),
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    }

    fn record_failure_at(&self, username: &str, ip: &str, now: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        // An empty username (OIDC logins carry none) has no per-username
        // counter: a shared "" key would let anyone lock out every such login.
        if !username.is_empty() {
            g.0.fail(key(username), now);
        }
        g.1.fail(key(ip), now);
    }

    #[cfg(test)]
    fn sizes(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap();
        (g.0 .0.len(), g.1 .0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fail_n(l: &LoginLimiter, user: &str, ip: &str, n: u32, now: Instant) {
        for _ in 0..n {
            l.record_failure_at(user, ip, now);
        }
    }

    #[test]
    fn four_failures_do_not_throttle_the_fifth_starts_a_one_second_backoff() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "1.1.1.1", 4, t);
        assert_eq!(l.check_at("alice", "1.1.1.1", t), None);
        fail_n(&l, "alice", "1.1.1.1", 1, t);
        assert_eq!(
            l.check_at("alice", "1.1.1.1", t),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            l.check_at("alice", "1.1.1.1", t + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn backoff_doubles_per_failure_and_caps_at_fifteen_minutes() {
        assert_eq!(backoff(5), Duration::from_secs(1));
        assert_eq!(backoff(6), Duration::from_secs(2));
        assert_eq!(backoff(7), Duration::from_secs(4));
        assert_eq!(backoff(14), Duration::from_secs(512));
        assert_eq!(backoff(15), MAX_BACKOFF);
        assert_eq!(backoff(10_000), MAX_BACKOFF);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    #[test]
    fn a_failure_after_the_wait_doubles_the_next_wait() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ip", 5, t);
        let t2 = t + Duration::from_secs(1);
        l.record_failure_at("alice", "ip", t2);
        assert_eq!(l.check_at("alice", "ip", t2), Some(Duration::from_secs(2)));
    }

    #[test]
    fn success_resets_that_username_and_that_ip_only() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ipA", 5, t);
        fail_n(&l, "bob", "ipB", 5, t);
        l.record_success("alice", "ipA");
        assert_eq!(l.check_at("alice", "ipA", t), None);
        assert!(l.check_at("bob", "ipB", t).is_some());
    }

    #[test]
    fn username_and_ip_are_independent_counters() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        // Five failures spread over five different usernames from one IP:
        // the IP is backed off, none of the usernames is.
        for u in ["a", "b", "c", "d", "e"] {
            l.record_failure_at(u, "ipA", t);
        }
        assert!(l.check_at("fresh", "ipA", t).is_some());
        assert_eq!(l.check_at("a", "ipB", t), None);
        // Five failures against one username from five IPs: the username is
        // backed off from a new IP, and no IP is.
        for ip in ["1", "2", "3", "4", "5"] {
            l.record_failure_at("victim", ip, t);
        }
        assert!(l.check_at("victim", "other-ip", t).is_some());
        assert_eq!(l.check_at("someone-else", "1", t), None);
    }

    #[test]
    fn the_longer_of_the_two_waits_is_reported() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ipA", 7, t); // 4 s on both
        fail_n(&l, "bob", "ipA", 0, t);
        l.record_success("alice", "zzz"); // clears alice only
        assert_eq!(l.check_at("bob", "ipA", t), Some(Duration::from_secs(4)));
    }

    #[test]
    fn idle_entries_are_pruned_on_insert() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        for i in 0..50 {
            l.record_failure_at(&format!("u{i}"), &format!("ip{i}"), t);
        }
        assert_eq!(l.sizes(), (50, 50));
        l.record_failure_at("late", "late-ip", t + IDLE_PRUNE + Duration::from_secs(1));
        assert_eq!(l.sizes(), (1, 1));
    }

    #[test]
    fn the_table_is_capped_by_evicting_the_least_recently_seen() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        for i in 0..MAX_ENTRIES + 25 {
            l.record_failure_at(
                &format!("u{i}"),
                "one-ip",
                t + Duration::from_millis(i as u64),
            );
        }
        let (users, ips) = l.sizes();
        assert_eq!(users, MAX_ENTRIES);
        assert_eq!(ips, 1);
        // The oldest were evicted, the newest kept.
        let g = l.inner.lock().unwrap();
        assert!(!g.0 .0.contains_key("u0"));
        assert!(g.0 .0.contains_key(&format!("u{}", MAX_ENTRIES + 24)));
    }

    #[test]
    fn oversized_usernames_are_truncated_on_a_char_boundary() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        let long = "é".repeat(1000);
        fail_n(&l, &long, "ip", 5, t);
        assert!(l.check_at(&long, "other", t).is_some());
        let g = l.inner.lock().unwrap();
        assert!(g.0 .0.keys().all(|k| k.len() <= MAX_KEY_BYTES));
    }
}
