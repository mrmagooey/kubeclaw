//! `managed_volume_class_created_idx` (migration 0107): the keyset page of `volume::instances_page` (`class = $1`, `(created_at, id) > cursor`,
//! `ORDER BY created_at, id`) reads one index range, not the whole table.
use sqlx::Executor;

#[tokio::test]
async fn the_index_exists_on_class_created_at_id() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'managed_volume_class_created_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(def.contains("(class, created_at, id)"), "{def}");
}

#[tokio::test]
async fn the_page_query_orders_by_the_index_without_a_sort() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    pool.execute("SET enable_seqscan = off").await.unwrap();
    let plan = sqlx::query_scalar::<_, String>(
        "EXPLAIN SELECT id FROM managed_volume WHERE class = 'c' AND (created_at, id) > (now(), gen_random_uuid()) ORDER BY created_at, id LIMIT 101",
    )
    .fetch_all(&pool)
    .await
    .unwrap()
    .join("\n");
    assert!(
        plan.contains("managed_volume_class_created_idx") && !plan.contains("Sort"),
        "{plan}"
    );
}
