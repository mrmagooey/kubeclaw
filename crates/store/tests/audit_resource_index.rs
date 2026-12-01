//! `authz_audit_resource_idx` (migration 0068) and the dynamic filter builder
//! in `list_authz_audit`.
use chrono::{DateTime, Duration, Utc};
use kubeclaw_store::audit::{build_list_authz_audit, list_authz_audit};
use sqlx::{Executor, PgPool};
use uuid::Uuid;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn user(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn the_resource_index_exists_on_resource_then_id() {
    let (pool, _c) = test_pool().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'authz_audit_resource_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(def.contains("(resource, id)"), "{def}");
}

#[tokio::test]
async fn every_filter_alone_and_combined_keeps_its_semantics() {
    let (pool, _c) = test_pool().await;
    let (u1, u2) = (user(&pool, "u1").await, user(&pool, "u2").await);
    let t0: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
    // 12 rows: principal alternates, resource a/b by i%3==0, verdict allow/deny by i%2, created_at = t0 + i h.
    for i in 0..12i64 {
        let p = if i % 2 == 0 { u1 } else { u2 };
        let res = if i % 3 == 0 { "res:a" } else { "res:b" };
        let verdict = if i % 4 < 2 { "allow" } else { "deny" };
        sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, created_at) VALUES ($1,'invoke',$2,$3,'r',$4)")
            .bind(p).bind(res).bind(verdict).bind(t0 + Duration::hours(i))
            .execute(&pool).await.unwrap();
    }
    let all = list_authz_audit(&pool, None, None, None, None, None, None, 100).await.unwrap();
    assert_eq!(all.len(), 12);
    assert!(all.windows(2).all(|w| w[0].id > w[1].id), "newest first");
    assert_eq!(all[0].principal_username.is_some(), true);

    let ids = |v: &[kubeclaw_store::audit::AuditRow]| v.iter().map(|r| r.id).collect::<Vec<_>>();
    // Oracle: filter `all` in Rust.
    let want = |f: &dyn Fn(&kubeclaw_store::audit::AuditRow) -> bool| -> Vec<i64> {
        all.iter().filter(|r| f(r)).map(|r| r.id).collect()
    };

    let r = list_authz_audit(&pool, Some(u1), None, None, None, None, None, 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.principal == Some(u1)));
    assert_eq!(r.len(), 6);
    let r = list_authz_audit(&pool, None, Some("deny"), None, None, None, None, 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.verdict == "deny"));
    assert_eq!(r.len(), 6);
    let r = list_authz_audit(&pool, None, None, Some("res:a"), None, None, None, 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.resource == "res:a"));
    assert_eq!(r.len(), 4);
    let since = t0 + Duration::hours(5);
    let r = list_authz_audit(&pool, None, None, None, Some(since), None, None, 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.created_at >= since));
    assert_eq!(r.len(), 7, "since is inclusive");
    let mid = all[5].id;
    let r = list_authz_audit(&pool, None, None, None, None, None, Some(mid), 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.id < mid));
    assert_eq!(r.len(), 6, "before_id is exclusive");

    let r = list_authz_audit(&pool, Some(u1), Some("deny"), Some("res:b"), Some(since), None, Some(mid), 100)
        .await.unwrap();
    assert_eq!(
        ids(&r),
        want(&|x| x.principal == Some(u1) && x.verdict == "deny" && x.resource == "res:b" && x.created_at >= since && x.id < mid)
    );
    let r = list_authz_audit(&pool, None, Some("allow"), Some("res:a"), None, None, None, 100).await.unwrap();
    assert_eq!(ids(&r), want(&|x| x.verdict == "allow" && x.resource == "res:a"));

    let r = list_authz_audit(&pool, None, None, None, None, None, None, 3).await.unwrap();
    assert_eq!(ids(&r), ids(&all[..3]), "limit honoured");

    // Keyset paging: two pages == one big page, no overlap.
    let p1 = list_authz_audit(&pool, None, None, None, None, None, None, 5).await.unwrap();
    let p2 = list_authz_audit(&pool, None, None, None, None, None, p1.last().map(|r| r.id), 5).await.unwrap();
    let both: Vec<i64> = ids(&p1).into_iter().chain(ids(&p2)).collect();
    assert_eq!(both, ids(&all[..10]));
    // A value that looks like SQL is bound, not interpolated.
    let r = list_authz_audit(&pool, None, None, Some("x' OR 'a'='a"), None, None, None, 100).await.unwrap();
    assert!(r.is_empty());
}

/// `EXPLAIN EXECUTE` of `sql` prepared on one connection under the generic plan.
async fn generic_plan(pool: &PgPool, sql: &str, execute_args: &str) -> String {
    let mut c = pool.acquire().await.unwrap();
    c.execute("SET plan_cache_mode = force_generic_plan").await.unwrap();
    c.execute(format!("PREPARE p AS {sql}").as_str()).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(&format!("EXPLAIN EXECUTE p({execute_args})"))
        .fetch_all(&mut *c)
        .await
        .unwrap();
    // Leave the pooled connection as found.
    c.execute("DEALLOCATE p").await.unwrap();
    c.execute("RESET plan_cache_mode").await.unwrap();
    rows.join("\n")
}

#[tokio::test]
async fn a_generic_plan_for_the_resource_filter_uses_the_index_but_the_old_shape_does_not() {
    let (pool, _c) = test_pool().await;
    let p = user(&pool, "bulk").await;
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) SELECT $1, 'invoke', 'bulk' || (g % 200), 'allow', 'r' FROM generate_series(1, 20000) g")
        .bind(p).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason) SELECT $1, 'invoke', 'rare', 'allow', 'r' FROM generate_series(1, 10)")
        .bind(p).execute(&pool).await.unwrap();
    pool.execute("ANALYZE authz_audit").await.unwrap();

    let sql = build_list_authz_audit(None, None, Some("rare"), None, None, None, 50)
        .sql()
        .to_string();
    let plan = generic_plan(&pool, &sql, "'rare', 50").await;
    assert!(plan.contains("authz_audit_resource_idx"), "{plan}");

    // Positive control: the old static shape cannot use it under a generic plan.
    let old = r#"SELECT a.id FROM authz_audit a LEFT JOIN "user" u ON u.id = a.principal
        WHERE ($1::uuid IS NULL OR a.principal = $1) AND ($2::text IS NULL OR a.verdict = $2)
          AND ($3::text IS NULL OR a.resource = $3) AND ($4::timestamptz IS NULL OR a.created_at >= $4)
          AND ($5::bigint IS NULL OR a.id < $5) ORDER BY a.id DESC LIMIT $6"#;
    let plan = generic_plan(&pool, old, "NULL, NULL, 'rare', NULL, NULL, 50").await;
    assert!(!plan.contains("authz_audit_resource_idx"), "{plan}");
}
