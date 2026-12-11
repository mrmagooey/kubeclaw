use kubeclaw_store::conversation::{
    append_message, find_tool_use_name, finish_assistant_rows, has_no_messages, insert_summary_if_newer, load_context,
    load_conversation,
    load_message, load_or_create_conversation, ConversationId, Role,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(5)).await
}

/// A conversation needs a registered channel_instance to attach to
/// (migration 0005's FK), which in turn needs a channel_manifest row
/// (migration 0003). Sets both up with a throwaway "test-channel" type.
async fn seed_channel_instance(pool: &PgPool, instance_id: &str) {
    sqlx::query(
        r#"INSERT INTO channel_manifest (type, image, credential_mode, verification)
           VALUES ('test-channel',
                   'ghcr.io/kubeclaw/test@sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc',
                   'brokered', 'none')
           ON CONFLICT DO NOTHING"#,
    )
    .execute(pool)
    .await
    .expect("seed channel_manifest");

    sqlx::query(
        "INSERT INTO channel_instance (id, type, config) VALUES ($1, 'test-channel', '{}'::jsonb) ON CONFLICT DO NOTHING",
    )
    .bind(instance_id)
    .execute(pool)
    .await
    .expect("seed channel_instance");
}

#[tokio::test]
async fn load_or_create_conversation_is_idempotent_under_the_same_key() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;

    let first = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .expect("create");
    let second = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .expect("load existing");

    assert_eq!(
        first, second,
        "the same (channel_instance, conversation_ref) key must resolve to one row"
    );
}

#[tokio::test]
async fn load_conversation_denies_rather_than_creates_a_missing_conversation() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;

    let missing = load_conversation(&pool, "chan-1", "C-never-created")
        .await
        .expect("query must succeed");
    assert!(
        missing.is_none(),
        "an originated turn must see a missing conversation as absent, never auto-created"
    );

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        count, 0,
        "load_conversation must never insert a row as a side effect"
    );
}

#[tokio::test]
async fn message_role_is_constrained_to_known_values() {
    let (pool, _container) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1")
        .await
        .unwrap();

    let rejected = sqlx::query(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'system', '{}'::jsonb)",
    )
    .bind(conv.0)
    .execute(&pool)
    .await;
    assert!(
        rejected.is_err(),
        "role must be constrained to user|assistant|tool"
    );
}

async fn conv_with(
    pool: &PgPool,
    rows: &[(&str, serde_json::Value)],
) -> (ConversationId, Vec<i64>) {
    seed_channel_instance(pool, "chan-1").await;
    let conv = load_or_create_conversation(pool, "chan-1", "C-ctx")
        .await
        .unwrap();
    let mut ids = Vec::new();
    for (role, content) in rows {
        ids.push(
            append_message(pool, conv, role, content, None)
                .await
                .unwrap(),
        );
    }
    (conv, ids)
}

#[tokio::test]
async fn load_context_without_a_summary_returns_every_message_in_id_order() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(
        &pool,
        &[
            ("user", serde_json::json!("one")),
            (
                "assistant",
                serde_json::json!([{"type": "text", "text": "two"}]),
            ),
            ("user", serde_json::json!("three")),
        ],
    )
    .await;
    let ctx = load_context(&pool, conv).await.unwrap();
    assert_eq!(ctx.summary, None);
    assert_eq!(ctx.messages.iter().map(|m| m.id).collect::<Vec<_>>(), ids);
    assert_eq!(ctx.messages[0].role, Role::User);
    assert_eq!(ctx.messages[0].content, serde_json::json!("one"));
}

#[tokio::test]
async fn append_message_persists_prompt_tokens() {
    let (pool, _c) = test_pool().await;
    let (conv, _) = conv_with(&pool, &[("user", serde_json::json!("q"))]).await;
    append_message(&pool, conv, "assistant", &serde_json::json!([]), Some(1234))
        .await
        .unwrap();
    let ctx = load_context(&pool, conv).await.unwrap();
    assert_eq!(
        ctx.messages[0].prompt_tokens, None,
        "control: the user row has none"
    );
    assert_eq!(ctx.messages[1].prompt_tokens, Some(1234));
}

/// PostgreSQL's jsonb input rejects a raw NUL byte (U+0000) outright at
/// INSERT time -- `append_message` must scrub it to U+FFFD (the visible
/// Unicode replacement character) before the query, rather than lose the
/// whole row's content. See `crates/store/src/conversation.rs`'s
/// `scrub_nul` doc comment.
#[tokio::test]
async fn append_message_scrubs_a_nul_byte_to_the_replacement_character() {
    let (pool, _c) = test_pool().await;
    let (conv, _) = conv_with(&pool, &[]).await;
    append_message(
        &pool,
        conv,
        "tool",
        &serde_json::json!({"content": [{"type": "text", "text": "bad\u{0}data"}]}),
        None,
    )
    .await
    .expect("a NUL byte must be scrubbed, not fail the insert");
    let ctx = load_context(&pool, conv).await.unwrap();
    assert_eq!(
        ctx.messages[0].content,
        serde_json::json!({"content": [{"type": "text", "text": "bad\u{FFFD}data"}]})
    );
}

/// Control for the test above: content with no NUL byte anywhere must
/// round-trip byte-identical -- the scrub must not touch ordinary text.
#[tokio::test]
async fn append_message_with_no_nul_byte_round_trips_unchanged() {
    let (pool, _c) = test_pool().await;
    let content = serde_json::json!({"content": [{"type": "text", "text": "ordinary text"}]});
    let (conv, _) = conv_with(&pool, &[("tool", content.clone())]).await;
    let ctx = load_context(&pool, conv).await.unwrap();
    assert_eq!(ctx.messages[0].content, content);
}

/// Same NUL-scrub requirement, for `insert_summary_if_newer`'s `content`
/// (a plain TEXT column, not jsonb).
#[tokio::test]
async fn insert_summary_if_newer_scrubs_a_nul_byte_to_the_replacement_character() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;
    assert!(
        insert_summary_if_newer(&pool, conv, "bad\u{0}summary", ids[0], 10, &[], 0, None)
            .await
            .expect("a NUL byte must be scrubbed, not fail the insert")
    );
    let ctx = load_context(&pool, conv).await.unwrap();
    assert_eq!(ctx.summary.unwrap().content, "bad\u{FFFD}summary");
}

#[tokio::test]
async fn load_context_starts_after_the_latest_summary_and_carries_it() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(
        &pool,
        &[
            ("user", serde_json::json!("a")),
            ("user", serde_json::json!("b")),
            ("user", serde_json::json!("c")),
            ("user", serde_json::json!("d")),
        ],
    )
    .await;
    assert!(insert_summary_if_newer(&pool, conv, "S1", ids[0], 10, &[], 0, None)
        .await
        .unwrap());
    assert!(insert_summary_if_newer(&pool, conv, "S2", ids[1], 20, &[], 0, None)
        .await
        .unwrap());
    let ctx = load_context(&pool, conv).await.unwrap();
    let s = ctx.summary.expect("summary");
    assert_eq!(s.content, "S2", "the furthest-reaching summary wins");
    assert_eq!(s.covers_through, ids[1]);
    assert_eq!(s.inserted_after, ids[3], "max(message.id) at insert time");
    assert_eq!(
        ctx.messages.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![ids[2], ids[3]]
    );
    // The originals are never deleted.
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM message WHERE conversation_id = $1")
        .bind(conv.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(total, 4);
}

#[tokio::test]
async fn insert_summary_if_newer_refuses_one_that_does_not_reach_further() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(
        &pool,
        &[
            ("user", serde_json::json!("a")),
            ("user", serde_json::json!("b")),
        ],
    )
    .await;
    assert!(insert_summary_if_newer(&pool, conv, "far", ids[1], 1, &[], 0, None)
        .await
        .unwrap());
    assert!(
        !insert_summary_if_newer(&pool, conv, "same", ids[1], 1, &[], 0, None)
            .await
            .unwrap()
    );
    assert!(
        !insert_summary_if_newer(&pool, conv, "shorter", ids[0], 1, &[], 0, None)
            .await
            .unwrap()
    );
    assert_eq!(
        load_context(&pool, conv)
            .await
            .unwrap()
            .summary
            .unwrap()
            .content,
        "far"
    );
}

#[tokio::test]
async fn insert_summary_if_newer_rejects_a_covers_through_from_another_conversation() {
    let (pool, _c) = test_pool().await;
    let (conv_a, ids_a) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;

    seed_channel_instance(&pool, "chan-2").await;
    let conv_b = load_or_create_conversation(&pool, "chan-2", "C-ctx-b")
        .await
        .unwrap();
    let foreign_id = append_message(&pool, conv_b, "user", &serde_json::json!("b"), None)
        .await
        .unwrap();

    let result = insert_summary_if_newer(&pool, conv_a, "bad", foreign_id, 1, &[], 0, None).await;
    assert!(
        result.is_err(),
        "a covers_through from another conversation must error, never be treated as a lost race"
    );

    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_summary")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 0, "no summary row written for either conversation");

    // Control: the same call with an id from the right conversation succeeds.
    assert!(
        insert_summary_if_newer(&pool, conv_a, "good", ids_a[0], 1, &[], 0, None)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn concurrent_summary_inserts_for_the_same_reach_have_exactly_one_winner() {
    let (pool, _c) = test_pool().await;
    let (conv, _ids) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;
    for round in 0..20 {
        // A fresh message each round so every round's reach is new and
        // actually races -- reusing one reach across rounds (as this test
        // used to) only races on round 0; every later round would already
        // be covered by round 0's summary and NOT EXISTS would correctly
        // refuse both without any race being exercised at all.
        let reach = append_message(&pool, conv, "user", &serde_json::json!(round), None)
            .await
            .unwrap();
        let (p1, p2) = (pool.clone(), pool.clone());
        let (a, b) = tokio::join!(
            insert_summary_if_newer(&p1, conv, "x", reach, round, &[], 0, None),
            insert_summary_if_newer(&p2, conv, "y", reach, round, &[], 0, None),
        );
        let wins = [a.unwrap(), b.unwrap()].iter().filter(|w| **w).count();
        assert_eq!(wins, 1, "round {round}");
    }
    let n: i64 =
        sqlx::query_scalar("SELECT count(*) FROM conversation_summary WHERE conversation_id = $1")
            .bind(conv.0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 20);
}

#[tokio::test]
async fn load_message_returns_a_row_scoped_to_its_own_conversation() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(&pool, &[("user", serde_json::json!("hello"))]).await;
    let row = load_message(&pool, conv, ids[0])
        .await
        .expect("query must succeed")
        .expect("the row exists in this conversation");
    assert_eq!(row.id, ids[0]);
    assert_eq!(row.content, serde_json::json!("hello"));
}

#[tokio::test]
async fn load_message_returns_none_for_a_missing_id_and_for_another_conversations_row() {
    let (pool, _c) = test_pool().await;
    let (conv_a, ids_a) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;
    seed_channel_instance(&pool, "chan-2").await;
    let conv_b = load_or_create_conversation(&pool, "chan-2", "C-ctx-b")
        .await
        .unwrap();

    assert!(
        load_message(&pool, conv_a, 999_999_999)
            .await
            .unwrap()
            .is_none(),
        "a missing id must be None, not an error"
    );
    assert!(
        load_message(&pool, conv_b, ids_a[0])
            .await
            .unwrap()
            .is_none(),
        "conv_a's row must not be visible through conv_b"
    );
}

#[tokio::test]
async fn find_tool_use_name_finds_the_producing_assistant_blocks_name() {
    let (pool, _c) = test_pool().await;
    let (conv, _ids) = conv_with(&pool, &[("user", serde_json::json!("q"))]).await;
    append_message(
        &pool,
        conv,
        "assistant",
        &serde_json::json!([{"type": "tool_use", "id": "tu-1", "name": "echo_tool", "input": {}}]),
        None,
    )
    .await
    .unwrap();

    let name = find_tool_use_name(&pool, conv, "tu-1")
        .await
        .unwrap()
        .expect("the tool_use block exists");
    assert_eq!(name, "echo_tool");

    // Control: an id that was never emitted returns None, not a wrong name.
    assert!(find_tool_use_name(&pool, conv, "tu-does-not-exist")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_summarys_retained_message_ids_round_trip_through_insert_and_load() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;
    assert!(
        insert_summary_if_newer(&pool, conv, "S", ids[0], 10, &[7, 3, 3, 9], 0, None)
            .await
            .unwrap()
    );
    let s = load_context(&pool, conv).await.unwrap().summary.unwrap();
    assert_eq!(
        s.retained_message_ids,
        vec![7, 3, 3, 9],
        "stored exactly as given -- sorting/dedup is the caller's job (context.rs's `compact`)"
    );
}

#[tokio::test]
async fn a_summary_with_no_retained_ids_loads_an_empty_list() {
    let (pool, _c) = test_pool().await;
    let (conv, ids) = conv_with(&pool, &[("user", serde_json::json!("a"))]).await;
    assert!(insert_summary_if_newer(&pool, conv, "S", ids[0], 10, &[], 0, None)
        .await
        .unwrap());
    let s = load_context(&pool, conv).await.unwrap().summary.unwrap();
    assert!(s.retained_message_ids.is_empty());
}

#[tokio::test]
async fn has_no_messages_is_true_only_for_a_conversation_with_no_rows() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1").await.unwrap();
    assert!(has_no_messages(&pool, conv).await.unwrap());
    append_message(&pool, conv, "user", &serde_json::json!("hi"), None).await.unwrap();
    assert!(!has_no_messages(&pool, conv).await.unwrap());
    let other = load_or_create_conversation(&pool, "chan-1", "C-2").await.unwrap();
    assert!(has_no_messages(&pool, other).await.unwrap(), "per conversation");
}

async fn text_of(pool: &PgPool, id: i64) -> serde_json::Value {
    sqlx::query_scalar("SELECT content FROM message WHERE id = $1").bind(id).fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn finish_assistant_rows_restores_rows_and_inserts_the_final_row_in_one_step() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1").await.unwrap();
    let tool_use = serde_json::json!([{"type": "tool_use", "id": "c1", "name": "t", "input": {}}]);
    let held = append_message(&pool, conv, "assistant", &tool_use, Some(7)).await.unwrap();
    let full = serde_json::json!([{"type": "text", "text": "before"}, {"type": "tool_use", "id": "c1", "name": "t", "input": {}}]);
    let final_content = serde_json::json!([{"type": "text", "text": "after"}]);
    let id = finish_assistant_rows(&pool, conv, &[(held, full.clone())], &final_content, Some(42), None, None).await.unwrap();
    assert_eq!(text_of(&pool, held).await, full, "the held row has its text block back");
    assert_eq!(text_of(&pool, id).await, final_content);
    let (role, pt): (String, Option<i32>) = sqlx::query_as("SELECT role, prompt_tokens FROM message WHERE id = $1").bind(id).fetch_one(&pool).await.unwrap();
    assert_eq!((role.as_str(), pt), ("assistant", Some(42)));
    assert!(id > held, "the final row is inserted after the held one");
    // no restores: only the final row is inserted (the redaction path)
    let id2 = finish_assistant_rows(&pool, conv, &[], &final_content, None, None, None).await.unwrap();
    assert!(id2 > id);
    assert_eq!(text_of(&pool, held).await, full, "untouched");
}

#[tokio::test]
async fn finish_assistant_rows_scopes_the_update_to_the_conversation_and_the_assistant_role() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let a = load_or_create_conversation(&pool, "chan-1", "A").await.unwrap();
    let b = load_or_create_conversation(&pool, "chan-1", "B").await.unwrap();
    let orig = serde_json::json!([{"type": "tool_use", "id": "x", "name": "t", "input": {}}]);
    let in_b = append_message(&pool, b, "assistant", &orig, None).await.unwrap();
    let tool_row = append_message(&pool, a, "tool", &serde_json::json!([{"type": "tool_result", "tool_use_id": "x", "content": "r"}]), None).await.unwrap();
    let tool_before = text_of(&pool, tool_row).await;
    let overwrite = serde_json::json!([{"type": "text", "text": "OVERWRITE"}]);
    finish_assistant_rows(&pool, a, &[(in_b, overwrite.clone()), (tool_row, overwrite.clone())], &serde_json::json!([]), None, None, None).await.unwrap();
    assert_eq!(text_of(&pool, in_b).await, orig, "another conversation's row is not touched");
    assert_eq!(text_of(&pool, tool_row).await, tool_before, "a non-assistant row is not touched");
}

#[tokio::test]
async fn finish_assistant_rows_tolerates_an_erased_row() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1").await.unwrap();
    let id = finish_assistant_rows(&pool, conv, &[(9_999_999, serde_json::json!([{"type": "text", "text": "gone"}]))], &serde_json::json!([{"type": "text", "text": "ok"}]), None, None, None)
        .await
        .expect("a row erased meanwhile updates zero rows and is not an error");
    assert_eq!(text_of(&pool, id).await, serde_json::json!([{"type": "text", "text": "ok"}]));
}

#[tokio::test]
async fn finish_assistant_rows_rolls_both_steps_back_when_the_insert_fails() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1").await.unwrap();
    let orig = serde_json::json!([{"type": "tool_use", "id": "c1", "name": "t", "input": {}}]);
    let held = append_message(&pool, conv, "assistant", &orig, None).await.unwrap();
    // a trigger that refuses exactly the final row below
    sqlx::query("CREATE FUNCTION boom() RETURNS trigger AS $$ BEGIN RAISE EXCEPTION 'boom'; END; $$ LANGUAGE plpgsql").execute(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER boom_trg BEFORE INSERT ON message FOR EACH ROW WHEN (NEW.content::text LIKE '%BOOM%') EXECUTE FUNCTION boom()").execute(&pool).await.unwrap();
    let restored = serde_json::json!([{"type": "text", "text": "restored"}]);
    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM message").fetch_one(&pool).await.unwrap();
    let err = finish_assistant_rows(&pool, conv, &[(held, restored)], &serde_json::json!([{"type": "text", "text": "BOOM"}]), None, None, None).await;
    assert!(err.is_err());
    assert_eq!(text_of(&pool, held).await, orig, "the restore was rolled back with the failed insert");
    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM message").fetch_one(&pool).await.unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn finish_assistant_rows_scrubs_nul_bytes_like_append_message() {
    let (pool, _c) = test_pool().await;
    seed_channel_instance(&pool, "chan-1").await;
    let conv = load_or_create_conversation(&pool, "chan-1", "C-1").await.unwrap();
    let held = append_message(&pool, conv, "assistant", &serde_json::json!([]), None).await.unwrap();
    let nul = serde_json::json!([{"type": "text", "text": "a\u{0}b"}]);
    let id = finish_assistant_rows(&pool, conv, &[(held, nul.clone())], &nul, None, None, None).await.expect("a NUL in a hook's replacement must not fail the turn");
    let want = serde_json::json!([{"type": "text", "text": "a\u{FFFD}b"}]);
    assert_eq!(text_of(&pool, id).await, want);
    assert_eq!(text_of(&pool, held).await, want);
}
