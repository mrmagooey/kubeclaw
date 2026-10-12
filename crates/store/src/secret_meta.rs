//! Secret metadata (docs/specs/2026-10-10-v2-secret-backends.md section 3). The VALUE never touches Postgres: this table
//! records only that a secret exists, who wrote it, and (for external secrets) the pointer. `owner_user_id IS NULL` =
//! shared; otherwise the key is the service uuid the user's key is bound to.
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretMode {
    Managed,
    External,
}

impl SecretMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SecretMode::Managed => "managed",
            SecretMode::External => "external",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "managed" => Some(SecretMode::Managed),
            "external" => Some(SecretMode::External),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SecretMetaRow {
    pub owner_user_id: Option<Uuid>,
    pub key: String,
    pub mode: SecretMode,
    pub external_ref: Option<String>,
    pub version: i64,
    /// Read-only: `upsert_secret_meta` stamps `now()` itself and ignores this field.
    pub updated_at: DateTime<Utc>,
    pub updated_by: String,
}

const COLS: &str = "owner_user_id, key, mode, external_ref, version, updated_at, updated_by";

fn from_row(r: &PgRow) -> Result<SecretMetaRow, sqlx::Error> {
    let mode: String = r.try_get("mode")?;
    Ok(SecretMetaRow {
        owner_user_id: r.try_get("owner_user_id")?,
        key: r.try_get("key")?,
        mode: SecretMode::parse(&mode)
            .ok_or_else(|| sqlx::Error::Decode(format!("unknown secret mode '{mode}'").into()))?,
        external_ref: r.try_get("external_ref")?,
        version: r.try_get("version")?,
        updated_at: r.try_get("updated_at")?,
        updated_by: r.try_get("updated_by")?,
    })
}

/// Inserts the row or replaces the existing (owner, key) row wholesale. The arbiter is the named constraint because
/// the unique key is `NULLS NOT DISTINCT` (one shared row per key).
pub async fn upsert_secret_meta(pool: &PgPool, row: &SecretMetaRow) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES ($1, $2, $3, $4, $5, now(), $6) \
         ON CONFLICT ON CONSTRAINT secret_meta_owner_key_uq DO UPDATE SET \
             mode = EXCLUDED.mode, external_ref = EXCLUDED.external_ref, version = EXCLUDED.version, \
             updated_at = now(), updated_by = EXCLUDED.updated_by",
    )
    .bind(row.owner_user_id)
    .bind(&row.key)
    .bind(row.mode.as_str())
    .bind(&row.external_ref)
    .bind(row.version)
    .bind(&row.updated_by)
    .execute(pool)
    .await?;
    Ok(())
}

/// Writes a MANAGED row only if the (owner, key) is new or already managed. `false` = an external pointer owns the name and
/// nothing was written: the database-atomic backstop for a managed put racing an external register.
pub async fn upsert_managed_secret_meta(
    pool: &PgPool,
    row: &SecretMetaRow,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES ($1, $2, 'managed', NULL, $3, now(), $4) \
         ON CONFLICT ON CONSTRAINT secret_meta_owner_key_uq DO UPDATE SET \
             version = EXCLUDED.version, updated_at = now(), updated_by = EXCLUDED.updated_by \
         WHERE secret_meta.mode = 'managed'",
    )
    .bind(row.owner_user_id)
    .bind(&row.key)
    .bind(row.version)
    .bind(&row.updated_by)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Registers (or re-points) a SHARED external row. Only a new name or an existing external row is written; `None` means a
/// managed secret owns the name and nothing changed. `Some((created, version))`: the version is `1` for a new row, otherwise
/// the previous version plus one, computed in SQL so concurrent re-registers cannot reuse one.
pub async fn upsert_external_secret_meta(
    pool: &PgPool,
    key: &str,
    external_ref: &str,
    updated_by: &str,
) -> anyhow::Result<Option<(bool, i64)>> {
    let row: Option<(bool, i64)> = sqlx::query_as(
        "INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) \
         VALUES (NULL, $1, 'external', $2, 1, now(), $3) \
         ON CONFLICT ON CONSTRAINT secret_meta_owner_key_uq DO UPDATE SET \
             external_ref = EXCLUDED.external_ref, version = secret_meta.version + 1, \
             updated_at = now(), updated_by = EXCLUDED.updated_by \
         WHERE secret_meta.mode = 'external' \
         RETURNING (xmax = 0) AS created, version",
    )
    .bind(key)
    .bind(external_ref)
    .bind(updated_by)
    .fetch_optional(pool)
    .await?;
    Ok(row)
}

pub async fn get_secret_meta(
    pool: &PgPool,
    owner: Option<Uuid>,
    key: &str,
) -> anyhow::Result<Option<SecretMetaRow>> {
    let sql = format!(
        "SELECT {COLS} FROM secret_meta WHERE owner_user_id IS NOT DISTINCT FROM $1::uuid AND key = $2"
    );
    let row = sqlx::query(&sql)
        .bind(owner)
        .bind(key)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(from_row).transpose()?)
}

/// `owner`: `None` = every row; `Some(None)` = shared rows; `Some(Some(u))` = that user's rows.
pub async fn list_secret_meta(
    pool: &PgPool,
    owner: Option<Option<Uuid>>,
) -> anyhow::Result<Vec<SecretMetaRow>> {
    let sql = format!(
        "SELECT {COLS} FROM secret_meta \
         WHERE ($1::bool = false OR owner_user_id IS NOT DISTINCT FROM $2::uuid) \
         ORDER BY owner_user_id NULLS FIRST, key"
    );
    let rows = sqlx::query(&sql)
        .bind(owner.is_some())
        .bind(owner.flatten())
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|r| from_row(r).map_err(anyhow::Error::from))
        .collect()
}

pub async fn delete_secret_meta(
    pool: &PgPool,
    owner: Option<Uuid>,
    key: &str,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "DELETE FROM secret_meta WHERE owner_user_id IS NOT DISTINCT FROM $1::uuid AND key = $2",
    )
    .bind(owner)
    .bind(key)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Ids of every service (any status) whose `shared_secret` is `key`: an admin `DELETE /admin/secrets/:name` answers 409
/// while this is non-empty.
pub async fn services_referencing_shared_secret(
    pool: &PgPool,
    key: &str,
) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM service WHERE shared_secret = $1 ORDER BY created_at, id",
    )
    .bind(key)
    .fetch_all(pool)
    .await?)
}

/// Serialises against `service::insert_service_locking_secret`: in ONE short transaction takes `FOR UPDATE` on the shared
/// secret's row (waiting for any in-flight service insert that holds `FOR SHARE`), then lists the services referencing it
/// with a fresh snapshot. With `delete_if_free` the row is also deleted when nothing references it. Returns the referencing
/// ids (empty = free). No network await happens while the connection is held.
pub async fn lock_shared_secret_refs(
    pool: &PgPool,
    key: &str,
    delete_if_free: bool,
) -> anyhow::Result<Vec<Uuid>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM secret_meta WHERE owner_user_id IS NULL AND key = $1 FOR UPDATE")
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
    let refs: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM service WHERE shared_secret = $1 ORDER BY created_at, id",
    )
    .bind(key)
    .fetch_all(&mut *tx)
    .await?;
    if refs.is_empty() && delete_if_free {
        sqlx::query("DELETE FROM secret_meta WHERE owner_user_id IS NULL AND key = $1")
            .bind(key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(refs)
}
