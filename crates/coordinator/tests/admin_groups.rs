//! Integration tests for the group admin routes (S3-T2,
//! docs/PROJECT-STATE.md A22 "local group membership management").
//!
//! Fixture helpers are copied from `tests/admin_quota.rs`'s own stated
//! convention -- each file under `tests/` compiles as its own crate, so
//! there is no shared `tests/support` module to import a common set of
//! helpers from.

use kubeclaw_broker::{Catalog, KeyRing};
use kubeclaw_coordinator::{admin_router, AdminState, ConnectionRegistry, LocalAuthenticator};
use kubeclaw_policy::{PolicyEngine, SqlPolicyEngine};
use kubeclaw_store::identity;
use kubeclaw_store::{PrincipalId, ANONYMOUS_PRINCIPAL};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::sync::Arc;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

// -- fixture helpers, copied from admin_quota.rs's own stated convention --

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

/// Creates a role named `role_name` carrying exactly `(verb, resource)`, and
/// binds it directly to the group named `group_name` (creating the group
/// row too, via the same upsert `rbac::create_binding`'s own group arm
/// uses) -- a fixture-level shortcut around the full HTTP round trip
/// (`role put` + `binding create`), since these tests are about the group
/// membership routes, not role/binding administration.
async fn seed_role_bound_to_group(
    pool: &PgPool,
    role_name: &str,
    verb: &str,
    resource: &str,
    group_name: &str,
) -> Uuid {
    let role_id: Uuid = sqlx::query_scalar("INSERT INTO role (name) VALUES ($1) RETURNING id")
        .bind(role_name)
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .unwrap();
    let group_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "group" (name) VALUES ($1) ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name RETURNING id"#,
    )
    .bind(group_name)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(role_id)
    .bind(group_id.to_string())
    .execute(pool)
    .await
    .unwrap();
    group_id
}

async fn spawn_admin_server(pool: PgPool, catalog: Catalog) -> std::net::SocketAddr {
    let state = Arc::new(AdminState::new(
        Arc::new(LocalAuthenticator::new(pool.clone())),
        Arc::new(SqlPolicyEngine::new(pool.clone())),
        pool,
        Arc::new(catalog),
        Arc::new(ConnectionRegistry::new()),
        KeyRing::generate("k1"),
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

/// Create/list/delete round trip, positive control throughout: every step
/// that should succeed is asserted to actually succeed, not just that the
/// failing steps fail.
#[tokio::test]
async fn group_create_list_delete_round_trips_through_the_route() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-1", "correct-horse-battery-1").await;
    grant(&pool, &admin, "admin", "admin:groups").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-1", "correct-horse-battery-1").await;

    let create = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .json(&json!({"name": "engineers"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create.status(), reqwest::StatusCode::CREATED);

    // Creating again is a 409 -- never a silent overwrite.
    let create_again = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .json(&json!({"name": "engineers"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create_again.status(), reqwest::StatusCode::CONFLICT);

    let list = client
        .get(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(list.status(), reqwest::StatusCode::OK);
    let groups: Value = list.json().await.unwrap();
    let groups = groups.as_array().unwrap();
    assert_eq!(groups.len(), 1, "expected exactly one group: {groups:?}");
    assert_eq!(groups[0]["name"], "engineers");
    assert_eq!(groups[0]["local_members"], 0);
    assert_eq!(groups[0]["idp_members"], 0);

    let delete = client
        .delete(format!("http://{addr}/admin/groups/engineers"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status(), reqwest::StatusCode::NO_CONTENT);

    let list2 = client
        .get(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let groups2: Value = list2.json().await.unwrap();
    assert_eq!(groups2.as_array().unwrap().len(), 0);

    // Deleting again is a 404: nothing left to delete.
    let delete_again = client
        .delete(format!("http://{addr}/admin/groups/engineers"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_again.status(), reqwest::StatusCode::NOT_FOUND);
}

/// An invalid group name (uppercase, matching the username charset's own
/// rejection) is a 400. Positive control: a well-formed name succeeds.
#[tokio::test]
async fn group_create_validates_the_name_charset() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-2", "correct-horse-battery-2").await;
    grant(&pool, &admin, "admin", "admin:groups").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-2", "correct-horse-battery-2").await;

    let bad = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .json(&json!({"name": "Engineers"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), reqwest::StatusCode::BAD_REQUEST);

    let ok = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&token)
        .json(&json!({"name": "engineers-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), reqwest::StatusCode::CREATED);
}

/// A group still bound to a role cannot be deleted (409, naming the role);
/// unbinding first (positive control) lets the delete through.
#[tokio::test]
async fn deleting_a_bound_group_is_refused_until_it_is_unbound() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-3", "correct-horse-battery-3").await;
    grant(&pool, &admin, "admin", "admin:groups").await;
    let role_id =
        seed_role_bound_to_group(&pool, "bound-role", "invoke", "tool:x", "bound-group").await;
    let _ = role_id;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-3", "correct-horse-battery-3").await;

    let refused = client
        .delete(format!("http://{addr}/admin/groups/bound-group"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("bound-role"),
        "409 body must name the blocking role: {body}"
    );

    // Unbind, then the delete succeeds (positive control).
    sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'group'")
        .execute(&pool)
        .await
        .unwrap();
    let allowed = client
        .delete(format!("http://{addr}/admin/groups/bound-group"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);
}

/// Add/remove round trip, plus idempotency: adding an already-local-member
/// user again is a 200 (no new row), not a second 201.
#[tokio::test]
async fn group_member_add_remove_round_trips_and_add_is_idempotent() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-4", "correct-horse-battery-4").await;
    grant(&pool, &admin, "admin", "admin:groups").await;
    // A brand-new, unbound group needs no dominance: nothing to dominate.
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('unbound-group')"#)
        .execute(&pool)
        .await
        .unwrap();
    seed_local_user(&pool, "member-1", "correct-horse-battery-5").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-4", "correct-horse-battery-4").await;

    let add = client
        .put(format!(
            "http://{addr}/admin/groups/unbound-group/members/member-1"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(add.status(), reqwest::StatusCode::CREATED);

    let members = client
        .get(format!("http://{addr}/admin/groups/unbound-group/members"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let members: Value = members.json().await.unwrap();
    let members = members.as_array().unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0]["username"], "member-1");
    assert_eq!(members[0]["source"], "local");

    // Adding again is idempotent: 200, still exactly one row.
    let add_again = client
        .put(format!(
            "http://{addr}/admin/groups/unbound-group/members/member-1"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(add_again.status(), reqwest::StatusCode::OK);
    let members2: Value = client
        .get(format!("http://{addr}/admin/groups/unbound-group/members"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        members2.as_array().unwrap().len(),
        1,
        "a repeat add must not create a second row"
    );

    let remove = client
        .delete(format!(
            "http://{addr}/admin/groups/unbound-group/members/member-1"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(remove.status(), reqwest::StatusCode::NO_CONTENT);

    let members3: Value = client
        .get(format!("http://{addr}/admin/groups/unbound-group/members"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(members3.as_array().unwrap().len(), 0);

    // Removing again is a 404: nothing left to remove.
    let remove_again = client
        .delete(format!(
            "http://{addr}/admin/groups/unbound-group/members/member-1"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(remove_again.status(), reqwest::StatusCode::NOT_FOUND);
}

/// The escalation guard, the security-critical property under test: an
/// admin holding only `admin:groups` (no other grant) cannot add a user to
/// a group bound to a role granting `invoke tool:*` (403); the same admin,
/// once ALSO granted `invoke tool:*` (making them dominate the role),
/// succeeds (positive control) -- adding to a group bound to a role the
/// actor dominates.
#[tokio::test]
async fn adding_a_member_requires_dominating_every_role_bound_to_the_group() {
    let (pool, _c) = test_pool().await;
    let narrow = seed_local_user(&pool, "narrow-admin", "correct-horse-battery-6").await;
    grant(&pool, &narrow, "admin", "admin:groups").await;
    seed_role_bound_to_group(&pool, "wide-role", "invoke", "tool:*", "privileged-group").await;
    seed_local_user(&pool, "escalation-target", "correct-horse-battery-7").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "narrow-admin", "correct-horse-battery-6").await;

    let refused = client
        .put(format!(
            "http://{addr}/admin/groups/privileged-group/members/escalation-target"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "an admin:groups-only actor must not be able to add a member to a group bound to a role \
         granting invoke tool:*"
    );

    // Positive control: once the actor also dominates the bound role, the
    // same add succeeds.
    grant(&pool, &narrow, "invoke", "tool:*").await;
    let allowed = client
        .put(format!(
            "http://{addr}/admin/groups/privileged-group/members/escalation-target"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        allowed.status(),
        reqwest::StatusCode::CREATED,
        "an actor who dominates the bound role must be able to add a member"
    );
}

/// The escalation guard, symmetric on the DELETE side too (controller
/// ruling correcting this task's original brief -- see `identity::
/// remove_member`'s doc comment): an admin holding only `admin:groups`
/// cannot remove a member from a group bound to a role granting `invoke
/// tool:*` (403); the same admin, once ALSO granted `invoke tool:*`
/// (dominating the bound role), succeeds (positive control).
#[tokio::test]
async fn removing_a_member_requires_dominating_every_role_bound_to_the_group() {
    let (pool, _c) = test_pool().await;
    let narrow = seed_local_user(&pool, "narrow-remover", "correct-horse-battery-8").await;
    grant(&pool, &narrow, "admin", "admin:groups").await;
    seed_role_bound_to_group(&pool, "wide-role-2", "invoke", "tool:*", "priv-group-2").await;
    seed_local_user(&pool, "member-to-remove", "correct-horse-battery-9").await;
    let group_id: Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = 'priv-group-2'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    let user_id: Uuid =
        sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'member-to-remove'"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, 'local')")
        .bind(group_id)
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "narrow-remover", "correct-horse-battery-8").await;

    let refused = client
        .delete(format!(
            "http://{addr}/admin/groups/priv-group-2/members/member-to-remove"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        reqwest::StatusCode::FORBIDDEN,
        "an admin:groups-only actor must not be able to remove a member from a group bound to a \
         role granting invoke tool:*"
    );

    // Positive control: once the actor also dominates the bound role, the
    // same remove succeeds.
    grant(&pool, &narrow, "invoke", "tool:*").await;
    let removed = client
        .delete(format!(
            "http://{addr}/admin/groups/priv-group-2/members/member-to-remove"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        removed.status(),
        reqwest::StatusCode::NO_CONTENT,
        "an actor who dominates the bound role must be able to remove a member"
    );
}

/// An IdP-sourced membership cannot be removed through this route (409,
/// naming the issuer); a local membership, otherwise identical, can
/// (positive control). Also: an OIDC sync afterwards must not delete the
/// surviving local membership -- `reconcile_groups` only ever deletes rows
/// bearing its own issuer's source.
#[tokio::test]
async fn removing_an_idp_sourced_membership_is_refused_and_sync_never_touches_a_local_row() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-5", "correct-horse-battery-10").await;
    grant(&pool, &admin, "admin", "admin:groups").await;
    let local_user = seed_local_user(&pool, "local-member", "correct-horse-battery-11").await;
    let idp_user = seed_local_user(&pool, "idp-member", "correct-horse-battery-12").await;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('mixed-group')"#)
        .execute(&pool)
        .await
        .unwrap();
    let group_id: Uuid = sqlx::query_scalar(r#"SELECT id FROM "group" WHERE name = 'mixed-group'"#)
        .fetch_one(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, 'local')")
        .bind(group_id)
        .bind(local_user.0)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, 'oidc:okta')",
    )
    .bind(group_id)
    .bind(idp_user.0)
    .execute(&pool)
    .await
    .unwrap();

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-5", "correct-horse-battery-10").await;

    let refused = client
        .delete(format!(
            "http://{addr}/admin/groups/mixed-group/members/idp-member"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), reqwest::StatusCode::CONFLICT);
    let body = refused.text().await.unwrap();
    assert!(
        body.contains("oidc:okta"),
        "409 body must name the managing issuer: {body}"
    );

    // Positive control: the local membership, otherwise identical, can be
    // removed through the same route.
    let allowed = client
        .delete(format!(
            "http://{addr}/admin/groups/mixed-group/members/local-member"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), reqwest::StatusCode::NO_CONTENT);

    // Re-seed the local membership the route above just removed, so both
    // rows exist again before the sync runs.
    sqlx::query("INSERT INTO group_member (group_id, user_id, source) VALUES ($1, $2, 'local')")
        .bind(group_id)
        .bind(local_user.0)
        .execute(&pool)
        .await
        .unwrap();

    // A sync from the SAME issuer, claiming NO groups at all for this user,
    // must still leave the local-member's row untouched -- reconcile only
    // ever deletes rows bearing its own issuer's source.
    identity::reconcile_groups(&pool, local_user, "okta", &[])
        .await
        .expect("reconcile_groups");

    let still_there: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM group_member WHERE group_id = $1 AND user_id = $2 AND source = 'local')",
    )
    .bind(group_id)
    .bind(local_user.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        still_there,
        "an OIDC sync must never delete a 'local' group_member row"
    );
}

/// `authorize()` effect (the whole point of group administration): before
/// adding, the user has no grant for the role bound to the group; after
/// `add_member`, `effective_grants` includes it; after `remove_member`, it
/// is gone again. Exercises `kubeclaw_policy::SqlPolicyEngine` directly
/// (the same engine the admin routes use), not just the HTTP status code,
/// so this is a genuine end-to-end proof that group membership actually
/// participates in authorization -- not just that the row exists.
#[tokio::test]
async fn group_membership_changes_the_members_effective_grants() {
    let (pool, _c) = test_pool().await;
    seed_role_bound_to_group(&pool, "grant-role", "invoke", "tool:special", "grant-group").await;
    let member = seed_local_user(&pool, "grant-target", "correct-horse-battery-13").await;

    let policy = SqlPolicyEngine::new(pool.clone());

    let before = policy.effective_grants(member).await.unwrap();
    assert!(
        !before.0.iter().any(|g| g.resource.0 == "tool:special"),
        "before joining the group, the user must not hold the group's role's grant"
    );

    identity::add_member(&pool, "grant-group", "grant-target", |_| Ok(()))
        .await
        .expect("add_member");
    let after_add = policy.effective_grants(member).await.unwrap();
    assert!(
        after_add.0.iter().any(|g| g.resource.0 == "tool:special"),
        "after joining the group, effective_grants must include the bound role's grant"
    );

    identity::remove_member(&pool, "grant-group", "grant-target", |_| Ok(()))
        .await
        .expect("remove_member");
    let after_remove = policy.effective_grants(member).await.unwrap();
    assert!(
        !after_remove
            .0
            .iter()
            .any(|g| g.resource.0 == "tool:special"),
        "after leaving the group, effective_grants must no longer include the bound role's grant"
    );
}

/// Every group route requires `admin:groups`, not a different admin kind:
/// an admin holding only `admin:users` is refused (403) on create, list,
/// delete, members, add-member and remove-member; the same admin, once
/// granted `admin:groups` (positive control), succeeds on all six.
#[tokio::test]
async fn each_group_route_requires_admin_groups_not_a_different_kind() {
    let (pool, _c) = test_pool().await;
    let wrong = seed_local_user(&pool, "group-wrong-kind", "correct-horse-battery-14").await;
    grant(&pool, &wrong, "admin", "admin:users").await;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('gate-group')"#)
        .execute(&pool)
        .await
        .unwrap();
    seed_local_user(&pool, "gate-target", "correct-horse-battery-15").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let wrong_token = login(
        &client,
        addr,
        "group-wrong-kind",
        "correct-horse-battery-14",
    )
    .await;

    let create_refused = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&wrong_token)
        .json(&json!({"name": "gated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let list_refused = client
        .get(format!("http://{addr}/admin/groups"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let members_refused = client
        .get(format!("http://{addr}/admin/groups/gate-group/members"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(members_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let add_refused = client
        .put(format!(
            "http://{addr}/admin/groups/gate-group/members/gate-target"
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(add_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let remove_refused = client
        .delete(format!(
            "http://{addr}/admin/groups/gate-group/members/gate-target"
        ))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(remove_refused.status(), reqwest::StatusCode::FORBIDDEN);

    let delete_refused = client
        .delete(format!("http://{addr}/admin/groups/gate-group"))
        .bearer_auth(&wrong_token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_refused.status(), reqwest::StatusCode::FORBIDDEN);

    // Positive control: grant admin:groups and every verb now succeeds.
    grant(&pool, &wrong, "admin", "admin:groups").await;
    let right_token = login(
        &client,
        addr,
        "group-wrong-kind",
        "correct-horse-battery-14",
    )
    .await;

    let create_allowed = client
        .post(format!("http://{addr}/admin/groups"))
        .bearer_auth(&right_token)
        .json(&json!({"name": "gated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(create_allowed.status(), reqwest::StatusCode::CREATED);

    let list_allowed = client
        .get(format!("http://{addr}/admin/groups"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(list_allowed.status(), reqwest::StatusCode::OK);

    let members_allowed = client
        .get(format!("http://{addr}/admin/groups/gate-group/members"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(members_allowed.status(), reqwest::StatusCode::OK);

    let add_allowed = client
        .put(format!(
            "http://{addr}/admin/groups/gate-group/members/gate-target"
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(add_allowed.status(), reqwest::StatusCode::CREATED);

    let remove_allowed = client
        .delete(format!(
            "http://{addr}/admin/groups/gate-group/members/gate-target"
        ))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(remove_allowed.status(), reqwest::StatusCode::NO_CONTENT);

    let delete_allowed = client
        .delete(format!("http://{addr}/admin/groups/gate-group"))
        .bearer_auth(&right_token)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_allowed.status(), reqwest::StatusCode::NO_CONTENT);
}

/// Unknown group/user 404s for the two member routes; positive controls
/// (a known pair) succeed. Also confirms the anonymous principal is not
/// special-cased here (unlike quota) -- it is just an ordinary username
/// this route can look up, though nothing in these tests requires binding
/// anything to it.
#[tokio::test]
async fn group_member_routes_404_on_an_unknown_group_or_user() {
    let (pool, _c) = test_pool().await;
    let admin = seed_local_user(&pool, "group-admin-6", "correct-horse-battery-16").await;
    grant(&pool, &admin, "admin", "admin:groups").await;
    sqlx::query(r#"INSERT INTO "group" (name) VALUES ('known-group')"#)
        .execute(&pool)
        .await
        .unwrap();
    seed_local_user(&pool, "known-user", "correct-horse-battery-17").await;

    let addr = spawn_admin_server(pool.clone(), Catalog { entries: vec![] }).await;
    let client = reqwest::Client::new();
    let token = login(&client, addr, "group-admin-6", "correct-horse-battery-16").await;

    let unknown_group = client
        .put(format!(
            "http://{addr}/admin/groups/no-such-group/members/known-user"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_group.status(), reqwest::StatusCode::NOT_FOUND);

    let unknown_user = client
        .put(format!(
            "http://{addr}/admin/groups/known-group/members/no-such-user"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_user.status(), reqwest::StatusCode::NOT_FOUND);

    let unknown_group_members = client
        .get(format!("http://{addr}/admin/groups/no-such-group/members"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unknown_group_members.status(),
        reqwest::StatusCode::NOT_FOUND
    );

    // Positive control: a known group and user succeeds.
    let known = client
        .put(format!(
            "http://{addr}/admin/groups/known-group/members/known-user"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(known.status(), reqwest::StatusCode::CREATED);

    // ANONYMOUS_PRINCIPAL exists as a real row (0010_anonymous_principal.sql)
    // -- confirm this route treats it as an ordinary user id, not a special
    // case, by resolving its username and using the same route.
    let anon_username: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(ANONYMOUS_PRINCIPAL)
        .fetch_one(&pool)
        .await
        .unwrap();
    let anon_add = client
        .put(format!(
            "http://{addr}/admin/groups/known-group/members/{anon_username}"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(anon_add.status(), reqwest::StatusCode::CREATED);
}
