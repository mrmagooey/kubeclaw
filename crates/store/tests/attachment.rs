//! Task 1 (docs/specs/2026-09-27-v2-attachments.md A1, A5, A6, A7):
//! blob storage, ownership lookup, message binding, orphan sweep.

use kubeclaw_store::attachment::{
    bind_attachments, delete_locked_orphans, fetch_blob_bytes, fetch_owned_blob, insert_blob,
    lock_orphan_batch, store_outbound_attachments, sweep_orphaned_blobs, sweep_orphaned_blobs_batch, BlobGone, NewOutboundBlob,
};
use kubeclaw_store::conversation::{
    append_message, append_user_message_with_attachments, load_or_create_conversation,
};
use sqlx::PgPool;

async fn test_pool() -> (PgPool, kubeclaw_test_support::Guard) {
    kubeclaw_test_support::fresh_db().await
}

async fn insert_channel(pool: &PgPool, id: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[tokio::test]
async fn insert_blob_dedupes_on_the_same_instance_and_sha256() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-dedupe").await;
    let first = insert_blob(&pool, "chan-dedupe", SHA_A, "image/png", 3, b"abc")
        .await
        .expect("first insert");
    // Positive control: distinguishable inputs so a bug that always
    // returned the FIRST insert's row (rather than genuinely deduping)
    // would be caught -- the second call's mime/size differ but must be
    // ignored in favor of the already-stored row (A3: dedupe by
    // (instance, sha256), not by the newly-presented metadata).
    let second = insert_blob(&pool, "chan-dedupe", SHA_A, "image/gif", 999, b"xyz")
        .await
        .expect("second insert (dedupe)");
    assert_eq!(first, second);
    assert_eq!(second.mime, "image/png");
    assert_eq!(second.size, 3);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM blob")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1, "a dedupe must not create a second row");
}

#[tokio::test]
async fn fetch_owned_blob_refuses_a_different_instance_control_the_owner_succeeds() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-owner").await;
    insert_channel(&pool, "chan-other").await;
    insert_blob(&pool, "chan-owner", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    assert!(fetch_owned_blob(&pool, "chan-other", SHA_A)
        .await
        .unwrap()
        .is_none());
    let owned = fetch_owned_blob(&pool, "chan-owner", SHA_A).await.unwrap();
    assert!(owned.is_some(), "the actual owner must still resolve it");
}

#[tokio::test]
async fn fetch_blob_bytes_returns_exactly_what_was_stored() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-bytes").await;
    insert_blob(&pool, "chan-bytes", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let bytes = fetch_blob_bytes(&pool, "chan-bytes", SHA_A).await.unwrap();
    assert_eq!(bytes, Some(b"abc".to_vec()));
    assert_eq!(
        fetch_blob_bytes(&pool, "chan-bytes", "not-a-real-sha")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn a_referenced_blob_survives_the_sweep_and_an_unreferenced_one_past_grace_is_swept() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-sweep").await;
    insert_blob(&pool, "chan-sweep", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let conv = load_or_create_conversation(&pool, "chan-sweep", "conv-1")
        .await
        .unwrap();
    let content = serde_json::json!([{"type": "kubeclaw_attachment", "sha256": SHA_A, "mime": "image/png", "size": 3}]);
    append_user_message_with_attachments(
        &pool,
        conv,
        &content,
        "chan-sweep",
        &[SHA_A.to_string()],
        None,
    )
    .await
    .unwrap();
    // Backdate created_at past the 1h grace so the sweep's age check
    // alone doesn't hide the reference check under test.
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 = $1")
        .bind(SHA_A)
        .execute(&pool)
        .await
        .unwrap();
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 0, "a still-referenced blob must not be swept");
    assert!(fetch_owned_blob(&pool, "chan-sweep", SHA_A)
        .await
        .unwrap()
        .is_some());

    // Delete the referencing message row directly in SQL -- standing in
    // for a future conversation-delete, since none exists yet (A7's own
    // honest retention statement) -- which cascades message_attachment
    // and frees the blob to be swept.
    sqlx::query("DELETE FROM message WHERE conversation_id = $1")
        .bind(conv.0)
        .execute(&pool)
        .await
        .unwrap();
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 1);
    assert!(fetch_owned_blob(&pool, "chan-sweep", SHA_A)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn the_orphan_sweep_respects_the_one_hour_grace() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-grace").await;
    insert_blob(&pool, "chan-grace", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    // Fresh, unreferenced upload -- must survive a sweep run immediately
    // after (the grace period for an upload never followed by an
    // inbound, A7).
    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 0);
    assert!(fetch_owned_blob(&pool, "chan-grace", SHA_A)
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn bind_attachments_records_ord_in_the_given_order() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-ord").await;
    insert_blob(&pool, "chan-ord", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let sha_b = "b".repeat(64);
    insert_blob(&pool, "chan-ord", &sha_b, "image/png", 3, b"def")
        .await
        .unwrap();
    let conv = load_or_create_conversation(&pool, "chan-ord", "conv-2")
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let message_id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&mut *tx)
    .await
    .unwrap();
    bind_attachments(
        &mut tx,
        message_id,
        "chan-ord",
        &[SHA_A.to_string(), sha_b.clone()],
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    let ords: Vec<(String, i32)> = sqlx::query_as(
        "SELECT sha256, ord FROM message_attachment WHERE message_id = $1 ORDER BY ord",
    )
    .bind(message_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(ords, vec![(SHA_A.to_string(), 0), (sha_b, 1)]);
}

/// Fix round 1 regression test: `bind_attachments` racing a blob that is
/// ALREADY gone by lock time (standing in for a `sweep_orphaned_blobs` that
/// won the race and deleted it first) must surface a distinguishable
/// `BlobGone`, not a bare FK-violation error, and must not leave a
/// `message_attachment` row behind. Positive control in the same test:
/// binding a still-live blob on the same message succeeds.
#[tokio::test]
async fn bind_attachments_returns_blob_gone_for_an_already_swept_blob_and_leaves_no_row() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-race").await;
    insert_blob(&pool, "chan-race", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let sha_b = "b".repeat(64);
    insert_blob(&pool, "chan-race", &sha_b, "image/png", 3, b"def")
        .await
        .unwrap();
    // Stand in for a sweep that already won the race against SHA_A: delete
    // its blob row directly (it has no message_attachment reference yet, so
    // this is exactly what sweep_orphaned_blobs would have done to it past
    // the grace period).
    sqlx::query("DELETE FROM blob WHERE channel_instance_id = $1 AND sha256 = $2")
        .bind("chan-race")
        .bind(SHA_A)
        .execute(&pool)
        .await
        .unwrap();

    let conv = load_or_create_conversation(&pool, "chan-race", "conv-3")
        .await
        .unwrap();
    // Inserted directly against the pool (committed immediately), not
    // inside either `bind_attachments` transaction below -- the first of
    // those two transactions gets rolled back, and a message row created
    // inside it would vanish along with it, invalidating the positive
    // control that reuses the same message_id afterward.
    let message_id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();
    let mut tx = pool.begin().await.unwrap();
    let err = bind_attachments(&mut tx, message_id, "chan-race", &[SHA_A.to_string()])
        .await
        .expect_err("binding an already-gone blob must fail, not silently succeed");
    assert!(
        err.downcast_ref::<BlobGone>().is_some(),
        "the error must be downcastable to the dedicated BlobGone type, got: {err:?}"
    );
    tx.rollback().await.unwrap();

    let rows: i64 =
        sqlx::query_scalar("SELECT count(*) FROM message_attachment WHERE message_id = $1")
            .bind(message_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        rows, 0,
        "a failed bind must leave no message_attachment row"
    );

    // Positive control: the same operation against the STILL-LIVE sha_b
    // succeeds.
    let mut tx = pool.begin().await.unwrap();
    bind_attachments(
        &mut tx,
        message_id,
        "chan-race",
        std::slice::from_ref(&sha_b),
    )
    .await
    .expect("binding a live blob must succeed");
    tx.commit().await.unwrap();
    let ords: Vec<(String,)> =
        sqlx::query_as("SELECT sha256 FROM message_attachment WHERE message_id = $1")
            .bind(message_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(ords, vec![(sha_b,)]);
}

/// Fix round 1 regression test: `insert_blob` never trusts a caller-claimed
/// `size` that disagrees with the actual byte length -- the stored (and
/// returned) size is always derived from `bytes.len()` via SQL
/// `octet_length(bytes)`, matching migration 0021's `CHECK (size =
/// octet_length(bytes))`. This is what keeps the 5 MiB ceiling CHECK honest
/// against a future caller (or a Task 2 streaming-reader bug) that computes
/// `size` and `bytes` inconsistently.
#[tokio::test]
async fn insert_blob_derives_size_from_the_actual_bytes_not_the_caller_claimed_value() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-size").await;
    // Deliberately wrong `size` (999) alongside 3 real bytes.
    let row = insert_blob(&pool, "chan-size", SHA_A, "image/png", 999, b"abc")
        .await
        .expect("insert_blob must not reject a mismatched size -- it derives its own");
    assert_eq!(
        row.size, 3,
        "stored size must be bytes.len(), never the caller's claimed size"
    );
    let stored: i64 = sqlx::query_scalar("SELECT size FROM blob WHERE sha256 = $1")
        .bind(SHA_A)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, 3);
}

/// Fix round 2 regression test: `bind_attachments` locks referenced blob
/// rows in a sorted, deduplicated order (to avoid a lock-ordering
/// deadlock against a concurrent bind of the same blobs in the opposite
/// order), but must still INSERT `message_attachment` rows in the
/// ORIGINAL caller-given order, `ord` included -- and a caller-given list
/// containing a repeated sha256 must still produce one row per list
/// position, not be silently deduplicated away by the internal lock pass.
/// This list is deliberately neither sorted nor deduplicated (`c, a, b,
/// a`) so a bug that let the lock pass's sorted/deduped copy leak into the
/// insert loop would be caught.
#[tokio::test]
async fn bind_attachments_inserts_in_the_original_order_even_with_duplicates_and_reversed_input() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-lockorder").await;
    let sha_c = "c".repeat(64);
    insert_blob(&pool, "chan-lockorder", SHA_A, "image/png", 3, b"abc")
        .await
        .unwrap();
    let sha_b = "b".repeat(64);
    insert_blob(&pool, "chan-lockorder", &sha_b, "image/png", 3, b"def")
        .await
        .unwrap();
    insert_blob(&pool, "chan-lockorder", &sha_c, "image/png", 3, b"ghi")
        .await
        .unwrap();

    let conv = load_or_create_conversation(&pool, "chan-lockorder", "conv-4")
        .await
        .unwrap();
    let message_id: i64 = sqlx::query_scalar(
        "INSERT INTO message (conversation_id, role, content) VALUES ($1, 'user', '[]'::jsonb) RETURNING id",
    )
    .bind(conv.0)
    .fetch_one(&pool)
    .await
    .unwrap();

    let given = vec![
        sha_c.clone(),
        SHA_A.to_string(),
        sha_b.clone(),
        SHA_A.to_string(),
    ];
    let mut tx = pool.begin().await.unwrap();
    bind_attachments(&mut tx, message_id, "chan-lockorder", &given)
        .await
        .expect("all four referenced blobs are live");
    tx.commit().await.unwrap();

    let ords: Vec<(String, i32)> = sqlx::query_as(
        "SELECT sha256, ord FROM message_attachment WHERE message_id = $1 ORDER BY ord",
    )
    .bind(message_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        ords,
        vec![
            (sha_c, 0),
            (SHA_A.to_string(), 1),
            (sha_b, 2),
            (SHA_A.to_string(), 3),
        ],
        "ord must track the ORIGINAL caller order, unaffected by the internal sorted lock order"
    );
}

/// Regression: a re-upload of identical bytes must refresh the GC clock.
/// Previously `ON CONFLICT DO NOTHING` kept the old `created_at`, so the
/// opportunistic sweep that runs right after an upload deleted the very
/// row the upload had just "stored".
#[tokio::test]
async fn re_uploading_an_old_unreferenced_blob_survives_the_sweep_that_follows() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-reup").await;
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for sha in [SHA_A, SHA_B] {
        insert_blob(&pool, "chan-reup", sha, "image/png", 3, b"abc")
            .await
            .unwrap();
    }
    // Both uploaded 2 h ago and never referenced.
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();

    // Only SHA_A is uploaded again (distinguishable metadata: the original
    // mime/size must still win).
    let again = insert_blob(&pool, "chan-reup", SHA_A, "image/gif", 999, b"xyz")
        .await
        .unwrap();
    assert_eq!(again.mime, "image/png");
    assert_eq!(again.size, 3);

    let swept = sweep_orphaned_blobs(&pool).await.unwrap();
    assert_eq!(swept, 1, "only the NOT re-uploaded stale blob is swept");
    assert!(
        fetch_owned_blob(&pool, "chan-reup", SHA_A)
            .await
            .unwrap()
            .is_some(),
        "the re-uploaded blob must survive the sweep"
    );
    assert!(
        fetch_owned_blob(&pool, "chan-reup", SHA_B)
            .await
            .unwrap()
            .is_none(),
        "control: a stale blob that was not re-uploaded is swept"
    );
    assert_eq!(
        fetch_blob_bytes(&pool, "chan-reup", SHA_A).await.unwrap(),
        Some(b"abc".to_vec()),
        "the stored bytes are not overwritten"
    );
}

fn sha(b: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(b))
}

/// An assistant message in a fresh conversation of `chan`, returning (conv, message id).
async fn assistant_message(
    pool: &PgPool,
    chan: &str,
) -> (kubeclaw_store::conversation::ConversationId, i64) {
    let conv = load_or_create_conversation(pool, chan, "conv-out")
        .await
        .unwrap();
    let id = append_message(
        pool,
        conv,
        "assistant",
        &serde_json::json!([{"type": "text", "text": "done"}]),
        None,
    )
    .await
    .unwrap();
    (conv, id)
}

#[tokio::test]
async fn outbound_attachments_are_stored_and_linked_in_order_and_survive_a_sweep() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-out").await;
    let (_conv, msg) = assistant_message(&pool, "chan-out").await;
    let rows = store_outbound_attachments(
        &pool,
        "chan-out",
        msg,
        &[
            NewOutboundBlob {
                sha256: &sha(b"abc"),
                mime: "image/png",
                bytes: b"abc",
            },
            NewOutboundBlob {
                sha256: &sha(b"hello"),
                mime: "text/plain",
                bytes: b"hello",
            },
        ], None,
    )
    .await
    .unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.sha256.as_str(), r.size))
            .collect::<Vec<_>>(),
        vec![(sha(b"abc").as_str(), 3), (sha(b"hello").as_str(), 5)]
    );
    let linked: Vec<(String, i32)> = sqlx::query_as(
        "SELECT sha256, ord FROM message_attachment WHERE message_id = $1 ORDER BY ord",
    )
    .bind(msg)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(linked, vec![(sha(b"abc"), 0), (sha(b"hello"), 1)]);

    // A sweep that is old enough to reap an UNLINKED blob must not touch these.
    // Positive control: an unlinked blob of the same age IS reaped.
    insert_blob(&pool, "chan-out", &"c".repeat(64), "image/png", 1, b"z")
        .await
        .unwrap();
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        sweep_orphaned_blobs(&pool).await.unwrap(),
        1,
        "only the unlinked control is swept"
    );
    assert!(fetch_owned_blob(&pool, "chan-out", &sha(b"abc"))
        .await
        .unwrap()
        .is_some());
    assert!(fetch_owned_blob(&pool, "chan-out", &sha(b"hello"))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn an_existing_blob_keeps_its_stored_mime_and_size() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-keep").await;
    insert_blob(&pool, "chan-keep", &sha(b"abc"), "image/png", 3, b"abc")
        .await
        .unwrap();
    let (_conv, msg) = assistant_message(&pool, "chan-keep").await;
    let rows = store_outbound_attachments(
        &pool,
        "chan-keep",
        msg,
        &[NewOutboundBlob {
            sha256: &sha(b"abc"),
            mime: "image/gif",
            bytes: b"abc",
        }], None,
    )
    .await
    .unwrap();
    assert_eq!(
        (rows[0].mime.as_str(), rows[0].size),
        ("image/png", 3),
        "A5: the stored row wins"
    );
}

#[tokio::test]
async fn a_deduped_row_with_a_disallowed_stored_mime_is_returned_as_octet_stream() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-mime").await;
    // Inbound earlier stored the same bytes under a mime outside the outbound allowlist.
    insert_blob(&pool, "chan-mime", &sha(b"abc"), "text/html", 3, b"abc")
        .await
        .unwrap();
    let (_conv, msg) = assistant_message(&pool, "chan-mime").await;
    let rows = store_outbound_attachments(
        &pool,
        "chan-mime",
        msg,
        &[NewOutboundBlob {
            sha256: &sha(b"abc"),
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await
    .unwrap();
    assert_eq!(
        rows[0].mime, "application/octet-stream",
        "the ref must not advertise a mime GET would not serve"
    );
    // Control: an allowed stored mime is returned unchanged.
    insert_blob(&pool, "chan-mime", &sha(b"xyz"), "image/png", 3, b"xyz")
        .await
        .unwrap();
    let (_conv2, msg2) = assistant_message(&pool, "chan-mime").await;
    let rows = store_outbound_attachments(
        &pool,
        "chan-mime",
        msg2,
        &[NewOutboundBlob {
            sha256: &sha(b"xyz"),
            mime: "image/png",
            bytes: b"xyz",
        }], None,
    )
    .await
    .unwrap();
    assert_eq!(rows[0].mime, "image/png");
}

#[tokio::test]
async fn a_failing_blob_rolls_the_whole_store_back_and_the_control_links() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-rb").await;
    let (_conv, msg) = assistant_message(&pool, "chan-rb").await;
    // 64 MiB + 1 violates the blob size CHECK (migration 0059): the second insert fails.
    let oversized = vec![7u8; 64 * 1024 * 1024 + 1];
    let err = store_outbound_attachments(
        &pool,
        "chan-rb",
        msg,
        &[
            NewOutboundBlob {
                sha256: &sha(b"abc"),
                mime: "image/png",
                bytes: b"abc",
            },
            NewOutboundBlob {
                sha256: &sha(&oversized),
                mime: "image/png",
                bytes: &oversized,
            },
        ], None,
    )
    .await;
    assert!(err.is_err());
    let blobs: i64 = sqlx::query_scalar("SELECT count(*) FROM blob")
        .fetch_one(&pool)
        .await
        .unwrap();
    let links: i64 = sqlx::query_scalar("SELECT count(*) FROM message_attachment")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        (blobs, links),
        (0, 0),
        "nothing from the failed call survives"
    );
    // Positive control: the same call without the poison blob stores and links.
    let ok = store_outbound_attachments(
        &pool,
        "chan-rb",
        msg,
        &[NewOutboundBlob {
            sha256: &sha(b"abc"),
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await
    .unwrap();
    assert_eq!(ok.len(), 1);
    let links: i64 = sqlx::query_scalar("SELECT count(*) FROM message_attachment")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(links, 1);
}

#[tokio::test]
async fn an_empty_batch_is_a_noop_and_deleting_the_conversation_frees_the_bytes() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-del").await;
    let (conv, msg) = assistant_message(&pool, "chan-del").await;
    assert!(store_outbound_attachments(&pool, "chan-del", msg, &[], None)
        .await
        .unwrap()
        .is_empty());
    store_outbound_attachments(
        &pool,
        "chan-del",
        msg,
        &[NewOutboundBlob {
            sha256: &sha(b"abc"),
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await
    .unwrap();
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        sweep_orphaned_blobs(&pool).await.unwrap(),
        0,
        "linked: kept"
    );
    sqlx::query("DELETE FROM conversation WHERE id = $1")
        .bind(conv.0)
        .execute(&pool)
        .await
        .unwrap();
    let links: i64 = sqlx::query_scalar("SELECT count(*) FROM message_attachment")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(links, 0, "the links cascade with the conversation");
    assert_eq!(
        sweep_orphaned_blobs(&pool).await.unwrap(),
        1,
        "the now-unreferenced bytes are reclaimed"
    );
}

#[tokio::test]
async fn a_disallowed_mime_a_wrong_hash_and_a_foreign_message_are_refused_and_nothing_is_stored() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-g").await;
    insert_channel(&pool, "chan-h").await;
    let (_c1, msg_g) = assistant_message(&pool, "chan-g").await;
    let (_c2, msg_h) = assistant_message(&pool, "chan-h").await;
    let good = sha(b"abc");
    let count = |t: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!("SELECT count(*) FROM {t}"))
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let bad_mime = store_outbound_attachments(
        &pool,
        "chan-g",
        msg_g,
        &[NewOutboundBlob {
            sha256: &good,
            mime: "text/html",
            bytes: b"abc",
        }], None,
    )
    .await;
    let bad_hash = store_outbound_attachments(
        &pool,
        "chan-g",
        msg_g,
        &[NewOutboundBlob {
            sha256: &"f".repeat(64),
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await;
    // chan-g's blob bound to chan-h's message.
    let foreign_msg = store_outbound_attachments(
        &pool,
        "chan-g",
        msg_h,
        &[NewOutboundBlob {
            sha256: &good,
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await;
    assert!(bad_mime.is_err() && bad_hash.is_err() && foreign_msg.is_err());
    assert_eq!(
        (count("blob").await, count("message_attachment").await),
        (0, 0)
    );
    // Positive control: the same blob on chan-g's own message stores.
    store_outbound_attachments(
        &pool,
        "chan-g",
        msg_g,
        &[NewOutboundBlob {
            sha256: &good,
            mime: "image/png",
            bytes: b"abc",
        }], None,
    )
    .await
    .unwrap();
    assert_eq!(
        (count("blob").await, count("message_attachment").await),
        (1, 1)
    );
}

#[tokio::test]
async fn migration_0059_raises_the_blob_ceiling_to_64_mib_and_keeps_the_other_checks() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-big").await;
    // 5 MiB + 1 used to be impossible; the exact new maximum is accepted
    let over_old = vec![1u8; 5 * 1024 * 1024 + 1];
    let row = insert_blob(&pool, "chan-big", &"b".repeat(64), "application/pdf", over_old.len() as i64, &over_old).await.unwrap();
    assert_eq!(row.size, 5 * 1024 * 1024 + 1);
    let max = vec![2u8; 67_108_864];
    let row = insert_blob(&pool, "chan-big", &"c".repeat(64), "application/pdf", max.len() as i64, &max).await.unwrap();
    assert_eq!(row.size, 67_108_864);
    // one byte more is the database's refusal (the hard maximum)
    let over = vec![3u8; 67_108_865];
    assert!(insert_blob(&pool, "chan-big", &"d".repeat(64), "application/pdf", over.len() as i64, &over).await.is_err());
    // zero bytes still fails `size > 0`, and the size = octet_length(bytes) CHECK still holds on a raw insert
    assert!(insert_blob(&pool, "chan-big", &"e".repeat(64), "image/png", 0, b"").await.is_err());
    let raw = sqlx::query("INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) VALUES ('chan-big', $1, 'image/png', 99, $2)")
        .bind("f".repeat(64))
        .bind(&b"abc"[..])
        .execute(&pool)
        .await;
    assert!(raw.is_err(), "size must equal octet_length(bytes)");
    let stored: i64 = sqlx::query_scalar("SELECT count(*) FROM blob").fetch_one(&pool).await.unwrap();
    assert_eq!(stored, 2, "only the two accepted blobs exist");
}

#[tokio::test]
async fn any_by_handle_attachment_hook_is_true_only_for_an_exact_true_on_on_attachment_in_either_spelling() {
    use kubeclaw_store::capability::any_by_handle_attachment_hook;
    let (pool, _c) = test_pool().await;
    assert!(!any_by_handle_attachment_hook(&pool).await.unwrap(), "no capability at all");
    let image = format!("img@sha256:{}", "a".repeat(64));
    let put = |name: &'static str, hooks: Vec<&'static str>, cfg: serde_json::Value| {
        let pool = pool.clone();
        let image = image.clone();
        async move {
            sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, hook_config) VALUES ($1, $2, 'http://x/mcp', '{}', $3, $4)")
                .bind(name).bind(image).bind(hooks).bind(cfg).execute(&pool).await.unwrap();
        }
    };
    let dotted = "kubeclaw.on_attachment";
    let slash = "kubeclaw/on_attachment";
    // none of these counts
    put("declared-no-flag", vec![dotted], serde_json::json!({})).await;
    put("flag-false", vec![dotted], serde_json::json!({dotted: {"by_handle": false}})).await;
    put("flag-string", vec![dotted], serde_json::json!({dotted: {"by_handle": "true"}})).await;
    put("flag-number", vec![dotted], serde_json::json!({dotted: {"by_handle": 1}})).await;
    put("flag-not-declared", vec![], serde_json::json!({dotted: {"by_handle": true}})).await;
    put("other-hook", vec!["kubeclaw.on_turn_pre"], serde_json::json!({"kubeclaw.on_turn_pre": {"by_handle": true}})).await;
    assert!(!any_by_handle_attachment_hook(&pool).await.unwrap());
    // the slash spelling counts (declared with either, configured under either)
    put("slash", vec![slash], serde_json::json!({slash: {"by_handle": true}})).await;
    assert!(any_by_handle_attachment_hook(&pool).await.unwrap());
    sqlx::query("DELETE FROM capability_manifest WHERE name = 'slash'").execute(&pool).await.unwrap();
    assert!(!any_by_handle_attachment_hook(&pool).await.unwrap());
    put("dotted", vec![dotted], serde_json::json!({dotted: {"by_handle": true}})).await;
    assert!(any_by_handle_attachment_hook(&pool).await.unwrap());
}

fn sha_n(n: usize) -> String {
    format!("{n:064x}")
}

async fn blob_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM blob").fetch_one(pool).await.unwrap()
}

#[tokio::test]
async fn the_batch_sweep_respects_the_limit_and_deletes_oldest_first() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-batch").await;
    for n in 1..=5usize {
        insert_blob(&pool, "chan-batch", &sha_n(n), "image/png", 3, b"abc").await.unwrap();
        // sha n is (n + 1) hours old: sha 5 is the oldest
        sqlx::query("UPDATE blob SET created_at = now() - make_interval(hours => $2) WHERE sha256 = $1")
            .bind(sha_n(n))
            .bind(n as i32 + 1)
            .execute(&pool)
            .await
            .unwrap();
    }
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 2).await.unwrap(), 2, "the limit is respected");
    assert_eq!(blob_count(&pool).await, 3);
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob ORDER BY sha256").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![sha_n(1), sha_n(2), sha_n(3)], "the two oldest went");
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 3);
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 0);
}

#[tokio::test]
async fn the_batch_sweep_keeps_referenced_and_young_blobs() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-keep").await;
    insert_blob(&pool, "chan-keep", SHA_A, "image/png", 3, b"abc").await.unwrap();
    insert_blob(&pool, "chan-keep", &sha_n(2), "image/png", 3, b"abc").await.unwrap();
    insert_blob(&pool, "chan-keep", &sha_n(3), "image/png", 3, b"abc").await.unwrap();
    let conv = load_or_create_conversation(&pool, "chan-keep", "conv-1").await.unwrap();
    let content = serde_json::json!([{"type": "kubeclaw_attachment", "sha256": SHA_A, "mime": "image/png", "size": 3}]);
    append_user_message_with_attachments(&pool, conv, &content, "chan-keep", &[SHA_A.to_string()], None).await.unwrap();
    // SHA_A (referenced) and sha 2 (orphan) are old; sha 3 (orphan) is young
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours' WHERE sha256 IN ($1, $2)")
        .bind(SHA_A)
        .bind(sha_n(2))
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 1, "only the old orphan");
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob ORDER BY sha256").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![sha_n(3), SHA_A.to_string()]);
}

#[tokio::test]
async fn the_batch_sweep_skips_a_row_another_transaction_holds() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-lock").await;
    for n in 1..=2usize {
        insert_blob(&pool, "chan-lock", &sha_n(n), "image/png", 3, b"abc").await.unwrap();
    }
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'").execute(&pool).await.unwrap();
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM blob WHERE sha256 = $1 FOR UPDATE").bind(sha_n(1)).fetch_all(&mut *holder).await.unwrap();
    // would block (then fail on the 2 s lock_timeout) without SKIP LOCKED
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 1, "the unlocked row went");
    holder.commit().await.unwrap();
    let left: Vec<String> = sqlx::query_scalar("SELECT sha256 FROM blob").fetch_all(&pool).await.unwrap();
    assert_eq!(left, vec![sha_n(1)], "the held row was skipped, not deleted");
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 1, "a later pass takes it");
}

/// M1: a bind that commits between the lock statement and the delete must not lose its blob to an FK error. The lock statement runs in
/// one transaction; its locks are let go (the stale key list stands for a snapshot that predates the bind); the bind commits; the
/// delete runs as a NEW statement and its `NOT EXISTS` sees the reference.
#[tokio::test]
async fn a_bind_committed_between_the_lock_and_the_delete_keeps_the_blob_and_raises_no_fk_error() {
    let (pool, _c) = test_pool().await;
    insert_channel(&pool, "chan-m1").await;
    insert_blob(&pool, "chan-m1", SHA_A, "image/png", 3, b"abc").await.unwrap();
    sqlx::query("UPDATE blob SET created_at = now() - interval '2 hours'").execute(&pool).await.unwrap();

    // Statement 1: the candidates are picked and locked.
    let mut first = pool.begin().await.unwrap();
    let keys = lock_orphan_batch(&mut first, 100).await.unwrap();
    assert_eq!(keys, vec![("chan-m1".to_string(), SHA_A.to_string())]);
    first.rollback().await.unwrap();

    // The bind commits now, after that snapshot.
    let conv = load_or_create_conversation(&pool, "chan-m1", "conv-m1").await.unwrap();
    let content = serde_json::json!([{"type": "kubeclaw_attachment", "sha256": SHA_A, "mime": "image/png", "size": 3}]);
    append_user_message_with_attachments(&pool, conv, &content, "chan-m1", &[SHA_A.to_string()], None).await.unwrap();

    // Statement 2, a new statement: it sees the bind. No FK error, nothing deleted.
    let mut second = pool.begin().await.unwrap();
    let n = delete_locked_orphans(&mut second, &keys).await.expect("no foreign key violation");
    second.commit().await.unwrap();
    assert_eq!(n, 0, "the now-referenced blob is not deleted");
    assert!(fetch_owned_blob(&pool, "chan-m1", SHA_A).await.unwrap().is_some(), "the blob survived");
    assert_eq!(sweep_orphaned_blobs_batch(&pool, 100).await.unwrap(), 0);
}
