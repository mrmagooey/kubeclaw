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

/// A request raised by a parked background run (P6): the same fields as the main gate's row; [`crate::agent_run::park_run`] sets
/// `agent_run_id` and `parked`.
pub type NewParkedApproval = NewApproval;

pub async fn insert(pool: &PgPool, a: &NewApproval) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    insert_in(&mut conn, a, None, false).await
}

/// The one insert of a request row, on a caller-chosen connection (the park transaction inserts it with `agent_run_id` and `parked`).
pub async fn insert_in(conn: &mut sqlx::PgConnection, a: &NewApproval, agent_run_id: Option<Uuid>, parked: bool) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, \
         reasons, rewritten_by, arguments_sha256, rationale, expires_at, agent_run_id, parked) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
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
    .bind(agent_run_id)
    .bind(parked)
    .execute(&mut *conn)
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

/// Startup sweep: sets every `pending` row that is NOT `parked` to `cancelled` / `coordinator_restart`, returning how many. A parked row
/// (P9) is durable: its run is `waiting` in the database and the decision does not need the registry of the previous process.
///
/// Correct only because the coordinator runs as a single replica with a `Recreate` rollout (spec section 3): when
/// this runs, no other process can own a live pending approval, and the in-memory registry of the previous process
/// is gone, so nothing can ever resolve these rows. With more than one replica this would cancel a peer's approvals.
pub async fn sweep_pending(pool: &PgPool) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "UPDATE approval_request SET state = 'cancelled', resolution = 'coordinator_restart', decided_at = now() \
         WHERE state = 'pending' AND NOT parked",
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

// ---- parked run approvals (docs/specs/2026-11-24-v2-agent-run-approvals.md P8, P9, P12) ----
//
// Lock order for every parked transition: approval_request row -> agent_run row (decide, expire, task end, erasure); the park
// transaction inserts a NEW request row after locking task -> agent_run, which nothing else can hold.

/// What the decider wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkedDecision {
    Approve,
    Deny,
}

/// Who decides (P8): the request's own principal, or an operator (who may only deny).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decider {
    Owner(Uuid),
    Operator,
}

/// The outcome of [`decide_parked`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecideOutcome {
    /// The request left `pending` (`state` is `approved` or `denied`) and its run went `waiting` -> `pending`, in one transaction.
    Decided { agent_run_id: Uuid, state: &'static str },
    /// No such decidable request for this decider (unknown, not parked, not pending, expired, someone else's, an operator approve,
    /// or its run is not waiting on it). Nothing was written.
    NotFound,
    /// The request is decidable by this decider but `arguments_sha256` is not the stored digest (the API answers 409).
    Mismatch,
}

/// P8: ONE transaction. The audit row is written first (as [`resolve_with_audit`]); then the request moves out of `pending` under the
/// full predicate (parked, pending, unexpired, digest, and `principal = caller` or an operator deny, with RETURNING `agent_run_id`); then
/// the run goes `waiting` -> `pending` only if it is waiting on this very approval. A statement that touches 0 rows rolls the transaction
/// back (the audit row too). An operator approve matches nothing. `resolution` is the CHECK value (`api` for the owner, `admin` for an
/// operator, `channel`).
pub async fn decide_parked(
    pool: &PgPool,
    approval_id: Uuid,
    decision: ParkedDecision,
    decider: Decider,
    digest: &str,
    resolution: &str,
) -> anyhow::Result<DecideOutcome> {
    let (state, audit_reason): (&'static str, &str) = match decision {
        ParkedDecision::Approve => ("approved", "approved"),
        ParkedDecision::Deny => ("denied", "denied"),
    };
    let caller = match decider {
        Decider::Owner(p) => Some(p),
        Decider::Operator => None,
    };
    let operator_deny = decider == Decider::Operator && decision == ParkedDecision::Deny;
    let mut tx = pool.begin().await?;
    let head: Option<(Uuid, String, String, Option<String>)> =
        sqlx::query_as("SELECT principal, tool, turn_id, rationale FROM approval_request WHERE id = $1")
            .bind(approval_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((principal, tool, turn_id, rationale)) = head else {
        return Ok(DecideOutcome::NotFound);
    };
    crate::audit::insert_approval_audit_in(&mut *tx, principal, &tool, audit_reason, Some(&turn_id), resolution, rationale.as_deref(), None).await?;
    let moved: Option<Option<Uuid>> = sqlx::query_scalar(
        "UPDATE approval_request SET state = $2, resolution = $3, decided_at = now() \
         WHERE id = $1 AND parked AND state = 'pending' AND expires_at > now() AND arguments_sha256 = $4 \
           AND (($5::uuid IS NOT NULL AND principal = $5) OR $6::bool) \
         RETURNING agent_run_id",
    )
    .bind(approval_id)
    .bind(state)
    .bind(resolution)
    .bind(digest)
    .bind(caller)
    .bind(operator_deny)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Some(run)) = moved else {
        tx.rollback().await?;
        return classify_refusal(pool, approval_id, caller, operator_deny, digest).await;
    };
    let resumed = sqlx::query(
        "UPDATE agent_run SET status = 'pending' \
         WHERE id = $1 AND status = 'waiting' AND parked_call->>'approval_id' = $2",
    )
    .bind(run)
    .bind(approval_id.to_string())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if resumed == 0 {
        tx.rollback().await?;
        return Ok(DecideOutcome::NotFound);
    }
    tx.commit().await?;
    Ok(DecideOutcome::Decided { agent_run_id: run, state })
}

/// After a rolled-back decision: `Mismatch` only for a request this decider could decide with the right digest, else `NotFound`. Read-only
/// and informational; a race here changes the error code, never a state.
async fn classify_refusal(pool: &PgPool, id: Uuid, caller: Option<Uuid>, operator_deny: bool, digest: &str) -> anyhow::Result<DecideOutcome> {
    let mismatch: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM approval_request WHERE id = $1 AND parked AND state = 'pending' AND expires_at > now() \
            AND arguments_sha256 <> $2 AND (($3::uuid IS NOT NULL AND principal = $3) OR $4::bool))",
    )
    .bind(id)
    .bind(digest)
    .bind(caller)
    .bind(operator_deny)
    .fetch_one(pool)
    .await?;
    Ok(if mismatch { DecideOutcome::Mismatch } else { DecideOutcome::NotFound })
}

/// P9: expires up to `limit` parked requests past `expires_at` (`expired` / `timeout`) and puts their runs `waiting` -> `pending`, each in
/// its own transaction with the same predicates as [`decide_parked`] (so exactly one of decision, expiry and task end wins). Returns how
/// many were expired. A request whose run is not waiting on it is left as it is (rolled back).
pub async fn expire_parked(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let due: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM approval_request WHERE parked AND state = 'pending' AND expires_at <= now() ORDER BY expires_at, id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await?;
    let mut n = 0;
    for id in due {
        let mut tx = pool.begin().await?;
        let moved: Option<Option<Uuid>> = sqlx::query_scalar(
            "UPDATE approval_request SET state = 'expired', resolution = 'timeout', decided_at = now() \
             WHERE id = $1 AND parked AND state = 'pending' AND expires_at <= now() RETURNING agent_run_id",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(Some(run)) = moved else { continue };
        let resumed = sqlx::query(
            "UPDATE agent_run SET status = 'pending' \
             WHERE id = $1 AND status = 'waiting' AND parked_call->>'approval_id' = $2",
        )
        .bind(run)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if resumed == 0 {
            continue; // dropping `tx` rolls back
        }
        tx.commit().await?;
        n += 1;
    }
    Ok(n)
}

/// A pending parked request as the API shows it: the stored fields, the run's label, and the arguments for the owner only.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ParkedApproval {
    #[sqlx(flatten)]
    pub row: ApprovalRow,
    pub agent_run_id: Option<Uuid>,
    pub agent_profile: Option<String>,
    /// `parked_call->>'canonical_args'`, only when the caller is the request's principal.
    pub canonical_args: Option<String>,
}

const PARKED_SELECT: &str = "SELECT a.id, a.principal, u.username, a.turn_id, a.channel_instance, a.conversation_ref, a.tool, \
     a.source, a.reasons, a.rewritten_by, a.arguments_sha256, a.state, a.resolution, a.created_at, a.expires_at, \
     a.decided_at, a.rationale, a.agent_run_id, r.profile AS agent_profile, \
     CASE WHEN a.principal = $1 THEN r.parked_call->>'canonical_args' END AS canonical_args \
     FROM approval_request a LEFT JOIN \"user\" u ON u.id = a.principal LEFT JOIN agent_run r ON r.id = a.agent_run_id \
     WHERE a.parked AND a.state = 'pending' AND a.expires_at > now()";

/// The principal's pending, unexpired parked requests, newest first (P8). `canonical_args` is the parked call's arguments.
pub async fn list_parked_pending(pool: &PgPool, principal: Uuid) -> anyhow::Result<Vec<ParkedApproval>> {
    Ok(sqlx::query_as(&format!("{PARKED_SELECT} AND a.principal = $1 ORDER BY a.created_at DESC, a.id DESC"))
        .bind(principal)
        .fetch_all(pool)
        .await?)
}

/// One pending, unexpired parked request by id. `canonical_args` is filled only when `caller` is the request's principal.
pub async fn get_parked_pending(pool: &PgPool, id: Uuid, caller: Option<Uuid>) -> anyhow::Result<Option<ParkedApproval>> {
    Ok(sqlx::query_as(&format!("{PARKED_SELECT} AND a.id = $2"))
        .bind(caller)
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// The parked call's arguments (`parked_call->>'canonical_args'`) of a pending parked request, for its principal only.
pub async fn parked_arguments(pool: &PgPool, approval_id: Uuid, principal: Uuid) -> anyhow::Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT r.parked_call->>'canonical_args' FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id \
         WHERE a.id = $1 AND a.principal = $2 AND a.parked AND a.state = 'pending' AND a.expires_at > now() \
           AND r.status = 'waiting' AND r.parked_call->>'approval_id' = $3",
    )
    .bind(approval_id)
    .bind(principal)
    .bind(approval_id.to_string())
    .fetch_optional(pool)
    .await?
    .flatten())
}
