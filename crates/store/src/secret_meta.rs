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
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Managed, Self::External];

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
    /// Read-only: the upsert functions stamp `now()` themselves and ignore this field.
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

/// For each of `keys`, how many per-user metadata rows it has (`SELECT key, count(*) FROM secret_meta WHERE owner_user_id IS
/// NOT NULL AND key = ANY($1) GROUP BY key`); keys with none are absent.
pub async fn per_user_key_counts(
    db: impl sqlx::PgExecutor<'_>,
    keys: &[String],
) -> Result<Vec<(String, i64)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT key, count(*) FROM secret_meta WHERE owner_user_id IS NOT NULL AND key = ANY($1) GROUP BY key",
    )
    .bind(keys)
    .fetch_all(db)
    .await
}

/// The keys of a user's metadata rows (`SELECT key FROM secret_meta WHERE owner_user_id = $1`).
pub async fn keys_owned_by(
    db: impl sqlx::PgExecutor<'_>,
    owner: Uuid,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT key FROM secret_meta WHERE owner_user_id = $1")
        .bind(owner)
        .fetch_all(db)
        .await
}

/// The owners holding a per-user metadata row for `key`.
pub async fn owners_of_key(
    db: impl sqlx::PgExecutor<'_>,
    key: &str,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT owner_user_id FROM secret_meta WHERE key = $1 AND owner_user_id IS NOT NULL",
    )
    .bind(key)
    .fetch_all(db)
    .await
}

/// The reaper's phase (c): up to `limit` per-user keys untouched for `grace_secs` whose owner user or service row is gone,
/// least recently attempted first.
pub async fn stray_user_keys(
    db: impl sqlx::PgExecutor<'_>,
    limit: i64,
    grace_secs: f64,
) -> Result<Vec<(Uuid, String)>, sqlx::Error> {
    sqlx::query_as(
        r#"SELECT m.owner_user_id, m.key FROM secret_meta m
           WHERE m.owner_user_id IS NOT NULL
             AND m.updated_at < now() - make_interval(secs => $2)
             AND (NOT EXISTS (SELECT 1 FROM "user" u WHERE u.id = m.owner_user_id)
                  OR NOT EXISTS (SELECT 1 FROM service s WHERE s.id::text = m.key))
           ORDER BY m.updated_at, m.owner_user_id, m.key
           LIMIT $1"#,
    )
    .bind(limit)
    .bind(grace_secs)
    .fetch_all(db)
    .await
}

/// Moves a key to the back of the stray sweep (`UPDATE secret_meta SET updated_at = now() WHERE owner_user_id = $1 AND key
/// = $2`).
pub async fn touch_user_key(
    db: impl sqlx::PgExecutor<'_>,
    owner: Uuid,
    key: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query("UPDATE secret_meta SET updated_at = now() WHERE owner_user_id = $1 AND key = $2")
        .bind(owner)
        .bind(key)
        .execute(db)
        .await
}

#[cfg(test)]
mod all_lists_secretmode {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `SecretMode::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: SecretMode) -> usize {
        match v {
            SecretMode::Managed => 0,
            SecretMode::External => 1,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = SecretMode::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..2).collect::<Vec<_>>());
    }
}
