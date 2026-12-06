//! `list_authz_audit_for` (docs/specs/2026-12-05-v2-delegated-access.md D6): the principal set is always applied in SQL.

use kubeclaw_store::audit::list_authz_audit_for;
use sqlx::PgPool;
use uuid::Uuid;

async fn user(pool: &PgPool, name: &str) -> Uuid {
    sqlx::query_scalar(r#"INSERT INTO "user" (username) VALUES ($1) RETURNING id"#)
        .bind(name)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn row(pool: &PgPool, principal: Option<Uuid>, resource: &str, verdict: &str) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason) VALUES ($1,'invoke',$2,$3,'r') RETURNING id",
    )
    .bind(principal)
    .bind(resource)
    .bind(verdict)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn only_rows_of_the_given_principals_appear_and_paging_is_stable() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let (a, b, c) = (
        user(&pool, "a").await,
        user(&pool, "b").await,
        user(&pool, "c").await,
    );
    let mut want = Vec::new();
    for i in 0..5 {
        want.push(row(&pool, Some(a), &format!("res:{i}"), "allow").await);
        row(&pool, Some(c), "res:other", "allow").await;
        want.push(row(&pool, Some(b), "res:b", "deny").await);
        row(&pool, None, "res:anon", "deny").await;
    }
    want.reverse();
    let none = |r: &[kubeclaw_store::audit::AuditRow]| r.iter().map(|x| x.id).collect::<Vec<_>>();

    let empty = list_authz_audit_for(&pool, &[], None, None, None, None, None, 100)
        .await
        .unwrap();
    assert!(empty.is_empty());

    let set = [a, b];
    let all = list_authz_audit_for(&pool, &set, None, None, None, None, None, 100)
        .await
        .unwrap();
    assert_eq!(none(&all), want);

    // Two pages by keyset; a forged cursor cannot widen the set.
    let p1 = list_authz_audit_for(&pool, &set, None, None, None, None, None, 4)
        .await
        .unwrap();
    let p2 = list_authz_audit_for(&pool, &set, None, None, None, None, Some(p1[3].id), 100)
        .await
        .unwrap();
    assert_eq!([none(&p1), none(&p2)].concat(), want);
    let forged = list_authz_audit_for(&pool, &set, None, None, None, None, Some(i64::MAX), 100)
        .await
        .unwrap();
    assert_eq!(none(&forged), want);

    let deny = list_authz_audit_for(
        &pool,
        &set,
        Some("deny"),
        Some("res:b"),
        None,
        None,
        None,
        100,
    )
    .await
    .unwrap();
    assert_eq!(deny.len(), 5);
    assert!(deny.iter().all(|r| r.principal == Some(b)));
}
