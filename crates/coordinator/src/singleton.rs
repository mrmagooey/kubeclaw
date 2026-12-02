//! The coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md section 1).
//!
//! Startup recovery claims every foreign unfinished turn row and `sweep_on_start` cancels every pending approval, both correct only
//! while no other coordinator is alive. A session-level Postgres advisory lock, held for the life of the process on a DEDICATED
//! connection (outside the pool), makes that true: [`acquire`] waits for it before migrations, [`SingletonLock::release`] gives it back
//! last, and the `singleton_lock` loop notices a lost session, re-takes the lock and exits 70 when someone else holds it.
//!
//! Advisory locks are scoped per database, so coordinators on different databases never contend. The lock needs a session-mode
//! connection: behind a transaction pooler it means nothing (docs/INSTALL.md says so; nothing detects it).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_metrics::Gauge;
use sqlx::{Connection, PgConnection};
use tokio::task::JoinHandle;

use crate::supervise::{FailureEpisode, LoopHandle, Transition};

/// Process exit code of a coordinator that lost the lock to another holder.
pub const LOST_EXIT_CODE: i32 = 70;
/// How often a waiting process retries `pg_try_advisory_lock`.
pub const POLL_EVERY: Duration = Duration::from_secs(2);
/// How often a waiting process repeats its WARN.
pub const WARN_EVERY: Duration = Duration::from_secs(30);
/// The longest an own zombie session is waited out after a connection loss (the server-side keepalives release it in ~25 s).
pub const ZOMBIE_BOUND: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

static HELD: Gauge = Gauge::new(
    "kubeclaw_coordinator_singleton_held",
    "1 while this coordinator holds the Postgres singleton lock, 0 otherwise (and before it is acquired).",
);

/// Appends `kubeclaw_coordinator_singleton_held` (HELP and TYPE always; 0 until acquired), for `metrics::render_all`.
pub fn render(out: &mut String) {
    HELD.render(out);
}

/// Whether this process currently holds the lock (the gauge).
pub fn held() -> bool {
    HELD.get() >= 1.0
}

/// The two 32-bit halves Postgres stores for a bigint advisory key in `pg_locks`: `classid` is the high half, `objid` the low half.
/// The key is signed, so both are masked (the SQL does the same with `& 4294967295`).
pub fn split_key(k: i64) -> (u32, u32) {
    (((k >> 32) & 0xFFFF_FFFF) as u32, (k & 0xFFFF_FFFF) as u32)
}

pub use kubeclaw_store::singleton::{
    lock_key, read_holder, read_identity, try_lock, HolderRow, LockIdentity, HOLDER_SQL, LOCK_NAME,
};

/// What the holder of a lock we failed to take is, relative to the identity we recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderClass {
    /// Our own earlier session, still known to the server: wait for it to be released.
    Zombie,
    /// Someone else (a different pid or backend start, a NULL backend start, or the database restarted since we recorded).
    Foreign,
    /// No holder row is visible.
    Absent,
}

/// Classifies the holder. It is our zombie only if the postmaster start is unchanged AND the pid AND the backend start match (a NULL
/// backend start is never equal). A changed postmaster start means no session of ours can have survived. The pid check is advisory;
/// a false "foreign" only makes the process exit, which is safe.
pub fn classify(saved: &LockIdentity, holder: Option<&HolderRow>) -> HolderClass {
    let Some(h) = holder else {
        return HolderClass::Absent;
    };
    let own = h.postmaster_start == saved.postmaster_start
        && h.pid == saved.pid
        && h.backend_start.is_some()
        && h.backend_start == saved.backend_start;
    if own {
        HolderClass::Zombie
    } else {
        HolderClass::Foreign
    }
}

/// Why the lock counts as lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossReason {
    Foreign,
    ZombieBound,
    NoHolder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Retry,
    Lost(LossReason),
}

/// Decides, per failed `pg_try_advisory_lock`, whether to keep retrying: a foreign holder is lost at once; a zombie is waited out for
/// `bound` from the FIRST failure; no visible holder is lost on the second failure in a row.
#[derive(Debug)]
pub struct LossTracker {
    bound: Duration,
    first_false: Option<Duration>,
    absent_in_a_row: u32,
}

impl LossTracker {
    pub fn new(bound: Duration) -> Self {
        Self {
            bound,
            first_false: None,
            absent_in_a_row: 0,
        }
    }

    /// `now` is the clock's reading at this failure.
    pub fn observe(&mut self, class: HolderClass, now: Duration) -> Verdict {
        let first = *self.first_false.get_or_insert(now);
        match class {
            HolderClass::Foreign => Verdict::Lost(LossReason::Foreign),
            HolderClass::Zombie => {
                self.absent_in_a_row = 0;
                if now.saturating_sub(first) >= self.bound {
                    Verdict::Lost(LossReason::ZombieBound)
                } else {
                    Verdict::Retry
                }
            }
            HolderClass::Absent => {
                self.absent_in_a_row += 1;
                if self.absent_in_a_row >= 2 {
                    Verdict::Lost(LossReason::NoHolder)
                } else {
                    Verdict::Retry
                }
            }
        }
    }
}

/// A monotonic clock, injectable so the zombie bound is testable.
pub trait Clock: Send + Sync {
    /// Time since an arbitrary fixed origin.
    fn now(&self) -> Duration;
}

/// The real clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        static START: OnceLock<std::time::Instant> = OnceLock::new();
        START.get_or_init(std::time::Instant::now).elapsed()
    }
}

/// The action taken when the lock is lost to another holder; production calls `std::process::exit`, tests record the code.
pub type LockLossExit = Arc<dyn Fn(i32) + Send + Sync>;

/// The production exit action: `std::process::exit`.
pub fn process_exit() -> LockLossExit {
    Arc::new(|code| std::process::exit(code))
}

/// The loop's timings (the defaults are the spec's; tests shorten them).
#[derive(Debug, Clone, Copy)]
pub struct LoopTiming {
    pub ping_every: Duration,
    pub ping_timeout: Duration,
    pub reconnect_every: Duration,
    pub zombie_bound: Duration,
}

impl Default for LoopTiming {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_secs(10),
            ping_timeout: Duration::from_secs(5),
            reconnect_every: Duration::from_secs(2),
            zombie_bound: ZOMBIE_BOUND,
        }
    }
}

/// The outcome of [`acquire`].
#[derive(Debug)]
pub enum Acquired {
    Held(SingletonLock),
    /// The shutdown signal arrived while waiting: nothing was started, the caller exits 0.
    Shutdown,
}

struct Inner {
    url: String,
    key: i64,
    conn: tokio::sync::Mutex<Option<PgConnection>>,
    identity: Mutex<LockIdentity>,
    released: AtomicBool,
}

/// The held lock: the dedicated connection and the identity of its session. Dropping it without [`release`](Self::release) closes the
/// connection (never returns it to a pool), which frees the lock on the server.
pub struct SingletonLock {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for SingletonLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SingletonLock")
            .field("identity", &self.identity())
            .finish_non_exhaustive()
    }
}

impl Drop for SingletonLock {
    fn drop(&mut self) {
        if self.inner.released.swap(true, Ordering::SeqCst) {
            return;
        }
        HELD.set(0.0);
        // Dropping the connection closes its socket. When the loop is mid-operation it holds the mutex: it sees `released` next and drops it.
        if let Ok(mut c) = self.inner.conn.try_lock() {
            drop(c.take());
        }
    }
}

impl SingletonLock {
    /// The recorded identity of the lock session.
    pub fn identity(&self) -> LockIdentity {
        self.inner
            .identity
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// The advisory key.
    pub fn key(&self) -> i64 {
        self.inner.key
    }

    /// `pg_advisory_unlock`, then closes the connection. Called LAST by `serve`, after the loops, `shutdown_agents` and `release_leases`.
    pub async fn release(self) {
        if self.inner.released.swap(true, Ordering::SeqCst) {
            return;
        }
        HELD.set(0.0);
        let mut guard = self.inner.conn.lock().await;
        if let Some(mut c) = guard.take() {
            if let Err(e) = kubeclaw_store::singleton::unlock(&mut c, self.inner.key).await {
                tracing::warn!(error = %e, "releasing the singleton lock failed; closing its connection frees it");
            }
            let _ = c.close().await;
        }
    }

    /// Spawns the supervised `singleton_lock` loop (conditional: see `supervise::CONDITIONAL_LOOP_NAMES`). It ends on `shutdown`, or
    /// after the lock was released. `exit` runs with [`LOST_EXIT_CODE`] after `supervise::mark_shutting_down` when the lock is lost.
    pub fn spawn_loop(
        &self,
        shutdown: Shutdown,
        exit: LockLossExit,
        clock: Arc<dyn Clock>,
        timing: LoopTiming,
    ) -> JoinHandle<()> {
        let inner = self.inner.clone();
        crate::supervise::spawn_loop("singleton_lock", move |h| {
            run_loop(inner, h, shutdown, exit, clock, timing)
        })
    }

    /// [`spawn_loop`](Self::spawn_loop) with the production exit, clock and timings.
    pub fn spawn_default_loop(&self, shutdown: Shutdown) -> JoinHandle<()> {
        self.spawn_loop(
            shutdown,
            process_exit(),
            Arc::new(SystemClock),
            LoopTiming::default(),
        )
    }

    /// Test hook: a lock with NO connection and the given recorded identity, as if its session were lost; the loop reconnects.
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn detached(url: &str, key: i64, identity: LockIdentity) -> Self {
        SingletonLock {
            inner: Arc::new(Inner {
                url: url.to_string(),
                key,
                conn: tokio::sync::Mutex::new(None),
                identity: Mutex::new(identity),
                released: AtomicBool::new(false),
            }),
        }
    }

    /// Test hook: replaces the recorded identity (to simulate a changed postmaster start, say).
    #[cfg(any(test, feature = "test-hooks"))]
    pub fn set_identity(&self, identity: LockIdentity) {
        *self
            .inner
            .identity
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = identity;
    }
}

/// A fresh session connection with the server-side TCP keepalives set, so a dead peer's session (and its lock) is gone within ~25 s.
/// (sqlx 0.8 has no client-side socket keepalive option; the server-side setting is the contract and the 10 s ping covers the client.)
async fn connect_session(url: &str) -> anyhow::Result<PgConnection> {
    let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, PgConnection::connect(url))
        .await
        .context("timed out connecting for the singleton lock")?
        .context("connecting for the singleton lock")?;
    for (statement, e) in kubeclaw_store::singleton::set_keepalives(&mut conn).await {
        tracing::warn!(error = %e, statement, "could not set a keepalive on the singleton lock session");
    }
    Ok(conn)
}

/// Takes the lock on a dedicated connection to `url`, waiting while another coordinator holds it: polls every 2 s and logs a WARN every
/// 30 s. `wait` is `None` in production (never times out) and a bound in tests (exceeding it is an error, so a mistaken test fails
/// instead of hanging). The shutdown signal during the wait returns [`Acquired::Shutdown`].
pub async fn acquire(
    url: &str,
    shutdown: Shutdown,
    wait: Option<Duration>,
) -> anyhow::Result<Acquired> {
    acquire_with(url, shutdown, wait, POLL_EVERY).await
}

/// [`acquire`] with a chosen poll interval (tests).
pub async fn acquire_with(
    url: &str,
    shutdown: Shutdown,
    wait: Option<Duration>,
    poll: Duration,
) -> anyhow::Result<Acquired> {
    let started = tokio::time::Instant::now();
    let mut conn = connect_session(url).await?;
    let key = lock_key(&mut conn)
        .await
        .context("computing the singleton lock key")?;
    let mut last_warn: Option<tokio::time::Instant> = None;
    loop {
        if try_lock(&mut conn, key)
            .await
            .context("taking the singleton lock")?
        {
            let identity = read_identity(&mut conn)
                .await
                .context("reading the singleton lock session identity")?;
            tracing::info!(pid = identity.pid, waited = ?started.elapsed(), "singleton lock acquired");
            HELD.set(1.0);
            return Ok(Acquired::Held(SingletonLock {
                inner: Arc::new(Inner {
                    url: url.to_string(),
                    key,
                    conn: tokio::sync::Mutex::new(Some(conn)),
                    identity: Mutex::new(identity),
                    released: AtomicBool::new(false),
                }),
            }));
        }
        if last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
            tracing::warn!(waited = ?started.elapsed(), "another coordinator holds the singleton lock; waiting");
            last_warn = Some(tokio::time::Instant::now());
        }
        let mut nap = poll;
        if let Some(w) = wait {
            let left = w.saturating_sub(started.elapsed());
            if left.is_zero() {
                let _ = conn.close().await;
                anyhow::bail!("timed out after {w:?} waiting for the singleton lock");
            }
            nap = nap.min(left);
        }
        tokio::select! {
            _ = shutdown.clone().wait() => {
                let _ = conn.close().await;
                tracing::info!("shutdown signal received while waiting for the singleton lock");
                return Ok(Acquired::Shutdown);
            }
            _ = tokio::time::sleep(nap) => {}
        }
    }
}

enum Recovered {
    Held,
    Lost(LossReason),
    /// Shutdown or release: stop quietly.
    Stopped,
}

fn stopped(inner: &Inner, shutdown: &Shutdown) -> bool {
    inner.released.load(Ordering::SeqCst) || shutdown.is_triggered()
}

async fn nap(shutdown: &Shutdown, d: Duration) {
    tokio::select! {
        _ = shutdown.clone().wait() => {}
        _ = tokio::time::sleep(d) => {}
    }
}

async fn ping(inner: &Inner, timeout: Duration) -> Result<(), String> {
    let mut guard = inner.conn.lock().await;
    let Some(conn) = guard.as_mut() else {
        return Err("no connection".to_string());
    };
    match tokio::time::timeout(timeout, kubeclaw_store::singleton::ping(conn)).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err(format!("no answer within {timeout:?}")),
    }
}

/// Reconnects and re-takes the lock after a connection loss (spec section 1, "The loop", steps 1-5).
async fn recover(
    inner: &Inner,
    shutdown: &Shutdown,
    clock: &dyn Clock,
    timing: LoopTiming,
) -> Recovered {
    let saved = inner
        .identity
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let mut tracker = LossTracker::new(timing.zombie_bound);
    let mut episode = FailureEpisode::default();
    let mut conn: Option<PgConnection> = None;
    loop {
        if stopped(inner, shutdown) {
            return Recovered::Stopped;
        }
        let Some(c) = conn.as_mut() else {
            // Database unreachable: retry without bound, nothing can be written through it.
            match connect_session(&inner.url).await {
                Ok(c) => {
                    if episode.observe(false) == Transition::Recovered {
                        tracing::info!("singleton lock: the database is reachable again");
                    }
                    conn = Some(c);
                }
                Err(e) => {
                    if episode.observe(true) == Transition::Failed {
                        tracing::warn!(error = %e, "singleton lock: cannot reconnect to the database; retrying");
                    }
                    nap(shutdown, timing.reconnect_every).await;
                }
            }
            continue;
        };
        match try_lock(c, inner.key).await {
            Err(e) => {
                tracing::warn!(error = %e, "singleton lock: re-taking the lock failed; reconnecting");
                conn = None;
                nap(shutdown, timing.reconnect_every).await;
            }
            Ok(true) => match read_identity(c).await {
                Err(e) => {
                    tracing::warn!(error = %e, "singleton lock: reading the new session identity failed; reconnecting");
                    conn = None;
                    nap(shutdown, timing.reconnect_every).await;
                }
                Ok(identity) => {
                    let mut guard = inner.conn.lock().await;
                    let mut c = conn.take().expect("connection present");
                    if inner.released.load(Ordering::SeqCst) {
                        // Released while reconnecting: give the lock straight back.
                        let _ = kubeclaw_store::singleton::unlock(&mut c, inner.key).await;
                        let _ = c.close().await;
                        return Recovered::Stopped;
                    }
                    tracing::info!(
                        pid = identity.pid,
                        "singleton lock re-held on a new session"
                    );
                    *inner.identity.lock().unwrap_or_else(|p| p.into_inner()) = identity;
                    *guard = Some(c);
                    HELD.set(1.0);
                    return Recovered::Held;
                }
            },
            Ok(false) => match read_holder(c, inner.key).await {
                Err(e) => {
                    tracing::warn!(error = %e, "singleton lock: reading the holder failed; reconnecting");
                    conn = None;
                    nap(shutdown, timing.reconnect_every).await;
                }
                Ok(holder) => {
                    let class = classify(&saved, holder.as_ref());
                    match tracker.observe(class, clock.now()) {
                        Verdict::Lost(reason) => return Recovered::Lost(reason),
                        Verdict::Retry => {
                            tracing::warn!(
                                ?class,
                                "singleton lock: held by another session; retrying"
                            );
                            nap(shutdown, timing.reconnect_every).await;
                        }
                    }
                }
            },
        }
    }
}

async fn run_loop(
    inner: Arc<Inner>,
    h: LoopHandle,
    shutdown: Shutdown,
    exit: LockLossExit,
    clock: Arc<dyn Clock>,
    timing: LoopTiming,
) {
    loop {
        nap(&shutdown, timing.ping_every).await;
        if stopped(&inner, &shutdown) {
            // Shutdown, or the lock was released: a normal end.
            h.finish();
            return;
        }
        match ping(&inner, timing.ping_timeout).await {
            Ok(()) => {
                h.pass(crate::supervise::PassResult::Ok);
                continue;
            }
            Err(e) => {
                h.pass(crate::supervise::PassResult::Failed);
                tracing::warn!(error = %e, "singleton lock: the lock session is not answering; dropping it and reconnecting");
            }
        }
        HELD.set(0.0);
        // Drop the old connection first: if the server still has the session, its lock is our zombie.
        drop(inner.conn.lock().await.take());
        match recover(&inner, &shutdown, clock.as_ref(), timing).await {
            Recovered::Held => {}
            Recovered::Stopped => {
                h.finish();
                return;
            }
            Recovered::Lost(reason) => {
                tracing::error!(
                    ?reason,
                    "the singleton lock is held by another coordinator; exiting"
                );
                // So the loop registry does not report the ends that follow as crashes.
                crate::supervise::mark_shutting_down();
                (exit)(LOST_EXIT_CODE);
                h.finish();
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{DateTime, Utc};

    fn t(secs: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000 + secs, 0).unwrap()
    }

    fn saved() -> LockIdentity {
        LockIdentity {
            pid: 42,
            backend_start: Some(t(10)),
            postmaster_start: t(0),
        }
    }

    fn holder(pid: i32, backend: Option<i64>, postmaster: i64) -> HolderRow {
        HolderRow {
            pid,
            backend_start: backend.map(t),
            postmaster_start: t(postmaster),
        }
    }

    #[test]
    fn the_key_halves_are_masked_for_negative_keys() {
        assert_eq!(split_key(0), (0, 0));
        assert_eq!(split_key(1), (0, 1));
        assert_eq!(split_key(0x1_0000_0002), (1, 2));
        // -1 is all ones: both halves are 0xFFFFFFFF, never a negative number.
        assert_eq!(split_key(-1), (u32::MAX, u32::MAX));
        assert_eq!(split_key(i64::MIN), (0x8000_0000, 0));
        assert_eq!(split_key(-5_000_000_000), (0xFFFF_FFFE, 0xD5FA_0E00));
        for k in [i64::MAX, i64::MIN, -123_456_789_012, 987_654_321_098] {
            let (hi, lo) = split_key(k);
            assert_eq!(((u64::from(hi) << 32) | u64::from(lo)) as i64, k);
        }
    }

    #[test]
    fn classification_is_own_only_when_everything_matches() {
        let s = saved();
        assert_eq!(classify(&s, None), HolderClass::Absent);
        assert_eq!(
            classify(&s, Some(&holder(42, Some(10), 0))),
            HolderClass::Zombie
        );
        assert_eq!(
            classify(&s, Some(&holder(43, Some(10), 0))),
            HolderClass::Foreign,
            "another pid"
        );
        assert_eq!(
            classify(&s, Some(&holder(42, Some(11), 0))),
            HolderClass::Foreign,
            "a reused pid, another backend start"
        );
        assert_eq!(
            classify(&s, Some(&holder(42, None, 0))),
            HolderClass::Foreign,
            "an invisible backend start is never equal"
        );
        assert_eq!(
            classify(&s, Some(&holder(42, Some(10), 5))),
            HolderClass::Foreign,
            "the database restarted"
        );
        let blind = LockIdentity {
            backend_start: None,
            ..saved()
        };
        assert_eq!(
            classify(&blind, Some(&holder(42, None, 0))),
            HolderClass::Foreign,
            "NULL equals nothing"
        );
    }

    #[test]
    fn a_foreign_holder_is_lost_at_once_and_a_zombie_after_the_bound() {
        let bound = Duration::from_secs(60);
        let mut f = LossTracker::new(bound);
        assert_eq!(
            f.observe(HolderClass::Foreign, Duration::from_secs(1)),
            Verdict::Lost(LossReason::Foreign)
        );

        let mut z = LossTracker::new(bound);
        let s = |n| Duration::from_secs(n);
        assert_eq!(z.observe(HolderClass::Zombie, s(100)), Verdict::Retry);
        assert_eq!(z.observe(HolderClass::Zombie, s(159)), Verdict::Retry);
        assert_eq!(
            z.observe(HolderClass::Zombie, s(160)),
            Verdict::Lost(LossReason::ZombieBound),
            "60 s from the FIRST failure"
        );
    }

    #[test]
    fn no_visible_holder_is_lost_on_the_second_failure_in_a_row() {
        let mut t = LossTracker::new(Duration::from_secs(60));
        let s = |n| Duration::from_secs(n);
        assert_eq!(t.observe(HolderClass::Absent, s(0)), Verdict::Retry);
        assert_eq!(
            t.observe(HolderClass::Absent, s(2)),
            Verdict::Lost(LossReason::NoHolder)
        );
        // A zombie sighting in between resets the run.
        let mut t = LossTracker::new(Duration::from_secs(60));
        assert_eq!(t.observe(HolderClass::Absent, s(0)), Verdict::Retry);
        assert_eq!(t.observe(HolderClass::Zombie, s(2)), Verdict::Retry);
        assert_eq!(t.observe(HolderClass::Absent, s(4)), Verdict::Retry);
    }

    #[test]
    fn the_gauge_family_renders_with_help_and_type() {
        let mut out = String::new();
        render(&mut out);
        assert!(
            out.contains("# HELP kubeclaw_coordinator_singleton_held "),
            "{out}"
        );
        assert!(
            out.contains("# TYPE kubeclaw_coordinator_singleton_held gauge\n"),
            "{out}"
        );
    }
}
