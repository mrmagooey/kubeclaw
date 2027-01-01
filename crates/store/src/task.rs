//! `task` table access (docs/specs/2026-10-06-v2-background-tasks.md §4-§5). Every transition of the
//! two state machines is ONE conditional statement (or a `FOR UPDATE` read followed by one), so no
//! interleaving can complete a cancelled task, deliver twice or revive a terminal row. Rows are never
//! deleted here: a terminal `(capability, external_id)` pair must stay unique forever.

use crate::conversation::ConversationId;
use crate::text::{contains_nul, scrub_nul, scrub_nul_str};
use crate::PrincipalId;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

pub const MAX_EXTERNAL_ID_LEN: usize = 128;
pub const MAX_DESCRIPTION_CHARS: usize = 200;
pub const MAX_DEADLINE_SECONDS: u64 = 604_800;
/// The default per-principal running-task limit.
pub const MAX_RUNNING_TASKS_PER_PRINCIPAL: i64 = 20;
pub const DELIVERY_BACKOFF_BASE_SECS: i64 = 5;
pub const DELIVERY_BACKOFF_MAX_SECS: i64 = 1800;
/// Characters of the text blocks kept as `result_preview`.
pub const PREVIEW_CHARS: usize = 500;
/// A capability cancel notice is retried for this many hours after the task ended, then closed (expired).
pub const CAP_NOTIFY_WINDOW_HOURS: i64 = 24;
/// The longest pause between two attempts to tell a capability that a task ended.
pub const CAP_NOTIFY_MAX_DELAY_SECS: i64 = 600;

/// Seconds to wait after a failed notification, given the failures BEFORE this one: 5, 10, 20, ... capped at
/// `CAP_NOTIFY_MAX_DELAY_SECS`. Total for every `i32`.
pub fn cap_notify_delay_secs(attempts_before: i32) -> i64 {
    (5i64 << attempts_before.clamp(0, 30)).min(CAP_NOTIFY_MAX_DELAY_SECS)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(pub uuid::Uuid);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl TaskStatus {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Running, Self::Completed, Self::Failed, Self::Cancelled, Self::TimedOut];

    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Running => "running",
            TaskStatus::Completed => "completed",
            TaskStatus::Failed => "failed",
            TaskStatus::Cancelled => "cancelled",
            TaskStatus::TimedOut => "timed_out",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => TaskStatus::Running,
            "completed" => TaskStatus::Completed,
            "failed" => TaskStatus::Failed,
            "cancelled" => TaskStatus::Cancelled,
            "timed_out" => TaskStatus::TimedOut,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    None,
    Pending,
    Delivered,
    Undeliverable,
    Refused,
}

impl DeliveryStatus {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::None, Self::Pending, Self::Delivered, Self::Undeliverable, Self::Refused];

    pub fn as_str(self) -> &'static str {
        match self {
            DeliveryStatus::None => "none",
            DeliveryStatus::Pending => "pending",
            DeliveryStatus::Delivered => "delivered",
            DeliveryStatus::Undeliverable => "undeliverable",
            DeliveryStatus::Refused => "refused",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "none" => DeliveryStatus::None,
            "pending" => DeliveryStatus::Pending,
            "delivered" => DeliveryStatus::Delivered,
            "undeliverable" => DeliveryStatus::Undeliverable,
            "refused" => DeliveryStatus::Refused,
            _ => return None,
        })
    }
}

/// A `create_task` input the table CHECKs would refuse, caught first so callers can map it to a typed
/// refusal (downcast the `anyhow::Error`) instead of an opaque constraint violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskInputError {
    /// Not 1..=200 characters, or contains a control character.
    InvalidDescription,
}

impl std::fmt::Display for TaskInputError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TaskInputError::InvalidDescription => f.write_str(
                "task description must be 1..=200 characters without control characters",
            ),
        }
    }
}

impl std::error::Error for TaskInputError {}

/// A character a task description may not contain: a Unicode `Cc` control character (`char::is_control`) or a
/// line/paragraph separator (U+2028/U+2029, `Zl`/`Zp`, which would break the `task <id> started: ...` line). The
/// table CHECK spells the same set with explicit ranges (never the locale-dependent `[[:cntrl:]]`).
pub fn is_forbidden_description_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// The ONE description rule (the table CHECK is the same: `char_length BETWEEN 1 AND 200` and no
/// `is_forbidden_description_char`), checked after NUL scrubbing (a NUL becomes U+FFFD, which is allowed).
pub fn valid_description(s: &str) -> bool {
    let n = s.chars().count();
    (1..=MAX_DESCRIPTION_CHARS).contains(&n) && !s.chars().any(is_forbidden_description_char)
}

/// The ONE `external_id` rule (spec §3.2): 1..=128 ASCII bytes of `[A-Za-z0-9._:-]`, first byte
/// alphanumeric (so `.` and `..` can never be a URL path segment). The table CHECK is the same regex.
pub fn valid_external_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_EXTERNAL_ID_LEN
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b':' | b'-'))
}

/// The case-folded key of an `external_id`: Rust ASCII lowercasing (the charset is ASCII, so this is exact and
/// independent of any database locale: SQL `lower()` is `LC_CTYPE` dependent). The table stores it in
/// `external_key`; every lookup and the unique index use it, never `lower()`.
pub fn external_key(external_id: &str) -> String {
    external_id.to_ascii_lowercase()
}

/// A job row's `external_id` is always `job:<task uuid>`; a capability-reported id may never start with it (D4).
pub const JOB_KEY_PREFIX: &str = "job:";

pub fn job_external_id(id: uuid::Uuid) -> String {
    format!("{JOB_KEY_PREFIX}{id}")
}

/// A background subagent run's task row is `source = 'agent'` with `external_id = agent:<run uuid>` (spec Q22); a capability-reported id
/// may never start with it (the migration CHECK, and `parse_task_meta`).
pub const AGENT_KEY_PREFIX: &str = "agent:";

pub fn agent_external_id(id: uuid::Uuid) -> String {
    format!("{AGENT_KEY_PREFIX}{id}")
}

/// The audit `via` of a task row: the TOOL for a job row, `agent:<profile>` for a subagent run, the CAPABILITY otherwise. The only
/// Rust site that builds it; the SQL sites (`timeout_overdue`, `cancel_disabled_principal_jobs`, the conversation-delete trigger of
/// 0072) use the same `CASE`.
pub fn via_label(source: &str, name: &str) -> String {
    match source {
        "job" => format!("tool:{name}"),
        "agent" => format!("agent:{name}"),
        _ => format!("capability:{name}"),
    }
}

/// Seconds to wait after `attempts_before` failed delivery attempts: 5 s doubling, capped at 1800 s.
pub fn delivery_backoff_secs(attempts_before: i32) -> i64 {
    let shift = attempts_before.clamp(0, 20) as u32;
    (DELIVERY_BACKOFF_BASE_SECS << shift).min(DELIVERY_BACKOFF_MAX_SECS)
}

/// The first `PREVIEW_CHARS` characters of the text blocks of an MCP `content` array, joined with
/// "\n" (an image or a non-array yields nothing). Characters, never bytes.
pub fn preview_of(content: &serde_json::Value) -> String {
    let joined = content
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    joined.chars().take(PREVIEW_CHARS).collect()
}

/// The outcome of the store-time tool output filter (docs/specs/2026-11-29-v2-tool-output-rules.md 6.1): what happened to the
/// stored result of a task. A row stored before the filter existed, or by a pass that found nothing, is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResultFiltered {
    #[default]
    None,
    Redacted,
    Withheld,
}

impl ResultFiltered {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::None, Self::Redacted, Self::Withheld];

    pub fn as_str(self) -> &'static str {
        match self {
            ResultFiltered::None => "none",
            ResultFiltered::Redacted => "redacted",
            ResultFiltered::Withheld => "withheld",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "none" => Some(ResultFiltered::None),
            "redacted" => Some(ResultFiltered::Redacted),
            "withheld" => Some(ResultFiltered::Withheld),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TaskRow {
    pub id: TaskId,
    pub source: String,
    pub capability: String,
    pub external_id: String,
    pub principal: PrincipalId,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub conversation_id: Option<uuid::Uuid>,
    pub origin_turn_id: String,
    pub description: String,
    pub status: TaskStatus,
    pub delivery: DeliveryStatus,
    pub delivery_attempts: i32,
    pub delivery_reason: Option<String>,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub deadline_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub delivered_at: Option<DateTime<Utc>>,
    pub cancelled_by: Option<String>,
    pub cancel_reason: Option<String>,
    pub result_is_error: Option<bool>,
    pub result_preview: Option<String>,
    pub result_content: Option<serde_json::Value>,
    /// What the store-time output filter did to `result_content` / `result_preview`.
    pub result_filtered: ResultFiltered,
    pub nested_calls: i32,
    /// "Closed": the capability was told, the notice expired, or it was skipped. NULL while a notice is owed.
    pub cap_notified_at: Option<DateTime<Utc>>,
    pub cap_notify_attempts: i32,
    /// When the next notification attempt is due; NULL means now.
    pub cap_notify_next_at: Option<DateTime<Utc>>,
    pub notice_sent_at: Option<DateTime<Utc>>,
    /// The capability's last progress note (<= 200 characters, untrusted text) and when it was written; NULL until the first
    /// write, kept after the task ends, nulled (note only) by the erase paths. Always NULL for a `job` row.
    pub progress_note: Option<String>,
    pub progress_at: Option<DateTime<Utc>>,
    /// The reason a capability gave when it cancelled its own task (<= 200 characters, untrusted text, as stored); NULL for
    /// every other row. Nulled by the erase paths.
    pub cancel_note: Option<String>,
    /// Raw name of the capability tool whose call started the task (safe names only); NULL for jobs and for older rows.
    pub origin_tool: Option<String>,
    /// The task group this row belongs to (`kubeclaw/join_tasks`); `None` for an ungrouped row and after a detach. Kept on a
    /// delivered member so `list_tasks` still shows it.
    pub group_id: Option<uuid::Uuid>,
    /// When the retention pass cleared `result_content` of an undeliverable / refused task; NULL otherwise (the erase paths
    /// null the result without setting it).
    pub result_pruned_at: Option<DateTime<Utc>>,
    /// The capability task a background agent run was started under (`source = 'agent'` only); NULL for every other row.
    pub parent_task_id: Option<uuid::Uuid>,
    /// The tree ceilings (spec TQ): set on a capability task only; NULL means no ceiling on that measure.
    pub budget_tokens: Option<i64>,
    pub budget_cost_microusd: Option<i64>,
    /// Model spend counted on this row by the tree's usage recorder.
    pub spent_tokens: i64,
    pub spent_cost_microusd: i64,
    /// Filled by the admin list only (a join); `None` everywhere else.
    pub username: Option<String>,
}

#[derive(sqlx::FromRow)]
pub(crate) struct TaskRowRaw {
    id: uuid::Uuid,
    source: String,
    capability: String,
    external_id: String,
    principal: uuid::Uuid,
    channel_instance_id: String,
    conversation_ref: String,
    conversation_id: Option<uuid::Uuid>,
    origin_turn_id: String,
    description: String,
    status: String,
    delivery_status: String,
    delivery_attempts: i32,
    delivery_reason: Option<String>,
    next_attempt_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    deadline_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    delivered_at: Option<DateTime<Utc>>,
    cancelled_by: Option<String>,
    cancel_reason: Option<String>,
    result_is_error: Option<bool>,
    result_preview: Option<String>,
    result_content: Option<serde_json::Value>,
    result_filtered: String,
    nested_calls: i32,
    cap_notified_at: Option<DateTime<Utc>>,
    cap_notify_attempts: i32,
    cap_notify_next_at: Option<DateTime<Utc>>,
    notice_sent_at: Option<DateTime<Utc>>,
    progress_note: Option<String>,
    progress_at: Option<DateTime<Utc>>,
    cancel_note: Option<String>,
    origin_tool: Option<String>,
    group_id: Option<uuid::Uuid>,
    result_pruned_at: Option<DateTime<Utc>>,
    parent_task_id: Option<uuid::Uuid>,
    budget_tokens: Option<i64>,
    budget_cost_microusd: Option<i64>,
    spent_tokens: i64,
    spent_cost_microusd: i64,
    #[sqlx(default)]
    username: Option<String>,
}

impl TryFrom<TaskRowRaw> for TaskRow {
    type Error = anyhow::Error;
    fn try_from(r: TaskRowRaw) -> anyhow::Result<TaskRow> {
        Ok(TaskRow {
            id: TaskId(r.id),
            source: r.source,
            capability: r.capability,
            external_id: r.external_id,
            principal: PrincipalId(r.principal),
            channel_instance: r.channel_instance_id,
            conversation_ref: r.conversation_ref,
            conversation_id: r.conversation_id,
            origin_turn_id: r.origin_turn_id,
            description: r.description,
            status: TaskStatus::parse(&r.status)
                .ok_or_else(|| anyhow::anyhow!("unknown task.status {:?}", r.status))?,
            delivery: DeliveryStatus::parse(&r.delivery_status).ok_or_else(|| {
                anyhow::anyhow!("unknown task.delivery_status {:?}", r.delivery_status)
            })?,
            delivery_attempts: r.delivery_attempts,
            delivery_reason: r.delivery_reason,
            next_attempt_at: r.next_attempt_at,
            created_at: r.created_at,
            deadline_at: r.deadline_at,
            ended_at: r.ended_at,
            delivered_at: r.delivered_at,
            cancelled_by: r.cancelled_by,
            cancel_reason: r.cancel_reason,
            result_is_error: r.result_is_error,
            result_preview: r.result_preview,
            result_content: r.result_content,
            result_filtered: ResultFiltered::parse(&r.result_filtered)
                .ok_or_else(|| anyhow::anyhow!("unknown task.result_filtered {:?}", r.result_filtered))?,
            nested_calls: r.nested_calls,
            cap_notified_at: r.cap_notified_at,
            cap_notify_attempts: r.cap_notify_attempts,
            cap_notify_next_at: r.cap_notify_next_at,
            notice_sent_at: r.notice_sent_at,
            progress_note: r.progress_note,
            progress_at: r.progress_at,
            cancel_note: r.cancel_note,
            origin_tool: r.origin_tool,
            group_id: r.group_id,
            result_pruned_at: r.result_pruned_at,
            parent_task_id: r.parent_task_id,
            budget_tokens: r.budget_tokens,
            budget_cost_microusd: r.budget_cost_microusd,
            spent_tokens: r.spent_tokens,
            spent_cost_microusd: r.spent_cost_microusd,
            username: r.username,
        })
    }
}

const COLS: &str = "id, source, capability, external_id, principal, channel_instance_id, \
    conversation_ref, conversation_id, origin_turn_id, description, status, delivery_status, \
    delivery_attempts, delivery_reason, next_attempt_at, created_at, deadline_at, ended_at, \
    delivered_at, cancelled_by, cancel_reason, result_is_error, result_preview, result_content, \
    result_filtered, nested_calls, cap_notified_at, cap_notify_attempts, cap_notify_next_at, notice_sent_at, \
    progress_note, progress_at, cancel_note, origin_tool, group_id, result_pruned_at, parent_task_id, \
    budget_tokens, budget_cost_microusd, spent_tokens, spent_cost_microusd";

pub(crate) fn rows(raw: Vec<TaskRowRaw>) -> anyhow::Result<Vec<TaskRow>> {
    raw.into_iter().map(TaskRow::try_from).collect()
}

pub struct NewTask<'a> {
    /// `"capability"`, `"job"` or `"agent"`.
    pub source: &'a str,
    /// `Some` for jobs and agent runs: the supervisor-set registration (jobs) and the `external_id` (`agent:<id>`) need the id BEFORE the
    /// insert (SD1). `None` = DB default.
    pub id: Option<uuid::Uuid>,
    /// `Some(KUBECLAW_BACKGROUND_JOBS_MAX)` for jobs (D5), `Some(KUBECLAW_AGENT_MAX_BACKGROUND)` for agent runs; `None` for capability
    /// tasks. Each source is counted against its own cap.
    pub global_cap: Option<i64>,
    pub capability: &'a str,
    pub external_id: &'a str,
    pub principal: PrincipalId,
    pub channel_instance: &'a str,
    pub conversation_ref: &'a str,
    pub conversation_id: uuid::Uuid,
    pub origin_turn_id: &'a str,
    pub description: &'a str,
    pub deadline_seconds: u64,
    /// `Some(reason)`: the coordinator refuses the task. The row is inserted BORN CANCELLED
    /// (`cancelled_by = system:<reason>`) so the capability's id is burned and its completion is a final 409.
    pub refuse: Option<&'static str>,
    /// `Some(raw tool name)` for a capability task started by a model-visible tool call; stored only when
    /// `rbac::safe_tool_name` accepts it (else NULL). `None` for jobs.
    pub origin_tool: Option<&'a str>,
    /// The chain depth of the turn creating the task (docs/specs/2026-11-23-v2-subagent-hardening.md D1); 0 for inbound and scheduled turns.
    pub chain_depth: u32,
    /// `Some` for a background agent run started by a capability under its own running task (spec 5.2): the start is then atomic with
    /// the parent's state, deadline, child count and nested-call budget. `None` for everything else.
    pub parent: Option<ParentLink<'a>>,
    /// The task whose target scope and scope root this task copies (docs/specs/2026-12-24-v2-task-target-scope.md): the INSERT
    /// reads both columns of that row, so `None` or an unscoped or missing row leaves the task unscoped. Mandatory, no default: every
    /// constructor decides. `None` only for a start by an API key.
    pub scope_from: Option<uuid::Uuid>,
    /// The tree ceilings written in the INSERT (capability tasks only; `None` stores NULL, NULL). Mandatory, no default.
    pub budget: Option<crate::task_budget::TaskBudgetValues>,
    /// The per-principal running-task limit enforced under the principal lock ([`MAX_RUNNING_TASKS_PER_PRINCIPAL`] is the default).
    pub max_running_per_principal: i64,
}

/// The parent a child task is started under, and the limits the start enforces atomically (lock order in [`lock_parent`]).
pub struct ParentLink<'a> {
    pub id: TaskId,
    /// The capability the parent must belong to (token `via` minus `capability:`).
    pub capability: &'a str,
    /// `KUBECLAW_AGENT_MAX_PER_TASK`: running children allowed.
    pub max_children: i64,
    /// `GatewayConfig.max_nested_calls_per_task`: the parent's nested-call budget.
    pub max_nested_calls: i32,
    /// The parent must have at least this many seconds left (30).
    pub min_remaining_secs: i64,
    /// What the start does with the parent's target scope, decided under the parent row lock
    /// (docs/specs/2026-12-24-v2-task-target-scope.md).
    pub scope: ScopeStart<'a>,
}

/// The target scope decision of a parent-linked start. `Set` carries the canonical scope as JSON: the store never sees the broker's
/// types, and equality is `serde_json::Value` equality (jsonb reorders object members).
#[derive(Debug, Clone, Copy)]
pub enum ScopeStart<'a> {
    /// The body carried no scope: a scoped parent is inherited; an unscoped one stays unscoped unless `required` (a `scoped: true`
    /// entry), which refuses with [`CreateOutcome::TargetScopeRequired`].
    Inherit { required: bool },
    /// The body carried this canonical scope: set it on an unscoped parent that has no agent child row yet, accept it when equal to
    /// the parent's, refuse a different one.
    Set(&'a serde_json::Value),
}

/// The parent's remaining time suffices: exact, `left >= min`.
pub fn enough_time_left(left_secs: f64, min_secs: i64) -> bool {
    left_secs >= min_secs as f64
}

/// SQLSTATE 40P01 (deadlock), 40001 (serialization) or 55P03 (lock not available) anywhere in the chain: the caller answers 503
/// `database_busy`, never "allowed" and never a 500 for contention.
pub fn is_lock_failure(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<sqlx::Error>()
            .and_then(|e| e.as_database_error())
            .and_then(|d| d.code())
            .is_some_and(|c| matches!(c.as_ref(), "40P01" | "40001" | "55P03"))
    })
}

#[derive(Debug)]
pub enum CreateOutcome {
    Created(TaskRow),
    /// The id exists and belongs to the SAME `(principal, channel_instance, conversation_ref)`:
    /// an idempotent retry; nothing was written.
    Existing(TaskRow),
    /// The id exists for another conversation or principal: no task, nothing written.
    InUse,
    /// Inserted born-cancelled: `reason` is `new.refuse` or `task_limit` (the running cap).
    Refused {
        row: TaskRow,
        reason: &'static str,
    },
    /// source = 'job' or 'agent' only: the global cap is reached; NOTHING was written (the task_create token stays spent).
    CapacityReached,
    /// `parent` set: the parent is gone, ended, of another source, capability, conversation or past its deadline; nothing was written.
    /// Also a task-bound direct tool call whose bound task is not running (or whose subject is no longer an active human user).
    ParentNotRunning,
    /// `parent` set: fewer than `min_remaining_secs` left; nothing was written.
    ParentDeadlineTooClose,
    /// `parent` set: `max_children` children already running; nothing was written.
    TooManyChildren,
    /// `parent` set: the parent's nested-call budget is spent; nothing was written.
    TaskBudgetExceeded,
    /// `parent` set, or a task-bound direct tool call: the user's running cap is reached; nothing was written (a born-cancelled row
    /// would burn the key).
    TaskLimit,
    /// `parent` set: the entry needs a target scope and the parent has none; nothing was written or spent.
    TargetScopeRequired,
    /// `parent` set: the parent has a different target scope; nothing was written or spent.
    TargetScopeConflict,
    /// `parent` set: a scope was sent for an unscoped parent that already has an agent child row; nothing was written or spent.
    TargetScopeTooLate,
}

/// The only `origin_tool` an agent task may carry unfiltered (D11): a constant, not a model-influenced name.
pub const AGENT_ORIGIN_TOOL: &str = "kubeclaw/start_agent";

/// The `origin_tool` to store: the filter exists for model-influenced names, so the constant of an agent task bypasses it.
fn stored_origin_tool<'a>(new: &NewTask<'a>) -> Option<&'a str> {
    match new.origin_tool {
        Some(t) if new.source == "agent" && t == AGENT_ORIGIN_TOOL => Some(t),
        Some(t) if crate::rbac::safe_tool_name(t) => Some(t),
        _ => None,
    }
}

/// One transaction under the principal's advisory lock (so the running cap is exact under
/// concurrent turns): cap check, then `INSERT … ON CONFLICT DO NOTHING`, then — on a conflict — the
/// existing row decides `Existing` or `InUse`.
pub async fn create_task(pool: &PgPool, new: &NewTask<'_>) -> anyhow::Result<CreateOutcome> {
    create_task_for_turn(pool, new, None).await
}

/// [`create_task`] for a task created by a turn: with `Some(fence)` the transaction starts with [`fence`](crate::fence::fence), so a
/// turn another process took over creates no task row and fails `Fenced` (`is_fenced`). `None` is the old behaviour.
pub async fn create_task_for_turn(
    pool: &PgPool,
    new: &NewTask<'_>,
    fence: Option<&crate::fence::Fence>,
) -> anyhow::Result<CreateOutcome> {
    create_task_supervised(pool, new, fence, None).await
}

/// [`create_task_for_turn`] that also records `supervisor` (the coordinator instance whose process supervises a background Job) in
/// `task.supervisor_instance` at insert. `None` stores NULL (every other source, and tests).
pub async fn create_task_supervised(
    pool: &PgPool,
    new: &NewTask<'_>,
    fence: Option<&crate::fence::Fence>,
    supervisor: Option<Uuid>,
) -> anyhow::Result<CreateOutcome> {
    create_task_inner(pool, new, fence, supervisor, None, None).await
}

/// A parent-linked agent task started TOGETHER with its `pending` `agent_run` row (the capability background start): one transaction, so
/// a crash or a failed run insert leaves neither row (no task without a run holding a slot to its deadline) and a refusal writes
/// neither. No fence (class X: the start has no owning turn). The run row is inserted last, after every refusal point. Its insert takes
/// only the foreign-key key-share locks on the user and conversation rows the start already holds shared, so it adds no lock that
/// another path orders against.
pub async fn create_task_with_run(
    pool: &PgPool,
    new: &NewTask<'_>,
    run: &crate::agent_run::NewRun,
    owner: Uuid,
    lease: std::time::Duration,
) -> anyhow::Result<CreateOutcome> {
    anyhow::ensure!(
        new.source == "agent" && new.parent.is_some() && new.id.is_some() && new.id == run.id && run.task_id == new.id,
        "a task started with its run is a parent-linked agent task whose run has the task's id"
    );
    create_task_inner(pool, new, None, None, Some((run, owner, lease)), None).await
}

/// A task-bound direct tool call's own task started TOGETHER with its `pending` `agent_run` row, which carries the binding
/// (docs/specs/2027-01-01-v2-task-bound-tool-calls.md): one transaction. Under it the subject's user row and the bound task row are read
/// `FOR SHARE` (subject active and human, task a running capability task inside its deadline) before the per-principal lock; either
/// missing is [`CreateOutcome::ParentNotRunning`] with nothing written (the Idempotency-Key is not burned). The call's deadline is capped
/// at the bound task's, and the INSERT's `scope_from` subselect copies the bound task's target scope and root read after that lock.
pub async fn create_bound_task_with_run(
    pool: &PgPool,
    new: &NewTask<'_>,
    run: &crate::agent_run::NewRun,
    owner: Uuid,
    lease: std::time::Duration,
    bound: &crate::agent_run::BoundTask,
) -> anyhow::Result<CreateOutcome> {
    anyhow::ensure!(
        new.source == "agent"
            && new.parent.is_none()
            && new.refuse.is_none()
            && new.scope_from == Some(bound.task)
            && new.id.is_some()
            && new.id == run.id
            && run.task_id == new.id
            && run.started_by == crate::agent_run::StartedBy::Api,
        "a task-bound call is an unparented API agent task that copies the bound task's scope and whose run has the task's id"
    );
    create_task_inner(pool, new, None, None, Some((run, owner, lease)), Some(bound)).await
}

/// The bound step of [`create_bound_task_with_run`], in the place of the parent step of the fixed lock order: `Some(deadline)` of the
/// bound task, or `None` when the subject or the task no longer qualifies. `FOR SHARE` on the user row (stronger than a parent start's
/// `FOR KEY SHARE`, on purpose): a concurrent disable waits for this commit, so an erase, which needs the user disabled first, always
/// sees the call. `FOR SHARE` on the task row serializes against a concurrent target-scope Set (`FOR UPDATE` in `lock_parent`).
async fn lock_bound(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    bound: &crate::agent_run::BoundTask,
) -> anyhow::Result<Option<chrono::DateTime<chrono::Utc>>> {
    let subject = sqlx::query(
        r#"SELECT 1 FROM "user" WHERE id = $1 AND status = 'active' AND kind = 'human' AND id <> $2 FOR SHARE"#,
    )
    .bind(bound.subject)
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .fetch_optional(&mut **tx)
    .await?;
    if subject.is_none() {
        return Ok(None);
    }
    Ok(sqlx::query_scalar(
        "SELECT deadline_at FROM task WHERE id = $1 AND principal = $2 AND source = 'capability' AND status = 'running' \
           AND deadline_at > now() FOR SHARE",
    )
    .bind(bound.task)
    .bind(bound.subject)
    .fetch_optional(&mut **tx)
    .await?)
}

async fn create_task_inner(
    pool: &PgPool,
    new: &NewTask<'_>,
    fence: Option<&crate::fence::Fence>,
    supervisor: Option<Uuid>,
    run: Option<(&crate::agent_run::NewRun, Uuid, std::time::Duration)>,
    bound: Option<&crate::agent_run::BoundTask>,
) -> anyhow::Result<CreateOutcome> {
    anyhow::ensure!(
        matches!(new.source, "capability" | "job" | "agent"),
        "invalid task source"
    );
    // A job or an agent run is counted against a global cap of its own source (lock order below), and both need their id up front.
    let capped = matches!(new.source, "job" | "agent");
    if capped {
        anyhow::ensure!(
            new.id.is_some() && new.global_cap.is_some(),
            "a job or agent task needs a pre-generated id and the global cap"
        );
    }
    if new.source == "agent" {
        anyhow::ensure!(
            new.id.is_some_and(|id| new.external_id == agent_external_id(id)),
            "an agent task's external_id is agent:<its id>"
        );
    }
    anyhow::ensure!(
        new.budget.is_none() || new.source == "capability",
        "a task budget belongs to a capability task only"
    );
    anyhow::ensure!(valid_external_id(new.external_id), "invalid external_id");
    anyhow::ensure!(
        (1..=MAX_DEADLINE_SECONDS).contains(&new.deadline_seconds),
        "deadline_seconds out of range"
    );
    let description = scrub_nul_str(new.description);
    if !valid_description(description.as_ref()) {
        return Err(TaskInputError::InvalidDescription.into());
    }
    let mut tx = crate::fence::begin_guarded(pool, fence).await?;
    // Lock order is FIXED (spec 5.2): user, conversation, parent task (parent-linked starts only, `lock_parent`), then the
    // per-principal lock, then (jobs and agent runs only) the one global lock. No path takes them in another order, and capability
    // creates never take the global lock (spec §5.4).
    let mut parent_deadline = None;
    if let Some(link) = &new.parent {
        anyhow::ensure!(new.refuse.is_none(), "a parent-linked start is never born refused");
        match lock_parent(&mut tx, new, link).await? {
            Ok(deadline) => parent_deadline = Some(deadline),
            Err(refused) => return Ok(refused), // the transaction rolls back on drop: nothing is written or spent
        }
    }
    if let Some(bound) = bound {
        match lock_bound(&mut tx, bound).await? {
            Some(deadline) => parent_deadline = Some(deadline),
            None => return Ok(CreateOutcome::ParentNotRunning), // rolled back on drop: nothing written, the key is not burned
        }
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("task_principal:{}", new.principal.0))
        .execute(&mut *tx)
        .await?;
    let mut refuse = new.refuse;
    if refuse.is_none() && principal_at_cap(&mut tx, new.principal, new.max_running_per_principal).await? {
        // A parent-linked start and a task-bound direct tool call write nothing here: a born-cancelled row would burn the key (and a bound
        // call's run row is inserted only with a created task).
        if new.parent.is_some() || bound.is_some() {
            return Ok(CreateOutcome::TaskLimit);
        }
        refuse = Some("task_limit");
    }
    if refuse.is_none() && capped && global_cap_reached(&mut tx, new).await? {
        return Ok(CreateOutcome::CapacityReached);
    }
    let inserted: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "INSERT INTO task (id, source, capability, external_id, external_key, principal, channel_instance_id, \
            conversation_ref, conversation_id, origin_turn_id, description, deadline_at, \
            status, ended_at, cancelled_by, cancel_reason, job_reaped_at, origin_tool, chain_depth, supervisor_instance, parent_task_id, target_scope, target_scope_root, budget_tokens, budget_cost_microusd) \
         VALUES (COALESCE($12::uuid, gen_random_uuid()), $13::text, $1, $2, $11, $3, $4, $5, $6, $7, $8, \
            LEAST(now() + $9::bigint * interval '1 second', $18::timestamptz), \
            CASE WHEN $10::text IS NULL THEN 'running' ELSE 'cancelled' END, \
            CASE WHEN $10::text IS NULL THEN NULL ELSE now() END, \
            CASE WHEN $10::text IS NULL THEN NULL ELSE 'system:' || $10::text END, \
            $10::text, \
            CASE WHEN $13::text = 'job' AND $10::text IS NOT NULL THEN now() END, $14::text, $15::int, $16::uuid, $17::uuid, \
            (SELECT target_scope FROM task WHERE id = $19::uuid), (SELECT target_scope_root FROM task WHERE id = $19::uuid), $20::bigint, $21::bigint) \
         ON CONFLICT (source, capability, external_key) DO NOTHING \
         RETURNING {COLS}"
    ))
    .bind(new.capability)
    .bind(new.external_id)
    .bind(new.principal.0)
    .bind(new.channel_instance)
    .bind(new.conversation_ref)
    .bind(new.conversation_id)
    .bind(new.origin_turn_id)
    .bind(description.as_ref())
    .bind(new.deadline_seconds as i64)
    .bind(refuse)
    .bind(external_key(new.external_id))
    .bind(new.id)
    .bind(new.source)
    .bind(stored_origin_tool(new))
    .bind(i32::try_from(new.chain_depth).unwrap_or(i32::MAX))
    .bind(supervisor)
    .bind(new.parent.as_ref().map(|p| p.id.0))
    .bind(parent_deadline)
    .bind(new.scope_from)
    .bind(new.budget.and_then(|b| b.tokens))
    .bind(new.budget.and_then(|b| b.cost_microusd))
    .fetch_optional(&mut *tx)
    .await?;
    let outcome = match inserted {
        Some(raw) => {
            let row = TaskRow::try_from(raw)?;
            match refuse {
                None => CreateOutcome::Created(row),
                Some(reason) => CreateOutcome::Refused { row, reason },
            }
        }
        None => {
            let existing: TaskRowRaw = sqlx::query_as(&format!(
                "SELECT {COLS} FROM task WHERE source = $3 AND capability = $1 AND external_key = $2"
            ))
            .bind(new.capability)
            .bind(external_key(new.external_id))
            .bind(new.source)
            .fetch_one(&mut *tx)
            .await?;
            let row = TaskRow::try_from(existing)?;
            if row.principal == new.principal
                && row.channel_instance == new.channel_instance
                && row.conversation_ref == new.conversation_ref
            {
                CreateOutcome::Existing(row)
            } else {
                CreateOutcome::InUse
            }
        }
    };
    // A parent-linked start that created nothing (a replay or a taken id) must not keep the nested-call unit it spent: roll back.
    if (new.parent.is_some() || bound.is_some()) && !matches!(outcome, CreateOutcome::Created(_)) {
        return Ok(outcome);
    }
    if let (Some((run, owner, lease)), CreateOutcome::Created(_)) = (run, &outcome) {
        crate::agent_run::insert_in_tx(&mut tx, run, owner, lease, bound).await?;
    }
    // A start refused at creation is inserted already cancelled: its event is written with it.
    if let CreateOutcome::Refused { row, .. } = &outcome {
        crate::task_event_outbox::enqueue_in_tx(&mut tx, row.id.0, None).await?;
    }
    tx.commit().await?;
    Ok(outcome)
}

/// The principal's running tasks (all sources) have reached `limit`; under the principal lock.
async fn principal_at_cap(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    principal: PrincipalId,
    limit: i64,
) -> anyhow::Result<bool> {
    let running: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task WHERE principal = $1 AND status = 'running'")
            .bind(principal.0)
            .fetch_one(&mut **tx)
            .await?;
    Ok(running >= limit)
}

/// Takes the global lock and reports whether the source's own cap is reached. Counted from the database, never an in-process counter:
/// a restart or an adopted Job cannot skew it. Each source against its own cap: agent rows never count against the Job cap, nor Jobs
/// against the agent cap (N4).
async fn global_cap_reached(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: &NewTask<'_>,
) -> anyhow::Result<bool> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('task_background_global', 0))")
        .execute(&mut **tx)
        .await?;
    let running: i64 =
        sqlx::query_scalar("SELECT count(*) FROM task WHERE source = $1 AND status = 'running'")
            .bind(new.source)
            .fetch_one(&mut **tx)
            .await?;
    Ok(running >= new.global_cap.unwrap_or(0))
}

#[derive(sqlx::FromRow)]
struct ParentState {
    status: String,
    source: String,
    capability: String,
    channel_instance_id: String,
    conversation_ref: String,
    conversation_id: Option<uuid::Uuid>,
    deadline_at: chrono::DateTime<chrono::Utc>,
    left_secs: f64,
    nested_calls: i32,
    chain_depth: i32,
    principal: uuid::Uuid,
    target_scope: Option<serde_json::Value>,
}

/// Where a child is started: the conversation and channel the parent must be in.
struct ChildPlace<'a> {
    conversation_id: uuid::Uuid,
    channel_instance: &'a str,
    conversation_ref: &'a str,
}

impl ParentState {
    /// The parent is a running capability task of the link's capability, in the conversation and channel the child is started in.
    fn is_the_running_parent(&self, place: &ChildPlace<'_>, link: &ParentLink<'_>) -> bool {
        self.status == "running"
            && self.source == "capability"
            && self.capability == link.capability
            && self.conversation_id == Some(place.conversation_id)
            && self.channel_instance_id == place.channel_instance
            && self.conversation_ref == place.conversation_ref
            && self.left_secs > 0.0
    }
}

const PARENT_STATE_SQL: &str = "SELECT status, source, capability, channel_instance_id, conversation_ref, conversation_id, deadline_at, \
                extract(epoch from deadline_at - now())::float8 AS left_secs, nested_calls, chain_depth, principal, target_scope \
         FROM task WHERE id = $1";

/// A READ-ONLY look at the parent of a start, before anything is spent: the same refusals, in the same order, that [`lock_parent`] answers
/// in the start transaction (not running, deadline floor, child cap, nested-call budget), without a lock and without spending the budget
/// unit. `Ok(Ok(chain_depth))` is the parent's chain depth. It is an optimisation only: a concurrent change after this read is still
/// decided, authoritatively, by the transaction.
pub async fn precheck_parent(
    pool: &PgPool,
    principal: PrincipalId,
    conversation_id: uuid::Uuid,
    channel_instance: &str,
    conversation_ref: &str,
    link: &ParentLink<'_>,
) -> anyhow::Result<Result<u32, CreateOutcome>> {
    let state: Option<ParentState> = sqlx::query_as(PARENT_STATE_SQL)
        .bind(link.id.0)
        .fetch_optional(pool)
        .await?;
    let place = ChildPlace { conversation_id, channel_instance, conversation_ref };
    let Some(state) = state.filter(|s| s.principal == principal.0 && s.is_the_running_parent(&place, link)) else {
        return Ok(Err(CreateOutcome::ParentNotRunning));
    };
    if !enough_time_left(state.left_secs, link.min_remaining_secs) {
        return Ok(Err(CreateOutcome::ParentDeadlineTooClose));
    }
    if let Some(refused) = scope_refusal(pool, &state, link).await? {
        return Ok(Err(refused));
    }
    let kids: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE parent_task_id = $1 AND status = 'running'")
        .bind(link.id.0)
        .fetch_one(pool)
        .await?;
    if kids >= link.max_children {
        return Ok(Err(CreateOutcome::TooManyChildren));
    }
    if state.nested_calls >= link.max_nested_calls {
        return Ok(Err(CreateOutcome::TaskBudgetExceeded));
    }
    Ok(Ok(u32::try_from(state.chain_depth).unwrap_or(0)))
}

/// The parent steps (a)-(e) of a parent-linked start, in the fixed lock order user -> conversation -> parent task, ahead of the
/// per-principal lock. `Ok(Ok(deadline))` is the parent's `deadline_at` (the child's clamp); `Ok(Err(outcome))` is a refusal, after
/// which the caller drops the transaction: nothing is written or spent.
async fn lock_parent(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: &NewTask<'_>,
    link: &ParentLink<'_>,
) -> anyhow::Result<Result<chrono::DateTime<chrono::Utc>, CreateOutcome>> {
    let refused = |o| Ok(Err(o));
    // (a) the parent's conversation and principal, unlocked: the lock order needs them before any lock is taken.
    let pre: Option<(Option<uuid::Uuid>, uuid::Uuid)> =
        sqlx::query_as("SELECT conversation_id, principal FROM task WHERE id = $1")
            .bind(link.id.0)
            .fetch_optional(&mut **tx)
            .await?;
    if pre != Some((Some(new.conversation_id), new.principal.0)) {
        return refused(CreateOutcome::ParentNotRunning);
    }
    // (b) the user and conversation rows, shared: a concurrent erase or conversation delete takes them exclusively first.
    for sql in [
        r#"SELECT 1 FROM "user" WHERE id = $1 FOR KEY SHARE"#,
        "SELECT 1 FROM conversation WHERE id = $1 FOR KEY SHARE",
    ] {
        let id = if sql.contains("conversation") { new.conversation_id } else { new.principal.0 };
        if sqlx::query(sql).bind(id).fetch_optional(&mut **tx).await?.is_none() {
            return refused(CreateOutcome::ParentNotRunning);
        }
    }
    // (c) the parent row, exclusive, re-checked under the lock.
    let state: Option<ParentState> = sqlx::query_as(&format!("{PARENT_STATE_SQL} FOR UPDATE"))
        .bind(link.id.0)
        .fetch_optional(&mut **tx)
        .await?;
    let place = ChildPlace { conversation_id: new.conversation_id, channel_instance: new.channel_instance, conversation_ref: new.conversation_ref };
    let Some(state) = state.filter(|s| s.is_the_running_parent(&place, link)) else {
        return refused(CreateOutcome::ParentNotRunning);
    };
    if !enough_time_left(state.left_secs, link.min_remaining_secs) {
        return refused(CreateOutcome::ParentDeadlineTooClose);
    }
    // (c2) the target scope, decided under the same lock (docs/specs/2026-12-24-v2-task-target-scope.md): a refusal here has written and spent nothing.
    if let Some(out) = apply_scope_start(tx, new, link, &state).await? {
        return refused(out);
    }
    // (d) the running children, exact because the parent row is locked.
    let kids: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task WHERE parent_task_id = $1 AND status = 'running'",
    )
    .bind(link.id.0)
    .fetch_one(&mut **tx)
    .await?;
    if kids >= link.max_children {
        return refused(CreateOutcome::TooManyChildren);
    }
    // (e) the nested-call budget: spent in this transaction, rolled back with any later refusal.
    let spent = sqlx::query(
        "UPDATE task SET nested_calls = nested_calls + 1 WHERE id = $1 AND nested_calls < $2",
    )
    .bind(link.id.0)
    .bind(link.max_nested_calls)
    .execute(&mut **tx)
    .await?;
    if spent.rows_affected() == 0 {
        return refused(CreateOutcome::TaskBudgetExceeded);
    }
    Ok(Ok(state.deadline_at))
}

/// The start rule on the parent's row (docs/specs/2026-12-24-v2-task-target-scope.md): `None` lets the start go on (scope absent, equal or settable). `has_agent_child` is
/// only read for a `Set` on an unscoped parent.
async fn scope_refusal(
    ex: impl sqlx::PgExecutor<'_>,
    state: &ParentState,
    link: &ParentLink<'_>,
) -> anyhow::Result<Option<CreateOutcome>> {
    Ok(match (&state.target_scope, link.scope) {
        (None, ScopeStart::Inherit { required: true }) => Some(CreateOutcome::TargetScopeRequired),
        (None, ScopeStart::Set(_)) if has_agent_child(ex, link.id).await? => Some(CreateOutcome::TargetScopeTooLate),
        (Some(have), ScopeStart::Set(sent)) if have != sent => Some(CreateOutcome::TargetScopeConflict),
        _ => None,
    })
}

/// Any agent child row of the task, ended or not (docs/specs/2026-12-24-v2-task-target-scope.md), or any direct tool call bound to it
/// whose run row still exists (docs/specs/2027-01-01-v2-task-bound-tool-calls.md: such a call was an unscoped sibling, so a later scope
/// would not cover every run of the task; a deleted or erased call no longer counts). Job and capability tasks are not child rows (no `parent_task_id`).
async fn has_agent_child(ex: impl sqlx::PgExecutor<'_>, id: TaskId) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM task WHERE parent_task_id = $1 AND source = 'agent') \
             OR EXISTS (SELECT 1 FROM agent_run WHERE bound_task_id = $1)",
    )
        .bind(id.0)
        .fetch_one(ex)
        .await?)
}

/// The locked parent's scope step: refuse as [`scope_refusal`] says, else set the scope of an unscoped parent. The child insert
/// then copies it in this transaction, which needs `scope_from` to name the parent.
async fn apply_scope_start(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: &NewTask<'_>,
    link: &ParentLink<'_>,
    state: &ParentState,
) -> anyhow::Result<Option<CreateOutcome>> {
    if let Some(refused) = scope_refusal(&mut **tx, state, link).await? {
        return Ok(Some(refused));
    }
    // The parent may be a scoped copy (a capability task a scoped run created): its root is an ancestor and the copy preserves it.
    if state.target_scope.is_some() || matches!(link.scope, ScopeStart::Set(_)) {
        anyhow::ensure!(new.scope_from == Some(link.id.0), "a start under a scoped parent copies the scope from the parent");
    }
    if let (None, ScopeStart::Set(scope)) = (&state.target_scope, link.scope) {
        let set = sqlx::query("UPDATE task SET target_scope = $2, target_scope_root = id WHERE id = $1 AND target_scope IS NULL")
            .bind(link.id.0)
            .bind(scope)
            .execute(&mut **tx)
            .await?;
        anyhow::ensure!(set.rows_affected() == 1, "the locked parent's scope was not set");
    }
    Ok(None)
}

/// The scope task `id` carries: `(root, canonical value as stored)`, `None` when the row is unscoped or missing. The value is jsonb
/// as stored: re-canonicalise before it is shown, hashed or put in a token.
pub async fn target_scope_of(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<(uuid::Uuid, serde_json::Value)>> {
    Ok(target_scope_lookup(pool, id).await?.flatten())
}

/// [`target_scope_of`] that tells a missing row (`None`) from an unscoped one (`Some(None)`): a call that needs the answer to be
/// certain refuses on the first.
pub async fn target_scope_lookup(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<Option<(uuid::Uuid, serde_json::Value)>>> {
    let row: Option<(Option<uuid::Uuid>, Option<serde_json::Value>)> =
        sqlx::query_as("SELECT target_scope_root, target_scope FROM task WHERE id = $1")
            .bind(id.0)
            .fetch_optional(pool)
            .await?;
    Ok(row.map(|r| match r {
        (Some(root), Some(scope)) => Some((root, scope)),
        _ => None,
    }))
}

/// Which of `roots` have a task row that is still running with that `target_scope_root` (the root's own row or any copy that inherited
/// its scope). The policy sweep keeps the per-task policies of exactly these (docs/specs/2026-12-24-v2-task-target-scope.md). Uses
/// `task_target_scope_root_idx`.
pub async fn roots_with_running_tasks(pool: &PgPool, roots: &[uuid::Uuid]) -> anyhow::Result<std::collections::HashSet<uuid::Uuid>> {
    if roots.is_empty() {
        return Ok(Default::default());
    }
    let rows: Vec<uuid::Uuid> = sqlx::query_scalar("SELECT DISTINCT target_scope_root FROM task WHERE target_scope_root = ANY($1) AND status = 'running'")
        .bind(roots)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The canonical scope carried by any running task row of `root` (the root's own row or a copy that inherited it), `None` when no row of
/// the root runs. The policy sweep rebuilds a root's policies from it, so a root row that ended or was purged while a copy runs does not
/// hide the scope.
pub async fn running_scope_of_root(pool: &PgPool, root: uuid::Uuid) -> anyhow::Result<Option<serde_json::Value>> {
    Ok(sqlx::query_scalar("SELECT target_scope FROM task WHERE target_scope_root = $1 AND status = 'running' AND target_scope IS NOT NULL LIMIT 1")
        .bind(root)
        .fetch_optional(pool)
        .await?)
}

/// D1: the largest `chain_depth` among the given task rows (any source), `None` when none of them exists. A follow-up turn's depth is
/// one more than this.
pub async fn max_chain_depth(pool: &PgPool, ids: &[TaskId]) -> anyhow::Result<Option<i32>> {
    let ids: Vec<uuid::Uuid> = ids.iter().map(|i| i.0).collect();
    Ok(sqlx::query_scalar("SELECT max(chain_depth) FROM task WHERE id = ANY($1)").bind(&ids).fetch_one(pool).await?)
}

/// The running tasks a turn started, in creation order: the rows of this conversation whose `origin_turn_id` is the turn's id. A child
/// row (one with a parent, e.g. a run a capability task started) inherits the origin but was not started by a tool call of the turn.
pub async fn running_ids_of_turn(pool: &PgPool, channel_instance: &str, conversation_ref: &str, origin_turn_id: &str) -> anyhow::Result<Vec<TaskId>> {
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT id FROM task WHERE channel_instance_id = $1 AND conversation_ref = $2 AND origin_turn_id = $3 AND status = 'running' AND parent_task_id IS NULL \
         ORDER BY created_at, id",
    )
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(origin_turn_id)
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(TaskId).collect())
}

pub async fn get_task(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<TaskRow>> {
    let raw: Option<TaskRowRaw> = sqlx::query_as(&format!("SELECT {COLS} FROM task WHERE id = $1"))
        .bind(id.0)
        .fetch_optional(pool)
        .await?;
    raw.map(TaskRow::try_from).transpose()
}

/// One child task of a task with its run, for the admin task tree.
#[derive(Debug, Clone)]
pub struct TreeChild {
    pub task_id: uuid::Uuid,
    pub run_id: Option<uuid::Uuid>,
    pub profile: String,
    pub status: TaskStatus,
    pub run_status: Option<String>,
    pub progress_note: Option<String>,
    pub progress_at: Option<chrono::DateTime<chrono::Utc>>,
    pub cancel_reason: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub ended_at: Option<chrono::DateTime<chrono::Utc>>,
}

type TreeChildRaw = (
    uuid::Uuid,
    Option<uuid::Uuid>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<chrono::DateTime<chrono::Utc>>,
    Option<String>,
    chrono::DateTime<chrono::Utc>,
    Option<chrono::DateTime<chrono::Utc>>,
);

/// The child tasks of `root` with their runs, oldest first (`limit` rows at most).
pub async fn tree_children(pool: &PgPool, root: TaskId, limit: i64) -> anyhow::Result<Vec<TreeChild>> {
    let rows: Vec<TreeChildRaw> = sqlx::query_as(
        "SELECT t.id, r.id, t.capability, t.status, r.status, t.progress_note, t.progress_at, t.cancel_reason, t.created_at, t.ended_at \
         FROM task t LEFT JOIN LATERAL (SELECT id, status FROM agent_run WHERE task_id = t.id ORDER BY created_at DESC, id LIMIT 1) r ON true WHERE t.parent_task_id = $1 ORDER BY t.created_at, t.id LIMIT $2",
    )
    .bind(root.0)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(task_id, run_id, profile, status, run_status, progress_note, progress_at, cancel_reason, created_at, ended_at)| {
            let status = TaskStatus::parse(&status).ok_or_else(|| anyhow::anyhow!("unknown task status `{status}`"))?;
            Ok(TreeChild { task_id, run_id, profile, status, run_status, progress_note, progress_at, cancel_reason, created_at, ended_at })
        })
        .collect()
}

/// Lookup by the capability's own id: case-insensitive, scoped to the CALLER's capability. This lookup
/// key is what makes another capability's id indistinguishable from an unknown one.
pub async fn find_by_external_id(
    pool: &PgPool,
    source: &str,
    capability: &str,
    external_id: &str,
) -> anyhow::Result<Option<TaskRow>> {
    let raw: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM task WHERE source = $1 AND capability = $2 AND external_key = $3"
    ))
    .bind(source)
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(pool)
    .await?;
    raw.map(TaskRow::try_from).transpose()
}

/// What a capability may read of its own task: the stored state, with `overdue` decided in the same statement on
/// the database clock (a running row whose deadline has passed but which the sweep has not yet moved).
#[derive(Debug, Clone)]
pub struct OwnTaskView {
    pub id: TaskId,
    pub external_id: String,
    pub status: TaskStatus,
    pub overdue: bool,
    pub created_at: DateTime<Utc>,
    pub deadline_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub cancel_reason: Option<String>,
    pub cancelled_by: Option<String>,
    pub conversation_ref: String,
}

#[derive(sqlx::FromRow)]
struct OwnTaskViewRaw {
    id: uuid::Uuid,
    external_id: String,
    status: String,
    overdue: bool,
    created_at: DateTime<Utc>,
    deadline_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    cancel_reason: Option<String>,
    cancelled_by: Option<String>,
    conversation_ref: String,
}

/// One capability's own task by its external id: capability-source rows only, scoped to the caller's capability (another
/// capability's id and an unknown id are both `None`). One statement, no lock.
pub async fn own_view(
    pool: &PgPool,
    capability: &str,
    external_id: &str,
) -> anyhow::Result<Option<OwnTaskView>> {
    let raw: Option<OwnTaskViewRaw> = sqlx::query_as(
        "SELECT id, external_id, status, (status = 'running' AND deadline_at <= now()) AS overdue, \
         created_at, deadline_at, ended_at, cancel_reason, cancelled_by, conversation_ref \
         FROM task WHERE source = 'capability' AND capability = $1 AND external_key = $2",
    )
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(pool)
    .await?;
    raw.map(own_view_from_raw).transpose()
}

fn own_view_from_raw(r: OwnTaskViewRaw) -> anyhow::Result<OwnTaskView> {
    Ok(OwnTaskView {
        id: TaskId(r.id),
        external_id: r.external_id,
        status: TaskStatus::parse(&r.status)
            .ok_or_else(|| anyhow::anyhow!("unknown task.status {:?}", r.status))?,
        overdue: r.overdue,
        created_at: r.created_at,
        deadline_at: r.deadline_at,
        ended_at: r.ended_at,
        cancel_reason: r.cancel_reason,
        cancelled_by: r.cancelled_by,
        conversation_ref: r.conversation_ref,
    })
}

/// The rows a capability's own list never shows: the rows `cap_notice::erased_markers` calls erased. Used by `own_list` only.
pub const NOT_ERASED_SQL: &str = "NOT (coalesce(cancelled_by = 'system:principal_erased' OR left(cancelled_by, 5) = 'self:', false) OR conversation_ref = 'erased:principal')";

/// The EFFECTIVE status filter of the capability list (the rule of the read; `now()` is the database clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnListStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl OwnListStatus {
    /// Exactly the five wire names, case-sensitive.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "running" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            "timed_out" => Self::TimedOut,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }

    /// The fixed SQL of the filter.
    pub fn clause(self) -> &'static str {
        match self {
            Self::Running => "status = 'running' AND deadline_at > now()",
            Self::Completed => "status = 'completed'",
            Self::Failed => "status = 'failed'",
            Self::Cancelled => "status = 'cancelled'",
            Self::TimedOut => "(status = 'timed_out' OR (status = 'running' AND deadline_at <= now()))",
        }
    }
}

/// One capability's own tasks, newest first. `limit` is the SQL limit (the caller passes page size + 1). One statement, no lock.
/// The text is built from fixed pieces only: the capability is bound as `$1`. The caller clamps `limit` (a negative value is a
/// database error).
pub async fn own_list(
    pool: &PgPool,
    capability: &str,
    status: Option<OwnListStatus>,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<OwnTaskView>> {
    let raw: Vec<OwnTaskViewRaw> = sqlx::query_as(&format!(
        "SELECT id, external_id, status, (status = 'running' AND deadline_at <= now()) AS overdue, \
         created_at, deadline_at, ended_at, cancel_reason, cancelled_by, conversation_ref \
         FROM task WHERE source = 'capability' AND capability = $1 AND {NOT_ERASED_SQL} \
         AND ($2::timestamptz IS NULL OR (created_at, id) < ($2, $3::uuid)) AND {} \
         ORDER BY created_at DESC, id DESC LIMIT $4",
        status.map_or("TRUE", OwnListStatus::clause),
    ))
    .bind(capability)
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    raw.into_iter().map(own_view_from_raw).collect()
}

/// What [`extend_deadline`] did.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // a short-lived value, like the other task outcomes
pub enum ExtendOutcome {
    /// The deadline is now `created_at + seconds` (the row is returned; an equal value is a no-op that still answers this).
    Extended(TaskRow),
    /// The task is not running, or its deadline has passed (or it is not a capability task): nothing was written.
    NotLive,
    /// A concurrent extension already moved the deadline past the requested value: nothing was written.
    Earlier,
}

/// Moves the deadline of a live capability task to `created_at + seconds`, never earlier. One guarded `UPDATE` on the
/// database clock: the row must still be a running capability task with a future deadline, and the new value must not be
/// before the stored one. Zero rows: one read tells a task that is no longer live from one that a concurrent extension
/// moved past the requested value.
pub async fn extend_deadline(
    pool: &PgPool,
    id: TaskId,
    seconds: u64,
) -> anyhow::Result<ExtendOutcome> {
    let seconds = i64::try_from(seconds)?;
    let updated: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "UPDATE task SET deadline_at = created_at + $2::bigint * interval '1 second' \
         WHERE id = $1 AND source = 'capability' AND status = 'running' AND deadline_at > now() \
           AND deadline_at <= created_at + $2::bigint * interval '1 second' \
         RETURNING {COLS}"
    ))
    .bind(id.0)
    .bind(seconds)
    .fetch_optional(pool)
    .await?;
    if let Some(raw) = updated {
        return Ok(ExtendOutcome::Extended(TaskRow::try_from(raw)?));
    }
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task WHERE id = $1 AND source = 'capability' \
         AND status = 'running' AND deadline_at > now())",
    )
    .bind(id.0)
    .fetch_one(pool)
    .await?;
    Ok(if live {
        ExtendOutcome::Earlier
    } else {
        ExtendOutcome::NotLive
    })
}

/// The tasks of ONE conversation (model view): running first, then ended, newest first within each.
/// Every ownership field is a required parameter.
pub async fn list_conversation_tasks(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    limit: i64,
) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM task \
         WHERE principal = $1 AND channel_instance_id = $2 AND conversation_ref = $3 \
           AND parent_task_id IS NULL \
         ORDER BY (status <> 'running'), created_at DESC, id DESC LIMIT $4"
    ))
    .bind(principal.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// Operator list, newest first, optionally filtered; `username` is joined in. Keyset-paginated: `after` is the
/// `(created_at, id)` of the last row of the previous page.
#[allow(clippy::too_many_arguments)]
pub async fn list_tasks_admin(
    pool: &PgPool,
    principal: Option<PrincipalId>,
    status: Option<TaskStatus>,
    limit: i64,
    after: Option<(chrono::DateTime<chrono::Utc>, uuid::Uuid)>,
    parent: Option<uuid::Uuid>,
    source: Option<&str>,
    capability: Option<&str>,
) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(
        r#"SELECT t.*, u.username FROM task t LEFT JOIN "user" u ON u.id = t.principal
           WHERE ($1::uuid IS NULL OR t.principal = $1) AND ($2::text IS NULL OR t.status = $2)
             AND ($3::timestamptz IS NULL OR (t.created_at, t.id) < ($3, $4::uuid))
             AND ($6::uuid IS NULL OR t.parent_task_id = $6)
             AND ($7::text IS NULL OR t.source = $7) AND ($8::text IS NULL OR t.capability = $8)
           ORDER BY t.created_at DESC, t.id DESC LIMIT $5"#,
    )
    .bind(principal.map(|p| p.0))
    .bind(status.map(|s| s.as_str()))
    .bind(after.map(|a| a.0))
    .bind(after.map(|a| a.1))
    .bind(limit)
    .bind(parent)
    .bind(source)
    .bind(capability)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// The `external_id` of each task in `ids` that exists (unknown ids are absent from the result).
pub async fn external_ids_of(pool: &PgPool, ids: &[uuid::Uuid]) -> anyhow::Result<Vec<(uuid::Uuid, String)>> {
    Ok(sqlx::query_as("SELECT id, external_id FROM task WHERE id = ANY($1)").bind(ids).fetch_all(pool).await?)
}

#[derive(Debug)]
pub enum CompleteOutcome {
    Completed(TaskRow),
    AlreadyCompleted(TaskRow),
    /// Cancelled, timed out, or past its deadline: FINAL for the capability.
    NotRunning,
    NotFound,
}

/// `isError` ⇒ `failed`. One transaction: lock the row by `(capability, external_key)`; a first
/// result wins; a running row past its deadline becomes `timed_out` and the result is discarded.
/// Lock order: task -> agent_run (see [`complete_task_in_tx`]).
pub async fn complete_task(
    pool: &PgPool,
    source: &str,
    capability: &str,
    external_id: &str,
    content: &serde_json::Value,
    is_error: bool,
    filtered: ResultFiltered,
) -> anyhow::Result<CompleteOutcome> {
    complete_task_preferring_output(pool, source, capability, external_id, content, is_error, None, filtered).await
}

/// `complete_task` for a background Job whose log result was unusable but whose process exited 0
/// (docs/specs/2026-10-30-v2-task-progress-and-output.md 4.6). `output_content` is the replacement block array: when `Some` AND the
/// locked row has a finished output (`output_sha256 IS NOT NULL`), the row completes with THAT content and `is_error = false`
/// instead of `content` / `is_error`; the preview, the stored content and the outbox event text all use it (the spilled file never
/// reaches a hook). In every other case, and always for `None`, it is `complete_task`.
#[allow(clippy::too_many_arguments)] // the brief fixes the trailing `filtered` parameter
pub async fn complete_task_preferring_output(
    pool: &PgPool,
    source: &str,
    capability: &str,
    external_id: &str,
    content: &serde_json::Value,
    is_error: bool,
    output_content: Option<&serde_json::Value>,
    filtered: ResultFiltered,
) -> anyhow::Result<CompleteOutcome> {
    let mut tx = pool.begin().await?;
    let (outcome, commit) = complete_task_in_tx(
        &mut tx,
        source,
        capability,
        external_id,
        content,
        is_error,
        output_content,
        filtered,
    )
    .await?;
    if commit {
        tx.commit().await?;
    }
    Ok(outcome)
}

/// The body of [`complete_task_preferring_output`] inside the CALLER's transaction: the same lookup and semantics, but it NEVER
/// commits. Returns the outcome and whether the transaction holds writes the caller must commit (a `Completed`, or a `NotRunning`
/// from a deadline flip to `timed_out`); when `false` nothing was written and dropping the transaction is equivalent.
/// Lock order: the task row first (`FOR UPDATE` here), then `agent_run` rows. A caller that also writes an `agent_run` row in this
/// transaction must lock the task first, as this function does, so it never inverts the order against `admin_cancel_task`.
#[allow(clippy::too_many_arguments)] // the brief fixes the trailing `filtered` parameter
pub async fn complete_task_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    source: &str,
    capability: &str,
    external_id: &str,
    content: &serde_json::Value,
    is_error: bool,
    output_content: Option<&serde_json::Value>,
    filtered: ResultFiltered,
) -> anyhow::Result<(CompleteOutcome, bool)> {
    let scrubbed;
    let content = if contains_nul(content) {
        let mut owned = content.clone();
        scrub_nul(&mut owned);
        scrubbed = owned;
        &scrubbed
    } else {
        content
    };
    let locked: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM task WHERE source = $1 AND capability = $2 AND external_key = $3 FOR UPDATE"
    ))
    .bind(source)
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(&mut **tx)
    .await?;
    let Some(locked) = locked else {
        return Ok((CompleteOutcome::NotFound, false));
    };
    let row = TaskRow::try_from(locked)?;
    match row.status {
        TaskStatus::Completed | TaskStatus::Failed => {
            return Ok((CompleteOutcome::AlreadyCompleted(row), false));
        }
        TaskStatus::Cancelled | TaskStatus::TimedOut => return Ok((CompleteOutcome::NotRunning, false)),
        TaskStatus::Running => {}
    }
    // The deadline is strict. The database clock decides, in the same transaction.
    let timed_out = sqlx::query(
        "UPDATE task SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', \
                next_attempt_at = now() \
         WHERE id = $1 AND status = 'running' AND deadline_at <= now()",
    )
    .bind(row.id.0)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if timed_out == 1 {
        end_job_row_in_tx(tx, source, row.id.0).await?;
        // A system transition is audited too: principal NULL = the coordinator itself.
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             VALUES (NULL, 'invoke', $1, 'allow', 'task timed out: deadline passed', $2)",
        )
        .bind(format!("task:{}", row.id.0))
        .bind(via_label(&row.source, &row.capability))
        .execute(&mut **tx)
        .await?;
        // docs/specs/2026-10-28-v2-task-complete-hook.md 3.2: the event is written in THIS transaction, before the early-returning
        // commit below, or a timeout reported by the capability itself would lose it.
        crate::task_event_outbox::enqueue_in_tx(&mut **tx, row.id.0, None).await?;
        return Ok((CompleteOutcome::NotRunning, true));
    }
    // The replacement (spec 4.6): decided under the row lock, so a concurrent erase or sweep cannot change the answer.
    let has_output: bool = sqlx::query_scalar("SELECT output_sha256 IS NOT NULL FROM task WHERE id = $1")
        .bind(row.id.0)
        .fetch_one(&mut **tx)
        .await?;
    let (content, is_error) = match output_content {
        Some(replacement) if has_output => (replacement, false),
        _ => (content, is_error),
    };
    let preview = preview_of(content);
    let done: TaskRowRaw = sqlx::query_as(&format!(
        "UPDATE task SET status = CASE WHEN $2 THEN 'failed' ELSE 'completed' END, \
                ended_at = now(), delivery_status = 'pending', next_attempt_at = now(), \
                result_is_error = $2, result_preview = $3, result_content = $4, result_filtered = $5 \
         WHERE id = $1 AND status = 'running' AND deadline_at > now() \
         RETURNING {COLS}"
    ))
    .bind(row.id.0)
    .bind(is_error)
    .bind(scrub_nul_str(&preview).as_ref())
    .bind(content)
    .bind(filtered.as_str())
    .fetch_one(&mut **tx)
    .await?;
    end_job_row_in_tx(tx, source, row.id.0).await?;
    let (result_text, result_truncated) = crate::task_event_outbox::result_text_of(
        content,
        crate::task_event_outbox::RESULT_MAX_CHARS,
    );
    crate::task_event_outbox::enqueue_in_tx(
        &mut **tx,
        row.id.0,
        Some((&result_text, result_truncated)),
    )
    .await?;
    Ok((CompleteOutcome::Completed(TaskRow::try_from(done)?), true))
}

/// Ends the egress registry row of a `job` task in the transaction that moved the task out of `running`, so a crash cannot leave
/// a finished task with a live row. Other sources have no such row.
async fn end_job_row_in_tx(tx: &mut Transaction<'_, Postgres>, source: &str, id: Uuid) -> anyhow::Result<()> {
    if source == "job" {
        crate::egress::end_jobs(&mut **tx, &[id]).await?;
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum CancelTaskOutcome {
    Cancelled,
    /// Not running: a no-op reporting the actual status. NEVER touches `delivery_status`.
    AlreadyFinished(TaskStatus),
    /// Unknown, or (for the scoped function) not owned: deliberately indistinguishable.
    NotFound,
}

/// Whether a cancel writes the task's `on_task_complete` event rows (docs/specs/2026-12-29-v2-task-cancel-events.md 4.1). Only a
/// principal erase skips them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelEvents {
    Send,
    Skip,
}

/// The tail of every single-task cancel: the caller holds the row lock, so the guarded `UPDATE` moves a running row, and the
/// event rows (unless `Skip`) are written before the commit, in the same transaction as the status change.
async fn finish_cancel(
    mut tx: sqlx::Transaction<'_, sqlx::Postgres>,
    id: TaskId,
    status: TaskStatus,
    cancelled_by: &str,
    events: CancelEvents,
) -> anyhow::Result<CancelTaskOutcome> {
    if status != TaskStatus::Running {
        tx.commit().await?;
        return Ok(CancelTaskOutcome::AlreadyFinished(status));
    }
    sqlx::query(
        "WITH upd AS ( \
             UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = $2, \
                    cancel_reason = 'cancelled' \
             WHERE id = $1 AND status = 'running' RETURNING id, source) \
         UPDATE egress_workload w SET ended_at = now() FROM upd \
         WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL",
    )
    .bind(id.0)
    .bind(cancelled_by)
    .execute(&mut *tx)
    .await?;
    if events == CancelEvents::Send {
        crate::task_event_outbox::enqueue_in_tx(&mut tx, id.0, None).await?;
    }
    tx.commit().await?;
    Ok(CancelTaskOutcome::Cancelled)
}

/// Model-tool cancel: the full ownership tuple is ALWAYS part of the predicate. There is no variant
/// without it (the unscoped operator path is `admin_cancel_task`).
pub async fn cancel_owned_task(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    id: TaskId,
) -> anyhow::Result<CancelTaskOutcome> {
    let mut tx = pool.begin().await?;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM task \
         WHERE id = $1 AND principal = $2 AND channel_instance_id = $3 AND conversation_ref = $4 \
           AND parent_task_id IS NULL \
         FOR UPDATE",
    )
    .bind(id.0)
    .bind(principal.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(status) = status else {
        return Ok(CancelTaskOutcome::NotFound);
    };
    let status = TaskStatus::parse(&status)
        .ok_or_else(|| anyhow::anyhow!("unknown task.status {status:?}"))?;
    finish_cancel(tx, id, status, &format!("tool:{}", principal.0), CancelEvents::Send).await
}

pub async fn admin_cancel_task(
    pool: &PgPool,
    id: TaskId,
    actor: PrincipalId,
) -> anyhow::Result<CancelTaskOutcome> {
    cancel_task_as(pool, id, actor, "admin").await
}

/// Unscoped cancel by an actor (`via` `'admin'`, `'api'` or `'self'`): `task.cancelled_by` = `<via>:<actor uuid>`, and the task's
/// `on_task_complete` event is written. `admin_cancel_task` is the `'admin'` wrapper. A principal erase uses
/// [`cancel_task_for_erase`] instead.
pub async fn cancel_task_as(
    pool: &PgPool,
    id: TaskId,
    actor: PrincipalId,
    via: &str,
) -> anyhow::Result<CancelTaskOutcome> {
    cancel_unscoped(pool, id, &format!("{via}:{}", actor.0), CancelEvents::Send).await
}

/// [`cancel_task_as`] for a principal erase: the same row and outcome, but no `on_task_complete` event is written for a user being
/// erased (docs/specs/2026-12-29-v2-task-cancel-events.md 4.3).
pub async fn cancel_task_for_erase(
    pool: &PgPool,
    id: TaskId,
    actor: PrincipalId,
    via: &str,
) -> anyhow::Result<CancelTaskOutcome> {
    cancel_unscoped(pool, id, &format!("{via}:{}", actor.0), CancelEvents::Skip).await
}

async fn cancel_unscoped(
    pool: &PgPool,
    id: TaskId,
    cancelled_by: &str,
    events: CancelEvents,
) -> anyhow::Result<CancelTaskOutcome> {
    let mut tx = pool.begin().await?;
    let status: Option<String> =
        sqlx::query_scalar("SELECT status FROM task WHERE id = $1 FOR UPDATE")
            .bind(id.0)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(status) = status else {
        return Ok(CancelTaskOutcome::NotFound);
    };
    let status = TaskStatus::parse(&status)
        .ok_or_else(|| anyhow::anyhow!("unknown task.status {status:?}"))?;
    finish_cancel(tx, id, status, cancelled_by, events).await
}

/// Cancels `id` for a capability: like `cancel_task_as`, but `cancelled_by` is the given label, and the same transaction writes
/// one `authz_audit` row (`principal` = the task's user, verb `invoke`, resource `task:<id>`, verdict `allow`, reason
/// `task cancelled by capability`, `via` = `audit_via`). `cancel_task_as` writes no audit row (its callers audit themselves), so
/// this one does. `principal` is the caller's claimed owner: a task of another user reads `NotFound`.
pub async fn cancel_task_labelled(
    pool: &PgPool,
    id: TaskId,
    principal: PrincipalId,
    cancelled_by: &str,
    audit_via: &str,
) -> anyhow::Result<CancelTaskOutcome> {
    let mut tx = pool.begin().await?;
    let status: Option<String> = sqlx::query_scalar(
        "SELECT status FROM task WHERE id = $1 AND principal = $2 FOR UPDATE",
    )
    .bind(id.0)
    .bind(principal.0)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(status) = status else {
        return Ok(CancelTaskOutcome::NotFound);
    };
    let status = TaskStatus::parse(&status)
        .ok_or_else(|| anyhow::anyhow!("unknown task.status {status:?}"))?;
    if status == TaskStatus::Running {
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             VALUES ($1, 'invoke', $2, 'allow', 'task cancelled by capability', $3)",
        )
        .bind(principal.0)
        .bind(format!("task:{}", id.0))
        .bind(audit_via)
        .execute(&mut *tx)
        .await?;
    }
    finish_cancel(tx, id, status, cancelled_by, CancelEvents::Send).await
}

/// The `cancelled_by` prefix of a task a capability cancelled itself. Never starts with `self:` (the erase marker of
/// `NOT_ERASED_SQL`) and is not the `capability:` label the agent-runs cancel writes on child tasks.
pub const SELF_CANCEL_LABEL_PREFIX: &str = "capability-self:";

/// The `cancelled_by` label of a capability's own cancel: `capability-self:<capability>`.
pub fn self_cancel_label(capability: &str) -> String {
    format!("{SELF_CANCEL_LABEL_PREFIX}{capability}")
}

/// `true` for a `cancelled_by` written by [`cancel_by_capability`].
pub fn is_self_cancelled(cancelled_by: Option<&str>) -> bool {
    cancelled_by.is_some_and(|l| l.starts_with(SELF_CANCEL_LABEL_PREFIX))
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // a short-lived value, like the other task outcomes
pub enum CapabilityCancelOutcome {
    Cancelled(TaskRow),
    /// Ended, or running but past its deadline (the sweep owns that row).
    NotRunning,
    /// Unknown, another capability's, not a capability row, or erased: deliberately indistinguishable.
    NotFound,
}

/// A capability cancels its own running task. The row is found by `(source = 'capability', capability, external_key)`, not
/// erased, and locked. One transaction writes the cancelled row (delivery pending, so the user hears of it through the same
/// queue as a timeout; the capability's own notice closed, so it is never told of its own cancel), one `authz_audit` row and the
/// task's `on_task_complete` event rows.
/// `note` is the reason as the output rules left it; it is not validated here beyond the table CHECK. `filtered` is what the rules
/// did to it, stored as the row's `result_filtered`.
pub async fn cancel_by_capability(
    pool: &PgPool,
    capability: &str,
    external_id: &str,
    note: Option<&str>,
    filtered: ResultFiltered,
) -> anyhow::Result<CapabilityCancelOutcome> {
    let mut tx = pool.begin().await?;
    let locked: Option<(uuid::Uuid, uuid::Uuid, String, bool)> = sqlx::query_as(&format!(
        "SELECT id, principal, status, deadline_at <= now() FROM task \
         WHERE source = 'capability' AND capability = $1 AND external_key = $2 AND {NOT_ERASED_SQL} FOR UPDATE"
    ))
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(&mut *tx)
    .await?;
    let Some((id, principal, status, overdue)) = locked else {
        return Ok(CapabilityCancelOutcome::NotFound);
    };
    if status != "running" || overdue {
        return Ok(CapabilityCancelOutcome::NotRunning);
    }
    let raw: TaskRowRaw = sqlx::query_as(&format!(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = $2, cancel_reason = 'cancelled', \
                cancel_note = $3, result_filtered = $4, delivery_status = 'pending', next_attempt_at = now(), cap_notified_at = now() \
         WHERE id = $1 AND status = 'running' RETURNING {COLS}"
    ))
    .bind(id)
    .bind(self_cancel_label(capability))
    .bind(note.map(|n| scrub_nul_str(n).into_owned()))
    .bind(filtered.as_str())
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
         VALUES ($1, 'invoke', $2, 'allow', 'task cancelled by capability', $3)",
    )
    .bind(principal)
    .bind(format!("task:{id}"))
    .bind(via_label("capability", capability))
    .execute(&mut *tx)
    .await?;
    crate::task_event_outbox::enqueue_in_tx(&mut tx, id, None).await?;
    tx.commit().await?;
    Ok(CapabilityCancelOutcome::Cancelled(TaskRow::try_from(raw)?))
}

/// What gateway admission needs about a LIVE task.
#[derive(Debug, Clone)]
pub struct RunningTask {
    pub id: TaskId,
    pub principal: PrincipalId,
    pub capability: String,
    pub source: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    pub deadline_at: DateTime<Utc>,
    /// The row carries a tree ceiling (either budget column set).
    pub budgeted: bool,
    /// The row's ceilings and counters (the same read as `budgeted`).
    pub budget_tokens: Option<i64>,
    pub budget_cost_microusd: Option<i64>,
    pub spent_tokens: i64,
    pub spent_cost_microusd: i64,
}

/// `Some` only while `status = running AND deadline_at > now()` (the database clock). A database
/// failure is an `Err`, never `None`: the caller must not read it as "the task ended".
pub async fn running_task(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<RunningTask>> {
    type Row = (uuid::Uuid, String, String, String, String, DateTime<Utc>, Option<i64>, Option<i64>, i64, i64);
    let row: Option<Row> = sqlx::query_as(
        "SELECT principal, capability, source, channel_instance_id, conversation_ref, deadline_at, \
                budget_tokens, budget_cost_microusd, spent_tokens, spent_cost_microusd \
         FROM task WHERE id = $1 AND status = 'running' AND deadline_at > now()",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(
        |(principal, capability, source, channel_instance, conversation_ref, deadline_at, budget_tokens, budget_cost_microusd, spent_tokens, spent_cost_microusd)| {
            RunningTask {
                id,
                principal: PrincipalId(principal),
                capability,
                source,
                channel_instance,
                conversation_ref,
                deadline_at,
                budgeted: budget_tokens.is_some() || budget_cost_microusd.is_some(),
                budget_tokens,
                budget_cost_microusd,
                spent_tokens,
                spent_cost_microusd,
            }
        },
    ))
}

/// The capability's SERVICE principal `svc:<capability>`: `(status, token_epoch)`, `None` when it does not exist
/// (the caller refuses: a task delegation whose service principal is gone must not be admitted).
pub async fn service_principal_state(
    pool: &PgPool,
    capability: &str,
) -> anyhow::Result<Option<(String, i32)>> {
    Ok(sqlx::query_as(
        r#"SELECT status, token_epoch FROM "user" WHERE kind = 'service' AND username = $1"#,
    )
    .bind(format!("svc:{capability}"))
    .fetch_optional(pool)
    .await?)
}

#[derive(Debug, PartialEq, Eq)]
pub enum TaskBudget {
    Allowed { used: i32 },
    Exceeded,
    NotRunning,
}

/// The operator-set `uses.nested_calls_per_task` of the capability a task belongs to: one statement joining the task and its
/// capability manifest. No row, a task that is not a capability task, or a manifest without the member is `None`; a database
/// error is an `Err` (the caller must not fall back to a larger limit).
pub async fn nested_cap_member(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<u32>> {
    let row: Option<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT m.name, m.uses FROM task t JOIN capability_manifest m ON m.name = t.capability \
         WHERE t.id = $1 AND t.source = 'capability'",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|(name, uses)| crate::registry::uses_from_db("capability", &name, uses).nested_calls_per_task))
}

/// One atomic statement: the liveness check and the budget increment are the same `UPDATE`.
pub async fn consume_task_budget(
    pool: &PgPool,
    id: TaskId,
    max: u32,
) -> anyhow::Result<TaskBudget> {
    let used: Option<i32> = sqlx::query_scalar(
        "UPDATE task SET nested_calls = nested_calls + 1 \
         WHERE id = $1 AND status = 'running' AND deadline_at > now() AND nested_calls < $2 \
         RETURNING nested_calls",
    )
    .bind(id.0)
    .bind(i64::from(max).min(i64::from(i32::MAX)) as i32)
    .fetch_optional(pool)
    .await?;
    if let Some(used) = used {
        return Ok(TaskBudget::Allowed { used });
    }
    // Refused: either the budget is used up or the task is not live. A failed read here is an `Err`.
    let live: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM task WHERE id = $1 AND status = 'running' AND deadline_at > now())",
    )
    .bind(id.0)
    .fetch_one(pool)
    .await?;
    Ok(if live {
        TaskBudget::Exceeded
    } else {
        TaskBudget::NotRunning
    })
}

/// The read-only twin of `consume_task_budget` (C10 D4): what the charge WOULD answer right now, without incrementing. `Allowed`
/// carries the units used so far (the charge would take the next one); not atomic with a later charge.
pub async fn task_budget_remaining(
    pool: &PgPool,
    id: TaskId,
    max: u32,
) -> anyhow::Result<TaskBudget> {
    let row: Option<i32> = sqlx::query_scalar(
        "SELECT nested_calls FROM task WHERE id = $1 AND status = 'running' AND deadline_at > now()",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => TaskBudget::NotRunning,
        Some(used) if i64::from(used) < i64::from(max) => TaskBudget::Allowed { used },
        Some(_) => TaskBudget::Exceeded,
    })
}

/// Sweeper step 1: times out up to `limit` overdue running tasks (delivery `pending`, due now), auditing each and writing its
/// `on_task_complete` outbox rows (one `event_id` per task, no result) in the same statement.
/// Ends the registry rows of the `job` tasks it moves in the same statement; `limit` is silently clamped to `egress::MAX_END_BATCH`.
pub async fn timeout_overdue(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<TaskId>> {
    let hooks = crate::task_event_outbox::hook_names();
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "WITH due AS ( \
             SELECT id FROM task WHERE status = 'running' AND deadline_at <= now() \
             ORDER BY deadline_at LIMIT $1 FOR UPDATE SKIP LOCKED), \
         upd AS ( \
             UPDATE task t SET status = 'timed_out', ended_at = now(), delivery_status = 'pending', \
                    next_attempt_at = now() \
             FROM due WHERE t.id = due.id RETURNING t.id, t.capability, t.source, t.principal, t.ended_at, t.parent_task_id), \
         aud AS ( \
             INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow', \
                    'task timed out: deadline passed', \
                    CASE WHEN source = 'job' THEN 'tool:' WHEN source = 'agent' THEN 'agent:' ELSE 'capability:' END || capability FROM upd), \
         ended AS (UPDATE egress_workload w SET ended_at = now() FROM upd \
                   WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL), \
         ev AS (SELECT id, gen_random_uuid() AS event_id FROM upd), \
         ins AS ( \
             INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
             SELECT ev.event_id, upd.id, upd.principal, m.name, 'timed_out', upd.ended_at \
             FROM upd JOIN ev ON ev.id = upd.id JOIN capability_manifest m ON m.upstream IS NULL AND m.hooks && $2::text[] \
             WHERE upd.parent_task_id IS NULL) \
         SELECT id FROM upd",
    )
    .bind(limit.min(crate::egress::MAX_END_BATCH as i64))
    .bind(&hooks[..])
    .fetch_all(pool)
    .await?;
    Ok(ids.into_iter().map(TaskId).collect())
}

/// The `ev` and `ins` CTEs of a batch cancel (docs/specs/2026-12-29-v2-task-cancel-events.md 4.1): one `event_id` per cancelled task
/// and one `task_event_outbox` row per capability declaring `on_task_complete`, `status` `cancelled`, `occurred_at = ended_at`, no
/// result, nothing for a parent-linked child. `upd` must return `id`, `principal`, `ended_at` and `parent_task_id`;
/// `$<hooks_param>` is bound to `task_event_outbox::hook_names()`. Written in the statement that moves the tasks.
fn cancel_event_ctes(hooks_param: u8) -> String {
    format!(
        "ev AS (SELECT id, gen_random_uuid() AS event_id FROM upd), \
         ins AS ( \
             INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
             SELECT ev.event_id, upd.id, upd.principal, m.name, 'cancelled', upd.ended_at \
             FROM upd JOIN ev ON ev.id = upd.id JOIN capability_manifest m ON m.upstream IS NULL AND m.hooks && ${hooks_param}::text[] \
             WHERE upd.parent_task_id IS NULL)"
    )
}

/// Sweeper step 2: up to `limit` running tasks whose capability manifest is gone, or no longer declares
/// `uses.tasks` (final fix E), are cancelled (`system:capability_removed` / `system:tasks_undeclared`), audited
/// with a NULL principal in the same statement. Batched and `SKIP LOCKED` like `timeout_overdue`: a row another
/// transaction holds is left for the next tick, and a backlog is drained over several ticks. Writes each task's event rows in the
/// same statement.
pub async fn cancel_removed_capabilities(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let hooks = crate::task_event_outbox::hook_names();
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(&format!(
        "WITH due AS ( \
             SELECT id FROM task \
             WHERE status = 'running' AND source = 'capability' \
               AND NOT EXISTS (SELECT 1 FROM capability_manifest m WHERE m.name = task.capability \
                               AND m.uses->'tasks' = 'true'::jsonb) \
             ORDER BY created_at, id LIMIT $1 FOR UPDATE SKIP LOCKED), \
         upd AS ( \
             UPDATE task SET status = 'cancelled', ended_at = now(), \
                    cancelled_by = 'system:' || CASE WHEN EXISTS (SELECT 1 FROM capability_manifest m WHERE m.name = task.capability) \
                                                     THEN 'tasks_undeclared' ELSE 'capability_removed' END, \
                    cancel_reason = CASE WHEN EXISTS (SELECT 1 FROM capability_manifest m WHERE m.name = task.capability) \
                                         THEN 'tasks_undeclared' ELSE 'capability_removed' END \
             FROM due WHERE task.id = due.id \
             RETURNING task.id, task.capability, task.cancel_reason, task.principal, task.ended_at, task.parent_task_id), \
         aud AS ( \
             INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow', \
                    'task cancelled by system: ' || cancel_reason, 'capability:' || capability FROM upd), \
         {} \
         SELECT id FROM upd",
        cancel_event_ctes(2)
    ))
    .bind(limit)
    .bind(&hooks[..])
    .fetch_all(pool)
    .await?;
    Ok(ids.len() as u64)
}

/// Reconciler input: running JOB rows, oldest first (served by `task_job_running_idx`). Metadata only.
pub async fn running_job_rows(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task WHERE source = 'job' AND status = 'running' ORDER BY created_at, id LIMIT $1",
        cols_without_content()
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// Reaper input: terminal JOB rows whose Kubernetes objects may still exist (served by `task_job_reap_idx`),
/// oldest first. Metadata only: a result can be 16 MiB.
pub async fn unreaped_job_rows(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task WHERE source = 'job' AND job_reaped_at IS NULL AND status <> 'running' \
         ORDER BY ended_at, id LIMIT $1",
        cols_without_content()
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// A Job row with the coordinator instance that supervises it (`None`: a row from before migration 0111, or one never claimed).
#[derive(Debug, Clone)]
pub struct SupervisedJob {
    pub row: TaskRow,
    pub supervisor: Option<Uuid>,
}

/// Pairs `rows` with their supervisors (one extra query by id; a row whose supervisor changed in between is settled by the CAS).
async fn with_supervisors(pool: &PgPool, rows: Vec<TaskRow>) -> anyhow::Result<Vec<SupervisedJob>> {
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id.0).collect();
    let found: Vec<(Uuid, Option<Uuid>)> =
        sqlx::query_as("SELECT id, supervisor_instance FROM task WHERE id = ANY($1)")
            .bind(&ids)
            .fetch_all(pool)
            .await?;
    let map: std::collections::HashMap<Uuid, Option<Uuid>> = found.into_iter().collect();
    Ok(rows
        .into_iter()
        .map(|row| {
            let supervisor = map.get(&row.id.0).copied().flatten();
            SupervisedJob { row, supervisor }
        })
        .collect())
}

/// The rows a replica `me` may act on: its own and, when `adoptable` (the replica is the leader, the only one that adopts), the
/// unsupervised ones, those of a supervisor that is not a live instance, and those of a supervisor in `dead` (a live-looking instance
/// whose lock the caller found free). A live peer's rows are left out IN the query so that a batch of them cannot fill the `LIMIT` and
/// starve a dead peer's rows behind them; with `adoptable` false the dead and unsupervised rows are left out too, so a non-leader's
/// batch holds only its own rows.
fn supervisor_filter(me_param: &str, dead_param: &str, adoptable_param: &str) -> String {
    format!(
        "(supervisor_instance = {me_param} OR ({adoptable_param} AND (supervisor_instance IS NULL OR supervisor_instance = ANY({dead_param}) OR NOT EXISTS ( \
           SELECT 1 FROM coordinator_instance c WHERE c.id = task.supervisor_instance AND {}))))",
        crate::coordinator_instance::ALIVE_SQL
    )
}

/// [`running_job_rows`] with each row's supervisor, without the rows of live peers of `me` (see [`supervisor_filter`]; `dead` are the
/// live-looking supervisors known to be dead; `adoptable` says whether the dead and unsupervised rows are wanted).
pub async fn running_job_rows_supervised(pool: &PgPool, me: Uuid, dead: &[Uuid], adoptable: bool, limit: i64) -> anyhow::Result<Vec<SupervisedJob>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task WHERE source = 'job' AND status = 'running' AND {} ORDER BY created_at, id LIMIT $1",
        cols_without_content(),
        supervisor_filter("$2", "$3", "$4")
    ))
    .bind(limit)
    .bind(me)
    .bind(dead)
    .bind(adoptable)
    .fetch_all(pool)
    .await?;
    with_supervisors(pool, rows(raw)?).await
}

/// [`unreaped_job_rows`] with each row's supervisor, without the rows of live peers of `me` (see [`supervisor_filter`]).
pub async fn unreaped_job_rows_supervised(pool: &PgPool, me: Uuid, dead: &[Uuid], adoptable: bool, limit: i64) -> anyhow::Result<Vec<SupervisedJob>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task WHERE source = 'job' AND job_reaped_at IS NULL AND status <> 'running' AND {} \
         ORDER BY ended_at, id LIMIT $1",
        cols_without_content(),
        supervisor_filter("$2", "$3", "$4")
    ))
    .bind(limit)
    .bind(me)
    .bind(dead)
    .bind(adoptable)
    .fetch_all(pool)
    .await?;
    with_supervisors(pool, rows(raw)?).await
}

/// Takes the supervision of a running Job row from the supervisor the caller SAW (`None`: NULL) for `me`. `true` when this call won;
/// two claimants with the same `seen` cannot both win.
pub async fn claim_job_supervision(
    pool: &PgPool,
    id: TaskId,
    seen: Option<Uuid>,
    me: Uuid,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "UPDATE task SET supervisor_instance = $3 \
         WHERE id = $1 AND source = 'job' AND status = 'running' AND supervisor_instance IS NOT DISTINCT FROM $2",
    )
    .bind(id.0)
    .bind(seen)
    .bind(me)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// The distinct supervisors other than `me` of Job rows that are `running` or unreaped, each with its instance-row liveness (the same
/// shape and predicates as [`crate::turn::foreign_owners`]).
pub async fn foreign_supervisors(
    exec: impl sqlx::PgExecutor<'_>,
    me: Uuid,
) -> Result<Vec<crate::turn::ForeignOwner>, sqlx::Error> {
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(&format!(
        "SELECT o.owner, EXISTS(SELECT 1 FROM coordinator_instance c WHERE c.id = o.owner AND {0}), \
                EXISTS(SELECT 1 FROM coordinator_instance c WHERE c.id = o.owner AND c.stopped_at IS NULL AND NOT ({0})) FROM ( \
           SELECT DISTINCT supervisor_instance AS owner FROM task WHERE source = 'job' AND supervisor_instance IS NOT NULL \
             AND supervisor_instance <> $1 AND (status = 'running' OR job_reaped_at IS NULL) \
         ) o ORDER BY 1",
        crate::coordinator_instance::ALIVE_SQL
    ))
    .bind(me)
    .fetch_all(exec)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(owner, row_alive, heartbeat_aged)| crate::turn::ForeignOwner { owner, row_alive, heartbeat_aged })
        .collect())
}

/// `true` when this call marked the row (the table CHECK refuses a running or capability row).
pub async fn mark_job_reaped(pool: &PgPool, id: TaskId) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "UPDATE task SET job_reaped_at = now() \
         WHERE id = $1 AND source = 'job' AND status <> 'running' AND job_reaped_at IS NULL",
    )
    .bind(id.0)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n == 1)
}

/// Sweeper step 2b: running JOB rows whose `tool_manifest` row is gone (`system:tool_removed`) or no longer
/// declares `background` (`system:background_undeclared`). Batched, `SKIP LOCKED`, audited with a NULL principal in
/// the same statement, exactly like `cancel_removed_capabilities`. A re-registration with a new digest or narrowed
/// `uses` does NOT cancel (D7): only the declaration matters.
/// Ends the registry rows of the `job` tasks it moves in the same statement; `limit` is silently clamped to `egress::MAX_END_BATCH`.
/// Writes each task's event rows in the same statement.
pub async fn cancel_removed_tools(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let hooks = crate::task_event_outbox::hook_names();
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(&format!(
        "WITH due AS ( \
             SELECT id FROM task \
             WHERE status = 'running' AND source = 'job' \
               AND NOT EXISTS (SELECT 1 FROM tool_manifest m WHERE m.name = task.capability \
                               AND m.background_deadline_seconds IS NOT NULL) \
             ORDER BY created_at, id LIMIT $1 FOR UPDATE SKIP LOCKED), \
         upd AS ( \
             UPDATE task SET status = 'cancelled', ended_at = now(), \
                    cancelled_by = 'system:' || CASE WHEN EXISTS (SELECT 1 FROM tool_manifest m WHERE m.name = task.capability) \
                                                     THEN 'background_undeclared' ELSE 'tool_removed' END, \
                    cancel_reason = CASE WHEN EXISTS (SELECT 1 FROM tool_manifest m WHERE m.name = task.capability) \
                                         THEN 'background_undeclared' ELSE 'tool_removed' END \
             FROM due WHERE task.id = due.id \
             RETURNING task.id, task.capability, task.cancel_reason, task.principal, task.ended_at, task.parent_task_id), \
         ended AS (UPDATE egress_workload w SET ended_at = now() FROM upd \
                   WHERE w.job_id = upd.id AND w.ended_at IS NULL), \
         aud AS ( \
             INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow', \
                    'task cancelled by system: ' || cancel_reason, 'tool:' || capability FROM upd), \
         {} \
         SELECT id FROM upd",
        cancel_event_ctes(2)
    ))
    .bind(limit.min(crate::egress::MAX_END_BATCH as i64))
    .bind(&hooks[..])
    .fetch_all(pool)
    .await?;
    Ok(ids.len() as u64)
}

/// Cancels the RUNNING `job` and `agent` rows whose principal is no longer `active` (`system:principal_disabled`): the row ending
/// is what lets the reaper delete the Job, so a disabled user's stdin-fed tool (and its broker token) stops with
/// them instead of running to its deadline, and what stops a background subagent run (its watcher re-reads the row). Batched,
/// `SKIP LOCKED`, audited with a NULL principal in the same
/// statement, exactly like `cancel_removed_tools`. Capability rows are not touched (their delivery is refused).
/// Ends the registry rows of the `job` tasks it moves in the same statement; `limit` is silently clamped to `egress::MAX_END_BATCH`.
/// Writes each task's event rows in the same statement.
pub async fn cancel_disabled_principal_jobs(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let hooks = crate::task_event_outbox::hook_names();
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(&format!(
        "WITH due AS ( \
             SELECT t.id FROM task t \
             WHERE t.status = 'running' AND t.source IN ('job', 'agent') \
               AND NOT EXISTS (SELECT 1 FROM \"user\" u WHERE u.id = t.principal AND u.status = 'active') \
             ORDER BY t.created_at, t.id LIMIT $1 FOR UPDATE OF t SKIP LOCKED), \
         upd AS ( \
             UPDATE task SET status = 'cancelled', ended_at = now(), \
                    cancelled_by = 'system:principal_disabled', cancel_reason = 'principal_disabled' \
             FROM due WHERE task.id = due.id \
             RETURNING task.id, task.capability, task.source, task.cancel_reason, task.principal, task.ended_at, task.parent_task_id), \
         ended AS (UPDATE egress_workload w SET ended_at = now() FROM upd \
                   WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL), \
         aud AS ( \
             INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via) \
             SELECT NULL::uuid, 'invoke', 'task:' || id::text, 'allow', \
                    'task cancelled by system: ' || cancel_reason, CASE WHEN source = 'agent' THEN 'agent:' ELSE 'tool:' END || capability FROM upd), \
         {} \
         SELECT id FROM upd",
        cancel_event_ctes(2)
    ))
    .bind(limit.min(crate::egress::MAX_END_BATCH as i64))
    .bind(&hooks[..])
    .fetch_all(pool)
    .await?;
    Ok(ids.len() as u64)
}

/// Ends ONE running task as cancelled by the system (`system:<reason>`), unaudited: the caller is undoing its own half-finished
/// start (an agent run whose `agent_run` row could not be written), so the task never runs or delivers. `true` when it moved.
/// Its event rows are written in the same statement: a notifier watching every task of the user hears of it.
pub async fn cancel_task_system(pool: &PgPool, id: TaskId, reason: &'static str) -> anyhow::Result<bool> {
    let hooks = crate::task_event_outbox::hook_names();
    let moved: i64 = sqlx::query_scalar(&format!(
        "WITH upd AS ( \
             UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:' || $2::text, cancel_reason = $2 \
             WHERE id = $1 AND status = 'running' RETURNING id, source, principal, ended_at, parent_task_id), \
         ended AS (UPDATE egress_workload w SET ended_at = now() FROM upd \
                   WHERE upd.source = 'job' AND w.job_id = upd.id AND w.ended_at IS NULL), \
         {} \
         SELECT count(*) FROM upd",
        cancel_event_ctes(3)
    ))
    .bind(id.0)
    .bind(reason)
    .bind(&hooks[..])
    .fetch_one(pool)
    .await?;
    Ok(moved == 1)
}

/// One round trip for a background subagent run's watcher: the task is still `running` and not past its deadline AND the principal is
/// `active`. A database failure is an `Err`, never `false`.
pub async fn task_live_and_principal_active(pool: &PgPool, id: TaskId, principal: PrincipalId) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM task t JOIN "user" u ON u.id = $2 AND u.status = 'active'
                          WHERE t.id = $1 AND t.status = 'running' AND t.deadline_at > now())"#,
    )
    .bind(id.0)
    .bind(principal.0)
    .fetch_one(pool)
    .await?)
}

/// [`task_live_and_principal_active`] of a task-bound direct tool call in ONE statement (docs/specs/2027-01-01-v2-task-bound-tool-calls.md):
/// the call's own task is running inside its deadline and its principal is active AND, when `bound` is `Some((task, subject))`, the
/// bound task is running inside its deadline and the subject is active. `bound = None` is exactly [`task_live_and_principal_active`].
pub async fn bound_call_live(
    pool: &PgPool,
    id: TaskId,
    principal: PrincipalId,
    bound: Option<(uuid::Uuid, uuid::Uuid)>,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM task t JOIN "user" u ON u.id = $2 AND u.status = 'active'
                          WHERE t.id = $1 AND t.status = 'running' AND t.deadline_at > now())
              AND ($3::uuid IS NULL OR EXISTS (
                   SELECT 1 FROM task b JOIN "user" s ON s.id = $4 AND s.status = 'active'
                   WHERE b.id = $3 AND b.status = 'running' AND b.deadline_at > now()))"#,
    )
    .bind(id.0)
    .bind(principal.0)
    .bind(bound.map(|b| b.0))
    .bind(bound.map(|b| b.1))
    .fetch_one(pool)
    .await?)
}

/// The running capability task of `capability` whose external id is `external_id` (case-insensitive, as every task lookup), owned by an
/// active human user who is not the anonymous principal: `(task, subject, external_id as stored)`, or `None` for any other case
/// (docs/specs/2027-01-01-v2-task-bound-tool-calls.md D2 rules 2 and 3). Read-only; the start transaction re-checks under its locks.
pub async fn bound_candidate(
    pool: &PgPool,
    capability: &str,
    external_id: &str,
) -> anyhow::Result<Option<(uuid::Uuid, uuid::Uuid, String)>> {
    Ok(sqlx::query_as(
        r#"SELECT t.id, t.principal, t.external_id FROM task t JOIN "user" u ON u.id = t.principal
           WHERE t.source = 'capability' AND t.capability = $1 AND t.external_key = $2 AND t.status = 'running'
             AND t.deadline_at > now() AND u.status = 'active' AND u.kind = 'human' AND u.id <> $3"#,
    )
    .bind(capability)
    .bind(external_key(external_id))
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .fetch_optional(pool)
    .await?)
}

/// Whether the user exists and is `active` (the delivery worker's explicit principal check).
pub async fn principal_is_active(pool: &PgPool, principal: PrincipalId) -> anyhow::Result<bool> {
    let active: Option<bool> =
        sqlx::query_scalar(r#"SELECT status = 'active' FROM "user" WHERE id = $1"#)
            .bind(principal.0)
            .fetch_optional(pool)
            .await?;
    Ok(active == Some(true))
}

/// Characters of a task's text kept by [`api_result_text`]: the 16000-character report plus its framing header line (about 100 characters)
/// with slack. The SQL is built from this constant, so the two cannot drift.
pub const API_RESULT_TEXT_CHARS: i32 = 16400;

/// The text blocks of the task's `result_content` joined by newline and cut to [`API_RESULT_TEXT_CHARS`] characters IN SQL: the stored
/// blob may hold megabytes of forwarded files and is never loaded, and each block is cut inside the lateral before the aggregate, so a
/// huge block is not aggregated whole. `None` when the task has no result or no text block.
pub async fn api_result_text(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<Option<String>> {
    let n = API_RESULT_TEXT_CHARS;
    Ok(sqlx::query_scalar(&format!(
        "SELECT left(string_agg(b.t, E'\\n' ORDER BY b.ord), {n}) \
           FROM task k, LATERAL (SELECT left(e->>'text', {n}) AS t, o AS ord \
                                   FROM jsonb_array_elements(CASE WHEN jsonb_typeof(k.result_content) = 'array' THEN k.result_content ELSE '[]'::jsonb END) \
                                        WITH ORDINALITY AS x(e, o) \
                                  WHERE e->>'type' = 'text' AND e->>'text' IS NOT NULL) b \
          WHERE k.id = $1 \
          GROUP BY k.id"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await?)
}

/// Which cap, if any, a new agent task would hit ([`agent_headroom`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Headroom {
    Ok,
    /// The principal's running tasks (all sources) have reached the `principal_cap` the caller passed.
    PrincipalCap,
    /// `global_cap` running agent tasks exist.
    GlobalCap,
}

/// Read-only: the counts [`create_task`] checks for an agent task, per-principal first. Not a reservation: a concurrent create can
/// still take the last slot, and `create_task` decides finally.
pub async fn agent_headroom(pool: &PgPool, principal: uuid::Uuid, global_cap: i64, principal_cap: i64) -> anyhow::Result<Headroom> {
    let running: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE principal = $1 AND status = 'running'")
        .bind(principal)
        .fetch_one(pool)
        .await?;
    if running >= principal_cap {
        return Ok(Headroom::PrincipalCap);
    }
    let global: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE source = 'agent' AND status = 'running'")
        .fetch_one(pool)
        .await?;
    Ok(if global >= global_cap { Headroom::GlobalCap } else { Headroom::Ok })
}

/// `COLS` without the (up to 16 MiB) result: the same columns, `result_content` selected as NULL. A batch of due
/// rows must never hold more than one result in memory (`load_result_content` fetches it per row, at injection).
pub(crate) fn cols_without_content() -> String {
    COLS.replace("result_content,", "NULL::jsonb AS result_content,")
}

/// Rows whose delivery is due: `pending AND next_attempt_at <= now()`, oldest result first. METADATA ONLY:
/// `result_content` is `None` on every returned row (spec G5b final B); the worker loads it for the one row it
/// injects with `load_result_content`. A grouped row is delivered by its group (task_group), never alone: D5.
///
/// `me` (active mode, HA R11): only rows whose instance's current adapter session is on replica `me` or on no alive replica, so rows
/// another replica's session holder will deliver never fill this replica's batch and hide its own due rows. `None` (single mode): every
/// due row.
pub async fn pending_deliveries(pool: &PgPool, limit: i64, me: Option<uuid::Uuid>) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task \
         WHERE delivery_status = 'pending' AND next_attempt_at <= now() AND group_id IS NULL \
           AND ($2::uuid IS NULL OR COALESCE({}, $2) = $2) \
         ORDER BY ended_at, id LIMIT $1",
        cols_without_content(),
        crate::channel_session::effective_sql("cs.instance", "task.channel_instance_id", "NULL::uuid"),
    ))
    .bind(limit)
    .bind(me)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// Counts `load_result_content` calls (a test observes that only the injected rows' content is fetched).
#[doc(hidden)]
pub static RESULT_CONTENT_LOADS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The raw result of a row whose delivery is still `pending` (`None` = not pending any more, or no content).
pub async fn load_result_content(
    pool: &PgPool,
    id: TaskId,
) -> anyhow::Result<Option<serde_json::Value>> {
    RESULT_CONTENT_LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let content: Option<Option<serde_json::Value>> = sqlx::query_scalar(
        "SELECT result_content FROM task WHERE id = $1 AND delivery_status = 'pending'",
    )
    .bind(id.0)
    .fetch_optional(pool)
    .await?;
    Ok(content.flatten())
}

/// One failed attempt: `attempts += 1` and `next_attempt_at` backs off. `None` = the row is no
/// longer pending (someone else finished it).
pub async fn defer_delivery(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<i32>> {
    defer_delivery_where(pool, id, false).await
}

/// [`defer_delivery`] of a row that is STILL due (`next_attempt_at <= now()`), a compare-and-set: in active mode every replica may read
/// the same due row while no adapter session exists anywhere, and only the first of them counts the attempt and backs the row off, so
/// the row spends attempts at the rate one replica would (HA R11). `None` = not pending or not due any more (a peer deferred it).
pub async fn defer_delivery_if_due(pool: &PgPool, id: TaskId) -> anyhow::Result<Option<i32>> {
    defer_delivery_where(pool, id, true).await
}

async fn defer_delivery_where(pool: &PgPool, id: TaskId, only_due: bool) -> anyhow::Result<Option<i32>> {
    let mut tx = pool.begin().await?;
    let attempts: Option<i32> = sqlx::query_scalar(
        "SELECT delivery_attempts FROM task WHERE id = $1 AND delivery_status = 'pending' \
         AND (NOT $2 OR next_attempt_at <= now()) FOR UPDATE",
    )
    .bind(id.0)
    .bind(only_due)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(before) = attempts else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE task SET delivery_attempts = delivery_attempts + 1, \
                next_attempt_at = now() + $2::bigint * interval '1 second' \
         WHERE id = $1",
    )
    .bind(id.0)
    .bind(delivery_backoff_secs(before))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(before + 1))
}

/// The lease of a follow-up that was just STARTED: pushes `next_attempt_at` out by `secs` WITHOUT counting an
/// attempt, so the next tick does not pick the still-pending row up again while its turn runs. A turn that
/// fails before the injection defers the row itself (`defer_delivery`), which replaces this lease.
/// A compare-and-set: it only takes a row that is STILL due (`next_attempt_at <= now()`), so a worker holding a
/// stale batch cannot lease (and start a second follow-up for) a row another worker already leased.
/// It also refuses a row whose conversation is gone (`conversation_id` NULL after an erase, #50): `attempt` ends such
/// a row `conversation_gone` on the next tick instead of starting a follow-up into an erased conversation.
pub async fn lease_delivery(pool: &PgPool, id: TaskId, secs: i64) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE task SET next_attempt_at = now() + $2::bigint * interval '1 second' \
         WHERE id = $1 AND delivery_status = 'pending' AND next_attempt_at <= now() \
               AND conversation_id IS NOT NULL AND group_id IS NULL",
    )
    .bind(id.0)
    .bind(secs)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

async fn end_delivery(
    pool: &PgPool,
    id: TaskId,
    status: &str,
    reason: &str,
) -> anyhow::Result<bool> {
    // The finished output of a row that will never be delivered is cleared here; `output_staged` is deliberately left for
    // `task_output::sweep_task_output`, which is what drops the chunk rows.
    Ok(sqlx::query(
        "UPDATE task SET delivery_status = $2, delivery_reason = $3, output_sha256 = NULL, output_size = NULL \
         WHERE id = $1 AND delivery_status = 'pending'",
    )
    .bind(id.0)
    .bind(status)
    .bind(reason)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

pub async fn mark_undeliverable(pool: &PgPool, id: TaskId, reason: &str) -> anyhow::Result<bool> {
    end_delivery(pool, id, "undeliverable", reason).await
}

pub async fn mark_refused(pool: &PgPool, id: TaskId, reason: &str) -> anyhow::Result<bool> {
    end_delivery(pool, id, "refused", reason).await
}

#[derive(Debug, PartialEq, Eq)]
pub enum InjectOutcome {
    Injected { assistant_id: i64, tool_id: i64 },
    AlreadyHandled,
}

/// What a delivery expects of the task's finished output and whether to bind it (spec 4.7, item 5).
#[derive(Debug, Clone, Copy)]
pub struct OutputFlip<'a> {
    /// The sha256 the follow-up's preview was built from (`task_output::load_output`). The flip compares it with the column, so an
    /// output erased or replaced between the read and the flip is `AlreadyHandled` and the next attempt reads fresh state.
    pub sha256: &'a str,
    /// False under D15 (a guard withheld or replaced the Job's result) and when the blob could not be read: the columns are still
    /// compared and cleared, nothing is bound.
    pub bind: bool,
}

/// Delivery: in ONE transaction flip `pending → delivered` (and drop `result_content`) and insert the
/// synthetic assistant `tool_use` row and its `tool` result row. The flip is conditional on
/// `delivery_status = 'pending'` and on the row's own `conversation_id`, so a second worker, a replay or a
/// wrong conversation inserts nothing. `output` is the sha the caller read; `None` means the caller saw no output, and a row that
/// has one is then `AlreadyHandled`. A `Some` with `bind` also binds the blob to the synthetic assistant message, in the same
/// transaction.
///
/// `AlreadyHandled` has TWO meanings and the caller must not treat it as final delivery: the row was already delivered (or is
/// not this conversation's), OR the row is still `pending` but its output differs from `output.sha256` (finished, erased or
/// replaced since the read). Nothing is persisted in either case; the caller re-reads the row and defers it only if it is
/// still pending.
pub async fn inject_result(
    pool: &PgPool,
    id: TaskId,
    conversation: ConversationId,
    assistant_content: &serde_json::Value,
    tool_content: &serde_json::Value,
    output: Option<OutputFlip<'_>>,
    turn: Option<crate::turn::TurnLink>,
) -> anyhow::Result<InjectOutcome> {
    let mut tx = pool.begin().await?;
    // Lock order matches `erase_core` (conversation, then tasks), so a concurrent erase cannot deadlock the message INSERT below.
    let live: Option<i32> = sqlx::query_scalar("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE")
        .bind(conversation.0)
        .fetch_optional(&mut *tx)
        .await?;
    if live.is_none() {
        return Ok(InjectOutcome::AlreadyHandled);
    }
    let flipped: Option<String> = sqlx::query_scalar(
        "UPDATE task SET delivery_status = 'delivered', delivered_at = now(), result_content = NULL, \
                output_sha256 = NULL, output_size = NULL \
         WHERE id = $1 AND delivery_status = 'pending' AND conversation_id = $2 \
           AND output_sha256 IS NOT DISTINCT FROM $3 \
         RETURNING channel_instance_id",
    )
    .bind(id.0)
    .bind(conversation.0)
    .bind(output.map(|o| o.sha256))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(channel_instance_id) = flipped else {
        return Ok(InjectOutcome::AlreadyHandled);
    };
    let mut ids = [0i64; 2];
    for (slot, (role, content)) in [("assistant", assistant_content), ("tool", tool_content)]
        .into_iter()
        .enumerate()
    {
        let scrubbed;
        let content = if contains_nul(content) {
            let mut owned = content.clone();
            scrub_nul(&mut owned);
            scrubbed = owned;
            &scrubbed
        } else {
            content
        };
        ids[slot] = sqlx::query_scalar(
            "INSERT INTO message (conversation_id, role, content, prompt_tokens) \
             VALUES ($1, $2, $3, NULL) RETURNING id",
        )
        .bind(conversation.0)
        .bind(role)
        .bind(content)
        .fetch_one(&mut *tx)
        .await?;
    }
    // The binding rides the SAME transaction as the flip (spec 4.7): both or neither. `BlobGone` (cannot happen in production: the
    // orphan sweep exempts a pending output) rolls the whole transaction back when `tx` drops.
    if let Some(o) = output.filter(|o| o.bind) {
        crate::attachment::bind_attachments(&mut tx, ids[0], &channel_instance_id, &[o.sha256.to_string()]).await?;
    }
    // docs/specs/2026-12-01-v2-turn-resume.md section 6 item 3: the turn's resume record, in the same transaction (nothing on `AlreadyHandled`).
    if let Some(turn) = turn {
        let fence = turn.fence();
        crate::turn::merge_resume(
            &mut *tx,
            &fence,
            &crate::turn::ResumePatch {
                phase: Some(crate::turn::ResumePhase::Input),
                input_last_id: Some(ids[1]),
                task_ids: Some(vec![id.0]),
                started_via: turn.started_via,
                ..Default::default()
            },
        )
        .await?;
    }
    tx.commit().await?;
    Ok(InjectOutcome::Injected {
        assistant_id: ids[0],
        tool_id: ids[1],
    })
}

/// Whether every task of `ids` exists with `delivery_status = 'delivered'` (not `refused`, `undeliverable`, `pending`). `false` for an
/// empty list or a missing id. Safety net of a resumed follow-up (docs/specs/2026-12-01-v2-turn-resume.md 8.3).
pub async fn all_delivered(pool: &PgPool, ids: &[uuid::Uuid]) -> anyhow::Result<bool> {
    if ids.is_empty() {
        return Ok(false);
    }
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE id = ANY($1) AND delivery_status = 'delivered'")
        .bind(ids)
        .fetch_one(pool)
        .await?;
    Ok(n == i64::try_from(ids.len())?)
}

/// Claims the one-shot undeliverable notice (spec §9.6): only the caller whose `UPDATE` matched sends it.
pub async fn claim_notice(pool: &PgPool, id: TaskId) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE task SET notice_sent_at = now() WHERE id = $1 AND notice_sent_at IS NULL",
    )
    .bind(id.0)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Capability notifications due now: `source = capability`, `cancelled` or `timed_out`, not closed, ended within
/// `CAP_NOTIFY_WINDOW_HOURS`, and past their `cap_notify_next_at`. Ordered among the due rows only, so a capability that
/// keeps failing (its rows pushed into the future) never blocks the others. A COMPLETED task is never in this set.
pub async fn pending_capability_notices(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<TaskRow>> {
    let raw: Vec<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM task \
         WHERE source = 'capability' AND status IN ('cancelled', 'timed_out') \
           AND cap_notified_at IS NULL \
           AND ended_at > now() - make_interval(hours => $2) \
           AND (cap_notify_next_at IS NULL OR cap_notify_next_at <= now()) \
         ORDER BY coalesce(cap_notify_next_at, ended_at), id LIMIT $1"
    ))
    .bind(limit)
    .bind(CAP_NOTIFY_WINDOW_HOURS as i32)
    .fetch_all(pool)
    .await?;
    rows(raw)
}

/// Closes a notice: the capability was told, or nothing is owed any more (expired or skipped). Returns whether THIS call
/// closed the row (`false`: it was already closed, nothing changed).
pub async fn mark_capability_notified(pool: &PgPool, id: TaskId) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE task SET cap_notified_at = now() WHERE id = $1 AND cap_notified_at IS NULL",
    )
    .bind(id.0)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Closes the notice of a capability task without a call (its principal is being erased). Returns whether THIS call closed
/// it; `false` for a task of another source or one already closed.
pub async fn close_capability_notice_for_erase(pool: &PgPool, id: TaskId) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE task SET cap_notified_at = now() \
         WHERE id = $1 AND source = 'capability' AND cap_notified_at IS NULL",
    )
    .bind(id.0)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Records a failed notification and the next attempt time (`delay_secs` from the database clock); returns the new
/// failure count, or `0` when the row is already closed (nothing changed).
pub async fn record_capability_notify_failure(
    pool: &PgPool,
    id: TaskId,
    delay_secs: i64,
) -> anyhow::Result<i32> {
    let attempts: Option<i32> = sqlx::query_scalar(
        "UPDATE task SET cap_notify_attempts = cap_notify_attempts + 1, \
                         cap_notify_next_at = now() + make_interval(secs => $2) \
         WHERE id = $1 AND cap_notified_at IS NULL \
         RETURNING cap_notify_attempts",
    )
    .bind(id.0)
    .bind(delay_secs as f64)
    .fetch_optional(pool)
    .await?;
    Ok(attempts.unwrap_or(0))
}

/// Closes, once, up to `limit` undelivered capability notices whose task ended more than `CAP_NOTIFY_WINDOW_HOURS`
/// ago. Returns how many rows this call closed; a second call over the same rows returns 0.
pub async fn expire_capability_notices(pool: &PgPool, limit: i64) -> anyhow::Result<u64> {
    let ids: Vec<uuid::Uuid> = sqlx::query_scalar(
        "WITH due AS ( \
           SELECT id FROM task \
           WHERE source = 'capability' AND status IN ('cancelled', 'timed_out') \
             AND cap_notified_at IS NULL \
             AND ended_at <= now() - make_interval(hours => $2) \
           ORDER BY ended_at, id LIMIT $1 FOR UPDATE SKIP LOCKED) \
         UPDATE task SET cap_notified_at = now() FROM due WHERE task.id = due.id \
         RETURNING task.id",
    )
    .bind(limit)
    .bind(CAP_NOTIFY_WINDOW_HOURS as i32)
    .fetch_all(pool)
    .await?;
    Ok(ids.len() as u64)
}

/// One progress update per task per this long (G7). The DATABASE clock decides, so two coordinators cannot disagree.
pub const PROGRESS_MIN_INTERVAL_SECS: i64 = 10;

#[derive(Debug)]
pub enum ProgressOutcome {
    Recorded(TaskRow),
    /// The previous update on this task is younger than `PROGRESS_MIN_INTERVAL_SECS`; whole seconds, at least 1.
    RateLimited {
        retry_after_secs: u64,
    },
    /// Not `running`, or past its deadline (G14: the row is NOT transitioned here, the sweeper owns that).
    NotRunning,
    /// Unknown id, another capability's id, or a `source = job` row (the caller passes `source = "capability"`).
    NotFound,
}

/// The `origin_tool` of the row `(source, capability, external_id)`. Outer `None`: no such row; inner `None`: a row without an
/// origin tool (a job, or an older row).
pub async fn tool_of(
    pool: &PgPool,
    source: &str,
    capability: &str,
    external_id: &str,
) -> anyhow::Result<Option<Option<String>>> {
    let row: Option<(Option<String>,)> = sqlx::query_as(
        "SELECT origin_tool FROM task WHERE source = $1 AND capability = $2 AND external_key = $3",
    )
    .bind(source)
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(tool,)| tool))
}

/// Stores the capability's progress note on a RUNNING task. One transaction shaped like `complete_task`: lock the row by
/// `(source, capability, external_key)`; not running -> `NotRunning`; then ONE guarded `UPDATE` (still running, deadline in
/// the future, previous note older than the interval). Zero rows means the guard failed: the deadline and the interval are read
/// back from the locked row, deadline first (a past-deadline row with a fresh note is `NotRunning`, never `RateLimited`).
/// The row lock serialises concurrent updates: one wins, the other is `RateLimited`. A NUL in `note` becomes U+FFFD.
pub async fn record_progress(
    pool: &PgPool,
    source: &str,
    capability: &str,
    external_id: &str,
    note: &str,
) -> anyhow::Result<ProgressOutcome> {
    let note = scrub_nul_str(note);
    let mut tx = pool.begin().await?;
    let locked: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {COLS} FROM task WHERE source = $1 AND capability = $2 AND external_key = $3 FOR UPDATE"
    ))
    .bind(source)
    .bind(capability)
    .bind(external_key(external_id))
    .fetch_optional(&mut *tx)
    .await?;
    let Some(locked) = locked else {
        return Ok(ProgressOutcome::NotFound);
    };
    let row = TaskRow::try_from(locked)?;
    if row.status != TaskStatus::Running {
        return Ok(ProgressOutcome::NotRunning);
    }
    let updated: Option<TaskRowRaw> = sqlx::query_as(&format!(
        "UPDATE task SET progress_note = $2, progress_at = now() \
         WHERE id = $1 AND status = 'running' AND deadline_at > now() \
           AND (progress_at IS NULL OR progress_at <= now() - $3::bigint * interval '1 second') \
         RETURNING {COLS}"
    ))
    .bind(row.id.0)
    .bind(note.as_ref())
    .bind(PROGRESS_MIN_INTERVAL_SECS)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(done) = updated {
        tx.commit().await?;
        return Ok(ProgressOutcome::Recorded(TaskRow::try_from(done)?));
    }
    let (past_deadline, wait): (bool, Option<i64>) = sqlx::query_as(
        "SELECT deadline_at <= now(), \
                CEIL(EXTRACT(EPOCH FROM (progress_at + $2::bigint * interval '1 second' - now())))::bigint \
         FROM task WHERE id = $1",
    )
    .bind(row.id.0)
    .bind(PROGRESS_MIN_INTERVAL_SECS)
    .fetch_one(&mut *tx)
    .await?;
    if past_deadline {
        return Ok(ProgressOutcome::NotRunning);
    }
    Ok(ProgressOutcome::RateLimited {
        retry_after_secs: wait.unwrap_or(1).max(1) as u64,
    })
}

/// The result of [`set_run_progress_note`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunProgress {
    Recorded,
    /// The previous note on this task is younger than `PROGRESS_MIN_INTERVAL_SECS`.
    RateLimited,
    /// Not `running`, past its deadline, or no such row.
    NotRunning,
}

/// Stores a progress note on a background run's own task (docs/specs/2026-12-24-v2-long-running-tools.md LT18). ONE guarded
/// `UPDATE`: still running, deadline in the future, previous note older than the interval (the database clock decides). No
/// transaction and no row lock. Only a task some `agent_run` row names (a run's own task) is written. Zero rows: one read tells a
/// task that is not running (or missing, past its deadline, or no run's) from one that was rate limited. It never writes `status` and never moves `deadline_at`. A NUL in `note` becomes U+FFFD.
pub async fn set_run_progress_note(
    pool: &PgPool,
    task_id: Uuid,
    note: &str,
) -> anyhow::Result<RunProgress> {
    let note = scrub_nul_str(note);
    let updated = sqlx::query(
        "UPDATE task SET progress_note = $2, progress_at = now() \
         WHERE id = $1 AND status = 'running' AND deadline_at > now() \
           AND EXISTS (SELECT 1 FROM agent_run WHERE task_id = task.id) \
           AND (progress_at IS NULL OR progress_at <= now() - $3::bigint * interval '1 second')",
    )
    .bind(task_id)
    .bind(note.as_ref())
    .bind(PROGRESS_MIN_INTERVAL_SECS)
    .execute(pool)
    .await?
    .rows_affected();
    if updated == 1 {
        return Ok(RunProgress::Recorded);
    }
    let running: Option<bool> = sqlx::query_scalar(
        "SELECT status = 'running' AND deadline_at > now() FROM task \
         WHERE id = $1 AND EXISTS (SELECT 1 FROM agent_run WHERE task_id = task.id)",
    )
    .bind(task_id)
    .fetch_optional(pool)
    .await?;
    Ok(match running {
        Some(true) => RunProgress::RateLimited,
        _ => RunProgress::NotRunning,
    })
}

/// The `running` tasks of a principal (`SELECT id FROM task WHERE principal = $1 AND status = 'running'`): the user-erase
/// route cancels each.
pub async fn running_task_ids_of_principal(
    db: impl sqlx::PgExecutor<'_>,
    principal: uuid::Uuid,
) -> Result<Vec<uuid::Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM task WHERE principal = $1 AND status = 'running'")
        .bind(principal)
        .fetch_all(db)
        .await
}

/// Step 0 of a background subagent run's completion attempt (the coordinator owns the transaction): `SET LOCAL
/// lock_timeout = '2s'` then `SET LOCAL statement_timeout = '5s'`, on the caller's transaction, so a stuck lock fails the
/// attempt well inside its budget.
pub async fn set_local_attempt_timeouts(conn: &mut sqlx::PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SET LOCAL lock_timeout = '2s'").execute(&mut *conn).await?;
    sqlx::query("SET LOCAL statement_timeout = '5s'").execute(&mut *conn).await?;
    Ok(())
}

/// Step 1 of that attempt: locks the task row (`FOR UPDATE`) on the caller's transaction and returns `(status, deadline_at >
/// now())`; `None` when the task row is gone (erased).
pub async fn lock_status_within_deadline(
    conn: &mut sqlx::PgConnection,
    id: TaskId,
) -> Result<Option<(String, bool)>, sqlx::Error> {
    sqlx::query_as("SELECT status, deadline_at > now() FROM task WHERE id = $1 FOR UPDATE")
        .bind(id.0)
        .fetch_optional(conn)
        .await
}

#[cfg(test)]
mod all_lists_taskstatus {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `TaskStatus::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: TaskStatus) -> usize {
        match v {
            TaskStatus::Running => 0,
            TaskStatus::Completed => 1,
            TaskStatus::Failed => 2,
            TaskStatus::Cancelled => 3,
            TaskStatus::TimedOut => 4,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = TaskStatus::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..5).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_deliverystatus {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `DeliveryStatus::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: DeliveryStatus) -> usize {
        match v {
            DeliveryStatus::None => 0,
            DeliveryStatus::Pending => 1,
            DeliveryStatus::Delivered => 2,
            DeliveryStatus::Undeliverable => 3,
            DeliveryStatus::Refused => 4,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = DeliveryStatus::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..5).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_resultfiltered {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `ResultFiltered::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: ResultFiltered) -> usize {
        match v {
            ResultFiltered::None => 0,
            ResultFiltered::Redacted => 1,
            ResultFiltered::Withheld => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = ResultFiltered::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod cap_notify_delay_tests {
    use super::cap_notify_delay_secs;

    #[test]
    fn cap_notify_delay_table() {
        for (before, secs) in [(0, 5), (1, 10), (2, 20), (3, 40), (4, 80), (5, 160), (6, 320), (7, 600), (8, 600), (30, 600), (200, 600)] {
            assert_eq!(cap_notify_delay_secs(before), secs, "attempts before = {before}");
        }
    }

    #[test]
    fn cap_notify_delay_saturates() {
        let mut last = 0;
        let probes = (-5..=200).chain([i32::MAX, i32::MIN]);
        let mut sorted: Vec<i32> = probes.collect();
        sorted.sort();
        for n in sorted {
            let d = cap_notify_delay_secs(n);
            assert!((5..=600).contains(&d), "{n} gave {d}");
            assert!(d >= last, "non-decreasing at {n}");
            last = d;
        }
    }
}

#[cfg(test)]
mod own_list_tests {
    use super::*;

    const SRC: &str = include_str!("task.rs");

    /// The body of `fn <name>` up to the next top-level closing brace.
    fn body_of<'a>(src: &'a str, name: &str) -> &'a str {
        let start = src.find(&format!("fn {name}(")).expect("function present");
        let rest = &src[start..];
        let end = rest[1..].find("\n}\n").map_or(rest.len(), |e| e + 1);
        &rest[..end]
    }

    fn mentions_predicate(body: &str) -> bool {
        body.contains("NOT_ERASED_SQL")
    }

    fn non_test_source() -> &'static str {
        &SRC[..SRC.find("#[cfg(test)]\nmod own_list_tests").unwrap()]
    }

    #[test]
    fn self_cancel_label_never_starts_with_self_colon() {
        for name in ["echo", "self", "self:x", "a:b", ""] {
            let l = self_cancel_label(name);
            assert_eq!(l, format!("capability-self:{name}"));
            assert!(!l.starts_with("self:"));
            assert!(is_self_cancelled(Some(&l)));
        }
        // the erase marker of NOT_ERASED_SQL is the `self:` prefix; the self label must not match it
        assert!(NOT_ERASED_SQL.contains("left(cancelled_by, 5) = 'self:'"));
        assert!(!SELF_CANCEL_LABEL_PREFIX.starts_with("self:"));
    }

    #[test]
    fn is_self_cancelled_table() {
        for (v, want) in [
            (Some("capability-self:echo"), true),
            (Some("capability-self:"), true),
            (Some("capability:echo"), false),
            (Some("self:x"), false),
            (Some("capability-self"), false),
            (Some("capability-selfx:"), false),
            (Some(""), false),
            (None, false),
        ] {
            assert_eq!(is_self_cancelled(v), want, "{v:?}");
        }
    }

    #[test]
    fn not_erased_predicate_is_one_constant() {
        let text = "NOT (coalesce(cancelled_by = 'system:principal_erased' OR left(cancelled_by, 5) = 'self:', false) OR conversation_ref = 'erased:principal')";
        assert_eq!(NOT_ERASED_SQL, text);
        let src = non_test_source();
        assert_eq!(src.matches(text).count(), 1);
        for f in ["list_tasks_admin", "own_view"] {
            assert!(!body_of(src, f).contains("principal_erased"), "{f}");
        }
    }

    #[test]
    fn own_list_uses_the_predicate_and_the_admin_list_does_not() {
        let src = non_test_source();
        assert!(mentions_predicate(body_of(src, "own_list")));
        assert!(!mentions_predicate(body_of(src, "list_tasks_admin")));
        // positive control: a body without the predicate is flagged by the same helper
        assert!(!mentions_predicate("SELECT 1 FROM task WHERE capability = $1"));
    }

    #[test]
    fn own_list_status_clause_table() {
        let table = [
            ("running", OwnListStatus::Running, "status = 'running' AND deadline_at > now()"),
            ("completed", OwnListStatus::Completed, "status = 'completed'"),
            ("failed", OwnListStatus::Failed, "status = 'failed'"),
            ("cancelled", OwnListStatus::Cancelled, "status = 'cancelled'"),
            ("timed_out", OwnListStatus::TimedOut, "(status = 'timed_out' OR (status = 'running' AND deadline_at <= now()))"),
        ];
        for (name, v, clause) in table {
            assert_eq!(OwnListStatus::parse(name), Some(v));
            assert_eq!(v.as_str(), name);
            assert_eq!(v.clause(), clause);
        }
        for bad in ["", "Running", "TIMED_OUT", "timed-out", "pending", " running", "running "] {
            assert_eq!(OwnListStatus::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn own_list_binds_the_capability() {
        let body = body_of(non_test_source(), "own_list");
        assert!(body.contains("capability = $1"));
        assert!(body.contains("source = 'capability'"));
        assert!(body.contains(".bind(capability)"));
        assert!(body.contains("{NOT_ERASED_SQL}"));
        assert!(body.contains("status.map_or(\"TRUE\", OwnListStatus::clause)"));
        assert_eq!(body.matches("{}").count(), 1);
        assert_eq!(body.matches("format!").count(), 1);
    }
}

#[cfg(test)]
mod cancel_event_ctes_tests {
    use super::cancel_event_ctes;

    /// The text the batch sweeps embed, whitespace collapsed: the two CTEs of `timeout_overdue` with status `cancelled`, the hooks
    /// array at the named parameter, and nothing else.
    #[test]
    fn cancel_event_ctes_is_the_ev_and_ins_ctes_and_nothing_else() {
        let text = cancel_event_ctes(7).split_whitespace().collect::<Vec<_>>().join(" ");
        assert_eq!(
            text,
            "ev AS (SELECT id, gen_random_uuid() AS event_id FROM upd), ins AS ( \
             INSERT INTO task_event_outbox (event_id, task_id, principal, capability, status, occurred_at) \
             SELECT ev.event_id, upd.id, upd.principal, m.name, 'cancelled', upd.ended_at \
             FROM upd JOIN ev ON ev.id = upd.id JOIN capability_manifest m ON m.upstream IS NULL AND m.hooks && $7::text[] \
             WHERE upd.parent_task_id IS NULL)"
        );
    }
}
