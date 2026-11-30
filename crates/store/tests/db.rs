//! `kubeclaw_store::db`: the readiness ping and the database clock.
#[tokio::test]
async fn ping_succeeds_and_now_is_the_database_clock() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    kubeclaw_store::db::ping(&pool).await.unwrap();
    let before = chrono::Utc::now();
    let now = kubeclaw_store::db::now(&pool).await.unwrap();
    assert!((now - before).num_seconds().abs() < 60, "{now} vs {before}");
    pool.close().await;
    assert!(
        kubeclaw_store::db::ping(&pool).await.is_err(),
        "a closed pool fails the ping"
    );
}
