//! Chunked task output (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.3-4.6): a background tool Job stages up to the
//! operator cap of `text/plain` in chunks, then finishes; the finished bytes become ONE `blob` of the task's channel instance and
//! `task.output_sha256 / output_size`. While staging, the bytes live in `task_output_chunk`; `sweep_task_output` drops the chunks
//! of tasks that ended without finishing. Delivery (`task::inject_result`) clears the columns and binds the blob.

use crate::task::{via_label, TaskId};
use sha2::Digest;
use sqlx::PgPool;

/// One chunk, at most: half the broker proxy's body cap (8 MiB), so no broker change is needed (spec D4).
pub const OUTPUT_CHUNK_MAX_BYTES: usize = 4 * 1024 * 1024;
/// The table CHECKs' hard ceiling (and the `blob.size` CHECK of migration 0059): the operator cap never exceeds it.
pub const OUTPUT_HARD_MAX_BYTES: i64 = 64 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum StageOutcome {
    Staged { size: i64 },
    /// No such row, not `running`, or past its deadline (the row is NOT transitioned here: the sweeper owns that).
    NotRunning,
    AlreadyFinished,
    /// `offset` is not the number of bytes already staged; `size` is, so a Job that lost a response resumes there.
    OffsetMismatch { size: i64 },
    /// `offset` matched but `size + len` would exceed the cap; nothing was stored.
    TooLarge,
}

/// Stages `body` at `offset` for a RUNNING task. ONE transaction: the conditional `UPDATE` of `output_staged` is the only arbiter (no
/// read-then-write race: of two chunks at the same offset one matches, the other does not), then the chunk insert (`seq` = the
/// chunk's start offset, so it orders the chunks and a duplicate is impossible). Callers validate the body size first.
pub async fn stage_chunk(
    pool: &PgPool,
    task: TaskId,
    offset: i64,
    body: &[u8],
    cap: i64,
) -> anyhow::Result<StageOutcome> {
    anyhow::ensure!(
        !body.is_empty() && body.len() <= OUTPUT_CHUNK_MAX_BYTES,
        "a task output chunk is 1 to {OUTPUT_CHUNK_MAX_BYTES} bytes"
    );
    let len = body.len() as i64;
    let cap = cap.min(OUTPUT_HARD_MAX_BYTES); // an over-limit stage is TooLarge, never a CHECK violation
    let mut tx = pool.begin().await?;
    let staged: Option<i64> = sqlx::query_scalar(
        "UPDATE task SET output_staged = output_staged + $2 \
         WHERE id = $1 AND status = 'running' AND deadline_at > now() AND output_sha256 IS NULL \
           AND output_staged = $3 AND output_staged + $2 <= $4 \
         RETURNING output_staged",
    )
    .bind(task.0)
    .bind(len)
    .bind(offset)
    .bind(cap)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(size) = staged {
        sqlx::query("INSERT INTO task_output_chunk (task_id, seq, bytes) VALUES ($1, $2, $3)")
            .bind(task.0)
            .bind(offset)
            .bind(body)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(StageOutcome::Staged { size });
    }
    // Zero rows: say why. (Not locked: the answer is only the text of a refusal, the UPDATE above already decided.)
    let row: Option<(bool, bool, i64)> = sqlx::query_as(
        "SELECT status = 'running' AND deadline_at > now(), output_sha256 IS NOT NULL, output_staged FROM task WHERE id = $1",
    )
    .bind(task.0)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(match row {
        None | Some((false, _, _)) => StageOutcome::NotRunning,
        Some((_, true, _)) => StageOutcome::AlreadyFinished,
        Some((_, _, size)) if size != offset => StageOutcome::OffsetMismatch { size },
        Some(_) => StageOutcome::TooLarge,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    Finished { size: i64, sha256: String },
    NotRunning,
    AlreadyFinished,
    /// Nothing was staged. Staging is reset (a no-op here), so the Job can start again.
    Empty,
    /// The assembled bytes are not valid UTF-8. The chunks are deleted and staging reset in the same transaction.
    NotUtf8,
}

/// Assembles the staged chunks of a RUNNING task into one blob. ONE transaction, the task row locked `FOR UPDATE`. An `Err` means the
/// chunk rows do not add up to `output_staged` (contiguous `seq`, summing to the counter): nothing is changed (the handler answers
/// 500 and logs). Memory: the `for` consumes the chunk Vec, so each chunk is freed as it is appended (peak about the cap while
/// assembling); the sqlx bind then copies the assembled bytes, so the peak is two to three times the cap (documented in INSTALL).
pub async fn finish_output(pool: &PgPool, task: TaskId) -> anyhow::Result<FinishOutcome> {
    let mut tx = pool.begin().await?;
    let row: Option<(bool, bool, i64, String, String, uuid::Uuid, String)> = sqlx::query_as(
        "SELECT status = 'running' AND deadline_at > now(), output_sha256 IS NOT NULL, output_staged, channel_instance_id, \
                capability, principal, source \
         FROM task WHERE id = $1 FOR UPDATE",
    )
    .bind(task.0)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((live, finished, staged, instance, capability, principal, source)) = row else {
        return Ok(FinishOutcome::NotRunning);
    };
    if !live {
        return Ok(FinishOutcome::NotRunning);
    }
    if finished {
        return Ok(FinishOutcome::AlreadyFinished);
    }
    if staged == 0 {
        return Ok(FinishOutcome::Empty);
    }
    let chunks: Vec<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT seq, bytes FROM task_output_chunk WHERE task_id = $1 ORDER BY seq")
            .bind(task.0)
            .fetch_all(&mut *tx)
            .await?;
    let mut bytes: Vec<u8> = Vec::with_capacity(usize::try_from(staged).unwrap_or(0));
    for (seq, chunk) in chunks {
        anyhow::ensure!(seq == bytes.len() as i64, "task output chunks of {} are not contiguous at {seq}", task.0);
        bytes.extend_from_slice(&chunk);
    }
    anyhow::ensure!(
        bytes.len() as i64 == staged,
        "task output chunks of {} add up to {} bytes, output_staged says {staged}",
        task.0,
        bytes.len()
    );
    if std::str::from_utf8(&bytes).is_err() {
        sqlx::query("DELETE FROM task_output_chunk WHERE task_id = $1").bind(task.0).execute(&mut *tx).await?;
        sqlx::query("UPDATE task SET output_staged = 0 WHERE id = $1").bind(task.0).execute(&mut *tx).await?;
        tx.commit().await?;
        return Ok(FinishOutcome::NotUtf8);
    }
    let sha256 = format!("{:x}", sha2::Sha256::digest(&bytes));
    let size = bytes.len() as i64;
    sqlx::query(
        "INSERT INTO blob (channel_instance_id, sha256, mime, size, bytes) \
         VALUES ($1, $2, 'text/plain', octet_length($3), $3) \
         ON CONFLICT (channel_instance_id, sha256) DO UPDATE SET created_at = now()",
    )
    .bind(&instance)
    .bind(&sha256)
    .bind(&bytes)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE task SET output_sha256 = $2, output_size = $3, output_staged = 0 WHERE id = $1 AND output_sha256 IS NULL",
    )
    .bind(task.0)
    .bind(&sha256)
    .bind(size)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM task_output_chunk WHERE task_id = $1").bind(task.0).execute(&mut *tx).await?;
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
         VALUES ($1, 'invoke', $2, 'allow', $3, $4)",
    )
    .bind(principal)
    .bind(format!("task:{}", task.0))
    .bind(format!("task output finished: {size} bytes"))
    .bind(via_label(&source, &capability))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(FinishOutcome::Finished { size, sha256 })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOutput {
    pub sha256: String,
    pub size: i64,
}

/// The finished output of a row still `delivery_status = 'pending'` (the follow-up's read; the queue read stays metadata only).
pub async fn load_output(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<PendingOutput>> {
    let row: Option<(String, i64)> = sqlx::query_as(
        "SELECT output_sha256, output_size FROM task \
         WHERE id = $1 AND delivery_status = 'pending' AND output_sha256 IS NOT NULL",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(sha256, size)| PendingOutput { sha256, size }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepCounts {
    pub chunks_dropped: u64,
    pub outputs_cleared: u64,
}

/// The chunk half of the sweep as SQL text (a literal limit, so a test can `EXPLAIN` it). Rows of ended tasks that still carry staged
/// bytes lose their chunk rows; the CTE locks them `SKIP LOCKED`, so a concurrent chunk write (which needs `status = 'running'`) and
/// the sweep never touch the same row, and the sweep never sees a running one. The one result row is the number of CHUNK rows deleted
/// (not tasks swept, P19); the `upd` CTE needs no reference, a data-modifying CTE always runs to completion.
pub fn sweep_chunks_sql(limit: i64) -> String {
    format!(
        "WITH due AS ( \
             SELECT id FROM task WHERE output_staged > 0 AND status <> 'running' \
             ORDER BY ended_at, id LIMIT {limit} FOR UPDATE SKIP LOCKED), \
         del AS (DELETE FROM task_output_chunk c USING due WHERE c.task_id = due.id RETURNING c.task_id), \
         upd AS (UPDATE task t SET output_staged = 0 FROM due WHERE t.id = due.id RETURNING t.id) \
         SELECT count(*) FROM del"
    )
}

/// Sweeper step (spec 4.6): drop the chunks of ended tasks and clear the finished output of cancelled ones (a cancelled row never
/// delivers; its blob is reclaimed by the orphan sweep after the grace). Batched with `limit` per statement.
pub async fn sweep_task_output(pool: &PgPool, limit: i64) -> anyhow::Result<SweepCounts> {
    let dropped: i64 = sqlx::query_scalar(&sweep_chunks_sql(limit.max(1))).fetch_one(pool).await?;
    let cleared: Vec<uuid::Uuid> = sqlx::query_scalar(
        "UPDATE task SET output_sha256 = NULL, output_size = NULL \
         WHERE id IN (SELECT id FROM task WHERE output_sha256 IS NOT NULL AND status = 'cancelled' \
                      ORDER BY ended_at, id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         RETURNING id",
    )
    .bind(limit.max(1))
    .fetch_all(pool)
    .await?;
    Ok(SweepCounts { chunks_dropped: dropped as u64, outputs_cleared: cleared.len() as u64 })
}
