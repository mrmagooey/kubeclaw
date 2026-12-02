//! S3-T4: `SqlPolicyEngine::authorize` denies EVERY decision for a
//! disabled principal, regardless of what grants they hold -- the
//! chokepoint every tool invocation, capability, hook, admin route
//! (`require_admin_grant`), and channel-access check funnels through
//! (crates/policy/src/sql.rs's `authorize`). This is deliberately NOT
//! implemented by zeroing `effective_grants` (see that function's own doc
//! comment): this file proves `authorize` alone denies, `effective_grants`
//! keeps reporting the real grant (needed by the admin surface's
//! escalation guards, exercised in `crates/coordinator/tests/
//! admin_user_disable.rs`).

use kubeclaw_policy::{AuthzRequest, Decision, PolicyEngine, ResourceRef, SqlPolicyEngine, Verb};
use kubeclaw_store::PrincipalId;
use sqlx::PgPool;
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_user(pool: &PgPool, username: &str) -> PrincipalId {
    let id = Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(id)
        .bind(username)
        .execute(pool)
        .await
        .expect("insert user");
    PrincipalId(id)
}

async fn grant_role(pool: &PgPool, subject_id: &str, verb: &str, resource: &str) {
    let role_id = Uuid::new_v4();
    sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
        .bind(role_id)
        .bind(format!("test-role-{role_id}"))
        .execute(pool)
        .await
        .expect("insert role");
    sqlx::query("INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, $2, $3)")
        .bind(role_id)
        .bind(verb)
        .bind(resource)
        .execute(pool)
        .await
        .expect("insert role_permission");
    sqlx::query(
        "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, 'user', $2)",
    )
    .bind(role_id)
    .bind(subject_id)
    .execute(pool)
    .await
    .expect("insert role_binding");
}

async fn set_status(pool: &PgPool, id: Uuid, status: &str) {
    sqlx::query(r#"UPDATE "user" SET status = $2 WHERE id = $1"#)
        .bind(id)
        .bind(status)
        .execute(pool)
        .await
        .expect("update status");
}

/// The property under test, with a positive control on BOTH sides: a
/// principal holding a real grant is allowed while active, denied the
/// instant `"user".status` flips to `'disabled'` -- with no change to
/// their `role_binding` rows at all -- and allowed again once re-enabled.
/// Mutation that must make this fail: delete the `active != Some(true)`
/// early-return from `SqlPolicyEngine::authorize`.
#[tokio::test]
async fn authorize_denies_a_disabled_principal_and_allows_again_once_reenabled() {
    let (pool, _container) = test_pool().await;
    let alice = insert_user(&pool, "alice-disable-authz").await;
    grant_role(&pool, &alice.0.to_string(), "invoke", "tool:echo").await;

    let engine = SqlPolicyEngine::new(pool.clone());
    let req = AuthzRequest {
        principal: alice,
        verb: Verb::Invoke,
        resource: ResourceRef("tool:echo".to_string()),
        channel: None,
        via: None,
        rationale: None,
        agent_run: None,
    };

    // Positive control: active and granted, allowed.
    let before = engine.authorize(&req).await.expect("authorize");
    assert_eq!(before, Decision::Allow, "must be allowed while active");

    set_status(&pool, alice.0, "disabled").await;
    let while_disabled = engine.authorize(&req).await.expect("authorize");
    match while_disabled {
        Decision::Deny { reason } => assert!(
            !reason.is_empty(),
            "a deny must always carry a human-readable reason"
        ),
        Decision::Allow => panic!("a disabled principal must never be allowed, grant or not"),
    }

    // `effective_grants` itself is untouched by disable -- the admin
    // surface's escalation guards depend on this (see this file's own doc
    // comment and `admin_user_disable.rs`'s enable-route dominance test).
    let grants = engine
        .effective_grants(alice)
        .await
        .expect("effective_grants");
    assert!(
        grants.0.iter().any(|g| g.resource.0 == "tool:echo"),
        "effective_grants must keep reporting the disabled principal's real grants: {grants:?}"
    );

    set_status(&pool, alice.0, "active").await;
    let after = engine.authorize(&req).await.expect("authorize");
    assert_eq!(
        after,
        Decision::Allow,
        "re-enabling must restore the exact same decision, with no role_binding change"
    );
}

/// An unknown principal id (no `"user"` row at all) must also be denied by
/// the same early check, not fall through to a grant lookup that happens
/// to return empty. Positive control is the test above (a real, active
/// user is allowed); this proves the deny path covers "does not exist",
/// not just "exists and disabled".
#[tokio::test]
async fn authorize_denies_a_principal_with_no_user_row_at_all() {
    let (pool, _container) = test_pool().await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let ghost = PrincipalId(Uuid::new_v4());
    let decision = engine
        .authorize(&AuthzRequest {
            principal: ghost,
            verb: Verb::Invoke,
            resource: ResourceRef("tool:echo".to_string()),
            channel: None,
            via: None,
            rationale: None,
            agent_run: None,
        })
        .await
        .expect("authorize");
    match decision {
        Decision::Deny { .. } => {}
        Decision::Allow => panic!("a principal with no user row must never be allowed"),
    }
}

/// docs/specs/2026-12-02-v2-governance-docs-tests.md 2: the deny row written for a disabled (e.g. erased) principal carries no rationale, so a
/// straggler tool call cannot add model free text for it. Positive control: the same request from an active principal without a grant keeps
/// its rationale on its deny row.
#[tokio::test]
async fn the_disabled_principal_deny_row_carries_no_rationale() {
    let (pool, _container) = test_pool().await;
    let gone = insert_user(&pool, "gone-rationale").await;
    let live = insert_user(&pool, "live-rationale").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let req = |principal: PrincipalId| AuthzRequest {
        principal,
        verb: Verb::Invoke,
        resource: ResourceRef("tool:echo".to_string()),
        channel: None,
        via: None,
        rationale: Some("the user asked about their diagnosis".to_string()),
        agent_run: None,
    };

    set_status(&pool, gone.0, "disabled").await;
    assert!(matches!(
        engine.authorize(&req(gone)).await.unwrap(),
        Decision::Deny { .. }
    ));
    let (verdict, rationale): (String, Option<String>) =
        sqlx::query_as("SELECT verdict, rationale FROM authz_audit WHERE principal = $1")
            .bind(gone.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((verdict.as_str(), rationale), ("deny", None));

    assert!(matches!(
        engine.authorize(&req(live)).await.unwrap(),
        Decision::Deny { .. }
    ));
    let kept: Option<String> =
        sqlx::query_scalar("SELECT rationale FROM authz_audit WHERE principal = $1")
            .bind(live.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        kept.as_deref(),
        Some("the user asked about their diagnosis")
    );
}
