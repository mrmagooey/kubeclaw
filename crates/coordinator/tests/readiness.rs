//! The database-backed readiness checker against a real Postgres (spec V3): becomes ready, stays unready when the database is
//! unreachable, and is unaffected by a saturated main pool.
use kubeclaw_coordinator::readiness::{spawn_checker, Readiness};
use sqlx::postgres::PgPoolOptions;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_millis(50);

async fn wait_for(r: &Readiness, want: bool, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if r.is_ready(Instant::now()) == want {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    r.is_ready(Instant::now()) == want
}

#[tokio::test]
async fn the_checker_becomes_ready_against_a_live_database() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let r = Readiness::new(INTERVAL);
    assert!(!r.is_ready(Instant::now()));
    let h = spawn_checker(r.clone(), &url).unwrap();
    assert!(wait_for(&r, true, Duration::from_secs(10)).await);
    h.abort();
}

#[tokio::test]
async fn an_unreachable_database_never_becomes_ready() {
    // A port that was just closed: connections are refused immediately.
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let r = Readiness::new(INTERVAL);
    let h = spawn_checker(r.clone(), &format!("postgres://u:p@127.0.0.1:{port}/db")).unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(!r.is_ready(Instant::now()));
    h.abort();
}

#[tokio::test]
async fn a_saturated_main_pool_does_not_change_readiness() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let main = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    let r = Readiness::new(INTERVAL);
    let h = spawn_checker(r.clone(), &url).unwrap();
    assert!(wait_for(&r, true, Duration::from_secs(10)).await);
    let held = (main.acquire().await.unwrap(), main.acquire().await.unwrap());
    assert_eq!(main.num_idle(), 0);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        r.is_ready(Instant::now()),
        "readiness must not depend on the main pool"
    );
    drop(held);
    h.abort();
}
