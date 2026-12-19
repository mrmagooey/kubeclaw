//! Lock sessions of an active-mode replica (HA R1, HA-D3 and HA-D4 steps 1 to 3): the per-instance lock, the leader connection, the
//! bounded ping and the pooler self-check. Every test runs on its own database. The tests share process-global state (the loop
//! counters), so they take `SERIAL`. The loss action is injected: no test here touches the process-global shutting-down flag.

use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_coordinator::singleton::{
    open_session, LockKind, LockLossAction, LoopTiming, SingletonLock,
};
use kubeclaw_store::singleton::{instance_lock_name, lock_key_for, lock_takeable};
use sqlx::{Connection, PgConnection};
use tokio::sync::mpsc;
use uuid::Uuid;

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn plain(url: &str) -> PgConnection {
    PgConnection::connect(url).await.unwrap()
}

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
        ping_timeout: Duration::from_millis(300),
    }
}

async fn instance(url: &str) -> (Uuid, SingletonLock) {
    let id = Uuid::new_v4();
    let lock = open_session(url, LockKind::Instance, &instance_lock_name(id))
        .await
        .unwrap();
    assert!(lock.try_take().await.unwrap());
    (id, lock)
}

async fn takeable(probe: &mut PgConnection, id: Uuid) -> bool {
    let key = lock_key_for(probe, &instance_lock_name(id)).await.unwrap();
    lock_takeable(probe, key).await.unwrap()
}

fn ok_passes(name: &str) -> u64 {
    let mut out = String::new();
    kubeclaw_coordinator::supervise::render(&mut out);
    let prefix = format!("kubeclaw_loop_passes_total{{loop=\"{name}\",result=\"ok\"}} ");
    out.lines()
        .find_map(|l| l.strip_prefix(&prefix))
        .map(|v| v.trim().parse().unwrap())
        .unwrap_or(0)
}

#[test]
fn the_loop_names_follow_the_kind() {
    assert_eq!(LockKind::Singleton.loop_name(), "singleton_lock");
    assert_eq!(LockKind::Instance.loop_name(), "instance_lock");
    assert_eq!(LockKind::Leader.loop_name(), "leader_lock");
}

#[tokio::test]
async fn ping_bound_holds_while_another_statement_holds_the_connection() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (_id, lock) = instance(&url).await;
    let (on_loss, mut rx) = recorder();
    let (_trigger, shutdown) = Shutdown::channel();
    let _h = lock.spawn_loop(shutdown, on_loss, fast());
    tokio::time::sleep(Duration::from_millis(250)).await;
    let _guard = lock.hold_connection_for_test().await;
    tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("the loss action must fire while the connection is held")
        .unwrap();
}

#[tokio::test]
async fn a_hung_statement_on_the_leader_connection_does_not_delay_the_instance_ping() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (_id, lock) = instance(&url).await;
    let leader = open_session(&url, LockKind::Leader, "kubeclaw-coordinator-singleton")
        .await
        .unwrap();
    let (on_loss, mut rx) = recorder();
    let (_trigger, shutdown) = Shutdown::channel();
    let _h = lock.spawn_loop(shutdown, on_loss, fast());
    let _guard = leader.hold_connection_for_test().await;
    let before = ok_passes("instance_lock");
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(ok_passes("instance_lock") > before);
    assert!(
        matches!(rx.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
        "the instance loop must not fire"
    );
}

#[tokio::test]
async fn two_instance_sessions_hold_distinct_keys_and_coexist() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (a, la) = instance(&url).await;
    let (b, lb) = instance(&url).await;
    assert_ne!(la.key(), lb.key());
    assert_eq!(la.kind(), LockKind::Instance);
    let mut probe = plain(&url).await;
    assert!(!takeable(&mut probe, a).await);
    assert!(!takeable(&mut probe, b).await);
    la.release().await;
    assert!(takeable(&mut probe, a).await);
    assert!(!takeable(&mut probe, b).await);
    drop(lb);
}

#[tokio::test]
async fn terminating_the_instance_session_fires_the_loss_action_and_a_peer_sees_it_dead() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (id, lock) = instance(&url).await;
    let (on_loss, mut rx) = recorder();
    let (_trigger, shutdown) = Shutdown::channel();
    let _h = lock.spawn_loop(shutdown, on_loss, fast());
    let mut admin = plain(&url).await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(lock.pid())
        .execute(&mut admin)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(100 + 300 + 1000), rx.recv())
        .await
        .expect("the loss action must fire")
        .unwrap();
    assert!(takeable(&mut admin, id).await);
}

#[tokio::test]
async fn pooler_self_check_passes_on_a_session_connection() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (id, lock) = instance(&url).await;
    assert!(lock
        .pooler_self_check(&format!("kubeclaw-pooler-check:{id}"))
        .await
        .unwrap());
}

#[tokio::test]
async fn try_take_of_an_already_held_instance_key_is_false() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let (id, _held) = instance(&url).await;
    let second = open_session(&url, LockKind::Instance, &instance_lock_name(id))
        .await
        .unwrap();
    assert!(!second.try_take().await.unwrap());
}

#[tokio::test]
async fn open_session_refuses_the_singleton_kind() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    assert!(open_session(&url, LockKind::Singleton, "x").await.is_err());
}
