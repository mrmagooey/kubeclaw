//! Integration tests for the channel-instance admin routes (Task 12,
//! docs/specs/2026-09-25-v2-registry-authz.md A2/A4):
//! `PUT|GET|DELETE /admin/channel-instances/:id`, `GET
//! /admin/channel-instances`, `POST /admin/channel-instances/:id/credential`.
//!
//! Fixture helpers are copied from `tests/admin_registry.rs`, per that
//! file's own stated convention -- each file under `tests/` compiles as its
//! own crate, so there is no shared `tests/support` module to import a
//! common set of helpers from.

use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::{admin_router, AdminState, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

// -- fixture helpers, copied from admin_registry.rs's own stated convention --

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    shared_log_buf();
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

async fn seed_local_user(pool: &PgPool, username: &str, password: &str) -> PrincipalId {
    use argon2::password_hash::rand_core::OsRng;
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;
    let salt = SaltString::generate(&mut OsRng);
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .unwrap()
        .to_string();
    let id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, password_hash) VALUES ($1, 'active', $2) RETURNING id"#,
    )
    .bind(username)
    .bind(&hash)
    .fetch_one(pool)
    .await
    .expect("insert local user");
    PrincipalId(id)
}

async fn grant(pool: &PgPool, principal: &PrincipalId, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(principal.0.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn spawn_admin_server(pool: PgPool, catalog: Catalog) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/authenticate"))
        .json(&json!({ "type": "local", "username": username, "password": password }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

// -- end shared fixture --

async fn seed_channel_manifest(pool: &PgPool, type_: &str) {
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(type_)
    .bind(format!("ghcr.io/x/{type_}@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .unwrap();
}

/// Convenience: seed one admin with `admin:channel_instances`, spin up the
/// server, log in, hand back everything a test needs.
async fn setup(
    username: &str,
    password: &str,
) -> (
    PgPool,
    std::net::SocketAddr,
    reqwest::Client,
    String,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let (pool, container) = test_pool().await;
    let principal = seed_local_user(&pool, username, password).await;
    grant(&pool, &principal, "admin", "admin:channel_instances").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, username, password).await;
    (pool, addr, client, token, container)
}

#[tokio::test]
async fn put_mints_a_credential_only_on_create_and_never_again_on_update() {
    let (pool, addr, client, token, _c) = setup("ci-admin", "correct-horse-battery-1").await;
    seed_channel_manifest(&pool, "http").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-a"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-a", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let body: Value = create.json().await.unwrap();
    let credential = body["credential"]
        .as_str()
        .expect("credential in create response")
        .to_string();
    assert_eq!(credential.len(), 64);

    // The property under test: an update never returns (or changes) a
    // credential. Mutation that must make this fail (m1): have
    // put_channel_instance_route also mint/return one on the Updated
    // branch.
    let update = client
        .put(format!("http://{addr}/admin/channel-instances/inst-a"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-a", "type": "http", "config": {"changed": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), reqwest::StatusCode::OK);
    let update_body = update.text().await.unwrap();
    assert!(
        !update_body.contains("credential"),
        "an update response must never carry a credential field: {update_body}"
    );
}

#[tokio::test]
async fn put_rejects_url_id_mismatch_with_400() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-mismatch", "correct-horse-battery-6").await;
    seed_channel_manifest(&pool, "http").await;

    let resp = client
        .put(format!("http://{addr}/admin/channel-instances/inst-url"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-body", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_rejects_an_unknown_type_with_400() {
    let (_pool, addr, client, token, _c) =
        setup("ci-admin-unknown-type", "correct-horse-battery-7").await;
    // No channel_manifest row seeded for "nonexistent" at all.
    let resp = client
        .put(format!(
            "http://{addr}/admin/channel-instances/inst-unknown"
        ))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-unknown", "type": "nonexistent", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn put_rejects_a_type_change_on_an_existing_instance_with_409() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-typechange", "correct-horse-battery-8").await;
    seed_channel_manifest(&pool, "http").await;
    seed_channel_manifest(&pool, "irc").await;

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-tc"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-tc", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let retype = client
        .put(format!("http://{addr}/admin/channel-instances/inst-tc"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-tc", "type": "irc", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(retype.status(), reqwest::StatusCode::CONFLICT);
}

/// GET and LIST must never carry a credential or hash field. Explicit key
/// assertion (not just "credential absent"): guards against a differently
/// named leak too. Mutation that must make this fail (m2): add
/// `credential_ref` to the GET response.
#[tokio::test]
async fn get_and_list_never_expose_a_credential_or_hash_field() {
    let (pool, addr, client, token, _c) =
        setup("ci-admin-getlist", "correct-horse-battery-9").await;
    seed_channel_manifest(&pool, "http").await;

    client
        .put(format!("http://{addr}/admin/channel-instances/inst-gl"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-gl", "type": "http", "config": {"k": "v"}}))
        .send()
        .await
        .unwrap();

    let get_body: Value = client
        .get(format!("http://{addr}/admin/channel-instances/inst-gl"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let get_keys: std::collections::BTreeSet<&str> = get_body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        get_keys,
        std::collections::BTreeSet::from(["id", "type", "config"]),
        "GET response must carry exactly id/type/config, no credential or hash field: {get_body}"
    );

    let list_body: Value = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let list = list_body.as_array().unwrap();
    assert!(!list.is_empty());
    for entry in list {
        let keys: std::collections::BTreeSet<&str> = entry
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["id", "type", "config"]),
            "LIST entries must carry exactly id/type/config: {entry}"
        );
    }
}

#[tokio::test]
async fn rotate_returns_a_new_credential_and_the_old_one_stops_verifying() {
    let (pool, addr, client, token, _c) = setup("ci-admin2", "correct-horse-battery-2").await;
    seed_channel_manifest(&pool, "http").await;

    let create: Value = client
        .put(format!("http://{addr}/admin/channel-instances/inst-b"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-b", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let old_credential = create["credential"].as_str().unwrap().to_string();

    let rotate: Value = client
        .post(format!(
            "http://{addr}/admin/channel-instances/inst-b/credential"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let new_credential = rotate["credential"].as_str().unwrap();
    assert_ne!(new_credential, old_credential);

    let new_verifies = kubeclaw_coordinator::channel::auth::verify_channel_credential(
        &pool,
        "inst-b",
        new_credential,
    )
    .await
    .unwrap();
    assert!(new_verifies, "the newly rotated credential must verify");

    let old_verifies = kubeclaw_coordinator::channel::auth::verify_channel_credential(
        &pool,
        "inst-b",
        &old_credential,
    )
    .await
    .unwrap();
    assert!(
        !old_verifies,
        "the old credential must stop verifying immediately after rotation"
    );
}

#[tokio::test]
async fn rotate_on_a_missing_instance_is_404() {
    let (_pool, addr, client, token, _c) =
        setup("ci-admin-rotate-404", "correct-horse-battery-10").await;
    let resp = client
        .post(format!(
            "http://{addr}/admin/channel-instances/does-not-exist/credential"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn delete_is_404_when_missing_and_409_while_a_schedule_references_it() {
    let (pool, addr, client, token, _c) = setup("ci-admin3", "correct-horse-battery-3").await;
    seed_channel_manifest(&pool, "http").await;

    let missing = client
        .delete(format!(
            "http://{addr}/admin/channel-instances/never-existed"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    client
        .put(format!("http://{addr}/admin/channel-instances/inst-c"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-c", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();

    // Positive control: no schedule yet -- delete succeeds.
    let delete_ok = client
        .delete(format!("http://{addr}/admin/channel-instances/inst-c"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_ok.status(), reqwest::StatusCode::NO_CONTENT);

    // The property under test: a schedule-referenced instance refuses
    // (409). Mutation that must make this fail (m3): map ScheduleInUse to
    // 204 instead.
    client
        .put(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-d", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('sched-owner-2', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO schedule (principal, channel_instance_id, conversation_ref, payload, trigger_kind, cron_expr, next_fire_at) \
         VALUES ($1, 'inst-d', 'conv', 'payload', 'cron', '0 0 * * * *', now() + interval '1 hour')",
    )
    .bind(user_id)
    .execute(&pool)
    .await
    .unwrap();
    let delete_blocked = client
        .delete(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_blocked.status(), reqwest::StatusCode::CONFLICT);

    // The row must survive a refused delete.
    let still_there = client
        .get(format!("http://{addr}/admin/channel-instances/inst-d"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(still_there.status(), reqwest::StatusCode::OK);
}

/// Controller ruling: every one of the five routes (method x path) gets its
/// own cross-kind 403 test with a positive control -- a principal holding
/// only a DIFFERENT kind's grant (`admin:tools`) is refused with 403, and
/// the right grant (`admin:channel_instances`) succeeds. Table-driven over
/// all five; DELETE runs last since it consumes the fixture row.
///
/// Mutation-verified directly against the handlers: temporarily removing
/// the `require_admin_grant` call from `rotate_channel_instance_credential_route`
/// and, separately, from `delete_channel_instance_route`, each made this
/// test fail (see the implementation report for the exact failing lines).
#[tokio::test]
async fn each_of_the_five_routes_requires_its_own_kinds_grant_not_a_different_kinds() {
    let (pool, _c) = test_pool().await;
    seed_channel_manifest(&pool, "http").await;

    let wrong = seed_local_user(&pool, "wrong-kind-admin", "correct-horse-battery-4").await;
    grant(&pool, &wrong, "admin", "admin:tools").await;
    let right = seed_local_user(&pool, "right-kind-admin", "correct-horse-battery-11").await;
    grant(&pool, &right, "admin", "admin:channel_instances").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(&client, addr, "wrong-kind-admin", "correct-horse-battery-4").await;
    let right_token = login(
        &client,
        addr,
        "right-kind-admin",
        "correct-horse-battery-11",
    )
    .await;

    let id = "inst-ck";

    // 1. PUT /admin/channel-instances/:id
    let put_body = json!({"id": id, "type": "http", "config": {}});
    let put_wrong = client
        .put(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_wrong.status(),
        403,
        "PUT: admin:tools alone must not authorize"
    );
    let put_right = client
        .put(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_right.status(),
        201,
        "PUT: admin:channel_instances must authorize"
    );

    // 2. GET /admin/channel-instances/:id
    let get_wrong = client
        .get(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_wrong.status(),
        403,
        "GET single: admin:tools alone must not authorize"
    );
    let get_right = client
        .get(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_right.status(),
        200,
        "GET single: admin:channel_instances must authorize"
    );

    // 3. GET /admin/channel-instances (LIST)
    let list_wrong = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_wrong.status(),
        403,
        "LIST: admin:tools alone must not authorize"
    );
    let list_right = client
        .get(format!("http://{addr}/admin/channel-instances"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_right.status(),
        200,
        "LIST: admin:channel_instances must authorize"
    );

    // 4. POST /admin/channel-instances/:id/credential (rotate)
    let rotate_wrong = client
        .post(format!(
            "http://{addr}/admin/channel-instances/{id}/credential"
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        rotate_wrong.status(),
        403,
        "rotate: admin:tools alone must not authorize"
    );
    let rotate_right = client
        .post(format!(
            "http://{addr}/admin/channel-instances/{id}/credential"
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        rotate_right.status(),
        200,
        "rotate: admin:channel_instances must authorize"
    );

    // 5. DELETE /admin/channel-instances/:id -- last, consumes the row.
    let delete_wrong = client
        .delete(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_wrong.status(),
        403,
        "DELETE: admin:tools alone must not authorize"
    );
    let delete_right = client
        .delete(format!("http://{addr}/admin/channel-instances/{id}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_right.status(),
        204,
        "DELETE: admin:channel_instances must authorize"
    );
}

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- same pattern as
/// `tests/origination.rs`'s `CapturingWriter`
/// (`run_scheduler_survives_a_panicking_tick_and_keeps_polling`), except
/// installed as the process-wide GLOBAL default (see `shared_log_buf`
/// below) rather than a per-test scoped one.
#[derive(Clone, Default)]
struct CapturingWriter(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
    type Writer = CapturingWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Installs a single process-wide `CapturingWriter` subscriber as tracing's
/// GLOBAL default, exactly once, and hands back the shared buffer it writes
/// into.
///
/// Why global instead of `tracing::subscriber::set_default` (a per-thread
/// scoped override, the pattern `tests/origination.rs` uses): every test in
/// this file drives the SAME `tracing::info!` call sites in
/// `channel_instance_routes.rs` (all of them PUT-create a channel instance).
/// `tracing-core` caches each call site's `Interest` the first time ANY
/// thread in the process reaches it, based on whichever subscribers are
/// alive at that moment -- ordinarily fine, since installing/dropping a new
/// `Dispatch` is supposed to trigger a recompute. Empirically, under this
/// binary's 10-way parallel `#[tokio::test]`s racing to be the first to hit
/// that call site, a per-test scoped `set_default` still lost that race
/// often enough to make the log-content assertions flaky: whichever test's
/// request happened to reach the handler before this test's guard was
/// installed could lock the call site's interest in as disabled for the
/// rest of the process.
///
/// Calling this from the very first line of `test_pool` -- which every test
/// in this file awaits before doing anything else, HTTP or DB -- forces the
/// global subscriber to exist (via `OnceLock::get_or_init`, which blocks
/// every other concurrent caller until initialization finishes) before any
/// test's route code can possibly run, closing the race outright rather
/// than trying to win it.
fn shared_log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static LOG_BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> =
        std::sync::OnceLock::new();
    LOG_BUF
        .get_or_init(|| {
            let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
            let subscriber = tracing_subscriber::fmt()
                .with_writer(CapturingWriter(buf.clone()))
                .with_ansi(false)
                .finish();
            // Best-effort: some other test binary in the same process could
            // theoretically have already set a global default first (it
            // can't -- each `--test` target is its own process -- but
            // `.ok()` rather than `.expect()` keeps this robust either way).
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

/// Every write emits a structured log line carrying actor/kind/id/operation/
/// type -- and the minted credential must never appear in it. Reads only
/// the slice of the shared log buffer appended during this test's own
/// request (an offset taken right before sending it), since the buffer is
/// shared process-wide with the other nine tests in this file (see
/// `shared_log_buf`'s doc comment).
#[tokio::test]
async fn put_create_logs_kind_id_action_and_type_but_never_the_credential() {
    let (pool, addr, client, token, _c) = setup("log-admin", "correct-horse-battery-12").await;
    seed_channel_manifest(&pool, "http").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let create = client
        .put(format!("http://{addr}/admin/channel-instances/inst-log"))
        .bearer_auth(&token)
        .json(&json!({"id": "inst-log", "type": "http", "config": {}}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    let body: Value = create.json().await.unwrap();
    let credential = body["credential"].as_str().unwrap().to_string();

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text.contains("inst-log"),
        "log must carry the instance id: {log_text}"
    );
    assert!(
        log_text.contains("channel_instance"),
        "log must carry the kind: {log_text}"
    );
    assert!(
        log_text.contains("put"),
        "log must carry the operation: {log_text}"
    );
    assert!(
        log_text.contains("http"),
        "log must carry the type: {log_text}"
    );
    assert!(
        !log_text.contains(&credential),
        "the minted credential must never appear in a log line: {log_text}"
    );
}
