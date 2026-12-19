//! The coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md section 1).
//!
//! The singleton lock keeps single mode single: while one process holds it no second coordinator runs against the database (two
//! writers on one deployment would double-run channel and scheduler work). A session-level Postgres advisory lock, held for the life of
//! the process on a DEDICATED connection (outside the pool), makes that true: [`acquire`] waits for it before migrations,
//! [`SingletonLock::release`] gives it back last, and the `singleton_lock` loop pings the session (at once, then every 3 s). ANY loss of
//! the session (a ping error, a ping timeout) ends the process: the loss action marks the process shutting down and exits 70. A lock
//! re-taken on a new session would not rule out another coordinator holding it in between, so there is no reconnect. A restart is
//! cheap: durable turns resume. Pinging stops at the shutdown signal: a session lost DURING the drain is not noticed (bounded by the
//! drain deadline and the server-side keepalives); the lock is still released only at the end of `serve`.
//!
//! Every statement on the dedicated connection is bounded by [`STATEMENT_TIMEOUT`]; a timeout counts as an error.
//!
//! Advisory locks are scoped per database, so coordinators on different databases never contend. The lock needs a session-mode
//! connection: behind a transaction pooler it means nothing (docs/INSTALL.md says so; nothing detects it).

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_metrics::Gauge;
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};
use std::str::FromStr;
use tokio::task::JoinHandle;

use crate::supervise::LoopHandle;

/// Process exit code of a coordinator that lost the lock session.
pub const LOST_EXIT_CODE: i32 = 70;
/// How often a waiting process retries `pg_try_advisory_lock`.
pub const POLL_EVERY: Duration = Duration::from_secs(2);
/// How often a waiting process repeats its WARN.
pub const WARN_EVERY: Duration = Duration::from_secs(30);
/// The bound on every statement (and the connect) on the dedicated lock connection.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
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
/// The key is signed, so both are masked.
pub fn split_key(k: i64) -> (u32, u32) {
    (((k >> 32) & 0xFFFF_FFFF) as u32, (k & 0xFFFF_FFFF) as u32)
}

pub use kubeclaw_store::singleton::{lock_key, read_identity, try_lock, LockIdentity, LOCK_NAME};

/// A statement or connect on the lock connection did not finish in time.
#[derive(Debug)]
struct TimedOut(Duration);

impl std::fmt::Display for TimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "no answer within {:?}", self.0)
    }
}

impl std::error::Error for TimedOut {}

/// Runs one statement on the lock connection under [`STATEMENT_TIMEOUT`]; the timeout is an error ([`TimedOut`]).
async fn bounded<T, E>(fut: impl Future<Output = Result<T, E>>) -> anyhow::Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(STATEMENT_TIMEOUT, fut).await {
        Ok(r) => Ok(r?),
        Err(_) => Err(TimedOut(STATEMENT_TIMEOUT).into()),
    }
}

/// A connect failure that may clear by itself (Postgres not accepting connections yet): retried by [`acquire`] on the poll. Bad URLs,
/// authentication and other configuration errors are not retryable.
#[derive(Debug)]
struct ConnectRetry(String);

impl std::fmt::Display for ConnectRetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConnectRetry {}

fn connect_error_is_retryable(e: &sqlx::Error) -> bool {
    match e {
        // An unreachable host (refused, reset, unresolvable) is fatal, as before the lock existed: the process exits non-zero and the
        // kubelet restarts it with backoff (fail fast; a mistyped host is not hidden behind an endless wait). Only a reachable server
        // that is not ready yet is waited for: 57P03 cannot_connect_now (starting up), 57P01 admin_shutdown, 53300 too_many_connections.
        sqlx::Error::Database(d) => {
            matches!(d.code().as_deref(), Some("57P03" | "57P01" | "53300"))
        }
        _ => false,
    }
}

/// Whether `e` is a connect failure that may clear by itself ([`ConnectRetry`]): the active lock stage waits on it like [`acquire`].
pub(crate) fn is_connect_retry(e: &anyhow::Error) -> bool {
    e.downcast_ref::<ConnectRetry>().is_some()
}

fn is_timeout(e: &anyhow::Error) -> bool {
    e.downcast_ref::<TimedOut>().is_some()
}

/// What the loop does when the lock session is lost. Production: [`process_loss_action`]. Tests pass a recorder that does NOT touch
/// the process-global shutting-down flag.
pub type LockLossAction = Arc<dyn Fn() + Send + Sync>;

/// The production action: `supervise::mark_shutting_down()` (so the loop registry does not report the ends that follow as crashes),
/// then `std::process::exit(70)`.
pub fn process_loss_action() -> LockLossAction {
    Arc::new(|| {
        crate::supervise::mark_shutting_down();
        std::process::exit(LOST_EXIT_CODE);
    })
}

/// The loop's timings (the defaults are the spec's; tests shorten them). A lost session is noticed within `ping_every + ping_timeout`.
#[derive(Debug, Clone, Copy)]
pub struct LoopTiming {
    pub ping_every: Duration,
    pub ping_timeout: Duration,
}

impl Default for LoopTiming {
    fn default() -> Self {
        Self {
            ping_every: Duration::from_secs(3),
            ping_timeout: Duration::from_secs(5),
        }
    }
}

/// Which lock a [`SingletonLock`] session carries. `SingletonLock` keeps its name (not renamed, to keep the diff reviewable) but the
/// type now carries all three kinds; each runs the same ping loop under its own loop name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    /// The classic singleton lock taken by [`acquire`]; the only kind that drives the `HELD` gauge.
    Singleton,
    /// The per-replica instance lock (HA-D3), held for the life of the process.
    Instance,
    /// The leader connection (HA-D4): its own session, never shared with the instance lock.
    Leader,
}

impl LockKind {
    /// The `application_name` of this kind's connection (HA R11 decision 15: every connection is named).
    pub const fn application_name(self) -> &'static str {
        match self {
            LockKind::Singleton => "kubeclaw-singleton",
            LockKind::Instance => "kubeclaw-instance-lock",
            LockKind::Leader => "kubeclaw-leader",
        }
    }

    /// The supervised loop name of this kind.
    pub const fn loop_name(self) -> &'static str {
        match self {
            LockKind::Singleton => "singleton_lock",
            LockKind::Instance => "instance_lock",
            LockKind::Leader => "leader_lock",
        }
    }
}

/// The refusal for a failed pooler self-check (active mode exits 70 with it; single mode only warns).
pub fn pooler_refusal(url_host: &str) -> String {
    format!(
        "the database connection to {url_host} is not session-mode: consecutive statements did not stay on one backend, which means a \
         transaction pooler sits in front of Postgres. The coordinator's advisory locks need a session-mode connection; point \
         KUBECLAW_DATABASE_URL at Postgres directly or at a session-mode pooler endpoint"
    )
}

/// The outcome of [`acquire`].
#[derive(Debug)]
pub enum Acquired {
    Held(SingletonLock),
    /// The shutdown signal arrived while waiting: nothing was started, the caller exits 0.
    Shutdown,
}

struct Inner {
    kind: LockKind,
    key: i64,
    conn: tokio::sync::Mutex<Option<PgConnection>>,
    identity: LockIdentity,
    released: AtomicBool,
    /// Set by a drop without release: only then does the loop close the connection. A bare shutdown leaves the connection and the
    /// lock alone, so `release()` at the end of `serve` is the only normal release.
    abandoned: AtomicBool,
    /// Signalled by a drop without release, so the loop lets go of the connection at once.
    dropped: tokio::sync::Notify,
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
        self.inner.clear_held();
        self.inner.abandoned.store(true, Ordering::SeqCst);
        // Dropping the connection closes its socket. When the loop is mid-operation it holds the mutex: wake it, it drops the connection.
        if let Ok(mut c) = self.inner.conn.try_lock() {
            drop(c.take());
        }
        self.inner.dropped.notify_one();
    }
}

impl Inner {
    /// Zeroes the `HELD` gauge; only the singleton kind owns it.
    fn clear_held(&self) {
        if self.kind == LockKind::Singleton {
            HELD.set(0.0);
        }
    }
}

impl SingletonLock {
    /// Which kind of lock this session carries.
    pub fn kind(&self) -> LockKind {
        self.inner.kind
    }

    /// The backend pid of the session.
    pub fn pid(&self) -> i32 {
        self.inner.identity.pid
    }

    /// One `pg_try_advisory_lock` of this session's own key (HA-D4 step 3 for an instance; the leader try for a leader session). `false`
    /// means another session holds it: for an instance key (a fresh uuid) the caller treats that as an error, never a wait. Sets `HELD`
    /// only for the singleton kind.
    ///
    /// The connection mutex wait AND the statement sit inside ONE [`STATEMENT_TIMEOUT`], the same discipline as the ping, so it may run
    /// while [`spawn_loop`](Self::spawn_loop) is running (the leader try does). Residual bound: an attempt that is slow but answers
    /// holds the mutex for up to 5 s, and a ping queued behind it still gives up at its own 5 s bound, so a try plus a ping that
    /// together exceed 5 s read as a lost session (exit 70); a lost session is noticed within `ping_every + ping_timeout` either way.
    pub async fn try_take(&self) -> anyhow::Result<bool> {
        let attempt = async {
            let mut guard = self.inner.conn.lock().await;
            let conn = guard.as_mut().context("the lock session is closed")?;
            try_lock(conn, self.inner.key)
                .await
                .context("taking the session lock")
        };
        let got = match tokio::time::timeout(STATEMENT_TIMEOUT, attempt).await {
            Ok(r) => r?,
            Err(_) => {
                return Err(anyhow::Error::from(TimedOut(STATEMENT_TIMEOUT))
                    .context("taking the session lock"))
            }
        };
        if got && self.inner.kind == LockKind::Singleton {
            HELD.set(1.0);
        }
        Ok(got)
    }

    /// HA-D4 step 2: whether consecutive statements on this session stay on one backend (no transaction pooler), probing the key of
    /// `probe_name` (`kubeclaw-pooler-check:<instance id>`, supplied by the caller) under the same bound as every statement here.
    /// Call it before [`spawn_loop`](Self::spawn_loop) on this session: it holds the connection mutex across bounded statements.
    pub async fn pooler_self_check(&self, probe_name: &str) -> anyhow::Result<bool> {
        let mut guard = self.inner.conn.lock().await;
        let conn = guard.as_mut().context("the lock session is closed")?;
        let probe = bounded(kubeclaw_store::singleton::lock_key_for(conn, probe_name))
            .await
            .context("computing the pooler probe key")?;
        bounded(kubeclaw_store::singleton::pooler_session_ok(conn, probe))
            .await
            .context("the pooler self-check")
    }

    /// Test hook: holds the connection mutex, as a long statement on it would.
    #[doc(hidden)]
    pub async fn hold_connection_for_test(
        &self,
    ) -> tokio::sync::MutexGuard<'_, Option<PgConnection>> {
        self.inner.conn.lock().await
    }

    /// Whether this session's backend still holds its own lock, by a bounded non-acquiring `pg_locks` read on the session itself. A
    /// closed or unanswering session is an error (the caller treats it as not held).
    pub async fn held_by_me(&self) -> anyhow::Result<bool> {
        let mut guard = self.inner.conn.lock().await;
        let conn = guard.as_mut().context("the lock session is closed")?;
        bounded(kubeclaw_store::singleton::lock_held_by(
            conn,
            self.inner.identity.pid,
            self.inner.key,
        ))
        .await
        .context("verifying the lock is held")
    }

    /// The recorded identity of the lock session.
    pub fn identity(&self) -> LockIdentity {
        self.inner.identity.clone()
    }

    /// The advisory key.
    pub fn key(&self) -> i64 {
        self.inner.key
    }

    /// `pg_advisory_unlock`, then closes the connection (each bounded). Called LAST by `serve`, after the loops, `shutdown_agents` and
    /// `release_leases`.
    pub async fn release(self) {
        self.release_shared().await;
    }

    /// [`release`](Self::release) for a session shared behind an `Arc` (the leader gate keeps one): the same unlock and close, once.
    pub async fn release_shared(&self) {
        if self.inner.released.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.clear_held();
        let mut guard = self.inner.conn.lock().await;
        if let Some(mut c) = guard.take() {
            if let Err(e) = bounded(kubeclaw_store::singleton::unlock(&mut c, self.inner.key)).await
            {
                tracing::warn!(error = %e, "releasing the singleton lock failed; closing its connection frees it");
            }
            let _ = tokio::time::timeout(STATEMENT_TIMEOUT, c.close()).await;
        }
    }

    /// Spawns the supervised `singleton_lock` loop (conditional: see `supervise::CONDITIONAL_LOOP_NAMES`). It ends on `shutdown`, or
    /// after the lock was released or dropped. `on_loss` runs when the session is lost and no shutdown is under way.
    pub fn spawn_loop(
        &self,
        shutdown: Shutdown,
        on_loss: LockLossAction,
        timing: LoopTiming,
    ) -> JoinHandle<()> {
        let inner = self.inner.clone();
        let run = move |h| run_loop(inner, h, shutdown, on_loss, timing);
        // Literal names: the loop-name lists are checked against the registrations in the source.
        match self.inner.kind {
            LockKind::Singleton => crate::supervise::spawn_loop("singleton_lock", run),
            LockKind::Instance => crate::supervise::spawn_loop("instance_lock", run),
            LockKind::Leader => crate::supervise::spawn_loop("leader_lock", run),
        }
    }

    /// [`spawn_loop`](Self::spawn_loop) with the production action and timings.
    pub fn spawn_default_loop(&self, shutdown: Shutdown) -> JoinHandle<()> {
        self.spawn_loop(shutdown, process_loss_action(), LoopTiming::default())
    }
}

/// A fresh session connection with the server-side TCP keepalives set, so a dead peer's session (and its lock) is gone within ~25 s.
/// (sqlx 0.8 has no client-side socket keepalive option; the server-side setting is the contract and the 3 s ping covers the client.)
pub(crate) async fn connect_session(
    url: &str,
    application_name: &str,
) -> anyhow::Result<PgConnection> {
    let options = PgConnectOptions::from_str(url)
        .context("parsing the database url")?
        .application_name(application_name);
    let mut conn = tokio::time::timeout(CONNECT_TIMEOUT, PgConnection::connect_with(&options))
        .await
        .map_err(|_| anyhow::Error::from(TimedOut(CONNECT_TIMEOUT)))
        .context("connecting for the singleton lock")?
        .map_err(|e| {
            if connect_error_is_retryable(&e) {
                anyhow::Error::from(ConnectRetry(e.to_string()))
            } else {
                anyhow::Error::from(e)
            }
        })
        .context("connecting for the singleton lock")?;
    let keepalives = tokio::time::timeout(
        STATEMENT_TIMEOUT,
        kubeclaw_store::singleton::set_keepalives(&mut conn),
    )
    .await
    .map_err(|_| anyhow::Error::from(TimedOut(STATEMENT_TIMEOUT)))
    .context("setting keepalives on the singleton lock session")?;
    for (statement, e) in keepalives {
        tracing::warn!(error = %e, statement, "could not set a keepalive on the singleton lock session");
    }
    Ok(conn)
}

/// One attempt on `conn` (connecting first when there is none): the key, `pg_try_advisory_lock`, and on success the session identity.
/// Every statement is bounded. `Ok(None)`: another coordinator holds the lock.
async fn try_once(
    url: &str,
    conn: &mut Option<PgConnection>,
) -> anyhow::Result<Option<(i64, LockIdentity)>> {
    if conn.is_none() {
        *conn = Some(connect_session(url, LockKind::Singleton.application_name()).await?);
    }
    let c = conn.as_mut().expect("connected above");
    let key = bounded(lock_key(c))
        .await
        .context("computing the singleton lock key")?;
    if !bounded(try_lock(c, key))
        .await
        .context("taking the singleton lock")?
    {
        return Ok(None);
    }
    let identity = bounded(read_identity(c))
        .await
        .context("reading the singleton lock session identity")?;
    Ok(Some((key, identity)))
}

/// HA-D4 step 1: connects a dedicated session (connect timeout, keepalives) and takes NO lock. `kind` is `Instance` or `Leader`; `name`
/// is the advisory-lock name (`instance_lock_name(id)` for an instance). Take the lock with [`SingletonLock::try_take`].
pub async fn open_session(url: &str, kind: LockKind, name: &str) -> anyhow::Result<SingletonLock> {
    anyhow::ensure!(
        kind != LockKind::Singleton,
        "open_session opens instance and leader sessions; the singleton lock is taken by acquire"
    );
    let mut conn = connect_session(url, kind.application_name()).await?;
    let key = bounded(kubeclaw_store::singleton::lock_key_for(&mut conn, name))
        .await
        .context("computing the session lock key")?;
    let identity = bounded(read_identity(&mut conn))
        .await
        .context("reading the lock session identity")?;
    Ok(SingletonLock {
        inner: Arc::new(Inner {
            kind,
            key,
            conn: tokio::sync::Mutex::new(Some(conn)),
            identity,
            released: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            dropped: tokio::sync::Notify::new(),
        }),
    })
}

/// Takes the lock on a dedicated connection to `url`, waiting while another coordinator holds it: polls every 2 s and logs a WARN every
/// 30 s. `wait` is `None` in production (never times out) and a bound in tests (exceeding it is an error, so a mistaken test fails
/// instead of hanging). A refused or reset connect (Postgres not up yet) is retried on the poll with a WARN every 30 s; authentication and URL errors stay fatal. The shutdown signal at any point during the wait (even mid-statement) returns [`Acquired::Shutdown`]. A
/// statement that times out counts as an error: the connection is dropped and the attempt repeats on the next poll.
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
    let mut conn: Option<PgConnection> = None;
    let mut last_warn: Option<tokio::time::Instant> = None;
    loop {
        let attempt = tokio::select! {
            biased;
            _ = shutdown.clone().wait() => {
                tracing::info!("shutdown signal received while waiting for the singleton lock");
                return Ok(Acquired::Shutdown);
            }
            r = try_once(url, &mut conn) => r,
        };
        match attempt {
            Ok(Some((key, identity))) => {
                tracing::info!(pid = identity.pid, waited = ?started.elapsed(), "singleton lock acquired");
                HELD.set(1.0);
                return Ok(Acquired::Held(SingletonLock {
                    inner: Arc::new(Inner {
                        kind: LockKind::Singleton,
                        key,
                        conn: tokio::sync::Mutex::new(conn.take()),
                        identity,
                        released: AtomicBool::new(false),
                        abandoned: AtomicBool::new(false),
                        dropped: tokio::sync::Notify::new(),
                    }),
                }));
            }
            Ok(None) => {
                if last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                    tracing::warn!(waited = ?started.elapsed(), "another coordinator holds the singleton lock; waiting");
                    last_warn = Some(tokio::time::Instant::now());
                }
            }
            Err(e) if e.downcast_ref::<ConnectRetry>().is_some() => {
                // Postgres is not accepting connections yet (a fresh install): wait on the poll like a held lock.
                if last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                    tracing::warn!(error = %format!("{e:#}"), waited = ?started.elapsed(), "singleton lock: cannot connect to the database yet; retrying");
                    last_warn = Some(tokio::time::Instant::now());
                }
                conn = None;
            }
            Err(e) if is_timeout(&e) => {
                // A hung statement leaves the connection in an unknown state: drop it, reconnect on the next poll.
                tracing::warn!(error = %format!("{e:#}"), "singleton lock: a statement timed out; reconnecting");
                conn = None;
            }
            Err(e) => return Err(e),
        }
        let mut nap = poll;
        if let Some(w) = wait {
            let left = w.saturating_sub(started.elapsed());
            if left.is_zero() {
                anyhow::bail!("timed out after {w:?} waiting for the singleton lock");
            }
            nap = nap.min(left);
        }
        tokio::select! {
            _ = shutdown.clone().wait() => {
                tracing::info!("shutdown signal received while waiting for the singleton lock");
                return Ok(Acquired::Shutdown);
            }
            _ = tokio::time::sleep(nap) => {}
        }
    }
}

fn stopped(inner: &Inner, shutdown: &Shutdown) -> bool {
    inner.released.load(Ordering::SeqCst) || shutdown.is_triggered()
}

/// Sleeps `d`, or until shutdown or a drop of the lock.
async fn nap(inner: &Inner, shutdown: &Shutdown, d: Duration) {
    tokio::select! {
        _ = shutdown.clone().wait() => {}
        _ = inner.dropped.notified() => {}
        _ = tokio::time::sleep(d) => {}
    }
}

/// One liveness ping, bounded by `timeout`, abandoned on shutdown or a drop of the lock (the caller then sees `stopped`).
async fn ping(inner: &Inner, shutdown: &Shutdown, timeout: Duration) -> Result<(), String> {
    // The mutex wait is inside the timeout: a task holding the connection cannot stretch the bound past `ping_every + ping_timeout`.
    let work = async {
        let bounded_ping = async {
            let mut guard = inner.conn.lock().await;
            let Some(conn) = guard.as_mut() else {
                return Err("no connection".to_string());
            };
            kubeclaw_store::singleton::ping(conn)
                .await
                .map_err(|e| e.to_string())
        };
        match tokio::time::timeout(timeout, bounded_ping).await {
            Ok(r) => r,
            Err(_) => Err(format!("no answer within {timeout:?}")),
        }
    };
    tokio::select! {
        r = work => r,
        _ = shutdown.clone().wait() => Err("shutting down".to_string()),
        _ = inner.dropped.notified() => Err("lock dropped".to_string()),
    }
}

async fn close_if_abandoned(inner: &Inner) {
    if inner.abandoned.load(Ordering::SeqCst) {
        drop(inner.conn.lock().await.take());
    }
}

/// Pings immediately, then every `ping_every`. Any ping error or timeout is a lost session: unless a shutdown (or a release) is under
/// way, `on_loss` runs. Nothing reconnects: see the module docs.
async fn run_loop(
    inner: Arc<Inner>,
    h: LoopHandle,
    shutdown: Shutdown,
    on_loss: LockLossAction,
    timing: LoopTiming,
) {
    loop {
        if stopped(&inner, &shutdown) {
            // Shutdown, or the lock was released or dropped: a normal end. Only a dropped lock's connection is closed here.
            close_if_abandoned(&inner).await;
            h.finish();
            return;
        }
        match ping(&inner, &shutdown, timing.ping_timeout).await {
            Ok(()) => h.pass(crate::supervise::PassResult::Ok),
            Err(e) => {
                // Re-check right before acting: a SIGTERM shutdown already under way ends the loop quietly.
                if stopped(&inner, &shutdown) {
                    close_if_abandoned(&inner).await;
                    h.finish();
                    return;
                }
                h.pass(crate::supervise::PassResult::Failed);
                inner.clear_held();
                tracing::error!(error = %e, kind = ?inner.kind, "the lock session is lost; marking shutdown and exiting");
                (on_loss)();
                h.finish();
                return;
            }
        }
        nap(&inner, &shutdown, timing.ping_every).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_failed_self_check_error_names_the_pooler_requirement() {
        let m = pooler_refusal("db.example");
        assert!(m.contains("session-mode"), "{m}");
        assert!(m.contains("transaction pooler"), "{m}");
        assert!(m.contains("db.example"), "{m}");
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
