//! The coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md sections 1 and 10). Every test runs on its own database
//! (`fresh_db_url`; advisory locks are per database). The tests share process-global state (the gauge, the shutting-down flag), so
//! they take `SERIAL`. The loss action is injected: no test here touches the process-global shutting-down flag.

mod common;
#[path = "common/server_world.rs"]
mod server_world;

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::server::{open_database, Opened};
use kubeclaw_coordinator::singleton::{
    acquire, acquire_with, held, lock_key, Acquired, LockLossAction, LoopTiming, SingletonLock,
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

/// An injected loss action: records each call and does NOT touch the process-global shutting-down flag.
fn recorder() -> (LockLossAction, mpsc::UnboundedReceiver<()>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (
        Arc::new(move || {
            let _ = tx.send(());
        }),
        rx,
    )
}

fn fast() -> LoopTiming {
    LoopTiming {
        ping_every: Duration::from_millis(100),
        ping_timeout: Duration::from_secs(5),
    }
}

async fn try_take(c: &mut PgConnection, key: i64) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(c)
        .await
        .unwrap()
}

async fn terminate(url: &str, pid: i32) {
    let mut admin = plain(url).await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&mut admin)
        .await
        .unwrap();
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
    let out = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("returns promptly")
        .unwrap()
        .unwrap();
    assert!(matches!(out, Acquired::Shutdown), "{out:?}");
    assert!(
        fired.elapsed() < Duration::from_secs(3),
        "{:?}",
        fired.elapsed()
    );
    first.release().await;
}

#[tokio::test]
async fn losing_the_lock_session_fires_the_loss_action_without_touching_the_process_flag() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let looped = lock.spawn_loop(shutdown, on_loss, fast());

    // Kill the lock session. Another session may even take the lock meanwhile (a bounded, non-blocking attempt): either way the
    // coordinator does not reconnect, it acts.
    terminate(&url, lock.identity().pid).await;
    let mut thief = plain(&url).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let got = tokio::time::timeout(
            Duration::from_secs(5),
            sqlx::query_scalar::<_, bool>("SELECT pg_try_advisory_lock($1)")
                .bind(lock.key())
                .fetch_one(&mut thief),
        )
        .await
        .expect("the thief's attempt is bounded")
        .unwrap();
        if got {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the terminated session's lock never became free"
        );
        tokio::time::sleep(POLL).await;
    }

    tokio::time::timeout(WAIT, lost.recv())
        .await
        .expect("the injected loss action ran")
        .unwrap();
    assert!(
        !kubeclaw_coordinator::supervise::is_shutting_down(),
        "the injected action must not set the process-global flag"
    );
    assert!(!held(), "the gauge is 0 once the lock is lost");
    tokio::time::timeout(WAIT, looped)
        .await
        .expect("the loop ended after the loss")
        .unwrap();
    assert!(lost.try_recv().is_err(), "the action ran exactly once");
    trigger.fire();
    drop(lock);
}

#[tokio::test]
async fn the_first_ping_is_immediate() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    terminate(&url, lock.identity().pid).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    // A 60 s interval: only a ping at the start can notice the loss in time.
    let _loop = lock.spawn_loop(
        shutdown,
        on_loss,
        LoopTiming {
            ping_every: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(5),
        },
    );
    tokio::time::timeout(Duration::from_secs(3), lost.recv())
        .await
        .expect("noticed without waiting an interval")
        .unwrap();
    trigger.fire();
}

#[tokio::test]
async fn a_ping_that_times_out_counts_as_a_loss() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    // A zero timeout cannot be met by a round trip to the server.
    let _loop = lock.spawn_loop(
        shutdown,
        on_loss,
        LoopTiming {
            ping_every: Duration::from_millis(100),
            ping_timeout: Duration::ZERO,
        },
    );
    tokio::time::timeout(WAIT, lost.recv())
        .await
        .expect("the timeout is a loss")
        .unwrap();
    trigger.fire();
}

#[tokio::test]
async fn a_healthy_session_is_pinged_without_any_action() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let looped = lock.spawn_loop(shutdown, on_loss, fast());
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        lost.try_recv().is_err(),
        "a session that answers is never a loss"
    );
    assert!(held());
    trigger.fire();
    tokio::time::timeout(WAIT, looped).await.unwrap().unwrap();
    assert!(lost.try_recv().is_err(), "a normal end runs no action");
    lock.release().await;
}

#[tokio::test]
async fn a_shutdown_already_under_way_stops_the_loop_quietly_even_when_the_session_is_gone() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    terminate(&url, lock.identity().pid).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    trigger.fire();
    let looped = lock.spawn_loop(shutdown, on_loss, fast());
    tokio::time::timeout(WAIT, looped).await.unwrap().unwrap();
    assert!(
        lost.try_recv().is_err(),
        "a SIGTERM shutdown is not a lock loss"
    );
    drop(lock);
}

#[tokio::test]
async fn dropping_the_lock_without_release_stops_the_loop_and_frees_the_lock_at_once() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let (on_loss, mut lost) = recorder();
    let (_trigger, shutdown) = Shutdown::channel();
    let looped = lock.spawn_loop(
        shutdown,
        on_loss,
        LoopTiming {
            ping_every: Duration::from_secs(60),
            ping_timeout: Duration::from_secs(5),
        },
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(lock);
    tokio::time::timeout(Duration::from_secs(3), looped)
        .await
        .expect("the loop wakes on the drop")
        .unwrap();
    assert!(lost.try_recv().is_err(), "a drop is not a loss");
    // The connection is closed: a new acquirer gets the lock without waiting for a ping interval.
    let again = tokio::time::timeout(Duration::from_secs(5), held_lock(&url))
        .await
        .expect("the lock is free");
    again.release().await;
}

/// A server that accepts the TCP connection and never answers: the connect (or its first statement) hangs. Shutdown must still win.
#[tokio::test]
async fn sigterm_interrupts_a_hung_connect_during_acquire() {
    let _s = SERIAL.lock().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let _silent = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((sock, _)) = listener.accept().await {
            held.push(sock);
        }
    });
    let url = format!("postgres://u:p@127.0.0.1:{port}/db");
    let (trigger, shutdown) = Shutdown::channel();
    let waiting = tokio::spawn(async move { acquire(&url, shutdown, None).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    trigger.fire();
    let out = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .expect("shutdown wins over the hung connect")
        .unwrap()
        .unwrap();
    assert!(matches!(out, Acquired::Shutdown), "{out:?}");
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

/// H1: a bare shutdown must leave the lock session alone: only `release()` (the last step of `serve`) frees the lock.
#[tokio::test]
async fn a_shutdown_leaves_the_lock_held_until_release() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let lock = held_lock(&url).await;
    let (on_loss, mut lost) = recorder();
    let (trigger, shutdown) = Shutdown::channel();
    let looped = lock.spawn_loop(shutdown, on_loss, fast());
    tokio::time::sleep(Duration::from_millis(300)).await;
    trigger.fire();
    tokio::time::timeout(WAIT, looped).await.unwrap().unwrap();
    assert!(lost.try_recv().is_err());

    let mut other = plain(&url).await;
    assert!(
        !try_take(&mut other, lock.key()).await,
        "the loop ended on shutdown but the lock is still held"
    );
    let key = lock.key();
    lock.release().await;
    assert!(try_take(&mut other, key).await, "free after release");
}

/// A refused connection (Postgres not up yet) is retried on the poll, not fatal; a bad URL is fatal.
#[tokio::test]
async fn acquire_retries_a_refused_connect_and_a_bad_url_is_fatal() {
    let _s = SERIAL.lock().await;
    // A port nothing listens on.
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let url = format!("postgres://u:p@127.0.0.1:{port}/db");
    let err = acquire_with(
        &url,
        Shutdown::channel().1,
        Some(Duration::from_millis(600)),
        POLL,
    )
    .await
    .unwrap_err();
    assert!(
        err.to_string().contains("timed out after"),
        "retried until the wait bound, not fatal at once: {err:#}"
    );
    // SIGTERM while Postgres is down exits cleanly.
    let (trigger, shutdown) = Shutdown::channel();
    let u = url.clone();
    let waiting = tokio::spawn(async move { acquire_with(&u, shutdown, None, POLL).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!waiting.is_finished());
    trigger.fire();
    let out = tokio::time::timeout(Duration::from_secs(3), waiting)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(out, Acquired::Shutdown));
    // A malformed URL is a configuration error: fatal.
    let bad = acquire_with(
        "not a url",
        Shutdown::channel().1,
        Some(Duration::from_secs(5)),
        POLL,
    )
    .await
    .unwrap_err();
    assert!(!bad.to_string().contains("timed out after"), "{bad:#}");
}
