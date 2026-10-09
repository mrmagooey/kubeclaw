//! G6c: the persisted half of capability health (docs/specs/2026-10-08-v2-capability-health.md section 4). The coordinator's
//! in-memory handle (`capability::health`) is authoritative for the circuit breaker; this table feeds the admin surface and
//! restores hysteresis across a restart. A missing row means `unknown`.
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthRow {
    pub name: String,
    pub status: String,
    pub consecutive_failures: i32,
    pub last_ok_at: Option<DateTime<Utc>>,
    pub last_checked_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    /// Write ordering (Correction C2): assigned under the coordinator's entry lock, strictly increasing per process.
    pub seq: i64,
    pub updated_at: DateTime<Utc>,
}

/// What an upsert did. `NotWritten`: the capability is gone (the `EXISTS` guard) or the stored row is newer (SD6).
/// `ForeignKeyRace`: a delete landed between the guard and the insert (SQLSTATE 23503): harmless, logged at `debug`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upserted {
    Written,
    NotWritten,
    ForeignKeyRace,
}

type SqlRow = (
    String,
    String,
    i32,
    Option<DateTime<Utc>>,
    Option<DateTime<Utc>>,
    Option<String>,
    i64,
    DateTime<Utc>,
);

fn from_sql(r: SqlRow) -> HealthRow {
    HealthRow {
        name: r.0,
        status: r.1,
        consecutive_failures: r.2,
        last_ok_at: r.3,
        last_checked_at: r.4,
        last_error: r.5,
        seq: r.6,
        updated_at: r.7,
    }
}

const COLUMNS: &str =
    "name, status, consecutive_failures, last_ok_at, last_checked_at, last_error, seq, updated_at";

pub async fn load_all(pool: &PgPool) -> anyhow::Result<Vec<HealthRow>> {
    let rows: Vec<SqlRow> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM capability_health ORDER BY name"
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(from_sql).collect())
}

pub async fn get(pool: &PgPool, name: &str) -> anyhow::Result<Option<HealthRow>> {
    let row: Option<SqlRow> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM capability_health WHERE name = $1"
    ))
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(from_sql))
}

pub async fn list_by_name(pool: &PgPool) -> anyhow::Result<HashMap<String, HealthRow>> {
    Ok(load_all(pool)
        .await?
        .into_iter()
        .map(|r| (r.name.clone(), r))
        .collect())
}

const UPSERT_SQL: &str = "\
INSERT INTO capability_health (name, status, consecutive_failures, last_ok_at, last_checked_at, last_error, seq, updated_at)
SELECT $1::text, $2::text, $3::int4, $4::timestamptz, $5::timestamptz, $6::text, $7::int8, $8::timestamptz
WHERE EXISTS (SELECT 1 FROM capability_manifest WHERE name = $1)
ON CONFLICT (name) DO UPDATE SET status = EXCLUDED.status, consecutive_failures = EXCLUDED.consecutive_failures,
  last_ok_at = EXCLUDED.last_ok_at, last_checked_at = EXCLUDED.last_checked_at, last_error = EXCLUDED.last_error,
  seq = EXCLUDED.seq, updated_at = EXCLUDED.updated_at
WHERE capability_health.seq <= EXCLUDED.seq";

/// The `name -> capability_manifest` foreign key (Postgres' default name for the inline `REFERENCES` of migration 0032).
const FOREIGN_KEY_CONSTRAINT: &str = "capability_health_name_fkey";

/// Idempotent upsert, ordered by `seq` (Correction C2; never by `updated_at`, which can tie): two spawned writes cannot land
/// out of order.
pub async fn upsert(pool: &PgPool, row: &HealthRow) -> anyhow::Result<Upserted> {
    let res = sqlx::query(UPSERT_SQL)
        .bind(&row.name)
        .bind(&row.status)
        .bind(row.consecutive_failures)
        .bind(row.last_ok_at)
        .bind(row.last_checked_at)
        .bind(&row.last_error)
        .bind(row.seq)
        .bind(row.updated_at)
        .execute(pool)
        .await;
    match res {
        Ok(r) if r.rows_affected() == 1 => Ok(Upserted::Written),
        Ok(_) => Ok(Upserted::NotWritten),
        Err(sqlx::Error::Database(d))
            if d.code().as_deref() == Some("23503")
                && d.constraint() == Some(FOREIGN_KEY_CONSTRAINT) =>
        {
            tracing::debug!(capability = ?row.name, "capability deleted while its health was being written; dropped");
            Ok(Upserted::ForeignKeyRace)
        }
        Err(e) => Err(e.into()),
    }
}

pub async fn delete(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM capability_health WHERE name = $1")
        .bind(name)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() == 1)
}
