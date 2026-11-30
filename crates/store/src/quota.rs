//! `quota_bucket` access: the token-bucket transactions behind the coordinator's `quota` module (architecture spec §4.4,
//! M2a spec §7). The decisions (refill math, the anonymous fail-closed rule, retry-after) stay in the coordinator; this
//! module owns the SQL, the transactions and their lock order.

use sqlx::{PgPool, Postgres, Transaction};

/// One bucket as `check_and_consume` loads it: (tokens, capacity, refill_per_second, seconds since `updated_at`).
pub type BucketRow = (f64, f64, f64, f64);

/// What `check_and_consume` writes after its decision: each `Some` is the bucket's new token count. `decide` returns
/// `Option<BucketWrites>`; `None` rolls back. A channel write requires a `channel_instance`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BucketWrites {
    pub principal: Option<f64>,
    pub channel: Option<f64>,
}

/// Which row shape a `quota_bucket` admin call targets (S3-T1): the principal-keyed half or the channel-keyed half of
/// the same table. Owns its data because every admin call site builds this from a request body it does not otherwise
/// keep alive.
#[derive(Debug, Clone)]
pub enum BucketSubject {
    Principal(uuid::Uuid),
    Channel(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutBucketOutcome {
    Created,
    Updated,
}

async fn load_and_lock_principal_bucket(
    tx: &mut Transaction<'_, Postgres>,
    principal: uuid::Uuid,
    kind: &str,
) -> anyhow::Result<Option<BucketRow>> {
    let row: Option<BucketRow> = sqlx::query_as(
        r#"SELECT tokens::float8, capacity::float8, refill_per_second::float8,
                  extract(epoch from (now() - updated_at))::float8
           FROM quota_bucket
           WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL
           FOR UPDATE"#,
    )
    .bind(principal)
    .bind(kind)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn load_and_lock_channel_bucket(
    tx: &mut Transaction<'_, Postgres>,
    channel_instance: &str,
    kind: &str,
) -> anyhow::Result<Option<BucketRow>> {
    let row: Option<BucketRow> = sqlx::query_as(
        r#"SELECT tokens::float8, capacity::float8, refill_per_second::float8,
                  extract(epoch from (now() - updated_at))::float8
           FROM quota_bucket
           WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL
           FOR UPDATE"#,
    )
    .bind(channel_instance)
    .bind(kind)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(row)
}

async fn consume_principal_bucket(
    tx: &mut Transaction<'_, Postgres>,
    principal: uuid::Uuid,
    kind: &str,
    new_tokens: f64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE quota_bucket SET tokens = $1::float8::numeric, updated_at = now() \
         WHERE principal = $2 AND kind = $3 AND channel_instance_id IS NULL",
    )
    .bind(new_tokens)
    .bind(principal)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

async fn consume_channel_bucket(
    tx: &mut Transaction<'_, Postgres>,
    channel_instance: &str,
    kind: &str,
    new_tokens: f64,
) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE quota_bucket SET tokens = $1::float8::numeric, updated_at = now() \
         WHERE channel_instance_id = $2 AND kind = $3 AND principal IS NULL",
    )
    .bind(new_tokens)
    .bind(channel_instance)
    .bind(kind)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// One check-and-consume transaction: locks the principal's bucket, then (if `channel_instance` is given) the
/// channel's bucket for `kind` (`SELECT ... FOR UPDATE`, in that order), hands both rows to `decide`, and then either
/// rolls back (`decide` returned no writes) or writes the principal's new token count, then the channel's, and commits.
/// Either both buckets are consumed or neither is. Returns `decide`'s value.
pub async fn check_and_consume<T>(
    pool: &PgPool,
    principal: uuid::Uuid,
    channel_instance: Option<&str>,
    kind: &str,
    decide: impl FnOnce(Option<BucketRow>, Option<BucketRow>) -> (T, Option<BucketWrites>),
) -> anyhow::Result<T> {
    let mut tx = pool.begin().await?;

    let principal_bucket = load_and_lock_principal_bucket(&mut tx, principal, kind).await?;
    let channel_bucket = match channel_instance {
        Some(ci) => load_and_lock_channel_bucket(&mut tx, ci, kind).await?,
        None => None,
    };

    let (decision, writes) = decide(principal_bucket, channel_bucket);
    let Some(writes) = writes else {
        tx.rollback().await?;
        return Ok(decision);
    };

    if let Some(nt) = writes.principal {
        consume_principal_bucket(&mut tx, principal, kind, nt).await?;
    }
    if let Some(nt) = writes.channel {
        let Some(ci) = channel_instance else {
            // The tx rolls back on drop.
            anyhow::bail!("channel_new implies channel_instance was Some");
        };
        consume_channel_bucket(&mut tx, ci, kind, nt).await?;
    }
    tx.commit().await?;
    Ok(decision)
}

/// Insert-if-absent for a principal's bucket: creates it full with the given values, and NEVER touches an existing row
/// (operator-tuned values survive). Race-safe on its own (`ON CONFLICT DO NOTHING` against the partial unique index).
/// Returns whether a row was inserted.
pub async fn ensure_principal_bucket(
    pool: &PgPool,
    principal: uuid::Uuid,
    kind: &str,
    capacity: f64,
    refill_per_second: f64,
) -> anyhow::Result<bool> {
    let res = sqlx::query(
        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) \
         VALUES ($1, $2, $3::float8::numeric, $3::float8::numeric, $4::float8::numeric) \
         ON CONFLICT DO NOTHING",
    )
    .bind(principal)
    .bind(kind)
    .bind(capacity)
    .bind(refill_per_second)
    .execute(pool)
    .await?;
    Ok(res.rows_affected() == 1)
}

/// Upserts a bucket: on insert, `tokens` starts at `capacity`; on update, existing `tokens` is clamped to
/// `min(tokens, capacity)`.
///
/// Locked on `quota_bucket:<subject>:<kind>` (same create/update-race reason `put_channel_instance`'s advisory lock
/// exists, `crates/store/src/registry.rs`) BEFORE the `SELECT ... FOR UPDATE` that follows:
/// `SELECT ... FOR UPDATE` only locks a row it finds, so for a brand-new `(subject, kind)` it locks nothing at all, and
/// two concurrent creates would both see no row, both `INSERT`, and the loser would hit the partial unique index as a
/// raw, unmapped 500 instead of upserting. The advisory lock is keyed BEFORE any row exists, so it closes that gap;
/// once a row exists, the lock plus `FOR UPDATE` together are what make a concurrent `check_and_consume` on the same
/// row either fully precede or fully follow this write, never interleave with it.
pub async fn put_bucket(
    pool: &PgPool,
    subject: &BucketSubject,
    kind_str: &str,
    capacity: f64,
    refill_per_second: f64,
) -> anyhow::Result<PutBucketOutcome> {
    let mut tx = pool.begin().await?;
    let lock_key = match subject {
        BucketSubject::Principal(principal) => {
            format!("quota_bucket:principal:{principal}:{kind_str}")
        }
        BucketSubject::Channel(channel_instance) => {
            format!("quota_bucket:channel:{channel_instance}:{kind_str}")
        }
    };
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(lock_key)
        .execute(&mut *tx)
        .await?;
    let outcome = match subject {
        BucketSubject::Principal(principal) => {
            let existing: Option<f64> = sqlx::query_scalar(
                "SELECT tokens::float8 FROM quota_bucket \
                 WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL FOR UPDATE",
            )
            .bind(principal)
            .bind(kind_str)
            .fetch_optional(&mut *tx)
            .await?;
            match existing {
                Some(tokens) => {
                    sqlx::query(
                        "UPDATE quota_bucket SET capacity = $1::float8::numeric, \
                         refill_per_second = $2::float8::numeric, \
                         tokens = $3::float8::numeric, updated_at = now() \
                         WHERE principal = $4 AND kind = $5 AND channel_instance_id IS NULL",
                    )
                    .bind(capacity)
                    .bind(refill_per_second)
                    .bind(tokens.min(capacity))
                    .bind(principal)
                    .bind(kind_str)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Updated
                }
                None => {
                    sqlx::query(
                        "INSERT INTO quota_bucket (principal, kind, tokens, capacity, refill_per_second) \
                         VALUES ($1, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric)",
                    )
                    .bind(principal)
                    .bind(kind_str)
                    .bind(capacity)
                    .bind(capacity)
                    .bind(refill_per_second)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Created
                }
            }
        }
        BucketSubject::Channel(channel_instance) => {
            let existing: Option<f64> = sqlx::query_scalar(
                "SELECT tokens::float8 FROM quota_bucket \
                 WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL FOR UPDATE",
            )
            .bind(channel_instance)
            .bind(kind_str)
            .fetch_optional(&mut *tx)
            .await?;
            match existing {
                Some(tokens) => {
                    sqlx::query(
                        "UPDATE quota_bucket SET capacity = $1::float8::numeric, \
                         refill_per_second = $2::float8::numeric, \
                         tokens = $3::float8::numeric, updated_at = now() \
                         WHERE channel_instance_id = $4 AND kind = $5 AND principal IS NULL",
                    )
                    .bind(capacity)
                    .bind(refill_per_second)
                    .bind(tokens.min(capacity))
                    .bind(channel_instance)
                    .bind(kind_str)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Updated
                }
                None => {
                    sqlx::query(
                        "INSERT INTO quota_bucket (channel_instance_id, kind, tokens, capacity, refill_per_second) \
                         VALUES ($1, $2, $3::float8::numeric, $4::float8::numeric, $5::float8::numeric)",
                    )
                    .bind(channel_instance)
                    .bind(kind_str)
                    .bind(capacity)
                    .bind(capacity)
                    .bind(refill_per_second)
                    .execute(&mut *tx)
                    .await?;
                    PutBucketOutcome::Created
                }
            }
        }
    };
    tx.commit().await?;
    Ok(outcome)
}

/// Deletes a bucket. `true` iff a row was actually removed.
pub async fn delete_bucket(
    pool: &PgPool,
    subject: &BucketSubject,
    kind_str: &str,
) -> anyhow::Result<bool> {
    let rows_affected = match subject {
        BucketSubject::Principal(principal) => sqlx::query(
            "DELETE FROM quota_bucket \
                 WHERE principal = $1 AND kind = $2 AND channel_instance_id IS NULL",
        )
        .bind(principal)
        .bind(kind_str)
        .execute(pool)
        .await?
        .rows_affected(),
        BucketSubject::Channel(channel_instance) => sqlx::query(
            "DELETE FROM quota_bucket \
                 WHERE channel_instance_id = $1 AND kind = $2 AND principal IS NULL",
        )
        .bind(channel_instance)
        .bind(kind_str)
        .execute(pool)
        .await?
        .rows_affected(),
    };
    Ok(rows_affected > 0)
}

/// One row of `GET /admin/quota` (S3-T1). `principal_username` is a LEFT JOIN against `"user"` done in `list_buckets`
/// below purely so the admin route can render a human-readable subject instead of a bare UUID -- it is `None` for a
/// channel-keyed row (whose own `channel_instance_id` is the human-readable id already).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct QuotaBucketRow {
    pub principal_username: Option<String>,
    pub channel_instance_id: Option<String>,
    pub kind: String,
    pub tokens: f64,
    pub capacity: f64,
    pub refill_per_second: f64,
}

/// Every bucket, principal- and channel-keyed alike, ordered for a stable listing (kind, then subject).
pub async fn list_buckets(pool: &PgPool) -> anyhow::Result<Vec<QuotaBucketRow>> {
    let rows = sqlx::query_as(
        r#"SELECT u.username AS principal_username, qb.channel_instance_id,
                  qb.kind, qb.tokens::float8, qb.capacity::float8,
                  qb.refill_per_second::float8
           FROM quota_bucket qb
           LEFT JOIN "user" u ON u.id = qb.principal
           ORDER BY qb.kind, u.username NULLS LAST, qb.channel_instance_id NULLS LAST"#,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}
