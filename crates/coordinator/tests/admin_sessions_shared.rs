//! HA R5 Task 4: admin sessions are Postgres rows read on every request, so two admin servers on one database share them.

mod common;

use kubeclaw_store::admin_session;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::net::SocketAddr;
use uuid::Uuid;

const PASSWORD: &str = "shared session password 123";

async fn seed_user(pool: &PgPool, username: &str) -> Uuid {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    let hash = argon2::Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &SaltString::generate(&mut OsRng))
        .unwrap()
        .to_string();
    sqlx::query_scalar(r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#)
        .bind(username)
        .bind(hash)
        .fetch_one(pool)
        .await
        .expect("insert local user")
}

async fn two_servers(pool: &PgPool) -> (SocketAddr, SocketAddr) {
    let a = spawn(pool).await;
    let b = spawn(pool).await;
    (a, b)
}

async fn spawn(pool: &PgPool) -> SocketAddr {
    common::spawn_admin_server_with(
        pool.clone(),
        kubeclaw_broker::Catalog::default(),
        kubeclaw_broker::KeyRing::generate("k1"),
    )
    .await
}

async fn get_session(addr: SocketAddr, token: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("http://{addr}/v1/session"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
}

async fn logout(addr: SocketAddr, token: &str) -> u16 {
    reqwest::Client::new()
        .delete(format!("http://{addr}/v1/session"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
async fn a_session_issued_on_a_is_valid_on_b() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = two_servers(&pool).await;
    let token = common::http_login(a, "alice", PASSWORD).await;
    let resp = get_session(b, &token).await;
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert!(body.to_string().contains("alice"), "{body}");
}

#[tokio::test]
async fn a_logout_on_b_revokes_the_token_on_a_at_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = two_servers(&pool).await;
    let token = common::http_login(a, "alice", PASSWORD).await;
    assert_eq!(get_session(a, &token).await.status(), 200);
    assert_eq!(get_session(b, &token).await.status(), 200);
    assert_eq!(logout(b, &token).await, 204);
    assert_eq!(get_session(a, &token).await.status(), 401);
    assert_eq!(logout(a, &token).await, 401);
    assert_eq!(logout(b, &token).await, 401);
}

#[tokio::test]
async fn disabling_the_user_through_b_ends_the_session_on_a_at_once() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, _b) = two_servers(&pool).await;
    let token = common::http_login(a, "alice", PASSWORD).await;
    assert_eq!(get_session(a, &token).await.status(), 200);
    kubeclaw_store::rbac::set_user_status(&pool, "alice", false)
        .await
        .unwrap();
    assert_eq!(get_session(a, &token).await.status(), 401);
    kubeclaw_store::rbac::set_user_status(&pool, "alice", true)
        .await
        .unwrap();
    assert_eq!(
        get_session(a, &token).await.status(),
        401,
        "re-enabling does not resurrect an earlier session"
    );
}

#[tokio::test]
async fn a_password_set_ends_sessions_on_the_other_server() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let (a, b) = two_servers(&pool).await;
    let on_a = common::http_login(a, "alice", PASSWORD).await;
    let on_b = common::http_login(b, "alice", PASSWORD).await;
    assert_eq!(get_session(a, &on_a).await.status(), 200);
    let resp = reqwest::Client::new()
        .post(format!("http://{b}/v1/password"))
        .bearer_auth(&on_b)
        .json(&json!({"current_password": PASSWORD, "new_password": "another long passphrase 456"}))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success(), "{}", resp.status());
    assert_eq!(get_session(a, &on_a).await.status(), 401);
}

#[tokio::test]
async fn a_session_survives_a_restart_of_the_server() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let a = spawn(&pool).await;
    let token = common::http_login(a, "alice", PASSWORD).await;
    // The first server's state is gone with its task; a new server on the same database knows the token.
    let restarted = spawn(&pool).await;
    assert_eq!(get_session(restarted, &token).await.status(), 200);
}

#[tokio::test]
async fn an_expired_session_is_refused_and_pruned() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let id = seed_user(&pool, "alice").await;
    let a = spawn(&pool).await;
    let token = "short-lived-test-token";
    admin_session::issue(&pool, &admin_session::token_hash(token), id, 1)
        .await
        .unwrap();
    assert_eq!(get_session(a, token).await.status(), 200);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if get_session(a, token).await.status() == 401 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the 1 s session never expired"
        );
        tokio::task::yield_now().await;
    }
    assert_eq!(admin_session::prune_expired(&pool).await.unwrap(), 1);
}

#[tokio::test]
async fn a_database_failure_during_lookup_answers_500_not_an_accepted_session() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let live = spawn(&pool).await;
    let token = common::http_login(live, "alice", PASSWORD).await;
    // A server whose pool can never connect: the token is real, the lookup fails.
    let dead = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(std::time::Duration::from_millis(200))
        .connect_lazy("postgres://nobody:nothing@127.0.0.1:1/nope")
        .unwrap();
    let state = kubeclaw_coordinator::AdminState::new(
        std::sync::Arc::new(kubeclaw_coordinator::LocalAuthenticator::new(pool.clone())),
        std::sync::Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool.clone())),
        dead,
        std::sync::Arc::new(kubeclaw_broker::Catalog::default()),
        std::sync::Arc::new(kubeclaw_coordinator::ConnectionRegistry::new()),
        kubeclaw_broker::KeyRing::generate("k1"),
        std::sync::Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    );
    let app = kubeclaw_coordinator::admin_router(std::sync::Arc::new(state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let resp = get_session(addr, &token).await;
    assert_eq!(resp.status(), 500);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "internal_error", "{body}");
    assert_eq!(logout(addr, &token).await, 500);
}

#[tokio::test]
async fn the_session_table_never_holds_the_token() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    seed_user(&pool, "alice").await;
    let a = spawn(&pool).await;
    let token = common::http_login(a, "alice", PASSWORD).await;
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM admin_session")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    let hit: bool = sqlx::query_scalar(
        "SELECT bool_or(position($1 in encode(token_hash, 'escape')) > 0 OR position($1 in encode(token_hash, 'hex')) > 0 \
         OR position($1 in principal::text) > 0) FROM admin_session",
    )
    .bind(&token)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!hit, "the raw token appears in admin_session");
    let stored: Vec<u8> = sqlx::query_scalar("SELECT token_hash FROM admin_session")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, admin_session::token_hash(&token));
    assert_ne!(stored, token.as_bytes());
}
