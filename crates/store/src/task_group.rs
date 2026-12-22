//! `task_group` access (docs/specs/2026-10-30-v2-task-join.md 4.2-4.5): the join transaction, readiness, the group queries and
//! CAS leases, and the atomic group injection. Every state change is ONE conditional statement (or a `FOR UPDATE` read followed by
//! one) and every group transition is conditional on `status = 'open'`, so a stale worker is a no-op.

use crate::conversation::ConversationId;
use crate::task::TaskId;
use crate::PrincipalId;
use chrono::{DateTime, Utc};
use sqlx::PgPool;

pub const GROUP_MIN_TASKS: usize = 2;
pub const GROUP_MAX_TASKS: usize = 20;
pub const GROUP_DEFAULT_WAIT_SECS: i64 = 3600;
pub const GROUP_MIN_WAIT_SECS: i64 = 60;
pub const GROUP_MAX_WAIT_SECS: i64 = 86400;

/// Why a join was refused, for the FIRST failing id in argument order (the coordinator renders the text).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinRefusal {
    /// No row owned by the caller in this conversation (another principal's, another conversation's and a missing id look alike).
    NoSuchTask,
    AlreadyGrouped,
    Delivered,
    Undeliverable,
    Refused,
    /// `delivery_status = 'pending'` with `next_attempt_at > now()`: leased by a delivery attempt or backing off.
    InProgress,
    /// The race resolved between the UPDATE and the classification read; the read never invents a reason.
    Retry,
}

#[derive(Debug, PartialEq, Eq)]
pub enum JoinOutcome {
    Joined { group: uuid::Uuid },
    Refused { id: TaskId, reason: JoinRefusal },
}

/// Groups `ids` (2..=20, the caller's, in `conversation`) under a new `task_group` (spec 4.3). One transaction: insert the group,
/// ONE conditional UPDATE assigns membership, and `rows_affected` must equal `ids.len()`; otherwise the transaction rolls back (the
/// group row never exists) and the first failing id is classified from a fresh read. Race safety is structural: the UPDATE and
/// `task::lease_delivery` (whose CAS carries `group_id IS NULL`) lock the same row, so exactly one wins.
pub async fn join_group(
    pool: &PgPool,
    principal: PrincipalId,
    channel_instance: &str,
    conversation_ref: &str,
    conversation: ConversationId,
    ids: &[TaskId],
    wait_secs: i64,
) -> anyhow::Result<JoinOutcome> {
    anyhow::ensure!(
        (GROUP_MIN_TASKS..=GROUP_MAX_TASKS).contains(&ids.len()),
        "a task group holds {GROUP_MIN_TASKS} to {GROUP_MAX_TASKS} tasks, not {}",
        ids.len()
    );
    anyhow::ensure!(
        (GROUP_MIN_WAIT_SECS..=GROUP_MAX_WAIT_SECS).contains(&wait_secs),
        "a group waits {GROUP_MIN_WAIT_SECS} to {GROUP_MAX_WAIT_SECS} seconds, not {wait_secs}"
    );
    let uuids: Vec<uuid::Uuid> = ids.iter().map(|i| i.0).collect();
    let mut tx = pool.begin().await?;
    let group: uuid::Uuid = sqlx::query_scalar(
        "INSERT INTO task_group (principal, conversation_id, channel_instance_id, conversation_ref, size, wait_until) \
         VALUES ($1, $2, $3, $4, $5, now() + $6::bigint * interval '1 second') RETURNING id",
    )
    .bind(principal.0)
    .bind(conversation.0)
    .bind(channel_instance)
    .bind(conversation_ref)
    .bind(ids.len() as i16)
    .bind(wait_secs)
    .fetch_one(&mut *tx)
    .await?;
    // Lock the candidate rows in id order first: two overlapping joins naming the same ids in different orders would otherwise
    // take the UPDATE's row locks in argument order and deadlock (40P01).
    sqlx::query("SELECT id FROM task WHERE id = ANY($1) AND parent_task_id IS NULL ORDER BY id FOR UPDATE")
        .bind(&uuids)
        .fetch_all(&mut *tx)
        .await?;
    let joined = sqlx::query(
        "UPDATE task SET group_id = $1 \
         WHERE id = ANY($2) AND principal = $3 AND conversation_id = $4 AND group_id IS NULL \
           AND parent_task_id IS NULL \
           AND delivery_status IN ('none', 'pending') \
           AND (next_attempt_at IS NULL OR next_attempt_at <= now())",
    )
    .bind(group)
    .bind(&uuids)
    .bind(principal.0)
    .bind(conversation.0)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if joined as usize == ids.len() {
        tx.commit().await?;
        return Ok(JoinOutcome::Joined { group });
    }
    tx.rollback().await?;
    let (id, reason) = classify(pool, principal, conversation, ids).await?;
    Ok(JoinOutcome::Refused { id, reason })
}

/// Walks `ids` in argument order and returns the first that (a) has no row for `(principal, conversation)`, (b) is grouped,
/// (c) is delivered / undeliverable / refused, (d) is pending with a future `next_attempt_at`. None of them: `Retry` on the first id.
async fn classify(
    pool: &PgPool,
    principal: PrincipalId,
    conversation: ConversationId,
    ids: &[TaskId],
) -> anyhow::Result<(TaskId, JoinRefusal)> {
    let uuids: Vec<uuid::Uuid> = ids.iter().map(|i| i.0).collect();
    let rows: Vec<(uuid::Uuid, Option<uuid::Uuid>, String, bool)> = sqlx::query_as(
        "SELECT id, group_id, delivery_status, COALESCE(next_attempt_at > now(), false) \
         FROM task WHERE principal = $1 AND conversation_id = $2 AND id = ANY($3) AND parent_task_id IS NULL",
    )
    .bind(principal.0)
    .bind(conversation.0)
    .bind(&uuids)
    .fetch_all(pool)
    .await?;
    for id in ids {
        let Some((_, group, delivery, backing_off)) = rows.iter().find(|r| r.0 == id.0) else {
            return Ok((*id, JoinRefusal::NoSuchTask));
        };
        if group.is_some() {
            return Ok((*id, JoinRefusal::AlreadyGrouped));
        }
        match delivery.as_str() {
            "delivered" => return Ok((*id, JoinRefusal::Delivered)),
            "undeliverable" => return Ok((*id, JoinRefusal::Undeliverable)),
            "refused" => return Ok((*id, JoinRefusal::Refused)),
            "pending" if *backing_off => return Ok((*id, JoinRefusal::InProgress)),
            _ => {}
        }
    }
    Ok((ids[0], JoinRefusal::Retry))
}

#[derive(sqlx::FromRow, Debug, Clone)]
pub struct GroupRow {
    pub id: uuid::Uuid,
    pub principal: uuid::Uuid,
    pub conversation_id: uuid::Uuid,
    pub channel_instance_id: String,
    pub conversation_ref: String,
    pub size: i16,
    pub wait_until: DateTime<Utc>,
    pub ready_at: Option<DateTime<Utc>>,
    pub status: String,
    pub delivery_attempts: i32,
    pub next_attempt_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

const GROUP_COLS: &str = "id, principal, conversation_id, channel_instance_id, conversation_ref, size, wait_until, ready_at, \
                          status, delivery_attempts, next_attempt_at, created_at";

pub async fn get_group(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<Option<GroupRow>> {
    Ok(sqlx::query_as(&format!("SELECT {GROUP_COLS} FROM task_group WHERE id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?)
}

/// The group's members, METADATA ONLY (`result_content` selected as NULL), oldest first. "Included" members are the ones with
/// `delivery_status = 'pending'`; "cancelled" ones have `status = 'cancelled'`.
pub async fn group_members(pool: &PgPool, group: uuid::Uuid) -> anyhow::Result<Vec<crate::task::TaskRow>> {
    let raw: Vec<crate::task::TaskRowRaw> = sqlx::query_as(&format!(
        "SELECT {} FROM task WHERE group_id = $1 ORDER BY created_at, id",
        crate::task::cols_without_content()
    ))
    .bind(group)
    .fetch_all(pool)
    .await?;
    crate::task::rows(raw)
}

/// Readiness and detach (spec 4.4). Selects open, unready groups whose members are all terminal or whose `wait_until` has passed
/// (`FOR UPDATE SKIP LOCKED`, so two workers never ready one group); for each: `ready_at = next_attempt_at = now()`, then ONE
/// detach UPDATE `group_id = NULL WHERE group_id = $g AND status = 'running'`. The detach is filtered on `status = 'running'` and a
/// completion locks the task row, so a member completing concurrently either completes first and stays grouped or is detached and
/// delivers alone later; it can never be both. One transaction per batch. Returns the ids made ready.
pub async fn mark_ready_groups(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<uuid::Uuid>> {
    let mut tx = pool.begin().await?;
    let due: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT g.id FROM task_group g \
         WHERE g.status = 'open' AND g.ready_at IS NULL \
           AND (g.wait_until <= now() \
                OR NOT EXISTS (SELECT 1 FROM task t WHERE t.group_id = g.id AND t.status = 'running')) \
         ORDER BY g.wait_until, g.id LIMIT $1 FOR UPDATE OF g SKIP LOCKED",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    let mut made_ready = Vec::with_capacity(due.len());
    for id in due {
        let flipped = sqlx::query(
            "UPDATE task_group SET ready_at = now(), next_attempt_at = now() WHERE id = $1 AND ready_at IS NULL",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if flipped == 1 {
            sqlx::query("UPDATE task SET group_id = NULL WHERE group_id = $1 AND status = 'running'")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            made_ready.push(id);
        }
    }
    tx.commit().await?;
    Ok(made_ready)
}

/// Ready groups whose lease or backoff has run out, oldest ready first. `me` filters as `task::pending_deliveries` does (active mode:
/// only groups whose instance's current session is on `me` or nowhere; `None`: every due group).
pub async fn due_groups(pool: &PgPool, limit: i64, me: Option<uuid::Uuid>) -> anyhow::Result<Vec<GroupRow>> {
    let current = crate::channel_session::effective_sql("cs.instance", "task_group.channel_instance_id", "NULL::uuid");
    Ok(sqlx::query_as(&format!(
        "SELECT {GROUP_COLS} FROM task_group \
         WHERE status = 'open' AND ready_at IS NOT NULL AND next_attempt_at <= now() \
           AND ($2::uuid IS NULL OR COALESCE({current}, $2) = $2) \
         ORDER BY ready_at, id LIMIT $1"
    ))
    .bind(limit)
    .bind(me)
    .fetch_all(pool)
    .await?)
}

/// One failed attempt: `delivery_attempts += 1`, `next_attempt_at` backs off exactly like a row (`task::delivery_backoff_secs`).
/// `None` = the group is no longer open (someone else finished it).
pub async fn defer_group(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<Option<i32>> {
    defer_group_where(pool, id, false).await
}

/// [`defer_group`] of a group that is STILL due (`next_attempt_at <= now()`), a compare-and-set (see `task::defer_delivery_if_due`):
/// several replicas reading one due group count one attempt. `None` = not open or not due any more.
pub async fn defer_group_if_due(pool: &PgPool, id: uuid::Uuid) -> anyhow::Result<Option<i32>> {
    defer_group_where(pool, id, true).await
}

async fn defer_group_where(pool: &PgPool, id: uuid::Uuid, only_due: bool) -> anyhow::Result<Option<i32>> {
    let mut tx = pool.begin().await?;
    let attempts: Option<i32> = sqlx::query_scalar(
        "SELECT delivery_attempts FROM task_group WHERE id = $1 AND status = 'open' \
         AND (NOT $2 OR next_attempt_at <= now()) FOR UPDATE",
    )
    .bind(id)
    .bind(only_due)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(before) = attempts else {
        return Ok(None);
    };
    sqlx::query(
        "UPDATE task_group SET delivery_attempts = delivery_attempts + 1, \
                next_attempt_at = now() + $2::bigint * interval '1 second' WHERE id = $1",
    )
    .bind(id)
    .bind(crate::task::delivery_backoff_secs(before))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(before + 1))
}

/// The lease of a follow-up that was just STARTED (not an attempt). A compare-and-set on a group that is still due, so a worker
/// holding a stale batch cannot lease a group another worker already leased.
pub async fn lease_group(pool: &PgPool, id: uuid::Uuid, secs: i64) -> anyhow::Result<bool> {
    Ok(sqlx::query(
        "UPDATE task_group SET next_attempt_at = now() + $2::bigint * interval '1 second' \
         WHERE id = $1 AND status = 'open' AND ready_at IS NOT NULL AND next_attempt_at <= now()",
    )
    .bind(id)
    .bind(secs)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

/// Ends an OPEN, READY group as `empty`, `refused` or `undeliverable`; true iff this call ended it (an unready group is a no-op).
pub async fn end_group(pool: &PgPool, id: uuid::Uuid, status: &str) -> anyhow::Result<bool> {
    anyhow::ensure!(
        matches!(status, "empty" | "refused" | "undeliverable"),
        "end_group takes empty, refused or undeliverable, not {status:?}"
    );
    Ok(sqlx::query("UPDATE task_group SET status = $2 WHERE id = $1 AND status = 'open' AND ready_at IS NOT NULL")
        .bind(id)
        .bind(status)
        .execute(pool)
        .await?
        .rows_affected()
        == 1)
}

use crate::task::{InjectOutcome, OutputFlip};
use crate::text::{contains_nul, scrub_nul};

/// Whether the group exists with `status = 'delivered'` (safety net of a resumed group follow-up).
pub async fn is_delivered(pool: &PgPool, group: uuid::Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM task_group WHERE id = $1 AND status = 'delivered')")
        .bind(group)
        .fetch_one(pool)
        .await?)
}

/// The group's delivery (spec 4.6 item 5; Ruling 1: one Tool row per result). ONE transaction:
/// 1. for each member in order, `inject_result`'s flip plus `group_id = $g` must return a row;
/// 2. the group flips `open -> delivered` and must affect one row;
/// 3. the assistant row, then one `tool` row per entry of `tool_contents` (NUL-scrubbed, `prompt_tokens` NULL);
/// 4. ONE `bind_attachments` of `bind_shas` (distinct, in order) to the assistant row.
/// Any mismatch drops the transaction (rolled back) and returns `AlreadyHandled`, which has the two meanings of `inject_result`'s,
/// now for the whole group: nothing is cleared, nothing is bound, no message row exists.
#[allow(clippy::too_many_arguments)] // the spec adds `turn` to the existing seven
pub async fn inject_group_results(
    pool: &PgPool,
    group: uuid::Uuid,
    conversation: ConversationId,
    members: &[(TaskId, Option<OutputFlip<'_>>)],
    bind_shas: &[String],
    assistant_content: &serde_json::Value,
    tool_contents: &[serde_json::Value],
    turn: Option<crate::turn::TurnLink>,
) -> anyhow::Result<InjectOutcome> {
    anyhow::ensure!(!members.is_empty(), "a group injection needs at least one member");
    anyhow::ensure!(tool_contents.len() == members.len(), "one tool row per member");
    anyhow::ensure!(
        assistant_content.as_array().is_some_and(|a| a.len() == members.len()),
        "the assistant row carries one tool_use block per member"
    );
    let mut tx = pool.begin().await?;
    // Lock order matches `erase_core` (conversation, then tasks): a concurrent erase either finishes first (the row is gone, nothing
    // flips) or waits for us. Without it the later message INSERT's KEY SHARE on the conversation can deadlock against the erase.
    let live: Option<i32> = sqlx::query_scalar("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE")
        .bind(conversation.0)
        .fetch_optional(&mut *tx)
        .await?;
    if live.is_none() {
        return Ok(InjectOutcome::AlreadyHandled);
    }
    let mut instance: Option<String> = None;
    for (id, output) in members {
        let flipped: Option<String> = sqlx::query_scalar(
            "UPDATE task SET delivery_status = 'delivered', delivered_at = now(), result_content = NULL, \
                    output_sha256 = NULL, output_size = NULL \
             WHERE id = $1 AND delivery_status = 'pending' AND conversation_id = $2 AND group_id = $3 \
               AND output_sha256 IS NOT DISTINCT FROM $4 \
             RETURNING channel_instance_id",
        )
        .bind(id.0)
        .bind(conversation.0)
        .bind(group)
        .bind(output.map(|o| o.sha256))
        .fetch_optional(&mut *tx)
        .await?;
        let Some(channel_instance_id) = flipped else {
            return Ok(InjectOutcome::AlreadyHandled);
        };
        instance.get_or_insert(channel_instance_id);
    }
    // `members` must be the group's whole pending set; a leftover would be orphaned by the group flip below.
    let orphans: i64 = sqlx::query_scalar("SELECT count(*) FROM task WHERE group_id = $1 AND delivery_status = 'pending'")
        .bind(group)
        .fetch_one(&mut *tx)
        .await?;
    anyhow::ensure!(orphans == 0, "group injection left {orphans} pending member(s) behind");
    let group_flip = sqlx::query("UPDATE task_group SET status = 'delivered' WHERE id = $1 AND status = 'open'")
        .bind(group)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if group_flip != 1 {
        return Ok(InjectOutcome::AlreadyHandled);
    }
    // NUL bytes are scrubbed exactly as `inject_result` does (Postgres text cannot hold them).
    let prepared = |role: &'static str, content: &serde_json::Value| {
        let mut owned = content.clone();
        if contains_nul(&owned) {
            scrub_nul(&mut owned);
        }
        (role, owned)
    };
    let mut rows = vec![prepared("assistant", assistant_content)];
    rows.extend(tool_contents.iter().map(|c| prepared("tool", c)));
    let mut ids = Vec::with_capacity(rows.len());
    for (role, content) in rows {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO message (conversation_id, role, content, prompt_tokens) VALUES ($1, $2, $3, NULL) RETURNING id",
        )
        .bind(conversation.0)
        .bind(role)
        .bind(&content)
        .fetch_one(&mut *tx)
        .await?;
        ids.push(id);
    }
    // Distinct shas only (identical bytes are one blob and one `ord`), order preserved.
    let mut shas: Vec<String> = Vec::with_capacity(bind_shas.len());
    for s in bind_shas {
        if !shas.contains(s) {
            shas.push(s.clone());
        }
    }
    if !shas.is_empty() {
        let instance = instance.expect("at least one member flipped");
        crate::attachment::bind_attachments(&mut tx, ids[0], &instance, &shas).await?;
    }
    // docs/specs/2026-12-01-v2-turn-resume.md section 6 item 3: the turn's resume record, in the same transaction (nothing on `AlreadyHandled`).
    if let Some(turn) = turn {
        let fence = turn.fence();
        crate::turn::merge_resume(
            &mut *tx,
            &fence,
            &crate::turn::ResumePatch {
                phase: Some(crate::turn::ResumePhase::Input),
                input_last_id: ids.last().copied(),
                task_ids: Some(members.iter().map(|(t, _)| t.0).collect()),
                group_id: Some(group),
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
