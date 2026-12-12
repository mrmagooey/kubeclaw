//! HA R5 Task 5: the login and approval-code limiters are Postgres rows, so every replica (here: two admin servers, two limiters) sees the
//! same counters. The single-process pins (`login_backoff_survives_a_new_limiter_on_the_same_database`, the dropped-reservation test) live
//! with the limiter in `admin/login_limiter.rs`, which is not reachable from an integration test.

mod common;

use kubeclaw_coordinator::turn::approval::CodeLimiter;
use serde_json::Value;
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

const PASSWORD: &str = "shared limiter password 123";
/// The test server has no connect-info, so every client is the peer `unknown`.
const IP_KEY: &str = "ip:unknown";
const WRONG: &str = "definitely-the-wrong-password";

async fn seed_user(pool: &PgPool, username: &str) {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2)"#,
    )
    .bind(username)
    .bind(hash)
    .execute(pool)
    .await
    .expect("insert local user");
}

async fn spawn(pool: &PgPool) -> SocketAddr {
    common::spawn_admin_server_with(
        pool.clone(),
        kubeclaw_broker::Catalog::default(),
        kubeclaw_broker::KeyRing::generate("k1"),
    )
    .await
}

async fn login(addr: SocketAddr, username: &str, password: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{addr}/v1/session"))
        .json(&serde_json::json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
}

async fn fail_logins(addr: SocketAddr, username: &str, n: usize) {
    for i in 1..=n {
        assert_eq!(
            login(addr, username, WRONG).await.status(),
            401,
            "failure {i}"
        );
    }
}

#[tokio::test]
async fn login_backoff_applies_across_two_admin_servers() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = (spawn(&pool).await, spawn(&pool).await);
    fail_logins(a, "alice", 5).await;
    let r = login(b, "alice", WRONG).await;
    assert_eq!(r.status(), 429);
    assert_eq!(r.headers()["retry-after"], "1");
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "login_throttled");
    // The correct password is refused too while backed off: the request never reached the authenticator.
    assert_eq!(login(b, "alice", PASSWORD).await.status(), 429);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(login(b, "alice", PASSWORD).await.status(), 201);
}

#[tokio::test]
async fn a_success_on_b_resets_the_username_counter_but_not_the_ip_counter_seen_from_a() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = (spawn(&pool).await, spawn(&pool).await);
    fail_logins(a, "alice", 4).await;
    assert_eq!(login(b, "alice", PASSWORD).await.status(), 201);
    let failures = |key: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i32>("SELECT failures FROM login_attempt WHERE key = $1")
                .bind(key)
                .fetch_optional(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        failures("user:alice").await,
        None,
        "the username counter is cleared"
    );
    assert_eq!(failures(IP_KEY).await, Some(4), "the IP counter is not");
    // A fifth failure from A is the IP's fifth and backs it off, where a reset IP counter would admit four more.
    fail_logins(a, "alice", 1).await;
    assert_eq!(login(a, "alice", PASSWORD).await.status(), 429);
    assert_eq!(failures("user:alice").await, Some(1));
}

#[tokio::test]
async fn a_throttled_refusal_audits_once_per_window_across_servers() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = (spawn(&pool).await, spawn(&pool).await);
    fail_logins(a, "alice", 5).await;
    assert_eq!(login(b, "alice", WRONG).await.status(), 429);
    assert_eq!(login(a, "alice", WRONG).await.status(), 429);
    assert_eq!(login(b, "alice", WRONG).await.status(), 429);
    let throttled: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM authz_audit WHERE resource = 'admin:login' AND reason LIKE 'throttled %'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(throttled, 1);
}

#[tokio::test]
async fn code_block_set_on_one_limiter_is_seen_by_another() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (a, b) = (CodeLimiter::new(pool.clone()), CodeLimiter::new(pool));
    let principal = Uuid::from_u128(7);
    for i in 0..CodeLimiter::MAX_FAILURES {
        assert!(!b.blocked("i", "c", principal, None).await, "failure {i}");
        a.record_failure("i", "c", principal, None).await;
    }
    assert!(b.blocked("i", "c", principal, None).await);
    assert!(
        !b.blocked("i", "c", Uuid::from_u128(8), None).await,
        "another principal"
    );
}

#[tokio::test]
async fn a_limiter_error_refuses_the_login_with_500() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let a = spawn(&pool).await;
    pool.close().await;
    let r = login(a, "alice", PASSWORD).await;
    assert_eq!(
        r.status(),
        500,
        "never admitted, never a 401/429 a client may retry"
    );
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["code"], "internal_error", "{body}");
}
