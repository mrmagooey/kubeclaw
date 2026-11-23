//! Structured tool-call approvals (docs/specs/2026-11-20-v2-structured-approvals.md sections 3 and 4.1): one
//! `approval_request` row per approval whose prompt was delivered. The arguments are never stored, only
//! `arguments_sha256`. A row leaves `pending` exactly once; the conditional `UPDATE`s here are what enforce that.

use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// Rows removed per `DELETE` in `prune_resolved_older_than`, so a large backlog is a series of short transactions.
const PRUNE_BATCH_SIZE: i64 = 5000;

const COLUMNS: &str = "a.id, a.principal, u.username, a.turn_id, a.channel_instance, a.conversation_ref, a.tool, \
     a.source, a.reasons, a.rewritten_by, a.arguments_sha256, a.state, a.resolution, a.created_at, a.expires_at, \
     a.decided_at, a.rationale";

/// A prompt that was just delivered. The row starts `pending`.
#[derive(Debug, Clone)]
pub struct NewApproval {
    pub id: Uuid,
    pub principal: Uuid,
    pub turn_id: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub tool: String,
    pub source: Value,
    pub reasons: Value,
    pub rewritten_by: Option<String>,
    pub arguments_sha256: String,
    /// The model's sanitized, UNTRUSTED stated reason (migration 0071). Display and audit only; never hashed.
    pub rationale: Option<String>,
    pub expires_at: DateTime<Utc>,
}

/// A stored approval. `username` is the principal's current username (`None` once the user is gone).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ApprovalRow {
    pub id: Uuid,
    pub principal: Uuid,
    pub username: Option<String>,
    pub turn_id: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub tool: String,
    pub source: Value,
    pub reasons: Value,
    pub rewritten_by: Option<String>,
    pub arguments_sha256: String,
    pub state: String,
    pub resolution: Option<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
    pub rationale: Option<String>,
}

/// The `authz_audit` row written in the same transaction as a resolution (spec section 5).
#[derive(Debug, Clone, Copy)]
pub struct ApprovalAudit<'a> {
    pub principal: Uuid,
    pub qualified_tool: &'a str,
    pub reason: &'a str,
    pub turn_id: &'a str,
    pub via: &'a str,
    pub rationale: Option<&'a str>,
}

pub async fn insert(pool: &PgPool, a: &NewApproval) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, \
         reasons, rewritten_by, arguments_sha256, rationale, expires_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
    )
    .bind(a.id)
    .bind(a.principal)
    .bind(&a.turn_id)
    .bind(&a.channel_instance)
    .bind(&a.conversation_ref)
    .bind(&a.tool)
    .bind(&a.source)
    .bind(&a.reasons)
    .bind(&a.rewritten_by)
    .bind(&a.arguments_sha256)
    .bind(&a.rationale)
    .bind(a.expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

const RESOLVE_SQL: &str = "UPDATE approval_request SET state = $2, resolution = $3, decided_at = now() \
                           WHERE id = $1 AND state = 'pending'";

/// Writes the audit row and moves the approval out of `pending` in one transaction. Returns `false` (nothing
/// written, audit included) when the row is not pending, so a lost race leaves exactly one audit row.
pub async fn resolve_with_audit(
    pool: &PgPool,
    id: Uuid,
    state: &str,
    resolution: &str,
    audit: &ApprovalAudit<'_>,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    crate::audit::insert_approval_audit_in(
        &mut *tx,
        audit.principal,
        audit.qualified_tool,
        audit.reason,
        Some(audit.turn_id),
        audit.via,
        audit.rationale,
        None,
    )
    .await?;
    let updated = sqlx::query(RESOLVE_SQL)
        .bind(id)
        .bind(state)
        .bind(resolution)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if updated == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// The same conditional update without an audit row. Returns whether a pending row was resolved.
pub async fn resolve_row(pool: &PgPool, id: Uuid, state: &str, resolution: &str) -> anyhow::Result<bool> {
    let r = sqlx::query(RESOLVE_SQL)
        .bind(id)
        .bind(state)
        .bind(resolution)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Closes a stale row: `pending` and more than `older_than` past its `expires_at` (nothing resolves such a row any more).
/// One conditional update; returns whether this call closed it.
pub async fn resolve_stale(pool: &PgPool, id: Uuid, older_than: Duration) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE approval_request SET state = 'cancelled', resolution = 'record_failed', decided_at = now() \
         WHERE id = $1 AND state = 'pending' AND expires_at < now() - $2",
    )
    .bind(id)
    .bind(older_than)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn get(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ApprovalRow>> {
    Ok(sqlx::query_as(&format!(
        r#"SELECT {COLUMNS} FROM approval_request a LEFT JOIN "user" u ON u.id = a.principal WHERE a.id = $1"#
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// One keyset page, newest first (`created_at DESC, id DESC`): the rows strictly older than `after` in that order,
/// at most `limit` of them (callers ask for one extra row to learn whether more remain).
pub async fn list_page(
    pool: &PgPool,
    principal: Option<Uuid>,
    state: Option<&str>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ApprovalRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        r#"SELECT {COLUMNS} FROM approval_request a LEFT JOIN "user" u ON u.id = a.principal
            WHERE ($1::uuid IS NULL OR a.principal = $1)
              AND ($2::text IS NULL OR a.state = $2)
              AND ($3::timestamptz IS NULL OR (a.created_at, a.id) < ($3, $4))
            ORDER BY a.created_at DESC, a.id DESC LIMIT $5"#
    ))
    .bind(principal)
    .bind(state)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Startup sweep: sets every `pending` row to `cancelled` / `coordinator_restart`, returning how many.
///
/// Correct only because the coordinator runs as a single replica with a `Recreate` rollout (spec section 3): when
/// this runs, no other process can own a live pending approval, and the in-memory registry of the previous process
/// is gone, so nothing can ever resolve these rows. With more than one replica this would cancel a peer's approvals.
pub async fn sweep_pending(pool: &PgPool) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "UPDATE approval_request SET state = 'cancelled', resolution = 'coordinator_restart', decided_at = now() \
         WHERE state = 'pending'",
    )
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}

/// Deletes resolved rows decided more than `age` ago (spec section 3), in `PRUNE_BATCH_SIZE` batches like
/// `inbound::prune_inbound_seen`. Pending rows are never deleted. Returns the number removed.
pub async fn prune_resolved_older_than(pool: &PgPool, age: Duration) -> anyhow::Result<u64> {
    let mut total: u64 = 0;
    loop {
        let deleted = sqlx::query(
            "DELETE FROM approval_request WHERE ctid IN (
                 SELECT ctid FROM approval_request WHERE state <> 'pending' AND decided_at < now() - $1 LIMIT $2
             )",
        )
        .bind(age)
        .bind(PRUNE_BATCH_SIZE)
        .execute(pool)
        .await?
        .rows_affected();
        total += deleted;
        if deleted < PRUNE_BATCH_SIZE as u64 {
            break;
        }
    }
    Ok(total)
}
