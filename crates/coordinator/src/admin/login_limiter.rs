//! In-memory brute-force limiter for `POST /authenticate` (forgejo #2).
//!
//! Two independent counters: one per attempted username, one per source IP.
//! Each counts CONSECUTIVE failures; after `FREE_FAILURES` (5) the key is
//! backed off for 1 s, doubling with every further failure up to
//! `MAX_BACKOFF` (15 min). A success resets that username's counter only; the IP's
//! failures are never reset by a success (they decay by time), so a valid account cannot be used to
//! launder a password-spraying IP. While a key is backed off the request
//! is refused before the authenticator runs (so a throttled attempt costs no
//! password check, and cannot itself extend the backoff).
//!
//! Check-and-reserve is atomic under one mutex: an attempt that has passed
//! the check but not yet finished (argon2 takes a while) counts as a
//! provisional failure, so N parallel guesses cannot all slip past the check
//! before the first failure is recorded -- at most `FREE_FAILURES` attempts
//! per key are ever in the authenticator at once (and, once backed off, one
//! at a time). A `Reservation` dropped without an outcome (request
//! cancelled mid-check) is recorded as a failure.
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
//! every insert, and each map is capped at `MAX_ENTRIES`. At the cap, keys
//! that are not backed off (and have nothing in flight) are evicted first,
//! oldest idle first; if every key is backed off a NEW key is refused
//! instead (fails closed: an active lockout is never evicted).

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
    in_flight: u32,
    blocked_until: Instant,
    last_seen: Instant,
    /// A `throttled` audit row was already written for the current window.
    audited: bool,
}

impl Entry {
    fn blocked(&self, now: Instant) -> bool {
        self.blocked_until > now
    }
}

#[derive(Default)]
struct Table(HashMap<String, Entry>);

/// Why a reservation was refused.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) wait: Duration,
    /// True for the first refusal of a window per key: write one audit row.
    pub(crate) audit: bool,
}

impl Table {
    /// Can one more attempt on `key` be admitted? `Err(wait)` if not.
    fn admit(&self, key: &str, now: Instant) -> Result<(), Duration> {
        let Some(e) = self.0.get(key) else {
            return Ok(());
        };
        if e.blocked(now) {
            return Err(e.blocked_until - now);
        }
        // Past the free failures the key admits one attempt at a time; below
        // them, in-flight attempts count as provisional failures.
        let base = e.failures.min(FREE_FAILURES - 1);
        if base + e.in_flight >= FREE_FAILURES {
            return Err(INITIAL_BACKOFF);
        }
        Ok(())
    }

    /// Marks a refusal as audited; true if it had not been for this window.
    fn mark_audited(&mut self, key: &str) -> bool {
        match self.0.get_mut(key) {
            Some(e) if !e.audited => {
                e.audited = true;
                true
            }
            _ => false,
        }
    }

    /// Room for a NEW key: false (refuse) if the table is full of keys that
    /// cannot be evicted.
    fn make_room(&mut self, now: Instant) -> bool {
        self.0.retain(|_, e| {
            e.in_flight > 0
                || e.blocked(now)
                || now
                    .checked_duration_since(e.last_seen)
                    .map_or(true, |idle| idle <= IDLE_PRUNE)
        });
        while self.0.len() >= MAX_ENTRIES {
            let victim = self
                .0
                .iter()
                .filter(|(_, e)| e.in_flight == 0 && !e.blocked(now))
                .min_by_key(|(_, e)| e.last_seen)
                .map(|(k, _)| k.clone());
            match victim {
                Some(k) => self.0.remove(&k),
                None => return false,
            };
        }
        true
    }

    fn reserve(&mut self, key: &str, now: Instant) {
        let e = self.0.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            in_flight: 0,
            blocked_until: now,
            last_seen: now,
            audited: false,
        });
        e.in_flight += 1;
        e.last_seen = now;
    }

    /// Turns a reservation (or, without one, a bare event) into a failure.
    fn fail(&mut self, key: &str, now: Instant) {
        if !self.0.contains_key(key) && !self.make_room(now) {
            return;
        }
        let e = self.0.entry(key.to_string()).or_insert(Entry {
            failures: 0,
            in_flight: 0,
            blocked_until: now,
            last_seen: now,
            audited: false,
        });
        e.in_flight = e.in_flight.saturating_sub(1);
        e.failures = e.failures.saturating_add(1);
        e.last_seen = now;
        e.audited = false;
        if e.failures >= FREE_FAILURES {
            e.blocked_until = now + backoff(e.failures);
        }
    }

    /// Success: counters cleared; other in-flight attempts keep their slots.
    fn succeed(&mut self, key: &str, now: Instant) {
        if let Some(e) = self.0.get_mut(key) {
            e.in_flight = e.in_flight.saturating_sub(1);
            e.failures = 0;
            e.blocked_until = now;
            e.audited = false;
            if e.in_flight == 0 {
                self.0.remove(key);
            }
        }
    }

    /// Success that must NOT reset this key's failures (the per-IP counter): frees the in-flight slot only,
    /// so failures decay by time alone. Otherwise one valid account lets an attacker interleave successes
    /// and spray usernames from a single IP.
    fn succeed_keep_failures(&mut self, key: &str) {
        if let Some(e) = self.0.get_mut(key) {
            e.in_flight = e.in_flight.saturating_sub(1);
            if e.in_flight == 0 && e.failures == 0 {
                self.0.remove(key);
            }
        }
    }

    /// Releases a reservation without counting it either way.
    #[cfg(test)]
    fn release(&mut self, key: &str) {
        if let Some(e) = self.0.get_mut(key) {
            e.in_flight = e.in_flight.saturating_sub(1);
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
struct Tables {
    by_user: Table,
    by_ip: Table,
}

#[derive(Default)]
pub(crate) struct LoginLimiter {
    inner: Mutex<Tables>,
}

/// An admitted login attempt. Finish it with `success` or `failure`; if it
/// is dropped without one (cancelled request) it counts as a failure.
pub(crate) struct Reservation<'a> {
    limiter: &'a LoginLimiter,
    username: String,
    ip: String,
    done: bool,
}

impl Reservation<'_> {
    pub(crate) fn success(mut self) {
        self.done = true;
        self.limiter
            .succeed_at(&self.username, &self.ip, Instant::now());
    }

    pub(crate) fn failure(mut self) {
        self.done = true;
        self.limiter
            .record_failure_at(&self.username, &self.ip, Instant::now());
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.limiter
                .record_failure_at(&self.username, &self.ip, Instant::now());
        }
    }
}

impl LoginLimiter {
    /// Atomically checks both keys and, if both admit, reserves a slot on
    /// each. An empty username (OIDC logins carry none) has no per-username
    /// counter: a shared "" key would let anyone lock out every such login.
    pub(crate) fn reserve<'a>(
        &'a self,
        username: &str,
        ip: &str,
    ) -> Result<Reservation<'a>, Refused> {
        self.reserve_at(username, ip, Instant::now())?;
        Ok(Reservation {
            limiter: self,
            username: username.to_string(),
            ip: ip.to_string(),
            done: false,
        })
    }

    fn reserve_at(&self, username: &str, ip: &str, now: Instant) -> Result<(), Refused> {
        let (u, i) = (key(username), key(ip));
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let check_user = !u.is_empty();
        let user_res = if check_user {
            g.by_user.admit(u, now)
        } else {
            Ok(())
        };
        let ip_res = g.by_ip.admit(i, now);
        // New keys at a full table are refused (see `Table::make_room`).
        let user_full = check_user
            && user_res.is_ok()
            && !g.by_user.0.contains_key(u)
            && !g.by_user.make_room(now);
        let ip_full = ip_res.is_ok() && !g.by_ip.0.contains_key(i) && !g.by_ip.make_room(now);
        if user_res.is_err() || ip_res.is_err() || user_full || ip_full {
            let wait = [user_res.err(), ip_res.err()]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(MAX_BACKOFF);
            let mut audit = false;
            if user_res.is_err() {
                audit |= g.by_user.mark_audited(u);
            }
            if ip_res.is_err() {
                audit |= g.by_ip.mark_audited(i);
            }
            return Err(Refused { wait, audit });
        }
        if check_user {
            g.by_user.reserve(u, now);
        }
        g.by_ip.reserve(i, now);
        Ok(())
    }

    fn record_failure_at(&self, username: &str, ip: &str, now: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !username.is_empty() {
            g.by_user.fail(key(username), now);
        }
        g.by_ip.fail(key(ip), now);
    }

    /// Resets this username's counter only. The IP's slot is freed but its failures stay: they decay by time
    /// (the backoff expiring or the entry going idle), never by another account's success.
    fn succeed_at(&self, username: &str, ip: &str, now: Instant) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !username.is_empty() {
            g.by_user.succeed(key(username), now);
        }
        g.by_ip.succeed_keep_failures(key(ip));
    }

    #[cfg(test)]
    fn release_at(&self, username: &str, ip: &str) {
        let mut g = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if !username.is_empty() {
            g.by_user.release(key(username));
        }
        g.by_ip.release(key(ip));
    }

    /// Test probe: is an attempt admitted right now? (Reserves then releases.)
    #[cfg(test)]
    fn check_at(&self, username: &str, ip: &str, now: Instant) -> Option<Duration> {
        match self.reserve_at(username, ip, now) {
            Ok(()) => {
                self.release_at(username, ip);
                None
            }
            Err(r) => Some(r.wait),
        }
    }

    #[cfg(test)]
    fn sizes(&self) -> (usize, usize) {
        let g = self.inner.lock().unwrap();
        (g.by_user.0.len(), g.by_ip.0.len())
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
    fn success_resets_that_username_only_not_the_ip() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ipA", 5, t);
        fail_n(&l, "bob", "ipB", 5, t);
        l.succeed_at("alice", "ipA", t);
        // alice's own counter is clear (seen from another IP); ipA is still backed off.
        assert_eq!(l.check_at("alice", "ipC", t), None);
        assert!(l.check_at("alice", "ipA", t).is_some());
        assert!(l.check_at("bob", "ipB", t).is_some());
    }

    #[test]
    fn a_success_from_an_ip_does_not_launder_that_ips_username_spray() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        // The attacker fails against four different usernames from IP A (under the free limit)...
        for u in ["u1", "u2", "u3", "u4"] {
            l.record_failure_at(u, "ipA", t);
        }
        // ...logs in once with a valid account of their own from the same IP...
        l.reserve_at("mine", "ipA", t).unwrap();
        l.succeed_at("mine", "ipA", t);
        // ...the next failure is the IP's 5th, so the IP is throttled (a reset would have allowed 4 more).
        l.record_failure_at("u5", "ipA", t);
        assert_eq!(l.check_at("u6", "ipA", t), Some(INITIAL_BACKOFF));
        // The backoff then expires by time alone.
        assert_eq!(l.check_at("u6", "ipA", t + INITIAL_BACKOFF), None);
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
        l.succeed_at("alice", "zzz", t); // clears alice only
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
        assert!(!g.by_user.0.contains_key("u0"));
        assert!(g.by_user.0.contains_key(&format!("u{}", MAX_ENTRIES + 24)));
    }

    #[test]
    fn a_backed_off_key_survives_a_flood_of_new_keys() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "victim", "victim-ip", 5, t);
        for i in 0..MAX_ENTRIES * 2 {
            l.record_failure_at(
                &format!("n{i}"),
                "one-ip",
                t + Duration::from_millis(1 + i as u64),
            );
        }
        assert!(l
            .check_at("victim", "fresh-ip", t + Duration::from_millis(1))
            .is_some());
    }

    #[test]
    fn a_table_full_of_backed_off_keys_refuses_new_keys_instead_of_evicting() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        for i in 0..MAX_ENTRIES {
            fail_n(&l, &format!("b{i}"), "ip", 5, t);
        }
        assert!(l.reserve_at("brand-new", "other-ip", t).is_err());
        // the existing lockouts are all still there
        assert!(l.check_at("b0", "other-ip", t).is_some());
        assert_eq!(l.sizes().0, MAX_ENTRIES);
    }

    #[test]
    fn parallel_attempts_are_capped_by_in_flight_reservations() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        let admitted = (0..20)
            .filter(|_| l.reserve_at("alice", "ip", t).is_ok())
            .count();
        assert_eq!(admitted, FREE_FAILURES as usize);
        // Once they fail, the key is backed off; after the wait exactly one
        // attempt at a time is admitted.
        for _ in 0..admitted {
            l.record_failure_at("alice", "ip", t);
        }
        let later = t + Duration::from_secs(60);
        assert!(l.reserve_at("alice", "ip", later).is_ok());
        assert!(l.reserve_at("alice", "ip", later).is_err());
    }

    #[test]
    fn a_dropped_reservation_counts_as_a_failure() {
        let l = LoginLimiter::default();
        for _ in 0..5 {
            drop(l.reserve("alice", "ip").unwrap());
        }
        assert!(l.reserve("alice", "ip").is_err());
    }

    #[test]
    fn a_completed_success_frees_the_slot_and_clears_the_username_but_not_the_ip() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ip", 3, t);
        l.reserve_at("alice", "ip", t).unwrap();
        l.succeed_at("alice", "ip", t);
        assert_eq!(l.sizes(), (0, 1));
        assert_eq!(l.inner.lock().unwrap().by_ip.0["ip"].in_flight, 0);
        // Without any prior failures the IP entry is not left behind.
        let l = LoginLimiter::default();
        l.reserve_at("bob", "ip2", t).unwrap();
        l.succeed_at("bob", "ip2", t);
        assert_eq!(l.sizes(), (0, 0));
    }

    #[test]
    fn only_the_first_refusal_per_window_asks_for_an_audit_row() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        fail_n(&l, "alice", "ip", 5, t);
        assert!(l.reserve_at("alice", "ip", t).unwrap_err().audit);
        assert!(!l.reserve_at("alice", "ip", t).unwrap_err().audit);
        // a new failure opens a new window
        l.record_failure_at("alice", "ip", t + Duration::from_secs(1));
        assert!(
            l.reserve_at("alice", "ip", t + Duration::from_secs(1))
                .unwrap_err()
                .audit
        );
    }

    #[test]
    fn oversized_usernames_are_truncated_on_a_char_boundary() {
        let l = LoginLimiter::default();
        let t = Instant::now();
        let long = "é".repeat(1000);
        fail_n(&l, &long, "ip", 5, t);
        assert!(l.check_at(&long, "other", t).is_some());
        let g = l.inner.lock().unwrap();
        assert!(g.by_user.0.keys().all(|k| k.len() <= MAX_KEY_BYTES));
    }
}
