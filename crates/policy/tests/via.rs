//! D13: `AuthzRequest.via` is recorded on every `authz_audit` row.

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

async fn via_of_latest_row(pool: &PgPool, principal: PrincipalId) -> Option<String> {
    sqlx::query_scalar("SELECT via FROM authz_audit WHERE principal = $1 ORDER BY id DESC LIMIT 1")
        .bind(principal.0)
        .fetch_one(pool)
        .await
        .expect("an audit row exists")
}

fn req(principal: PrincipalId, resource: &str, via: Option<&str>) -> AuthzRequest {
    AuthzRequest {
        principal,
        verb: Verb::Invoke,
        resource: ResourceRef(resource.to_string()),
        channel: None,
        via: via.map(str::to_string),
        rationale: None,
        agent_run: None,
    }
}

/// D13: `via` lands on the audit row for allow AND deny (and for the
/// disabled-principal early deny); an absent `via` stays NULL.
/// Mutation 12 that must make this fail: leave `via` out of `write_audit`'s INSERT.
#[tokio::test]
async fn authorize_records_via_on_allow_deny_and_disabled_and_null_when_absent() {
    let (pool, _c) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    grant_role(&pool, &alice.0.to_string(), "invoke", "llm:messages").await;
    let engine = SqlPolicyEngine::new(pool.clone());

    assert_eq!(
        engine
            .authorize(&req(alice, "llm:messages", Some("capability:rag")))
            .await
            .unwrap(),
        Decision::Allow
    );
    assert_eq!(
        via_of_latest_row(&pool, alice).await.as_deref(),
        Some("capability:rag")
    );

    assert!(matches!(
        engine
            .authorize(&req(alice, "capability:other", Some("tool:t")))
            .await
            .unwrap(),
        Decision::Deny { .. }
    ));
    assert_eq!(
        via_of_latest_row(&pool, alice).await.as_deref(),
        Some("tool:t")
    );

    // Positive control: a pre-existing caller (no via) writes NULL.
    engine
        .authorize(&req(alice, "llm:messages", None))
        .await
        .unwrap();
    assert_eq!(via_of_latest_row(&pool, alice).await, None);

    // The disabled-principal early deny carries it too.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(alice.0)
        .execute(&pool)
        .await
        .unwrap();
    assert!(matches!(
        engine
            .authorize(&req(alice, "llm:messages", Some("capability:rag")))
            .await
            .unwrap(),
        Decision::Deny { .. }
    ));
    assert_eq!(
        via_of_latest_row(&pool, alice).await.as_deref(),
        Some("capability:rag")
    );
}

/// Subagents Q20: `agent_run` is lineage only. The same request with and without it gets the same decision, and the
/// audit row carries the run id (NULL when absent), on allow and on deny.
#[tokio::test]
async fn agent_run_is_recorded_and_never_decides() {
    let (pool, _c) = test_pool().await;
    let alice = insert_user(&pool, "alice").await;
    grant_role(&pool, &alice.0.to_string(), "invoke", "llm:messages").await;
    let engine = SqlPolicyEngine::new(pool.clone());
    let run = uuid::Uuid::new_v4();
    let latest = |pool: PgPool| async move {
        sqlx::query_scalar::<_, Option<uuid::Uuid>>("SELECT agent_run_id FROM authz_audit WHERE principal = $1 ORDER BY id DESC LIMIT 1")
            .bind(alice.0)
            .fetch_one(&pool)
            .await
            .unwrap()
    };
    for resource in ["llm:messages", "capability:other"] {
        let plain = engine.authorize(&req(alice, resource, None)).await.unwrap();
        assert_eq!(latest(pool.clone()).await, None);
        let mut with = req(alice, resource, None);
        with.agent_run = Some(run);
        let tagged = engine.authorize(&with).await.unwrap();
        assert_eq!(plain, tagged, "{resource}: agent_run must not change the decision");
        assert_eq!(latest(pool.clone()).await, Some(run), "{resource}");
    }
    // The disabled-principal early deny records it too.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#).bind(alice.0).execute(&pool).await.unwrap();
    let mut with = req(alice, "llm:messages", None);
    with.agent_run = Some(run);
    assert!(matches!(engine.authorize(&with).await.unwrap(), Decision::Deny { .. }));
    assert_eq!(latest(pool.clone()).await, Some(run));
}
