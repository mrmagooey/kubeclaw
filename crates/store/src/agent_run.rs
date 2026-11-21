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
}

const COLUMNS: &str = "id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
     parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
     iterations, tool_calls, model_calls, input_tokens, output_tokens, result_preview, created_at, started_at, ended_at";

/// Inserts the run and returns its id. A `Running` row gets `started_at = now()`; a `Pending` one gets it from
/// `claim_pending`.
pub async fn insert(pool: &PgPool, r: &NewRun) -> anyhow::Result<Uuid> {
    anyhow::ensure!(
        matches!(r.status, RunStatus::Pending | RunStatus::Running),
        "a new agent run starts pending or running, not {}",
        r.status.as_str()
    );
    let id = r.id.unwrap_or_else(Uuid::new_v4);
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
            started_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                 CASE WHEN $11 = 'running' THEN now() END)",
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
    .execute(pool)
    .await?;
    Ok(id)
}

/// Records the task a background run belongs to and makes the run claimable: `running` -> `pending` is NOT allowed
/// (only a row inserted `running` without a task, or `pending` without one, is attached). Returns whether a row moved.
pub async fn attach_task_and_mark_pending(pool: &PgPool, id: Uuid, task_id: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE agent_run SET task_id = $2, status = 'pending', started_at = NULL \
         WHERE id = $1 AND task_id IS NULL AND status IN ('pending', 'running') AND mode = 'background'",
    )
    .bind(id)
    .bind(task_id)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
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
/// [`RESULT_PREVIEW_CHARS`] characters. Returns whether this call moved the row.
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
            output_tokens = $7, result_preview = $8, ended_at = now() \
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

/// Startup reconcile (Q17): every `running` run belonged to the previous process and can never finish, so it ends
/// `failed`. `pending` rows are untouched (the agent pass starts them). Returns the rows moved.
pub async fn fail_running_at_startup(pool: &PgPool) -> anyhow::Result<Vec<RunRow>> {
    Ok(sqlx::query_as(&format!(
        "UPDATE agent_run SET status = 'failed', ended_at = now(), \
            result_preview = 'the coordinator restarted while this run was in progress' \
         WHERE status = 'running' RETURNING {COLUMNS}"
    ))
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
           AND ($4::timestamptz IS NULL OR (created_at, id) < ($4, $5)) \
         ORDER BY created_at DESC, id DESC LIMIT $6"
    ))
    .bind(filter.principal)
    .bind(filter.status.map(RunStatus::as_str))
    .bind(&filter.profile)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}
