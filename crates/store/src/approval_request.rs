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

pub(crate) const COLUMNS: &str = "a.id, a.principal, u.username, a.turn_id, a.channel_instance, a.conversation_ref, a.tool, \
     a.source, a.reasons, a.rewritten_by, a.arguments_sha256, a.state, a.resolution, a.created_at, a.expires_at, \
     a.decided_at, a.rationale, a.agent_run_id, r.profile AS agent_profile, r.mode AS agent_mode, \
     r.api_key_id AS agent_api_key_id, r.api_key_name AS agent_api_key_name, a.parked, \
     (a.announced_at IS NOT NULL) AS announced, a.decided_by_delegate, dd.username AS decided_by_username, dd.integration AS decided_by_integration, a.required_resources, \
     r.started_via, pt.id AS parent_task_id, pt.external_id AS parent_task_external_id";

/// The `FROM` and joins every [`COLUMNS`] select shares.
pub(crate) const FROM_JOINS: &str = r#"FROM approval_request a LEFT JOIN "user" u ON u.id = a.principal LEFT JOIN agent_run r ON r.id = a.agent_run_id LEFT JOIN "user" dd ON dd.id = a.decided_by_delegate LEFT JOIN task ct ON ct.id = r.task_id LEFT JOIN task pt ON pt.id = ct.parent_task_id"#;

pub use crate::approval_live::{
    decide_live, find_pending_by_code, get_many, owner_of_approval, owners_of_approvals, pending_page, pending_page_in, state_of, Check,
    LiveDecision, LiveOutcome, Settled,
};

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
    /// The `invoke` resources the call needs (O3, migration 0106); `None` records nothing and makes the request not decidable by a delegate.
    pub required_resources: Option<Vec<String>>,
    /// SHA-256 hex of the channel `/approve` code of a live request, stored while it is pending (cleared on every path out of `pending`);
    /// `None` for a request with no channel code.
    pub channel_code_hash: Option<String>,
    /// The anonymous owner's channel-native subject (migration 0116); `None` for a linked owner. NULL never matches an anonymous decider.
    pub owner_subject: Option<String>,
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
    /// The subagent run the request was raised inside (`None` for a turn's own call, or once the run is erased).
    pub agent_run_id: Option<Uuid>,
    /// The run's profile and mode, from the joined `agent_run` row (`None` with the run).
    pub agent_profile: Option<String>,
    pub agent_mode: Option<String>,
    /// The API key that started that run, when one did (`agent_run.api_key_id` / `api_key_name`, migration 0101).
    pub agent_api_key_id: Option<Uuid>,
    pub agent_api_key_name: Option<String>,
    /// Whether the request is a parked background run's (durable, not registry-backed).
    pub parked: bool,
    /// Whether the request's channel notice was delivered (`announced_at IS NOT NULL`, docs/specs/2026-11-25-v2-parked-approval-notices.md A7).
    pub announced: bool,
    /// The delegate that decided the request (resolution `delegate`, migration 0103) and their current username; `None` otherwise, and
    /// `None` once that user's erase cleared the column.
    pub decided_by_delegate: Option<Uuid>,
    pub decided_by_username: Option<String>,
    /// Whether that delegate is an integration user (`None` with `decided_by_username`).
    pub decided_by_integration: Option<bool>,
    /// See [`NewApproval::required_resources`]. Never sent to a client.
    pub required_resources: Option<Vec<String>>,
    /// `capability:<name>` when a capability started the run the request was raised in (`agent_run.started_via`); `None` for a turn's own
    /// call, a model-started run and an erased run.
    pub started_via: Option<String>,
    /// The parent task of that run's task and its external id (`None` without a run or a parent).
    pub parent_task_id: Option<Uuid>,
    pub parent_task_external_id: Option<String>,
}

/// The delegate behind a decision (D10): who decided and the grant that allowed it. Stored on the row; the audit principal stays the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegateDecision {
    pub delegate: Uuid,
    pub grant_id: Uuid,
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
    /// The subagent run the request was raised inside (`authz_audit.agent_run_id`).
    pub agent_run: Option<Uuid>,
}

/// A request raised by a parked background run: the same fields as the main gate's row; [`crate::agent_run::park_run`] sets
/// `agent_run_id` and `parked`.
pub type NewParkedApproval = NewApproval;

pub async fn insert(pool: &PgPool, a: &NewApproval) -> anyhow::Result<()> {
    let mut conn = pool.acquire().await?;
    insert_in(&mut conn, a, None, false, None).await
}

/// The one insert of a request row, on a caller-chosen connection (the park transaction inserts it with `agent_run_id` and `parked`).
///
/// With `Some(fence)` the insert runs in a transaction (a savepoint when `conn` is already in one, as the park transaction's is) whose
/// first statement is [`fence`](crate::fence::fence): a turn another process took over inserts no row and fails `Fenced` (`is_fenced`).
pub async fn insert_in(
    conn: &mut sqlx::PgConnection,
    a: &NewApproval,
    agent_run_id: Option<Uuid>,
    parked: bool,
    fence: Option<&crate::fence::Fence>,
) -> anyhow::Result<()> {
    use sqlx::Connection as _;
    let Some(f) = fence else {
        return insert_row(conn, a, agent_run_id, parked).await;
    };
    let mut tx = conn.begin().await?;
    crate::fence::fence(&mut tx, f).await?;
    insert_row(&mut tx, a, agent_run_id, parked).await?;
    tx.commit().await?;
    Ok(())
}

async fn insert_row(conn: &mut sqlx::PgConnection, a: &NewApproval, agent_run_id: Option<Uuid>, parked: bool) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, \
         reasons, rewritten_by, arguments_sha256, rationale, expires_at, agent_run_id, parked, required_resources, \
         channel_code_hash, owner_subject) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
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
    .bind(&a.required_resources)
    .bind(&a.channel_code_hash)
    .bind(&a.owner_subject)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Inserts a request a capability run's park was refused for (spec C13, C17): born terminal (`state = 'refused'`, `resolution` one of
/// `repeat_declined` / `approval_backlog`, `decided_at = now()`), parked, with no channel code and no owner subject. The migration's
/// trigger writes no `created` event for it.
pub async fn insert_refused_in(conn: &mut sqlx::PgConnection, a: &NewApproval, agent_run_id: Uuid, resolution: &str) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, \
         reasons, rewritten_by, arguments_sha256, rationale, expires_at, agent_run_id, parked, required_resources, \
         channel_code_hash, owner_subject, state, resolution, decided_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, true, $14, NULL, NULL, 'refused', $15, now())",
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
    .bind(&a.required_resources)
    .bind(resolution)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

const RESOLVE_SQL: &str = "UPDATE approval_request SET state = $2, resolution = $3, decided_at = now(), channel_code_hash = NULL, owner_subject = NULL, \
                           decided_by_delegate = $4, decided_grant_id = $5 WHERE id = $1 AND state = 'pending'";

/// Writes the audit row and moves the approval out of `pending` in one transaction. Returns `false` (nothing
/// written, audit included) when the row is not pending, so a lost race leaves exactly one audit row.
pub async fn resolve_with_audit(
    pool: &PgPool,
    id: Uuid,
    state: &str,
    resolution: &str,
    audit: &ApprovalAudit<'_>,
) -> anyhow::Result<bool> {
    resolve_with_audit_by(pool, id, state, resolution, audit, None, None).await
}

/// [`resolve_with_audit`] for a decision a delegate took (D10): the delegate and the grant are stored on the row with the resolution.
pub async fn resolve_with_audit_by(
    pool: &PgPool,
    id: Uuid,
    state: &str,
    resolution: &str,
    audit: &ApprovalAudit<'_>,
    by: Option<DelegateDecision>,
    fence: Option<&crate::fence::Fence>,
) -> anyhow::Result<bool> {
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    crate::audit::insert_approval_audit_in(
        &mut *tx,
        audit.principal,
        audit.qualified_tool,
        audit.reason,
        Some(audit.turn_id),
        audit.via,
        audit.rationale,
        audit.agent_run,
    )
    .await?;
    let updated = sqlx::query(RESOLVE_SQL)
        .bind(id)
        .bind(state)
        .bind(resolution)
        .bind(by.map(|d| d.delegate))
        .bind(by.map(|d| d.grant_id))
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
    resolve_row_by(pool, id, state, resolution, None).await
}

/// [`resolve_row`] keeping the delegate and grant of a delegate's decision (the fallback of a failed audited write must not turn a
/// `delegate` resolution into one with no named decider).
pub async fn resolve_row_by(pool: &PgPool, id: Uuid, state: &str, resolution: &str, by: Option<DelegateDecision>) -> anyhow::Result<bool> {
    let r = sqlx::query(RESOLVE_SQL)
        .bind(id)
        .bind(state)
        .bind(resolution)
        .bind(by.map(|d| d.delegate))
        .bind(by.map(|d| d.grant_id))
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Closes a stale row: `pending` and more than `older_than` past its `expires_at` (nothing resolves such a row any more).
/// One conditional update; returns whether this call closed it.
pub async fn resolve_stale(pool: &PgPool, id: Uuid, older_than: Duration) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE approval_request SET state = 'cancelled', resolution = 'record_failed', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
         WHERE id = $1 AND state = 'pending' AND NOT parked AND expires_at < now() - $2",
    )
    .bind(id)
    .bind(older_than)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() > 0)
}

pub async fn get(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ApprovalRow>> {
    Ok(sqlx::query_as(&format!(
        r#"SELECT {COLUMNS} {FROM_JOINS} WHERE a.id = $1"#
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// The `state` filter of the list reads: a stale pending row (past `expires_at`, not yet swept) counts as `expired`, not as `pending`;
/// any other value matches the stored state.
const STATE_FILTER: &str = "(CASE $2::text \
         WHEN 'expired' THEN (a.state = 'expired' OR (a.state = 'pending' AND a.expires_at <= now())) \
         WHEN 'pending' THEN (a.state = 'pending' AND a.expires_at > now()) \
         ELSE a.state = $2 END)";

/// One keyset page, newest first (`created_at DESC, id DESC`): the rows strictly older than `after` in that order,
/// at most `limit` of them (callers ask for one extra row to learn whether more remain).
pub async fn list_page(
    pool: &PgPool,
    principal: Option<Uuid>,
    state: Option<&str>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
    include_refused: bool,
) -> anyhow::Result<Vec<ApprovalRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        r#"SELECT {COLUMNS} {FROM_JOINS}
            WHERE ($1::uuid IS NULL OR a.principal = $1)
              AND ($2::text IS NULL OR {STATE_FILTER})
              AND ($3::timestamptz IS NULL OR (a.created_at, a.id) < ($3, $4))
              AND ($6 OR a.state <> 'refused')
            ORDER BY a.created_at DESC, a.id DESC LIMIT $5"#
    ))
    .bind(principal)
    .bind(state)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .bind(include_refused)
    .fetch_all(pool)
    .await?)
}

/// [`list_page`] over a SET of principals (`principal = ANY`): the delegated reads' one query for every visible target. An empty set
/// matches nothing.
pub async fn list_page_for(
    pool: &PgPool,
    principals: &[Uuid],
    state: Option<&str>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
    include_refused: bool,
) -> anyhow::Result<Vec<ApprovalRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        r#"SELECT {COLUMNS} {FROM_JOINS}
            WHERE a.principal = ANY($1)
              AND ($2::text IS NULL OR {STATE_FILTER})
              AND ($3::timestamptz IS NULL OR (a.created_at, a.id) < ($3, $4))
              AND ($6 OR a.state <> 'refused')
            ORDER BY a.created_at DESC, a.id DESC LIMIT $5"#
    ))
    .bind(principals)
    .bind(state)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .bind(include_refused)
    .fetch_all(pool)
    .await?)
}

/// A `pending`, non-parked row this long past `expires_at` is cancelled by [`cancel_pending_for_dead_owners`] whatever its owner, even
/// when it cannot be attributed to one (the gate resolves a live approval within seconds of its deadline, so nothing is still about to
/// resolve a row this old).
pub const STALE_PENDING_AFTER: Duration = Duration::from_secs(30);

/// Cancels (`coordinator_restart`) every `pending`, non-parked row whose UNFINISHED turn or agent run belongs to one of `dead`, plus
/// rows more than `stale_after` past `expires_at` (unattributable leftovers). A row whose turn has ended belongs to no live turn, so
/// only that stale clause cancels it. Returns how many.
///
/// The UPDATE runs in a transaction that starts with `SET LOCAL lock_timeout = '2s'`: a frozen owner holding a row lock fails the call
/// (SQLSTATE 55P03) instead of blocking it forever; the next call repeats the sweep.
pub async fn cancel_pending_for_dead_owners(
    pool: &PgPool,
    dead: &[Uuid],
    stale_after: Duration,
) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '2s'").execute(&mut *tx).await?;
    let n = sqlx::query(
        "UPDATE approval_request a SET state = 'cancelled', resolution = 'coordinator_restart', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
         WHERE a.state = 'pending' AND NOT a.parked AND ( \
           EXISTS (SELECT 1 FROM turn t WHERE t.state <> 'ended' AND t.id::text = a.turn_id AND t.owner_instance = ANY($1)) \
           OR EXISTS (SELECT 1 FROM agent_run r WHERE r.id = a.agent_run_id AND r.owner_instance = ANY($1)) \
           OR a.expires_at < now() - make_interval(secs => $2))",
    )
    .bind(dead)
    .bind(stale_after.as_secs_f64())
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok(n)
}

/// Cancels ONE turn's `pending` rows that are not parked, resolution `coordinator_restart`: the per-turn form of [`cancel_pending_for_dead_owners`] for
/// restart recovery of a turn another process owned (docs/specs/2026-11-30-v2-durable-turns.md T7). Returns how many were cancelled.
pub async fn cancel_pending_for_turn(exec: impl sqlx::PgExecutor<'_>, turn_id: &str) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE approval_request SET state = 'cancelled', resolution = 'coordinator_restart', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
         WHERE turn_id = $1 AND state = 'pending' AND NOT parked",
    )
    .bind(turn_id)
    .execute(exec)
    .await?
    .rows_affected())
}

/// [`cancel_pending_for_turn`] for the resumed turn's own heal: with `Some(fence)` the update runs in a transaction that starts with
/// [`fence`](crate::fence::fence), so a turn another process took over cancels nothing and fails `Fenced` (`is_fenced`).
pub async fn cancel_pending_for_turn_fenced(
    pool: &PgPool,
    turn_id: &str,
    fence: Option<&crate::fence::Fence>,
) -> Result<u64, crate::fence::FenceError> {
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let n = cancel_pending_for_turn(&mut *tx, turn_id).await?;
    tx.commit().await?;
    Ok(n)
}

/// Deletes resolved rows decided more than `age` ago (spec section 3), in `PRUNE_BATCH_SIZE` batches like
/// `inbound::prune_inbound_seen`. Pending rows are never deleted. Also prunes the event log, but the returned count is request rows only.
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
    // The event log (migration 0116) ages out with the rows it describes.
    crate::approval_event::prune_older_than(pool, age).await?;
    Ok(total)
}

// ---- parked run approvals (docs/specs/2026-11-24-v2-agent-run-approvals.md) ----
//
// LOCK ORDER, one for every writer of parked state: task -> agent_run -> approval_request.
//   * `park_run` locks the task, then the run (its fenced UPDATE), then INSERTS a new request row (nothing else can hold it).
//   * `decide_parked` and `expire_parked` read the request's `agent_run_id` WITHOUT a lock, lock that run row, and only then lock and
//     update the request row (re-checking the whole predicate under the locks). They never touch the task.
//   * `agent_run::finish_pending_of_ended_tasks` ends the runs first (locking them in `ORDER BY id`), then cancels their requests.
//   * erasure (conversation, principal) locks the task rows it scrubs, then `SELECT id FROM agent_run ... ORDER BY id FOR UPDATE`, then
//     cancels those runs' pending parked requests, then deletes. A park that committed earlier is visible to that cancel; a park that
//     comes later blocks on the run lock and is fenced once the run is deleted.
// The notice outbox (`approval_notice`, docs/specs/2026-11-25-v2-parked-approval-notices.md A1, A2) comes LAST: every resolution path locks
// task -> agent_run -> approval_request and only then touches that request's notice rows (`approval_notice::settle_resolved`, in the same
// transaction as the state change); the notice worker locks request (SKIP LOCKED) -> notice and never a run or a task.
// `parked_pending_run_uq` (migration 0078) allows one pending parked request per run. Deadlocks (40P01) and serialization failures
// (40001) are still classified retryable ([`retry_once`]) as a belt and braces.

/// True when `e` is (or wraps) a Postgres deadlock (SQLSTATE 40P01) or serialization failure (40001).
pub(crate) fn is_retryable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>()
            .and_then(|e| e.as_database_error())
            .and_then(|d| d.code())
            .is_some_and(|code| code == "40P01" || code == "40001")
    })
}

/// Runs `f`; on a retryable error ([`is_retryable`]) runs it once more. Every attempt is its own transaction, so a retry starts clean.
pub(crate) async fn retry_once<T, F, Fut>(mut f: F) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<T>>,
{
    match f().await {
        Err(e) if is_retryable(&e) => {
            tracing::debug!(error = %e, "retrying a parked-approval transaction after a deadlock or serialization failure");
            f().await
        }
        other => other,
    }
}

/// What the decider wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkedDecision {
    Approve,
    Deny,
}

/// Who decides: the request's own principal, an operator (who may only deny), or a delegate of the owner (approve or deny).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decider {
    Owner(Uuid),
    Operator,
    /// A delegate holding `approvals_decide` on the owner (D9, D10): the grant is re-checked inside the decision's own statement.
    Delegate { delegate: Uuid, grant_id: Uuid },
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

/// ONE transaction, lock order run -> request (module comment). The request's head (and its `agent_run_id`) is read without a lock;
/// the run row is locked `FOR UPDATE`; the audit row is written; then the request moves out of `pending` under the full predicate
/// (parked, pending, unexpired, digest, and `principal = caller` or an operator deny, with RETURNING `agent_run_id`); then the run goes
/// `waiting` -> `pending` only if it is waiting on this very approval. A statement that touches 0 rows rolls the transaction back (the
/// audit row too). An operator approve matches nothing. `resolution` is the CHECK value (`api` for the owner, `admin` for an operator,
/// `channel`); `via` is the audit's `via` (`Surface::via`: `api`, or `admin:<operator uuid>`). The audit row carries the run. A deadlock or serialization failure is retried once.
pub async fn decide_parked(
    pool: &PgPool,
    approval_id: Uuid,
    decision: ParkedDecision,
    decider: Decider,
    digest: &str,
    resolution: &str,
    via: &str,
) -> anyhow::Result<DecideOutcome> {
    retry_once(|| decide_parked_once(pool, approval_id, decision, decider, digest, resolution, via)).await
}

async fn decide_parked_once(
    pool: &PgPool,
    approval_id: Uuid,
    decision: ParkedDecision,
    decider: Decider,
    digest: &str,
    resolution: &str,
    via: &str,
) -> anyhow::Result<DecideOutcome> {
    let (state, audit_reason): (&'static str, &str) = match decision {
        ParkedDecision::Approve => ("approved", "approved"),
        ParkedDecision::Deny => ("denied", "denied"),
    };
    let caller = match decider {
        Decider::Owner(p) => Some(p),
        Decider::Operator | Decider::Delegate { .. } => None,
    };
    let by = match decider {
        Decider::Delegate { delegate, grant_id } => Some(DelegateDecision { delegate, grant_id }),
        _ => None,
    };
    let operator_deny = decider == Decider::Operator && decision == ParkedDecision::Deny;
    let mut tx = pool.begin().await?;
    let head: Option<(Uuid, String, String, Option<String>, Option<Uuid>)> =
        sqlx::query_as("SELECT principal, tool, turn_id, rationale, agent_run_id FROM approval_request WHERE id = $1")
            .bind(approval_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((principal, tool, turn_id, rationale, run)) = head else {
        return Ok(DecideOutcome::NotFound);
    };
    let Some(run) = run else {
        // An orphan (no run): nothing to resume, nothing to decide. The expiry sweep cancels it.
        tx.rollback().await?;
        return classify_refusal(pool, approval_id, caller, operator_deny, digest, by).await;
    };
    // Lock the run FIRST (task -> agent_run -> approval_request). A missing row means the run is gone; the UPDATE below then moves nothing.
    sqlx::query("SELECT id FROM agent_run WHERE id = $1 FOR UPDATE").bind(run).fetch_optional(&mut *tx).await?;
    // Auditing with the HEAD's principal (read before any lock) is safe: the audit row is committed only together with the UPDATE below,
    // and that UPDATE pins the principal (`principal = caller` for the owner; an operator deny is by design for any principal, and the audit
    // names the request's principal). If the UPDATE moves nothing, the transaction rolls back and the audit row with it. `principal` never
    // changes on a row, so the head cannot differ from the locked row.
    crate::audit::insert_approval_audit_in(&mut *tx, principal, &tool, audit_reason, Some(&turn_id), via, rationale.as_deref(), Some(run)).await?;
    let moved: Option<Option<Uuid>> = sqlx::query_scalar(&format!(
        "UPDATE approval_request SET state = $2, resolution = $3, decided_at = now(), channel_code_hash = NULL, owner_subject = NULL, \
                decided_by_delegate = $8, decided_grant_id = $9 \
         WHERE id = $1 AND parked AND state = 'pending' AND expires_at > now() AND arguments_sha256 = $4 AND agent_run_id = $7 \
           AND (($5::uuid IS NOT NULL AND principal = $5) OR $6::bool OR ($8::uuid IS NOT NULL AND {})) \
         RETURNING agent_run_id",
        crate::access_grant::decider_grant_sql("$9", "$8", "approval_request.principal"),
    ))
    .bind(approval_id)
    .bind(state)
    .bind(resolution)
    .bind(digest)
    .bind(caller)
    .bind(operator_deny)
    .bind(run)
    .bind(by.map(|d| d.delegate))
    .bind(by.map(|d| d.grant_id))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(Some(run)) = moved else {
        tx.rollback().await?;
        return classify_refusal(pool, approval_id, caller, operator_deny, digest, by).await;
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
    // A2: no follow-up for a decision made in the conversation (the decider got a reply); otherwise the surface is the API's or an operator's.
    let surface = match resolution {
        "channel" => None,
        "admin" => Some(crate::approval_notice::Surface::Operator),
        "delegate" => Some(crate::approval_notice::Surface::Delegate),
        _ => Some(crate::approval_notice::Surface::ApprovalUi),
    };
    crate::approval_notice::settle_resolved(&mut tx, &[approval_id], surface).await?;
    tx.commit().await?;
    Ok(DecideOutcome::Decided { agent_run_id: run, state })
}

/// After a rolled-back decision: `Mismatch` only for a request this decider could decide with the right digest, else `NotFound`. Read-only
/// and informational; a race here changes the error code, never a state.
async fn classify_refusal(
    pool: &PgPool,
    id: Uuid,
    caller: Option<Uuid>,
    operator_deny: bool,
    digest: &str,
    by: Option<DelegateDecision>,
) -> anyhow::Result<DecideOutcome> {
    let mismatch: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM approval_request WHERE id = $1 AND parked AND state = 'pending' AND expires_at > now() \
            AND arguments_sha256 <> $2 AND (($3::uuid IS NOT NULL AND principal = $3) OR $4::bool OR ($5::uuid IS NOT NULL AND {})))",
        crate::access_grant::decider_grant_sql("$6", "$5", "approval_request.principal"),
    ))
    .bind(id)
    .bind(digest)
    .bind(caller)
    .bind(operator_deny)
    .bind(by.map(|d| d.delegate))
    .bind(by.map(|d| d.grant_id))
    .fetch_one(pool)
    .await?;
    Ok(if mismatch { DecideOutcome::Mismatch } else { DecideOutcome::NotFound })
}

/// P9 (TEST-ONLY wrapper: production calls [`expire_parked_detailed`], which this counts): resolves up to `limit` pending parked requests, each in its own transaction (lock order in the module comment), and returns how
/// many it resolved. A candidate is a request that is past `expires_at` OR an ORPHAN. The exact rules:
///   * LINKED (its run exists, is `waiting`, and `parked_call->>'approval_id'` is this request) and DUE: the request becomes `expired` /
///     `timeout` and the run `waiting` -> `pending` (same predicates as [`decide_parked`], so exactly one of decision, expiry and task
///     end wins). A linked request that is not due is left alone.
///   * ORPHAN (pending and parked, but `agent_run_id` is NULL, or the run is not `waiting` on it; a run that was erased has its column
///     set NULL): the request becomes `cancelled` / `turn_cancelled` whether due or not, and no run is touched. It is COMMITTED, so it
///     never starves the rows behind it.
/// Every resolution also writes its `authz_audit` row in the same transaction (reason `expired` / `cancelled`, `via`
/// `channel:<instance>`, the run in `agent_run_id`).
/// A deadlock or serialization failure is retried once; if it repeats, that row is skipped (the next sweep takes it).
#[doc(hidden)]
pub async fn expire_parked(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    Ok(expire_parked_detailed(pool, limit).await?.0.len() as u64)
}

/// [`expire_parked`], returning each resolved request's id and the state it moved to (`expired`, or `cancelled` for an orphan), so the
/// caller can announce and count each one exactly once, and how many rows were skipped on a NON-retryable error.
///
/// A per-row error never discards the rows already committed in this call: it is logged (the id and the error, no content), the row is
/// skipped, and the walk goes on. The candidates are read in keyset pages ordered by `(expires_at, id)`, each page starting after the
/// last row of the previous one, so a persistently failing row (always first in that order) cannot starve the rows behind it. The walk
/// stops at `limit` resolved rows, at `limit` skipped rows (the cap on skips per call), or when no candidate is left. `Err` is only for
/// the FIRST page's candidate read, which has resolved nothing yet; a later page's read failure returns what was resolved.
pub async fn expire_parked_detailed(pool: &PgPool, limit: i64) -> anyhow::Result<(Vec<(Uuid, &'static str)>, u64)> {
    let mut resolved: Vec<(Uuid, &'static str)> = Vec::new();
    let mut errors = 0u64;
    let mut skipped = 0i64;
    let mut cursor: Option<(chrono::DateTime<chrono::Utc>, Uuid)> = None;
    loop {
        let (after_ts, after_id) = match cursor {
            Some((ts, id)) => (Some(ts), Some(id)),
            None => (None, None),
        };
        let due: Result<Vec<(chrono::DateTime<chrono::Utc>, Uuid)>, sqlx::Error> = sqlx::query_as(
            "SELECT a.expires_at, a.id FROM approval_request a LEFT JOIN agent_run r ON r.id = a.agent_run_id \
             WHERE a.parked AND a.state = 'pending' \
               AND (a.expires_at <= now() OR r.id IS NULL OR r.status <> 'waiting' OR r.parked_call->>'approval_id' IS DISTINCT FROM a.id::text) \
               AND ($2::timestamptz IS NULL OR (a.expires_at, a.id) > ($2, $3)) \
             ORDER BY a.expires_at, a.id LIMIT $1",
        )
        .bind(limit)
        .bind(after_ts)
        .bind(after_id)
        .fetch_all(pool)
        .await;
        let due = match due {
            Ok(due) => due,
            // The first page has resolved nothing: the caller sees the error. A later page's read failing must not drop the rows
            // already committed above (they still need their announcement), so it ends the walk with what was resolved.
            Err(e) if cursor.is_none() => return Err(e.into()),
            Err(e) => {
                tracing::warn!(error = %e, "reading the next page of parked approvals failed; the sweep resumes next tick");
                return Ok((resolved, errors + 1));
            }
        };
        let fetched = due.len() as i64;
        for (ts, id) in due {
            cursor = Some((ts, id));
            match retry_once(|| resolve_one_parked(pool, id)).await {
                Ok(Some(state)) => resolved.push((id, state)),
                Ok(None) => {}
                Err(e) if is_retryable(&e) => {
                    tracing::warn!(approval = %id, error = %e, "expire_parked: skipped after a repeated deadlock");
                    skipped += 1;
                }
                Err(e) => {
                    tracing::error!(approval = %id, error = %e, "expire_parked: a parked request failed to resolve; skipped");
                    errors += 1;
                    skipped += 1;
                }
            }
            if resolved.len() as i64 >= limit || skipped >= limit {
                return Ok((resolved, errors));
            }
        }
        if fetched < limit {
            return Ok((resolved, errors));
        }
    }
}

/// The audit rows of requests the SYSTEM resolved (an expiry, an orphan cancel, a task end, an erase), written in the SAME transaction as
/// the state change, one `deny` row per request (`reason` `expired` or `cancelled`), naming the request's principal, the run
/// (`agent_run_id`, still set at this point), and `via` as the main gate does for a timeout: `channel:<channel_instance>`
/// (`Surface::Channel.via`). The turn id and rationale are the request's. Never the arguments.
pub(crate) async fn audit_system_resolution(conn: &mut sqlx::PgConnection, ids: &[Uuid], reason: &str) -> anyhow::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO authz_audit (principal, resource, verb, verdict, reason, turn_id, via, rationale, agent_run_id, created_at) \
         SELECT principal, 'approval:' || tool, 'invoke', 'deny', $2, turn_id, 'channel:' || channel_instance, rationale, agent_run_id, now() \
         FROM approval_request WHERE id = ANY($1)",
    )
    .bind(ids)
    .bind(reason)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// One transaction of [`expire_parked`]: run lock, then request lock, then the decision by the rules above. Returns whether it resolved.
async fn resolve_one_parked(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<&'static str>> {
    let mut tx = pool.begin().await?;
    let head: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT agent_run_id FROM approval_request WHERE id = $1").bind(id).fetch_optional(&mut *tx).await?;
    let Some(run) = head else { return Ok(None) };
    if let Some(run) = run {
        sqlx::query("SELECT id FROM agent_run WHERE id = $1 FOR UPDATE").bind(run).fetch_optional(&mut *tx).await?;
    }
    // Under the locks: the request must still be pending and parked; `linked` and `due` are read in the same statement as the row lock.
    let seen: Option<(bool, bool)> = sqlx::query_as(
        "SELECT a.expires_at <= now(), COALESCE(r.status = 'waiting' AND r.parked_call->>'approval_id' = a.id::text, false) \
         FROM approval_request a LEFT JOIN agent_run r ON r.id = a.agent_run_id \
         WHERE a.id = $1 AND a.parked AND a.state = 'pending' FOR UPDATE OF a",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((due, linked)) = seen else { return Ok(None) };
    let state: &'static str = if linked {
        if !due {
            return Ok(None);
        }
        sqlx::query("UPDATE approval_request SET state = 'expired', resolution = 'timeout', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        let resumed = sqlx::query(
            "UPDATE agent_run SET status = 'pending' \
             WHERE id = (SELECT agent_run_id FROM approval_request WHERE id = $1) AND status = 'waiting' AND parked_call->>'approval_id' = $2",
        )
        .bind(id)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if resumed == 0 {
            return Ok(None); // dropping `tx` rolls back
        }
        audit_system_resolution(&mut tx, &[id], "expired").await?;
        crate::approval_notice::settle_resolved(&mut tx, &[id], Some(crate::approval_notice::Surface::Expiry)).await?;
        "expired"
    } else {
        sqlx::query("UPDATE approval_request SET state = 'cancelled', resolution = 'turn_cancelled', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        audit_system_resolution(&mut tx, &[id], "cancelled").await?;
        crate::approval_notice::settle_resolved(&mut tx, &[id], Some(crate::approval_notice::Surface::TaskEnded)).await?;
        "cancelled"
    };
    tx.commit().await?;
    Ok(Some(state))
}

/// A pending parked request as the API shows it: the stored fields and the run's label (never the arguments).
#[derive(Clone, sqlx::FromRow)]
pub struct ParkedApproval {
    #[sqlx(flatten)]
    pub row: ApprovalRow,
    /// Always `None`: the list and the SSE snapshot never fetch the arguments (the query projects NULL). The owner's arguments come from
    /// [`parked_arguments`], for one request at a time.
    pub canonical_args: Option<String>,
}

/// Hand-written so the arguments never reach a log line: `canonical_args` prints as `<redacted>` (or `None`).
impl std::fmt::Debug for ParkedApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParkedApproval")
            .field("row", &self.row)
            .field("canonical_args", &self.canonical_args.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

const PARKED_SELECT: &str = "SELECT a.id, a.principal, u.username, a.turn_id, a.channel_instance, a.conversation_ref, a.tool, \
     a.source, a.reasons, a.rewritten_by, a.arguments_sha256, a.state, a.resolution, a.created_at, a.expires_at, \
     a.decided_at, a.rationale, a.agent_run_id, r.profile AS agent_profile, r.mode AS agent_mode, \
     r.api_key_id AS agent_api_key_id, r.api_key_name AS agent_api_key_name, a.parked, \
     (a.announced_at IS NOT NULL) AS announced, a.decided_by_delegate, dd.username AS decided_by_username, dd.integration AS decided_by_integration, a.required_resources, \
     r.started_via, pt.id AS parent_task_id, pt.external_id AS parent_task_external_id, NULL::text AS canonical_args \
     FROM approval_request a LEFT JOIN \"user\" u ON u.id = a.principal LEFT JOIN agent_run r ON r.id = a.agent_run_id \
     LEFT JOIN \"user\" dd ON dd.id = a.decided_by_delegate \
     LEFT JOIN task ct ON ct.id = r.task_id LEFT JOIN task pt ON pt.id = ct.parent_task_id \
     WHERE a.parked AND a.state = 'pending' AND a.expires_at > now()";

/// The principal's pending, unexpired parked requests, newest first. `canonical_args` is NULL: the arguments are not read.
pub async fn list_parked_pending(pool: &PgPool, principal: Uuid) -> anyhow::Result<Vec<ParkedApproval>> {
    Ok(sqlx::query_as(&format!("{PARKED_SELECT} AND a.principal = $1 ORDER BY a.created_at DESC, a.id DESC"))
        .bind(principal)
        .fetch_all(pool)
        .await?)
}

/// [`list_parked_pending`] over a SET of principals. `canonical_args` is NULL: a delegated read never carries arguments.
pub async fn list_parked_pending_for(pool: &PgPool, principals: &[Uuid]) -> anyhow::Result<Vec<ParkedApproval>> {
    Ok(sqlx::query_as(&format!("{PARKED_SELECT} AND a.principal = ANY($1) ORDER BY a.created_at DESC, a.id DESC"))
        .bind(principals)
        .fetch_all(pool)
        .await?)
}

/// The recorded `invoke` resources of approval `id` (O3): `None` for an unknown id and for a row that records none.
pub async fn required_resources(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<Vec<String>>> {
    Ok(sqlx::query_scalar("SELECT required_resources FROM approval_request WHERE id = $1")
        .bind(id)
        .fetch_optional(pool)
        .await?
        .flatten())
}

/// [`required_resources`] of several approvals in ONE query: the recorded list of each id that has one (an id that is unknown or records
/// none is absent).
pub async fn required_resources_many(
    pool: &PgPool,
    ids: &[Uuid],
) -> anyhow::Result<std::collections::HashMap<Uuid, Vec<String>>> {
    let rows: Vec<(Uuid, Option<Vec<String>>)> =
        sqlx::query_as("SELECT id, required_resources FROM approval_request WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().filter_map(|(id, r)| r.map(|r| (id, r))).collect())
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

/// Every principal's (or, with `owner`, that principal's) pending, unexpired parked requests, newest first, for the operator's list.
/// `canonical_args` is never filled: the operator never sees arguments.
pub async fn list_parked_pending_any(pool: &PgPool, owner: Option<Uuid>) -> anyhow::Result<Vec<ParkedApproval>> {
    Ok(sqlx::query_as(&format!("{PARKED_SELECT} AND ($1::uuid IS NULL OR a.principal = $1) ORDER BY a.created_at DESC, a.id DESC"))
        .bind(owner)
        .fetch_all(pool)
        .await?)
}

/// A decided request of a run that the model must not be offered again: denied or expired.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct DeclinedRequest {
    pub id: Uuid,
    pub tool: String,
    pub arguments_sha256: String,
    pub reasons: Value,
    pub state: String,
    pub resolution: Option<String>,
}

/// How a run's most recent approval request that is no longer pending ended (the run views' `last_approval`).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct LastApproval {
    pub id: Uuid,
    /// The stored state: `approved`, `denied`, `expired`, `cancelled` or `refused` (a capability run's park refused by a limit). A
    /// `pending` row past `expires_at` reads `expired`.
    pub outcome: String,
    /// `decided_at`, or `expires_at` for a stale pending row.
    pub decided_at: DateTime<Utc>,
}

/// [`LastApproval`] of each of `runs` that has one (one query for one or many runs; uses `approval_request_agent_run_idx`).
pub async fn last_decided_for_runs(
    pool: &PgPool,
    runs: &[Uuid],
) -> anyhow::Result<std::collections::HashMap<Uuid, LastApproval>> {
    if runs.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(Uuid, Uuid, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT DISTINCT ON (agent_run_id) agent_run_id, id, \
                CASE WHEN state = 'pending' THEN 'expired' ELSE state END AS outcome, \
                COALESCE(decided_at, expires_at) AS decided_at \
           FROM approval_request \
          WHERE agent_run_id = ANY($1) AND (state <> 'pending' OR expires_at <= now()) \
          ORDER BY agent_run_id, created_at DESC, id DESC",
    )
    .bind(runs)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(run, id, outcome, decided_at)| (run, LastApproval { id, outcome, decided_at })).collect())
}

/// This run's `denied` and `expired` requests, oldest first: the per-run declined set is rebuilt from them at every start.
pub async fn declined_of_run(pool: &PgPool, run: Uuid) -> anyhow::Result<Vec<DeclinedRequest>> {
    Ok(sqlx::query_as(
        "SELECT id, tool, arguments_sha256, reasons, state, resolution FROM approval_request \
         WHERE agent_run_id = $1 AND state IN ('denied', 'expired') ORDER BY created_at, id",
    )
    .bind(run)
    .fetch_all(pool)
    .await?)
}

/// This run's sibling denials, for the capability gate (spec 5.3): the `denied` requests of OTHER capability-started runs under the same
/// parent task, newest 200 by `decided_at`. Empty for a run with no parent task.
pub async fn sibling_denied_of_run(pool: &PgPool, run: Uuid) -> anyhow::Result<Vec<DeclinedRequest>> {
    Ok(sqlx::query_as(
        "SELECT a.id, a.tool, a.arguments_sha256, a.reasons, a.state, a.resolution \
           FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id JOIN task t ON t.id = r.task_id \
          WHERE t.parent_task_id = (SELECT c.parent_task_id FROM agent_run own JOIN task c ON c.id = own.task_id WHERE own.id = $1) \
            AND r.started_by = 'capability' AND r.id <> $1 AND a.state = 'denied' \
          ORDER BY a.decided_at DESC, a.id LIMIT 200",
    )
    .bind(run)
    .fetch_all(pool)
    .await?)
}

/// The prompt limits of a capability-started run (spec 5.3, C8). A count at or above a limit refuses the park.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityParkLimits {
    /// Pending parked requests of capability-started runs under one parent task.
    pub per_task: i64,
    /// Pending parked requests of capability-started runs of one principal.
    pub per_user: i64,
    /// Parked requests of capability-started runs of one principal created in the last hour (refused rows excluded).
    pub per_hour: i64,
}

impl Default for CapabilityParkLimits {
    fn default() -> Self {
        CapabilityParkLimits { per_task: 1, per_user: 3, per_hour: 10 }
    }
}

/// The verdict of [`capability_park_check`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkCheck {
    Clear,
    /// A sibling run's denial has this call's key.
    RepeatDeclined,
    /// A pending or hourly limit is reached, or the run has no parent task (fail closed).
    Backlog,
}

/// Spec 5.3: the ONE check shared by the gate's pre-check (a pool connection, no locks) and `park_run` (its transaction, under the
/// per-principal advisory lock). Order: sibling denial, per task, per user, per hour; `count >= limit` is [`ParkCheck::Backlog`].
/// `matches(arguments_sha256, reasons)` says whether a stored denial has this call's key, so the store never reimplements the key rule.
/// Pending counts include a request past `expires_at` until the agent pass sweeps it, the fail-closed side.
pub async fn capability_park_check(
    conn: &mut sqlx::PgConnection,
    run: Uuid,
    principal: Uuid,
    tool: &str,
    matches: &(dyn Fn(&str, &Value) -> bool + Sync),
    limits: &CapabilityParkLimits,
) -> anyhow::Result<ParkCheck> {
    let parent: Option<Option<Uuid>> =
        sqlx::query_scalar("SELECT c.parent_task_id FROM agent_run own JOIN task c ON c.id = own.task_id WHERE own.id = $1")
            .bind(run)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(Some(parent)) = parent else { return Ok(ParkCheck::Backlog) };
    let denied: Vec<(String, Value)> = sqlx::query_as(
        "SELECT a.arguments_sha256, a.reasons FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id JOIN task t ON t.id = r.task_id \
          WHERE t.parent_task_id = $1 AND r.started_by = 'capability' AND a.state = 'denied' AND a.tool = $2 \
          ORDER BY a.decided_at DESC LIMIT 200",
    )
    .bind(parent)
    .bind(tool)
    .fetch_all(&mut *conn)
    .await?;
    if denied.iter().any(|(digest, reasons)| matches(digest, reasons)) {
        return Ok(ParkCheck::RepeatDeclined);
    }
    let per_task: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id JOIN task t ON t.id = r.task_id \
          WHERE a.parked AND a.state = 'pending' AND r.started_by = 'capability' AND t.parent_task_id = $1",
    )
    .bind(parent)
    .fetch_one(&mut *conn)
    .await?;
    if per_task >= limits.per_task {
        return Ok(ParkCheck::Backlog);
    }
    let per_user: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id \
          WHERE a.parked AND a.state = 'pending' AND r.started_by = 'capability' AND a.principal = $1",
    )
    .bind(principal)
    .fetch_one(&mut *conn)
    .await?;
    if per_user >= limits.per_user {
        return Ok(ParkCheck::Backlog);
    }
    let per_hour: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM approval_request a JOIN agent_run r ON r.id = a.agent_run_id \
          WHERE a.principal = $1 AND r.started_by = 'capability' AND a.parked AND a.state <> 'refused' AND a.created_at > now() - interval '1 hour'",
    )
    .bind(principal)
    .fetch_one(&mut *conn)
    .await?;
    Ok(if per_hour >= limits.per_hour { ParkCheck::Backlog } else { ParkCheck::Clear })
}

/// A request of a turn that the restart cancelled (`state = 'cancelled'`, `resolution = 'coordinator_restart'`): what a resumed turn
/// uses to word its dangling calls (docs/specs/2026-12-01-v2-turn-resume.md 10.3). The table keeps no `tool_use` id, so a call is
/// matched by `tool` name and `arguments_sha256` (the canonical arguments' hash the prompt was raised with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestartCancelled {
    pub tool: String,
    pub arguments_sha256: String,
    pub created_at: DateTime<Utc>,
}

/// The turn's requests cancelled with `coordinator_restart`, oldest first.
pub async fn restart_cancelled_for_turn(pool: &PgPool, turn_id: &str) -> anyhow::Result<Vec<RestartCancelled>> {
    let rows: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT tool, arguments_sha256, created_at FROM approval_request \
         WHERE turn_id = $1 AND state = 'cancelled' AND resolution = 'coordinator_restart' ORDER BY created_at, id",
    )
    .bind(turn_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(|(tool, arguments_sha256, created_at)| RestartCancelled { tool, arguments_sha256, created_at }).collect())
}
