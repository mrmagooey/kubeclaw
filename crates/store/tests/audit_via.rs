use kubeclaw_store::audit::{list_authz_audit, write_gateway_refusal};
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

#[tokio::test]
async fn a_gateway_refusal_is_a_deny_row_with_via_and_is_listable() {
    let (pool, _c) = test_pool().await;
    let id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    write_gateway_refusal(&pool, id, "capability:rag", "llm:messages", "not_declared", None)
        .await
        .unwrap();
    let rows = list_authz_audit(
        &pool,
        Some(id),
        Some("deny"),
        Some("llm:messages"),
        None,
        None,
        None,
        10,
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].via.as_deref(), Some("capability:rag"));
    assert_eq!(rows[0].verdict, "deny");
    assert_eq!(rows[0].verb, "invoke");
    assert!(rows[0].reason.contains("not_declared"));
    // Positive control: a plain pre-existing-style row lists with via = None.
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES ($1, 'invoke', 'tool:x', 'allow', 'r')")
        .bind(id).execute(&pool).await.unwrap();
    let plain = list_authz_audit(&pool, Some(id), Some("allow"), None, None, None, None, 10)
        .await
        .unwrap();
    assert_eq!(plain[0].via, None);
}
