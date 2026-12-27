//! Retained attachment text, store half (docs/specs/2026-11-08-v2-retained-attachment-text.md D1, D10, D11, D13, sections 5, 6, 7.1, 12):
//! the column, the bind, the newest-binding-with-text read, and the proof that erase, retraction and blob GC remove the text with
//! the binding row. Real Postgres via the shared fixture.
use kubeclaw_store::attachment::{insert_blob, sweep_orphaned_blobs, RetainedPart, RetainedText};
use kubeclaw_store::attachment_handle::{handle_for, resolve_summary, retained_for_shas};
use kubeclaw_store::conversation::{
    append_user_row, erase, erase_by_id, load_or_create_conversation, retract_message, ConversationId, NewUserRow, RetractOutcome,
};
use kubeclaw_store::PrincipalId;
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;

async fn world() -> (PgPool, kubeclaw_test_support::Guard, ConversationId) {
    let (pool, g) = kubeclaw_test_support::fresh_db_with(PgPoolOptions::new().max_connections(8)).await;
    insert_channel(&pool, "chan", "none").await;
    let conv = load_or_create_conversation(&pool, "chan", "ref-1").await.unwrap();
    (pool, g, conv)
}

fn sha(c: char) -> String {
    c.to_string().repeat(64)
}

/// Stores the blob `c` (3 bytes) for `chan` and returns its sha256.
async fn blob(pool: &PgPool, c: char) -> String {
    let s = sha(c);
    insert_blob(pool, "chan", &s, "application/pdf", 3, b"abc").await.unwrap();
    s
}

fn rt(ord: usize, parts: &[(&str, &str)]) -> RetainedText {
    RetainedText { ord, parts: parts.iter().map(|(by, text)| RetainedPart { by: by.to_string(), text: text.to_string() }).collect() }
}

fn parts(items: &[(&str, &str)]) -> Vec<RetainedPart> {
    rt(0, items).parts
}

/// One user row carrying `shas` as `kubeclaw_attachment` blocks (one per entry, in order), through the real `append_user_row`.
async fn send(pool: &PgPool, conv: ConversationId, conv_ref: &str, shas: &[String], retained: &[RetainedText], nid: Option<&str>) -> i64 {
    let mut blocks = vec![json!({"type": "text", "text": "see"})];
    blocks.extend(
        shas.iter()
            .map(|s| json!({"type": "kubeclaw_attachment", "sha256": s, "mime": "application/pdf", "size": 3, "name": "f.pdf"})),
    );
    let content = json!(blocks);
    append_user_row(
        pool,
        NewUserRow {
            conversation: conv,
            instance: "chan",
            conversation_ref: conv_ref,
            content: &content,
            attachment_shas: shas,
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: nid,
            retained,
        },
    )
    .await
    .unwrap()
}

/// `(ord, retained)` of every binding of `message_id`, by ord.
async fn column(pool: &PgPool, message_id: i64) -> Vec<(i32, Option<Value>)> {
    sqlx::query_as("SELECT ord, retained FROM message_attachment WHERE message_id = $1 ORDER BY ord")
        .bind(message_id)
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---------- migration and bind ----------

#[tokio::test]
async fn migration_0065_adds_the_nullable_column_with_no_default() {
    let (pool, _g, _conv) = world().await;
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT column_name::text, data_type::text, is_nullable::text, column_default::text FROM information_schema.columns \
         WHERE table_name = 'message_attachment' AND column_name = 'retained'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows, vec![("retained".to_string(), "jsonb".to_string(), "YES".to_string(), None)]);
}

#[tokio::test]
async fn bind_attachments_retained_writes_the_column_for_the_matching_ord_only() {
    let (pool, _g, conv) = world().await;
    let shas = vec![blob(&pool, 'a').await, blob(&pool, 'b').await, blob(&pool, 'c').await];
    let id = send(&pool, conv, "ref-1", &shas, &[rt(0, &[("ex", "zero")]), rt(2, &[("ex", "two"), ("fx", "two-b")])], None).await;
    assert_eq!(
        column(&pool, id).await,
        vec![
            (0, Some(json!([{"by": "ex", "text": "zero"}]))),
            (1, None),
            (2, Some(json!([{"by": "ex", "text": "two"}, {"by": "fx", "text": "two-b"}]))),
        ]
    );
}

#[tokio::test]
async fn bind_attachments_without_retained_leaves_the_column_null() {
    let (pool, _g, conv) = world().await;
    let shas = vec![blob(&pool, 'a').await, blob(&pool, 'b').await];
    // the unchanged signature, called directly in a transaction on a raw message row
    let mid: i64 = sqlx::query_scalar("INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id")
        .bind(conv.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    kubeclaw_store::attachment::bind_attachments(&mut tx, mid, "chan", &shas).await.unwrap();
    tx.commit().await.unwrap();
    assert_eq!(column(&pool, mid).await, vec![(0, None), (1, None)]);
    // and through the user-row path with an empty slice
    let id = send(&pool, conv, "ref-1", &shas, &[], None).await;
    assert_eq!(column(&pool, id).await, vec![(0, None), (1, None)]);
}

#[tokio::test]
async fn an_out_of_range_or_empty_retained_ord_is_ignored_and_does_not_fail_the_bind() {
    let (pool, _g, conv) = world().await;
    let shas = vec![blob(&pool, 'a').await];
    let id = send(&pool, conv, "ref-1", &shas, &[rt(5, &[("ex", "nowhere")]), rt(0, &[])], None).await;
    assert_eq!(column(&pool, id).await, vec![(0, None)], "an ord past the list is dropped, an empty parts list stores NULL, not []");
    // positive control: an in-range ord with the same shape of call is written
    let id2 = send(&pool, conv, "ref-1", &shas, &[rt(0, &[("ex", "here")])], None).await;
    assert_eq!(column(&pool, id2).await, vec![(0, Some(json!([{"by": "ex", "text": "here"}])))]);
}

// ---------- the read ----------

#[tokio::test]
async fn retained_for_shas_takes_the_newest_binding_with_text() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "older")])], None).await;
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "newer")])], None).await;
    let got = retained_for_shas(&pool, conv, &[s.clone()]).await.unwrap();
    assert_eq!(got.get(&s), Some(&parts(&[("ex", "newer")])));
    // two bindings of one blob INSIDE one message: ma.ord DESC breaks the tie deterministically
    let t = blob(&pool, 'b').await;
    send(&pool, conv, "ref-1", &[t.clone(), t.clone()], &[rt(0, &[("ex", "first")]), rt(1, &[("ex", "second")])], None).await;
    let got = retained_for_shas(&pool, conv, &[t.clone()]).await.unwrap();
    assert_eq!(got.get(&t), Some(&parts(&[("ex", "second")])));
    // a sha with no text is absent, an empty input is an empty map
    let none = blob(&pool, 'c').await;
    send(&pool, conv, "ref-1", &[none.clone()], &[], None).await;
    let got = retained_for_shas(&pool, conv, &[none.clone(), s.clone()]).await.unwrap();
    assert!(!got.contains_key(&none) && got.contains_key(&s));
    assert!(retained_for_shas(&pool, conv, &[]).await.unwrap().is_empty());
}

#[tokio::test]
async fn the_newest_binding_without_text_falls_back_to_an_older_one_that_has_text() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "from the first send")])], None).await;
    let second = send(&pool, conv, "ref-1", &[s.clone()], &[], None).await;
    // lookup (name, size, message) still reports the NEWEST binding...
    let summary = resolve_summary(&pool, conv, &handle_for(&s)).await.unwrap();
    assert_eq!(summary.message_id, second);
    // ...and the text still comes from the older one
    let got = retained_for_shas(&pool, conv, &[s.clone()]).await.unwrap();
    assert_eq!(got.get(&s), Some(&parts(&[("ex", "from the first send")])));
}

#[tokio::test]
async fn retained_text_in_another_conversation_is_invisible() {
    let (pool, _g, conv1) = world().await;
    let conv2 = load_or_create_conversation(&pool, "chan", "ref-2").await.unwrap();
    let s = blob(&pool, 'a').await;
    send(&pool, conv1, "ref-1", &[s.clone()], &[rt(0, &[("ex", "mine")])], None).await;
    send(&pool, conv2, "ref-2", &[s.clone()], &[], None).await;
    assert!(retained_for_shas(&pool, conv2, &[s.clone()]).await.unwrap().is_empty(), "the same blob, another conversation: no text");
    assert!(retained_for_shas(&pool, conv1, &[s.clone()]).await.unwrap().contains_key(&s), "control: its own conversation sees it");
}

#[tokio::test]
async fn rows_that_predate_migration_0065_read_no_text() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    let mid: i64 = sqlx::query_scalar("INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id")
        .bind(conv.0)
        .fetch_one(&pool)
        .await
        .unwrap();
    // an insert that names no new column, as an older coordinator does
    sqlx::query("INSERT INTO message_attachment (message_id, channel_instance_id, sha256, ord) VALUES ($1, 'chan', $2, 0)")
        .bind(mid)
        .bind(&s)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(column(&pool, mid).await, vec![(0, None)]);
    assert!(retained_for_shas(&pool, conv, &[s]).await.unwrap().is_empty());
}

// ---------- erase, retraction, GC (D1, D13, C10) ----------

#[tokio::test]
async fn erasing_a_conversation_removes_retained_text() {
    let (pool, _g, conv1) = world().await;
    let conv2 = load_or_create_conversation(&pool, "chan", "ref-2").await.unwrap();
    let s = blob(&pool, 'a').await;
    send(&pool, conv1, "ref-1", &[s.clone()], &[rt(0, &[("ex", "one")])], None).await;
    send(&pool, conv2, "ref-2", &[s.clone()], &[rt(0, &[("ex", "two")])], None).await;
    erase(&pool, "chan", "ref-1").await.unwrap().expect("erased");
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment WHERE retained IS NOT NULL").await, 1, "only the survivor's text is left");
    assert!(retained_for_shas(&pool, conv1, &[s.clone()]).await.unwrap().is_empty());
    assert_eq!(retained_for_shas(&pool, conv2, &[s.clone()]).await.unwrap().get(&s), Some(&parts(&[("ex", "two")])), "the other conversation keeps its own text");
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 1, "the blob survives while the second conversation references it");
    erase(&pool, "chan", "ref-2").await.unwrap().expect("erased");
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0, "and goes with the last reference");
}

#[tokio::test]
async fn erasing_by_id_each_owned_conversation_removes_all_retained_text() {
    // `user erase` loops erase_by_id over every owned conversation (user_routes.rs); do the same for two.
    let (pool, _g, conv1) = world().await;
    let conv2 = load_or_create_conversation(&pool, "chan", "ref-2").await.unwrap();
    let admin = insert_user(&pool, "adm", None, "active").await;
    let s = blob(&pool, 'a').await;
    send(&pool, conv1, "ref-1", &[s.clone()], &[rt(0, &[("ex", "secret derived text")])], None).await;
    send(&pool, conv2, "ref-2", &[s.clone()], &[rt(0, &[("ex", "more secret text")])], None).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment WHERE retained IS NOT NULL").await, 2, "control: both stored");
    for conv in [conv1, conv2] {
        erase_by_id(&pool, conv.0, PrincipalId(admin)).await.unwrap().expect("found");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0);
}

#[tokio::test]
async fn retracting_a_message_removes_its_retained_text() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    let id = send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "to be retracted")])], Some("n1")).await;
    assert!(retained_for_shas(&pool, conv, &[s.clone()]).await.unwrap().contains_key(&s), "control: stored");
    let out = retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, .. } if message_id == id), "{out:?}");
    assert!(column(&pool, id).await.is_empty(), "the binding rows are gone with their text");
    assert!(retained_for_shas(&pool, conv, &[s]).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_message_stored_already_retracted_keeps_no_text() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    assert_eq!(retract_message(&pool, "chan", "ref-1", "n1").await.unwrap(), RetractOutcome::Pending);
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "late")])], Some("n1")).await;
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 0, "tombstoned in the same transaction");
    assert!(retained_for_shas(&pool, conv, &[s]).await.unwrap().is_empty());
}

#[tokio::test]
async fn retraction_of_a_resend_leaves_text_retained_under_the_earlier_send() {
    let (pool, _g, conv) = world().await;
    let s = blob(&pool, 'a').await;
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "under the first send")])], Some("n1")).await;
    send(&pool, conv, "ref-1", &[s.clone()], &[rt(0, &[("ex", "under the second send")])], Some("n2")).await;
    let out = retract_message(&pool, "chan", "ref-1", "n2").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 0, .. }), "{out:?}");
    // D13, accepted: the earlier send's text is still returned for the handle
    assert_eq!(retained_for_shas(&pool, conv, &[s.clone()]).await.unwrap().get(&s), Some(&parts(&[("ex", "under the first send")])));
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 1);
}

#[tokio::test]
async fn blob_gc_after_the_last_binding_leaves_no_text_and_the_sweep_never_collects_a_blob_whose_binding_has_text() {
    let (pool, _g, conv) = world().await;
    // (1) tombstone then GC: nothing of the blob, the binding or the text remains
    let gone = blob(&pool, 'a').await;
    send(&pool, conv, "ref-1", &[gone.clone()], &[rt(0, &[("ex", "x")])], Some("n1")).await;
    let out = retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 1, .. }), "{out:?}");
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0);
    // (2) a blob whose binding carries text survives the public sweep even when it is old
    let kept = blob(&pool, 'b').await;
    send(&pool, conv, "ref-1", &[kept.clone()], &[rt(0, &[("ex", "y")])], None).await;
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'").execute(&pool).await.unwrap();
    assert_eq!(sweep_orphaned_blobs(&pool).await.unwrap(), 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 1);
    assert!(retained_for_shas(&pool, conv, &[kept.clone()]).await.unwrap().contains_key(&kept));
    // positive control: an old blob with no binding IS collected, so the sweep above could have removed one
    let orphan = blob(&pool, 'c').await;
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 = $1").bind(&orphan).execute(&pool).await.unwrap();
    assert_eq!(sweep_orphaned_blobs(&pool).await.unwrap(), 1);
}
