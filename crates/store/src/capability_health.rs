//! G6c: the persisted half of capability health (docs/specs/2026-10-08-v2-capability-health.md section 4). The coordinator's
//! in-memory handle (`capability::health`) is authoritative for the circuit breaker; this table feeds the admin surface and
//! restores hysteresis across a restart. A missing row means `unknown`.
use chrono::{DateTime, Utc};
use sqlx::PgPool;
use std::collections::HashMap;
use uuid::Uuid;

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
    /// The coordinator instance that wrote the row (HA-D7); `None` for a writer without an identity and for pre-0111 rows.
    pub writer: Option<Uuid>,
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
    Option<Uuid>,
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
        writer: r.7,
        updated_at: r.8,
    }
}

const COLUMNS: &str =
    "name, status, consecutive_failures, last_ok_at, last_checked_at, last_error, seq, writer, updated_at";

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
INSERT INTO capability_health (name, status, consecutive_failures, last_ok_at, last_checked_at, last_error, seq, writer, updated_at)
SELECT $1::text, $2::text, $3::int4, $4::timestamptz, $5::timestamptz, $6::text, $7::int8, $8::uuid, $9::timestamptz
WHERE EXISTS (SELECT 1 FROM capability_manifest WHERE name = $1)
ON CONFLICT (name) DO UPDATE SET status = EXCLUDED.status, consecutive_failures = EXCLUDED.consecutive_failures,
  last_ok_at = EXCLUDED.last_ok_at, last_checked_at = EXCLUDED.last_checked_at, last_error = EXCLUDED.last_error,
  seq = EXCLUDED.seq, writer = EXCLUDED.writer, updated_at = EXCLUDED.updated_at
WHERE capability_health.writer IS DISTINCT FROM EXCLUDED.writer OR capability_health.seq <= EXCLUDED.seq";

/// The `name -> capability_manifest` foreign key (Postgres' default name for the inline `REFERENCES` of migration 0032).
const FOREIGN_KEY_CONSTRAINT: &str = "capability_health_name_fkey";

/// Idempotent upsert. One writer's writes are ordered by `seq` (Correction C2; never by `updated_at`, which can tie), so two spawned
/// writes cannot land out of order. Writes of different writers (replicas, HA-D7) are not comparable by `seq`: the later statement
/// wins. NULL against NULL is the same writer, so an unidentified process keeps the `seq` rule. A NULL-writer write over an identified row is accepted too: writers that differ mean the later statement wins.
pub async fn upsert(pool: &PgPool, row: &HealthRow) -> anyhow::Result<Upserted> {
    let res = sqlx::query(UPSERT_SQL)
        .bind(&row.name)
        .bind(&row.status)
        .bind(row.consecutive_failures)
        .bind(row.last_ok_at)
        .bind(row.last_checked_at)
        .bind(&row.last_error)
        .bind(row.seq)
        .bind(row.writer)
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

/// What the prober last recorded about a capability's listed tools (docs/specs/2026-11-09-v2-capability-tools.md section 6) plus the
/// advisory `last_ok_at`. Kept apart from `HealthRow` so the breaker's row type is untouched.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolSurfaceRow {
    pub tool_surface: Option<serde_json::Value>,
    pub changed_at: Option<DateTime<Utc>>,
    pub last_ok_at: Option<DateTime<Utc>>,
}

/// `None` when the capability has no health row (never probed since its last change).
pub async fn get_tool_surface(pool: &PgPool, name: &str) -> anyhow::Result<Option<ToolSurfaceRow>> {
    let row: Option<(Option<serde_json::Value>, Option<DateTime<Utc>>, Option<DateTime<Utc>>)> = sqlx::query_as(
        "SELECT tool_surface, tool_surface_changed_at, last_ok_at FROM capability_health WHERE name = $1",
    )
    .bind(name)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|(tool_surface, changed_at, last_ok_at)| ToolSurfaceRow { tool_surface, changed_at, last_ok_at }))
}

/// One statement: the UPDATE only changes a row whose value differs (so two replicas probing the same surface cause zero row changes
/// and `changed_at` moves only on change), and `RETURNING` hands back the prior value taken from the same snapshot.
const WRITE_SURFACE_SQL: &str = "\
WITH prior AS (SELECT tool_surface FROM capability_health WHERE name = $2)
UPDATE capability_health SET tool_surface = $1::jsonb, tool_surface_changed_at = now()
WHERE name = $2 AND tool_surface IS DISTINCT FROM $1::jsonb
RETURNING (SELECT tool_surface FROM prior)";

/// `None`: nothing changed (no health row, or the same value). `Some(prior)`: the row changed; `prior` is the previous value.
pub async fn write_tool_surface(
    pool: &PgPool,
    name: &str,
    surface: &serde_json::Value,
) -> anyhow::Result<Option<Option<serde_json::Value>>> {
    let row: Option<(Option<serde_json::Value>,)> = sqlx::query_as(WRITE_SURFACE_SQL)
        .bind(surface)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|(prior,)| prior))
}
