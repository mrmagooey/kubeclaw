//! Conversation context, store half (docs/specs/2026-10-30-v2-conversation-context.md): the persisted kind, retraction, pending
//! retractions, the placeholder readers and erasure. Real Postgres via the shared fixture.
use kubeclaw_store::conversation::{
    append_message, insert_summary_if_newer, load_context, load_or_create_conversation, record_kind, ConversationId,
};
use kubeclaw_test_support::fixtures::insert_channel;
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

pub(crate) async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(8)).await
}

/// One channel instance `chan` and one conversation `ref-1`.
pub(crate) async fn world() -> (PgPool, kubeclaw_test_support::Guard, ConversationId) {
    let (pool, g) = test_pool().await;
    insert_channel(&pool, "chan", "none").await;
    let conv = load_or_create_conversation(&pool, "chan", "ref-1").await.unwrap();
    (pool, g, conv)
}

async fn kind_of(pool: &PgPool, conv: ConversationId) -> Option<i16> {
    sqlx::query_scalar("SELECT kind FROM conversation WHERE id = $1")
        .bind(conv.0)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn migration_0063_adds_the_columns_the_index_and_the_pending_table() {
    let (pool, _g, conv) = world().await;
    let v: Option<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE version = 63")
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(v, Some(63), "0063 is applied");
    // a fresh conversation: kind NULL, epoch 0
    let (kind, epoch): (Option<i16>, i32) =
        sqlx::query_as("SELECT kind, retraction_epoch FROM conversation WHERE id = $1").bind(conv.0).fetch_one(&pool).await.unwrap();
    assert_eq!((kind, epoch), (None, 0));
    // kind CHECK: only 1 or 2
    for bad in [0i16, 3] {
        assert!(
            sqlx::query("UPDATE conversation SET kind = $1 WHERE id = $2").bind(bad).bind(conv.0).execute(&pool).await.is_err(),
            "kind {bad} is refused"
        );
    }
    assert!(sqlx::query("UPDATE conversation SET kind = 1 WHERE id = $1").bind(conv.0).execute(&pool).await.is_ok(), "control");
    // message columns exist and default to NULL
    let id = append_message(&pool, conv, "user", &serde_json::json!("hi"), None).await.unwrap();
    let (nid, at): (Option<String>, Option<chrono::DateTime<chrono::Utc>>) =
        sqlx::query_as("SELECT native_message_id, retracted_at FROM message WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!((nid, at), (None, None));
    // the partial index and the pending table
    let idx: i64 = sqlx::query_scalar("SELECT count(*) FROM pg_indexes WHERE indexname IN ('message_native_message_idx', 'pending_retraction_created_idx')")
        .fetch_one(&pool).await.unwrap();
    assert_eq!(idx, 2);
    let ins = "INSERT INTO pending_retraction (channel_instance_id, conversation_ref, native_message_id) VALUES ('chan', 'ref-1', 'n-1')";
    sqlx::query(ins).execute(&pool).await.unwrap();
    assert!(sqlx::query(ins).execute(&pool).await.is_err(), "the primary key is (instance, ref, native id)");
    // cascade with the channel instance
    sqlx::query("DELETE FROM conversation").execute(&pool).await.unwrap();
    sqlx::query("DELETE FROM channel_instance WHERE id = 'chan'").execute(&pool).await.unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_retraction").fetch_one(&pool).await.unwrap();
    assert_eq!(left, 0, "channel_instance delete cascades pending_retraction");
}

#[tokio::test]
async fn record_kind_is_monotonic_group_absorbs_and_unspecified_counts_as_group() {
    let (pool, _g, conv) = world().await;
    assert_eq!(kind_of(&pool, conv).await, None, "a new conversation has no kind");
    record_kind(&pool, conv, 1).await.unwrap();
    assert_eq!(kind_of(&pool, conv).await, Some(1), "DIRECT on a NULL row");
    record_kind(&pool, conv, 1).await.unwrap();
    assert_eq!(kind_of(&pool, conv).await, Some(1), "DIRECT again keeps it");
    record_kind(&pool, conv, 2).await.unwrap();
    assert_eq!(kind_of(&pool, conv).await, Some(2), "GROUP flips DIRECT to GROUP");
    record_kind(&pool, conv, 1).await.unwrap();
    assert_eq!(kind_of(&pool, conv).await, Some(2), "GROUP absorbs: a later DIRECT does not undo it");
    // UNSPECIFIED (0) and an unknown number (99) take the GROUP branch, from NULL and from DIRECT
    for raw in [0, 99, -1] {
        let c = load_or_create_conversation(&pool, "chan", &format!("ref-raw-{raw}")).await.unwrap();
        record_kind(&pool, c, raw).await.unwrap();
        assert_eq!(kind_of(&pool, c).await, Some(2), "raw {raw} from NULL is group");
        let d = load_or_create_conversation(&pool, "chan", &format!("ref-raw-d-{raw}")).await.unwrap();
        record_kind(&pool, d, 1).await.unwrap();
        record_kind(&pool, d, raw).await.unwrap();
        assert_eq!(kind_of(&pool, d).await, Some(2), "raw {raw} after DIRECT is group");
    }
    // a missing conversation is not an error (the UPDATE matches nothing)
    record_kind(&pool, ConversationId(uuid::Uuid::new_v4()), 1).await.unwrap();
}

#[tokio::test]
async fn load_context_reads_the_retraction_epoch() {
    let (pool, _g, conv) = world().await;
    append_message(&pool, conv, "user", &serde_json::json!("a"), None).await.unwrap();
    assert_eq!(load_context(&pool, conv).await.unwrap().retraction_epoch, 0);
    sqlx::query("UPDATE conversation SET retraction_epoch = 3 WHERE id = $1").bind(conv.0).execute(&pool).await.unwrap();
    assert_eq!(load_context(&pool, conv).await.unwrap().retraction_epoch, 3);
    // a conversation that does not exist loads an empty context at epoch 0, as it always loaded an empty context
    let ghost = load_context(&pool, ConversationId(uuid::Uuid::new_v4())).await.unwrap();
    assert_eq!((ghost.retraction_epoch, ghost.messages.len()), (0, 0));
}

#[tokio::test]
async fn insert_summary_if_newer_discards_when_the_epoch_moved() {
    let (pool, _g, conv) = world().await;
    let a = append_message(&pool, conv, "user", &serde_json::json!("a"), None).await.unwrap();
    let b = append_message(&pool, conv, "user", &serde_json::json!("b"), None).await.unwrap();
    // control: the epoch the caller read is current, so the summary lands
    assert!(insert_summary_if_newer(&pool, conv, "S1", a, 1, &[], 0).await.unwrap());
    // a tombstone elsewhere bumped the epoch after the caller read it
    sqlx::query("UPDATE conversation SET retraction_epoch = retraction_epoch + 1 WHERE id = $1").bind(conv.0).execute(&pool).await.unwrap();
    assert!(
        !insert_summary_if_newer(&pool, conv, "S2-stale", b, 1, &[], 0).await.unwrap(),
        "computed at epoch 0 but the conversation is at epoch 1: discarded, not an error"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_summary WHERE conversation_id = $1").bind(conv.0).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 1, "the stale summary was not written");
    assert!(insert_summary_if_newer(&pool, conv, "S2", b, 1, &[], 1).await.unwrap(), "recomputed at epoch 1 it lands");
    // a caller bug (a covers_through from another conversation) is still an Err, never masked by the epoch discard
    let other = load_or_create_conversation(&pool, "chan", "ref-2").await.unwrap();
    let foreign = append_message(&pool, other, "user", &serde_json::json!("x"), None).await.unwrap();
    assert!(insert_summary_if_newer(&pool, conv, "bad", foreign, 1, &[], 99).await.is_err());
}
