//! Subagent runs (docs/specs/2026-11-21-v2-subagents.md section 4.7): one row per `run_agent` / `start_agent`
//! admission. Every status transition is ONE conditional statement, so no interleaving revives a finished run.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// Characters of the result text kept as `result_preview` (the table CHECK is the same bound).
pub const RESULT_PREVIEW_CHARS: usize = 2000;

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
     iterations, tool_calls, model_calls, input_tokens, output_tokens, result_preview, created_at, started_at, ended_at, chain_depth, attachments, started_by, started_via";

/// Inserts the run and returns its id. A `Running` row gets `started_at = now()`; a `Pending` one gets it from
/// `claim_pending`.
pub async fn insert(pool: &PgPool, r: &NewRun) -> anyhow::Result<Uuid> {
    anyhow::ensure!(
        matches!(r.status, RunStatus::Pending | RunStatus::Running),
        "a new agent run starts pending or running, not {}",
        r.status.as_str()
    );
    anyhow::ensure!(
        r.status != RunStatus::Pending || r.task_id.is_some(),
        "a pending agent run needs a task_id: without one it can never be claimed"
    );
    let id = r.id.unwrap_or_else(Uuid::new_v4);
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
            started_at, chain_depth, attachments, started_by, started_via) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                 CASE WHEN $11 = 'running' THEN now() END, $16::int, $17, $18, $19)",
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
    .execute(pool)
    .await?;
    Ok(id)
}

/// Claims up to `limit` pending runs whose task is still `running`, moving each `pending` -> `running` in one
/// statement (`FOR UPDATE SKIP LOCKED`, so concurrent claimers never get the same row). Oldest first.
pub async fn claim_pending(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(&format!(
        "WITH picked AS MATERIALIZED ( \
             SELECT r.id FROM agent_run r JOIN task t ON t.id = r.task_id \
             WHERE r.status = 'pending' AND t.status = 'running' \
             ORDER BY r.created_at, r.id LIMIT $1 FOR UPDATE OF r SKIP LOCKED) \
         UPDATE agent_run SET status = 'running', started_at = now() \
         WHERE id IN (SELECT id FROM picked) AND status = 'pending' \
         RETURNING {COLUMNS}"
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// Ends the run, only from `pending` or `running`. `status` must be terminal. `result_preview` is cut to
/// [`RESULT_PREVIEW_CHARS`] characters. It holds a FIXED core text only (D4): a model-derived ending passes `""` and the guarded text is
/// written later by [`set_result_preview`]. An empty `result_preview` KEEPS what the row holds: a background run's follow-up can deliver
/// (and store its guarded preview) before this finish lands, and finishing must not blank it. A fixed text still overwrites.
/// Returns whether this call moved the row.
pub async fn finish(
    pool: &PgPool,
    id: Uuid,
    status: RunStatus,
    counts: &RunCounts,
    result_preview: &str,
) -> anyhow::Result<bool> {
    anyhow::ensure!(status.is_terminal(), "finish needs a terminal status, not {}", status.as_str());
    let preview: String = result_preview.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET status = $2, iterations = $3, tool_calls = $4, model_calls = $5, input_tokens = $6, \
            output_tokens = $7, result_preview = CASE WHEN $8 = '' THEN result_preview ELSE $8 END, ended_at = now() \
         WHERE id = $1 AND status IN ('pending', 'running')",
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

/// D4: stores the GUARDED result text of a finished run (what the parent model was allowed to see), cut to [`RESULT_PREVIEW_CHARS`]
/// characters on a character boundary. A foreground run is touched only once it has ended, so a live row never shows it. A background
/// run is written whatever its status: its task completes before its row is finished, so the follow-up can deliver in that gap, and
/// `finish` keeps the preview then. Erasure deletes rows (no marker), so nothing else needs protecting. Returns whether a row moved.
pub async fn set_result_preview(pool: &PgPool, id: Uuid, text: &str) -> anyhow::Result<bool> {
    let preview: String = text.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query("UPDATE agent_run SET result_preview = $2 WHERE id = $1 AND (mode = 'background' OR status NOT IN ('pending', 'running'))")
        .bind(id)
        .bind(preview)
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

/// D4: a foreground run is admitted with an empty `task_text`; once its `on_tool_call` guards passed and the run starts, the task is
/// stored here (guards cannot rewrite agent arguments, so a refused call never stores one). Only a `running` row is touched.
pub async fn set_task_text(pool: &PgPool, id: Uuid, text: &str) -> anyhow::Result<bool> {
    let text: String = text.chars().filter(|c| *c != '\0').collect();
    Ok(sqlx::query("UPDATE agent_run SET task_text = $2 WHERE id = $1 AND status = 'running'")
        .bind(id)
        .bind(text)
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
            r.iterations, r.tool_calls, r.model_calls, r.input_tokens, r.output_tokens, r.result_preview, r.created_at, r.started_at, r.ended_at, r.chain_depth, r.attachments, r.started_by, r.started_via",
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
