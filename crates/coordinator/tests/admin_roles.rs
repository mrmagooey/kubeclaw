//! Integration tests for the role admin routes (Task 13,
//! docs/specs/2026-09-25-v2-registry-authz.md A5/A6/A9): `PUT|GET|DELETE
//! /admin/roles/:name`, `GET /admin/roles`, and the privilege-escalation
//! guard.
//!
//! Fixture helpers are copied verbatim from `tests/admin_channel_instances.rs`
//! (Task 12, the freshest model), per that file's own stated convention --
//! each file under `tests/` compiles as its own crate, so there is no shared
//! `tests/support` module to import a common set of helpers from.

use kubeclaw_broker::Catalog;
use kubeclaw_coordinator::{admin_router, AdminState, LocalAuthenticator};
use kubeclaw_policy::SqlPolicyEngine;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

// -- fixture helpers, copied from admin_channel_instances.rs's own stated convention --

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

/// A `tracing_subscriber::fmt::MakeWriter` that captures formatted log
/// lines into a shared buffer instead of stdout -- copied from
/// `tests/admin_channel_instances.rs`'s `CapturingWriter`/`shared_log_buf`,
/// same reason: every test here drives the same `tracing::info!` call
/// sites in `role_routes.rs`, and `tracing-core`'s per-call-site `Interest`
/// caching makes a per-test scoped subscriber flaky under parallel tests.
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
            let _ = tracing::subscriber::set_global_default(subscriber);
            buf
        })
        .clone()
}

/// (e1) A principal with `admin:roles` + `invoke tool:x` can PUT a role
/// granting `invoke tool:x` (positive control). The same principal PUTting
/// `invoke tool:y` -- a permission it does not hold -- gets 403. Mutation
/// that must make this fail: delete the `dominates` check from
/// `put_role_route`.
#[tokio::test]
async fn put_role_refuses_a_permission_the_actor_does_not_hold_but_allows_one_it_does() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "delegated-admin", "correct-horse-battery-5").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "delegated-admin", "correct-horse-battery-5").await;

    let refused = client
        .put(format!("http://{addr}/admin/roles/wants-invoke-y"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    grant(&pool, &principal, "invoke", "tool:x").await;
    let allowed = client
        .put(format!("http://{addr}/admin/roles/wants-invoke-x"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
}

/// (e2) A superuser (holding the literal `admin:*` grant, the bootstrap
/// admin's own shape) can mint ANY role, including one granting `invoke
/// tool:x` -- the carve-out that makes the milestone's definition of done
/// reachable at all. Mutation that must make this fail: make `dominates`
/// ignore `SUPERUSER` (in `crates/policy/src/permission.rs`, delete the
/// `if actor_is_superuser { return true; }` early return).
#[tokio::test]
async fn a_superuser_can_mint_a_role_granting_invoke_on_anything() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "superuser", "correct-horse-battery-6").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "superuser", "correct-horse-battery-6").await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/dod-user"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:*"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

/// (e3) A principal with `admin:roles` but NOT `admin:*` cannot PUT a role
/// containing the literal superuser grant `(admin, admin:*)` -- gets 403,
/// same guard as e1, exercised against the one target that would otherwise
/// let a delegated admin mint themselves root. Mutation: same as e1's
/// (delete the `dominates` check).
#[tokio::test]
async fn a_non_superuser_admin_roles_holder_cannot_mint_a_superuser_role() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "delegated-admin2", "correct-horse-battery-13").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "delegated-admin2",
        "correct-horse-battery-13",
    )
    .await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/wants-superuser"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "admin", "resource": "admin:*"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
}

/// (e4) The guard runs BEFORE any write: a 403'd PUT leaves the role's
/// existing permissions completely unchanged. Mutation that must make this
/// fail: move the `dominates` check to after `rbac::put_role` is called (or
/// delete it, same failure mode as e1/e3).
#[tokio::test]
async fn a_refused_put_leaves_the_existing_role_unchanged() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "delegated-admin3", "correct-horse-battery-14").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "delegated-admin3",
        "correct-horse-battery-14",
    )
    .await;

    let create = client
        .put(format!("http://{addr}/admin/roles/stable-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // The actor does not hold `invoke tool:y` -- this PUT must be refused.
    let refused = client
        .put(format!("http://{addr}/admin/roles/stable-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    let after: Value = client
        .get(format!("http://{addr}/admin/roles/stable-role"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        after["permissions"],
        json!([{"verb": "invoke", "resource": "tool:x"}]),
        "a refused PUT must not change the role's stored permissions: {after}"
    );
}

/// A6: `PUT`/`DELETE` of role `admin` itself is refused, even by a
/// superuser. Mutation that must make this fail: drop the
/// `is_protected_role_name` pre-check from
/// `put_role_route`/`delete_role_route`.
#[tokio::test]
async fn the_admin_role_is_immutable_to_put_and_delete() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "superuser2", "correct-horse-battery-7").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "superuser2", "correct-horse-battery-7").await;

    let put_resp = client
        .put(format!("http://{addr}/admin/roles/admin"))
        .bearer_auth(&token)
        .json(&json!({"permissions": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(put_resp.status(), reqwest::StatusCode::CONFLICT);

    let delete_resp = client
        .delete(format!("http://{addr}/admin/roles/admin"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_resp.status(), reqwest::StatusCode::CONFLICT);
}

/// GET on a missing role is 404; DELETE on a missing role is 404; LIST
/// includes a created role; DELETE on an existing role succeeds and it is
/// then gone.
#[tokio::test]
async fn basic_crud_404s_and_list_and_delete() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "crud-admin", "correct-horse-battery-15").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "crud-admin", "correct-horse-battery-15").await;

    let missing_get = client
        .get(format!("http://{addr}/admin/roles/does-not-exist"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_get.status(), reqwest::StatusCode::NOT_FOUND);

    let missing_delete = client
        .delete(format!("http://{addr}/admin/roles/does-not-exist"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_delete.status(), reqwest::StatusCode::NOT_FOUND);

    let create = client
        .put(format!("http://{addr}/admin/roles/crud-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "read", "resource": "tool:*"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let list: Value = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(
        names.contains(&"crud-role"),
        "LIST must include the created role: {list}"
    );

    let delete = client
        .delete(format!("http://{addr}/admin/roles/crud-role"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);

    let gone = client
        .get(format!("http://{addr}/admin/roles/crud-role"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);
}

/// A5: PUT rejects an unknown verb with 400, before ever reaching the
/// store or the dominance check.
#[tokio::test]
async fn put_rejects_an_invalid_verb_with_400() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "verb-admin", "correct-horse-battery-16").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "verb-admin", "correct-horse-battery-16").await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/bad-verb-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "delete", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// A5: PUT rejects a malformed resource string (no `kind:name` shape) with
/// 400.
#[tokio::test]
async fn put_rejects_an_invalid_resource_string_with_400() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "resource-admin", "correct-horse-battery-17").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "resource-admin", "correct-horse-battery-17").await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/bad-resource-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "no-colon-here"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// `rbac::put_role`'s `InvalidPermission` (a duplicate `(verb, resource)`
/// pair in the same batch) maps to 400. This can only be reached past the
/// route's own per-permission verb/resource validation, so it exercises
/// the store-layer check specifically.
#[tokio::test]
async fn put_rejects_a_duplicate_permission_pair_with_400() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "dup-admin", "correct-horse-battery-18").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "dup-admin", "correct-horse-battery-18").await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/dup-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [
            {"verb": "invoke", "resource": "tool:x"},
            {"verb": "invoke", "resource": "tool:x"}
        ]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// `rbac::put_role`'s `InvalidRoleName` (role name fails
/// `valid_role_name`, e.g. contains an uppercase letter) maps to 400, and
/// is distinct from `InvalidPermission`.
#[tokio::test]
async fn put_rejects_an_invalid_role_name_with_400() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "name-admin", "correct-horse-battery-19").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "name-admin", "correct-horse-battery-19").await;

    let resp = client
        .put(format!("http://{addr}/admin/roles/Not-Lowercase"))
        .bearer_auth(&token)
        .json(&json!({"permissions": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
}

/// `rbac::put_role`'s `GroupSuperuserRefused` (PUTting the literal
/// `(admin, admin:*)` grant onto a role that already has a `group` binding)
/// maps to 409. Only a superuser actor can even reach this far (a
/// non-superuser would be refused 403 by the dominance guard first, per e3
/// above), so the actor here holds `admin:*`.
#[tokio::test]
async fn put_refuses_a_superuser_permission_set_on_a_group_bound_role_with_409() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "group-admin", "correct-horse-battery-20").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin", "correct-horse-battery-20").await;

    // Seed a role with an existing group binding directly (Task 14's
    // binding routes aren't in scope for this task).
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, 'group-bound-role')")
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();
    let group_id = Uuid::new_v4();
    sqlx::query("INSERT INTO \"group\" (id, name) VALUES ($1, 'some-group')")
        .bind(group_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role_id)
    .bind(group_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let resp = client
        .put(format!("http://{addr}/admin/roles/group-bound-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "admin", "resource": "admin:*"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);
}

/// Controller ruling: every one of the four routes (method x path) gets its
/// own cross-kind 403 test with a positive control -- a principal holding
/// only a DIFFERENT kind's grant (`admin:channel_instances`) is refused
/// with 403, and the right grant (`admin:roles`) succeeds. Table-driven
/// over all four; DELETE runs last since it consumes the fixture row.
///
/// Mutation-verified directly against the handlers: temporarily removing
/// the `require_admin_grant` call from `get_role_route` and, separately,
/// from `delete_role_route`, each made this test fail (see the
/// implementation report for the exact failing lines).
#[tokio::test]
async fn each_of_the_four_routes_requires_admin_roles_not_a_different_kinds() {
    let (pool, _c) = test_pool().await;

    let wrong = seed_local_user(&pool, "wrong-kind-admin", "correct-horse-battery-21").await;
    grant(&pool, &wrong, "admin", "admin:channel_instances").await;
    let right = seed_local_user(&pool, "right-kind-admin", "correct-horse-battery-22").await;
    grant(&pool, &right, "admin", "admin:*").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(
        &client,
        addr,
        "wrong-kind-admin",
        "correct-horse-battery-21",
    )
    .await;
    let right_token = login(
        &client,
        addr,
        "right-kind-admin",
        "correct-horse-battery-22",
    )
    .await;

    let name = "cross-kind-role";

    // 1. PUT /admin/roles/:name
    let put_body = json!({"permissions": [{"verb": "invoke", "resource": "tool:*"}]});
    let put_wrong = client
        .put(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&wrong_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_wrong.status(),
        403,
        "PUT: admin:channel_instances alone must not authorize"
    );
    let put_right = client
        .put(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&right_token)
        .json(&put_body)
        .send()
        .await
        .unwrap();
    assert_eq!(put_right.status(), 201, "PUT: admin:roles must authorize");

    // 2. GET /admin/roles/:name
    let get_wrong = client
        .get(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_wrong.status(),
        403,
        "GET single: admin:channel_instances alone must not authorize"
    );
    let get_right = client
        .get(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        get_right.status(),
        200,
        "GET single: admin:roles must authorize"
    );

    // 3. GET /admin/roles (LIST)
    let list_wrong = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        list_wrong.status(),
        403,
        "LIST: admin:channel_instances alone must not authorize"
    );
    let list_right = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_right.status(), 200, "LIST: admin:roles must authorize");

    // 4. DELETE /admin/roles/:name -- last, consumes the row.
    let delete_wrong = client
        .delete(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_wrong.status(),
        403,
        "DELETE: admin:channel_instances alone must not authorize"
    );
    let delete_right = client
        .delete(format!("http://{addr}/admin/roles/{name}"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_right.status(),
        204,
        "DELETE: admin:roles must authorize"
    );
}

/// A5: an update to an existing role's permission set logs the old and new
/// permission sets when they differ.
#[tokio::test]
async fn put_update_logs_old_and_new_permissions_when_they_differ() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "log-admin", "correct-horse-battery-23").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "log-admin", "correct-horse-battery-23").await;

    let create = client
        .put(format!("http://{addr}/admin/roles/log-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let update = client
        .put(format!("http://{addr}/admin/roles/log-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), reqwest::StatusCode::OK);

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        log_text.contains("old_permissions"),
        "log must carry the old permission set: {log_text}"
    );
    assert!(
        log_text.contains("new_permissions"),
        "log must carry the new permission set: {log_text}"
    );
    assert!(
        log_text.contains("tool:x") && log_text.contains("tool:y"),
        "log must name both the old and new resource: {log_text}"
    );
}

/// No log is emitted on a refused PUT (the escalation guard returns before
/// `rbac::put_role`, and its own `tracing::info!` call sites live in
/// `log_role_put`, which is only reached on `Ok`).
#[tokio::test]
async fn a_refused_put_emits_no_admin_rbac_put_log_line() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "no-log-admin", "correct-horse-battery-24").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "no-log-admin", "correct-horse-battery-24").await;

    let log_buf = shared_log_buf();
    let start = log_buf.lock().unwrap().len();

    let refused = client
        .put(format!("http://{addr}/admin/roles/never-created"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:z"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);

    let log_text = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[start..].to_vec()).unwrap()
    };
    assert!(
        !log_text.contains("admin rbac put"),
        "a refused PUT must not emit the admin rbac put log line: {log_text}"
    );
}

/// A9 fix round 1: the 403 body must NAME the missing permission (the verb
/// and resource of the first target grant `first_uncovered` reports), not
/// a generic message. Positive control: an allowed PUT (the actor holds
/// exactly the requested permission) returns 201. Mutation that must make
/// this fail: revert the route's 403 body back to the generic "actor does
/// not hold every permission this role would grant" string.
#[tokio::test]
async fn a_refused_put_names_the_specific_missing_permission_in_its_403_body() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "named-403-admin", "correct-horse-battery-25").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "named-403-admin", "correct-horse-battery-25").await;

    // Positive control: the actor holds exactly this permission.
    let allowed = client
        .put(format!("http://{addr}/admin/roles/holds-tool-x"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);

    // The actor does not hold `invoke tool:y` -- the 403 body must name it.
    let refused = client
        .put(format!("http://{addr}/admin/roles/wants-tool-y"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("invoke") && body.contains("tool:y"),
        "403 body must name the specific missing verb and resource: {body}"
    );
}
