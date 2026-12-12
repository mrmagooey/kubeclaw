//! Brute-force limiter for `POST /v1/session` (forgejo #2), as rows shared by every replica (HA-D19); the arithmetic and SQL live in
//! `kubeclaw_store::login_attempt`.
//!
//! Two independent counters: one per attempted username, one per source IP. Each counts CONSECUTIVE failures; after `FREE_FAILURES` (5) the
//! key is backed off for 1 s, doubling with every further failure up to `MAX_BACKOFF` (15 min). A success resets that username's counter
//! only; the IP's failures are never reset by a success (they decay by time), so a valid account cannot be used to launder a
//! password-spraying IP. While a key is backed off the request is refused before the authenticator runs (so a throttled attempt costs no
//! password check, and cannot itself extend the backoff).
//!
//! Check-and-reserve is one database transaction: an attempt that has passed the check but not yet finished (argon2 takes a while) is a
//! committed `in_flight` increment that counts as a provisional failure, so N parallel guesses cannot all slip past the check before the
//! first failure is recorded -- on any replica. No transaction is held across the password check. A `Reservation` dropped without an
//! outcome (request cancelled mid-check) is recorded as a failure by a task spawned on the runtime; a reservation of a process that died is
//! folded into failures by the store after 60 s.
//!
//! Trade-off (documented in INSTALL): the per-username counter is global, so an attacker who keeps failing as `admin` from anywhere can keep
//! the real `admin` backed off from every IP -- but never for longer than the backoff window (15 min) after the attacker's last failure.
//! The source IP is the TCP peer, so behind a proxy all clients share the proxy's IP and the per-username limit is the effective one.
//!
//! Table size is bounded per key kind (`MAX_ENTRIES`); idle rows are pruned hourly. A database error FAILS CLOSED: the login is refused with
//! `500` (never admitted).

use chrono::{DateTime, Utc};
use kubeclaw_store::login_attempt::{self as store, Caps, Reserve};
use sqlx::PgPool;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::task::JoinHandle;

#[cfg(test)]
const FREE_FAILURES: u32 = store::FREE_FAILURES;
const INITIAL_BACKOFF: Duration = Duration::from_secs(store::INITIAL_BACKOFF_SECS as u64);
#[cfg(test)]
const MAX_BACKOFF: Duration = Duration::from_secs(store::MAX_BACKOFF_SECS as u64);
#[cfg(test)]
const IDLE_PRUNE: Duration = Duration::from_secs(store::IDLE_PRUNE_SECS as u64);

/// Why a reservation was refused.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) wait: Duration,
    /// True for the first refusal of a window per key: write one audit row.
    pub(crate) audit: bool,
    /// The limiter itself failed (database error): answer `500`, not `429`.
    pub(crate) fail_closed: bool,
}

pub(crate) struct LoginLimiter {
    pool: PgPool,
    caps: Caps,
    /// Failure records of dropped reservations, spawned because `Drop` cannot await.
    dropped: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

/// An admitted login attempt. Finish it with `success` or `failure`; if it is dropped without one (cancelled request) it counts as a
/// failure.
pub(crate) struct Reservation<'a> {
    limiter: &'a LoginLimiter,
    username: String,
    ip: String,
    done: bool,
}

impl Reservation<'_> {
    /// `done` is set only after the store call returns: a handler cancelled mid-call drops the reservation un-done, and `Drop` records
    /// the failure instead of losing the outcome.
    pub(crate) async fn success(mut self) {
        self.limiter.succeed(&self.username, &self.ip).await;
        self.done = true;
    }

    pub(crate) async fn failure(mut self) {
        self.limiter.record_failure(&self.username, &self.ip).await;
        self.done = true;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "a login reservation was dropped outside a runtime; its failure is not recorded"
            );
            return;
        };
        let (pool, caps) = (self.limiter.pool.clone(), self.limiter.caps);
        let (username, ip) = (
            std::mem::take(&mut self.username),
            std::mem::take(&mut self.ip),
        );
        let task = handle.spawn(async move {
            if let Err(e) = store::fail_at(&pool, None, user_of(&username), &ip, caps).await {
                tracing::warn!(error = %e, "recording a cancelled login as a failure failed");
            }
        });
        let mut pending = self
            .limiter
            .dropped
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        pending.retain(|t| !t.is_finished());
        pending.push(task);
    }
}

fn user_of(username: &str) -> Option<&str> {
    Some(username).filter(|u| !u.is_empty())
}

impl LoginLimiter {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self {
            pool,
            caps: Caps::default(),
            dropped: Arc::default(),
        }
    }

    /// Test constructor: a smaller table cap per key kind.
    #[cfg(test)]
    fn with_max_entries(pool: PgPool, max_entries: usize) -> Self {
        Self {
            caps: Caps { max_entries },
            ..Self::new(pool)
        }
    }

    /// Atomically checks both keys and, if both admit, reserves a slot on each. An empty username (OIDC logins carry none) has no
    /// per-username counter: a shared "" key would let anyone lock out every such login.
    pub(crate) async fn reserve<'a>(
        &'a self,
        username: &str,
        ip: &str,
    ) -> Result<Reservation<'a>, Refused> {
        self.reserve_inner(username, ip, None).await?;
        Ok(Reservation {
            limiter: self,
            username: username.to_string(),
            ip: ip.to_string(),
            done: false,
        })
    }

    async fn reserve_inner(
        &self,
        username: &str,
        ip: &str,
        now: Option<DateTime<Utc>>,
    ) -> Result<(), Refused> {
        match store::reserve_at(&self.pool, now, user_of(username), ip, self.caps).await {
            Ok(Reserve::Admitted) => Ok(()),
            Ok(Reserve::Refused { wait, audit }) => Err(Refused {
                wait,
                audit,
                fail_closed: false,
            }),
            Err(e) => {
                tracing::error!(error = %e, "the login limiter failed; refusing the login");
                Err(Refused {
                    wait: INITIAL_BACKOFF,
                    audit: false,
                    fail_closed: true,
                })
            }
        }
    }

    async fn record_failure(&self, username: &str, ip: &str) {
        self.record_failure_inner(username, ip, None).await;
    }

    async fn record_failure_inner(&self, username: &str, ip: &str, now: Option<DateTime<Utc>>) {
        if let Err(e) = store::fail_at(&self.pool, now, user_of(username), ip, self.caps).await {
            tracing::warn!(error = %e, "recording a failed login failed");
        }
    }

    /// Resets this username's counter only. The IP's slot is freed but its failures stay: they decay by time, never by another account's
    /// success.
    async fn succeed(&self, username: &str, ip: &str) {
        if let Err(e) = store::succeed_at(&self.pool, None, user_of(username), ip).await {
            tracing::warn!(error = %e, "recording a successful login failed");
        }
    }

    /// Test: waits for every failure record spawned by a dropped reservation.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        let tasks = std::mem::take(&mut *self.dropped.lock().unwrap_or_else(|p| p.into_inner()));
        for t in tasks {
            t.await.expect("a failure-recording task");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as Cd;

    async fn limiter() -> (LoginLimiter, kubeclaw_test_support::Guard) {
        let (pool, g) = kubeclaw_test_support::fresh_db().await;
        (LoginLimiter::new(pool), g)
    }

    impl LoginLimiter {
        async fn reserve_at(
            &self,
            username: &str,
            ip: &str,
            now: DateTime<Utc>,
        ) -> Result<(), Refused> {
            self.reserve_inner(username, ip, Some(now)).await
        }

        async fn record_failure_at(&self, username: &str, ip: &str, now: DateTime<Utc>) {
            self.record_failure_inner(username, ip, Some(now)).await;
        }

        async fn succeed_at(&self, username: &str, ip: &str) {
            self.succeed(username, ip).await;
        }

        async fn release_at(&self, username: &str, ip: &str) {
            store::release_at(&self.pool, user_of(username), ip)
                .await
                .unwrap();
        }

        /// Test probe: is an attempt admitted right now? (Reserves then releases.)
        async fn check_at(&self, username: &str, ip: &str, now: DateTime<Utc>) -> Option<Duration> {
            match self.reserve_at(username, ip, now).await {
                Ok(()) => {
                    self.release_at(username, ip).await;
                    None
                }
                Err(r) => Some(r.wait),
            }
        }

        async fn sizes(&self) -> (usize, usize) {
            let (u, i) = store::key_counts(&self.pool).await.unwrap();
            (u as usize, i as usize)
        }
    }

    async fn fail_n(l: &LoginLimiter, user: &str, ip: &str, n: u32, now: DateTime<Utc>) {
        for _ in 0..n {
            l.record_failure_at(user, ip, now).await;
        }
    }

    fn secs(n: i64) -> Cd {
        Cd::seconds(n)
    }

    async fn in_flight(l: &LoginLimiter, key: &str) -> i32 {
        sqlx::query_scalar("SELECT in_flight FROM login_attempt WHERE key = $1")
            .bind(key)
            .fetch_one(&l.pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn four_failures_do_not_throttle_the_fifth_starts_a_one_second_backoff() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "1.1.1.1", 4, t).await;
        assert_eq!(l.check_at("alice", "1.1.1.1", t).await, None);
        fail_n(&l, "alice", "1.1.1.1", 1, t).await;
        assert_eq!(
            l.check_at("alice", "1.1.1.1", t).await,
            Some(Duration::from_secs(1))
        );
        assert_eq!(l.check_at("alice", "1.1.1.1", t + secs(1)).await, None);
    }

    #[test]
    fn backoff_doubles_per_failure_and_caps_at_fifteen_minutes() {
        let backoff = |n| Duration::from_secs(store::backoff_secs(n) as u64);
        assert_eq!(backoff(5), Duration::from_secs(1));
        assert_eq!(backoff(6), Duration::from_secs(2));
        assert_eq!(backoff(7), Duration::from_secs(4));
        assert_eq!(backoff(14), Duration::from_secs(512));
        assert_eq!(backoff(15), MAX_BACKOFF);
        assert_eq!(backoff(10_000), MAX_BACKOFF);
        assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    }

    #[tokio::test]
    async fn a_failure_after_the_wait_doubles_the_next_wait() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ip", 5, t).await;
        let t2 = t + secs(1);
        l.record_failure_at("alice", "ip", t2).await;
        assert_eq!(
            l.check_at("alice", "ip", t2).await,
            Some(Duration::from_secs(2))
        );
    }

    #[tokio::test]
    async fn success_resets_that_username_only_not_the_ip() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ipA", 5, t).await;
        fail_n(&l, "bob", "ipB", 5, t).await;
        l.succeed_at("alice", "ipA").await;
        // alice's own counter is clear (seen from another IP); ipA is still backed off.
        assert_eq!(l.check_at("alice", "ipC", t).await, None);
        assert!(l.check_at("alice", "ipA", t).await.is_some());
        assert!(l.check_at("bob", "ipB", t).await.is_some());
    }

    #[tokio::test]
    async fn a_success_from_an_ip_does_not_launder_that_ips_username_spray() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        // The attacker fails against four different usernames from IP A (under the free limit)...
        for u in ["u1", "u2", "u3", "u4"] {
            l.record_failure_at(u, "ipA", t).await;
        }
        // ...logs in once with a valid account of their own from the same IP...
        l.reserve_at("mine", "ipA", t).await.unwrap();
        l.succeed_at("mine", "ipA").await;
        // ...the next failure is the IP's 5th, so the IP is throttled (a reset would have allowed 4 more).
        l.record_failure_at("u5", "ipA", t).await;
        assert_eq!(l.check_at("u6", "ipA", t).await, Some(INITIAL_BACKOFF));
        // The backoff then expires by time alone.
        assert_eq!(l.check_at("u6", "ipA", t + secs(1)).await, None);
    }

    #[tokio::test]
    async fn username_and_ip_are_independent_counters() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        // Five failures spread over five different usernames from one IP:
        // the IP is backed off, none of the usernames is.
        for u in ["a", "b", "c", "d", "e"] {
            l.record_failure_at(u, "ipA", t).await;
        }
        assert!(l.check_at("fresh", "ipA", t).await.is_some());
        assert_eq!(l.check_at("a", "ipB", t).await, None);
        // Five failures against one username from five IPs: the username is
        // backed off from a new IP, and no IP is.
        for ip in ["1", "2", "3", "4", "5"] {
            l.record_failure_at("victim", ip, t).await;
        }
        assert!(l.check_at("victim", "other-ip", t).await.is_some());
        assert_eq!(l.check_at("someone-else", "1", t).await, None);
    }

    #[tokio::test]
    async fn the_longer_of_the_two_waits_is_reported() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ipA", 7, t).await; // 4 s on both
        fail_n(&l, "bob", "ipA", 0, t).await;
        l.succeed_at("alice", "zzz").await; // clears alice only
        assert_eq!(
            l.check_at("bob", "ipA", t).await,
            Some(Duration::from_secs(4))
        );
    }

    #[tokio::test]
    async fn idle_entries_are_pruned_on_insert() {
        let (l, _g) = limiter().await;
        let old = Utc::now() - Cd::seconds(IDLE_PRUNE.as_secs() as i64 + 1);
        for i in 0..50 {
            l.record_failure_at(&format!("u{i}"), &format!("ip{i}"), old)
                .await;
        }
        assert_eq!(l.sizes().await, (50, 50));
        l.record_failure_at("late", "late-ip", Utc::now()).await;
        // The hourly prune (a separate pass in the store, not the insert) drops the idle rows.
        store::prune_idle(&l.pool).await.unwrap();
        assert_eq!(l.sizes().await, (1, 1));
    }

    #[tokio::test]
    async fn a_key_idle_past_the_prune_window_starts_afresh_without_a_prune_pass() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ip", 4, t).await;
        let later = t + Cd::minutes(16);
        // Five free attempts again, as with the former in-memory limiter.
        for i in 0..5 {
            l.record_failure_at("alice", "ip", later).await;
            let want = if i < 4 { None } else { Some(INITIAL_BACKOFF) };
            assert_eq!(l.check_at("alice", "ip", later).await, want, "failure {i}");
        }
    }

    #[tokio::test]
    async fn a_cancelled_failure_call_is_still_recorded() {
        let (l, _g) = limiter().await;
        let r = l.reserve("alice", "ip").await.unwrap();
        // Zero timeout: the store call is polled once, then dropped mid-flight.
        let _ = tokio::time::timeout(Duration::ZERO, r.failure()).await;
        l.settled().await;
        let (f, i): (i32, i32) = sqlx::query_as(
            "SELECT failures, in_flight FROM login_attempt WHERE key = 'user:alice'",
        )
        .fetch_one(&l.pool)
        .await
        .unwrap();
        assert_eq!((f, i), (1, 0));
    }

    #[tokio::test]
    async fn the_table_is_capped_by_evicting_the_least_recently_seen() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let l = LoginLimiter::with_max_entries(pool, 50);
        let t = Utc::now();
        for i in 0..75 {
            l.record_failure_at(&format!("u{i}"), "one-ip", t + Cd::milliseconds(i))
                .await;
        }
        let (users, ips) = l.sizes().await;
        assert_eq!(users, 50);
        assert_eq!(ips, 1);
        // The oldest were evicted, the newest kept.
        let has = |k: &'static str| {
            let pool = l.pool.clone();
            async move {
                sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS (SELECT 1 FROM login_attempt WHERE key = $1)",
                )
                .bind(k)
                .fetch_one(&pool)
                .await
                .unwrap()
            }
        };
        assert!(!has("user:u0").await);
        assert!(has("user:u74").await);
    }

    #[tokio::test]
    async fn a_backed_off_key_survives_a_flood_of_new_keys() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let l = LoginLimiter::with_max_entries(pool, 50);
        let t = Utc::now();
        fail_n(&l, "victim", "victim-ip", 5, t).await;
        for i in 0..100 {
            l.record_failure_at(&format!("n{i}"), "one-ip", t + Cd::milliseconds(1 + i))
                .await;
        }
        assert!(l
            .check_at("victim", "fresh-ip", t + Cd::milliseconds(1))
            .await
            .is_some());
    }

    #[tokio::test]
    async fn a_table_full_of_backed_off_keys_refuses_new_keys_instead_of_evicting() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let l = LoginLimiter::with_max_entries(pool, 50);
        let t = Utc::now();
        for i in 0..50 {
            fail_n(&l, &format!("b{i}"), "ip", 5, t).await;
        }
        assert!(l.reserve_at("brand-new", "other-ip", t).await.is_err());
        // the existing lockouts are all still there
        assert!(l.check_at("b0", "other-ip", t).await.is_some());
        assert_eq!(l.sizes().await.0, 50);
    }

    #[tokio::test]
    async fn parallel_attempts_are_capped_by_in_flight_reservations() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        let mut admitted = 0;
        for _ in 0..20 {
            if l.reserve_at("alice", "ip", t).await.is_ok() {
                admitted += 1;
            }
        }
        assert_eq!(admitted, FREE_FAILURES as usize);
        // Once they fail, the key is backed off; after the wait exactly one
        // attempt at a time is admitted.
        for _ in 0..admitted {
            l.record_failure_at("alice", "ip", t).await;
        }
        let later = t + secs(60);
        assert!(l.reserve_at("alice", "ip", later).await.is_ok());
        assert!(l.reserve_at("alice", "ip", later).await.is_err());
    }

    #[tokio::test]
    async fn a_dropped_reservation_counts_as_a_failure() {
        let (l, _g) = limiter().await;
        for _ in 0..5 {
            drop(l.reserve("alice", "ip").await.unwrap());
            l.settled().await;
        }
        assert!(l.reserve("alice", "ip").await.is_err());
    }

    #[tokio::test]
    async fn login_backoff_survives_a_new_limiter_on_the_same_database() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let first = LoginLimiter::new(pool.clone());
        for _ in 0..5 {
            first.record_failure("alice", "ip").await;
        }
        drop(first);
        let second = LoginLimiter::new(pool);
        let refused = second
            .reserve("alice", "other-ip")
            .await
            .err()
            .expect("still backed off");
        assert!(!refused.fail_closed && refused.wait <= INITIAL_BACKOFF);
    }

    #[tokio::test]
    async fn a_dropped_reservation_on_one_limiter_counts_against_another() {
        let (pool, _g) = kubeclaw_test_support::fresh_db().await;
        let (a, b) = (LoginLimiter::new(pool.clone()), LoginLimiter::new(pool));
        for _ in 0..5 {
            drop(a.reserve("alice", "ip").await.unwrap());
            a.settled().await;
        }
        assert!(b.reserve("alice", "other-ip").await.is_err());
    }

    #[tokio::test]
    async fn a_completed_success_frees_the_slot_and_clears_the_username_but_not_the_ip() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ip", 3, t).await;
        l.reserve_at("alice", "ip", t).await.unwrap();
        l.succeed_at("alice", "ip").await;
        assert_eq!(l.sizes().await, (0, 1));
        assert_eq!(in_flight(&l, "ip:ip").await, 0);
        // Without any prior failures the IP entry is not left behind.
        let (l, _g) = limiter().await;
        l.reserve_at("bob", "ip2", t).await.unwrap();
        l.succeed_at("bob", "ip2").await;
        assert_eq!(l.sizes().await, (0, 0));
    }

    #[tokio::test]
    async fn only_the_first_refusal_per_window_asks_for_an_audit_row() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        fail_n(&l, "alice", "ip", 5, t).await;
        assert!(l.reserve_at("alice", "ip", t).await.unwrap_err().audit);
        assert!(!l.reserve_at("alice", "ip", t).await.unwrap_err().audit);
        // a new failure opens a new window
        l.record_failure_at("alice", "ip", t + secs(1)).await;
        assert!(
            l.reserve_at("alice", "ip", t + secs(1))
                .await
                .unwrap_err()
                .audit
        );
    }

    #[tokio::test]
    async fn oversized_usernames_are_truncated_on_a_char_boundary() {
        let (l, _g) = limiter().await;
        let t = Utc::now();
        let long = "é".repeat(1000);
        fail_n(&l, &long, "ip", 5, t).await;
        assert!(l.check_at(&long, "other", t).await.is_some());
        let longest: i32 = sqlx::query_scalar(
            "SELECT max(octet_length(key)) FROM login_attempt WHERE starts_with(key, 'user:')",
        )
        .fetch_one(&l.pool)
        .await
        .unwrap();
        assert!(longest as usize <= "user:".len() + 256);
    }
}
