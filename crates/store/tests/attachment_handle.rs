//! Attachment handles (docs/specs/2026-10-28-v2-attachment-handles.md A1, 4.1): derived from `blob.sha256`, resolved only
//! inside ONE conversation through `message_attachment` JOIN `message`.
use kubeclaw_store::attachment::{insert_blob, store_outbound_attachments, NewOutboundBlob};
use kubeclaw_store::attachment_handle::{handle_for, list, resolve, resolve_summary, ResolveError, LIST_MAX};
use kubeclaw_store::conversation::{
    append_message, append_user_message_with_attachments, erase, load_or_create_conversation,
    ConversationId,
};
use sqlx::PgPool;

async fn pool_with_instances(ids: &[&str]) -> (PgPool, kubeclaw_test_support::Guard) {
    let (pool, g) = kubeclaw_test_support::fresh_db().await;
    for id in ids {
        kubeclaw_test_support::fixtures::insert_channel(&pool, id, "none").await;
    }
    (pool, g)
}

/// A 64-hex sha256 starting with `prefix`, padded with `fill`.
fn sha(prefix: &str, fill: char) -> String {
    let mut s = prefix.to_string();
    while s.len() < 64 {
        s.push(fill);
    }
    s
}

/// Stores the blob and sends one user message carrying it (a `kubeclaw_attachment` block, like `persist_user_row`).
async fn send(
    pool: &PgPool,
    conv: ConversationId,
    instance: &str,
    sha256: &str,
    name: &str,
    mime: &str,
    bytes: &[u8],
) -> i64 {
    insert_blob(pool, instance, sha256, mime, bytes.len() as i64, bytes).await.unwrap();
    let content = serde_json::json!([
        {"type": "text", "text": "see"},
        {"type": "kubeclaw_attachment", "sha256": sha256, "mime": mime, "size": bytes.len(), "name": name},
    ]);
    append_user_message_with_attachments(pool, conv, &content, instance, &[sha256.to_string()], None)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_handle_resolves_in_a_later_turn_to_the_exact_bytes_mime_name_and_sending_message() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let s = sha("0123456789ab", 'c');
    let m1 = send(&pool, conv, "chan-a", &s, "report.pdf", "application/pdf", b"%PDF-one").await;
    // Later turns: plain text rows after the attachment message.
    for t in ["next", "and next"] {
        append_message(&pool, conv, "user", &serde_json::json!(t), None).await.unwrap();
    }
    assert_eq!(handle_for(&s), "att_0123456789ab");
    let row = resolve(&pool, conv, "att_0123456789ab").await.unwrap();
    assert_eq!(row.bytes, b"%PDF-one");
    assert_eq!(row.summary.handle, "att_0123456789ab");
    assert_eq!(row.summary.sha256, s);
    assert_eq!(row.summary.channel_instance_id, "chan-a");
    assert_eq!(row.summary.mime, "application/pdf");
    assert_eq!(row.summary.size, 8);
    assert_eq!(row.summary.name.as_deref(), Some("report.pdf"));
    assert_eq!(row.summary.message_id, m1);
}

#[tokio::test]
async fn a_file_re_sent_in_one_conversation_is_one_row_with_the_latest_sends_name_and_is_not_ambiguous() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let s = sha("aaaaaaaaaaaa", '1');
    let first = send(&pool, conv, "chan-a", &s, "old.png", "image/png", b"png").await;
    let second = send(&pool, conv, "chan-a", &s, "new.png", "image/png", b"png").await;
    assert!(second > first);
    let row = resolve(&pool, conv, &handle_for(&s)).await.expect("one distinct sha256 is not ambiguous");
    assert_eq!((row.summary.name.as_deref(), row.summary.message_id), (Some("new.png"), second));
    let listed = list(&pool, conv, 50).await.unwrap();
    assert_eq!(listed.len(), 1, "a file sent twice is listed once: {listed:?}");
    assert_eq!(listed[0].name.as_deref(), Some("new.png"));
}

#[tokio::test]
async fn two_distinct_blobs_sharing_a_prefix_are_ambiguous_in_one_conversation_and_fine_apart() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let both = load_or_create_conversation(&pool, "chan-a", "both").await.unwrap();
    let alone = load_or_create_conversation(&pool, "chan-a", "alone").await.unwrap();
    let x = sha("ab12cd34ef56", '0');
    let y = sha("ab12cd34ef56", '1');
    assert_eq!(handle_for(&x), handle_for(&y), "constructed to collide");
    send(&pool, both, "chan-a", &x, "x.png", "image/png", b"x").await;
    send(&pool, both, "chan-a", &y, "y.png", "image/png", b"y").await;
    assert!(matches!(resolve(&pool, both, &handle_for(&x)).await, Err(ResolveError::Ambiguous)));
    // Control: the same handle in a conversation that only ever saw one of them resolves.
    send(&pool, alone, "chan-a", &x, "x.png", "image/png", b"x").await;
    let row = resolve(&pool, alone, &handle_for(&x)).await.unwrap();
    assert_eq!(row.summary.sha256, x);
}

#[tokio::test]
async fn a_handle_is_scoped_to_its_conversation_and_a_foreign_one_looks_exactly_like_an_unknown_one() {
    let (pool, _g) = pool_with_instances(&["chan-a", "chan-b"]).await;
    let a = load_or_create_conversation(&pool, "chan-a", "A").await.unwrap();
    let b = load_or_create_conversation(&pool, "chan-a", "B").await.unwrap();
    let c = load_or_create_conversation(&pool, "chan-a", "C").await.unwrap();
    let other_instance = load_or_create_conversation(&pool, "chan-b", "A").await.unwrap();
    let s = sha("feedfacecafe", '2');
    send(&pool, a, "chan-a", &s, "f.png", "image/png", b"shared").await;
    send(&pool, b, "chan-a", &s, "f.png", "image/png", b"shared").await; // the same blob, bound again
    let h = handle_for(&s);
    // Positive controls: both owners resolve it.
    assert!(resolve(&pool, a, &h).await.is_ok());
    assert!(resolve(&pool, b, &h).await.is_ok());
    // Never bound to C, to another instance's conversation, or by a blob-table-only existence.
    assert!(matches!(resolve(&pool, c, &h).await, Err(ResolveError::NotFound)));
    assert!(matches!(resolve(&pool, other_instance, &h).await, Err(ResolveError::NotFound)));
    let unknown = resolve(&pool, a, "att_000000000000").await;
    assert!(matches!(unknown, Err(ResolveError::NotFound)), "foreign and unknown are one error");
    // The same sha256 under ANOTHER instance's own blob row is that instance's, not ours.
    insert_blob(&pool, "chan-b", &s, "image/png", 5, b"other").await.unwrap();
    assert!(matches!(resolve(&pool, c, &h).await, Err(ResolveError::NotFound)));
    assert_eq!(resolve(&pool, a, &h).await.unwrap().bytes, b"shared");
}

#[tokio::test]
async fn a_malformed_handle_is_not_found_never_an_error_and_a_well_formed_one_still_works() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let s = sha("0123456789ab", 'd');
    send(&pool, conv, "chan-a", &s, "a.png", "image/png", b"abc").await;
    let long = format!("att_{}", "0".repeat(10_000));
    let bad: Vec<String> = vec![
        "".into(),
        "att_".into(),
        "att_0123456789a".into(),            // 11 hex
        "att_0123456789abc".into(),          // 13 hex
        "ATT_0123456789ab".into(),           // wrong prefix case
        "att_0123456789AB".into(),           // uppercase hex
        "att_0123456789xz".into(),           // non-hex
        "xxx_0123456789ab".into(),           // wrong prefix
        "att_../../etc/pas".into(),
        "att_0123456789ab\n".into(),
        "att_0123456789a\0".into(),
        format!("att_{}", "é".repeat(6)),    // 12 bytes, not hex
        long,
    ];
    for h in &bad {
        assert!(
            matches!(resolve(&pool, conv, h).await, Err(ResolveError::NotFound)),
            "{h:?} must be NotFound"
        );
    }
    assert!(resolve(&pool, conv, "att_0123456789ab").await.is_ok(), "control: the real one resolves");
}

#[tokio::test]
async fn list_is_newest_first_deduplicated_capped_and_empty_when_there_are_none() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let empty = load_or_create_conversation(&pool, "chan-a", "empty").await.unwrap();
    assert!(list(&pool, empty, 50).await.unwrap().is_empty());
    let (s1, s2, s3) = (sha("111111111111", 'a'), sha("222222222222", 'a'), sha("333333333333", 'a'));
    send(&pool, conv, "chan-a", &s1, "one.png", "image/png", b"1").await;
    send(&pool, conv, "chan-a", &s2, "two.png", "image/png", b"2").await;
    send(&pool, conv, "chan-a", &s3, "three.png", "image/png", b"3").await;
    send(&pool, conv, "chan-a", &s1, "one-again.png", "image/png", b"1").await; // re-sent last
    let all = list(&pool, conv, 50).await.unwrap();
    let names: Vec<_> = all.iter().map(|r| r.name.clone().unwrap()).collect();
    assert_eq!(names, ["one-again.png", "three.png", "two.png"], "newest send first, one row per file");
    assert_eq!(all[0].handle, handle_for(&s1));
    let two = list(&pool, conv, 2).await.unwrap();
    assert_eq!(two.len(), 2);
    assert_eq!(two[1].name.as_deref(), Some("three.png"));
}

#[tokio::test]
async fn list_clamps_the_limit_to_zero_and_the_cap() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    for i in 0..=LIST_MAX {
        let s = sha(&format!("{i:012x}"), 'b');
        send(&pool, conv, "chan-a", &s, "f.png", "image/png", &[i as u8]).await;
    }
    assert_eq!(list(&pool, conv, LIST_MAX).await.unwrap().len(), LIST_MAX as usize, "51 blobs, capped at LIST_MAX");
    assert_eq!(list(&pool, conv, 1000).await.unwrap().len(), LIST_MAX as usize, "an oversized limit is clamped");
    assert_eq!(list(&pool, conv, 1).await.unwrap().len(), 1, "control: a small limit is honoured");
    assert!(list(&pool, conv, -5).await.unwrap().is_empty(), "a negative limit clamps to zero");
}

#[tokio::test]
async fn erasing_the_conversation_removes_the_handle() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let s = sha("0a0b0c0d0e0f", '4');
    send(&pool, conv, "chan-a", &s, "a.png", "image/png", b"abc").await;
    assert!(resolve(&pool, conv, &handle_for(&s)).await.is_ok(), "control: resolvable before");
    erase(&pool, "chan-a", "room").await.unwrap().expect("existed");
    assert!(matches!(resolve(&pool, conv, &handle_for(&s)).await, Err(ResolveError::NotFound)));
    assert!(list(&pool, conv, 50).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_assistant_sent_file_is_resolvable_with_no_name() {
    use sha2::Digest;
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let bytes = b"\x89PNG-from-a-tool".to_vec();
    let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
    let msg = append_message(&pool, conv, "assistant", &serde_json::json!([{"type": "text", "text": "here"}]), None)
        .await
        .unwrap();
    store_outbound_attachments(
        &pool,
        "chan-a",
        msg,
        &[NewOutboundBlob { sha256: &digest, mime: "image/png", bytes: &bytes }], None,
    )
    .await
    .unwrap();
    let row = resolve(&pool, conv, &handle_for(&digest)).await.unwrap();
    assert_eq!((row.summary.name, row.summary.message_id, row.bytes), (None, msg, bytes));
}

#[tokio::test]
async fn resolve_summary_is_resolve_without_the_bytes_and_shares_its_errors() {
    let (pool, _g) = pool_with_instances(&["chan-a"]).await;
    let conv = load_or_create_conversation(&pool, "chan-a", "room").await.unwrap();
    let other = load_or_create_conversation(&pool, "chan-a", "other-room").await.unwrap();
    let s = sha("0123456789ab", 'c');
    send(&pool, conv, "chan-a", &s, "report.pdf", "application/pdf", b"%PDF-one").await;
    let full = resolve(&pool, conv, "att_0123456789ab").await.unwrap();
    let sum = resolve_summary(&pool, conv, "att_0123456789ab").await.unwrap();
    assert_eq!(sum, full.summary, "the same summary, no bytes");
    // a 6 MiB blob (migration 0059) reports its size without the caller ever holding the bytes
    let big = sha("fedcba987654", 'd');
    let bytes = vec![5u8; 6 * 1024 * 1024];
    send(&pool, conv, "chan-a", &big, "big.pdf", "application/pdf", &bytes).await;
    let sum = resolve_summary(&pool, conv, &handle_for(&big)).await.unwrap();
    assert_eq!((sum.size, sum.name.as_deref()), (6 * 1024 * 1024, Some("big.pdf")));
    // the errors are resolve's: malformed, unknown, another conversation, ambiguous
    for bad in ["nope", "att_ffffffffffff", "ATT_0123456789AB"] {
        assert!(matches!(resolve_summary(&pool, conv, bad).await, Err(ResolveError::NotFound)), "{bad}");
    }
    assert!(matches!(resolve_summary(&pool, other, "att_0123456789ab").await, Err(ResolveError::NotFound)));
    send(&pool, conv, "chan-a", &sha("0123456789ab", 'e'), "twin.pdf", "application/pdf", b"%PDF-two").await;
    assert!(matches!(resolve_summary(&pool, conv, "att_0123456789ab").await, Err(ResolveError::Ambiguous)));
    assert!(matches!(resolve(&pool, conv, "att_0123456789ab").await, Err(ResolveError::Ambiguous)), "resolve agrees (control)");
}
