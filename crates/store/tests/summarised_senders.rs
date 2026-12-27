//! `conversation::summarised_sender_groups`: the distinct senders of the user rows up to a bound, one group per pair.

use kubeclaw_store::conversation::{
    append_message, append_user_row, load_or_create_conversation, summarised_sender_groups,
    ConversationId, NewUserRow,
};
use kubeclaw_store::ANONYMOUS_PRINCIPAL;
use sqlx::PgPool;
use uuid::Uuid;

async fn conv(pool: &PgPool) -> ConversationId {
    kubeclaw_test_support::fixtures::insert_channel(pool, "chan", "none").await;
    load_or_create_conversation(pool, "chan", "r")
        .await
        .unwrap()
}

async fn put(pool: &PgPool, c: ConversationId, native: Option<&str>, sender: Option<Uuid>) -> i64 {
    append_user_row(
        pool,
        NewUserRow {
            conversation: c,
            instance: "chan",
            conversation_ref: "r",
            content: &serde_json::json!("hi"),
            attachment_shas: &[],
            native_identity: native,
            anonymous_inbound: false,
            sender_principal: sender,
            native_message_id: None,
            retained: &[],
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn summarised_sender_groups_returns_min_and_max_per_group() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let alice = kubeclaw_test_support::fixtures::insert_user(&pool, "alice", None, "active").await;
    let c = conv(&pool).await;
    let a1 = put(&pool, c, Some("+1"), Some(alice)).await;
    let n1 = put(&pool, c, Some("irc-1"), None).await;
    let a2 = put(&pool, c, Some("+1"), Some(alice)).await;
    let n2 = put(&pool, c, Some("irc-1"), None).await;
    let sys = put(&pool, c, None, None).await;
    let anon = put(&pool, c, Some("irc-2"), Some(ANONYMOUS_PRINCIPAL)).await;
    let mut got = summarised_sender_groups(&pool, c, i64::MAX).await.unwrap();
    got.sort_by_key(|g| g.first_id);
    let shape: Vec<_> = got
        .iter()
        .map(|g| (g.principal, g.identity.as_deref(), g.first_id, g.last_id))
        .collect();
    assert_eq!(
        shape,
        vec![
            (Some(alice), Some("+1"), a1, a2),
            (None, Some("irc-1"), n1, n2),
            (None, None, sys, sys),
            (None, Some("irc-2"), anon, anon),
        ]
    );
}

#[tokio::test]
async fn the_bound_is_inclusive_and_later_rows_are_excluded() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let c = conv(&pool).await;
    let first = put(&pool, c, Some("a"), None).await;
    let second = put(&pool, c, Some("a"), None).await;
    let later = put(&pool, c, Some("b"), None).await;
    let got = summarised_sender_groups(&pool, c, second).await.unwrap();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!((got[0].first_id, got[0].last_id), (first, second));
    let none = summarised_sender_groups(&pool, c, first - 1).await.unwrap();
    assert!(none.is_empty());
    let all = summarised_sender_groups(&pool, c, later).await.unwrap();
    assert_eq!(all.len(), 2);
}

#[tokio::test]
async fn more_than_a_thousand_groups_come_back_as_1001_rows() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let c = conv(&pool).await;
    sqlx::query(
        "INSERT INTO message (conversation_id, role, content, native_identity) \
         SELECT $1, 'user', '\"x\"'::jsonb, 'id' || g FROM generate_series(1, 1100) g",
    )
    .bind(c.0)
    .execute(&pool)
    .await
    .unwrap();
    let got = summarised_sender_groups(&pool, c, i64::MAX).await.unwrap();
    assert_eq!(got.len(), 1001);
}

#[tokio::test]
async fn an_assistant_and_a_tool_row_are_not_read() {
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    let c = conv(&pool).await;
    let u = put(&pool, c, Some("a"), None).await;
    append_message(&pool, c, "assistant", &serde_json::json!("x"), None)
        .await
        .unwrap();
    append_message(&pool, c, "tool", &serde_json::json!([]), None)
        .await
        .unwrap();
    let got = summarised_sender_groups(&pool, c, i64::MAX).await.unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!((got[0].first_id, got[0].last_id), (u, u));
}

#[test]
fn the_statement_is_bounded_by_the_summary_and_takes_no_lock() {
    let src = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/conversation.rs"))
        .unwrap();
    let at = src.find("pub async fn summarised_sender_groups").unwrap();
    let body = &src[at..at + 1200];
    assert!(body.contains("id <= $2"));
    assert!(body.contains("LIMIT 1001"));
    assert!(!body.contains("FOR UPDATE") && !body.contains("FOR SHARE"));
}
