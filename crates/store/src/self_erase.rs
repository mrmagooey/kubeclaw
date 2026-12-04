//! The pending confirmation of a user's self-erasure (docs/specs/2026-12-01-v2-data-governance.md 5, 8.1, 8.3, 8.4): one row per
//! `(principal, channel instance, conversation_ref)`, created by `/forget-me`, consumed by the confirmation. Holds no content.

use sqlx::PgPool;
use uuid::Uuid;

/// How long a `/forget-me` stays confirmable.
pub const CONFIRM_WINDOW_SECS: i64 = 120;

/// Creates the pending row, or refreshes it (a second request restarts the window): `expires_at = now() + ttl_secs`.
pub async fn upsert(
    pool: &PgPool,
    principal: Uuid,
    instance: &str,
    conversation_ref: &str,
    ttl_secs: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO self_erase_request (principal, channel_instance_id, conversation_ref, created_at, expires_at) \
         VALUES ($1, $2, $3, now(), now() + make_interval(secs => $4)) \
         ON CONFLICT (principal, channel_instance_id, conversation_ref) \
         DO UPDATE SET created_at = now(), expires_at = now() + make_interval(secs => $4)",
    )
    .bind(principal)
    .bind(instance)
    .bind(conversation_ref)
    .bind(ttl_secs as f64)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether an UNEXPIRED row exists (the database clock). Does not consume it.
pub async fn pending(
    pool: &PgPool,
    principal: Uuid,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM self_erase_request \
                        WHERE principal = $1 AND channel_instance_id = $2 AND conversation_ref = $3 AND expires_at > now())",
    )
    .bind(principal)
    .bind(instance)
    .bind(conversation_ref)
    .fetch_one(pool)
    .await?)
}

/// Single use: deletes the unexpired row and returns true; false when there is none (never created, already used, or expired).
pub async fn consume(
    pool: &PgPool,
    principal: Uuid,
    instance: &str,
    conversation_ref: &str,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "DELETE FROM self_erase_request WHERE principal = $1 AND channel_instance_id = $2 AND conversation_ref = $3 AND expires_at > now()",
    )
    .bind(principal)
    .bind(instance)
    .bind(conversation_ref)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Deletes expired rows (the hourly pruner); returns how many.
pub async fn prune(pool: &PgPool) -> anyhow::Result<u64> {
    Ok(
        sqlx::query("DELETE FROM self_erase_request WHERE expires_at <= now()")
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// Users whose self-erase was confirmed (an `authz_audit` row `self-erase confirmed`, via `self`, written before the disable) but
/// never finished: still `disabled` and `erased_at IS NULL`. The coordinator re-runs the (idempotent) erase for them at startup.
/// A user an operator re-enabled and disabled again later is not matched: the disable of the confirmed erase happens within seconds
/// of the marker, so `status_changed_at` must be within ten minutes of it. Humans only, oldest first, at most `limit`.
pub async fn unfinished(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<Uuid>> {
    unfinished_where(pool, None, limit).await
}

/// [`unfinished`] for one user: whether the resume must still erase them (marker, still disabled, not erased), asked again right before
/// the erase so a user re-enabled since the listing is skipped.
pub async fn is_unfinished(pool: &PgPool, user: Uuid) -> anyhow::Result<bool> {
    Ok(!unfinished_where(pool, Some(user), 1).await?.is_empty())
}

async fn unfinished_where(
    pool: &PgPool,
    only: Option<Uuid>,
    limit: i64,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        r#"SELECT u.id FROM "user" u
           JOIN LATERAL (SELECT max(a.created_at) AS at FROM authz_audit a
                          WHERE a.principal = u.id AND a.via = 'self' AND a.reason = 'self-erase confirmed') m ON m.at IS NOT NULL
           WHERE u.status = 'disabled' AND u.erased_at IS NULL AND u.kind = 'human' AND ($2::uuid IS NULL OR u.id = $2)
             AND u.status_changed_at >= m.at AND u.status_changed_at <= m.at + interval '10 minutes'
           ORDER BY m.at, u.id LIMIT $1"#,
    )
    .bind(limit)
    .bind(only)
    .fetch_all(pool)
    .await?)
}
