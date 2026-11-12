//! Migration 0057 widens `quota_bucket_kind_check` with `attachment_fetch` and nothing else.
#[tokio::test]
async fn attachment_fetch_is_an_accepted_quota_kind_every_old_kind_still_is_and_a_bogus_one_is_not() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let user = kubeclaw_test_support::fixtures::insert_user(&pool, "q", None, "active").await;
    let insert = |kind: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query("INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) VALUES ($1, $2, 1, 1, 0)")
                .bind(user)
                .bind(kind)
                .execute(&pool)
                .await
        }
    };
    for kind in [
        "llm_turn", "tool_invocation", "schedule_create", "schedule_fire", "llm_call", "embedding_call", "task_create",
        "attachment_fetch",
    ] {
        assert!(insert(kind).await.is_ok(), "{kind}");
        sqlx::query("DELETE FROM quota_bucket WHERE principal = $1 AND kind = $2")
            .bind(user).bind(kind).execute(&pool).await.unwrap();
    }
    assert!(insert("bogus").await.is_err(), "the CHECK is widened, not removed");
}
