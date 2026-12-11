//! Attachment blob storage (docs/specs/2026-09-27-v2-attachments.md A1,
//! A5, A6, A7). Content-addressed by `(channel_instance_id, sha256)`
//! (migration 0021) -- bytes never leave this module keyed any other way,
//! which is what makes `fetch_owned_blob`'s ownership check a single
//! indexed lookup rather than a join.

use sqlx::PgPool;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobRow {
    pub channel_instance_id: String,
    pub sha256: String,
    pub mime: String,
    pub size: i64,
}

/// One capability's retained text for one attachment (docs/specs/2026-11-08-v2-retained-attachment-text.md D1, D5): stored in
/// `message_attachment.retained` as an array of `{by, text}` in capability-name order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RetainedPart {
    pub by: String,
    pub text: String,
}

/// The retained parts for the attachment at `ord`, the position in the sha list given to [`bind_attachments_retained`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedText {
    pub ord: usize,
    pub parts: Vec<RetainedPart>,
}

/// The tolerant reader of `message_attachment.retained` (the lenient-readers convention of `hook_config_from_db`): a non-array is
/// empty and a member that is not an object with string `by` and `text` is skipped, each with a `warn` that never carries the value.
/// The writer ([`bind_attachments_retained`]) never produces anything else.
pub fn retained_from_db(value: &serde_json::Value) -> Vec<RetainedPart> {
    let Some(items) = value.as_array() else {
        tracing::warn!("stored message_attachment.retained is not an array; read as empty");
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match (item["by"].as_str(), item["text"].as_str()) {
            (Some(by), Some(text)) => Some(RetainedPart { by: by.to_string(), text: text.to_string() }),
            _ => {
                tracing::warn!("stored message_attachment.retained has a member without string by/text; skipped");
                None
            }
        })
        .collect()
}

/// A3/A5: computes nothing itself -- `mime`/`size`/`sha256`/`bytes` are
/// already the server's own measurements by the time this is called
/// (`crates/coordinator/src/blob.rs`'s streaming reader). Dedupes on
/// `(channel_instance_id, sha256)`: a second upload of bytes this
/// instance already stored is a dedupe: it keeps the stored bytes and
/// refreshes only the row's GC clock (`created_at`), and still returns the
/// ORIGINAL row's `mime`/`size` (A5: "the coordinator takes mime/size from its
/// own row"), never whatever the second call happened to present.
pub async fn insert_blob(
    pool: &PgPool,
    channel_instance_id: &str,
    sha256: &str,
    mime: &str,
    size: i64,
    bytes: &[u8],
) -> anyhow::Result<BlobRow> {
    // Fix round 1: `size` is intentionally never bound below -- the stored
    // size is always `octet_length(bytes)`, derived from what is actually
    // written, not trusted from the caller (a future caller, or a Task 2
    // streaming-reader bug, could otherwise claim an undersized `size` while
    // storing an oversized `bytes` value and sail past the 5 MiB ceiling
    // CHECK). Kept as a parameter for the interface contract Task 2/3 build
    // against; the one legitimate reason a caller's `size` can legitimately
    // disagree with `bytes.len()` is exactly the dedupe path this function
    // already handles (a stale re-presentation of an already-stored blob's
    // metadata), which this derivation makes moot rather than rejects.
    let _ = size;
    // A re-upload of already-stored bytes keeps the existing row's
    // mime/size/bytes (the update touches only `created_at`) but REFRESHES
    // the GC clock: with the old `created_at` a row first stored >1 h ago
    // (and still unreferenced) was deletable by the next sweep right after it was "re-stored",
    // so the turn that referenced it found no blob.
    //
    // Still binds `bytes` even though the conflict path discards it --
    // checking `fetch_owned_blob` first and skipping the `INSERT` on a hit
    // would reopen a TOCTOU window between that check and this insert
    // (another dedupe racing in between), so the wire cost of resending an
    // already-stored payload is the accepted trade-off.
    sqlx::query(
        "INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) \
         VALUES ($1, $2, $3, octet_length($4), $4) \
         ON CONFLICT (channel_instance_id, sha256) DO UPDATE SET created_at = now()",
    )
    .bind(channel_instance_id)
    .bind(sha256)
    .bind(mime)
    .bind(bytes)
    .execute(pool)
    .await?;
    let (mime, size): (String, i64) = sqlx::query_as(
        "SELECT mime, size FROM blob WHERE channel_instance_id = $1 AND sha256 = $2",
    )
    .bind(channel_instance_id)
    .bind(sha256)
    .fetch_one(pool)
    .await?;
    Ok(BlobRow {
        channel_instance_id: channel_instance_id.to_string(),
        sha256: sha256.to_string(),
        mime,
        size,
    })
}

/// A5: an `Inbound` may reference only blobs its OWN channel instance
/// uploaded. `None` is the single fail-closed outcome for the caller
/// (`turn::mod`'s ownership check) whether the sha256 was never uploaded
/// at all or was uploaded by a DIFFERENT instance -- the primary key is
/// `(channel_instance_id, sha256)`, so there is no third case.
pub async fn fetch_owned_blob(
    pool: &PgPool,
    channel_instance_id: &str,
    sha256: &str,
) -> anyhow::Result<Option<BlobRow>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT mime, size FROM blob WHERE channel_instance_id = $1 AND sha256 = $2",
    )
    .bind(channel_instance_id)
    .bind(sha256)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(mime, size)| BlobRow {
        channel_instance_id: channel_instance_id.to_string(),
        sha256: sha256.to_string(),
        mime,
        size,
    }))
}

/// The raw bytes of an owned blob -- used by the turn loop to build both
/// the `on_attachment` hook payload (A9) and the current turn's resolved
/// image block (A8). Scoped by `channel_instance_id` for the same
/// ownership reason as `fetch_owned_blob`; callers that already ran that
/// check pass the same instance id here.
pub async fn fetch_blob_bytes(
    pool: &PgPool,
    channel_instance_id: &str,
    sha256: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let row: Option<(Vec<u8>,)> =
        sqlx::query_as("SELECT bytes FROM blob WHERE channel_instance_id = $1 AND sha256 = $2")
            .bind(channel_instance_id)
            .bind(sha256)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|(bytes,)| bytes))
}

/// The first bytes of a blob and its stored mime (`substring`, so a 64 MiB blob is never loaded for a preview).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobPrefix {
    pub mime: String,
    pub bytes: Vec<u8>,
}

pub async fn fetch_blob_prefix(
    pool: &PgPool,
    channel_instance_id: &str,
    sha256: &str,
    max_bytes: i32,
) -> anyhow::Result<Option<BlobPrefix>> {
    let row: Option<(String, Vec<u8>)> = sqlx::query_as(
        "SELECT mime, substring(bytes from 1 for $3) FROM blob WHERE channel_instance_id = $1 AND sha256 = $2",
    )
    .bind(channel_instance_id)
    .bind(sha256)
    .bind(max_bytes)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(mime, bytes)| BlobPrefix { mime, bytes }))
}

/// Fix round 1 (code-quality review): `bind_attachments` raced
/// `sweep_orphaned_blobs` -- between the caller's ownership check
/// (`fetch_owned_blob`, a bare `SELECT`) and this function's own
/// `message_attachment` insert, a concurrent sweep could see the blob as
/// still-unreferenced and delete it, turning the insert into a bare FK
/// violation that `bind_attachments` had no way to distinguish from any
/// other database error. `bind_attachments` now returns this instead: the
/// referenced blob was gone (already swept, or never existed) by the time
/// its row was locked. Downcastable from the `anyhow::Error` the function
/// returns, same convention as `registry::InUse`/`identity::UnknownUsername`
/// -- callers (Task 3's turn loop) match `e.downcast_ref::<BlobGone>()` to
/// turn this into a clean turn error instead of propagating a raw
/// `sqlx::Error`.
#[derive(Debug)]
pub struct BlobGone(pub String);

impl std::fmt::Display for BlobGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "blob {:?} is no longer available (swept or never uploaded)",
            self.0
        )
    }
}

impl std::error::Error for BlobGone {}

/// A6: binds `message_id` to every attachment it references, `ord`
/// tracking each one's position in `content`'s reference-block array.
/// Takes an open transaction (not a `PgPool`) so the caller
/// (`conversation::append_user_message_with_attachments`) can commit the
/// message row and its bindings atomically -- a crash between the two
/// must never happen.
///
/// Fix round 1: before inserting each `message_attachment` row, locks its
/// `blob` row with `SELECT ... FOR UPDATE` in the SAME transaction. A
/// concurrent `sweep_orphaned_blobs`'s `DELETE` blocks on that lock until
/// this transaction commits or rolls back -- by commit time the row is
/// genuinely referenced, so the sweep's `NOT EXISTS` check (which it
/// re-evaluates after acquiring its own lock) correctly skips it. If the
/// row is already gone (swept in the race window before this lock, or
/// never existed), this returns `BlobGone` instead of letting a bare FK
/// violation propagate.
///
/// Fix round 2: the locking pass runs over a SORTED, DEDUPLICATED copy of
/// `sha256_list`, not `sha256_list` itself. Locking in caller-given order
/// is a deadlock risk: two concurrent binds on the SAME
/// `channel_instance_id` that share two or more blobs but present them in
/// opposite orders (message 1 binds `[A, B]`, message 2 binds `[B, A]` --
/// e.g. two replies independently forwarding the same pair of images)
/// would each lock their first blob, then block on the other's -- a
/// classic deadlock cycle. Postgres's own detector aborts one side (fails
/// safe, no hang), but that abort is a bare, non-`BlobGone` `sqlx::Error`,
/// which defeats this exact function's reason for existing: giving the
/// caller a distinguishable, retryable outcome instead of an opaque
/// database error. Sorting first means any two transactions that share
/// blobs always attempt to lock them in the same relative order, so the
/// cycle can't form. The insert loop below still runs over the ORIGINAL
/// `sha256_list` order -- `ord` must still track each reference block's
/// position in `content`, unaffected by lock order -- and by the time it
/// runs, every referenced row is already locked, so it cannot itself race
/// or deadlock.
pub async fn bind_attachments(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    message_id: i64,
    channel_instance_id: &str,
    sha256_list: &[String],
) -> anyhow::Result<()> {
    bind_attachments_retained(tx, message_id, channel_instance_id, sha256_list, &[]).await
}

/// [`bind_attachments`] plus the text hooks retained for some of the attachments (docs/specs/2026-11-08-v2-retained-attachment-text.md
/// D11, 6 step 4): each [`RetainedText`] whose `ord` matches a position of `sha256_list` is written to that binding's `retained` column
/// by the SAME insert, in the caller's transaction; every other binding stores NULL. A `RetainedText` whose `ord` is not below the
/// list length is ignored with a `warn` (it cannot happen through the turn loop), and one with no parts stores NULL; neither is an
/// error. Blob locking, `ord` and the `BlobGone` outcome are exactly those of `bind_attachments`.
pub async fn bind_attachments_retained(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    message_id: i64,
    channel_instance_id: &str,
    sha256_list: &[String],
    retained: &[RetainedText],
) -> anyhow::Result<()> {
    for r in retained.iter().filter(|r| r.ord >= sha256_list.len()) {
        tracing::warn!(ord = r.ord, attachments = sha256_list.len(), "retained text for an ord past the attachment list; ignored");
    }
    let mut lock_order: Vec<&str> = sha256_list.iter().map(String::as_str).collect();
    lock_order.sort_unstable();
    lock_order.dedup();
    for sha256 in lock_order {
        let locked: Option<(String,)> = sqlx::query_as(
            "SELECT sha256 FROM blob WHERE channel_instance_id = $1 AND sha256 = $2 FOR UPDATE",
        )
        .bind(channel_instance_id)
        .bind(sha256)
        .fetch_optional(&mut **tx)
        .await?;
        if locked.is_none() {
            return Err(BlobGone(sha256.to_string()).into());
        }
    }

    for (ord, sha256) in sha256_list.iter().enumerate() {
        let text: Option<serde_json::Value> = retained
            .iter()
            .find(|r| r.ord == ord && !r.parts.is_empty())
            .map(|r| serde_json::to_value(&r.parts))
            .transpose()?;
        sqlx::query(
            "INSERT INTO message_attachment (message_id, channel_instance_id, sha256, ord, retained) \
             VALUES ($1, $2, $3, $4, $5)",
        )
        .bind(message_id)
        .bind(channel_instance_id)
        .bind(sha256)
        .bind(ord as i32)
        .bind(text)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// Spec §4.5: strict string equality on the canonical type, no wildcards.
/// Lives here (the lowest layer that stores outbound blobs) so the store, the
/// turn pipeline (`turn::rich::ALLOWED_MIME` re-exports it) and the blob
/// fetch route share one list.
pub const ALLOWED_MIME: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
    "application/pdf",
    "text/plain",
];

/// One outbound (tool-produced) blob to store and link (spec §6.1).
pub struct NewOutboundBlob<'a> {
    pub sha256: &'a str,
    pub mime: &'a str,
    pub bytes: &'a [u8],
}

/// Stores each blob under (`channel_instance_id`, sha256) and binds all of
/// them to `message_id` (the final assistant message), in input order, in ONE
/// transaction -- `bind_attachments`' `FOR UPDATE` locks make the orphan sweep
/// unable to see them unreferenced, and any failure rolls everything back.
/// Dedupe follows `insert_blob`: an existing row keeps its `mime`/`size` (the
/// A5 rule) and has its GC clock refreshed; the returned rows carry the STORED
/// values (a stored mime outside `ALLOWED_MIME` is reported as
/// `application/octet-stream`). The stored `size` is always `octet_length(bytes)`. Callers pass
/// distinct hashes (`rich::TurnRichState` guarantees it). Empty input is
/// `Ok(vec![])` with no transaction.
pub async fn store_outbound_attachments(
    pool: &PgPool,
    channel_instance_id: &str,
    message_id: i64,
    blobs: &[NewOutboundBlob<'_>],
    fence: Option<&crate::fence::Fence>,
) -> anyhow::Result<Vec<BlobRow>> {
    if blobs.is_empty() {
        return Ok(Vec::new());
    }
    // Defence in depth: the caller (`turn::rich`) already validated these; a
    // refusal here means a bug upstream, so fail closed and store nothing.
    for b in blobs {
        anyhow::ensure!(
            ALLOWED_MIME.contains(&b.mime),
            "outbound blob mime {:?} is not allowed",
            b.mime
        );
        anyhow::ensure!(
            sha256_hex(b.bytes) == b.sha256,
            "outbound blob sha256 does not match its bytes"
        );
    }
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let owned: Option<(i32,)> = sqlx::query_as(
        "SELECT 1 FROM message m JOIN conversation c ON c.id = m.conversation_id \
         WHERE m.id = $1 AND c.channel_instance_id = $2",
    )
    .bind(message_id)
    .bind(channel_instance_id)
    .fetch_optional(&mut *tx)
    .await?;
    anyhow::ensure!(
        owned.is_some(),
        "message does not belong to a conversation of this channel instance"
    );
    let mut rows = Vec::with_capacity(blobs.len());
    for b in blobs {
        sqlx::query(
            "INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) \
             VALUES ($1, $2, $3, octet_length($4), $4) \
             ON CONFLICT (channel_instance_id, sha256) DO UPDATE SET created_at = now()",
        )
        .bind(channel_instance_id)
        .bind(b.sha256)
        .bind(b.mime)
        .bind(b.bytes)
        .execute(&mut *tx)
        .await?;
        let (mime, size): (String, i64) = sqlx::query_as(
            "SELECT mime, size FROM blob WHERE channel_instance_id = $1 AND sha256 = $2",
        )
        .bind(channel_instance_id)
        .bind(b.sha256)
        .fetch_one(&mut *tx)
        .await?;
        // A deduped row keeps its stored mime, which may be outside the
        // outbound allowlist (e.g. an earlier inbound upload). GET echoes every
        // admitted inbound type (the eight documents included), but the
        // outbound ref stays conservative: anything outside ALLOWED_MIME is
        // advertised as application/octet-stream.
        let mime = if ALLOWED_MIME.contains(&mime.as_str()) {
            mime
        } else {
            "application/octet-stream".to_string()
        };
        rows.push(BlobRow {
            channel_instance_id: channel_instance_id.to_string(),
            sha256: b.sha256.to_string(),
            mime,
            size,
        });
    }
    let shas: Vec<String> = rows.iter().map(|r| r.sha256.clone()).collect();
    bind_attachments(&mut tx, message_id, channel_instance_id, &shas).await?;
    tx.commit().await?;
    Ok(rows)
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(bytes))
}

/// SQL predicate over a `blob b` row: no task still holds this blob as its finished output pending delivery (spec 4.8).
/// Shared by the orphan sweep and the conversation erase's blob reclaim, so neither deletes an output another task will deliver.
pub(crate) const NOT_HELD_BY_TASK_OUTPUT: &str = "NOT EXISTS ( \
             SELECT 1 FROM task t \
             WHERE t.output_sha256 = b.sha256 AND t.channel_instance_id = b.channel_instance_id \
               AND t.delivery_status IN ('none', 'pending') \
         )";

/// Deletes the blobs among `shas` (of `instance`) that no message references any more and no task still holds as its pending output.
/// Locks the candidates first, sorted (`bind_attachments`' lock order, so no deadlock cycle; waits for a concurrent bind to commit), then
/// deletes in a NEW statement so its snapshot sees that commit. Returns how many blobs went. Shared by the conversation erase and the
/// message tombstone.
pub(crate) async fn delete_unreferenced_blobs(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    instance: &str,
    shas: &[String],
) -> anyhow::Result<u64> {
    if shas.is_empty() {
        return Ok(0);
    }
    sqlx::query("SELECT sha256 FROM blob WHERE channel_instance_id = $1 AND sha256 = ANY($2) ORDER BY sha256 FOR UPDATE")
        .bind(instance)
        .bind(shas)
        .fetch_all(&mut **tx)
        .await?;
    Ok(sqlx::query(&format!(
        "DELETE FROM blob b WHERE b.channel_instance_id = $1 AND b.sha256 = ANY($2) AND NOT EXISTS ( \
             SELECT 1 FROM message_attachment ma \
             WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256) \
         AND {NOT_HELD_BY_TASK_OUTPUT}"
    ))
    .bind(instance)
    .bind(shas)
    .execute(&mut **tx)
    .await?
    .rows_affected())
}

/// A7: deletes every blob older than the 1 hour orphan grace with no
/// surviving `message_attachment` reference, in ONE unbounded `DELETE`
/// with no lock or statement timeout. Tests and tools only: the
/// coordinator's retention `blob` class (the only sweeper) uses
/// [`sweep_orphaned_blobs_batch`]. `DeleteConversation` (#50) deletes the
/// blobs this conversation referenced that nothing else references now, in
/// the erase transaction; the sweep remains the only reclaim path for blobs
/// orphaned any other way (accepted risk R5), and message deletion still
/// does not exist.
/// A finished task output survives while the task runs and until delivery (spec 4.8): the second NOT EXISTS below.
pub async fn sweep_orphaned_blobs(pool: &PgPool) -> anyhow::Result<u64> {
    let result = sqlx::query(&format!(
        "DELETE FROM blob b WHERE b.created_at < now() - interval '1 hour' \
         AND NOT EXISTS ( \
             SELECT 1 FROM message_attachment ma \
             WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256 \
         ) \
         AND {NOT_HELD_BY_TASK_OUTPUT}"
    ))
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}

/// The first statement of the batch sweep: picks the orphan candidates and LOCKS them. See [`sweep_orphaned_blobs_batch`].
fn orphan_lock_sql() -> String {
    format!(
        "SELECT b.channel_instance_id, b.sha256 FROM blob b \
         WHERE b.created_at < now() - interval '1 hour' \
           AND NOT EXISTS ( \
               SELECT 1 FROM message_attachment ma \
               WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256) \
           AND {NOT_HELD_BY_TASK_OUTPUT} \
         ORDER BY b.created_at LIMIT $1 FOR UPDATE OF b SKIP LOCKED"
    )
}

/// The second statement of the batch sweep: deletes the locked candidates that are STILL orphans. Its own statement, so its snapshot
/// sees every bind that committed after the lock statement's snapshot.
fn orphan_delete_sql() -> String {
    format!(
        "DELETE FROM blob b USING unnest($1::text[], $2::text[]) AS p(channel_instance_id, sha256) \
         WHERE b.channel_instance_id = p.channel_instance_id AND b.sha256 = p.sha256 \
           AND b.created_at < now() - interval '1 hour' \
           AND NOT EXISTS ( \
               SELECT 1 FROM message_attachment ma \
               WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256) \
           AND {NOT_HELD_BY_TASK_OUTPUT}"
    )
}

/// First half of [`sweep_orphaned_blobs_batch`]: locks (`FOR UPDATE SKIP LOCKED`) at most `limit` orphan candidates, oldest first, and
/// returns their `(channel_instance_id, sha256)` keys. Public only so a test can run something between the halves.
#[doc(hidden)]
pub async fn lock_orphan_batch(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    limit: i64,
) -> anyhow::Result<Vec<(String, String)>> {
    Ok(sqlx::query_as(&orphan_lock_sql()).bind(limit).fetch_all(&mut **tx).await?)
}

/// Second half of [`sweep_orphaned_blobs_batch`]: deletes those of `keys` that are still orphans, in a NEW statement.
#[doc(hidden)]
pub async fn delete_locked_orphans(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    keys: &[(String, String)],
) -> anyhow::Result<u64> {
    if keys.is_empty() {
        return Ok(0);
    }
    let (instances, shas): (Vec<&str>, Vec<&str>) = keys.iter().map(|(i, s)| (i.as_str(), s.as_str())).unzip();
    Ok(sqlx::query(&orphan_delete_sql()).bind(instances).bind(shas).execute(&mut **tx).await?.rows_affected())
}

/// One bounded batch of the orphan sweep: at most `limit` blobs, oldest first, with the same predicate as [`sweep_orphaned_blobs`]
/// (older than 1 hour, no `message_attachment`, not held as a pending task output). Runs in a retention batch transaction
/// (`lock_timeout` 2 s, `statement_timeout` 60 s) as TWO statements, like [`delete_unreferenced_blobs`]: first the candidates are
/// locked (`FOR UPDATE OF b SKIP LOCKED`: a row another transaction holds, e.g. a concurrent `bind_attachments`, is left for a later
/// pass), then a NEW statement deletes those that are still orphans. A bind that committed after the first statement's snapshot but
/// before its lock was taken is therefore seen by the DELETE's `NOT EXISTS` and the blob survives (a single statement would delete it
/// and hit the `message_attachment` foreign key). Returns how many blobs went.
pub async fn sweep_orphaned_blobs_batch(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let mut tx = crate::retention::begin_batch(pool).await?;
    let keys = lock_orphan_batch(&mut tx, limit).await?;
    let n = delete_locked_orphans(&mut tx, &keys).await?;
    tx.commit().await?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_batch_sweep_sql_pins_the_limit_the_predicates_and_skip_locked() {
        let lock = orphan_lock_sql();
        for needle in [
            "LIMIT $1",
            "FOR UPDATE OF b SKIP LOCKED",
            "ORDER BY b.created_at",
            "b.created_at < now() - interval '1 hour'",
            "NOT EXISTS ( SELECT 1 FROM message_attachment ma",
            "FROM task t",
        ] {
            assert!(lock.contains(needle), "{needle} in {lock}");
        }
        let del = orphan_delete_sql();
        for needle in [
            "DELETE FROM blob b USING unnest($1::text[], $2::text[])",
            "b.created_at < now() - interval '1 hour'",
            "NOT EXISTS ( SELECT 1 FROM message_attachment ma",
            "FROM task t",
        ] {
            assert!(del.contains(needle), "{needle} in {del}");
        }
        assert!(!del.contains("SKIP LOCKED") && !del.contains("LIMIT"), "the delete is its own statement: {del}");
    }

    #[test]
    fn retained_from_db_is_tolerant() {
        assert!(retained_from_db(&json!(null)).is_empty());
        assert!(retained_from_db(&json!({"by": "a", "text": "t"})).is_empty(), "an object is not an array");
        assert!(retained_from_db(&json!("text")).is_empty());
        let got = retained_from_db(&json!([
            {"by": "a", "text": "one"},
            {"by": "b"},
            {"text": "x"},
            {"by": 1, "text": "x"},
            "junk",
            {"by": "c", "text": 5},
            {"by": "d", "text": "two", "extra": true}
        ]));
        assert_eq!(
            got,
            vec![
                RetainedPart { by: "a".into(), text: "one".into() },
                RetainedPart { by: "d".into(), text: "two".into() },
            ]
        );
        let ordered = retained_from_db(&json!([{"by": "z", "text": "1"}, {"by": "a", "text": "2"}]));
        assert_eq!(ordered.iter().map(|p| p.by.as_str()).collect::<Vec<_>>(), ["z", "a"], "stored order is kept, never re-sorted");
    }

    #[test]
    fn a_part_round_trips_through_json() {
        let parts = vec![RetainedPart { by: "x".into(), text: "t".into() }];
        let v = serde_json::to_value(&parts).unwrap();
        assert_eq!(v, json!([{"by": "x", "text": "t"}]));
        assert_eq!(retained_from_db(&v), parts);
    }
}
