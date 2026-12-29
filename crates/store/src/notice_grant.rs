//! Notice grants (docs/specs/2026-12-27-v2-capability-notices.md): a user's consent to receive short notices from one
//! capability in one conversation. This module owns the SQL. A row is active only while `expires_at > now()` on the
//! database clock; every read applies that test, so an expired row behaves as absent everywhere until the prune deletes it.
use anyhow::Context;
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// How long a grant lasts from the moment it is made or renewed. Documented, not configurable.
pub const NOTICE_GRANT_DAYS: i64 = 90;

/// An active grant as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub capability: String,
    pub channel_instance: String,
    pub conversation_ref: String,
    /// When the grant was made or last renewed.
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// What a `grant` call did to the pair's row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantKind {
    /// No active row existed (none, or an expired one).
    New,
    /// An active row for this same conversation was renewed.
    Renewed,
    /// An active row for another conversation was replaced.
    Moved,
}

/// Classify a grant from the previous row, if any: `(instance, conversation_ref, active)`. Pure.
pub fn classify(
    prev: Option<(&str, &str, bool)>,
    instance: &str,
    conversation_ref: &str,
) -> GrantKind {
    match prev {
        Some((i, r, true)) if i == instance && r == conversation_ref => GrantKind::Renewed,
        Some((_, _, true)) => GrantKind::Moved,
        _ => GrantKind::New,
    }
}

/// The principal is not active (disabled, erased or absent), so no grant was written. Returned inside the `anyhow` error of
/// [`grant`]; test for it with `downcast_ref`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrincipalInactive;

impl std::fmt::Display for PrincipalInactive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("notice_grant: principal is not active")
    }
}

impl std::error::Error for PrincipalInactive {}

/// Make or renew the grant for `(principal, capability)` with this conversation as destination, 90 days from the database
/// clock, and write one `notice_granted` audit row in the same transaction. Nothing is written for a principal that is not
/// active (the status is read `FOR SHARE` in the same transaction, so a concurrent erase waits): the error is [`PrincipalInactive`]. A per-pair advisory lock serialises two
/// grants for one pair (an absent row cannot be locked `FOR UPDATE`): each sees the other's committed row, the later
/// commit wins and neither fails.
pub async fn grant(
    pool: &PgPool,
    principal: Uuid,
    capability: &str,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<(GrantKind, DateTime<Utc>)> {
    let mut tx = pool.begin().await.context("notice_grant: begin")?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("notice_grant:{principal}:{capability}"))
        .execute(&mut *tx)
        .await
        .context("notice_grant: advisory lock")?;
    let status: Option<String> =
        sqlx::query_scalar(r#"SELECT status FROM "user" WHERE id = $1 FOR SHARE"#)
            .bind(principal)
            .fetch_optional(&mut *tx)
            .await
            .context("notice_grant: principal status")?;
    if status.as_deref() != Some("active") {
        return Err(PrincipalInactive.into());
    }
    let prev: Option<(String, String, bool)> = sqlx::query_as(
        "SELECT channel_instance, conversation_ref, expires_at > now() FROM notice_grant \
         WHERE principal = $1 AND capability = $2",
    )
    .bind(principal)
    .bind(capability)
    .fetch_optional(&mut *tx)
    .await
    .context("notice_grant: read previous")?;
    let kind = classify(
        prev.as_ref().map(|(i, r, a)| (i.as_str(), r.as_str(), *a)),
        instance,
        conversation_ref,
    );
    let expires_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO notice_grant (principal, capability, channel_instance, conversation_ref, created_at, expires_at) \
         VALUES ($1, $2, $3, $4, now(), now() + make_interval(days => $5)) \
         ON CONFLICT (principal, capability) DO UPDATE SET \
           channel_instance = EXCLUDED.channel_instance, conversation_ref = EXCLUDED.conversation_ref, \
           created_at = EXCLUDED.created_at, expires_at = EXCLUDED.expires_at \
         RETURNING expires_at",
    )
    .bind(principal)
    .bind(capability)
    .bind(instance)
    .bind(conversation_ref)
    .bind(NOTICE_GRANT_DAYS as i32)
    .fetch_one(&mut *tx)
    .await
    .context("notice_grant: upsert")?;
    crate::audit::insert_audit(
        &mut *tx,
        principal,
        "invoke",
        &format!("notice-grant:{capability}"),
        "allow",
        "notice_granted",
        Some("self"),
    )
    .await
    .context("notice_grant: audit")?;
    tx.commit().await.context("notice_grant: commit")?;
    Ok((kind, expires_at))
}

/// Delete the principal's grant for `capability` (`None`: every grant) and write one `notice_revoked` audit row per row
/// that was ACTIVE, in the same transaction, recording `via` (`"self"` for the chat command, `"api"` for the admin API).
/// Expired rows are deleted silently. Returns the names of the active rows.
pub async fn revoke(
    pool: &PgPool,
    principal: Uuid,
    capability: Option<&str>,
    via: &str,
) -> anyhow::Result<Vec<String>> {
    let mut tx = pool.begin().await.context("notice_grant revoke: begin")?;
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "DELETE FROM notice_grant WHERE principal = $1 AND ($2::text IS NULL OR capability = $2) \
         RETURNING capability, (expires_at > now()) AS active",
    )
    .bind(principal)
    .bind(capability)
    .fetch_all(&mut *tx)
    .await
    .context("notice_grant revoke: delete")?;
    let mut names: Vec<String> = rows
        .into_iter()
        .filter(|(_, active)| *active)
        .map(|(c, _)| c)
        .collect();
    names.sort();
    for name in &names {
        crate::audit::insert_audit(
            &mut *tx,
            principal,
            "invoke",
            &format!("notice-grant:{name}"),
            "allow",
            "notice_revoked",
            Some(via),
        )
        .await
        .context("notice_grant revoke: audit")?;
    }
    tx.commit().await.context("notice_grant revoke: commit")?;
    Ok(names)
}

/// The `(capability, channel_instance, conversation_ref, created_at, expires_at)` columns of a grant row.
type GrantRow = (String, String, String, DateTime<Utc>, DateTime<Utc>);

fn grant_from_row(
    (capability, channel_instance, conversation_ref, created_at, expires_at): GrantRow,
) -> Grant {
    Grant {
        capability,
        channel_instance,
        conversation_ref,
        created_at,
        expires_at,
    }
}

/// The principal's active grants, in capability-name order.
pub async fn list_active(pool: &PgPool, principal: Uuid) -> anyhow::Result<Vec<Grant>> {
    let rows: Vec<GrantRow> = sqlx::query_as(
        "SELECT capability, channel_instance, conversation_ref, created_at, expires_at FROM notice_grant \
         WHERE principal = $1 AND expires_at > now() ORDER BY capability",
    )
    .bind(principal)
    .fetch_all(pool)
    .await
    .context("notice_grant: list")?;
    Ok(rows.into_iter().map(grant_from_row).collect())
}

/// The destination `(channel_instance, conversation_ref)` of the pair's active grant, if any.
pub async fn active_destination(
    conn: &mut PgConnection,
    principal: Uuid,
    capability: &str,
) -> anyhow::Result<Option<(String, String)>> {
    sqlx::query_as(
        "SELECT channel_instance, conversation_ref FROM notice_grant \
         WHERE principal = $1 AND capability = $2 AND expires_at > now()",
    )
    .bind(principal)
    .bind(capability)
    .fetch_optional(&mut *conn)
    .await
    .context("notice_grant: active destination")
}

/// Whether the pair has an active grant for exactly this destination.
pub async fn matches(
    conn: &mut PgConnection,
    principal: Uuid,
    capability: &str,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM notice_grant WHERE principal = $1 AND capability = $2 \
         AND channel_instance = $3 AND conversation_ref = $4 AND expires_at > now())",
    )
    .bind(principal)
    .bind(capability)
    .bind(instance)
    .bind(conversation_ref)
    .fetch_one(&mut *conn)
    .await
    .context("notice_grant: matches")
}

/// Delete every expired row (no grace period). Returns how many.
pub async fn prune_expired(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM notice_grant WHERE expires_at <= now()")
            .execute(pool)
            .await
            .context("notice_grant: prune")?
            .rows_affected(),
    )
}

/// Erasure: every grant of one principal.
pub async fn delete_for_principal(conn: &mut PgConnection, principal: Uuid) -> anyhow::Result<u64> {
    Ok(sqlx::query("DELETE FROM notice_grant WHERE principal = $1")
        .bind(principal)
        .execute(&mut *conn)
        .await
        .context("notice_grant: delete for principal")?
        .rows_affected())
}

/// Erasure: every grant whose destination is this conversation.
pub async fn delete_for_conversation(
    conn: &mut PgConnection,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<u64> {
    Ok(sqlx::query(
        "DELETE FROM notice_grant WHERE channel_instance = $1 AND conversation_ref = $2",
    )
    .bind(instance)
    .bind(conversation_ref)
    .execute(&mut *conn)
    .await
    .context("notice_grant: delete for conversation")?
    .rows_affected())
}

/// Capability delete: every grant for this capability name.
pub async fn delete_for_capability(
    conn: &mut PgConnection,
    capability: &str,
) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM notice_grant WHERE capability = $1")
            .bind(capability)
            .execute(&mut *conn)
            .await
            .context("notice_grant: delete for capability")?
            .rows_affected(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_are_the_documented_values() {
        assert_eq!(NOTICE_GRANT_DAYS, 90);
    }

    #[test]
    fn grant_carries_created_at() {
        let c = "2026-01-02T03:04:05Z".parse().unwrap();
        let e = "2026-04-02T03:04:05Z".parse().unwrap();
        let g = grant_from_row(("echo".into(), "c1".into(), "r1".into(), c, e));
        assert_eq!((g.created_at, g.expires_at), (c, e));
        assert_eq!(g.capability, "echo");
    }

    #[test]
    fn classify_table() {
        assert_eq!(classify(None, "c1", "r1"), GrantKind::New);
        assert_eq!(
            classify(Some(("c1", "r1", false)), "c1", "r1"),
            GrantKind::New,
            "an expired row is as absent"
        );
        assert_eq!(
            classify(Some(("c1", "r1", true)), "c1", "r1"),
            GrantKind::Renewed
        );
        assert_eq!(
            classify(Some(("c2", "r1", true)), "c1", "r1"),
            GrantKind::Moved
        );
        assert_eq!(
            classify(Some(("c1", "r2", true)), "c1", "r1"),
            GrantKind::Moved
        );
    }
}
