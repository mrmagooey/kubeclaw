//! Proves `PolicyEngine::effective_grants` (Task 4, A9/A10/A11) includes
//! grants a principal holds only via group membership -- `dominates`
//! itself is a pure function tested directly in
//! `crates/policy/src/permission.rs`'s `dominates_tests`; this is the one
//! piece that needs a real Postgres, since group membership is loaded
//! through `role_binding`/`group_member` rows.

use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use uuid::Uuid;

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

/// Positive control (a direct user grant) plus the property under test (a
/// group-derived one). Mutation that must make this fail: drop the
/// `OR (rb.subject_kind = 'group' AND ...)` arm from
/// `load_user_and_group_grants`'s SQL.
#[tokio::test]
async fn effective_grants_includes_both_direct_and_group_derived_grants() {
    let (pool, _container) = test_pool().await;

    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('grp-user', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let group_id: Uuid =
        sqlx::query_scalar(r#"INSERT INTO "group" (name) VALUES ('grp-1') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO group_member (group_id, user_id) VALUES ($1, $2)")
        .bind(group_id)
        .bind(user_id)
        .execute(&pool)
        .await
        .unwrap();

    let direct_role: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('direct-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:direct')")
        .bind(direct_role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(direct_role)
    .bind(user_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let group_role: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('group-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', 'tool:via-group')")
        .bind(group_role)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'group', $2)",
    )
    .bind(group_role)
    .bind(group_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let engine = SqlPolicyEngine::new(pool.clone());
    let grants = engine.effective_grants(PrincipalId(user_id)).await.unwrap();
    let resources: Vec<&str> = grants.0.iter().map(|g| g.resource.0.as_str()).collect();
    assert!(
        resources.contains(&"tool:direct"),
        "direct grant missing: {resources:?}"
    );
    assert!(
        resources.contains(&"tool:via-group"),
        "group-derived grant missing: {resources:?}"
    );

    // effective_grants is a read, not a decision: it must write no audit
    // row (only authorize() does). Mutation that must make this fail:
    // call self.write_audit(...) from effective_grants.
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        audit_count, 0,
        "effective_grants must not write an audit row"
    );
}

/// A11's carve-out is scoped to `dominates` only (the administration
/// guards), never to `authorize()`/the turn path: holding the literal
/// `SUPERUSER` grant `(Admin, "admin:*")` must still deny an ordinary
/// `invoke` request through the real `SqlPolicyEngine::authorize` call.
/// Mutation that must make this fail: have `authorize()` special-case the
/// `SUPERUSER` grant the way `dominates` does (e.g. short-circuit to
/// `Decision::Allow` whenever the principal holds it).
#[tokio::test]
async fn authorize_does_not_honour_the_superuser_carve_out() {
    let (pool, _container) = test_pool().await;

    let user_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('superuser-only', 'active') RETURNING id"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();

    let role_id: Uuid =
        sqlx::query_scalar("INSERT INTO role (name) VALUES ('superuser-role') RETURNING id")
            .fetch_one(&pool)
            .await
            .unwrap();
    sqlx::query(
        "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'admin', 'admin:*')",
    )
    .bind(role_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(user_id.to_string())
    .execute(&pool)
    .await
    .unwrap();

    let engine = SqlPolicyEngine::new(pool.clone());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: PrincipalId(user_id),
            verb: Verb::Invoke,
            resource: ResourceRef("tool:x".to_string()),
            channel: None,
            via: None,
        })
        .await
        .expect("authorize");
    match decision {
        Decision::Deny { .. } => {}
        Decision::Allow => panic!("admin:* must not grant invoke through the ordinary turn path"),
    }
}
