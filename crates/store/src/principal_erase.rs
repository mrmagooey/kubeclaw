//! #52: the non-conversation half of "erase everything held for one principal"
//! (docs/specs/2026-10-15-v2-deferred-adapter-issues.md S1.4 procedure steps 4, 5, 7, 8, 9). The user row is KEPT as a
//! disabled tombstone (D17) so a re-login resolves to it and is refused rather than re-provisioned.

use crate::{PrincipalId, ANONYMOUS_PRINCIPAL};
use sqlx::PgPool;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrincipalEraseCounts {
    pub native_identity_scrubbed: u64,
    pub schedules_removed: u64,
    pub tasks_scrubbed: u64,
    pub tasks_cancelled: u64,
    pub role_bindings_removed: u64,
    pub api_keys_removed: u64,
    pub link_codes_removed: u64,
    pub quota_buckets_removed: u64,
    pub group_memberships_removed: u64,
    /// True iff this call wrote the erase audit row (it does when any count above is non-zero). The caller writes its own
    /// row iff this is false.
    pub audited: bool,
}

#[derive(Debug)]
pub enum PrincipalEraseError {
    NotDisabled,
    NotFound,
    /// The anonymous principal or a service principal.
    Protected,
    Db(anyhow::Error),
}

impl From<sqlx::Error> for PrincipalEraseError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e.into())
    }
}

/// Erases the rows held for `user` that are not conversations, in ONE transaction. Idempotent: a re-run finds nothing
/// and returns all-zero counts (and writes no audit row). The caller has already disabled the user and owns the
/// conversation, service and secret steps.
pub async fn erase_principal_rows(
    pool: &PgPool,
    user: uuid::Uuid,
    actor: PrincipalId,
) -> Result<PrincipalEraseCounts, PrincipalEraseError> {
    if user == ANONYMOUS_PRINCIPAL {
        return Err(PrincipalEraseError::Protected);
    }
    let mut tx = pool.begin().await?;
    let row: Option<(String, String)> =
        sqlx::query_as(r#"SELECT status, kind FROM "user" WHERE id = $1 FOR UPDATE"#)
            .bind(user)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((status, kind)) = row else {
        return Err(PrincipalEraseError::NotFound);
    };
    if kind != "human" {
        return Err(PrincipalEraseError::Protected);
    }
    if status != "disabled" {
        return Err(PrincipalEraseError::NotDisabled);
    }
    let mut c = PrincipalEraseCounts::default();

    c.tasks_cancelled = sqlx::query(
        "UPDATE task SET status = 'cancelled', ended_at = now(), cancelled_by = 'system:principal_erased', \
                cancel_reason = 'cancelled' WHERE principal = $1 AND status = 'running'",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    c.tasks_scrubbed = sqlx::query(
        "UPDATE task SET description = '[erased]', \
                result_preview = CASE WHEN result_preview IS NULL THEN NULL ELSE '[erased]' END, \
                result_content = NULL, conversation_ref = 'erased:principal' \
         WHERE principal = $1 AND (description <> '[erased]' OR result_content IS NOT NULL OR conversation_ref <> 'erased:principal')",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    c.schedules_removed = sqlx::query("DELETE FROM schedule WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.api_keys_removed = sqlx::query("DELETE FROM admin_api_key WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.link_codes_removed = sqlx::query("DELETE FROM link_code WHERE requester_user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.quota_buckets_removed = sqlx::query("DELETE FROM quota_bucket WHERE principal = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.group_memberships_removed = sqlx::query("DELETE FROM group_member WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    c.role_bindings_removed = sqlx::query(
        "DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1::text",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    c.native_identity_scrubbed = sqlx::query(
        "UPDATE message m SET native_identity = NULL FROM conversation cv, identity i \
         WHERE m.conversation_id = cv.id AND i.user_id = $1 AND i.provider = 'channel:' || cv.channel_instance_id \
           AND i.subject = m.native_identity",
    )
    .bind(user)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(r#"UPDATE "user" SET email = NULL, password_hash = NULL WHERE id = $1"#)
        .bind(user)
        .execute(&mut *tx)
        .await?;
    // One audit row; the user's UUID only, never username or email. A no-op re-run writes none.
    if c != PrincipalEraseCounts::default() {
        c.audited = true;
        sqlx::query(
            "INSERT INTO authz_audit (principal, verb, resource, verdict, reason, via, created_at) \
             VALUES ($1, 'admin', $2, 'allow', $3, 'admin', now())",
        )
        .bind(actor.0)
        .bind(format!("user:{user}"))
        .bind(format!(
            "principal data erased: native_identity_scrubbed={} schedules_removed={} tasks_scrubbed={} tasks_cancelled={} \
             role_bindings_removed={} api_keys_removed={} link_codes_removed={} quota_buckets_removed={} group_memberships_removed={}",
            c.native_identity_scrubbed, c.schedules_removed, c.tasks_scrubbed, c.tasks_cancelled,
            c.role_bindings_removed, c.api_keys_removed, c.link_codes_removed, c.quota_buckets_removed,
            c.group_memberships_removed
        ))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(c)
}
