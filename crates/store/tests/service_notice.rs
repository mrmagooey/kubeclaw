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

#[tokio::test]
async fn due_live_skips_offline_adapters_but_still_returns_droppable_rows() {
    use kubeclaw_store::service_notice::{due_live, origin_instances};
    let (pool, _g) = pool().await;
    let online = service(&pool).await;
    let offline = service(&pool).await;
    let no_origin = service(&pool).await;
    let old = service(&pool).await;
    sqlx::query(
        "UPDATE service SET origin_instance = 'on', origin_conversation = 'c' WHERE id = $1",
    )
    .bind(online)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE service SET origin_instance = 'off', origin_conversation = 'c' WHERE id = ANY($1)",
    )
    .bind(vec![offline, old])
    .execute(&pool)
    .await
    .unwrap();
    for id in [online, offline, no_origin, old] {
        enqueue(&pool, id, NoticeOutcome::Approved).await.unwrap();
    }
    sqlx::query(
        "UPDATE service_notice SET created_at = now() - interval '25 hours' WHERE service_id = $1",
    )
    .bind(old)
    .execute(&pool)
    .await
    .unwrap();
    let mut insts = origin_instances(&pool).await.unwrap();
    insts.sort();
    assert_eq!(insts, vec!["off".to_string(), "on".to_string()]);
    let got: std::collections::HashSet<Uuid> = due_live(&pool, &["on".to_string()], 24 * 3600, 100)
        .await
        .unwrap()
        .into_iter()
        .map(|n| n.service_id)
        .collect();
    assert_eq!(
        got,
        [online, no_origin, old].into_iter().collect(),
        "offline-but-fresh is excluded"
    );
    let aged = due(&pool, 10)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.service_id == old)
        .unwrap();
    assert!(aged.age_secs >= 25 * 3600 - 5, "{}", aged.age_secs);
}

#[tokio::test]
async fn backlog_counts_present_rows_and_has_no_give_up_state() {
    let (pool, _g) = pool().await;
    let b = kubeclaw_store::service_notice::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.oldest_age_secs, b.gave_up), (0, None, None));
    let a = service(&pool).await;
    let c = service(&pool).await;
    enqueue(&pool, a, NoticeOutcome::Approved).await.unwrap();
    enqueue(&pool, c, NoticeOutcome::Rejected).await.unwrap();
    let b = kubeclaw_store::service_notice::backlog(&pool).await.unwrap();
    assert_eq!((b.pending, b.gave_up), (2, None));
    assert!(b.oldest_age_secs.unwrap() >= 0.0);
    assert!(claim(&pool, a).await.unwrap());
    assert_eq!(kubeclaw_store::service_notice::backlog(&pool).await.unwrap().pending, 1);
}
