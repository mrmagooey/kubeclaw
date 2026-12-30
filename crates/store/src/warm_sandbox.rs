//! `warm_sandbox` and `warm_sandbox_scope` (docs/specs/2026-11-26-v2-warm-sandboxes.md): one long-lived sandbox pod per
//! `(sandbox, principal, conversation_id)`, tracked by a row with a lease like `agent_run`.
//!
//! Every transition is ONE conditional statement (or one short transaction): no database lock is held while a call runs in the pod.
//! `generation` lives in `warm_sandbox_scope`, which outlives the row, so a replacement pod after idle expiry is generation > 1.
//! The store never talks to Kubernetes: callers delete the pods whose names the erase and sweep functions return.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use std::time::Duration;
use uuid::Uuid;

/// The default `idle_seconds` of a warm block, used by the idle sweep when a manifest has no (or an unreadable) value.
pub const DEFAULT_IDLE_SECONDS: u64 = 900;

/// The partial unique index behind `StartError::Exists`.
const LIVE_INDEX: &str = "warm_sandbox_live_idx";

/// The transaction advisory lock key serialising the cap check and the insert of `start_row`.
const CAP_LOCK_KEY: &str = "warm_sandbox:caps";

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct WarmRow {
    pub id: Uuid,
    pub sandbox: String,
    pub principal: Uuid,
    pub conversation_id: Uuid,
    pub pod_name: String,
    pub fingerprint: String,
    /// `starting`, `ready`, `busy` or `stopping`.
    pub state: String,
    pub owner_instance: Option<Uuid>,
    pub lease_until: Option<DateTime<Utc>>,
    pub stop_reason: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub generation: i32,
    pub approved_commands: Vec<String>,
    /// The task of a task-scoped pod; `None` for a conversation pod.
    pub task_id: Option<Uuid>,
    /// Set while the holding call moves its exported files out of the pod (docs/specs/2026-12-30-v2-run-file-export.md 8.3 step 4):
    /// waiters keep waiting until then. Cleared at `release`.
    pub moving_until: Option<DateTime<Utc>>,
}

const COLUMNS: &str = "id, sandbox, principal, conversation_id, pod_name, fingerprint, state, owner_instance, lease_until, stop_reason, \
    created_at, last_used_at, expires_at, generation, approved_commands, task_id, moving_until";

/// A row a sweep or lapse moved to `stopping`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Stopped {
    pub id: Uuid,
    pub sandbox: String,
    pub reason: String,
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// The operator caps (`KUBECLAW_SANDBOX_WARM_PER_PRINCIPAL`, `KUBECLAW_SANDBOX_WARM_TASK_PER_PRINCIPAL`,
/// `KUBECLAW_SANDBOX_WARM_TOTAL`). All count every row, `stopping` included; `per_principal` counts conversation rows, `task_per_principal`
/// task rows, `total` both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub per_principal: u32,
    pub task_per_principal: u32,
    pub total: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapKind {
    PerPrincipal,
    Total,
}

#[derive(Debug)]
pub enum StartError {
    CapExceeded(CapKind),
    /// A non-stopping row already exists for the scope (a concurrent start won).
    Exists,
    /// The conversation was erased or the principal is disabled or erased: no row is created.
    Gone,
    /// The task is not running (ended, cancelled or never existed): no row is created.
    TaskEnded,
    /// A deadlock or serialization failure: retryable.
    Busy,
    /// A volume the start needed is held or leased by another sandbox.
    VolumeBusy(Uuid),
    Db(anyhow::Error),
}

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StartError::CapExceeded(CapKind::PerPrincipal) => {
                write!(f, "the per-principal warm sandbox cap is reached")
            }
            StartError::CapExceeded(CapKind::Total) => {
                write!(f, "the total warm sandbox cap is reached")
            }
            StartError::Exists => write!(f, "a warm sandbox already exists for this scope"),
            StartError::Gone => write!(f, "the conversation or the principal is gone"),
            StartError::TaskEnded => write!(f, "the task has ended"),
            StartError::Busy => write!(f, "the database was busy"),
            StartError::VolumeBusy(id) => write!(f, "volume {id} is in use"),
            StartError::Db(e) => write!(f, "{e:#}"),
        }
    }
}

impl std::error::Error for StartError {}

impl From<sqlx::Error> for StartError {
    fn from(e: sqlx::Error) -> Self {
        let live_idx = e.as_database_error().is_some_and(|d| {
            d.code().as_deref() == Some("23505") && d.constraint() == Some(LIVE_INDEX)
        });
        let retryable = e
            .as_database_error()
            .is_some_and(|d| matches!(d.code().as_deref(), Some("40P01" | "40001")));
        if live_idx {
            StartError::Exists
        } else if retryable {
            StartError::Busy
        } else {
            StartError::Db(e.into())
        }
    }
}

/// A non-locking look at the caps `start_row` enforces: the cap a start of this scope would hit now, if any. Only a hint for callers that
/// would otherwise do costly work (create volumes) before `start_row`; `start_row` stays the authoritative check, under the cap lock.
pub async fn cap_precheck(
    pool: &PgPool,
    principal: Uuid,
    task_scoped: bool,
    caps: Caps,
) -> Result<Option<CapKind>, sqlx::Error> {
    let (mine, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE principal = $1 AND (task_id IS NOT NULL) = $2), count(*) FROM warm_sandbox",
    )
    .bind(principal)
    .bind(task_scoped)
    .fetch_one(pool)
    .await?;
    let cap = if task_scoped {
        caps.task_per_principal
    } else {
        caps.per_principal
    };
    Ok(if mine >= i64::from(cap) {
        Some(CapKind::PerPrincipal)
    } else if total >= i64::from(caps.total) {
        Some(CapKind::Total)
    } else {
        None
    })
}

/// What `start_row` inserts.
#[derive(Debug, Clone)]
pub struct NewWarm<'a> {
    pub id: Uuid,
    pub sandbox: &'a str,
    pub principal: Uuid,
    pub conversation_id: Uuid,
    /// The task of a task-scoped pod (it must be running); `None` for a conversation pod.
    pub task_id: Option<Uuid>,
    pub pod_name: &'a str,
    pub fingerprint: &'a str,
    /// The effective lifetime, `min(max_seconds, ceiling)`; `expires_at = now() + lifetime`.
    pub lifetime: Duration,
}

/// Cap check, scope upsert (generation bump) and the `starting` insert, in ONE transaction under a transaction advisory lock: two
/// concurrent starts cannot both pass a cap. Both caps count every row including `stopping` ones (a row is deleted only once its pod is
/// confirmed gone). The row is owned by `owner` with a lease of `lease`; the returned row carries the bumped `generation`.
pub async fn start_row(
    pool: &PgPool,
    n: &NewWarm<'_>,
    caps: Caps,
    owner: Uuid,
    lease: Duration,
) -> Result<WarmRow, StartError> {
    start_row_with_holds(pool, n, caps, owner, lease, &Holds::default()).await
}

/// The volumes a starting pod holds for its life: each is `busy` under the per-call lease of `owner` and becomes held by the new row.
#[derive(Debug, Default)]
pub struct Holds<'a> {
    pub volumes: &'a [Uuid],
    /// The per-call volume owner token the leases were taken with.
    pub owner: Uuid,
}

/// [`start_row`] that also converts the per-call leases of `holds` into holds of the new row, in the same transaction: a volume that is
/// no longer leased by `holds.owner` (lease lapsed, unprovisioned, held, other owner) rolls everything back as `VolumeBusy`. Lock order
/// (the warm row before any volume row): the warm insert comes first, then the volume rows `FOR UPDATE` in ascending id.
pub async fn start_row_with_holds(
    pool: &PgPool,
    n: &NewWarm<'_>,
    caps: Caps,
    owner: Uuid,
    lease: Duration,
    holds: &Holds<'_>,
) -> Result<WarmRow, StartError> {
    let mut tx = pool.begin().await?;
    // Serialise against erase: principal erase locks the user row FOR UPDATE (then conversations), conversation erase locks the
    // conversation FOR UPDATE. Same order as principal erase (user, then conversation); taken before the global cap lock so a start
    // waiting behind an erase does not stall other starts. After the erase commits the row is gone or disabled: no row, no pod.
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM \"user\" WHERE id = $1 FOR SHARE")
            .bind(n.principal)
            .fetch_optional(&mut *tx)
            .await?;
    if status.as_deref() != Some("active") {
        return Err(StartError::Gone);
    }
    let conv: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE")
            .bind(n.conversation_id)
            .fetch_optional(&mut *tx)
            .await?;
    if conv.is_none() {
        return Err(StartError::Gone);
    }
    if let Some(task) = n.task_id {
        // A start racing the task end: every path that ends a task (complete, cancel, timeout, the parent-ended and conversation-delete
        // cascades, principal erase) changes `task.status` with an UPDATE, which takes the row lock and so conflicts with this SHARE
        // (the sweeps that use SKIP LOCKED skip the row until it is free). A running status seen here therefore cannot change until
        // this transaction ends. An ended or missing task creates no row.
        // The task must also belong to this principal and conversation: a foreign task id is refused exactly as an ended one.
        let task_status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM task WHERE id = $1 AND principal = $2 AND conversation_id = $3 FOR SHARE",
        )
        .bind(task)
        .bind(n.principal)
        .bind(n.conversation_id)
        .fetch_optional(&mut *tx)
                .await?;
        if task_status.as_deref() != Some("running") {
            return Err(StartError::TaskEnded);
        }
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(CAP_LOCK_KEY)
        .execute(&mut *tx)
        .await?;
    let (mine, total): (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE principal = $1 AND (task_id IS NOT NULL) = $2), count(*) FROM warm_sandbox",
    )
    .bind(n.principal)
    .bind(n.task_id.is_some())
    .fetch_one(&mut *tx)
    .await?;
    let cap = if n.task_id.is_some() {
        caps.task_per_principal
    } else {
        caps.per_principal
    };
    if mine >= i64::from(cap) {
        return Err(StartError::CapExceeded(CapKind::PerPrincipal));
    }
    if total >= i64::from(caps.total) {
        return Err(StartError::CapExceeded(CapKind::Total));
    }
    let generation: i32 = sqlx::query_scalar(
        "INSERT INTO warm_sandbox_scope (sandbox, principal, conversation_id, task_id, generation) VALUES ($1, $2, $3, $4, 1) \
         ON CONFLICT (sandbox, principal, conversation_id, task_id) DO UPDATE SET generation = warm_sandbox_scope.generation + 1, touched_at = now() \
         RETURNING generation",
    )
    .bind(n.sandbox)
    .bind(n.principal)
    .bind(n.conversation_id)
    .bind(n.task_id)
    .fetch_one(&mut *tx)
    .await?;
    let row: WarmRow = sqlx::query_as(&format!(
        "INSERT INTO warm_sandbox (id, sandbox, principal, conversation_id, pod_name, fingerprint, state, owner_instance, lease_until, \
            expires_at, generation, task_id) \
         VALUES ($1, $2, $3, $4, $5, $6, 'starting', $7, now() + make_interval(secs => $8), now() + make_interval(secs => $9), $10, $11) \
         RETURNING {COLUMNS}"
    ))
    .bind(n.id)
    .bind(n.sandbox)
    .bind(n.principal)
    .bind(n.conversation_id)
    .bind(n.pod_name)
    .bind(n.fingerprint)
    .bind(owner)
    .bind(secs(lease))
    .bind(secs(n.lifetime))
    .bind(generation)
    .bind(n.task_id)
    .fetch_one(&mut *tx)
    .await?;
    crate::volume::hold_all(&mut tx, holds.volumes, row.id, holds.owner).await?;
    tx.commit().await?;
    Ok(row)
}

/// `starting` -> `busy` for the call that created the pod (so no other call claims the fresh pod first): conditional on id, owner and
/// state `starting`; refreshes the lease and `last_used_at`. False = the row was stopped or lapsed meanwhile.
pub async fn mark_busy(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    lease: Duration,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE warm_sandbox SET state = 'busy', lease_until = now() + make_interval(secs => $3), last_used_at = now() \
         WHERE id = $1 AND owner_instance = $2 AND state = 'starting'",
    )
    .bind(id)
    .bind(owner)
    .bind(secs(lease))
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// The outcome of `claim`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// The row was `ready` with a matching fingerprint and is now `busy`, owned by the caller (the returned row is the updated one).
    Claimed(WarmRow),
    /// The row is `starting` or `busy` (another call holds it); inspect `state`. The caller polls with `peek`/`get`.
    Busy(WarmRow),
    /// The row is `ready` but its fingerprint differs: nothing changed; the caller marks it `stopping` (`changed`) and starts a new one.
    Mismatch(WarmRow),
    /// No non-stopping row for the scope.
    None,
}

/// Short transaction: `SELECT ... FOR NO KEY UPDATE` of the scope's non-stopping row, then `ready` -> `busy` with owner, lease and
/// `last_used_at`. No lock outlives the call. A busy or starting row is reported, never waited for.
///
/// Callers claim BEFORE `start_row`: `None` (or a stopped `Mismatch`) is what sends them to start a pod. `Mismatch` returns the row
/// still `ready`; the caller then calls `mark_stopping(id, "changed")`, and a `false` from that call is success too (another caller
/// racing on the same row stopped it first).
#[allow(clippy::too_many_arguments)] // the task joins the key of the existing seven
pub async fn claim(
    pool: &PgPool,
    sandbox: &str,
    principal: Uuid,
    conversation_id: Uuid,
    task_id: Option<Uuid>,
    fingerprint: &str,
    owner: Uuid,
    lease: Duration,
) -> anyhow::Result<Claim> {
    let mut tx = pool.begin().await?;
    let row: Option<WarmRow> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM warm_sandbox WHERE sandbox = $1 AND principal = $2 AND conversation_id = $3 \
            AND task_id IS NOT DISTINCT FROM $4 AND state <> 'stopping' FOR NO KEY UPDATE"
    ))
    .bind(sandbox)
    .bind(principal)
    .bind(conversation_id)
    .bind(task_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(Claim::None);
    };
    if row.state != "ready" {
        return Ok(Claim::Busy(row));
    }
    if row.fingerprint != fingerprint {
        return Ok(Claim::Mismatch(row));
    }
    let claimed: WarmRow = sqlx::query_as(&format!(
        "UPDATE warm_sandbox SET state = 'busy', owner_instance = $2, lease_until = now() + make_interval(secs => $3), last_used_at = now() \
         WHERE id = $1 RETURNING {COLUMNS}"
    ))
    .bind(row.id)
    .bind(owner)
    .bind(secs(lease))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Claim::Claimed(claimed))
}

/// Non-locking read of the scope's non-stopping row (the gate's `approved_commands` peek, the busy poll).
pub async fn peek(
    pool: &PgPool,
    sandbox: &str,
    principal: Uuid,
    conversation_id: Uuid,
    task_id: Option<Uuid>,
) -> anyhow::Result<Option<WarmRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM warm_sandbox WHERE sandbox = $1 AND principal = $2 AND conversation_id = $3 \
            AND task_id IS NOT DISTINCT FROM $4 AND state <> 'stopping'"
    ))
    .bind(sandbox)
    .bind(principal)
    .bind(conversation_id)
    .bind(task_id)
    .fetch_optional(pool)
    .await?)
}

/// One row by id, any state.
pub async fn get(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<WarmRow>> {
    Ok(
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM warm_sandbox WHERE id = $1"))
            .bind(id)
            .fetch_optional(pool)
            .await?,
    )
}

/// Renews the lease: conditional on id, owner and state `starting`/`busy`. False = the row was stopped, erased or lapsed: cancel the call.
pub async fn heartbeat(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    lease: Duration,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE warm_sandbox SET lease_until = now() + make_interval(secs => $3) \
         WHERE id = $1 AND owner_instance = $2 AND state IN ('starting', 'busy')",
    )
    .bind(id)
    .bind(owner)
    .bind(secs(lease))
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Releases a call's hold: conditional on id, owner and state `busy` -> `ready`, `last_used_at = now()`, owner and lease cleared, and
/// `approved` (a resolved absolute argv[0], W9) appended to `approved_commands` without duplicates, all in one statement. False = the
/// row was stopped or erased meanwhile: the caller discards the output.
pub async fn release(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    approved: Option<&str>,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE warm_sandbox SET state = 'ready', last_used_at = now(), owner_instance = NULL, lease_until = NULL, moving_until = NULL, \
            approved_commands = CASE WHEN $3::text IS NULL OR $3::text = ANY(approved_commands) THEN approved_commands \
                                     ELSE array_append(approved_commands, $3::text) END \
         WHERE id = $1 AND owner_instance = $2 AND state = 'busy'",
    )
    .bind(id)
    .bind(owner)
    .bind(approved)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Records that the call holding the row moves its exported files until `now() + until`. Conditional on id, `owner` and state `busy`;
/// false = the row is not held by `owner` (stopped, released or another call's). `release` clears it.
pub async fn begin_move(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    until: Duration,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE warm_sandbox SET moving_until = now() + make_interval(secs => $3) WHERE id = $1 AND owner_instance = $2 AND state = 'busy'",
    )
    .bind(id)
    .bind(owner)
    .bind(secs(until))
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Any non-stopping state -> `stopping` with `reason`; owner and lease are cleared, so a later conditional heartbeat or release returns
/// false. False = already stopping or gone.
pub async fn mark_stopping(pool: &PgPool, id: Uuid, reason: &str) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "UPDATE warm_sandbox SET state = 'stopping', stop_reason = $2, owner_instance = NULL, lease_until = NULL \
         WHERE id = $1 AND state <> 'stopping'",
    )
    .bind(id)
    .bind(reason)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// `starting`/`busy` rows whose lease lapsed (database clock) -> `stopping` (`lease`). The pod dies with the row.
pub async fn lapse_leases(pool: &PgPool) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox SET state = 'stopping', stop_reason = 'lease', owner_instance = NULL, lease_until = NULL \
         WHERE state IN ('starting', 'busy') AND lease_until < now() RETURNING id, sandbox, stop_reason AS reason",
    )
    .fetch_all(pool)
    .await?)
}

/// Sweep step 2: `ready` rows idle past the manifest's `idle_seconds` (900 without a manifest) -> `stopping` (`idle`); `ready` rows past
/// `expires_at` or older than `ceiling` (conversation rows only; a task row has its own lifetime) -> `stopping` (`expired`). Returns each as `Stopped`.
pub async fn stop_idle_and_expired(
    pool: &PgPool,
    ceiling: Duration,
) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', owner_instance = NULL, lease_until = NULL, \
            stop_reason = CASE WHEN w.expires_at < now() OR (w.task_id IS NULL AND w.created_at + make_interval(secs => $1) < now()) THEN 'expired' ELSE 'idle' END \
         WHERE w.state = 'ready' AND ( \
               w.expires_at < now() OR (w.task_id IS NULL AND w.created_at + make_interval(secs => $1) < now()) \
            OR w.last_used_at + make_interval(secs => COALESCE((SELECT CASE WHEN jsonb_typeof(m.warm->'idle_seconds') = 'number' THEN (m.warm->>'idle_seconds')::float8 END FROM sandbox_manifest m WHERE m.name = w.sandbox), $2)) < now()) \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .bind(secs(ceiling))
    .bind(DEFAULT_IDLE_SECONDS as f64)
    .fetch_all(pool)
    .await?)
}

/// Sweep step 5: live rows of principals whose user is not `active` (disabled, erased) -> `stopping` (`principal`).
pub async fn stop_disabled_principals(pool: &PgPool) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', stop_reason = 'principal', owner_instance = NULL, lease_until = NULL \
         WHERE w.state <> 'stopping' AND EXISTS (SELECT 1 FROM \"user\" u WHERE u.id = w.principal AND u.status <> 'active') \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .fetch_all(pool)
    .await?)
}

/// Backstop for the erase race: live rows whose conversation no longer exists -> `stopping` (`erased`).
pub async fn stop_orphaned(pool: &PgPool) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', stop_reason = 'erased', owner_instance = NULL, lease_until = NULL \
         WHERE w.state <> 'stopping' AND NOT EXISTS (SELECT 1 FROM conversation c WHERE c.id = w.conversation_id) \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .fetch_all(pool)
    .await?)
}

/// Task-end sweep: live rows whose task is no longer running (completed, failed, cancelled, timed out, or deleted) -> `stopping`
/// (`task_ended`). A `starting` row with a live lease is skipped: its starter is still creating the pod and stops it itself when the
/// start fails; once the lease lapses the next sweep stops it. A conversation row (`task_id` NULL) is never touched, and an already
/// `stopping` row keeps its reason. Database-only: the pods are deleted by the reap that follows.
pub async fn stop_task_ended(pool: &PgPool) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', stop_reason = 'task_ended', owner_instance = NULL, lease_until = NULL \
         WHERE w.task_id IS NOT NULL AND w.state <> 'stopping' AND NOT (w.state = 'starting' AND COALESCE(w.lease_until > now(), false)) \
           AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id = w.task_id AND t.status = 'running') \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .fetch_all(pool)
    .await?)
}

/// Live task rows whose task carries the target scope rooted at `root` -> `stopping` (`scope_policy`). The policy sweep calls it
/// after it deleted the root's network policy while a task of the root still runs (a target the operator's deny ranges no longer
/// allow): the next call of the task then starts a pod again and is refused at the start check, instead of reusing a pod that never
/// re-runs it. Database-only; the reap that follows deletes the pods. A conversation row is never touched.
pub async fn stop_scope_root(pool: &PgPool, root: Uuid) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', stop_reason = 'scope_policy', owner_instance = NULL, lease_until = NULL \
         WHERE w.task_id IS NOT NULL AND w.state <> 'stopping' \
           AND EXISTS (SELECT 1 FROM task t WHERE t.id = w.task_id AND t.target_scope_root = $1) \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .bind(root)
    .fetch_all(pool)
    .await?)
}

/// Deletes the `warm_sandbox_scope` rows of task keys whose task is not running (or gone), so they do not wait for the 30-day
/// sweep. A scope row a live warm row still refers to is kept. Returns how many.
pub async fn drop_task_scopes(pool: &PgPool) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM warm_sandbox_scope s WHERE s.task_id IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id = s.task_id AND t.status = 'running') \
         AND NOT EXISTS (SELECT 1 FROM warm_sandbox w WHERE w.sandbox = s.sandbox AND w.principal = s.principal \
                AND w.conversation_id = s.conversation_id AND w.task_id = s.task_id)",
    )
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

/// Every live (non-stopping) row, for the sweep's pod comparison (step 3, step 6).
pub async fn live_rows(pool: &PgPool) -> anyhow::Result<Vec<WarmRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM warm_sandbox WHERE state <> 'stopping' ORDER BY created_at, id"
    ))
    .fetch_all(pool)
    .await?)
}

/// Sweep step 1: rows to stop, whose pods must be deleted.
pub async fn stopping_rows(pool: &PgPool) -> anyhow::Result<Vec<WarmRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM warm_sandbox WHERE state = 'stopping' ORDER BY created_at, id"
    ))
    .fetch_all(pool)
    .await?)
}

/// `stopping` every live row (`reason`: `disabled` with the feature off), or only those of `network: none` sandboxes and those whose manifest is gone (`network`, step 4: a deleted manifest's pod may have been started as `none`).
pub async fn stop_all_live(
    pool: &PgPool,
    reason: &str,
    only_network_none: bool,
) -> anyhow::Result<Vec<Stopped>> {
    Ok(sqlx::query_as(
        "UPDATE warm_sandbox w SET state = 'stopping', stop_reason = $1, owner_instance = NULL, lease_until = NULL \
         WHERE w.state <> 'stopping' AND ($2 = false OR NOT EXISTS (SELECT 1 FROM sandbox_manifest m WHERE m.name = w.sandbox) OR EXISTS (SELECT 1 FROM sandbox_manifest m WHERE m.name = w.sandbox AND m.network = 'none')) \
         RETURNING w.id, w.sandbox, w.stop_reason AS reason",
    )
    .bind(reason)
    .bind(only_network_none)
    .fetch_all(pool)
    .await?)
}

/// Deletes a row once its pod is confirmed gone (404). Only a `stopping` row is deleted. The scope row stays (generation survives).
/// ONE transaction: the warm `DELETE` first, then the release of the volumes the row held (the warm row is always locked before a
/// volume row).
pub async fn delete_row(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let res = sqlx::query("DELETE FROM warm_sandbox WHERE id = $1 AND state = 'stopping'")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let deleted = res.rows_affected() == 1;
    if deleted {
        crate::volume::release_holds_of(&mut tx, id).await?;
    }
    tx.commit().await?;
    Ok(deleted)
}

/// Erase of a conversation, inside the erase transaction: a plain `UPDATE` of its rows to `stopping` (`erased`; an already
/// stopping row keeps its reason), no waiting, and deletes its scope rows. Returns the pod names to delete after commit.
pub async fn erase_conversation(
    tx: &mut PgConnection,
    conversation_id: Uuid,
) -> anyhow::Result<Vec<String>> {
    let pods: Vec<String> = sqlx::query_scalar(
        "UPDATE warm_sandbox SET stop_reason = CASE WHEN state = 'stopping' THEN stop_reason ELSE 'erased' END, state = 'stopping', \
            owner_instance = NULL, lease_until = NULL \
         WHERE conversation_id = $1 RETURNING pod_name",
    )
    .bind(conversation_id)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM warm_sandbox_scope WHERE conversation_id = $1")
        .bind(conversation_id)
        .execute(&mut *tx)
        .await?;
    Ok(pods)
}

/// Erase of a principal, as [`erase_conversation`] for every row and scope of the principal.
pub async fn erase_principal(
    tx: &mut PgConnection,
    principal: Uuid,
) -> anyhow::Result<Vec<String>> {
    let pods: Vec<String> = sqlx::query_scalar(
        "UPDATE warm_sandbox SET stop_reason = CASE WHEN state = 'stopping' THEN stop_reason ELSE 'erased' END, state = 'stopping', \
            owner_instance = NULL, lease_until = NULL \
         WHERE principal = $1 RETURNING pod_name",
    )
    .bind(principal)
    .fetch_all(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM warm_sandbox_scope WHERE principal = $1")
        .bind(principal)
        .execute(&mut *tx)
        .await?;
    Ok(pods)
}

/// Drops scope rows untouched for `age` that no `warm_sandbox` row refers to (the sweep uses 30 days). Returns how many. The scan is sequential, which is fine: both tables are bounded by the caps
/// (rows) and by 30 days of distinct scopes.
pub async fn drop_stale_scopes(pool: &PgPool, age: Duration) -> anyhow::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM warm_sandbox_scope s WHERE s.touched_at < now() - make_interval(secs => $1) \
         AND NOT EXISTS (SELECT 1 FROM warm_sandbox w WHERE w.sandbox = s.sandbox AND w.principal = s.principal AND w.conversation_id = s.conversation_id \
                AND w.task_id IS NOT DISTINCT FROM s.task_id)",
    )
    .bind(secs(age))
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}
