use kubeclaw_store::audit::{list_authz_audit, write_gateway_refusal};
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let c = Postgres::default().start().await.expect("postgres");
    let port = c.get_host_port_ipv4(5432).await.unwrap();
    let pool = PgPool::connect(&format!(
        "postgres://postgres:postgres@127.0.0.1:{port}/postgres"
    ))
    .await
    .unwrap();
    kubeclaw_store::run_migrations(&pool).await.unwrap();
    (pool, c)
}

#[tokio::test]
async fn a_gateway_refusal_is_a_deny_row_with_via_and_is_listable() {
    let (pool, _c) = test_pool().await;
    let id: uuid::Uuid =
        sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ('u') RETURNING id"#)
            .fetch_one(&pool)
            .await
            .unwrap();
    write_gateway_refusal(&pool, id, "capability:rag", "llm:messages", "not_declared")
        .await
        .unwrap();
    let rows = list_authz_audit(
        &pool,
        Some(id),
        Some("deny"),
        Some("llm:messages"),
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
    let plain = list_authz_audit(&pool, Some(id), Some("allow"), None, None, None, 10)
        .await
        .unwrap();
    assert_eq!(plain[0].via, None);
}
