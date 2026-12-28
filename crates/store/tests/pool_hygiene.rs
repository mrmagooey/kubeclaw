//! `kubeclaw_store::pool`: a pooled connection is never handed out inside a transaction, whatever dropped the `begin()` that opened it.
use futures::task::noop_waker;
use sqlx::{Executor, PgPool, Row};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

/// The rollback counter is process-wide, so the tests that read it take turns.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// True when the session is outside any transaction (`now()` is the transaction start, so it equals the statement start only in autocommit).
async fn outside_transaction(conn: &mut sqlx::PgConnection) -> bool {
    Executor::fetch_one(&mut *conn, "SELECT now() = statement_timestamp()")
        .await
        .unwrap()
        .get::<bool, _>(0)
}

async fn backend_pid(conn: &mut sqlx::PgConnection) -> i32 {
    Executor::fetch_one(&mut *conn, "SELECT pg_backend_pid()")
        .await
        .unwrap()
        .get::<i32, _>(0)
}

/// A pool of one connection, already open and idle.
async fn single(url: &str) -> PgPool {
    let pool = kubeclaw_store::pool::options()
        .max_connections(1)
        .connect(url)
        .await
        .unwrap();
    pool.acquire().await.unwrap();
    wait_idle(&pool).await;
    pool
}

/// A released connection returns to the pool on a spawned task; wait for it.
async fn wait_idle(pool: &PgPool) {
    for _ in 0..2000 {
        if pool.num_idle() == 1 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("the connection never came back to the pool");
}

/// Polls `pool.begin()` `polls` times with a pause before each poll (so the server's answer is there to read), then drops the future.
/// Returns true when the future completed (and so was a real transaction, dropped and rolled back by sqlx).
async fn begin_dropped_after(pool: &PgPool, polls: usize) -> bool {
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(pool.begin());
    for _ in 0..polls {
        tokio::time::sleep(Duration::from_millis(2)).await;
        if let Poll::Ready(r) = Pin::new(&mut fut).poll(&mut cx) {
            drop(r.unwrap());
            return true;
        }
    }
    false
}

#[tokio::test]
async fn a_begin_dropped_at_any_point_leaves_a_clean_connection() {
    let _serial = SERIAL.lock().await;
    let (other, g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("CREATE TABLE pool_probe (n int)")
        .execute(&other)
        .await
        .unwrap();
    let pool = single(g.url()).await;
    let before = kubeclaw_store::pool::rolled_back_total();
    let mut n = 0;
    for polls in 1..=14 {
        for _ in 0..4 {
            begin_dropped_after(&pool, polls).await;
            let mut conn = pool.acquire().await.unwrap();
            assert!(
                outside_transaction(&mut conn).await,
                "connection handed out inside a transaction after a begin dropped after {polls} polls"
            );
            // Autocommit: the row must be visible to another session at once.
            n += 1;
            sqlx::query("INSERT INTO pool_probe VALUES ($1)")
                .bind(n)
                .execute(&mut *conn)
                .await
                .unwrap();
            let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM pool_probe WHERE n = $1")
                .bind(n)
                .fetch_one(&other)
                .await
                .unwrap();
            assert_eq!(seen, 1, "the write was not committed (polls={polls})");
            drop(conn);
            wait_idle(&pool).await;
        }
    }
    assert!(
        kubeclaw_store::pool::rolled_back_total() > before,
        "no iteration landed in the BEGIN window, so the test proved nothing"
    );
}

#[tokio::test]
async fn an_open_or_aborted_transaction_left_by_raw_sql_is_rolled_back() {
    let _serial = SERIAL.lock().await;
    let (other, g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("CREATE TABLE pool_probe (n int)")
        .execute(&other)
        .await
        .unwrap();
    let pool = single(g.url()).await;
    // Open: a BEGIN sqlx does not know about.
    let mut conn = pool.acquire().await.unwrap();
    Executor::execute(&mut *conn, "BEGIN").await.unwrap();
    Executor::execute(&mut *conn, "INSERT INTO pool_probe VALUES (1)")
        .await
        .unwrap();
    drop(conn);
    wait_idle(&pool).await;
    let mut conn = pool.acquire().await.unwrap();
    assert!(outside_transaction(&mut conn).await);
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM pool_probe")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(n, 0, "the uncommitted row was rolled back");
    // Aborted: the failed statement leaves the session in state E.
    Executor::execute(&mut *conn, "BEGIN").await.unwrap();
    assert!(Executor::execute(&mut *conn, "SELECT 1/0").await.is_err());
    drop(conn);
    wait_idle(&pool).await;
    let mut conn = pool.acquire().await.unwrap();
    assert!(outside_transaction(&mut conn).await);
    sqlx::query("INSERT INTO pool_probe VALUES (2)")
        .execute(&mut *conn)
        .await
        .unwrap();
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM pool_probe")
        .fetch_one(&other)
        .await
        .unwrap();
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn commit_rollback_and_drop_keep_one_healthy_connection() {
    let _serial = SERIAL.lock().await;
    let (other, g) = kubeclaw_test_support::fresh_db().await;
    sqlx::query("CREATE TABLE pool_probe (n int)")
        .execute(&other)
        .await
        .unwrap();
    let pool = single(g.url()).await;
    let pid = {
        let mut conn = pool.acquire().await.unwrap();
        backend_pid(&mut conn).await
    };
    wait_idle(&pool).await;
    let before = kubeclaw_store::pool::rolled_back_total();
    for i in 0..30 {
        let mut tx = pool.begin().await.unwrap();
        sqlx::query("INSERT INTO pool_probe VALUES ($1)")
            .bind(i)
            .execute(&mut *tx)
            .await
            .unwrap();
        match i % 3 {
            0 => tx.commit().await.unwrap(),
            1 => tx.rollback().await.unwrap(),
            _ => drop(tx), // sqlx queues the rollback itself
        }
        wait_idle(&pool).await;
        let mut conn = pool.acquire().await.unwrap();
        assert!(outside_transaction(&mut conn).await);
        assert_eq!(
            backend_pid(&mut conn).await,
            pid,
            "the connection was replaced"
        );
        drop(conn);
        wait_idle(&pool).await;
    }
    let committed: i64 = sqlx::query_scalar("SELECT count(*) FROM pool_probe")
        .fetch_one(&other)
        .await
        .unwrap();
    assert_eq!(committed, 10, "only the committed third is visible");
    assert_eq!(pool.size(), 1);
    assert_eq!(
        kubeclaw_store::pool::rolled_back_total(),
        before,
        "the hook must not fire for a connection sqlx already rolled back"
    );
}

#[tokio::test]
async fn a_connection_the_server_dropped_is_replaced_not_handed_out() {
    let (other, g) = kubeclaw_test_support::fresh_db().await;
    let pool = single(g.url()).await;
    let pid = {
        let mut conn = pool.acquire().await.unwrap();
        backend_pid(&mut conn).await
    };
    wait_idle(&pool).await;
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&other)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut conn = pool.acquire().await.unwrap();
    assert_ne!(backend_pid(&mut conn).await, pid);
}
