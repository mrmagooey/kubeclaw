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

/// A3/A5: computes nothing itself -- `mime`/`size`/`sha256`/`bytes` are
/// already the server's own measurements by the time this is called
/// (`crates/coordinator/src/blob.rs`'s streaming reader). Dedupes on
/// `(channel_instance_id, sha256)`: a second upload of bytes this
/// instance already stored is a no-op that still returns the ORIGINAL
/// row's `mime`/`size` (A5: "the coordinator takes mime/size from its
/// own row"), never whatever the second call happened to present.
pub async fn insert_blob(
    pool: &PgPool,
    channel_instance_id: &str,
    sha256: &str,
    mime: &str,
    size: i64,
    bytes: &[u8],
) -> anyhow::Result<BlobRow> {
    sqlx::query(
        "INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) \
         VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (channel_instance_id, sha256) DO NOTHING",
    )
    .bind(channel_instance_id)
    .bind(sha256)
    .bind(mime)
    .bind(size)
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

/// A6: binds `message_id` to every attachment it references, `ord`
/// tracking each one's position in `content`'s reference-block array.
/// Takes an open transaction (not a `PgPool`) so the caller
/// (`conversation::append_user_message_with_attachments`) can commit the
/// message row and its bindings atomically -- a crash between the two
/// must never happen.
pub async fn bind_attachments(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    message_id: i64,
    channel_instance_id: &str,
    sha256_list: &[String],
) -> anyhow::Result<()> {
    for (ord, sha256) in sha256_list.iter().enumerate() {
        sqlx::query(
            "INSERT INTO message_attachment (message_id, channel_instance_id, sha256, ord) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(message_id)
        .bind(channel_instance_id)
        .bind(sha256)
        .bind(ord as i32)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

/// A7: deletes every blob older than the 1 hour orphan grace with no
/// surviving `message_attachment` reference. One `DELETE`, run
/// opportunistically on each upload (`crates/coordinator/src/blob.rs`) --
/// this crate adds no scheduler. Honest ceiling (accepted risk R5): no
/// code path deletes a `conversation` today, so in practice a referenced
/// blob lives exactly as long as its message history does; this sweep
/// only reclaims what is ALREADY unreferenced.
pub async fn sweep_orphaned_blobs(pool: &PgPool) -> anyhow::Result<u64> {
    let result = sqlx::query(
        "DELETE FROM blob b WHERE b.created_at < now() - interval '1 hour' \
         AND NOT EXISTS ( \
             SELECT 1 FROM message_attachment ma \
             WHERE ma.channel_instance_id = b.channel_instance_id AND ma.sha256 = b.sha256 \
         )",
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected())
}
