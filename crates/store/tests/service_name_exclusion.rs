//! Migration 0035: an operator service and a user service may not share a name, enforced by the database under concurrency.

use std::time::Duration;

use kubeclaw_store::service::{
    insert_service, list_services, NewService, ServiceScope, ServiceStatus,
};
use kubeclaw_store::StoreError;
use kubeclaw_test_support::fixtures::insert_user;
use serde_json::json;
use uuid::Uuid;

fn svc(owner: Option<Uuid>, name: &str) -> NewService {
    NewService {
        name: name.into(),
        owner_user_id: owner,
        scope: ServiceScope::PerUser,
        host: "api.acme.test".into(),
        port: 443,
        path_prefix: String::new(),
        position: json!({"type": "bearer"}),
        shared_secret: None,
        status: ServiceStatus::Active,
        origin_instance: None,
        origin_conversation: None,
        created_by: "test".into(),
    }
}

const INSERT: &str = "INSERT INTO service (name, owner_user_id, scope, host, port, position, status, created_by) \
                      VALUES ('x', $1, 'per_user', 'api.acme.test', 443, '{\"type\":\"bearer\"}'::jsonb, 'active', 'test')";

#[tokio::test]
async fn sequential_cross_namespace_duplicates_are_conflicts_both_ways() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let bob = insert_user(&pool, "bob", None, "active").await;
    insert_service(&pool, &svc(Some(alice), "mine"))
        .await
        .unwrap();
    insert_service(&pool, &svc(Some(bob), "mine"))
        .await
        .expect("two users may share a name");
    let err = insert_service(&pool, &svc(None, "mine")).await.unwrap_err();
    assert!(
        matches!(err, StoreError::Conflict),
        "operator after user: {err}"
    );
    insert_service(&pool, &svc(None, "ops")).await.unwrap();
    let err = insert_service(&pool, &svc(Some(alice), "ops"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Conflict),
        "user after operator: {err}"
    );
}

/// Operator X is inserted but uncommitted; a user X insert must wait on the name lock, then lose.
#[tokio::test]
async fn an_uncommitted_operator_insert_blocks_then_defeats_a_concurrent_user_insert() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(INSERT)
        .bind(None::<Uuid>)
        .execute(&mut *tx)
        .await
        .unwrap();
    let p2 = pool.clone();
    let user = tokio::spawn(async move { insert_service(&p2, &svc(Some(alice), "x")).await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !user.is_finished(),
        "the user insert must wait for the name lock, not race past it"
    );
    tx.commit().await.unwrap();
    let err = user.await.unwrap().unwrap_err();
    assert!(matches!(err, StoreError::Conflict), "{err}");
    assert_eq!(list_services(&pool, None, None).await.unwrap().len(), 1);
}

/// Same race the other way round, and with both inserts started together: exactly one commits.
#[tokio::test]
async fn exactly_one_of_two_racing_cross_namespace_inserts_commits() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = insert_user(&pool, "alice", None, "active").await;
    for round in 0..5 {
        let name = format!("race{round}");
        let (p1, p2) = (pool.clone(), pool.clone());
        let (n1, n2) = (name.clone(), name.clone());
        let a = tokio::spawn(async move { insert_service(&p1, &svc(None, &n1)).await });
        let b = tokio::spawn(async move { insert_service(&p2, &svc(Some(alice), &n2)).await });
        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        assert_eq!(
            [a.is_ok(), b.is_ok()].iter().filter(|x| **x).count(),
            1,
            "round {round}"
        );
        let loser = if a.is_ok() { b } else { a };
        assert!(matches!(loser.unwrap_err(), StoreError::Conflict));
        let n: i64 = sqlx::query_scalar("SELECT count(*) FROM service WHERE name = $1")
            .bind(&name)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(n, 1);
    }
}
