//! Shared admin state across two REAL `kubeclaw-coordinator` binaries on one database (HA R5, Task 8): a session issued by A is valid
//! on B and a logout on B revokes it on A; a session outlives a restart of its issuer; a login backoff set through A is enforced by B;
//! a registry change on A reaches B's poller; the poller runs only in active mode. Every wait polls with a deadline.
//!
//! Not covered here: the in-memory health entry of B is not observable from outside (no endpoint reads it; the admin routes read
//! the row), so what a changed manifest does to it is proved by `tests/registry_sync.rs`. This file proves the poller runs on B and
//! that B serves the change. The hourly prune has no period override: `tests/admin_prune.rs` covers it.

mod common;

use std::time::{Duration, Instant};

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHasher, SaltString};
use argon2::Argon2;
use common::admin_http::manifest;
use common::binary::Coordinator;
use common::llm_stub::LlmStub;
use common::process::{until, START};
use common::{grant_role, http_login};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const USER: &str = "admin";
const PASSWORD: &str = "admin password 123";
const RUNNING: &str = "kubeclaw_loop_running{loop=\"registry_sync\"}";
const SYNC_OK: &str = "kubeclaw_loop_passes_total{loop=\"registry_sync\",result=\"ok\"}";

static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn active(url: &str, stub: &LlmStub) -> Coordinator {
    Coordinator::launch_active_with(
        url,
        &[
            ("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url()),
            ("KUBECLAW_COORDINATOR_LEADER_POLL_MS", "500"),
        ],
    )
}

fn logs(a: &Coordinator, b: &Coordinator) -> String {
    format!("A:\n{}\nB:\n{}", a.log(), b.log())
}

/// An admin with every grant these tests use, and a real password hash.
async fn seed_admin(pool: &PgPool) {
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(PASSWORD.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(USER)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .unwrap();
    grant_role(pool, "user", &id.to_string(), "admin", "admin:capabilities").await;
}

struct Rig {
    url: String,
    pool: PgPool,
    stub: LlmStub,
    a: Coordinator,
    b: Coordinator,
    http: reqwest::Client,
    _g: kubeclaw_test_support::Guard,
}

async fn rig() -> Rig {
    let (url, g) = kubeclaw_test_support::fresh_db_url().await;
    let pool = PgPool::connect(&url).await.unwrap();
    seed_admin(&pool).await;
    let stub = LlmStub::start().await;
    let (mut a, mut b) = (active(&url, &stub), active(&url, &stub));
    a.wait_ready(START);
    b.wait_ready(START);
    Rig {
        url,
        pool,
        stub,
        a,
        b,
        http: reqwest::Client::new(),
        _g: g,
    }
}

fn addr(c: &Coordinator) -> std::net::SocketAddr {
    c.admin.parse().unwrap()
}

async fn login(c: &Coordinator) -> String {
    http_login(addr(c), USER, PASSWORD).await
}

/// `(status, retry-after)` of one request with the bearer token.
async fn call(
    http: &reqwest::Client,
    c: &Coordinator,
    method: reqwest::Method,
    path: &str,
    token: &str,
) -> (u16, Option<String>) {
    let r = http
        .request(method, format!("http://{}{path}", c.admin))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let retry = r
        .headers()
        .get("retry-after")
        .map(|v| v.to_str().unwrap().to_string());
    (r.status().as_u16(), retry)
}

async fn session_status(r: &Rig, c: &Coordinator, token: &str) -> u16 {
    call(&r.http, c, reqwest::Method::GET, "/v1/session", token)
        .await
        .0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_login_on_a_is_valid_on_b_and_a_logout_on_b_revokes_it_on_a() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let token = login(&r.a).await;
    let ctx = logs(&r.a, &r.b);
    assert_eq!(session_status(&r, &r.a, &token).await, 200, "{ctx}");
    assert_eq!(session_status(&r, &r.b, &token).await, 200, "{ctx}");
    let out = call(
        &r.http,
        &r.b,
        reqwest::Method::DELETE,
        "/v1/session",
        &token,
    )
    .await;
    assert_eq!(out.0, 204, "{ctx}");
    assert_eq!(session_status(&r, &r.a, &token).await, 401, "{ctx}");
    assert_eq!(session_status(&r, &r.b, &token).await, 401, "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_survives_a_restart_of_the_replica_that_issued_it() {
    let _s = SERIAL.lock().await;
    let mut r = rig().await;
    let token = login(&r.a).await;
    assert_eq!(
        session_status(&r, &r.a, &token).await,
        200,
        "{}",
        logs(&r.a, &r.b)
    );
    r.a.sigterm();
    let st = r.a.wait_exit(Duration::from_secs(30));
    assert!(st.success(), "A exited with {st}\n{}", logs(&r.a, &r.b));
    let mut a2 = active(&r.url, &r.stub);
    a2.wait_ready(START);
    let ctx = logs(&a2, &r.b);
    assert_eq!(session_status(&r, &a2, &token).await, 200, "{ctx}");
    assert_eq!(session_status(&r, &r.b, &token).await, 200, "{ctx}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_login_backoff_set_through_a_is_enforced_by_b() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    // FREE_FAILURES (5) wrong passwords through A: the sixth attempt, through B, is refused before any password check.
    for i in 0..5 {
        let resp = r
            .http
            .post(format!("http://{}/v1/session", r.a.admin))
            .json(&serde_json::json!({"type": "local", "username": USER, "password": "wrong"}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 401, "failure {i}\n{}", r.a.log());
    }
    let resp = r
        .http
        .post(format!("http://{}/v1/session", r.b.admin))
        .json(&serde_json::json!({"type": "local", "username": USER, "password": PASSWORD}))
        .send()
        .await
        .unwrap();
    let ctx = logs(&r.a, &r.b);
    assert_eq!(resp.status().as_u16(), 429, "{ctx}");
    let secs: u64 = resp
        .headers()
        .get("retry-after")
        .unwrap_or_else(|| panic!("no Retry-After\n{ctx}"))
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=900).contains(&secs), "Retry-After {secs}");
}

async fn health_status(r: &Rig, c: &Coordinator, token: &str, name: &str) -> (u16, Value) {
    let resp = r
        .http
        .get(format!(
            "http://{}/admin/registry/capabilities/{name}",
            c.admin
        ))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    (
        resp.status().as_u16(),
        resp.json().await.unwrap_or(Value::Null),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_registry_change_on_a_is_seen_by_b_within_the_poll() {
    let _s = SERIAL.lock().await;
    let r = rig().await;
    let token = login(&r.a).await;
    let put = |c: &Coordinator, endpoint: &str| {
        let mut m = manifest("docs", None);
        m["endpoint"] = Value::String(endpoint.to_string());
        let url = format!("http://{}/admin/registry/capabilities/docs", c.admin);
        let req = r.http.put(url).bearer_auth(&token).json(&m);
        async move { req.send().await.unwrap().status().as_u16() }
    };
    let generation = || async {
        sqlx::query_scalar::<_, i64>("SELECT value FROM registry_generation WHERE id = 1")
            .fetch_one(&r.pool)
            .await
            .unwrap()
    };
    let g0 = generation().await;
    let created = put(&r.a, "http://docs.test:8080/mcp").await;
    assert!(created == 200 || created == 201, "{created}\n{}", r.a.log());
    let changed = put(&r.a, "http://docs-v2.test:8080/mcp").await;
    assert_eq!(changed, 200, "{}", r.a.log());
    assert!(generation().await > g0, "the put bumped the generation");
    // Two passes of B's registry_sync loop that began after the put: the poll (5 s) twice, plus margin.
    let base = r.b.metric(SYNC_OK).unwrap_or(0.0);
    let deadline = Instant::now() + Duration::from_secs(12);
    // B serves the new manifest and its sync loop advanced twice. (The leader's prober rewrites the health row at once, so the
    // status is not asserted: the in-memory reset is proved in tests/registry_sync.rs.)
    loop {
        let (code, body) = health_status(&r, &r.b, &token, "docs").await;
        let passes = r.b.metric(SYNC_OK).unwrap_or(0.0);
        if code == 200
            && body["endpoint"] == "http://docs-v2.test:8080/mcp"
            && body["health"]["status"].is_string()
            && passes >= base + 2.0
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "B did not converge: {code} {body} passes {passes} (base {base})\n{}",
            logs(&r.a, &r.b)
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_registry_poller_runs_in_active_mode_and_not_in_single_mode() {
    let _s = SERIAL.lock().await;
    let (url, _g) = kubeclaw_test_support::fresh_db_url().await;
    let stub = LlmStub::start().await;
    let mut single = Coordinator::launch(
        &url,
        &[("KUBECLAW_BROKER_ANTHROPIC_BASE_URL", &stub.base_url())],
    );
    single.wait_ready(START);
    // The single replica's metrics endpoint must be up, or the absence below proves nothing (`metric` is `None` for a failed scrape).
    until("the single replica's metrics are up", || async {
        single
            .metric("kubeclaw_loop_running{loop=\"leader_try\"}")
            .or_else(|| single.metric("kubeclaw_loop_running{loop=\"retention\"}"))
            .map(|_| ())
    })
    .await;
    assert!(
        single.metric(RUNNING).is_none(),
        "single mode ran the poller\n{}",
        single.log()
    );
    // Switching modes is a full stop (HA-D6): the active replica waits while a single-mode one is alive.
    single.sigterm();
    single.wait_exit(START);
    let mut active_replica = active(&url, &stub);
    active_replica.wait_ready(START);
    until("the active replica's registry_sync pass", || async {
        (active_replica.metric(SYNC_OK).unwrap_or(0.0) >= 1.0).then_some(())
    })
    .await;
    assert_eq!(
        active_replica.metric(RUNNING),
        Some(1.0),
        "{}",
        active_replica.log()
    );
}
