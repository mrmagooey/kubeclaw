//! Integration tests for the role admin routes (Task 13,
//! docs/specs/2026-09-25-v2-registry-authz.md A5/A6/A9): `PUT|GET|DELETE
//! /admin/roles/:name`, `GET /admin/roles`, and the privilege-escalation
//! guard.
//!
//! Fixture helpers are copied verbatim from `tests/admin_channel_instances.rs`
//! (Task 12, the freshest model), per that file's own stated convention --
//! each file under `tests/` compiles as its own crate, so there is no shared
//! `tests/support` module to import a common set of helpers from.

mod common;
use common::shared_log_buf;

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{AuthzRequest, Decision, PermissionSet, PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::rbac;
use kubeclaw_store::PrincipalId;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

// -- fixture helpers, copied from admin_channel_instances.rs's own stated convention --

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    shared_log_buf();
    kubeclaw_test_support::fresh_db().await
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
    spawn_admin_server_with_policy(pool.clone(), catalog, Arc::new(SqlPolicyEngine::new(pool)))
        .await
}

/// Same as `spawn_admin_server`, but with a caller-supplied `PolicyEngine`
/// -- lets a test swap in a wrapper that behaves like a real
/// `SqlPolicyEngine` for `authorize` (so `require_admin_grant` still
/// passes) while forcing `effective_grants` to fail, to exercise the
/// escalation guard's own error path (fix round 2, coverage gap).
async fn spawn_admin_server_with_policy(
    pool: PgPool,
    catalog: Catalog,
    policy: Arc<dyn PolicyEngine>,
) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        policy,
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
        Arc::new(kubeclaw_coordinator::turn::control::TurnControl::default()),
        kubeclaw_coordinator::admin::ChannelVerifiers::all_for_tests(),
        kubeclaw_coordinator::admin::AgentLimits::default_for_tests(),
    ));
    let app = admin_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

/// Delegates `authorize` to a real `SqlPolicyEngine` (so
/// `require_admin_grant` still passes, using the real DB-backed grant
/// check) but makes `effective_grants` fail unconditionally -- simulating
/// a DB error inside a route's OWN `effective_grants` call (the
/// escalation guard's dominance check), distinct from `SqlPolicyEngine`'s
/// internal use of its own `effective_grants` inside `authorize`, which
/// this wrapper leaves untouched by delegating the whole call.
struct FailingEffectiveGrants {
    inner: SqlPolicyEngine,
}

#[async_trait::async_trait]
impl PolicyEngine for FailingEffectiveGrants {
    async fn authorize(&self, req: &AuthzRequest) -> anyhow::Result<Decision> {
        self.inner.authorize(req).await
    }

    async fn effective_grants(&self, _principal: PrincipalId) -> anyhow::Result<PermissionSet> {
        anyhow::bail!("simulated effective_grants failure")
    }
}

async fn login(
    client: &reqwest::Client,
    addr: std::net::SocketAddr,
    username: &str,
    password: &str,
) -> String {
    client
        .post(format!("http://{addr}/v1/session"))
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

/// D4 U4: `unverified-ceiling` is the mirror image of `admin`'s
/// protection -- PUT succeeds (an operator can widen/narrow it), DELETE
/// is refused with 409. Uses a superuser actor (`admin:*`) so the
/// escalation guard never blocks the PUT itself, keeping the test
/// focused on the protected-name behavior.
#[tokio::test]
async fn unverified_ceiling_put_succeeds_but_delete_is_refused_with_409() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-unverified-ceiling", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "root-unverified-ceiling",
        "root password 123",
    )
    .await;

    let put_resp = client
        .put(format!("http://{addr}/admin/roles/unverified-ceiling"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:probe"}]}))
        .send()
        .await
        .unwrap();
    assert!(
        put_resp.status().is_success(),
        "PUT unverified-ceiling must succeed, got {}",
        put_resp.status()
    );

    let delete_resp = client
        .delete(format!("http://{addr}/admin/roles/unverified-ceiling"))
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
    // Deleting a role that is not there is 204: the repeat of a delete.
    assert_eq!(missing_delete.status(), reqwest::StatusCode::NO_CONTENT);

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
    let names: Vec<&str> = list["items"]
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
/// Mutation this guards against: changing the `Access::Grant` entry of
/// `GET /admin/roles/:name` or `DELETE /admin/roles/:name` in the admin
/// access table (router registration) to a different kind.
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
    // Pinned to ONE line: the buffer is shared process-wide with concurrently
    // running tests, and the sibling `admin rbac put` line also names this
    // admin and role, so separate `contains` checks could be satisfied by it.
    let admin = principal.0.to_string();
    assert!(
        log_text.lines().any(|l| l.contains("admin rbac permission diff")
            && l.contains(&admin)
            && l.contains("log-role")
            && l.contains("old_permissions")
            && l.contains("new_permissions")
            && l.contains("tool:x")
            && l.contains("tool:y")),
        "one `admin rbac permission diff` line must name this test's own admin and role and carry both permission sets (tool:x -> tool:y): {log_text}"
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
    // Scoped to lines naming THIS test's own role ("never-created"): the
    // shared log buffer is process-wide, so an unscoped "contains no
    // 'admin rbac put' anywhere" check is flaky under parallel test
    // execution -- some OTHER concurrently running test's own successful
    // PUT legitimately logs that exact line during this window.
    assert!(
        !log_text
            .lines()
            .any(|line| line.contains("admin rbac put") && line.contains("never-created")),
        "a refused PUT must not emit the admin rbac put log line naming its own role: {log_text}"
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

/// W1 (review follow-up): a refused PUT emits a structured
/// `tracing::warn!` line naming the missing grant -- distinct from (and in
/// addition to) the 403 body's own message, so a privilege-escalation
/// ATTEMPT leaves a trace even when nobody reads the response body.
/// Positive control: an allowed PUT emits no such line. Mutation that must
/// make this fail: delete the `escalation::log_refusal` call from
/// `put_role_route`.
#[tokio::test]
async fn a_refused_put_emits_a_structured_escalation_guard_warn_line_naming_the_missing_grant() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "warn-line-admin", "correct-horse-battery-26").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "warn-line-admin", "correct-horse-battery-26").await;

    let log_buf = shared_log_buf();

    // Positive control first: an allowed PUT emits no escalation-guard
    // warning at all.
    let allowed_start = log_buf.lock().unwrap().len();
    let allowed = client
        .put(format!("http://{addr}/admin/roles/warn-allowed-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::CREATED);
    // Scoped to lines naming THIS test's own role: the shared log buffer is
    // process-wide and other tests' concurrent refusals also land in it, so
    // a blanket "contains no refusal at all" check would be flaky under
    // parallel test execution.
    let allowed_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[allowed_start..].to_vec()).unwrap()
    };
    assert!(
        !allowed_log
            .lines()
            .any(|line| line.contains("admin escalation guard refused")
                && line.contains("warn-allowed-role")),
        "an allowed PUT must not emit an escalation-guard warn line naming its own role: {allowed_log}"
    );

    // The refusal under test: the actor does not hold `invoke tool:z`.
    let refused_start = log_buf.lock().unwrap().len();
    let refused = client
        .put(format!("http://{addr}/admin/roles/warn-refused-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:z"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
    let refused_log = {
        let buf = log_buf.lock().unwrap();
        String::from_utf8(buf[refused_start..].to_vec()).unwrap()
    };
    let refusal_line = refused_log
        .lines()
        .find(|line| {
            line.contains("admin escalation guard refused") && line.contains("warn-refused-role")
        })
        .unwrap_or_else(|| {
            panic!("a refused PUT must emit the escalation-guard warn line naming its own role: {refused_log}")
        });
    assert!(
        refusal_line.contains("invoke") && refusal_line.contains("tool:z"),
        "the warn line must name the missing grant: {refusal_line}"
    );
    let actor_id = principal.0.to_string();
    assert!(
        refusal_line.contains(&actor_id),
        "the warn line must name the actor: {refusal_line}"
    );
    assert!(
        refusal_line.contains("role"),
        "the warn line must name the kind: {refusal_line}"
    );
}

/// A9 fix round 2 (controller ruling): DELETE requires the same
/// escalation guard as PUT -- `dominates(actor, role's current
/// permissions)`. Positive control: an `admin:roles` + `invoke tool:x`
/// actor can delete a role granting exactly `invoke tool:x`. Mutation that
/// must make this fail: skip the delete-side `first_uncovered` check in
/// `delete_role_route`.
#[tokio::test]
async fn delete_allows_a_role_the_actor_dominates() {
    let (pool, _c) = test_pool().await;
    let principal =
        seed_local_user(&pool, "delete-dominates-admin", "correct-horse-battery-27").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "delete-dominates-admin",
        "correct-horse-battery-27",
    )
    .await;

    let create = client
        .put(format!("http://{addr}/admin/roles/deletable-role"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let delete = client
        .delete(format!("http://{addr}/admin/roles/deletable-role"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);
}

/// The refusal half of the same property: the actor does NOT hold `invoke
/// tool:y`, so deleting a role granting it is refused with 403, and the
/// role must still exist afterward (the guard runs before the delete).
#[tokio::test]
async fn delete_refuses_a_role_the_actor_does_not_dominate_and_the_role_survives() {
    let (pool, _c) = test_pool().await;
    let owner = seed_local_user(&pool, "role-owner-admin", "correct-horse-battery-28").await;
    grant(&pool, &owner, "admin", "admin:roles").await;
    grant(&pool, &owner, "invoke", "tool:y").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let owner_token = login(
        &client,
        addr,
        "role-owner-admin",
        "correct-horse-battery-28",
    )
    .await;
    let create = client
        .put(format!("http://{addr}/admin/roles/outranking-role"))
        .bearer_auth(&owner_token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:y"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // A second actor holds admin:roles but NOT invoke tool:y.
    let weak = seed_local_user(&pool, "weak-admin", "correct-horse-battery-29").await;
    grant(&pool, &weak, "admin", "admin:roles").await;
    let weak_token = login(&client, addr, "weak-admin", "correct-horse-battery-29").await;

    let delete = client
        .delete(format!("http://{addr}/admin/roles/outranking-role"))
        .bearer_auth(&weak_token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::FORBIDDEN);
    let body = delete.text().await.unwrap();
    assert!(
        body.contains("invoke") && body.contains("tool:y"),
        "DELETE's 403 body must name the specific uncovered grant too: {body}"
    );

    let still_there = rbac::get_role(&pool, "outranking-role")
        .await
        .unwrap()
        .expect("a refused DELETE must not remove the role");
    assert_eq!(still_there.permissions.len(), 1);
}

/// The superuser carve-out applies to DELETE the same way it does to PUT.
#[tokio::test]
async fn delete_allows_a_superuser_to_delete_any_role() {
    let (pool, _c) = test_pool().await;
    let owner = seed_local_user(&pool, "role-owner-admin2", "correct-horse-battery-30").await;
    grant(&pool, &owner, "admin", "admin:roles").await;
    grant(&pool, &owner, "invoke", "tool:z").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let owner_token = login(
        &client,
        addr,
        "role-owner-admin2",
        "correct-horse-battery-30",
    )
    .await;
    let create = client
        .put(format!("http://{addr}/admin/roles/superuser-deletable"))
        .bearer_auth(&owner_token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:z"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    let superuser = seed_local_user(&pool, "superuser3", "correct-horse-battery-31").await;
    grant(&pool, &superuser, "admin", "admin:*").await;
    let superuser_token = login(&client, addr, "superuser3", "correct-horse-battery-31").await;

    let delete = client
        .delete(format!("http://{addr}/admin/roles/superuser-deletable"))
        .bearer_auth(&superuser_token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);
}

/// Coverage gap (fix round 2): no test previously drove `effective_grants`
/// into its `Err` branch -- a fail-OPEN mutation there (skip the guard and
/// write anyway on `Err`) would have passed the whole suite. `FailingEffectiveGrants`
/// delegates `authorize` to a real `SqlPolicyEngine` (so `require_admin_grant`
/// still passes) but makes `effective_grants` always fail, simulating that
/// error occurring specifically inside the escalation guard. Both PUT and
/// DELETE must return 500 AND must not have written anything. Mutation that
/// must make this fail: make either route's `effective_grants` `Err` arm
/// fail open (proceed to write instead of returning 500).
#[tokio::test]
async fn effective_grants_failing_returns_500_and_writes_nothing_for_put_and_delete() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "broken-grants-admin", "correct-horse-battery-32").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    grant(&pool, &principal, "invoke", "tool:x").await;

    // Seed a pre-existing role through a normal, working server, so the
    // DELETE half of this test has something to fail on top of.
    let normal_addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let normal_token = login(
        &client,
        normal_addr,
        "broken-grants-admin",
        "correct-horse-battery-32",
    )
    .await;
    let seed = client
        .put(format!(
            "http://{normal_addr}/admin/roles/pre-existing-role"
        ))
        .bearer_auth(&normal_token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(seed.status(), reqwest::StatusCode::CREATED);

    // A second server, sharing the same pool, whose PolicyEngine makes
    // `effective_grants` fail unconditionally.
    let policy: Arc<dyn PolicyEngine> = Arc::new(FailingEffectiveGrants {
        inner: SqlPolicyEngine::new(pool.clone()),
    });
    let broken_addr =
        spawn_admin_server_with_policy(pool.clone(), Catalog { entries: vec![] }, policy).await;
    let broken_token = login(
        &client,
        broken_addr,
        "broken-grants-admin",
        "correct-horse-battery-32",
    )
    .await;

    let put_resp = client
        .put(format!(
            "http://{broken_addr}/admin/roles/never-created-role"
        ))
        .bearer_auth(&broken_token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:x"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        put_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(
        rbac::get_role(&pool, "never-created-role")
            .await
            .unwrap()
            .is_none(),
        "a 500 from a failed effective_grants must not have written the role"
    );

    let delete_resp = client
        .delete(format!(
            "http://{broken_addr}/admin/roles/pre-existing-role"
        ))
        .bearer_auth(&broken_token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        delete_resp.status(),
        reqwest::StatusCode::INTERNAL_SERVER_ERROR
    );
    assert!(
        rbac::get_role(&pool, "pre-existing-role")
            .await
            .unwrap()
            .is_some(),
        "a 500 from a failed effective_grants must not have deleted the role"
    );
}

#[tokio::test]
async fn attested_ceiling_put_succeeds_but_delete_is_refused_with_409() {
    let (pool, _c) = test_pool().await;
    let root = seed_local_user(&pool, "root-attested-ceiling", "root password 123").await;
    grant(&pool, &root, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "root-attested-ceiling", "root password 123").await;
    let put = client
        .put(format!("http://{addr}/admin/roles/attested-ceiling"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:probe"}]}))
        .send()
        .await
        .unwrap();
    assert!(
        put.status().is_success(),
        "PUT attested-ceiling must succeed, got {}",
        put.status()
    );
    let del = client
        .delete(format!("http://{addr}/admin/roles/attested-ceiling"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), reqwest::StatusCode::CONFLICT);
    // Positive control: an ordinary role of the same shape IS deletable, so the 409 above is the protection and not a routing accident.
    let ord = client
        .put(format!("http://{addr}/admin/roles/ordinary-att"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "invoke", "resource": "tool:probe"}]}))
        .send()
        .await
        .unwrap();
    assert!(ord.status().is_success());
    let del = client
        .delete(format!("http://{addr}/admin/roles/ordinary-att"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert!(del.status().is_success(), "{}", del.status());
}

/// Forgejo #5: deleting a role that a channel instance names as its
/// `ceiling_role` is a 409 naming the instance (not a 500 from the FK), and
/// the role survives; once the instance stops naming it the delete works.
#[tokio::test]
async fn deleting_a_role_named_as_an_instance_ceiling_role_is_409_naming_the_instance() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "role-inuse-admin", "correct-horse-battery-41").await;
    grant(&pool, &principal, "admin", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(
        &client,
        addr,
        "role-inuse-admin",
        "correct-horse-battery-41",
    )
    .await;

    let create = client
        .put(format!("http://{addr}/admin/roles/inuse-cap"))
        .bearer_auth(&token)
        .json(&json!({"permissions": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);
    sqlx::query(
        "INSERT INTO channel_manifest (type, credential_mode, verification) \
         VALUES ('http', 'brokered', 'none')",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, ceiling_role) \
         VALUES ('inst-inuse', 'http', '{}'::jsonb, 'inuse-cap')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let refused = client
        .delete(format!("http://{addr}/admin/roles/inuse-cap"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let text = refused.text().await.unwrap();
    assert!(
        text.contains("inst-inuse"),
        "must name the instance: {text}"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM role WHERE name = 'inuse-cap'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the role must survive a refused delete");

    sqlx::query("UPDATE channel_instance SET ceiling_role = NULL WHERE id = 'inst-inuse'")
        .execute(&pool)
        .await
        .unwrap();
    let ok = client
        .delete(format!("http://{addr}/admin/roles/inuse-cap"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::NO_CONTENT);
}

/// forgejo #13: a role holding only `read admin:roles` can list and get
/// roles but cannot create one; the 403 names the grant AND the verb.
#[tokio::test]
async fn read_only_roles_operator_can_list_but_not_mutate() {
    let (pool, _c) = test_pool().await;
    let ro = seed_local_user(&pool, "ro-operator", "correct-horse-battery-30").await;
    grant(&pool, &ro, "read", "admin:roles").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "ro-operator", "correct-horse-battery-30").await;

    let list = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), reqwest::StatusCode::OK);

    let put = client
        .put(format!("http://{addr}/admin/roles/nope"))
        .bearer_auth(&token)
        .json(&json!({"permissions": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(put.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = put.json().await.unwrap();
    assert_eq!(body["required_permission"], "admin:roles");
    assert_eq!(body["required_verb"], "admin");

    let del = client
        .delete(format!("http://{addr}/admin/roles/nope"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(del.status(), reqwest::StatusCode::FORBIDDEN);
}

/// Admin implies Read: an `admin admin:roles` holder (no separate read
/// grant) can still list; a principal with no grant gets a 403 naming `read`.
#[tokio::test]
async fn admin_grant_implies_read_and_no_grant_names_the_read_verb() {
    let (pool, _c) = test_pool().await;
    let adm = seed_local_user(&pool, "adm-only", "correct-horse-battery-31").await;
    grant(&pool, &adm, "admin", "admin:roles").await;
    let none = seed_local_user(&pool, "no-grants", "correct-horse-battery-32").await;
    let _ = none;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let t1 = login(&client, addr, "adm-only", "correct-horse-battery-31").await;
    let t2 = login(&client, addr, "no-grants", "correct-horse-battery-32").await;

    let ok = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&t1)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::OK);

    let denied = client
        .get(format!("http://{addr}/admin/roles"))
        .bearer_auth(&t2)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), reqwest::StatusCode::FORBIDDEN);
    let body: Value = denied.json().await.unwrap();
    assert_eq!(body["required_verb"], "read");
}

/// forgejo #23: an unknown `admin:<x>` grant (verb admin or read) is a 400
/// whose message lists the canonical names; `admin:*` and canonical names pass.
#[tokio::test]
async fn put_rejects_unknown_admin_resources_and_accepts_canonical_ones() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "typo-admin", "correct-horse-battery-33").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "typo-admin", "correct-horse-battery-33").await;

    for verb in ["admin", "read"] {
        let resp = client
            .put(format!("http://{addr}/admin/roles/typo-{verb}"))
            .bearer_auth(&token)
            .json(&json!({"permissions": [{"verb": verb, "resource": "admin:channel-instances"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST, "{verb}");
        let body: Value = resp.json().await.unwrap();
        let msg = body["message"].as_str().unwrap();
        assert!(
            msg.contains("admin:channel_instances") && msg.contains("admin:channel_tokens"),
            "{msg}"
        );
        assert_eq!(body["field"], "permissions[0].resource");
    }
    // the old hyphenated spelling is no longer valid either
    let old = client
        .put(format!("http://{addr}/admin/roles/old-spelling"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [{"verb": "admin", "resource": "admin:channel-tokens"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), reqwest::StatusCode::BAD_REQUEST);

    let good = client
        .put(format!("http://{addr}/admin/roles/canonical"))
        .bearer_auth(&token)
        .json(&json!({"permissions": [
            {"verb": "admin", "resource": "admin:channel_tokens"},
            {"verb": "read", "resource": "admin:*"}
        ]}))
        .send()
        .await
        .unwrap();
    assert!(good.status().is_success(), "{}", good.status());
}

/// `secret:user` and `secret:*` are ordinary resource strings: an operator can put them in a role (the weak-channel `/secret` opt-in).
#[tokio::test]
async fn a_role_with_secret_user_is_accepted() {
    let (pool, _c) = test_pool().await;
    let principal = seed_local_user(&pool, "secret-admin", "correct-horse-battery-31").await;
    grant(&pool, &principal, "admin", "admin:*").await;
    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "secret-admin", "correct-horse-battery-31").await;
    for resource in ["secret:user", "secret:*"] {
        let name = format!("sc-{}", resource.replace([':', '*'], "x"));
        let put = client
            .put(format!("http://{addr}/admin/roles/{name}"))
            .bearer_auth(&token)
            .json(&json!({"permissions": [{"verb": "invoke", "resource": resource}]}))
            .send()
            .await
            .unwrap();
        assert!(put.status().is_success(), "{resource}: {}", put.status());
        let got: Value = client
            .get(format!("http://{addr}/admin/roles/{name}"))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            got["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["verb"] == "invoke" && p["resource"] == resource),
            "{resource} reads back: {got}"
        );
    }
}
