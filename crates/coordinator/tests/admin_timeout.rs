//! F1 follow-up (att-f1-brief.md, F2 tests): the admin REST listener's
//! whole-request timeout. `tests/admin_auth.rs` already exercises the
//! router's normal behavior; this file only adds the timeout itself,
//! using a short test-configured duration (`AdminState::with_request_timeout`),
//! never production's 30s.

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use sqlx::PgPool;
use std::sync::Arc;
use std::time::{Duration, Instant};
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

/// Same fixture as `tests/admin_auth.rs`'s `seed_local_user`.
async fn seed_local_user(pool: &PgPool, username: &str, password: &str) {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .expect("hash test password")
        .to_string();
    sqlx::query(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2)"#,
    )
    .bind(username)
    .bind(&hash)
    .execute(pool)
    .await
    .expect("insert local user");
}

/// Same shape as `tests/admin_auth.rs`'s `spawn_admin_server`, except it
/// takes the state directly so a test can set a short `request_timeout`
/// via `AdminState::with_request_timeout` first.
async fn spawn_with_state(state: AdminState) -> std::net::SocketAddr {
    let state = Arc::new(state);
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn read_status_code(stream: TcpStream, within: Duration) -> u16 {
    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    tokio::time::timeout(within, reader.read_line(&mut status_line))
        .await
        .expect("server did not respond within the bound -- looks hung, not just slow")
        .expect("read status line");
    status_line
        .split_whitespace()
        .nth(1)
        .expect("status line has a status code field")
        .parse()
        .expect("status code is numeric")
}

/// F2: a client that stalls mid-body against `/authenticate` (which
/// reads its full JSON body before responding) is terminated by
/// `request_timeout` rather than left open. Positive control in the same
/// test: a normal, complete request against the SAME short-timeout state
/// still gets its real answer well within it.
#[tokio::test]
async fn a_stalled_admin_request_is_terminated_positive_control_a_normal_request_succeeds() {
    let (pool, _c) = test_pool().await;
    seed_local_user(&pool, "alice", "alice password 123").await;
    let short_timeout = Duration::from_millis(300);
    let state = AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(Catalog::default()),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
    )
    .with_request_timeout(short_timeout);
    let addr = spawn_with_state(state).await;

    let mut stream = TcpStream::connect(addr)
        .await
        .expect("connect to admin server");
    let head = "POST /authenticate HTTP/1.1\r\n\
         Host: 127.0.0.1\r\n\
         content-type: application/json\r\n\
         Content-Length: 1000000\r\n\
         Connection: close\r\n\
         \r\n";
    stream
        .write_all(head.as_bytes())
        .await
        .expect("write request head");
    // A few real body bytes (an opening JSON fragment), then silence --
    // the connection stays open, matching a client that stalled rather
    // than one that failed outright.
    stream
        .write_all(br#"{"type":"local","username":"al"#)
        .await
        .expect("write partial body");

    let started = Instant::now();
    let status = read_status_code(stream, short_timeout * 10).await;
    let elapsed = started.elapsed();

    assert_eq!(
        status, 408,
        "a stalled admin request must be answered 408, not left hanging"
    );
    assert!(
        elapsed >= short_timeout,
        "must not fire before the configured timeout: waited {elapsed:?}, configured {short_timeout:?}"
    );
    assert!(
        elapsed < short_timeout * 10,
        "must fire close to the configured timeout, not some much larger fallback: waited {elapsed:?}"
    );

    // Positive control: the SAME short-timeout state still answers a
    // normal, complete request instead of cutting it off. A cheap route
    // (no token -> 401 before any hashing or DB work), not /authenticate:
    // argon2 in a debug build plus the login's DB round trips can exceed a
    // 300ms budget on a loaded host, which would make this control measure
    // host speed rather than the timeout layer.
    let client = reqwest::Client::new();
    let resp = client
        .get(format!("http://{addr}/admin/whoami"))
        .send()
        .await
        .expect("send /admin/whoami request");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "a complete request must get its real answer, not a 408"
    );
}
