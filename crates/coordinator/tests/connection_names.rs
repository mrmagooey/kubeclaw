//! Every Postgres connection a coordinator opens carries an `application_name` (HA R11, Task 13), so `pg_stat_activity` shows which
//! connection is which when the connection budget (pool + 5 dedicated) is audited. Real binaries on one database, in both modes; the
//! lock probe connects on demand and is checked in process.

mod common;

use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::START;
use kubeclaw_coordinator::turn::dead_owner::{LockProbe, PgLockProbe};
use sqlx::postgres::PgConnectOptions;
use sqlx::PgPool;
use std::str::FromStr;
use uuid::Uuid;

/// The observer's own name, so it is not mistaken for a coordinator connection.
const OBSERVER: &str = "connection-names-test";

async fn observer(url: &str) -> PgPool {
    let options = PgConnectOptions::from_str(url)
        .unwrap()
        .application_name(OBSERVER);
    PgPool::connect_with(options).await.unwrap()
}

/// The distinct application names of the connections other than the observer's on this database.
async fn names(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT DISTINCT application_name FROM pg_stat_activity \
         WHERE datname = current_database() AND application_name <> $1 \
         AND backend_type = 'client backend' ORDER BY 1",
    )
    .bind(OBSERVER)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Polls the connection names every 100 ms until they equal `expected` exactly (a connection can open just after readiness, and a
/// subset or an extra name never passes); on the 20 s deadline asserts with the last set seen and the coordinator log.
async fn names_settle_to(pool: &PgPool, expected: &[&str], what: &str, log: impl Fn() -> String) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let seen = names(pool).await;
        if seen == expected {
            return;
        }
        if std::time::Instant::now() >= deadline {
            assert_eq!(seen, expected, "{what}: {}", log());
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_coordinator_connection_carries_its_application_name() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = observer(&url).await;
    let stub = LlmStub::start().await;
    let env = [("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", stub.base_url())];
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let mut active = Coordinator::launch_active_with(&url, &env);
    active.wait_ready(START);
    names_settle_to(
        &pool,
        &[
            "kubeclaw-coordinator",
            "kubeclaw-instance-lock",
            "kubeclaw-leader",
            "kubeclaw-readiness",
            "kubeclaw-signal-bus",
        ],
        "active mode",
        || active.log(),
    )
    .await;
    active.sigterm();
    active.wait_exit(START);

    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = observer(&url).await;
    let mut single = Coordinator::launch(&url, &env);
    single.wait_ready(START);
    names_settle_to(
        &pool,
        &[
            "kubeclaw-coordinator",
            "kubeclaw-instance-lock",
            "kubeclaw-readiness",
            "kubeclaw-signal-bus",
            "kubeclaw-singleton",
        ],
        "single mode",
        || single.log(),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_lock_probe_connection_is_named() {
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = observer(&url).await;
    let probe = PgLockProbe::new(&url);
    // No instance holds this lock, so the owner is takeable (dead); the probe connected to find out.
    assert!(probe.takeable(Uuid::new_v4()).await.unwrap());
    names_settle_to(&pool, &["kubeclaw-lock-probe"], "lock probe", String::new).await;
}
