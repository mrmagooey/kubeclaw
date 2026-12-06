//! `authz_audit_principal_id_idx` (migration 0104): the delegated audit read (`list_authz_audit_for`) filters
//! `principal = ANY(set)` and pages newest first (`ORDER BY id DESC`, keyset `id < cursor`).
use sqlx::Executor;

#[tokio::test]
async fn the_principal_id_index_exists_on_principal_then_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'authz_audit_principal_id_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(def.contains("(principal, id)"), "{def}");
}

#[tokio::test]
async fn the_page_query_of_a_rare_principal_uses_the_principal_id_index() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let mut ids = Vec::new();
    for name in ["bulk", "rare"] {
        let id: uuid::Uuid =
            sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap();
        ids.push(id);
    }
    // Interleaved so that walking the primary key backwards meets the rare principal only rarely.
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason)
         SELECT CASE WHEN g % 300 = 0 THEN $2 ELSE $1 END, 'invoke', 'res:' || (g % 7), 'allow', 'r' FROM generate_series(1, 30000) g",
    )
    .bind(ids[0])
    .bind(ids[1])
    .execute(&pool)
    .await
    .unwrap();
    pool.execute("ANALYZE authz_audit").await.unwrap();

    // Custom plan with the set inlined (the planner sees the principal's real row count), a keyset cursor deep in the history: both
    // `principal` and `id < cursor` are index conditions of (principal, id), where the old (principal, created_at) index filtered `id`.
    let sql = format!(
        "EXPLAIN SELECT a.id FROM authz_audit a WHERE a.principal = ANY(ARRAY['{}']::uuid[]) AND a.id < 5000 ORDER BY a.id DESC LIMIT 51",
        ids[1]
    );
    let plan = sqlx::query_scalar::<_, String>(&sql)
        .fetch_all(&pool)
        .await
        .unwrap()
        .join("\n");
    assert!(plan.contains("authz_audit_principal_id_idx"), "{plan}");
}
