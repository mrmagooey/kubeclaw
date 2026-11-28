//! Conversation roster storage (docs/specs/2026-11-27-v2-activity.md section 10, errata E12-E15).

use anyhow::Context;
use sqlx::PgPool;
use std::collections::HashSet;

/// Outcome of [`replace_roster`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RosterReplace {
    /// The rows were replaced; `members` is the number inserted.
    Replaced { conversation_id: uuid::Uuid, members: u64 },
    /// No conversation `(instance, conversation_ref)`; nothing was created.
    NoConversation,
    /// The conversation is not a GROUP (kind 1 or unknown); nothing changed.
    NotGroup,
}

/// Replaces a GROUP conversation's member rows in ONE transaction: locks the conversation `FOR NO KEY UPDATE` (an erase takes
/// `FOR UPDATE`, so they serialize), requires `kind = 2`, deletes its rows, inserts `principals` (only users with `erased_at IS NULL`,
/// kind `human`, and not the anonymous principal) with `reported_at = now()`, and stamps `conversation.roster_reported_at = now()`.
pub async fn replace_roster(
    pool: &PgPool,
    instance: &str,
    conversation_ref: &str,
    principals: &[uuid::Uuid],
) -> anyhow::Result<RosterReplace> {
    let mut tx = pool.begin().await.context("replace_roster: begin")?;
    let row: Option<(uuid::Uuid, Option<i16>)> = sqlx::query_as(
        "SELECT id, kind FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2 FOR NO KEY UPDATE",
    )
    .bind(instance)
    .bind(conversation_ref)
    .fetch_optional(&mut *tx)
    .await
    .context("replace_roster: lock conversation")?;
    let Some((conversation_id, kind)) = row else {
        return Ok(RosterReplace::NoConversation);
    };
    if kind != Some(2) {
        return Ok(RosterReplace::NotGroup);
    }
    sqlx::query("DELETE FROM conversation_member WHERE conversation_id = $1")
        .bind(conversation_id)
        .execute(&mut *tx)
        .await
        .context("replace_roster: delete")?;
    let members = sqlx::query(
        r#"INSERT INTO conversation_member (conversation_id, principal, reported_at)
           SELECT $1, u.id, now() FROM "user" u
           WHERE u.id = ANY($2) AND u.erased_at IS NULL AND u.kind = 'human' AND u.id <> $3"#,
    )
    .bind(conversation_id)
    .bind(principals)
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .execute(&mut *tx)
    .await
    .context("replace_roster: insert")?
    .rows_affected();
    sqlx::query("UPDATE conversation SET roster_reported_at = now() WHERE id = $1")
        .bind(conversation_id)
        .execute(&mut *tx)
        .await
        .context("replace_roster: stamp")?;
    tx.commit().await.context("replace_roster: commit")?;
    Ok(RosterReplace::Replaced { conversation_id, members })
}

/// Conversations `principal` has a row in whose roster was reported within `max_age_secs` (judged by the database clock), on an
/// instance that is currently `group_policy = 'members'` with an `adapter_attested` manifest.
pub async fn member_conversations(
    pool: &PgPool,
    principal: uuid::Uuid,
    max_age_secs: i64,
) -> anyhow::Result<HashSet<uuid::Uuid>> {
    let rows: Vec<uuid::Uuid> = sqlx::query_scalar(
        "SELECT m.conversation_id FROM conversation_member m \
         JOIN conversation c ON c.id = m.conversation_id \
         JOIN channel_instance i ON i.id = c.channel_instance_id \
         JOIN channel_manifest f ON f.type = i.type \
         WHERE m.principal = $1 AND i.group_policy = 'members' AND f.verification = 'adapter_attested' \
           AND c.roster_reported_at IS NOT NULL AND c.roster_reported_at >= now() - make_interval(secs => $2)",
    )
    .bind(principal)
    .bind(max_age_secs as f64)
    .fetch_all(pool)
    .await
    .context("member_conversations")?;
    Ok(rows.into_iter().collect())
}
