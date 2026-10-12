//! Durable approve/reject notices for dynamic services (secret backends spec 5.6).
use kubeclaw_store::service_notice::{claim, due, enqueue, NoticeOutcome};
use sqlx::PgPool;
use uuid::Uuid;

async fn pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn service(pool: &PgPool) -> Uuid {
    let owner: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(format!("u-{}", Uuid::new_v4().simple()))
    .fetch_one(pool)
    .await
    .unwrap();
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, created_by, created_at, updated_at) \
         VALUES ($1, $2, $3, 'per_user', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, 'pending', 'test', now(), now())",
    )
    .bind(id)
    .bind(format!("svc-{}", &id.simple().to_string()[..8]))
    .bind(owner)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[tokio::test]
async fn enqueue_is_an_upsert_and_claim_is_exactly_once() {
    let (pool, _g) = pool().await;
    let id = service(&pool).await;
    enqueue(&pool, id, NoticeOutcome::Approved).await.unwrap();
    enqueue(&pool, id, NoticeOutcome::Rejected).await.unwrap();
    let rows = due(&pool, 10).await.unwrap();
    assert_eq!(rows.len(), 1, "one pending notice per service");
    assert_eq!(rows[0].service_id, id);
    assert_eq!(
        rows[0].outcome,
        NoticeOutcome::Rejected,
        "the latest decision wins"
    );
    assert!(claim(&pool, id).await.unwrap());
    assert!(
        !claim(&pool, id).await.unwrap(),
        "a second claim finds nothing"
    );
    assert!(due(&pool, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn deleting_the_service_removes_its_notice() {
    let (pool, _g) = pool().await;
    let id = service(&pool).await;
    enqueue(&pool, id, NoticeOutcome::Approved).await.unwrap();
    sqlx::query("DELETE FROM service WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(due(&pool, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_unknown_outcome_cannot_be_stored() {
    let (pool, _g) = pool().await;
    let id = service(&pool).await;
    let r = sqlx::query("INSERT INTO service_notice (service_id, outcome) VALUES ($1, 'maybe')")
        .bind(id)
        .execute(&pool)
        .await;
    assert!(r.is_err(), "the CHECK constraint refuses it");
}
