//! `task_group` access (docs/specs/2026-10-30-v2-task-join.md 4.2-4.5): the join transaction, readiness, the group queries and
//! CAS leases, and the atomic group injection. Every state change is ONE conditional statement (or a `FOR UPDATE` read followed by
//! one) and every group transition is conditional on `status = 'open'`, so a stale worker is a no-op.

use crate::conversation::ConversationId;
use crate::task::TaskId;
use crate::PrincipalId;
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
    let joined = sqlx::query(
        "UPDATE task SET group_id = $1 \
         WHERE id = ANY($2) AND principal = $3 AND conversation_id = $4 AND group_id IS NULL \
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
         FROM task WHERE principal = $1 AND conversation_id = $2 AND id = ANY($3)",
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
