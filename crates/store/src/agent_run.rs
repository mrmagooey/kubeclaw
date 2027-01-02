//! Subagent runs (docs/specs/2026-11-21-v2-subagents.md section 4.7): one row per `run_agent` / `start_agent`
//! admission. Every status transition is ONE conditional statement, so no interleaving revives a finished run.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};
use std::time::Duration;
use uuid::Uuid;

/// Characters of the result text kept as `result_preview` (the table CHECK is the same bound).
pub const RESULT_PREVIEW_CHARS: usize = 2000;

/// The fixed `result_preview` of a run ended by recovery (its owner process stopped). The original startup-reconcile text.
pub const RECOVERED_PREVIEW: &str = "the coordinator restarted while this run was in progress";

/// The six terminal statuses as stored (the complement of `Pending`, `Running`, `Waiting`); a unit test ties it to
/// [`RunStatus::is_terminal`]. The retention pass deletes only rows in one of these.
pub const TERMINAL_STATUSES: [&str; 6] = ["completed", "max_iterations", "context_exhausted", "timed_out", "cancelled", "failed"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    Pending,
    Running,
    /// Parked on an approval: non-terminal, no owner, no lease; never claimed, renewed or recovered.
    Waiting,
    Completed,
    MaxIterations,
    ContextExhausted,
    TimedOut,
    Cancelled,
    Failed,
}

impl RunStatus {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Pending, Self::Running, Self::Waiting, Self::Completed, Self::MaxIterations, Self::ContextExhausted, Self::TimedOut, Self::Cancelled, Self::Failed];

    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Pending => "pending",
            RunStatus::Running => "running",
            RunStatus::Waiting => "waiting",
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
            "waiting" => RunStatus::Waiting,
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
        !matches!(self, RunStatus::Pending | RunStatus::Running | RunStatus::Waiting)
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

/// Who started a run (G10): the parent model's tool call, a capability through the gateway, or a user through the external
/// agent-run API (`api`, `started_via` NULL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StartedBy {
    #[default]
    Model,
    Capability,
    Api,
}

impl StartedBy {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Model, Self::Capability, Self::Api];

    pub fn as_str(self) -> &'static str {
        match self {
            StartedBy::Model => "model",
            StartedBy::Capability => "capability",
            StartedBy::Api => "api",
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
    /// A user could answer an approval for this run (no capability started it and its parent turn has a user); stored once.
    pub approval_reachable: bool,
    /// N2: 0 for a top-level run, the calling run's depth + 1 for a child.
    pub run_depth: i32,
    /// N6: the run whose `run_agent` call started this one; `None` for a top-level run.
    pub parent_run_id: Option<Uuid>,
    /// The API key (id and name as they are now) that starts the run; written by the insert itself, so a run started with a key
    /// always carries it (C3: a run row without `api_key_id` reads as "no key scope").
    pub api_key: Option<(Uuid, String)>,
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
    /// `model`, `capability` or `api` (G10, agent-run API).
    pub started_by: String,
    /// `capability:<name>` when a capability started the run.
    pub started_via: Option<String>,
    /// The process instance that owns a `running` row (L3); NULL for pending, recovered and pre-lease rows.
    pub owner_instance: Option<Uuid>,
    /// When the owner's lease on a `running` row lapses (database clock).
    pub lease_until: Option<DateTime<Utc>>,
    /// Times recovery re-queued the run (T6).
    pub resume_count: i32,
    /// Times the transcript was compacted (T9).
    pub compactions: i32,
    /// False once a transcript write failed: recovery then fails the run instead of re-queueing it (T5).
    pub resumable: bool,
    /// The claim's number (`resume_count + approvals` at claim time); every background running-row write is conditional on it (T14).
    /// Each requeue bumps `resume_count` and each park bumps `approvals`, so every claim of a run gets a distinct number.
    pub execution: i32,
    /// Parks of this run; written only by [`park_run`].
    pub approvals: i32,
    /// Decided at admission; never recomputed.
    pub approval_reachable: bool,
    /// N2: 0 for a top-level run, the calling run's depth + 1 for a child.
    pub run_depth: i32,
    /// N6: the calling run; NULL for a top-level run or once the parent was erased.
    pub parent_run_id: Option<Uuid>,
    /// The API key that started the run (migration 0101): its id and its name as it was then. `None` for a run started with a
    /// session, by a model or by a capability. Written by the start's insert ([`NewRun::api_key`]).
    pub api_key_id: Option<Uuid>,
    pub api_key_name: Option<String>,
    /// A direct tool call bound to a running capability task (migration 0135, docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the
    /// bound task's user. `None` for every unbound run. All four binding columns are set together or not at all (`agent_run_binding_shape`).
    pub subject_principal: Option<Uuid>,
    /// The bound task's id, capability and external id as they were at the start (snapshots: the task row may be scrubbed later).
    pub bound_task_id: Option<Uuid>,
    pub bound_task_capability: Option<String>,
    pub bound_task_external_id: Option<String>,
}

/// The binding of a direct tool call to a running capability task (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): written on the
/// run row by the one start transaction ([`crate::task::create_bound_task_with_run`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundTask {
    /// The bound capability task.
    pub task: Uuid,
    /// The bound task's user (the subject of the call).
    pub subject: Uuid,
    pub capability: String,
    pub external_id: String,
}

impl RunRow {
    /// `(bound task, subject)` of a task-bound direct tool call; `None` for every other run.
    pub fn binding(&self) -> Option<(Uuid, Uuid)> {
        self.bound_task_id.zip(self.subject_principal)
    }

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
    /// Only runs a capability started: `started_via = 'capability:<name>'`.
    pub capability: Option<String>,
    /// Only runs whose task is a child of this task (`task.parent_task_id`).
    pub parent_task: Option<Uuid>,
}

const COLUMNS: &str = "id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
     parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
     iterations, tool_calls, model_calls, input_tokens, output_tokens, result_preview, created_at, started_at, ended_at, chain_depth, attachments, started_by, started_via, owner_instance, lease_until, \
     resume_count, compactions, resumable, execution, approvals, approval_reachable, run_depth, parent_run_id, api_key_id, api_key_name, \
     subject_principal, bound_task_id, bound_task_capability, bound_task_external_id";

/// `COLUMNS` with every name qualified by the alias `p`, for a `RETURNING` over a join.
fn prefixed(p: &str) -> String {
    COLUMNS.split(',').map(|c| format!("{p}.{}", c.trim())).collect::<Vec<_>>().join(", ")
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Inserts the run and returns its id. A `Running` row gets `started_at = now()` and, in the same statement, `owner_instance = owner`
/// and `lease_until = now() + lease` (L4); a `Pending` one has no owner and gets all three from `claim_pending`.
///
/// `fence` is the creating turn's: with `Some` the insert runs in a transaction that starts with [`fence`](crate::fence::fence), so a
/// turn another process took over inserts no run and fails `Fenced` (`is_fenced`); `None` is not a turn write.
pub async fn insert(
    pool: &PgPool,
    r: &NewRun,
    owner: Uuid,
    lease: Duration,
    fence: Option<&crate::fence::Fence>,
) -> anyhow::Result<Uuid> {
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
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    let id = insert_in_tx(&mut tx, r, owner, lease, None).await?;
    tx.commit().await?;
    Ok(id)
}

/// [`insert`]'s statement inside the caller's transaction (the capability background start inserts the run with its child task, a
/// task-bound direct tool call with its own task and its `bound` binding).
pub(crate) async fn insert_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    r: &NewRun,
    owner: Uuid,
    lease: Duration,
    bound: Option<&BoundTask>,
) -> anyhow::Result<Uuid> {
    let id = r.id.unwrap_or_else(Uuid::new_v4);
    sqlx::query(
        "INSERT INTO agent_run (id, profile, mode, principal, conversation_id, channel_instance_id, conversation_ref, \
            parent_turn_id, parent_tool_use_id, task_id, status, profile_snapshot, effective_tools, model, task_text, \
            started_at, chain_depth, attachments, started_by, started_via, owner_instance, lease_until, approval_reachable, run_depth, parent_run_id, api_key_id, api_key_name, \
            subject_principal, bound_task_id, bound_task_capability, bound_task_external_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, \
                 CASE WHEN $11 = 'running' THEN now() END, $16::int, $17, $18, $19, \
                 CASE WHEN $11 = 'running' THEN $20::uuid END, \
                 CASE WHEN $11 = 'running' THEN now() + make_interval(secs => $21) END, $22, $23, $24, $25, $26, $27, $28, $29, $30)",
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
    .bind(r.approval_reachable)
    .bind(r.run_depth)
    .bind(r.parent_run_id)
    .bind(r.api_key.as_ref().map(|k| k.0))
    .bind(r.api_key.as_ref().map(|k| &k.1))
    .bind(bound.map(|b| b.subject))
    .bind(bound.map(|b| b.task))
    .bind(bound.map(|b| &b.capability))
    .bind(bound.map(|b| &b.external_id))
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

/// Claims up to `limit` pending runs whose task is still `running`, moving each `pending` -> `running` in one
/// statement (`FOR UPDATE SKIP LOCKED`, so concurrent claimers never get the same row), which also sets `owner_instance = owner` and
/// `lease_until = now() + lease` (L4). Oldest first.
pub async fn claim_pending(pool: &PgPool, limit: i64, owner: Uuid, lease: Duration) -> anyhow::Result<Vec<RunRow>> {
    claim_pending_excluding(pool, limit, owner, lease, &[]).await
}

/// [`claim_pending`] that never claims a row whose id is in `exclude`: the runs the calling pass already handed back with [`unclaim`]
/// (an older execution of each is still alive in this process), so the pass does not claim and hand back the same row again.
pub async fn claim_pending_excluding(pool: &PgPool, limit: i64, owner: Uuid, lease: Duration, exclude: &[Uuid]) -> anyhow::Result<Vec<RunRow>> {
    debug_assert!(!owner.is_nil(), "an agent_run owner is a real instance id, never nil");
    Ok(sqlx::query_as(&format!(
        "WITH picked AS MATERIALIZED ( \
             SELECT r.id FROM agent_run r JOIN task t ON t.id = r.task_id \
             WHERE r.status = 'pending' AND t.status = 'running' AND r.id <> ALL($4) \
             ORDER BY r.created_at, r.id LIMIT $1 FOR UPDATE OF r SKIP LOCKED) \
         UPDATE agent_run SET status = 'running', started_at = COALESCE(started_at, now()), owner_instance = $2, \
            execution = resume_count + approvals, \
            lease_until = now() + make_interval(secs => $3) \
         WHERE id IN (SELECT id FROM picked) AND status = 'pending' \
         RETURNING {COLUMNS}"
    ))
    .bind(limit)
    .bind(owner)
    .bind(secs(lease))
    .bind(exclude)
    .fetch_all(pool)
    .await?)
}

/// Hands a claimed run back: `running` -> `pending`, owner and lease cleared, only when `owner` holds the row in `execution`. The claimer
/// that finds the run still registered in its own process (an older execution winding down) calls it so the next pass takes the row
/// instead of leaving it `running` and owned with nothing executing. The older execution stays fenced: the next claim sets a different
/// execution number from the counters. Returns whether this call moved the row (a foreign owner, another execution or a row that is not
/// `running` is a no-op).
pub async fn unclaim(pool: &PgPool, id: Uuid, owner: Uuid, execution: i32) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE agent_run SET status = 'pending', owner_instance = NULL, lease_until = NULL \
         WHERE id = $1 AND status = 'running' AND owner_instance = $2 AND execution = $3",
    )
    .bind(id)
    .bind(owner)
    .bind(execution)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Ends a `running` run that `owner` holds in `execution` (L5, T14 fencing). `status` must be terminal. `result_preview` is cut to
/// [`RESULT_PREVIEW_CHARS`] characters. It holds a FIXED core text only (D4): a model-derived ending passes `""` and the guarded text is
/// written later by [`set_result_preview`]. An empty `result_preview` KEEPS what the row holds: finishing must not blank a preview that
/// was stored first. A fixed text still overwrites. Returns whether this call moved the row: a foreign owner, a stale execution, a row
/// recovery already took and a row that is not `running` are all no-ops (`false`), and the caller then records nothing.
///
/// Two statements (T12): the UPDATE, then, only when it moved the row, a SEPARATE later `DELETE` of the run's transcript (a fresh snapshot,
/// so it sees an append that held the row lock). A fenced call deletes nothing. The caller owns the transaction (a background completion
/// runs it inside its own; pool callers use [`finish_pooled`]).
/// A `pending` row has no owner: [`finish_pending_of_ended_tasks`] ends those.
pub async fn finish(
    conn: &mut PgConnection,
    id: Uuid,
    owner: Uuid,
    execution: i32,
    status: RunStatus,
    counts: &RunCounts,
    result_preview: &str,
) -> anyhow::Result<bool> {
    anyhow::ensure!(status.is_terminal(), "finish needs a terminal status, not {}", status.as_str());
    let preview: String = result_preview.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    let moved = sqlx::query(
        "UPDATE agent_run SET status = $2, iterations = $3, tool_calls = $4, model_calls = $5, input_tokens = $6, \
            output_tokens = $7, result_preview = CASE WHEN $8 = '' THEN result_preview ELSE $8 END, ended_at = now(), parked_call = NULL \
         WHERE id = $1 AND status = 'running' AND owner_instance = $9 AND execution = $10",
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
    .bind(execution)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1;
    if moved {
        sqlx::query("DELETE FROM agent_run_message WHERE run_id = $1").bind(id).execute(&mut *conn).await?;
    }
    Ok(moved)
}

/// [`finish`] in its own short transaction, for callers that hold a pool.
pub async fn finish_pooled(
    pool: &PgPool,
    id: Uuid,
    owner: Uuid,
    execution: i32,
    status: RunStatus,
    counts: &RunCounts,
    result_preview: &str,
) -> anyhow::Result<bool> {
    let mut tx = pool.begin().await?;
    let moved = finish(&mut tx, id, owner, execution, status, counts, result_preview).await?;
    tx.commit().await?;
    Ok(moved)
}

/// D4 + L5: stores the GUARDED result text of a finished run (what the parent model was allowed to see), cut to [`RESULT_PREVIEW_CHARS`]
/// characters on a character boundary. A foreground run is touched only once it has ended, so a live row never shows it. A background
/// run is written while `running` only by its OWNER (`owner`; a foreign or recovered owner is a no-op): its task completes before its row
/// is finished, so the follow-up can deliver in that gap, and `finish` keeps the preview then. Once the row has ended the write is allowed
/// whoever ended it, so delivery's post-end guarded preview is never dropped. Erasure deletes rows (no marker), so nothing else needs
/// protecting. `owner = None` is for POST-END callers only (delivery, the capability launcher after `finish`): with `None` a `running` row
/// is NEVER written (the owner comparison is against NULL), only an ended one. A `pending` or `waiting` row is never written (it has not started, or it is parked).
/// Returns whether a row moved.
///
/// `Some((owner, execution))` has no production caller today (delivery and the launcher write after the end and pass `None`). The branch is kept on
/// purpose: it is the fenced form the spec's L5 prescribes for any write to a still-`running` row, the store tests assert it, and a
/// future caller that writes before `finish` must pass its owner so a recovered or foreign owner is a no-op.
pub async fn set_result_preview(pool: &PgPool, id: Uuid, owner: Option<(Uuid, i32)>, text: &str) -> anyhow::Result<bool> {
    let preview: String = text.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET result_preview = $2 WHERE id = $1 \
           AND ((status = 'running' AND mode = 'background' AND owner_instance = $3 AND execution = $4) \
                OR status NOT IN ('pending', 'running', 'waiting'))",
    )
    .bind(id)
    .bind(preview)
    .bind(owner.map(|o| o.0))
    .bind(owner.map(|o| o.1))
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Writes the preview of an ended run only while it has none (one statement, so a concurrent preview is never overwritten). Same
/// fencing as [`set_result_preview`] for the status; no owner form. Returns whether a row moved.
pub async fn set_result_preview_if_empty(pool: &PgPool, id: Uuid, text: &str) -> anyhow::Result<bool> {
    let preview: String = text.chars().take(RESULT_PREVIEW_CHARS).filter(|c| *c != '\0').collect();
    Ok(sqlx::query(
        "UPDATE agent_run SET result_preview = $2 WHERE id = $1 AND result_preview = '' \
           AND status NOT IN ('pending', 'running', 'waiting')",
    )
    .bind(id)
    .bind(preview)
    .execute(pool)
    .await?
    .rows_affected()
        > 0)
}

/// Records the activity entry id of a run (`activity_turn_id`, migration 0119) at its start, so a replica that does not hold the run can find
/// its owner from the entry id (HA R11 decision 11). Only a `running` row owned by `owner` in `execution` is touched; returns whether it was.
pub async fn set_activity_turn_id(
    pool: &PgPool,
    run: Uuid,
    owner: Uuid,
    execution: i64,
    turn_id: &str,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE agent_run SET activity_turn_id = $2 \
         WHERE id = $1 AND status = 'running' AND owner_instance = $3 AND execution = $4::bigint",
    )
    .bind(run)
    .bind(turn_id)
    .bind(owner)
    .bind(execution)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// D4: a foreground run is admitted with an empty `task_text`; once its `on_tool_call` guards passed and the run starts, the task is
/// stored here (guards cannot rewrite agent arguments, so a refused call never stores one). Only a `running` row owned by `owner` is
/// touched (L5).
pub async fn set_task_text(pool: &PgPool, id: Uuid, owner: Uuid, execution: i32, text: &str) -> anyhow::Result<bool> {
    let text: String = text.chars().filter(|c| *c != '\0').collect();
    Ok(sqlx::query("UPDATE agent_run SET task_text = $2 WHERE id = $1 AND status = 'running' AND owner_instance = $3 AND execution = $4")
        .bind(id)
        .bind(text)
        .bind(owner)
        .bind(execution)
        .execute(pool)
        .await?
        .rows_affected()
        > 0)
}

/// R3 and the Task-2 deferred note 8: a `pending` or `waiting` run whose task is no longer running (cancelled, timed out, or erased) can
/// never be claimed or decided. It ends `timed_out` when its task did, else `cancelled`; its transcript and `parked_call` go with it.
/// Returns the rows moved. The agent pass calls [`finish_pending_of_ended_tasks_detailed`] before every claim; THIS form is a TEST-ONLY
/// wrapper (it drops the cancelled request ids).
///
/// ONE transaction, lock order agent_run -> approval_request (module comment of `approval_request`): the runs end first (locked in
/// `ORDER BY id`), then the pending parked requests of exactly the runs that ended are cancelled (`cancelled` / `turn_cancelled`). A decision
/// that committed first made the run `pending`, which the first statement ends too; one that comes later finds the request cancelled.
/// A deadlock or serialization failure is retried once.
#[doc(hidden)]
pub async fn finish_pending_of_ended_tasks(pool: &PgPool) -> anyhow::Result<Vec<RunRow>> {
    Ok(finish_pending_of_ended_tasks_detailed(pool).await?.0)
}

/// [`finish_pending_of_ended_tasks`], also returning the ids of the parked requests it cancelled, so the caller can announce and
/// count each one.
pub async fn finish_pending_of_ended_tasks_detailed(pool: &PgPool) -> anyhow::Result<(Vec<RunRow>, Vec<Uuid>)> {
    crate::approval_request::retry_once(|| finish_pending_once(pool)).await
}

async fn finish_pending_once(pool: &PgPool) -> anyhow::Result<(Vec<RunRow>, Vec<Uuid>)> {
    let returning = prefixed("r");
    let mut tx = pool.begin().await?;
    let rows: Vec<RunRow> = sqlx::query_as(&format!(
        "WITH picked AS ( \
             SELECT a.id, t.status AS task_status FROM agent_run a LEFT JOIN task t ON t.id = a.task_id \
             WHERE a.status IN ('pending', 'waiting') AND (t.id IS NULL OR t.status <> 'running') \
             ORDER BY a.id FOR UPDATE OF a), \
         ended AS ( \
             UPDATE agent_run r SET status = CASE WHEN p.task_status = 'timed_out' THEN 'timed_out' ELSE 'cancelled' END, ended_at = now(), \
                result_preview = 'the task ended before the run started', parked_call = NULL \
             FROM picked p \
             WHERE r.id = p.id AND r.status IN ('pending', 'waiting') \
             RETURNING {returning}), \
         gone AS (DELETE FROM agent_run_message WHERE run_id IN (SELECT id FROM ended)) \
         SELECT * FROM ended"
    ))
    .fetch_all(&mut *tx)
    .await?;
    let mut cancelled: Vec<Uuid> = Vec::new();
    if !rows.is_empty() {
        let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
        cancelled = sqlx::query_scalar(
            "UPDATE approval_request SET state = 'cancelled', resolution = 'turn_cancelled', decided_at = now(), channel_code_hash = NULL, owner_subject = NULL \
             WHERE parked AND state = 'pending' AND agent_run_id = ANY($1) RETURNING id",
        )
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
        crate::approval_request::audit_system_resolution(&mut tx, &cancelled, "cancelled").await?;
        crate::approval_notice::settle_resolved(&mut tx, &cancelled, Some(crate::approval_notice::Surface::TaskEnded)).await?;
    }
    tx.commit().await?;
    Ok((rows, cancelled))
}

/// L5: one statement renews the lease of every `running` row `owner` holds that is LIVE in the caller's process and returns their ids:
/// every foreground row (it runs inside a turn of this process) and the background rows listed in `live_background` (the registry
/// snapshot the caller took before the statement). A background row that left the registry (a self-stop that could not write, any other
/// drop) is NOT renewed, so its lease lapses and recovery takes it. Conditional on status: a renew racing recovery is decided by
/// whichever conditional UPDATE commits first (recovery re-checks `lease_until < now()`).
pub async fn renew_leases(pool: &PgPool, owner: Uuid, lease: Duration, live_background: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "UPDATE agent_run SET lease_until = now() + make_interval(secs => $2) \
         WHERE owner_instance = $1 AND status = 'running' AND (mode = 'foreground' OR id = ANY($3)) RETURNING id",
    )
    .bind(owner)
    .bind(secs(lease))
    .bind(live_background)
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

/// The outcome of one recovery pass (T6).
#[derive(Debug, Clone, Default)]
pub struct Recovered {
    /// Background rows put back to `pending` (resume_count already incremented); their transcripts are kept.
    pub requeued: Vec<RunRow>,
    /// Rows ended `failed` with [`RECOVERED_PREVIEW`] (cycle 5 behaviour); their transcripts were deleted.
    pub failed: Vec<RunRow>,
}

/// L6 + T6 recovery, ONE short transaction: (1) one UPDATE over up to `limit` `running` rows whose lease lapsed (or is NULL: a pre-lease row
/// of a dead process), picked `FOR UPDATE SKIP LOCKED` so concurrent recoverers never take the same row. A `CASE` decides per row:
/// REQUEUE (`pending`, owner and lease cleared, `resume_count + 1`, preview emptied, `ended_at` NULL) when the row is `background`,
/// `resumable`, `resume_count < max_resumes` and its task is `running` with a deadline ahead; otherwise FAIL as cycle 5 (`failed`,
/// [`RECOVERED_PREVIEW`], owner cleared, so the former owner's fenced writes are no-ops). The picked set is a MATERIALIZED CTE (a plain subquery in `FROM` let the planner re-run the `LIMIT` per row). The task is read without a lock (see the spec's T6). (2) A second
/// statement deletes the transcripts of the FAILED ids (a fresh snapshot while the row locks are held). The caller completes the tasks of
/// the failed background rows AFTER this commits (lock order task -> agent_run) and counts metrics from the result.
pub async fn recover_expired(pool: &PgPool, limit: i64, max_resumes: i32) -> anyhow::Result<Recovered> {
    let returning = prefixed("r");
    let mut tx = pool.begin().await?;
    let rows: Vec<RunRow> = sqlx::query_as(&format!(
        "WITH q AS MATERIALIZED ( \
             SELECT a.id, (a.mode = 'background' AND a.resumable AND a.resume_count < $3 \
                           AND t.status = 'running' AND t.deadline_at > now()) AS requeue \
             FROM agent_run a LEFT JOIN task t ON t.id = a.task_id \
             WHERE a.status = 'running' AND (a.lease_until IS NULL OR a.lease_until < now()) \
             ORDER BY a.created_at, a.id LIMIT $1 FOR UPDATE OF a SKIP LOCKED) \
         UPDATE agent_run r SET \
            status = CASE WHEN q.requeue THEN 'pending' ELSE 'failed' END, \
            ended_at = CASE WHEN q.requeue THEN NULL ELSE now() END, \
            result_preview = CASE WHEN q.requeue THEN '' ELSE $2 END, \
            owner_instance = NULL, \
            parked_call = CASE WHEN q.requeue THEN r.parked_call ELSE NULL END, \
            lease_until = CASE WHEN q.requeue THEN NULL ELSE r.lease_until END, \
            resume_count = r.resume_count + CASE WHEN q.requeue THEN 1 ELSE 0 END \
         FROM q \
         WHERE r.id = q.id AND r.status = 'running' \
         RETURNING {returning}"
    ))
    .bind(limit)
    .bind(RECOVERED_PREVIEW)
    .bind(max_resumes)
    .fetch_all(&mut *tx)
    .await?;
    let (requeued, failed): (Vec<RunRow>, Vec<RunRow>) = rows.into_iter().partition(|r| r.status == "pending");
    if !failed.is_empty() {
        let ids: Vec<Uuid> = failed.iter().map(|r| r.id).collect();
        sqlx::query("DELETE FROM agent_run_message WHERE run_id = ANY($1)").bind(ids).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    Ok(Recovered { requeued, failed })
}

/// T3 backstop: deletes the transcript rows of runs that ended (not `pending`, `running` or `waiting`) more than `grace` ago. Only a code path that
/// forgot its own delete can leave any. Returns the number of rows deleted.
///
/// BACKSTOP ONLY: every ending path (`finish`, `recover_expired`, `finish_pending_of_ended_tasks`) deletes the transcript itself in the same
/// transaction, so in a healthy system `agent_run_message` holds rows of live (`running`/`pending`) runs only and this finds nothing. That is
/// why it needs no index on `ended_at`: it runs rarely, the table is small by construction, and the join is driven by the primary key
/// `(run_id, seq)` of `agent_run_message`. Do not rely on it for correctness.
pub async fn sweep_ended_transcripts(pool: &PgPool, grace: Duration) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM agent_run_message m USING agent_run r \
         WHERE m.run_id = r.id AND r.status NOT IN ('pending', 'running', 'waiting') AND r.ended_at < now() - make_interval(secs => $1)",
    )
    .bind(secs(grace))
    .execute(pool)
    .await?
    .rows_affected())
}

/// The outcome of a transcript write: the row was ours (`Appended`) or a foreign owner, a stale execution or an ended run fenced it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appended {
    Appended,
    Fenced,
}

/// The outcome of [`compact_transcript`]: the compaction was written (`Compacted`) or a foreign owner, a stale execution or an ended run
/// fenced it and nothing changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compacted {
    Compacted,
    Fenced,
}

/// One stored transcript row.
#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct StoredRow {
    pub seq: i32,
    pub role: String,
    pub content: Value,
    pub prompt_tokens: Option<i32>,
}

/// T4/T12/T14: ONE transaction. Its FIRST statement is the owner-, execution- and status-conditional counters UPDATE, which is the row
/// lock and the fence: no row means [`Appended::Fenced`] and nothing is inserted. Otherwise the rows go in at consecutive `seq` from
/// `first_seq`, their content passed through the `message` table's NUL scrub. `clear_parked = Some(id)` also clears `parked_call` in the same
/// conditional UPDATE when its `approval_id` is `id` (P16: the refusal result and the clear commit together).
pub async fn append_transcript(
    conn: &mut PgConnection,
    run: Uuid,
    owner: Uuid,
    execution: i32,
    first_seq: i32,
    rows: &[(&str, &Value, Option<i32>)],
    counts: &RunCounts,
    clear_parked: Option<Uuid>,
) -> anyhow::Result<Appended> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    if !write_counts(&mut tx, run, owner, execution, counts, None, clear_parked).await? {
        return Ok(Appended::Fenced);
    }
    insert_rows(&mut tx, run, first_seq, rows).await?;
    tx.commit().await?;
    Ok(Appended::Appended)
}

/// Inserts transcript rows at consecutive `seq` from `first_seq`, their content passed through the `message` table's NUL scrub.
async fn insert_rows(
    conn: &mut PgConnection,
    run: Uuid,
    first_seq: i32,
    rows: &[(&str, &Value, Option<i32>)],
) -> anyhow::Result<()> {
    for (i, (role, content, prompt_tokens)) in rows.iter().enumerate() {
        let seq = first_seq
            .checked_add(i32::try_from(i)?)
            .ok_or_else(|| anyhow::anyhow!("transcript seq overflow: first_seq {first_seq} + {i}"))?;
        // Cloned only when it holds a NUL; the common row is bound as it is.
        let scrubbed;
        let content: &Value = if crate::text::contains_nul(content) {
            let mut c = (*content).clone();
            crate::text::scrub_nul(&mut c);
            scrubbed = c;
            &scrubbed
        } else {
            content
        };
        sqlx::query("INSERT INTO agent_run_message (run_id, seq, role, content, prompt_tokens) VALUES ($1, $2, $3, $4, $5)")
            .bind(run)
            .bind(seq)
            .bind(role)
            .bind(content)
            .bind(prompt_tokens)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The conditional counters UPDATE shared by appends and compactions; `compaction` also sets the summary, the cut and `compactions + 1`,
/// but only when its cut is not behind the stored one (a stale compaction changes neither the summary, the cut nor the count; a NULL
/// `$9` compares as unknown, so an append changes none of them).
async fn write_counts(
    conn: &mut PgConnection,
    run: Uuid,
    owner: Uuid,
    execution: i32,
    c: &RunCounts,
    compaction: Option<(&str, i32)>,
    clear_parked: Option<Uuid>,
) -> anyhow::Result<bool> {
    let summary = compaction.map(|c| crate::text::scrub_nul_str(c.0).into_owned());
    let through = compaction.map(|c| c.1);
    Ok(sqlx::query(
        "UPDATE agent_run SET iterations = $4, tool_calls = $5, model_calls = $6, input_tokens = $7, output_tokens = $8, \
            transcript_summary = CASE WHEN $9::int >= COALESCE(compacted_through_seq, 0) THEN $10 ELSE transcript_summary END, \
            compacted_through_seq = CASE WHEN $9::int >= COALESCE(compacted_through_seq, 0) THEN $9 ELSE compacted_through_seq END, \
            compactions = compactions + CASE WHEN $9::int >= COALESCE(compacted_through_seq, 0) THEN 1 ELSE 0 END, \
            parked_call = CASE WHEN $11::text IS NOT NULL AND parked_call->>'approval_id' = $11 THEN NULL ELSE parked_call END \
         WHERE id = $1 AND owner_instance = $2 AND execution = $3 AND status = 'running'",
    )
    .bind(run)
    .bind(owner)
    .bind(execution)
    .bind(c.iterations)
    .bind(c.tool_calls)
    .bind(c.model_calls)
    .bind(c.input_tokens)
    .bind(c.output_tokens)
    .bind(through)
    .bind(summary)
    .bind(clear_parked.map(|id| id.to_string()))
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1)
}

/// T5: turns the run's `resumable` flag off (it only ever goes true -> false); owner- and execution-conditional. Returns whether it wrote.
pub async fn mark_not_resumable(pool: &PgPool, run: Uuid, owner: Uuid, execution: i32) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE agent_run SET resumable = false \
         WHERE id = $1 AND owner_instance = $2 AND execution = $3 AND status = 'running'",
    )
    .bind(run)
    .bind(owner)
    .bind(execution)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// T9: ONE transaction. The first statement is the conditional counters UPDATE (lock and fence) that also stores the summary, the cut and
/// `compactions + 1` (the cut never moves backwards: `GREATEST` with the stored one, so a stale smaller `through_seq` only re-deletes rows
/// that are already gone); then the rows folded into the summary (`seq <= through_seq`) are deleted. No row from the first statement:
/// [`Compacted::Fenced`], nothing deleted.
pub async fn compact_transcript(
    conn: &mut PgConnection,
    run: Uuid,
    owner: Uuid,
    execution: i32,
    summary: &str,
    through_seq: i32,
    counts: &RunCounts,
) -> anyhow::Result<Compacted> {
    let mut tx = sqlx::Connection::begin(&mut *conn).await?;
    if !write_counts(&mut tx, run, owner, execution, counts, Some((summary, through_seq)), None).await? {
        return Ok(Compacted::Fenced);
    }
    sqlx::query("DELETE FROM agent_run_message WHERE run_id = $1 AND seq <= $2").bind(run).bind(through_seq).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Compacted::Compacted)
}

/// T7: the summary, the cut and the stored rows after it, in `seq` order. The head and the rows come from ONE statement (one snapshot), so
/// a concurrent compaction cannot drop rows between them. The rows are the CONTIGUOUS run starting at `compacted_through + 1` (1 when there
/// is no cut): the first gap ends the list, so a hole never yields a transcript with a missing middle.
pub async fn load_transcript(pool: &PgPool, run: Uuid) -> anyhow::Result<(Option<String>, Option<i32>, Vec<StoredRow>)> {
    let recs = sqlx::query(
        "SELECT a.transcript_summary, a.compacted_through_seq, m.seq, m.role, m.content, m.prompt_tokens \
         FROM agent_run a LEFT JOIN agent_run_message m ON m.run_id = a.id AND m.seq > COALESCE(a.compacted_through_seq, 0) \
         WHERE a.id = $1 ORDER BY m.seq",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    let Some(first) = recs.first() else { return Ok((None, None, Vec::new())) };
    let summary: Option<String> = first.try_get("transcript_summary")?;
    let through: Option<i32> = first.try_get("compacted_through_seq")?;
    let mut rows: Vec<StoredRow> = Vec::new();
    let mut expect = through.unwrap_or(0).checked_add(1).ok_or_else(|| anyhow::anyhow!("transcript cut overflow"))?;
    for r in &recs {
        let Some(seq) = r.try_get::<Option<i32>, _>("seq")? else { break };
        if seq != expect {
            break;
        }
        rows.push(StoredRow { seq, role: r.try_get("role")?, content: r.try_get("content")?, prompt_tokens: r.try_get("prompt_tokens")? });
        expect = match expect.checked_add(1) {
            Some(n) => n,
            None => break,
        };
    }
    Ok((summary, through, rows))
}

/// A background run whose row ended but whose task is still `running` (L6 state-keyed sweep).
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct EndedRunOpenTask {
    pub run_id: Uuid,
    pub task_id: Uuid,
    /// The run's profile: the `capability` the task was created with, which `complete_task` keys on.
    pub profile: String,
    /// The row's terminal status.
    pub status: String,
    /// The row was ended by recovery (`result_preview = RECOVERED_PREVIEW`): the sweep completes its task with the restart text, any other
    /// row with the "result was lost" text.
    pub recovered: bool,
}

/// L6 sweep: `background` rows with an ended status whose task is still `running` and whose `ended_at` is older than `grace` (one lease,
/// so an owner still retrying its task completion is never pre-empted). Oldest first, at most `limit`.
// No index of its own: the planner drives this from `task_running_deadline_idx` / `task_principal_running_idx` (the few `running` tasks),
// then `agent_run_task_idx` per task, and sorts the handful that match. An index on `ended_at` would invite the opposite plan, walking
// the oldest ended rows (mostly with completed tasks) first, so it is deliberately absent (checked with EXPLAIN, migration 0076 untouched).
pub async fn ended_runs_with_running_task(pool: &PgPool, grace: Duration, limit: i64) -> anyhow::Result<Vec<EndedRunOpenTask>> {
    Ok(sqlx::query_as(
        "SELECT r.id AS run_id, r.task_id AS task_id, r.profile AS profile, r.status AS status, \
                (r.status = 'failed' AND r.result_preview = $3) AS recovered FROM agent_run r JOIN task t ON t.id = r.task_id \
         WHERE r.mode = 'background' AND r.status NOT IN ('pending', 'running', 'waiting') AND t.status = 'running' \
           AND r.ended_at < now() - make_interval(secs => $1) \
         ORDER BY r.ended_at, r.id LIMIT $2",
    )
    .bind(secs(grace))
    .bind(limit)
    .bind(RECOVERED_PREVIEW)
    .fetch_all(pool)
    .await?)
}

/// What the gateway's run scope check reads about a run, in one statement (C3).
#[derive(Debug, Clone)]
pub struct ScopeInputs {
    pub principal: Uuid,
    pub profile: String,
    pub effective_tools: Value,
    pub api_key_id: Option<Uuid>,
    /// False when `api_key_id` names a key row that no longer exists (the column has no foreign key; erasing a principal deletes its keys).
    pub key_row_present: bool,
    pub key_scope: Option<Vec<String>>,
}

/// The scope inputs of run `id` (its key's scope read live), `None` for no such run.
pub async fn scope_inputs(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ScopeInputs>> {
    let row = sqlx::query(
        "SELECT r.principal, r.profile, r.effective_tools, r.api_key_id, (k.id IS NOT NULL) AS key_row_present, k.tool_scope \
         FROM agent_run r LEFT JOIN admin_api_key k ON k.id = r.api_key_id WHERE r.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(ScopeInputs {
        principal: row.try_get("principal")?,
        profile: row.try_get("profile")?,
        effective_tools: row.try_get("effective_tools")?,
        api_key_id: row.try_get("api_key_id")?,
        key_row_present: row.try_get("key_row_present")?,
        key_scope: row.try_get("tool_scope")?,
    }))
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
           AND ($8::text IS NULL OR started_via = 'capability:' || $8) \
           AND ($9::uuid IS NULL OR task_id IN (SELECT id FROM task WHERE parent_task_id = $9)) \
         ORDER BY created_at DESC, id DESC LIMIT $7"
    ))
    .bind(filter.principal)
    .bind(filter.status.map(RunStatus::as_str))
    .bind(&filter.profile)
    .bind(filter.conversation_id)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .bind(&filter.capability)
    .bind(filter.parent_task)
    .fetch_all(pool)
    .await?)
}

/// The system channel instance of the external agent-run API (`registry::API_CHANNEL_INSTANCE`).
const API_INSTANCE: &str = crate::registry::API_CHANNEL_INSTANCE;

/// What an API run id is for one principal ([`api_run_state`]).
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // the spec's shape; a short-lived value
pub enum ApiRunState {
    /// No run of this principal's API has the id and no task burned it: a start may use it.
    Free,
    /// The principal's own API run.
    Existing(RunRow),
    /// The run row is gone (erased) but its task `agent:<id>` remains, and task keys are unique forever: the id may not be reused.
    Burned,
}

/// The state of API run `id` for `principal`: their row on `kubeclaw-api` is `Existing`; else a task with `source = 'agent'` and
/// `external_key = agent:<id>` means `Burned`; else `Free`. Another principal's row is not visible here (a row of theirs reads as
/// `Burned` through the task key only when their run row is gone, never as `Existing`).
pub async fn api_run_state(pool: &PgPool, id: Uuid, principal: Uuid) -> anyhow::Result<ApiRunState> {
    if let Some(row) = sqlx::query_as::<_, RunRow>(&format!(
        "SELECT {COLUMNS} FROM agent_run WHERE id = $1 AND channel_instance_id = $2 AND principal = $3"
    ))
    .bind(id)
    .bind(API_INSTANCE)
    .bind(principal)
    .fetch_optional(pool)
    .await?
    {
        return Ok(ApiRunState::Existing(row));
    }
    let burned: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM task WHERE source = 'agent' AND external_key = $1)")
        .bind(crate::task::external_key(&crate::task::agent_external_id(id)))
        .fetch_one(pool)
        .await?;
    Ok(if burned { ApiRunState::Burned } else { ApiRunState::Free })
}

/// An API run with its task's deadline.
#[derive(Debug, Clone)]
pub struct ApiRun {
    pub row: RunRow,
    /// `task.deadline_at` of the run's task; `None` when the run has no task.
    pub deadline_at: Option<DateTime<Utc>>,
}

impl ApiRun {
    /// The view of a run THIS call just inserted, built from the insert's own inputs with no database read: a fresh run is `pending`,
    /// has no counters, no result and no owner. `created_at` and `deadline_at` come from the task row `create_task` returned.
    pub fn fresh(new: &NewRun, id: Uuid, created_at: DateTime<Utc>, deadline_at: DateTime<Utc>) -> ApiRun {
        ApiRun {
            row: RunRow {
                id,
                profile: new.profile.clone(),
                mode: new.mode.clone(),
                principal: new.principal,
                conversation_id: new.conversation_id,
                channel_instance_id: new.channel_instance_id.clone(),
                conversation_ref: new.conversation_ref.clone(),
                parent_turn_id: new.parent_turn_id.clone(),
                parent_tool_use_id: new.parent_tool_use_id.clone(),
                task_id: new.task_id,
                status: RunStatus::Pending.as_str().to_string(),
                profile_snapshot: new.profile_snapshot.clone(),
                effective_tools: new.effective_tools.clone(),
                model: new.model.clone(),
                task_text: new.task_text.clone(),
                iterations: 0,
                tool_calls: 0,
                model_calls: 0,
                input_tokens: 0,
                output_tokens: 0,
                result_preview: String::new(),
                created_at,
                started_at: None,
                ended_at: None,
                chain_depth: i32::try_from(new.chain_depth).unwrap_or(i32::MAX),
                attachments: serde_json::to_value(&new.attachments).unwrap_or(Value::Array(Vec::new())),
                started_by: new.started_by.as_str().to_string(),
                started_via: new.started_via.clone(),
                owner_instance: None,
                lease_until: None,
                resume_count: 0,
                compactions: 0,
                resumable: true,
                execution: 0,
                approvals: 0,
                approval_reachable: new.approval_reachable,
                run_depth: new.run_depth,
                parent_run_id: new.parent_run_id,
                api_key_id: new.api_key.as_ref().map(|k| k.0),
                api_key_name: new.api_key.as_ref().map(|k| k.1.clone()),
                subject_principal: None,
                bound_task_id: None,
                bound_task_capability: None,
                bound_task_external_id: None,
            },
            deadline_at: Some(deadline_at),
        }
    }

    /// [`ApiRun::fresh`] of a task-bound direct tool call: the binding's four columns as the insert wrote them.
    pub fn with_binding(mut self, bound: Option<&BoundTask>) -> ApiRun {
        if let Some(b) = bound {
            self.row.subject_principal = Some(b.subject);
            self.row.bound_task_id = Some(b.task);
            self.row.bound_task_capability = Some(b.capability.clone());
            self.row.bound_task_external_id = Some(b.external_id.clone());
        }
        self
    }
}

/// The principal's API run `id` (a run of another principal, of another channel, or none is `None`), with the task's deadline.
pub async fn get_api_run(pool: &PgPool, id: Uuid, principal: Uuid) -> anyhow::Result<Option<ApiRun>> {
    get_api_run_of(pool, id, principal, None).await
}

/// The profile of a direct tool call (docs/specs/2026-12-05-v2-tool-call-api.md section 4): such a call is an API run of this reserved
/// profile, which no operator profile may carry and no model run may name.
pub const TOOL_CALL_PROFILE: &str = "kubeclaw-tool-call";

/// [`get_api_run`] restricted to one kind: `Some(true)` only a direct tool call, `Some(false)` only a model run, `None` either.
pub async fn get_api_run_of(pool: &PgPool, id: Uuid, principal: Uuid, tool_call: Option<bool>) -> anyhow::Result<Option<ApiRun>> {
    let q = format!(
        "SELECT {}, t.deadline_at AS api_deadline_at FROM agent_run r LEFT JOIN task t ON t.id = r.task_id \
         WHERE r.id = $1 AND r.channel_instance_id = $2 AND r.principal = $3 AND ($4::boolean IS NULL OR (r.profile = $5) = $4)",
        prefixed("r")
    );
    let Some(row) = sqlx::query(&q).bind(id).bind(API_INSTANCE).bind(principal).bind(tool_call).bind(TOOL_CALL_PROFILE).fetch_optional(pool).await? else {
        return Ok(None);
    };
    let deadline_at: Option<DateTime<Utc>> = row.try_get("api_deadline_at")?;
    Ok(Some(ApiRun { row: <RunRow as sqlx::FromRow<sqlx::postgres::PgRow>>::from_row(&row)?, deadline_at }))
}

/// One keyset page of the principal's API runs, newest first (as [`list_page`]); only `kubeclaw-api` rows of `principal`.
pub async fn list_api_runs(
    pool: &PgPool,
    principal: Uuid,
    status: Option<RunStatus>,
    profile: Option<&str>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<RunRow>> {
    list_api_runs_of(pool, principal, status, profile, after, limit, false).await
}

/// [`list_api_runs`] of one kind: `tool_call` true lists only direct tool calls, false only model runs.
pub async fn list_api_runs_of(
    pool: &PgPool,
    principal: Uuid,
    status: Option<RunStatus>,
    profile: Option<&str>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
    tool_call: bool,
) -> anyhow::Result<Vec<RunRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM agent_run \
         WHERE channel_instance_id = $1 AND principal = $2 \
           AND ($3::text IS NULL OR status = $3) \
           AND ($4::text IS NULL OR profile = $4) \
           AND ($5::timestamptz IS NULL OR (created_at, id) < ($5, $6)) \
           AND (profile = $8) = $9 \
         ORDER BY created_at DESC, id DESC LIMIT $7"
    ))
    .bind(API_INSTANCE)
    .bind(principal)
    .bind(status.map(RunStatus::as_str))
    .bind(profile)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .bind(TOOL_CALL_PROFILE)
    .bind(tool_call)
    .fetch_all(pool)
    .await?)
}

/// The task deadlines of the principal's API runs `ids` (one query for a list page); a run with no task has no entry.
pub async fn api_deadlines(pool: &PgPool, principal: Uuid, ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, DateTime<Utc>)>> {
    Ok(sqlx::query_as(
        "SELECT r.id, t.deadline_at FROM agent_run r JOIN task t ON t.id = r.task_id \
         WHERE r.id = ANY($1) AND r.channel_instance_id = $2 AND r.principal = $3",
    )
    .bind(ids)
    .bind(API_INSTANCE)
    .bind(principal)
    .fetch_all(pool)
    .await?)
}

/// One keyset page of API runs of BOTH kinds (model runs and direct tool calls) of a SET of principals, newest first, only on the
/// `kubeclaw-api` channel instance: what each principal sees across `/v1/agent-runs` and `/v1/tool-calls`. An empty set matches nothing.
pub async fn list_api_runs_for(
    pool: &PgPool,
    principals: &[Uuid],
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<RunRow>> {
    let (after_ts, after_id) = after.unzip();
    Ok(sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM agent_run \
         WHERE channel_instance_id = $1 AND principal = ANY($2) \
           AND ($3::timestamptz IS NULL OR (created_at, id) < ($3, $4)) \
         ORDER BY created_at DESC, id DESC LIMIT $5"
    ))
    .bind(API_INSTANCE)
    .bind(principals)
    .bind(after_ts)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?)
}

/// API run `id` (either kind, `kubeclaw-api` only) when its owner is one of `principals`; `None` otherwise, whatever the reason.
pub async fn get_api_run_for(pool: &PgPool, id: Uuid, principals: &[Uuid]) -> anyhow::Result<Option<ApiRun>> {
    let q = format!(
        "SELECT {}, t.deadline_at AS api_deadline_at FROM agent_run r LEFT JOIN task t ON t.id = r.task_id \
         WHERE r.id = $1 AND r.channel_instance_id = $2 AND r.principal = ANY($3)",
        prefixed("r")
    );
    let Some(row) = sqlx::query(&q).bind(id).bind(API_INSTANCE).bind(principals).fetch_optional(pool).await? else {
        return Ok(None);
    };
    let deadline_at: Option<DateTime<Utc>> = row.try_get("api_deadline_at")?;
    Ok(Some(ApiRun { row: <RunRow as sqlx::FromRow<sqlx::postgres::PgRow>>::from_row(&row)?, deadline_at }))
}

/// [`api_deadlines`] for runs of a SET of principals.
pub async fn api_deadlines_for(pool: &PgPool, principals: &[Uuid], ids: &[Uuid]) -> anyhow::Result<Vec<(Uuid, DateTime<Utc>)>> {
    Ok(sqlx::query_as(
        "SELECT r.id, t.deadline_at FROM agent_run r JOIN task t ON t.id = r.task_id \
         WHERE r.id = ANY($1) AND r.channel_instance_id = $2 AND r.principal = ANY($3)",
    )
    .bind(ids)
    .bind(API_INSTANCE)
    .bind(principals)
    .fetch_all(pool)
    .await?)
}

/// What a capability-started run id is for one principal and parent task ([`capability_run_state`]).
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // the spec's shape; a short-lived value
pub enum ChildRunState {
    /// Nothing has the id: a start may use it.
    Free,
    /// The principal's own run, a child of the asking parent task.
    Existing(RunRow),
    /// The id is taken (its task exists, or the run belongs to another parent or user) but it is not this caller's run: the id may not be reused.
    Burned,
}

/// The state of run `id` for `principal` under `parent_task`: their `agent_run` whose task is a child of `parent_task` is `Existing`;
/// else a task with `source = 'agent'` and `external_key = agent:<id>` means `Burned`; else `Free`.
pub async fn capability_run_state(pool: &PgPool, id: Uuid, principal: Uuid, parent_task: Uuid) -> anyhow::Result<ChildRunState> {
    let q = format!(
        "SELECT {} FROM agent_run r JOIN task c ON c.id = r.task_id \
         WHERE r.id = $1 AND r.principal = $2 AND c.parent_task_id = $3",
        prefixed("r")
    );
    if let Some(row) = sqlx::query_as::<_, RunRow>(&q).bind(id).bind(principal).bind(parent_task).fetch_optional(pool).await? {
        return Ok(ChildRunState::Existing(row));
    }
    let burned: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM task WHERE source = 'agent' AND external_key = $1)")
        .bind(crate::task::external_key(&crate::task::agent_external_id(id)))
        .fetch_one(pool)
        .await?;
    Ok(if burned { ChildRunState::Burned } else { ChildRunState::Free })
}

/// A capability-started run with what its view needs from the child task and the parent task.
#[derive(Debug, Clone)]
pub struct ChildRun {
    pub run: ApiRun,
    /// The parent task's id.
    pub parent_id: Uuid,
    /// The parent task's `external_id`.
    pub parent_external_id: String,
    /// True once retention nulled the child task's stored result.
    pub result_pruned: bool,
    /// The approval a `waiting` run is parked on: the id only, never the call. `None` unless the run is `waiting` (a self-refused park
    /// leaves the run `pending`, so a refused request's id is never shown).
    pub pending_approval_id: Option<Uuid>,
    /// The child task's progress note and when it was written (docs/specs/2026-12-24-v2-long-running-tools.md LT19).
    pub progress_note: Option<String>,
    pub progress_at: Option<DateTime<Utc>>,
    /// The child task's target scope as `(root task id, stored scope)`; `None` for an unscoped task. The stored JSON is not canonical
    /// (jsonb reorders members): re-derive it through the broker's `TargetScope::parse` before showing or hashing it.
    pub target_scope: Option<(Uuid, serde_json::Value)>,
}

const CHILD_RUN_SELECT: &str = "c.deadline_at AS child_deadline_at, p.id AS parent_id, p.external_id AS parent_external_id, \
     c.result_pruned_at IS NOT NULL AS result_pruned, c.progress_note, c.progress_at, c.target_scope, c.target_scope_root, \
     CASE WHEN r.status = 'waiting' THEN r.parked_call->>'approval_id' END AS pending_approval_id";

fn child_run_from(row: &sqlx::postgres::PgRow) -> anyhow::Result<ChildRun> {
    Ok(ChildRun {
        run: ApiRun { row: <RunRow as sqlx::FromRow<sqlx::postgres::PgRow>>::from_row(row)?, deadline_at: row.try_get("child_deadline_at")? },
        parent_id: row.try_get("parent_id")?,
        parent_external_id: row.try_get("parent_external_id")?,
        result_pruned: row.try_get("result_pruned")?,
        pending_approval_id: row.try_get::<Option<String>, _>("pending_approval_id")?.and_then(|s| Uuid::parse_str(&s).ok()),
        progress_note: row.try_get("progress_note")?,
        progress_at: row.try_get("progress_at")?,
        target_scope: scope_pair(row.try_get("target_scope_root")?, row.try_get("target_scope")?)?,
    })
}

/// The two scope columns as one pair; the table CHECK keeps them both set or both null, so a half-set row is an error, never a guess.
fn scope_pair(root: Option<Uuid>, scope: Option<serde_json::Value>) -> anyhow::Result<Option<(Uuid, serde_json::Value)>> {
    match (root, scope) {
        (Some(root), Some(scope)) => Ok(Some((root, scope))),
        (None, None) => Ok(None),
        _ => anyhow::bail!("task target_scope and target_scope_root are not both set"),
    }
}

/// Run `id` when its task is a child of `parent_task` AND the run belongs to `principal`; else `None` (one query joining the run, its
/// task and the parent task).
pub async fn child_run_owned(pool: &PgPool, id: Uuid, parent_task: Uuid, principal: Uuid) -> anyhow::Result<Option<ChildRun>> {
    let q = format!(
        "SELECT {}, {CHILD_RUN_SELECT} FROM agent_run r JOIN task c ON c.id = r.task_id JOIN task p ON p.id = c.parent_task_id \
         WHERE r.id = $1 AND p.id = $2 AND r.principal = $3",
        prefixed("r")
    );
    let row = sqlx::query(&q).bind(id).bind(parent_task).bind(principal).fetch_optional(pool).await?;
    row.as_ref().map(child_run_from).transpose()
}

/// The principal's runs under `parent_task`, newest first (`created_at DESC, id DESC`), keyset-paged by `after`, optionally by status.
pub async fn list_child_runs(
    pool: &PgPool,
    parent_task: Uuid,
    principal: Uuid,
    status: Option<RunStatus>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<ChildRun>> {
    let (after_ts, after_id) = after.unzip();
    let q = format!(
        "SELECT {}, {CHILD_RUN_SELECT} FROM agent_run r JOIN task c ON c.id = r.task_id JOIN task p ON p.id = c.parent_task_id \
         WHERE p.id = $1 AND r.principal = $2 AND ($3::text IS NULL OR r.status = $3) \
           AND ($4::timestamptz IS NULL OR (r.created_at, r.id) < ($4, $5)) \
         ORDER BY r.created_at DESC, r.id DESC LIMIT $6",
        prefixed("r")
    );
    let rows = sqlx::query(&q)
        .bind(parent_task)
        .bind(principal)
        .bind(status.map(RunStatus::as_str))
        .bind(after_ts)
        .bind(after_id)
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.iter().map(child_run_from).collect()
}

/// One run's task deadline and, for a capability-started run, its parent task.
#[derive(Debug, Clone)]
pub struct RunTaskLink {
    pub run_id: Uuid,
    pub deadline_at: DateTime<Utc>,
    /// `(parent task id, parent external_id)`; `None` for a run that is not a child.
    pub parent: Option<(Uuid, String)>,
}

/// `(run id, child deadline, parent id, parent external_id)`.
type LinkRow = (Uuid, DateTime<Utc>, Option<Uuid>, Option<String>);

/// [`RunTaskLink`]s of runs `ids` on any channel (a run without a task has none).
pub async fn task_links_of(pool: &PgPool, ids: &[Uuid]) -> anyhow::Result<Vec<RunTaskLink>> {
    let rows: Vec<LinkRow> = sqlx::query_as(
        "SELECT r.id, c.deadline_at, p.id, p.external_id FROM agent_run r JOIN task c ON c.id = r.task_id \
         LEFT JOIN task p ON p.id = c.parent_task_id WHERE r.id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(run_id, deadline_at, pid, pext)| RunTaskLink { run_id, deadline_at, parent: pid.zip(pext) })
        .collect())
}

/// `(run id, progress note, progress time)` of runs `ids`, from each run's task (a run without a task has no row).
pub async fn progress_of_runs(
    pool: &PgPool,
    ids: &[Uuid],
) -> anyhow::Result<Vec<(Uuid, Option<String>, Option<DateTime<Utc>>)>> {
    let rows = sqlx::query_as(
        "SELECT r.id, t.progress_note, t.progress_at FROM agent_run r JOIN task t ON t.id = r.task_id WHERE r.id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// The API runs that are not finished (`pending`, `running`, `waiting`) and count against `principal`'s API cap: its own unbound runs
/// and every direct tool call bound to one of its tasks (docs/specs/2027-01-01-v2-task-bound-tool-calls.md). A call the principal
/// started bound to another user's task counts for that user (its subject), not for the principal.
pub async fn count_active_api_runs(pool: &PgPool, principal: Uuid) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar(
        "SELECT count(*) FROM agent_run WHERE channel_instance_id = $1 \
           AND ((principal = $2 AND subject_principal IS NULL) OR subject_principal = $2) \
           AND status IN ('pending', 'running', 'waiting')",
    )
    .bind(API_INSTANCE)
    .bind(principal)
    .fetch_one(pool)
    .await?)
}

/// The running own tasks of the direct tool calls bound to `subject`'s tasks (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): the
/// subject's erase cancels them like the subject's own running tasks.
pub async fn running_bound_task_ids_of_subject(pool: &PgPool, subject: Uuid) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT r.task_id FROM agent_run r JOIN task t ON t.id = r.task_id \
         WHERE r.subject_principal = $1 AND t.status = 'running' ORDER BY r.task_id",
    )
    .bind(subject)
    .fetch_all(pool)
    .await?)
}

/// Which start a lock serializes: the external agent-run API's or a capability's. One user's starts of different kinds do not wait on
/// each other (different advisory keys, different in-process mutexes).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum StartLockKind {
    Api,
    Capability,
}

impl StartLockKind {
    /// The fixed advisory-lock namespace of the kind ("agent-run-api-start" is the pre-existing API key text).
    fn namespace(self) -> &'static str {
        match self {
            StartLockKind::Api => "agent-run-api-start",
            StartLockKind::Capability => "agent-run-start",
        }
    }
}

/// The advisory-lock key text of one principal's starts of `kind` (hashed by the server with `hashtextextended`, as every advisory key here).
fn start_lock_key(kind: StartLockKind, principal: Uuid) -> String {
    format!("{}:{principal}", kind.namespace())
}

/// A session advisory lock on one principal's API starts, held on a dedicated pooled connection (a transaction lock cannot span the
/// separate statements of a start). Release it with [`ApiStartLock::unlock`]; dropped without that, the connection is detached from
/// the pool and closed, which makes the server release the lock (a lock must never go back into the pool with its connection). It also
/// holds the principal's in-process turn (so a same-user start waits before it takes anything scarce) and one permit of the
/// process-wide gate that caps how many starts pin a connection at once.
pub struct ApiStartLock {
    conn: Option<sqlx::pool::PoolConnection<sqlx::Postgres>>,
    key: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
    _turn: PrincipalTurn,
}

/// The number of concurrent start-lock holders for a pool of `max_connections`: a quarter of it (at least 1), so the holders, which each
/// pin a connection and need more for their own work, leave most of the pool to everything else.
pub fn api_start_gate_permits(max_connections: u32) -> usize {
    usize::try_from((max_connections / 4).max(1)).unwrap_or(1)
}

type PrincipalMutexes = std::sync::Mutex<std::collections::HashMap<(StartLockKind, Uuid), std::sync::Weak<tokio::sync::Mutex<()>>>>;

/// The process-wide start gate: a semaphore of [`api_start_gate_permits`] permits plus one in-process async mutex per principal. The
/// mutex is taken BEFORE the permit, so a waiter of a user who already has a start in flight holds nothing scarce and cannot starve other
/// users of permits. The map holds weak references and an entry is removed when the last holder or waiter of its principal is gone.
#[derive(Clone)]
pub struct ApiStartGate {
    permits: std::sync::Arc<tokio::sync::Semaphore>,
    principals: std::sync::Arc<PrincipalMutexes>,
}

impl ApiStartGate {
    pub fn new(permits: usize) -> Self {
        ApiStartGate { permits: std::sync::Arc::new(tokio::sync::Semaphore::new(permits)), principals: Default::default() }
    }

    /// The number of map entries, dead ones included (tests assert it returns to zero once no start holds or waits).
    pub fn map_len(&self) -> usize {
        self.principals.lock().map(|m| m.len()).unwrap_or(0)
    }

    fn mutex_of(&self, key: (StartLockKind, Uuid)) -> std::sync::Arc<tokio::sync::Mutex<()>> {
        let mut map = self.principals.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(live) = map.get(&key).and_then(std::sync::Weak::upgrade) {
            return live;
        }
        let fresh = std::sync::Arc::new(tokio::sync::Mutex::new(()));
        map.insert(key, std::sync::Arc::downgrade(&fresh));
        fresh
    }
}

/// One principal's turn at the in-process mutex (held or being waited for). Dropping it releases the mutex and removes the principal's
/// map entry when no other holder or waiter is left.
struct PrincipalTurn {
    gate: ApiStartGate,
    key: (StartLockKind, Uuid),
    mutex: Option<std::sync::Arc<tokio::sync::Mutex<()>>>,
    guard: Option<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for PrincipalTurn {
    fn drop(&mut self) {
        drop(self.guard.take());
        drop(self.mutex.take());
        let mut map = self.gate.principals.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(&self.key).is_some_and(|w| w.strong_count() == 0) {
            map.remove(&self.key);
        }
    }
}

/// Why [`lock_start`] gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartLockTimeout {
    /// Another start of the SAME principal still held its turn or its advisory lock when the budget ran out (409 `request_in_progress`).
    SamePrincipal,
    /// The principal had its turn but no gate permit (or no pool connection) came free in time: other users' starts hold them (503 `start_busy`).
    Busy,
}

/// Takes the principal's API start lock within `wait` in total, in this order: (1) the principal's in-process mutex, so a same-user
/// waiter never holds a gate permit; (2) a permit of the gate (bounding the connections holders pin); (3) a pool connection and
/// `pg_try_advisory_lock`, polled until the deadline (the lock is also what excludes another process). The permit, the mutex and the
/// connection acquisition are bounded by what is left of `wait`; the try-lock query itself is a non-blocking statement and is not.
/// The `Err` side says which kind of wait ran out. A waiter returns its connection to the pool between polls.
pub async fn lock_api_start(
    pool: &PgPool,
    gate: &ApiStartGate,
    principal: Uuid,
    wait: Duration,
) -> anyhow::Result<Result<ApiStartLock, StartLockTimeout>> {
    lock_start(pool, gate, StartLockKind::Api, principal, wait).await
}

/// [`lock_api_start`] for a start of `kind`: the in-process mutex and the advisory key are per (kind, principal); the permit gate is shared.
pub async fn lock_start(
    pool: &PgPool,
    gate: &ApiStartGate,
    kind: StartLockKind,
    principal: Uuid,
    wait: Duration,
) -> anyhow::Result<Result<ApiStartLock, StartLockTimeout>> {
    let key = start_lock_key(kind, principal);
    let deadline = tokio::time::Instant::now() + wait;
    let mut turn = PrincipalTurn { gate: gate.clone(), key: (kind, principal), mutex: Some(gate.mutex_of((kind, principal))), guard: None };
    let waiting_on = turn.mutex.clone().unwrap_or_default();
    let Ok(guard) = tokio::time::timeout_at(deadline, waiting_on.lock_owned()).await else {
        return Ok(Err(StartLockTimeout::SamePrincipal));
    };
    turn.guard = Some(guard);
    let Ok(Ok(permit)) = tokio::time::timeout_at(deadline, gate.permits.clone().acquire_owned()).await else {
        return Ok(Err(StartLockTimeout::Busy));
    };
    // Once the try-lock has answered "held", running out of time is the same principal's doing (another start holds the lock).
    let mut contended = false;
    loop {
        let Ok(conn) = tokio::time::timeout_at(deadline, pool.acquire()).await else {
            return Ok(Err(if contended { StartLockTimeout::SamePrincipal } else { StartLockTimeout::Busy }));
        };
        let mut conn = conn?;
        let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock(hashtextextended($1, 0))").bind(&key).fetch_one(&mut *conn).await?;
        if got {
            return Ok(Ok(ApiStartLock { conn: Some(conn), key, _permit: permit, _turn: turn }));
        }
        drop(conn);
        contended = true;
        if tokio::time::Instant::now() >= deadline {
            return Ok(Err(StartLockTimeout::SamePrincipal));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

impl ApiStartLock {
    /// Releases the lock and returns the connection to the pool. A failed unlock closes the connection instead (which also releases it).
    pub async fn unlock(mut self) {
        let Some(mut conn) = self.conn.take() else { return };
        let released: Result<bool, sqlx::Error> =
            sqlx::query_scalar("SELECT pg_advisory_unlock(hashtextextended($1, 0))").bind(&self.key).fetch_one(&mut *conn).await;
        if !matches!(released, Ok(true)) {
            tracing::warn!(?released, "could not release the agent-run API start lock; the connection is closed");
            drop(conn.detach());
        }
    }
}

impl Drop for ApiStartLock {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            drop(conn.detach());
        }
    }
}

/// The outcome of [`park_run`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Park {
    /// The run is `waiting`, its batch rows and the pending request are written.
    Parked,
    /// A foreign owner, a stale execution or a run that is not `running` fenced the park; nothing was written.
    Fenced,
    /// The run's task is not `running` or its deadline has passed; nothing was written and the caller ends the run.
    TaskEnded,
    /// The run already holds `max_approvals` parks, checked in the fence UPDATE itself; nothing was written.
    CapReached,
    /// Another pending parked request of the same (instance, conversation) has the notice's code hash (A12); nothing was written. The
    /// caller generates a new code and parks again.
    CodeCollision,
    /// A capability-started run's park failed the authoritative check (spec 5.4): the run is `pending` with its `parked_call`, its
    /// request is stored already `refused`, no notice was written and the audit row is written. The caller does not announce it.
    Refused(ParkRefusal),
}

/// Why a capability run's park was refused; `as_str` is the stored resolution and the audit reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParkRefusal {
    RepeatDeclined,
    ApprovalBacklog,
}

impl ParkRefusal {
    pub fn as_str(self) -> &'static str {
        match self {
            ParkRefusal::RepeatDeclined => "repeat_declined",
            ParkRefusal::ApprovalBacklog => "approval_backlog",
        }
    }
}

/// Parks a background run on an approval, ONE transaction. Lock order task -> agent_run (as `complete_run`):
/// (1) the run's task row `FOR UPDATE`; not `running` or past `deadline_at` -> [`Park::TaskEnded`], nothing written. (2) The code
/// collision check ([`Park::CodeCollision`]), when a notice is passed. (3) For a capability run, the per-principal advisory lock and the
/// authoritative checks. (4) The owner-, execution- and status-conditional UPDATE is the fence: it writes the counters, sets `status`
/// (`waiting`, or `pending` for a refusal), clears owner and lease, stores `parked_call` and `approvals + 1`; no row -> [`Park::Fenced`].
/// (5) The batch rows go in at consecutive `seq` from `rows_from_seq`. (6) The request row is inserted with `agent_run_id = run` (the
/// same insert as the main gate's, `expires_at` clamped to the task deadline): pending and `parked`, or already `refused`. `approvals` is written only here, and only below `max_approvals` (the fence UPDATE carries the cap: 0 rows for a
/// run at the cap is [`Park::CapReached`]).
///
/// `notice` (docs/specs/2026-11-25-v2-parked-approval-notices.md A2, A4, A12) is written in the same transaction: the code hash and
/// `channel_approve` on the request and the `created` notice row. A hash that another pending parked request of the same conversation
/// already has returns [`Park::CodeCollision`] (nothing written).
///
/// A capability-started run (the row's `started_by`, never the caller's word) is checked before the fence UPDATE, in the lock order task
/// row, conversation lock (`code_collides`), per-principal advisory lock: [`capability_park_check`](crate::approval_request::capability_park_check)
/// against `sibling_match` and `limits`. A refusal parks the run as `pending` (as `decide_parked` leaves it), stores the request already
/// `refused`, writes the audit row in the same transaction and no notice: [`Park::Refused`].
///
/// Errors (rolled back) when `req.principal` is not the run's principal or `parked_call.approval_id` is not `req.id`: `decide_parked`
/// and the resume key on both.
#[allow(clippy::too_many_arguments)]
pub async fn park_run(
    pool: &PgPool,
    run: Uuid,
    owner: Uuid,
    execution: i32,
    rows_from_seq: i32,
    rows: &[(&str, &Value, Option<i32>)],
    counts: &RunCounts,
    mut req: crate::approval_request::NewParkedApproval,
    notice: Option<crate::approval_notice::ParkNotice>,
    parked_call: Value,
    max_approvals: i32,
    sibling_match: &(dyn Fn(&str, &Value) -> bool + Sync),
    limits: &crate::approval_request::CapabilityParkLimits,
) -> anyhow::Result<Park> {
    anyhow::ensure!(
        parked_call.get("approval_id").and_then(Value::as_str) == Some(req.id.to_string().as_str()),
        "parked_call.approval_id must be the request id"
    );
    let mut tx = pool.begin().await?;
    let task: Option<(String, DateTime<Utc>, bool)> = sqlx::query_as(
        "SELECT t.status, t.deadline_at, t.deadline_at > now() FROM task t JOIN agent_run a ON a.task_id = t.id \
         WHERE a.id = $1 FOR UPDATE OF t",
    )
    .bind(run)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((task_status, deadline, ahead)) = task else { return Ok(Park::TaskEnded) };
    if task_status != "running" || !ahead {
        return Ok(Park::TaskEnded);
    }
    // A12: the code must not collide with another pending parked request of this conversation (checked under a per-conversation advisory
    // lock, before anything is written, so a collision is a plain rollback).
    if let Some(n) = &notice {
        if crate::approval_notice::code_collides(&mut tx, &req.channel_instance, &req.conversation_ref, &n.code_hash).await? {
            return Ok(Park::CodeCollision);
        }
    }
    let verdict = match checked_verdict(&mut tx, run, &req, sibling_match, limits).await? {
        Some(v) => v,
        None => return Ok(Park::Fenced),
    };
    let new_status = if verdict.is_some() { "pending" } else { "waiting" };
    let principal: Option<Uuid> = sqlx::query_scalar(
        "UPDATE agent_run SET iterations = $4, tool_calls = $5, model_calls = $6, input_tokens = $7, output_tokens = $8, \
            status = $11, owner_instance = NULL, lease_until = NULL, parked_call = $9, approvals = approvals + 1 \
         WHERE id = $1 AND owner_instance = $2 AND execution = $3 AND status = 'running' AND approvals < $10 \
         RETURNING principal",
    )
    .bind(run)
    .bind(owner)
    .bind(execution)
    .bind(counts.iterations)
    .bind(counts.tool_calls)
    .bind(counts.model_calls)
    .bind(counts.input_tokens)
    .bind(counts.output_tokens)
    .bind(&parked_call)
    .bind(max_approvals)
    .bind(new_status)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(principal) = principal else {
        // No row: fenced, or at the cap. The cap is read apart (the fence UPDATE wrote nothing, so this tells which).
        let at_cap: Option<bool> = sqlx::query_scalar(
            "SELECT approvals >= $4 FROM agent_run WHERE id = $1 AND owner_instance = $2 AND execution = $3 AND status = 'running'",
        )
        .bind(run)
        .bind(owner)
        .bind(execution)
        .bind(max_approvals)
        .fetch_optional(&mut *tx)
        .await?;
        return Ok(if at_cap == Some(true) { Park::CapReached } else { Park::Fenced });
    };
    anyhow::ensure!(principal == req.principal, "the parked request's principal is not the run's principal");
    insert_rows(&mut tx, run, rows_from_seq, rows).await?;
    req.expires_at = req.expires_at.min(deadline);
    if let Some(why) = verdict {
        write_refused_park(&mut tx, run, &req, why).await?;
        tx.commit().await?;
        return Ok(Park::Refused(why));
    }
    crate::approval_request::insert_in(&mut tx, &req, Some(run), true, None).await?;
    if let Some(n) = &notice {
        crate::approval_notice::insert_created(&mut tx, req.id, n).await?;
    }
    tx.commit().await?;
    Ok(Park::Parked)
}

/// Step 3 of [`park_run`]: reads the run's `started_by` and, for a capability run, takes the per-principal advisory lock and runs the
/// authoritative check. `None`: the run row is gone (fenced). `Some(None)`: park normally. `Some(Some(why))`: refuse.
async fn checked_verdict(
    tx: &mut sqlx::PgConnection,
    run: Uuid,
    req: &crate::approval_request::NewParkedApproval,
    sibling_match: &(dyn Fn(&str, &Value) -> bool + Sync),
    limits: &crate::approval_request::CapabilityParkLimits,
) -> anyhow::Result<Option<Option<ParkRefusal>>> {
    use crate::approval_request::ParkCheck;
    let row: Option<(String, Uuid)> = sqlx::query_as("SELECT started_by, principal FROM agent_run WHERE id = $1").bind(run).fetch_optional(&mut *tx).await?;
    let Some((started_by, principal)) = row else { return Ok(None) };
    if started_by != StartedBy::Capability.as_str() {
        return Ok(Some(None));
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('approval_park:' || $1::text, 0))").bind(principal).execute(&mut *tx).await?;
    let check = crate::approval_request::capability_park_check(tx, run, principal, &req.tool, sibling_match, limits).await?;
    Ok(Some(match check {
        ParkCheck::Clear => None,
        ParkCheck::RepeatDeclined => Some(ParkRefusal::RepeatDeclined),
        ParkCheck::Backlog => Some(ParkRefusal::ApprovalBacklog),
    }))
}

/// Step 5 of [`park_run`] for a refusal: the already terminal request and its audit row, in the park transaction.
async fn write_refused_park(tx: &mut sqlx::PgConnection, run: Uuid, req: &crate::approval_request::NewParkedApproval, why: ParkRefusal) -> anyhow::Result<()> {
    crate::approval_request::insert_refused_in(tx, req, run, why.as_str()).await?;
    crate::audit::insert_approval_audit_in(
        &mut *tx,
        req.principal,
        &req.tool,
        why.as_str(),
        Some(&req.turn_id),
        &format!("channel:{}", req.channel_instance),
        req.rationale.as_deref(),
        Some(run),
    )
    .await
}

/// The consume write before dispatching an approved parked call. Owner-, execution- and status-conditional, and only when
/// `parked_call->>'approval_id'` is `approval_id`. Returns whether it cleared: `false` means the call was already consumed (or the
/// run is fenced), and the caller must not dispatch it.
pub async fn consume_parked_call(conn: &mut PgConnection, run: Uuid, owner: Uuid, execution: i32, approval_id: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE agent_run SET parked_call = NULL \
         WHERE id = $1 AND owner_instance = $2 AND execution = $3 AND status = 'running' AND parked_call->>'approval_id' = $4",
    )
    .bind(run)
    .bind(owner)
    .bind(execution)
    .bind(approval_id.to_string())
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1)
}

/// The id of the approval a `waiting` run is parked on (`parked_call->>'approval_id'`), nothing else of the call: the admin run view shows it
/// and never the call's contents (tool arguments).
pub async fn pending_approval_id(pool: &PgPool, run: Uuid) -> anyhow::Result<Option<Uuid>> {
    let id: Option<String> = sqlx::query_scalar("SELECT parked_call->>'approval_id' FROM agent_run WHERE id = $1 AND status = 'waiting'")
        .bind(run)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(id.and_then(|s| Uuid::parse_str(&s).ok()))
}

/// The run's stored `parked_call`, if any: what a resume of an approved or refused parked call acts on.
pub async fn parked_call_of(pool: &PgPool, run: Uuid) -> anyhow::Result<Option<Value>> {
    Ok(sqlx::query_scalar("SELECT parked_call FROM agent_run WHERE id = $1").bind(run).fetch_optional(pool).await?.flatten())
}

#[cfg(test)]
mod terminal_tests {
    use super::*;

    #[test]
    fn terminal_statuses_are_exactly_the_terminal_run_statuses() {
        let all = ["pending", "running", "waiting", "completed", "max_iterations", "context_exhausted", "timed_out", "cancelled", "failed"];
        for s in all {
            let terminal = RunStatus::parse(s).unwrap().is_terminal();
            assert_eq!(TERMINAL_STATUSES.contains(&s), terminal, "{s}");
        }
        assert_eq!(TERMINAL_STATUSES.len(), all.iter().filter(|s| RunStatus::parse(s).unwrap().is_terminal()).count());
    }
}

#[cfg(test)]
mod all_lists_runstatus {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `RunStatus::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: RunStatus) -> usize {
        match v {
            RunStatus::Pending => 0,
            RunStatus::Running => 1,
            RunStatus::Waiting => 2,
            RunStatus::Completed => 3,
            RunStatus::MaxIterations => 4,
            RunStatus::ContextExhausted => 5,
            RunStatus::TimedOut => 6,
            RunStatus::Cancelled => 7,
            RunStatus::Failed => 8,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = RunStatus::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..9).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_startedby {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `StartedBy::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: StartedBy) -> usize {
        match v {
            StartedBy::Model => 0,
            StartedBy::Capability => 1,
            StartedBy::Api => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = StartedBy::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}
