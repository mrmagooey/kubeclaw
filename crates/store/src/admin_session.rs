//! Admin sessions as rows (HA-D19): a restart no longer logs anyone out and every replica sees the same sessions. The token is a bearer
//! secret, so only its SHA-256 digest is stored; lookup is by primary key on the digest. Times come from the database clock.

use chrono::{DateTime, Utc};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;

/// A live session row.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SessionRow {
    pub principal: Uuid,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// The stored key of a token: the raw 32-byte SHA-256 digest.
pub fn token_hash(token: &str) -> Vec<u8> {
    Sha256::digest(token.as_bytes()).to_vec()
}

/// Insert a session expiring `ttl_secs` from now; `issued_at` is the database's `now()`.
pub async fn issue(
    pool: &PgPool,
    token_hash: &[u8],
    principal: Uuid,
    ttl_secs: i64,
) -> sqlx::Result<SessionRow> {
    sqlx::query_as(
        "INSERT INTO admin_session (token_hash, principal, issued_at, expires_at) \
         VALUES ($1, $2, now(), now() + make_interval(secs => $3::double precision)) \
         RETURNING principal, issued_at, expires_at",
    )
    .bind(token_hash)
    .bind(principal)
    .bind(ttl_secs as f64)
    .fetch_one(pool)
    .await
}

/// The unexpired session for a token digest, if any.
pub async fn lookup(pool: &PgPool, token_hash: &[u8]) -> sqlx::Result<Option<SessionRow>> {
    sqlx::query_as(
        "SELECT principal, issued_at, expires_at FROM admin_session \
         WHERE token_hash = $1 AND expires_at > now()",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await
}

/// Delete a session; `false` when there was none.
pub async fn revoke(pool: &PgPool, token_hash: &[u8]) -> sqlx::Result<bool> {
    let r = sqlx::query("DELETE FROM admin_session WHERE token_hash = $1")
        .bind(token_hash)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() > 0)
}

/// Delete every expired session; returns how many.
pub async fn prune_expired(pool: &PgPool) -> sqlx::Result<u64> {
    let r = sqlx::query("DELETE FROM admin_session WHERE expires_at <= now()")
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}
