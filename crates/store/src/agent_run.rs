//! Subagent runs (docs/specs/2026-11-21-v2-subagents.md section 4.7): one row per `run_agent` / `start_agent`
//! admission. Every status transition is ONE conditional statement, so no interleaving revives a finished run.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use std::time::Duration;
use uuid::Uuid;

/// Characters of the result text kept as `result_preview` (the table CHECK is the same bound).
pub const RESULT_PREVIEW_CHARS: usize = 2000;

/// The fixed `result_preview` of a run ended by recovery (its owner process stopped). The original startup-reconcile text.
pub const RECOVERED_PREVIEW: &str = "the coordinator restarted while this run was in progress";

/// TODO(Task 3): the process instance id that owns a run row until the coordinator wires its real per-process id (L2). Every acquire and
/// every owner-conditional write passes this one constant meanwhile, so the fence is exercised end to end but cannot yet tell two
/// processes apart. It is deliberately not nil: `insert` and `claim_pending` `debug_assert!` that the owner is not nil, and Task 3 keeps
/// that assert when the constant goes away.
pub const PLACEHOLDER_OWNER: Uuid = Uuid::from_u128(0x6b63_6c65_6173_6500_0000_0000_0000_0001);
/// TODO(Task 3): the lease length until the coordinator reads `KUBECLAW_AGENT_RUN_LEASE_SECONDS` (L7).
pub const PLACEHOLDER_LEASE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Pending,
    Running,
    Completed,
    MaxIterations,
    ContextExhausted,
    TimedOut,
    Cancelled,
    Failed,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Pending => "pending",
            RunStatus::Running => "running",
            RunStatus::Completed => "completed",
            RunStatus::MaxIterations => "max_iterations",
            RunStatus::ContextExhausted => "context_exhausted",
            RunStatus::TimedOut => "timed_out",
            RunStatus::Cancelled => "cancelled",
            RunStatus::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "pending" => RunStatus::Pending,
            "running" => RunStatus::Running,
            "completed" => RunStatus::Completed,
            "max_iterations" => RunStatus::MaxIterations,
            "context_exhausted" => RunStatus::ContextExhausted,
            "timed_out" => RunStatus::TimedOut,
            "cancelled" => RunStatus::Cancelled,
            "failed" => RunStatus::Failed,
            _ => return None,
        })
    }
    pub fn is_terminal(self) -> bool {
        !matches!(self, RunStatus::Pending | RunStatus::Running)
    }
}

/// One attachment passed to a run (docs/specs/2026-11-23-v2-subagent-attachments.md A7): the summary of the handle at admission, no bytes.
///
/// `name` is untrusted user text. The store keeps it as given: the admission site (`run_attachment` in the coordinator's agent turn)
/// sanitises it ONCE when it builds this value (control and bidi/format characters stripped, basename only, NFC, at most 200
/// characters, empty becomes `None`), so every reader of a stored run can rely on that.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunAttachment {
    pub handle: String,
    pub sha256: String,
    pub mime: String,
    pub size: i64,
    pub name: Option<String>,
}

impl From<&crate::attachment_handle::AttachmentSummary> for RunAttachment {
    fn from(s: &crate::attachment_handle::AttachmentSummary) -> Self {
        RunAttachment { handle: s.handle.clone(), sha256: s.sha256.clone(), mime: s.mime.clone(), size: s.size, name: s.name.clone() }
    }
}

/// Who started a run (G10): the parent model's tool call, or a capability through the gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartedBy {
    #[default]
    Model,
    Capability,
}

impl StartedBy {
    pub fn as_str(self) -> &'static str {
        match self {
            StartedBy::Model => "model",
            StartedBy::Capability => "capability",
        }
    }
}

/// A run being admitted.
#[derive(Debug, Clone)]
pub struct NewRun {
    /// `None` = generate one. A background start passes its own so the task's `external_id` (`agent:<id>`) can name it.
    pub id: Option<Uuid>,
    pub profile: String,
    /// `foreground` or `background`.
    pub mode: String,
    pub principal: Uuid,
    pub conversation_id: Uuid,
    pub channel_instance_id: String,
    pub conversation_ref: String,
    pub parent_turn_id: String,
    pub parent_tool_use_id: String,
    pub task_id: Option<Uuid>,
    /// `Running` (foreground) or `Pending` (background); anything terminal is refused.
    pub status: RunStatus,
    pub profile_snapshot: Value,
    pub effective_tools: Value,
    pub model: Option<String>,
    pub task_text: String,
    /// The chain depth of the turn that started the run (docs/specs/2026-11-23-v2-subagent-hardening.md D1).
    pub chain_depth: u32,
    /// The attachments passed to the run (A7); empty for none.
    pub attachments: Vec<RunAttachment>,
    /// Who started the run (G10): model paths pass `StartedBy::Model`.
    pub started_by: StartedBy,
    /// `capability:<name>` for a capability-started run, else `None`.
    pub started_via: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunCounts {
    pub iterations: i32,
    pub tool_calls: i32,
    pub model_calls: i32,
    pub input_tokens: i64,
    pub output_tokens: i64,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct RunRow {
    pub id: Uuid,
    pub profile: String,
    pub mode: String,
    pub principal: Uuid,
    pub conversation_id: Uuid,
    pub channel_instance_id: String,
    pub conversation_ref: String,
    pub parent_turn_id: String,
    pub parent_tool_use_id: String,
    pub task_id: Option<Uuid>,
    pub status: String,
    pub profile_snapshot: Value,
    pub effective_tools: Value,
    pub model: Option<String>,
    pub task_text: String,
    pub iterations: i32,
    pub tool_calls: i32,
    pub model_calls: i32,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub result_preview: String,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The chain depth of the turn that started the run (D1); a background run registers its live turn with it.
    pub chain_depth: i32,
    /// `[{handle, sha256, mime, size, name}]` (A7).
    pub attachments: Value,
    /// `model` or `capability` (G10).
    pub started_by: String,
    /// `capability:<name>` when a capability started the run.
    pub started_via: Option<String>,
    /// The process instance that owns a `running` row (L3); NULL for pending, recovered and pre-lease rows.
    pub owner_instance: Option<Uuid>,
    /// When the owner's lease on a `running` row lapses (database clock).
    pub lease_until: Option<DateTime<Utc>>,
}

impl RunRow {
    pub fn status(&self) -> Option<RunStatus> {
        RunStatus::parse(&self.status)
    }
}

#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    pub principal: Option<Uuid>,
    pub status: Option<RunStatus>,
    pub profile: Option<String>,
    pub conversation_id: Option<Uuid>,
}

const COLUMNS: &str = "id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
     parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
     iterations, tool_calls, model_calls, input_tokens, output_tokens, result_preview, created_at, started_at, ended_at, chain_depth, attachments, started_by, started_via, owner_instance, lease_until";

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Inserts the run and returns its id. A `Running` row gets `started_at = now()` and, in the same statement, `owner_instance = owner`
/// and `lease_until = now() + lease` (L4); a `Pending` one has no owner and gets all three from `claim_pending`.
pub async fn insert(pool: &PgPool, r: &NewRun, owner: Uuid, lease: Duration) -> anyhow::Result<Uuid> {
    anyhow::ensure!(
        matches!(r.status, RunStatus::Pending | RunStatus::Running),
        "a new agent run starts pending or running, not {}",
        r.status.as_str()
    );
    anyhow::ensure!(
        r.status != RunStatus::Pending || r.task_id.is_some(),
        "a pending agent run needs a task_id: without one it can never be claimed"
    );
    debug_assert!(!owner.is_nil(), "an agent_run owner is a real instance id, never nil");
    let id = r.id.unwrap_or_else(Uuid::new_v4);
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
            started_at, chain_depth, attachments, started_by, started_via, owner_instance, lease_until) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                 CASE WHEN $11 = 'running' THEN now() END, $16::int, $17, $18, $19, \
                 CASE WHEN $11 = 'running' THEN $20::uuid END, \
                 CASE WHEN $11 = 'running' THEN now() + make_interval(secs => $21) END)",
    )
    .bind(id)
    .bind(&r.profile)
    .bind(&r.mode)
    .bind(r.principal)
    .bind(r.conversation_id)
    .bind(&r.channel_instance_id)
    .bind(&r.conversation_ref)
    .bind(&r.parent_turn_id)
    .bind(&r.parent_tool_use_id)
    .bind(r.task_id)
    .bind(r.status.as_str())
    .bind(&r.profile_snapshot)
    .bind(&r.effective_tools)
    .bind(&r.model)
    .bind(&r.task_text)
    .bind(i32::try_from(r.chain_depth).unwrap_or(i32::MAX))
    .bind(serde_json::to_value(&r.attachments)?)
    .bind(r.started_by.as_str())
    .bind(&r.started_via)
    .bind(owner)
    .bind(secs(lease))
    .execute(pool)
    .await?;
    Ok(id)
}

/// Claims up to `limit` pending runs whose task is still `running`, moving each `pending` -> `running` in one
/// statement (`FOR UPDATE SKIP LOCKED`, so concurrent claimers never get the same row), which also sets `owner_instance = owner` and
/// `lease_until = now() + lease` (L4). Oldest first.
pub async fn claim_pending(pool: &PgPool, limit: i64, owner: Uuid, lease: Duration) -> anyhow::Result<Vec<RunRow>> {
    debug_assert!(!owner.is_nil(), "an agent_run owner is a real instance id, never nil");
    Ok(sqlx::query_as(&format!(
        "WITH picked AS MATERIALIZED ( \
             SELECT r.id FROM agent_run r JOIN task t ON t.id = r.task_id \
             WHERE r.status = 'pending' AND t.status = 'running' \
             ORDER BY r.created_at, r.id LIMIT $1 FOR UPDATE OF r SKIP LOCKED) \
         UPDATE agent_run SET status = 'running', started_at = now(), owner_instance = $2, \
            lease_until = now() + make_interval(secs => $3) \
         WHERE id IN (SELECT id FROM picked) AND status = 'pending' \
         RETURNING {COLUMNS}"
    ))
    .bind(limit)
    .bind(owner)
    .bind(secs(lease))
    .fetch_all(pool)
    .await?)
}

/// Ends a `running` run that `owner` holds (L5 fencing). `status` must be terminal. `result_preview` is cut to
/// [`RESULT_PREVIEW_CHARS`] characters. It holds a FIXED core text only (D4): a model-derived ending passes `""` and the guarded text is
/// written later by [`set_result_preview`]. An empty `result_preview` KEEPS what the row holds: finishing must not blank a preview that
/// was stored first. A fixed text still overwrites. Returns whether this call moved the row: a foreign owner, a row recovery already took
/// and a row that is not `running` are all no-ops (`false`), and the caller then records nothing.
///
/// Takes any executor, so a background completion can run it inside its own transaction (see `complete_task_in_tx`).
/// A `pending` row has no owner: [`finish_pending`] ends those.
pub async fn finish<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    owner: Uuid,
    status: RunStatus,
    counts: &RunCounts,
    result_preview: &str,
) -> anyhow::Result<bool> {
    anyhow::ensure!(status.is_terminal(), "finish needs a terminal status, not {}", status.as_str());
    let preview: String = result_preview.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET status = $2, iterations = $3, tool_calls = $4, model_calls = $5, input_tokens = $6, \
            output_tokens = $7, result_preview = CASE WHEN $8 = '' THEN result_preview ELSE $8 END, ended_at = now() \
         WHERE id = $1 AND status = 'running' AND owner_instance = $9",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(counts.iterations)
    .bind(counts.tool_calls)
    .bind(counts.model_calls)
    .bind(counts.input_tokens)
    .bind(counts.output_tokens)
    .bind(preview)
    .bind(owner)
    .execute(exec)
    .await?
    .rows_affected()
        > 0)
}

/// Ends a `pending` run (no owner yet, so no fence): only from `pending`, never a `running` row. Same texts and return value as
/// [`finish`]. The coordinator today ends pending rows only through [`finish_pending_of_ended_tasks`]; this is the single-row form.
pub async fn finish_pending(pool: &PgPool, id: Uuid, status: RunStatus, counts: &RunCounts, result_preview: &str) -> anyhow::Result<bool> {
    anyhow::ensure!(status.is_terminal(), "finish_pending needs a terminal status, not {}", status.as_str());
    let preview: String = result_preview.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET status = $2, iterations = $3, tool_calls = $4, model_calls = $5, input_tokens = $6, \
            output_tokens = $7, result_preview = CASE WHEN $8 = '' THEN result_preview ELSE $8 END, ended_at = now() \
         WHERE id = $1 AND status = 'pending'",
    )
    .bind(id)
    .bind(status.as_str())
    .bind(counts.iterations)
    .bind(counts.tool_calls)
    .bind(counts.model_calls)
    .bind(counts.input_tokens)
    .bind(counts.output_tokens)
    .bind(preview)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// D4 + L5: stores the GUARDED result text of a finished run (what the parent model was allowed to see), cut to [`RESULT_PREVIEW_CHARS`]
/// characters on a character boundary. A foreground run is touched only once it has ended, so a live row never shows it. A background
/// run is written while `running` only by its OWNER (`owner`; a foreign or recovered owner is a no-op): its task completes before its row
/// is finished, so the follow-up can deliver in that gap, and `finish` keeps the preview then. Once the row has ended the write is allowed
/// whoever ended it, so delivery's post-end guarded preview is never dropped. Erasure deletes rows (no marker), so nothing else needs
/// protecting. `owner = None` is for POST-END callers only (delivery, the capability launcher after `finish`): with `None` a `running` row
/// is NEVER written (the owner comparison is against NULL), only an ended one. A `pending` row is never written (it has not started).
/// Returns whether a row moved.
pub async fn set_result_preview(pool: &PgPool, id: Uuid, owner: Option<Uuid>, text: &str) -> anyhow::Result<bool> {
    let preview: String = text.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET result_preview = $2 WHERE id = $1 \
           AND ((status = 'running' AND mode = 'background' AND owner_instance = $3) \
                OR status NOT IN ('pending', 'running'))",
    )
    .bind(id)
    .bind(preview)
    .bind(owner)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// D4: a foreground run is admitted with an empty `task_text`; once its `on_tool_call` guards passed and the run starts, the task is
/// stored here (guards cannot rewrite agent arguments, so a refused call never stores one). Only a `running` row owned by `owner` is
/// touched (L5).
pub async fn set_task_text(pool: &PgPool, id: Uuid, owner: Uuid, text: &str) -> anyhow::Result<bool> {
    let text: String = text.chars().filter(|c| *c != '\0').collect();
    Ok(sqlx::query("UPDATE agent_run SET task_text = $2 WHERE id = $1 AND status = 'running' AND owner_instance = $3")
        .bind(id)
        .bind(text)
        .bind(owner)
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

/// R3 and the Task-2 deferred note 8: a `pending` run whose task is no longer running (cancelled, timed out, or erased) can never be
/// claimed. It ends `timed_out` when its task did, else `cancelled`. Returns the rows moved. The agent pass calls it before every claim.
pub async fn finish_pending_of_ended_tasks(pool: &PgPool) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(
        "UPDATE agent_run r SET status = CASE WHEN t.status = 'timed_out' THEN 'timed_out' ELSE 'cancelled' END, ended_at = now(), \
            result_preview = 'the task ended before the run started' \
         FROM agent_run a LEFT JOIN task t ON t.id = a.task_id \
         WHERE r.id = a.id AND r.status = 'pending' AND (t.id IS NULL OR t.status <> 'running') \
         RETURNING r.id, r.profile, r.mode, r.principal, r.conversation_id, r.channel_instance_id, r.conversation_ref, \
            r.parent_turn_id, r.parent_tool_use_id, r.task_id, r.status, r.profile_snapshot, r.effective_tools, r.model, r.task_text, \
            r.iterations, r.tool_calls, r.model_calls, r.input_tokens, r.output_tokens, r.result_preview, r.created_at, r.started_at, r.ended_at, r.chain_depth, r.attachments, r.started_by, r.started_via, r.owner_instance, r.lease_until",
    )
    .fetch_all(pool)
    .await?)
}

/// Startup reconcile (Q17), step 1: the `running` runs that belong to a previous process, i.e. started before `cutoff` (the current
/// process's start). A run started after it is this process's own and is never touched.
pub async fn running_started_before(pool: &PgPool, cutoff: DateTime<Utc>) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM agent_run WHERE status = 'running' AND started_at < $1 ORDER BY created_at, id"
    ))
    .bind(cutoff)
    .fetch_all(pool)
    .await?)
}

/// Startup reconcile (Q17), step 2: every `running` run that started before `cutoff` belonged to the previous process and can never
/// finish, so it ends `failed`. Runs started at or after `cutoff` (this process's own) and `pending` rows are untouched. The caller
/// completes the tasks of the background ones FIRST (`running_started_before`), so a failed task write leaves the row `running` and the
/// next pass retries. Returns the rows moved.
pub async fn fail_running_at_startup(pool: &PgPool, cutoff: DateTime<Utc>) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(&format!(
        "UPDATE agent_run SET status = 'failed', ended_at = now(), \
            result_preview = 'the coordinator restarted while this run was in progress' \
         WHERE status = 'running' AND started_at < $1 RETURNING {COLUMNS}"
    ))
    .bind(cutoff)
    .fetch_all(pool)
    .await?)
}

/// L5: one statement renews the lease of every `running` row `owner` holds and returns their ids. Conditional on status only: a renew
/// racing recovery is decided by whichever conditional UPDATE commits first (recovery re-checks `lease_until < now()`).
pub async fn renew_leases(pool: &PgPool, owner: Uuid, lease: Duration) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "UPDATE agent_run SET lease_until = now() + make_interval(secs => $2) \
         WHERE owner_instance = $1 AND status = 'running' RETURNING id",
    )
    .bind(owner)
    .bind(secs(lease))
    .fetch_all(pool)
    .await?)
}

/// L11: graceful shutdown hands the owner's `running` rows over at once: their lease lapses now, so the next recovery pass takes them.
/// Returns the number of rows released.
pub async fn release_leases(pool: &PgPool, owner: Uuid) -> anyhow::Result<u64> {
    Ok(sqlx::query("UPDATE agent_run SET lease_until = now() WHERE owner_instance = $1 AND status = 'running'")
        .bind(owner)
        .execute(pool)
        .await?
        .rows_affected())
}

/// L6 recovery: ends up to `limit` `running` rows whose lease lapsed (or is NULL: a pre-lease row of a dead process) as `failed` with
/// [`RECOVERED_PREVIEW`], clears the owner (so the former owner's fenced writes are no-ops) and returns the rows as updated. One
/// statement: the rows are picked `FOR UPDATE SKIP LOCKED`, so concurrent recoverers never take the same row. The caller completes the
/// tasks of the background rows AFTER this commits (lock order task -> agent_run; never nested), and counts metrics from the result.
pub async fn recover_expired(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(&format!(
        "WITH picked AS MATERIALIZED ( \
             SELECT id FROM agent_run \
             WHERE status = 'running' AND (lease_until IS NULL OR lease_until < now()) \
             ORDER BY created_at, id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         UPDATE agent_run SET status = 'failed', ended_at = now(), result_preview = $2, owner_instance = NULL \
         WHERE id IN (SELECT id FROM picked) AND status = 'running' \
         RETURNING {COLUMNS}"
    ))
    .bind(limit)
    .bind(RECOVERED_PREVIEW)
    .fetch_all(pool)
    .await?)
}

/// A background run whose row ended but whose task is still `running` (L6 state-keyed sweep).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct EndedRunOpenTask {
    pub run_id: Uuid,
    pub task_id: Uuid,
    /// The row's terminal status.
    pub status: String,
    /// The row was ended by recovery (`result_preview = RECOVERED_PREVIEW`): the sweep completes its task with the restart text, any other
    /// row with the "result was lost" text.
    pub recovered: bool,
}

/// L6 sweep: `background` rows with an ended status whose task is still `running` and whose `ended_at` is older than `grace` (one lease,
/// so an owner still retrying its task completion is never pre-empted). Oldest first, at most `limit`.
pub async fn ended_runs_with_running_task(pool: &PgPool, grace: Duration, limit: i64) -> anyhow::Result<Vec<EndedRunOpenTask>> {
    Ok(sqlx::query_as(
        "SELECT r.id AS run_id, r.task_id AS task_id, r.status AS status, \
                (r.status = 'failed' AND r.result_preview = $3) AS recovered FROM agent_run r JOIN task t ON t.id = r.task_id \
         WHERE r.mode = 'background' AND r.status NOT IN ('pending', 'running') AND t.status = 'running' \
           AND r.ended_at < now() - make_interval(secs => $1) \
         ORDER BY r.ended_at, r.id LIMIT $2",
    )
    .bind(secs(grace))
    .bind(limit)
    .bind(RECOVERED_PREVIEW)
    .fetch_all(pool)
    .await?)
}

pub async fn get(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<RunRow>> {
    Ok(sqlx::query_as(&format!("SELECT {COLUMNS} FROM agent_run WHERE id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// One keyset page, newest first (`created_at DESC, id DESC`): rows strictly older than `after` in that order, at
/// most `limit` of them (callers ask for one extra to learn whether more remain).
pub async fn list_page(
    pool: &PgPool,
    filter: &RunFilter,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<RunRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM agent_run \
         WHERE ($1::uuid IS NULL OR principal = $1) \
           AND ($2::text IS NULL OR status = $2) \
           AND ($3::text IS NULL OR profile = $3) \
           AND ($4::uuid IS NULL OR conversation_id = $4) \
           AND ($5::timestamptz IS NULL OR (created_at, id) < ($5, $6)) \
         ORDER BY created_at DESC, id DESC LIMIT $7"
    ))
    .bind(filter.principal)
    .bind(filter.status.map(RunStatus::as_str))
    .bind(&filter.profile)
    .bind(filter.conversation_id)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}
