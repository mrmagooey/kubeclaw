//! Migration 0115: the `(channel_instance_id, conversation_ref, state)` index of the conversation slot statements.

#[tokio::test]
async fn the_key_state_index_exists_on_the_three_columns() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let def: String = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes WHERE indexname = 'turn_conversation_key_state_idx'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        def.contains("(channel_instance_id, conversation_ref, state)") && !def.contains("WHERE"),
        "{def}"
    );
}
