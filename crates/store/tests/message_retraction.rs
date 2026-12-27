//! Conversation context, store half (docs/specs/2026-10-30-v2-conversation-context.md): the persisted kind, retraction, pending
//! retractions, the placeholder readers and erasure. Real Postgres via the shared fixture.
use kubeclaw_store::attachment::insert_blob;
use kubeclaw_store::conversation::{
    append_message, append_user_row, erase, erase_by_id, history_page, insert_summary_if_newer, load_context, load_message,
    load_or_create_conversation, purge_pending_retractions, record_kind, retract_message, valid_native_message_id,
    valid_retraction_ref, ConversationId, NewUserRow, RetractOutcome,
    MAX_NATIVE_MESSAGE_ID_BYTES, MAX_RETRACTION_REF_BYTES, RETRACTED_PLACEHOLDER,
};
use kubeclaw_store::task::{self, CreateOutcome, NewTask};
use kubeclaw_store::{PrincipalId, ReplyLevel};
use kubeclaw_test_support::fixtures::{insert_channel, insert_user};
use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use std::time::Duration;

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
    assert!(insert_summary_if_newer(&pool, conv, "S1", a, 1, &[], 0, None).await.unwrap());
    // a tombstone elsewhere bumped the epoch after the caller read it
    sqlx::query("UPDATE conversation SET retraction_epoch = retraction_epoch + 1 WHERE id = $1").bind(conv.0).execute(&pool).await.unwrap();
    assert!(
        !insert_summary_if_newer(&pool, conv, "S2-stale", b, 1, &[], 0, None).await.unwrap(),
        "computed at epoch 0 but the conversation is at epoch 1: discarded, not an error"
    );
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM conversation_summary WHERE conversation_id = $1").bind(conv.0).fetch_one(&pool).await.unwrap();
    assert_eq!(n, 1, "the stale summary was not written");
    assert!(insert_summary_if_newer(&pool, conv, "S2", b, 1, &[], 1, None).await.unwrap(), "recomputed at epoch 1 it lands");
    // a caller bug (a covers_through from another conversation) is still an Err, never masked by the epoch discard
    let other = load_or_create_conversation(&pool, "chan", "ref-2").await.unwrap();
    let foreign = append_message(&pool, other, "user", &serde_json::json!("x"), None).await.unwrap();
    assert!(insert_summary_if_newer(&pool, conv, "bad", foreign, 1, &[], 99, None).await.is_err());
}

// ---------- fixtures ----------

/// A user row with the adapter's native id (raw INSERT: the persist path is Task 7).
pub(crate) async fn user_row(pool: &PgPool, conv: ConversationId, text: &str, nid: Option<&str>) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'user', $2, $3) RETURNING id",
    )
    .bind(conv.0)
    .bind(serde_json::json!(text))
    .bind(nid)
    .fetch_one(pool)
    .await
    .unwrap()
}

pub(crate) fn sha(c: char) -> String {
    c.to_string().repeat(64)
}

/// A user row carrying one attachment `sha` (blob stored, bound in the same transaction), with native id `nid`.
pub(crate) async fn attachment_row(pool: &PgPool, conv: ConversationId, sha256: &str, nid: &str) -> i64 {
    insert_blob(pool, "chan", sha256, "image/png", 3, b"abc").await.unwrap();
    let content = serde_json::json!([
        {"type": "text", "text": "see"},
        {"type": "kubeclaw_attachment", "sha256": sha256, "mime": "image/png", "size": 3}
    ]);
    let id = kubeclaw_store::conversation::append_user_message_with_attachments(
        pool, conv, &content, "chan", &[sha256.to_string()], None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE message SET native_message_id = $2 WHERE id = $1").bind(id).bind(nid).execute(pool).await.unwrap();
    id
}

pub(crate) async fn row_state(pool: &PgPool, id: i64) -> (serde_json::Value, bool, Option<String>) {
    sqlx::query_as("SELECT content, retracted_at IS NOT NULL, native_message_id FROM message WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

pub(crate) async fn epoch(pool: &PgPool, conv: ConversationId) -> i32 {
    sqlx::query_scalar("SELECT retraction_epoch FROM conversation WHERE id = $1").bind(conv.0).fetch_one(pool).await.unwrap()
}

/// (resource, verb, reason, via, principal, verdict) of every retraction audit row, oldest first.
pub(crate) async fn audit(pool: &PgPool) -> Vec<(String, String, String, Option<String>, Option<uuid::Uuid>, String)> {
    sqlx::query_as(
        "SELECT resource, verb, reason, via, principal, verdict FROM authz_audit \
         WHERE reason IN ('message_retracted', 'retraction_pending', 'retraction_ignored') ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .unwrap()
}

pub(crate) async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

// ---------- tombstone semantics ----------

#[tokio::test]
async fn retract_message_tombstones_in_place_and_keeps_the_row() {
    let (pool, _g, conv) = world().await;
    let keep = user_row(&pool, conv, "keep me", Some("n-keep")).await;
    let id = user_row(&pool, conv, "the secret text", Some("n1")).await;
    let outcome = retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert_eq!(
        outcome,
        RetractOutcome::Tombstoned { conversation: conv, message_id: id, summaries_deleted: 0, blobs_deleted: 0 }
    );
    let (content, retracted, nid) = row_state(&pool, id).await;
    assert_eq!((content, retracted, nid.as_deref()), (serde_json::json!(""), true, Some("n1")), "emptied in place, id kept");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM message WHERE id = {id}")).await, 1, "the row is never deleted");
    let (c2, r2, _) = row_state(&pool, keep).await;
    assert_eq!((c2, r2), (serde_json::json!("keep me"), false), "another row is untouched");
    assert_eq!(epoch(&pool, conv).await, 1, "every tombstone bumps the epoch");
}

#[tokio::test]
async fn retract_message_deletes_bindings_and_only_unreferenced_blobs() {
    let (pool, _g, conv) = world().await;
    let (shared, only) = (sha('a'), sha('b'));
    let m1 = attachment_row(&pool, conv, &shared, "n1").await;
    // m2 shares blob `shared` (a second binding of the same content-addressed blob)
    let m2 = attachment_row(&pool, conv, &shared, "n2").await;
    let m3 = attachment_row(&pool, conv, &only, "n3").await;
    let out = retract_message(&pool, "chan", "ref-1", "n3").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, blobs_deleted: 1, .. } if message_id == m3), "{out:?}");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM message_attachment WHERE message_id = {m3}")).await, 0, "bindings deleted");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM blob WHERE sha256 = '{only}'")).await, 0, "an unreferenced blob is deleted");
    // the shared blob survives the first retraction (m2 still binds it) and goes with the last one
    let out = retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, blobs_deleted: 0, .. } if message_id == m1), "{out:?}");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM blob WHERE sha256 = '{shared}'")).await, 1, "still referenced by m2");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM message_attachment WHERE message_id = {m2}")).await, 1);
    let out = retract_message(&pool, "chan", "ref-1", "n2").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 1, .. }), "{out:?}");
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0);
}

#[tokio::test]
async fn retract_message_deletes_every_covering_summary_and_bumps_the_epoch() {
    let (pool, _g, conv) = world().await;
    let r: Vec<i64> = {
        let mut v = Vec::new();
        for i in 1..=5 {
            v.push(user_row(&pool, conv, &format!("row {i}"), Some(&format!("n{i}"))).await);
        }
        v
    };
    assert!(insert_summary_if_newer(&pool, conv, "S-a covers r2", r[1], 1, &[], 0, None).await.unwrap());
    assert!(insert_summary_if_newer(&pool, conv, "S-b covers r4", r[3], 1, &[], 0, None).await.unwrap());
    // r3 (index 2) is covered by S-b only
    let out = retract_message(&pool, "chan", "ref-1", "n3").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { summaries_deleted: 1, .. }), "{out:?}");
    let left: Vec<String> = sqlx::query_scalar("SELECT content FROM conversation_summary WHERE conversation_id = $1 ORDER BY id")
        .bind(conv.0).fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec!["S-a covers r2".to_string()], "the older summary (covering less than the row) is untouched");
    assert_eq!(epoch(&pool, conv).await, 1);
    // load_context now loads the surviving summary plus every later row, now containing the tombstone
    let ctxw = load_context(&pool, conv).await.unwrap();
    assert_eq!(ctxw.summary.as_ref().map(|s| s.content.as_str()), Some("S-a covers r2"));
    assert_eq!(ctxw.messages.iter().map(|m| m.id).collect::<Vec<_>>(), vec![r[2], r[3], r[4]]);
    assert_eq!(ctxw.messages[0].content, serde_json::json!(RETRACTED_PLACEHOLDER));
    assert_eq!(ctxw.retraction_epoch, 1);
}

#[tokio::test]
async fn retract_of_an_uncovered_row_bumps_the_epoch_and_deletes_no_summary() {
    let (pool, _g, conv) = world().await;
    let a = user_row(&pool, conv, "a", Some("n1")).await;
    user_row(&pool, conv, "b", Some("n2")).await;
    user_row(&pool, conv, "c", Some("n3")).await;
    assert!(insert_summary_if_newer(&pool, conv, "S covers a", a, 1, &[], 0, None).await.unwrap());
    let out = retract_message(&pool, "chan", "ref-1", "n3").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { summaries_deleted: 0, .. }), "{out:?}");
    assert_eq!(count(&pool, "SELECT count(*) FROM conversation_summary").await, 1);
    assert_eq!(epoch(&pool, conv).await, 1, "an uncovered tombstone still bumps the epoch (an in-flight summary may cover it)");
}

#[tokio::test]
async fn retract_picks_the_newest_non_retracted_row_when_an_id_is_reused() {
    let (pool, _g, conv) = world().await;
    let first = user_row(&pool, conv, "first", Some("dup")).await;
    let second = user_row(&pool, conv, "second", Some("dup")).await;
    let out = retract_message(&pool, "chan", "ref-1", "dup").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, .. } if message_id == second), "newest first: {out:?}");
    assert!(!row_state(&pool, first).await.1, "the older row is untouched by the first retraction");
    let out = retract_message(&pool, "chan", "ref-1", "dup").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, .. } if message_id == first), "then the next newest: {out:?}");
    let out = retract_message(&pool, "chan", "ref-1", "dup").await.unwrap();
    assert_eq!(out, RetractOutcome::Ignored, "both are retracted: a third one is a resend and leaves no pending row");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 0);
}

#[tokio::test]
async fn a_resent_retraction_of_a_tombstoned_message_is_ignored_and_leaves_no_pending_row() {
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "hello", Some("m1")).await;
    let out = retract_message(&pool, "chan", "ref-1", "m1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { .. }), "{out:?}");
    assert_eq!(retract_message(&pool, "chan", "ref-1", "m1").await.unwrap(), RetractOutcome::Ignored);
    assert_eq!(
        count(&pool, "SELECT count(*) FROM pending_retraction WHERE channel_instance_id = 'chan' AND conversation_ref = 'ref-1' AND native_message_id = 'm1'").await,
        0
    );
    let reasons: Vec<String> = audit(&pool).await.into_iter().map(|r| r.2).collect();
    assert_eq!(reasons, vec!["message_retracted", "retraction_ignored"]);
    // the regression: a later message that reuses the id must not be tombstoned by a pending row the resend armed
    let again = persist(&pool, conv, "a reused id", Some("m1")).await;
    let (content, retracted, _) = row_state(&pool, again).await;
    assert_eq!((content, retracted), (serde_json::json!("a reused id"), false));
}

#[tokio::test]
async fn retract_with_an_empty_oversize_or_nul_id_or_ref_is_ignored_and_audited() {
    let (pool, _g, conv) = world().await;
    let id = user_row(&pool, conv, "stays", Some("ok")).await;
    // control: 256 bytes is valid (no stored row has it, so it is merely pending)
    assert!(valid_native_message_id(&"x".repeat(MAX_NATIVE_MESSAGE_ID_BYTES)));
    assert_eq!(retract_message(&pool, "chan", "ref-1", &"x".repeat(256)).await.unwrap(), RetractOutcome::Pending);
    // control: a 512-byte ref is valid too (the coordinator's own Inbound bound); only 513 is refused
    assert!(valid_retraction_ref(&"r".repeat(MAX_RETRACTION_REF_BYTES)));
    assert_eq!(retract_message(&pool, "chan", &"r".repeat(512), "ok").await.unwrap(), RetractOutcome::Pending);
    let before = audit(&pool).await.len();
    for (r, n) in [
        ("ref-1", ""),
        ("ref-1", &*"x".repeat(257)),
        ("ref-1", "a\0b"),
        ("", "ok"),
        (&*"r".repeat(513), "ok"), // would otherwise be an INSERT error in the pending primary key
        ("a\0b", "ok"),
    ] {
        assert_eq!(retract_message(&pool, "chan", r, n).await.unwrap(), RetractOutcome::Ignored, "ref {r:?} id len {}", n.len());
    }
    let rows = audit(&pool).await;
    assert_eq!(rows.len() - before, 6, "one audit row per ignored frame");
    for (resource, verb, reason, via, principal, verdict) in &rows[before..] {
        assert_eq!((resource.as_str(), verb.as_str(), reason.as_str()), ("channel_instance:chan", "admin", "retraction_ignored"));
        assert_eq!((via.as_deref(), *principal, verdict.as_str()), (Some("channel:chan"), None, "allow"));
    }
    assert!(!row_state(&pool, id).await.1, "nothing was retracted");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 2, "only the two valid controls (256-byte id, 512-byte ref) left a pending row");
    assert_eq!(epoch(&pool, conv).await, 0);
}

#[tokio::test]
async fn retract_before_the_message_records_a_pending_row_and_audits_it() {
    let (pool, _g, conv) = world().await;
    // no conversation for this ref at all: the audit resource is the instance
    assert_eq!(retract_message(&pool, "chan", "ghost-ref", "n9").await.unwrap(), RetractOutcome::Pending);
    // a conversation with no such row: the audit resource is the conversation
    assert_eq!(retract_message(&pool, "chan", "ref-1", "n8").await.unwrap(), RetractOutcome::Pending);
    let rows = audit(&pool).await;
    assert_eq!(rows[0].0, "channel_instance:chan");
    assert_eq!(rows[1].0, format!("conversation:{}", conv.0));
    assert!(rows.iter().all(|r| r.2 == "retraction_pending"));
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 2);
    // a repeated frame is one row (the primary key), not two
    retract_message(&pool, "chan", "ref-1", "n8").await.unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 2);
    assert_eq!(epoch(&pool, conv).await, 0, "a pending retraction changes nothing stored");
}

#[tokio::test]
async fn retract_from_another_instance_has_no_effect_on_this_instance() {
    let (pool, _g, conv) = world().await;
    insert_channel(&pool, "chan2", "none").await;
    let id = user_row(&pool, conv, "chan's message", Some("n1")).await;
    // chan2 has no conversation "ref-1": the lookup is by the SESSION's instance, so this finds nothing
    assert_eq!(retract_message(&pool, "chan2", "ref-1", "n1").await.unwrap(), RetractOutcome::Pending);
    assert!(!row_state(&pool, id).await.1, "chan's row is untouched");
    assert_eq!(epoch(&pool, conv).await, 0);
    let owner: String = sqlx::query_scalar("SELECT channel_instance_id FROM pending_retraction").fetch_one(&pool).await.unwrap();
    assert_eq!(owner, "chan2", "the harmless pending row lives under the session's own instance");
    // positive control: the right instance does tombstone it
    assert!(matches!(retract_message(&pool, "chan", "ref-1", "n1").await.unwrap(), RetractOutcome::Tombstoned { .. }));
}

#[tokio::test]
async fn retract_racing_a_conversation_erase_is_ignored_not_an_error() {
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "secret", Some("n1")).await;
    // An erase (which does NOT take the messages advisory lock) holds the conversation row mid-delete.
    let mut erase = pool.begin().await.unwrap();
    sqlx::query("DELETE FROM conversation WHERE id = $1").bind(conv.0).execute(&mut *erase).await.unwrap();
    let p2 = pool.clone();
    let task = tokio::spawn(async move { retract_message(&p2, "chan", "ref-1", "n1").await });
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!task.is_finished(), "step 3 saw the row; step 5's FOR UPDATE waits on the erase");
    erase.commit().await.unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task).await.expect("no hang").unwrap().unwrap();
    assert_eq!(outcome, RetractOutcome::Ignored, "the conversation vanished: ignored, never an UPDATE by id outside the lock");
    let rows = audit(&pool).await;
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].0.as_str(), rows[0].2.as_str()), ("channel_instance:chan", "retraction_ignored"));
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 0);
}

#[tokio::test]
async fn audit_rows_never_carry_the_ref_the_native_id_or_the_content() {
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "TOPSECRET-CONTENT", Some("native-id-77")).await;
    retract_message(&pool, "chan", "ref-1", "native-id-77").await.unwrap();
    retract_message(&pool, "chan", "ref-1", "later-id-88").await.unwrap();
    retract_message(&pool, "chan", "ref-1", "").await.unwrap();
    let all: Vec<(String, String)> = sqlx::query_as("SELECT resource, reason FROM authz_audit").fetch_all(&pool).await.unwrap();
    let joined = format!("{all:?}");
    for needle in ["ref-1", "native-id-77", "later-id-88", "TOPSECRET"] {
        assert!(!joined.contains(needle), "{needle} leaked into the audit: {joined}");
    }
    let reasons: Vec<String> = audit(&pool).await.into_iter().map(|r| r.2).collect();
    assert_eq!(reasons, vec!["message_retracted", "retraction_pending", "retraction_ignored"]);
}

// ---------- what the model, read_message and History see ----------

#[tokio::test]
async fn load_context_and_load_message_render_the_placeholder() {
    let (pool, _g, conv) = world().await;
    let kept = user_row(&pool, conv, "visible", Some("n0")).await;
    let gone = user_row(&pool, conv, "hidden", Some("n1")).await;
    let reply = append_message(&pool, conv, "assistant", &serde_json::json!([{"type": "text", "text": "an answer"}]), None).await.unwrap();
    retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    let ctxw = load_context(&pool, conv).await.unwrap();
    let by_id = |id: i64| ctxw.messages.iter().find(|m| m.id == id).unwrap().content.clone();
    assert_eq!(by_id(kept), serde_json::json!("visible"), "control: an ordinary row is unchanged");
    assert_eq!(by_id(gone), serde_json::json!(RETRACTED_PLACEHOLDER));
    assert_eq!(by_id(reply), serde_json::json!([{"type": "text", "text": "an answer"}]), "assistant rows are never altered");
    let m = load_message(&pool, conv, gone).await.unwrap().unwrap();
    assert_eq!(m.content, serde_json::json!(RETRACTED_PLACEHOLDER), "read_message serves the placeholder too");
    assert_eq!(load_message(&pool, conv, kept).await.unwrap().unwrap().content, serde_json::json!("visible"));
}

#[tokio::test]
async fn history_page_omits_retracted_rows() {
    let (pool, _g, conv) = world().await;
    let a = user_row(&pool, conv, "first", Some("n1")).await;
    let b = user_row(&pool, conv, "second", Some("n2")).await;
    let c = user_row(&pool, conv, "third", Some("n3")).await;
    retract_message(&pool, "chan", "ref-1", "n2").await.unwrap();
    let (rows, more) = history_page(&pool, "chan", "ref-1", None, 10, ReplyLevel::Narrated).await.unwrap().unwrap();
    assert_eq!(rows.iter().map(|r| r.id).collect::<Vec<_>>(), vec![c, a], "newest first, the tombstone absent");
    assert!(!more);
    // the cursor is unaffected: paging with limit 1 walks c, then a (skipping b), and reports more correctly
    let (p1, more1) = history_page(&pool, "chan", "ref-1", None, 1, ReplyLevel::Narrated).await.unwrap().unwrap();
    assert_eq!((p1[0].id, more1), (c, true));
    let (p2, more2) = history_page(&pool, "chan", "ref-1", Some(c), 1, ReplyLevel::Narrated).await.unwrap().unwrap();
    assert_eq!((p2[0].id, more2), (a, false), "b (retracted) is skipped, not a hole in the page");
    // Red under a "delete the row" implementation: the tombstone is omitted from History but must still be stored.
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM message WHERE id = {b}")).await, 1, "omitted from History, not deleted");
}

// ---------- spec 7.4: only user rows are targets; the blob predicate ----------

/// A running JOB row of tool `scan` for a fresh user in (chan, ref-1), as the start sequence writes it.
async fn running_job(pool: &PgPool, conv: ConversationId) -> uuid::Uuid {
    let principal = PrincipalId(insert_user(pool, "task-owner", None, "active").await);
    let id = uuid::Uuid::new_v4();
    let ext = task::job_external_id(id);
    match task::create_task(
        pool,
        &NewTask {
            scope_from: None,
            budget: None,
            max_running_per_principal: kubeclaw_store::task::MAX_RUNNING_TASKS_PER_PRINCIPAL,
            chain_depth: 0,
            source: "job",
            id: Some(id),
            global_cap: Some(1000),
            capability: "scan",
            external_id: &ext,
            principal,
            channel_instance: "chan",
            conversation_ref: "ref-1",
            conversation_id: conv.0,
            origin_turn_id: "t1",
            description: "background tool x",
            deadline_seconds: 3600,
            refuse: None,
            origin_tool: None,
            parent: None,
        },
    )
    .await
    .unwrap()
    {
        CreateOutcome::Created(r) => r.id.0,
        other => panic!("{other:?}"),
    }
}

/// Spec A3. A blob a task still holds as its finished output (delivery 'none'/'pending') survives a tombstone; the same content with no
/// holder is deleted. RED if `NOT_HELD_BY_TASK_OUTPUT` is dropped from the tombstone's blob delete (first assertion).
#[tokio::test]
async fn retract_keeps_a_blob_a_pending_task_output_still_holds() {
    let (pool, _g, conv) = world().await;
    let (held, free) = (sha('c'), sha('d'));
    attachment_row(&pool, conv, &held, "n1").await;
    attachment_row(&pool, conv, &free, "n2").await;
    let job = running_job(&pool, conv).await;
    sqlx::query("UPDATE task SET output_sha256 = $2, output_size = 3 WHERE id = $1").bind(job).bind(&held).execute(&pool).await.unwrap();
    let out = retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 0, .. }), "the task still holds it: {out:?}");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM blob WHERE sha256 = '{held}'")).await, 1, "the held blob survives");
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 1, "the binding of n1 is gone; only n2's remains");
    // control: no holder, same shape of message -> the blob goes
    let out = retract_message(&pool, "chan", "ref-1", "n2").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { blobs_deleted: 1, .. }), "{out:?}");
    assert_eq!(count(&pool, &format!("SELECT count(*) FROM blob WHERE sha256 = '{free}'")).await, 0);
}

/// Spec 7.4: only `role = 'user'` rows are ever targets. An assistant or tool row that happens to carry the id (a group-injection row,
/// an output-bound row, a notice) is not tombstoned: the retraction parks as pending, nothing else changes. RED if the `role = 'user'`
/// filter is dropped from the lookup.
#[tokio::test]
async fn retract_never_targets_a_non_user_row_even_with_the_same_native_id() {
    let (pool, _g, conv) = world().await;
    let asst: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'assistant', '[{\"type\":\"text\",\"text\":\"a\"}]'::jsonb, 'dup') RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let tool: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content, native_message_id) VALUES ($1, 'tool', '[{\"type\":\"tool_result\",\"tool_use_id\":\"x\",\"content\":\"t\",\"is_error\":false}]'::jsonb, 'dup') RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(retract_message(&pool, "chan", "ref-1", "dup").await.unwrap(), RetractOutcome::Pending, "no USER row matches");
    for id in [asst, tool] {
        assert!(!row_state(&pool, id).await.1, "row {id} untouched");
    }
    assert_eq!(epoch(&pool, conv).await, 0);
    // control: the same id on a user row IS the target (and the others stay untouched)
    let user = user_row(&pool, conv, "mine", Some("dup")).await;
    let out = retract_message(&pool, "chan", "ref-1", "dup").await.unwrap();
    assert!(matches!(out, RetractOutcome::Tombstoned { message_id, .. } if message_id == user), "{out:?}");
    assert!(!row_state(&pool, asst).await.1 && !row_state(&pool, tool).await.1);
}

// ---------- the append path ----------

pub(crate) async fn persist(pool: &PgPool, conv: ConversationId, text: &str, nid: Option<&str>) -> i64 {
    append_user_row(
        pool,
        NewUserRow {
            conversation: conv,
            instance: "chan",
            conversation_ref: "ref-1",
            content: &serde_json::json!(text),
            attachment_shas: &[],
            native_identity: Some("U1"),
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: nid,
            retained: &[],
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn persist_stores_the_native_id_and_an_invalid_one_as_null() {
    let (pool, _g, conv) = world().await;
    let a = persist(&pool, conv, "with id", Some("n1")).await;
    let b = persist(&pool, conv, "no id", None).await;
    let c = persist(&pool, conv, "empty id", Some("")).await;
    let d = persist(&pool, conv, "oversize id", Some(&"x".repeat(257))).await;
    let e = persist(&pool, conv, "nul id", Some("a\0b")).await;
    assert_eq!(row_state(&pool, a).await, (serde_json::json!("with id"), false, Some("n1".to_string())));
    for id in [b, c, d, e] {
        let (content, retracted, nid) = row_state(&pool, id).await;
        assert!(!retracted && nid.is_none(), "row {id}: stored with a NULL id, message kept: {content}");
    }
    let who: Option<String> = sqlx::query_scalar("SELECT native_identity FROM message WHERE id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(who.as_deref(), Some("U1"), "native_identity is still recorded beside it");
    let role: String = sqlx::query_scalar("SELECT role FROM message WHERE id = $1").bind(a).fetch_one(&pool).await.unwrap();
    assert_eq!(role, "user");
}

#[tokio::test]
async fn a_valid_id_with_an_invalid_ref_stores_the_id_and_takes_no_lock_and_consumes_nothing() {
    let (pool, _g, conv) = world().await;
    retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    // A NUL in the ref would make the advisory-lock key statement fail if it were taken: success proves no lock was attempted.
    for bad_ref in ["", "a\0b", &"r".repeat(513)] {
        let id = append_user_row(
            &pool,
            NewUserRow {
                conversation: conv,
                instance: "chan",
                conversation_ref: bad_ref,
                content: &serde_json::json!("kept"),
                attachment_shas: &[],
                native_identity: None,
                anonymous_inbound: false,
                sender_principal: None,
                native_message_id: Some("n1"),
                retained: &[],
            },
        )
        .await
        .unwrap();
        assert_eq!(row_state(&pool, id).await, (serde_json::json!("kept"), false, Some("n1".to_string())), "id stored, not tombstoned");
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 1, "the pending row was not consumed");
    assert_eq!(epoch(&pool, conv).await, 0);
}

#[tokio::test]
async fn retract_before_the_message_records_a_pending_row_and_persist_consumes_it_once() {
    let (pool, _g, conv) = world().await;
    assert_eq!(retract_message(&pool, "chan", "ref-1", "n1").await.unwrap(), RetractOutcome::Pending);
    let id = persist(&pool, conv, "arrives after its own retraction", Some("n1")).await;
    let (content, retracted, nid) = row_state(&pool, id).await;
    assert_eq!((content, retracted, nid.as_deref()), (serde_json::json!(""), true, Some("n1")), "stored already tombstoned");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 0, "consumed");
    assert_eq!(epoch(&pool, conv).await, 1, "the matched persist bumped the epoch like any tombstone");
    let reasons: Vec<String> = audit(&pool).await.into_iter().map(|r| r.2).collect();
    assert_eq!(reasons, vec!["retraction_pending", "message_retracted"]);
    let rows = audit(&pool).await;
    assert_eq!(rows[1].0, format!("conversation:{}", conv.0));
    // exactly one match: a later message that reuses the id is a plain insert
    let again = persist(&pool, conv, "a reused id", Some("n1")).await;
    assert_eq!(row_state(&pool, again).await.1, false, "the pending row was consumed by the first match only");
}

#[tokio::test]
async fn a_matched_pending_persist_deletes_attachment_bindings_and_unreferenced_blobs() {
    let (pool, _g, conv) = world().await;
    let s = sha('c');
    retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    insert_blob(&pool, "chan", &s, "image/png", 3, b"abc").await.unwrap();
    let content = serde_json::json!([{"type": "text", "text": "see"}, {"type": "kubeclaw_attachment", "sha256": s, "mime": "image/png", "size": 3}]);
    let id = append_user_row(
        &pool,
        NewUserRow {
            conversation: conv,
            instance: "chan",
            conversation_ref: "ref-1",
            content: &content,
            attachment_shas: &[s.clone()],
            native_identity: None,
            anonymous_inbound: false,
            sender_principal: None,
            native_message_id: Some("n1"),
            retained: &[],
        },
    )
    .await
    .unwrap();
    assert!(row_state(&pool, id).await.1);
    assert_eq!(count(&pool, "SELECT count(*) FROM message_attachment").await, 0, "bindings deleted in the same transaction");
    assert_eq!(count(&pool, "SELECT count(*) FROM blob").await, 0, "the unreferenced blob went with it");
}

#[tokio::test]
async fn persist_leaves_unrelated_pending_rows_alone() {
    let (pool, _g, conv) = world().await;
    retract_message(&pool, "chan", "ref-1", "other").await.unwrap();
    retract_message(&pool, "chan", "ref-9", "n1").await.unwrap(); // same id, different conversation
    let id = persist(&pool, conv, "plain", Some("n1")).await;
    assert!(!row_state(&pool, id).await.1, "no pending row for (chan, ref-1, n1): a plain insert");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 2);
    assert_eq!(epoch(&pool, conv).await, 0);
}

#[tokio::test]
async fn an_expired_pending_row_is_inert_and_purged() {
    let (pool, _g, conv) = world().await;
    sqlx::query("INSERT INTO pending_retraction (channel_instance_id, conversation_ref, native_message_id, created_at) VALUES ('chan', 'ref-1', 'n1', now() - interval '25 hours')")
        .execute(&pool).await.unwrap();
    let id = persist(&pool, conv, "too late", Some("n1")).await;
    assert!(!row_state(&pool, id).await.1, "an expired row never matches, even before the sweep ran");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 1, "the inert row is still there until purged");
    // a fresh row must survive the purge
    retract_message(&pool, "chan", "ref-1", "fresh").await.unwrap();
    assert_eq!(purge_pending_retractions(&pool).await.unwrap(), 1, "only the 25 h old row");
    let left: Vec<String> = sqlx::query_scalar("SELECT native_message_id FROM pending_retraction").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec!["fresh".to_string()]);
    assert_eq!(purge_pending_retractions(&pool).await.unwrap(), 0, "idempotent");
}

#[tokio::test]
async fn a_resent_retraction_refreshes_an_expired_pending_row() {
    let (pool, _g, conv) = world().await;
    sqlx::query("INSERT INTO pending_retraction (channel_instance_id, conversation_ref, native_message_id, created_at) VALUES ('chan', 'ref-1', 'n1', now() - interval '25 hours')")
        .execute(&pool).await.unwrap();
    assert_eq!(retract_message(&pool, "chan", "ref-1", "n1").await.unwrap(), RetractOutcome::Pending);
    let fresh: bool = sqlx::query_scalar("SELECT created_at > now() - interval '1 minute' FROM pending_retraction").fetch_one(&pool).await.unwrap();
    assert!(fresh, "ON CONFLICT refreshed the clock: the same frame is no longer inert");
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 1, "still one row");
    let id = persist(&pool, conv, "now it matches", Some("n1")).await;
    assert!(row_state(&pool, id).await.1);
}

// ---------- erasure ----------

#[tokio::test]
async fn erase_removes_pending_retractions_even_without_a_conversation_row() {
    let (pool, _g, conv) = world().await;
    retract_message(&pool, "chan", "no-such-conversation", "n1").await.unwrap();
    insert_channel(&pool, "chan2", "none").await;
    retract_message(&pool, "chan2", "no-such-conversation", "n1").await.unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 2);
    // the Ok(None) branch ("no such conversation") must still COMMIT the pending delete
    assert!(erase(&pool, "chan", "no-such-conversation").await.unwrap().is_none());
    let left: Vec<String> = sqlx::query_scalar("SELECT channel_instance_id FROM pending_retraction").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec!["chan2".to_string()], "scoped to the erasing instance");
    // with a conversation: counted, and removed together with it
    user_row(&pool, conv, "x", Some("n1")).await;
    retract_message(&pool, "chan", "ref-1", "later").await.unwrap();
    let counts = erase(&pool, "chan", "ref-1").await.unwrap().expect("erased");
    assert_eq!(counts.pending_retractions, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction WHERE channel_instance_id = 'chan'").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM conversation").await, 0);
}

#[tokio::test]
async fn an_admin_erase_by_id_removes_the_pending_rows_of_that_ref_too() {
    let (pool, _g, conv) = world().await;
    let admin = kubeclaw_test_support::fixtures::insert_user(&pool, "admin", None, "active").await;
    retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    let counts = erase_by_id(&pool, conv.0, kubeclaw_store::PrincipalId(admin)).await.unwrap().expect("erased");
    assert_eq!(counts.pending_retractions, 1);
    assert_eq!(count(&pool, "SELECT count(*) FROM pending_retraction").await, 0);
}

// ---------- channel output (docs/specs/2026-11-27-v2-channel-output.md O8, O9): History per reply mode, delivered_summary ----------

async fn assistant_row(pool: &PgPool, conv: ConversationId, content: serde_json::Value) -> i64 {
    append_message(pool, conv, "assistant", &content, None).await.unwrap()
}

async fn texts(pool: &PgPool, mode: ReplyLevel) -> Vec<(String, serde_json::Value)> {
    let (rows, _) = history_page(pool, "chan", "ref-1", None, 50, mode).await.unwrap().unwrap();
    rows.into_iter().rev().map(|r| (r.role, r.content)).collect()
}

#[tokio::test]
async fn history_page_filters_per_reply_mode() {
    use kubeclaw_store::conversation::set_delivered_summary;
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "question", None).await;
    // an interim call: narration text + tool_use; a tool-only call; a covered-Pass restored row (text + tool_use); a final row
    assistant_row(&pool, conv, serde_json::json!([{"type":"text","text":"let me look"},{"type":"tool_use","id":"a","name":"t","input":{}}])).await;
    assistant_row(&pool, conv, serde_json::json!([{"type":"tool_use","id":"b","name":"t","input":{}}])).await;
    let final_id = assistant_row(&pool, conv, serde_json::json!([{"type":"text","text":"the answer"}])).await;
    let legacy = assistant_row(&pool, conv, serde_json::json!("a plain string reply")).await;

    let narrated = texts(&pool, ReplyLevel::Narrated).await;
    assert_eq!(narrated.len(), 4, "narrated: the user row, the narration, the final and the string row: {narrated:?}");
    assert_eq!(narrated[1].1[0]["text"], "let me look");

    let fin = texts(&pool, ReplyLevel::Final).await;
    assert_eq!(
        fin.iter().map(|(r, c)| (r.as_str(), c.clone())).collect::<Vec<_>>(),
        vec![
            ("user", serde_json::json!("question")),
            ("assistant", serde_json::json!([{"type":"text","text":"the answer"}])),
            ("assistant", serde_json::json!("a plain string reply")),
        ],
        "final omits rows holding tool_use, text or not"
    );

    // summary: a final row with no delivered_summary is omitted (never its full text)
    let none = texts(&pool, ReplyLevel::Summary).await;
    assert_eq!(none, vec![("user".to_string(), serde_json::json!("question"))], "{none:?}");
    assert!(set_delivered_summary(&pool, conv, final_id, "short version", None).await.unwrap());
    let sum = texts(&pool, ReplyLevel::Summary).await;
    assert_eq!(
        sum,
        vec![
            ("user".to_string(), serde_json::json!("question")),
            ("assistant".to_string(), serde_json::json!("short version")),
        ]
    );
    // the summary is not visible in the other modes, and the stored content is untouched
    assert_eq!(texts(&pool, ReplyLevel::Final).await.len(), 3);
    assert_eq!(texts(&pool, ReplyLevel::Narrated).await[2].1, serde_json::json!([{"type":"text","text":"the answer"}]));
    // a user row, a wrong conversation or a non-assistant row is never given a summary
    assert!(!set_delivered_summary(&pool, conv, legacy + 100, "x", None).await.unwrap());
    let u = user_row(&pool, conv, "later", None).await;
    assert!(!set_delivered_summary(&pool, conv, u, "x", None).await.unwrap());
}

#[tokio::test]
async fn delivered_summary_is_cleared_by_tombstone_restore_and_gone_after_erase() {
    use kubeclaw_store::conversation::{finish_assistant_rows, set_delivered_summary};
    let (pool, _g, conv) = world().await;
    let summary = |id: i64| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT delivered_summary FROM message WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    // a covered turn's restore rewrites the held row's content: any summary it carried goes
    let held = assistant_row(&pool, conv, serde_json::json!([{"type":"tool_use","id":"a","name":"t","input":{}}])).await;
    assert!(set_delivered_summary(&pool, conv, held, "stale", None).await.unwrap());
    finish_assistant_rows(&pool, conv, &[(held, serde_json::json!([{"type":"text","text":"x"},{"type":"tool_use","id":"a","name":"t","input":{}}]))], &serde_json::json!([{"type":"text","text":"done"}]), None, None, None)
        .await
        .unwrap();
    assert_eq!(summary(held).await, None, "the restore clears delivered_summary");
    // the tombstone routine clears it too (forced onto a user row; the column is not otherwise reachable there)
    let u = user_row(&pool, conv, "secret", Some("n1")).await;
    sqlx::query("UPDATE message SET delivered_summary = 'leftover' WHERE id = $1").bind(u).execute(&pool).await.unwrap();
    retract_message(&pool, "chan", "ref-1", "n1").await.unwrap();
    assert_eq!(summary(u).await, None, "a tombstoned row keeps no summary");
    // erase deletes the rows, summaries with them
    let fin = assistant_row(&pool, conv, serde_json::json!([{"type":"text","text":"answer"}])).await;
    assert!(set_delivered_summary(&pool, conv, fin, "gist", None).await.unwrap());
    erase(&pool, "chan", "ref-1").await.unwrap().unwrap();
    assert_eq!(count(&pool, "SELECT count(*) FROM message WHERE delivered_summary IS NOT NULL").await, 0);
}

#[tokio::test]
async fn summary_history_shows_a_tool_only_final_row_that_has_a_summary() {
    use kubeclaw_store::conversation::set_delivered_summary;
    let (pool, _g, conv) = world().await;
    user_row(&pool, conv, "q", None).await;
    let id = assistant_row(&pool, conv, serde_json::json!([])).await;
    assert_eq!(texts(&pool, ReplyLevel::Summary).await.len(), 1, "no summary: omitted");
    set_delivered_summary(&pool, conv, id, "did things", None).await.unwrap();
    let got = texts(&pool, ReplyLevel::Summary).await;
    assert_eq!(got[1], ("assistant".to_string(), serde_json::json!("did things")));
    assert_eq!(texts(&pool, ReplyLevel::Final).await.len(), 1, "a text-less row is still not shown in final");
}

#[tokio::test]
async fn summary_history_pages_advance_across_filtered_rows() {
    use kubeclaw_store::conversation::set_delivered_summary;
    let (pool, _g, conv) = world().await;
    let mut summarised = vec![];
    for i in 0..3 {
        user_row(&pool, conv, &format!("q{i}"), None).await;
        assistant_row(&pool, conv, serde_json::json!([{"type":"text","text":"n"},{"type":"tool_use","id":"a","name":"t","input":{}}])).await;
        let f = assistant_row(&pool, conv, serde_json::json!([{"type":"text","text":"full"}])).await;
        set_delivered_summary(&pool, conv, f, &format!("s{i}"), None).await.unwrap();
        summarised.push(f);
    }
    let mut seen = vec![];
    let mut before = None;
    for _ in 0..10 {
        let (rows, more) = history_page(&pool, "chan", "ref-1", before, 2, ReplyLevel::Summary).await.unwrap().unwrap();
        seen.extend(rows.iter().map(|r| r.content.as_str().unwrap().to_string()));
        if !more {
            break;
        }
        before = Some(rows.last().unwrap().id);
    }
    assert_eq!(seen, ["s2", "q2", "s1", "q1", "s0", "q0"], "every kept row exactly once, interim rows skipped");
}
