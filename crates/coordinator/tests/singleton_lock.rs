//! The coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md sections 1 and 10). Every test runs on its own database
//! (`fresh_db_url`; advisory locks are per database). The tests share process-global state (the gauge, the shutting-down flag), so
//! they take `SERIAL`.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::server::{open_database, Opened};
use kubeclaw_coordinator::singleton::{
    acquire, acquire_with, classify, held, lock_key, read_holder, read_identity, Acquired, Clock,
    HolderClass, LockIdentity, LockLossExit, LoopTiming, SingletonLock,
};
use sqlx::{Connection, PgConnection};
use tokio::sync::mpsc;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const WAIT: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(50);

async fn held_lock(url: &str) -> SingletonLock {
    match acquire(url, Shutdown::channel().1, Some(WAIT))
        .await
        .unwrap()
    {
        Acquired::Held(l) => l,
        Acquired::Shutdown => panic!("unexpected shutdown"),
    }
}

async fn plain(url: &str) -> PgConnection {
    PgConnection::connect(url).await.unwrap()
}

/// An injectable clock: advanced by hand.
#[derive(Default)]
struct TestClock(AtomicU64);

impl TestClock {
    fn set(&self, d: Duration) {
        self.0.store(d.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for TestClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

fn recorder() -> (LockLossExit, mpsc::UnboundedReceiver<i32>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(move |code| {
            let _ = tx.send(code);
        }),
        rx,
    )
}

fn fast(zombie_bound: Duration) -> LoopTiming {
    LoopTiming {
        ping_every: Duration::from_millis(1000),
        ping_timeout: Duration::from_secs(5),
        reconnect_every: Duration::from_millis(50),
        zombie_bound,
    }
}

#[tokio::test]
async fn a_second_acquirer_waits_while_the_first_holds_and_gets_it_after_release() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let first = held_lock(&url).await;
    assert!(held());

    // A bounded wait on a held lock is an error, not a hang.
    let err = acquire_with(
        &url,
        Shutdown::channel().1,
        Some(Duration::from_millis(300)),
        POLL,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("timed out"), "{err:#}");

    let u = url.clone();
    let second =
        tokio::spawn(
            async move { acquire_with(&u, Shutdown::channel().1, Some(WAIT), POLL).await },
        );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !second.is_finished(),
        "the second acquirer must still be waiting"
    );
    first.release().await;
    let Acquired::Held(second) = second.await.unwrap().unwrap() else {
        panic!("expected the lock")
    };
    assert!(held());
    second.release().await;
    assert!(!held(), "released: the gauge is 0");
}

#[tokio::test]
async fn a_second_acquirer_gets_the_lock_when_the_first_is_dropped() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let first = held_lock(&url).await;
    let u = url.clone();
    let second =
        tokio::spawn(
            async move { acquire_with(&u, Shutdown::channel().1, Some(WAIT), POLL).await },
        );
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!second.is_finished());
    // A drop without release closes the connection, which frees the lock.
    drop(first);
    let Acquired::Held(second) = second.await.unwrap().unwrap() else {
        panic!("expected the lock")
    };
    second.release().await;
}

#[tokio::test]
async fn sigterm_while_waiting_returns_shutdown_promptly() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let first = held_lock(&url).await;
    let (trigger, shutdown) = Shutdown::channel();
    let u = url.clone();
    // No wait bound, as in production; the default 2 s poll.
    let waiting = tokio::spawn(async move { acquire(&u, shutdown, None).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    let fired = std::time::Instant::now();
    trigger.fire();
    let out = tokio::time::timeout(Duration::from_secs(1), waiting)
        .await
        .expect("returns promptly")
        .unwrap()
        .unwrap();
    assert!(matches!(out, Acquired::Shutdown), "{out:?}");
    assert!(fired.elapsed() < Duration::from_secs(1));
    first.release().await;
}

#[tokio::test]
async fn the_holder_is_read_for_positive_negative_and_the_real_key() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut other = plain(&url).await;
    let mut reader = plain(&url).await;
    let theirs = read_identity(&mut other).await.unwrap();
    // A negative key exercises the mask: its high half is 0xFFFFFFFE after masking, never a negative oid.
    for key in [-5_000_000_000_i64, -1, 5_000_000_000, 42] {
        assert!(
            read_holder(&mut reader, key).await.unwrap().is_none(),
            "nobody holds {key}"
        );
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(key)
            .execute(&mut other)
            .await
            .unwrap();
        let h = read_holder(&mut reader, key)
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("holder of {key} not found"));
        assert_eq!(h.pid, theirs.pid, "{key}");
        assert_eq!(h.backend_start, theirs.backend_start);
        assert_eq!(h.postmaster_start, theirs.postmaster_start);
        sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .execute(&mut other)
            .await
            .unwrap();
        assert!(
            read_holder(&mut reader, key).await.unwrap().is_none(),
            "released {key}"
        );
    }
    // The real key, held through `acquire`.
    let lock = held_lock(&url).await;
    let key = lock_key(&mut reader).await.unwrap();
    assert_eq!(key, lock.key());
    let h = read_holder(&mut reader, key)
        .await
        .unwrap()
        .expect("the lock's own holder row");
    assert_eq!(h.pid, lock.identity().pid);
    lock.release().await;
}

#[tokio::test]
async fn own_and_foreign_holders_are_classified_from_the_recorded_identity() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let mut reader = plain(&url).await;
    let holder = read_holder(&mut reader, lock.key()).await.unwrap().unwrap();
    let own = lock.identity();
    assert_eq!(
        classify(&own, Some(&holder)),
        HolderClass::Zombie,
        "the recorded identity is the holder's"
    );
    // A different recorded pid, backend start or postmaster start (simulated by injecting the recorded identity): foreign.
    let other_pid = LockIdentity {
        pid: own.pid + 1,
        ..own.clone()
    };
    assert_eq!(classify(&other_pid, Some(&holder)), HolderClass::Foreign);
    let restarted = LockIdentity {
        postmaster_start: own.postmaster_start - chrono::Duration::seconds(60),
        ..own.clone()
    };
    assert_eq!(
        classify(&restarted, Some(&holder)),
        HolderClass::Foreign,
        "the postmaster start changed"
    );
    let moved = LockIdentity {
        backend_start: own.backend_start.map(|t| t - chrono::Duration::seconds(1)),
        ..own.clone()
    };
    assert_eq!(classify(&moved, Some(&holder)), HolderClass::Foreign);
    assert_eq!(classify(&own, None), HolderClass::Absent);
    lock.release().await;
}

#[tokio::test]
async fn losing_the_lock_to_another_session_exits_70_after_marking_shutdown() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let pid = lock.identity().pid;
    let (exit, mut exited) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let _loop = lock.spawn_loop(
        shutdown,
        exit,
        Arc::new(TestClock::default()),
        fast(Duration::from_secs(60)),
    );

    // Kill the lock session from another connection and take the lock on a third, before the loop's next ping (1 s).
    let mut admin = plain(&url).await;
    let mut thief = plain(&url).await;
    let key = lock.key();
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&mut admin)
        .await
        .unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut thief)
        .await
        .unwrap();

    let code = tokio::time::timeout(WAIT, exited.recv())
        .await
        .expect("the exit action ran")
        .unwrap();
    assert_eq!(code, 70);
    assert!(
        kubeclaw_coordinator::supervise::is_shutting_down(),
        "mark_shutting_down ran before the exit action"
    );
    assert!(!held(), "the gauge is 0 once the lock is lost");
    trigger.fire();
    drop(lock);
}

#[tokio::test]
async fn the_lock_is_retaken_on_a_new_session_when_it_is_free() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let before = lock.identity();
    let (exit, mut exited) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let looped = lock.spawn_loop(
        shutdown,
        exit,
        Arc::new(TestClock::default()),
        fast(Duration::from_secs(60)),
    );

    let mut admin = plain(&url).await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(before.pid)
        .execute(&mut admin)
        .await
        .unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while lock.identity().pid == before.pid {
        assert!(
            std::time::Instant::now() < deadline,
            "the lock was not re-taken"
        );
        tokio::time::sleep(POLL).await;
    }
    assert!(held(), "the gauge is back to 1");
    assert!(
        exited.try_recv().is_err(),
        "nothing exits when the lock is simply free"
    );
    // The new session really holds it.
    let mut reader = plain(&url).await;
    let h = read_holder(&mut reader, lock.key()).await.unwrap().unwrap();
    assert_eq!(h.pid, lock.identity().pid);
    trigger.fire();
    looped.await.unwrap();
    lock.release().await;
}

/// The own-zombie case is simulated: a session `z` holds the lock, and a lock object with NO connection whose recorded identity is
/// `z`'s plays the process whose connection was lost while the server still had the session (the real case is not reproduced).
#[tokio::test]
async fn an_own_zombie_is_waited_out_until_the_injected_clock_passes_the_bound() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut z = plain(&url).await;
    let key = lock_key(&mut z).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut z)
        .await
        .unwrap();
    let zombie_identity = read_identity(&mut z).await.unwrap();

    let lock = SingletonLock::detached(&url, key, zombie_identity);
    let clock = Arc::new(TestClock::default());
    let (exit, mut exited) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let timing = LoopTiming {
        ping_every: Duration::from_millis(50),
        ..fast(Duration::from_secs(60))
    };
    let _loop = lock.spawn_loop(shutdown, exit, clock.clone(), timing);

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(
        exited.try_recv().is_err(),
        "a zombie inside the bound is waited for"
    );
    clock.set(Duration::from_secs(30));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(exited.try_recv().is_err(), "still inside the 60 s bound");
    clock.set(Duration::from_secs(61));
    let code = tokio::time::timeout(WAIT, exited.recv())
        .await
        .expect("the bound passed")
        .unwrap();
    assert_eq!(code, 70);
    trigger.fire();
}

#[tokio::test]
async fn a_zombie_is_waited_out_and_then_the_lock_is_retaken_when_its_session_ends() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut z = plain(&url).await;
    let key = lock_key(&mut z).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut z)
        .await
        .unwrap();
    let lock = SingletonLock::detached(&url, key, read_identity(&mut z).await.unwrap());
    let (exit, mut exited) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let timing = LoopTiming {
        ping_every: Duration::from_millis(50),
        ..fast(Duration::from_secs(60))
    };
    let looped = lock.spawn_loop(shutdown, exit, Arc::new(TestClock::default()), timing);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The server releases the zombie (as the keepalives would): the loop re-holds without exiting.
    z.close().await.unwrap();
    let deadline = std::time::Instant::now() + WAIT;
    while !held() {
        assert!(
            std::time::Instant::now() < deadline,
            "the lock was not re-taken"
        );
        tokio::time::sleep(POLL).await;
    }
    assert!(exited.try_recv().is_err());
    trigger.fire();
    looped.await.unwrap();
    lock.release().await;
}

#[tokio::test]
async fn a_changed_postmaster_start_makes_any_holder_foreign_at_once() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let mut z = plain(&url).await;
    let key = lock_key(&mut z).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut z)
        .await
        .unwrap();
    let mut recorded = read_identity(&mut z).await.unwrap();
    // The recorded identity is the holder's own, except that the server "has restarted since".
    recorded.postmaster_start -= chrono::Duration::seconds(3600);
    let lock = SingletonLock::detached(&url, key, recorded);
    let (exit, mut exited) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let timing = LoopTiming {
        ping_every: Duration::from_millis(50),
        ..fast(Duration::from_secs(60))
    };
    let _loop = lock.spawn_loop(shutdown, exit, Arc::new(TestClock::default()), timing);
    let code = tokio::time::timeout(WAIT, exited.recv())
        .await
        .expect("exits without waiting for the bound")
        .unwrap();
    assert_eq!(code, 70);
    trigger.fire();
}

#[tokio::test]
async fn the_lock_is_taken_before_migrations_and_a_held_lock_blocks_open_database() {
    let _s = SERIAL.lock().await;
    // An EMPTY database: a migration would create `_sqlx_migrations`.
    let (url, _g) = kubeclaw_test_support::empty_db_url().await;
    let mut holder = plain(&url).await;
    let key = lock_key(&mut holder).await.unwrap();
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(key)
        .execute(&mut holder)
        .await
        .unwrap();

    let mut cfg = server_world::config();
    cfg.database_url = url.clone();
    let (trigger, shutdown) = Shutdown::channel();
    let blocked = tokio::time::timeout(
        Duration::from_millis(2500),
        open_database(&cfg, shutdown.clone()),
    )
    .await;
    assert!(
        blocked.is_err(),
        "open_database must still be waiting for the lock"
    );
    let mut probe = plain(&url).await;
    let (migrated,): (bool,) = sqlx::query_as("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut probe)
        .await
        .unwrap();
    assert!(
        !migrated,
        "no migration ran while another coordinator held the lock"
    );

    // SIGTERM while open_database waits: Shutdown, nothing started.
    let (t2, s2) = Shutdown::channel();
    let cfg2 = cfg.clone();
    let waiting = tokio::spawn(async move { open_database(&cfg2, s2).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    t2.fire();
    let out = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("prompt")
        .unwrap()
        .unwrap();
    assert!(matches!(out, Opened::Shutdown));

    // Released: it proceeds, migrates and returns the lock with the database.
    holder.close().await.unwrap();
    let opened = tokio::time::timeout(WAIT, open_database(&cfg, shutdown))
        .await
        .expect("proceeds once free")
        .unwrap();
    let Opened::Ready(db) = opened else {
        panic!("expected a database")
    };
    let (migrated,): (bool,) = sqlx::query_as("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
        .fetch_one(&mut probe)
        .await
        .unwrap();
    assert!(migrated);
    let lock = db.singleton.expect("the lock is carried in the Database");
    assert!(held());
    lock.release().await;
    trigger.fire();
}

#[tokio::test]
async fn the_hook_off_takes_no_lock() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let first = held_lock(&url).await;
    let mut cfg = server_world::config();
    cfg.database_url = url.clone();
    cfg.singleton_lock = false;
    let opened = tokio::time::timeout(WAIT, open_database(&cfg, Shutdown::channel().1))
        .await
        .unwrap()
        .unwrap();
    let Opened::Ready(db) = opened else {
        panic!("expected a database")
    };
    assert!(db.singleton.is_none());
    first.release().await;
}

#[tokio::test]
async fn the_gauge_renders_in_metrics_with_the_held_value() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(
        text.contains("# TYPE kubeclaw_coordinator_singleton_held gauge\n"),
        "{text}"
    );
    assert!(
        text.contains("\nkubeclaw_coordinator_singleton_held 1\n"),
        "{text}"
    );
    lock.release().await;
    let text = kubeclaw_coordinator::metrics::render_all();
    assert!(
        text.contains("\nkubeclaw_coordinator_singleton_held 0\n"),
        "{text}"
    );
}
