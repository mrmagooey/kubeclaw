//! Services (docs/specs/2026-10-10-v2-secret-backends.md section 3): credentialed HTTPS destinations owned by the
//! operator (`owner_user_id IS NULL`, scope `shared` or a `per_user` template) or by one user (always `per_user`).
//! Host, port, path prefix and position are immutable after insert: nothing here updates them.
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};
use uuid::Uuid;

/// `Conflict`: the (owner, name) pair exists. `UnknownOwner`: `owner_user_id` names no user. `Db`: anything else,
/// including every CHECK violation (the message names the constraint).
#[derive(Debug)]
pub enum StoreError {
    Conflict,
    UnknownOwner,
    /// `insert_service_locking_secret`: the referenced shared secret has no `secret_meta` row (any more).
    UnknownSecret,
    Db(sqlx::Error),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Conflict => {
                f.write_str("a service with that owner and name already exists")
            }
            StoreError::UnknownOwner => f.write_str("the owning user does not exist"),
            StoreError::UnknownSecret => f.write_str("the shared secret does not exist"),
            StoreError::Db(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Db(e) => Some(e),
            _ => None,
        }
    }
}

impl From<sqlx::Error> for StoreError {
    fn from(e: sqlx::Error) -> Self {
        StoreError::Db(e)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceScope {
    Shared,
    PerUser,
}

impl ServiceScope {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::Shared, Self::PerUser];

    pub fn as_str(self) -> &'static str {
        match self {
            ServiceScope::Shared => "shared",
            ServiceScope::PerUser => "per_user",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "shared" => Some(ServiceScope::Shared),
            "per_user" => Some(ServiceScope::PerUser),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    Pending,
    Active,
    Rejected,
    Disabled,
    Deleting,
}

impl ServiceStatus {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[
        Self::Pending,
        Self::Active,
        Self::Rejected,
        Self::Disabled,
        Self::Deleting,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ServiceStatus::Pending => "pending",
            ServiceStatus::Active => "active",
            ServiceStatus::Rejected => "rejected",
            ServiceStatus::Disabled => "disabled",
            ServiceStatus::Deleting => "deleting",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(ServiceStatus::Pending),
            "active" => Some(ServiceStatus::Active),
            "rejected" => Some(ServiceStatus::Rejected),
            "disabled" => Some(ServiceStatus::Disabled),
            "deleting" => Some(ServiceStatus::Deleting),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServiceRow {
    pub id: Uuid,
    pub name: String,
    pub owner_user_id: Option<Uuid>,
    pub scope: ServiceScope,
    pub host: String,
    pub port: i32,
    pub path_prefix: String,
    pub position: serde_json::Value,
    pub shared_secret: Option<String>,
    pub status: ServiceStatus,
    pub origin_instance: Option<String>,
    pub origin_conversation: Option<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Every insertable column. `id`, `created_at` and `updated_at` are assigned by the database.
#[derive(Debug, Clone)]
pub struct NewService {
    pub name: String,
    pub owner_user_id: Option<Uuid>,
    pub scope: ServiceScope,
    pub host: String,
    pub port: i32,
    pub path_prefix: String,
    pub position: serde_json::Value,
    pub shared_secret: Option<String>,
    pub status: ServiceStatus,
    pub origin_instance: Option<String>,
    pub origin_conversation: Option<String>,
    pub created_by: String,
}

const COLS: &str =
    "id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, \
                    origin_instance, origin_conversation, created_by, created_at, updated_at";

fn decode_err(what: &str, got: &str) -> sqlx::Error {
    sqlx::Error::Decode(format!("unknown service {what} '{got}'").into())
}

fn from_row(r: &PgRow) -> Result<ServiceRow, sqlx::Error> {
    let scope: String = r.try_get("scope")?;
    let status: String = r.try_get("status")?;
    Ok(ServiceRow {
        id: r.try_get("id")?,
        name: r.try_get("name")?,
        owner_user_id: r.try_get("owner_user_id")?,
        scope: ServiceScope::parse(&scope).ok_or_else(|| decode_err("scope", &scope))?,
        host: r.try_get("host")?,
        port: r.try_get("port")?,
        path_prefix: r.try_get("path_prefix")?,
        position: r.try_get("position")?,
        shared_secret: r.try_get("shared_secret")?,
        status: ServiceStatus::parse(&status).ok_or_else(|| decode_err("status", &status))?,
        origin_instance: r.try_get("origin_instance")?,
        origin_conversation: r.try_get("origin_conversation")?,
        created_by: r.try_get("created_by")?,
        created_at: r.try_get("created_at")?,
        updated_at: r.try_get("updated_at")?,
    })
}

/// Inserts one service. The `WHERE` clause makes the insert a no-op (and the call `UnknownOwner`) when `owner_user_id`
/// names no user; there is no foreign key (see the migration header), so this is the only existence check.
pub async fn insert_service(pool: &PgPool, n: &NewService) -> Result<ServiceRow, StoreError> {
    let mut conn = pool.acquire().await?;
    insert_service_on(&mut conn, n).await
}

/// Inserts a service whose `shared_secret` is verified, in the SAME transaction, to have a shared `secret_meta` row, and
/// holds a `FOR SHARE` lock on that row until the insert commits. `DELETE /admin/secrets/:name` takes `FOR UPDATE` on the
/// same row before it checks for referencing services, so a concurrent secret delete either sees this service (and refuses)
/// or runs first (and this call answers `UnknownSecret`): a service can never be left pointing at a deleted secret.
/// One pooled connection, one short transaction, no network await inside it. A service without `shared_secret` is a plain
/// `insert_service`.
pub async fn insert_service_locking_secret(
    pool: &PgPool,
    n: &NewService,
) -> Result<ServiceRow, StoreError> {
    let Some(secret) = &n.shared_secret else {
        return insert_service(pool, n).await;
    };
    let mut tx = pool.begin().await?;
    let present: Option<i32> = sqlx::query_scalar(
        "SELECT 1 FROM secret_meta WHERE owner_user_id IS NULL AND key = $1 FOR SHARE",
    )
    .bind(secret)
    .fetch_optional(&mut *tx)
    .await?;
    if present.is_none() {
        return Err(StoreError::UnknownSecret);
    }
    let row = insert_service_on(&mut tx, n).await?;
    tx.commit().await?;
    Ok(row)
}

async fn insert_service_on(
    conn: &mut sqlx::PgConnection,
    n: &NewService,
) -> Result<ServiceRow, StoreError> {
    let sql = format!(
        "INSERT INTO service (name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, \
                              origin_instance, origin_conversation, created_by) \
         SELECT $1::text, $2::uuid, $3::text, $4::text, $5::int, $6::text, $7::jsonb, $8::text, $9::text, \
                $10::text, $11::text, $12::text \
         WHERE $2::uuid IS NULL OR EXISTS (SELECT 1 FROM \"user\" WHERE id = $2::uuid) \
         RETURNING {COLS}"
    );
    let row = sqlx::query(&sql)
        .bind(&n.name)
        .bind(n.owner_user_id)
        .bind(n.scope.as_str())
        .bind(&n.host)
        .bind(n.port)
        .bind(&n.path_prefix)
        .bind(&n.position)
        .bind(&n.shared_secret)
        .bind(n.status.as_str())
        .bind(&n.origin_instance)
        .bind(&n.origin_conversation)
        .bind(&n.created_by)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| {
            if e.as_database_error()
                .is_some_and(|d| d.is_unique_violation())
            {
                StoreError::Conflict
            } else {
                StoreError::Db(e)
            }
        })?;
    match row {
        Some(r) => Ok(from_row(&r)?),
        None => Err(StoreError::UnknownOwner),
    }
}

pub async fn get_service(pool: &PgPool, id: Uuid) -> anyhow::Result<Option<ServiceRow>> {
    let sql = format!("SELECT {COLS} FROM service WHERE id = $1");
    let row = sqlx::query(&sql).bind(id).fetch_optional(pool).await?;
    Ok(row.as_ref().map(from_row).transpose()?)
}

/// `owner = None` looks among operator services and templates; `Some(u)` among that user's own.
pub async fn find_service_by_name(
    pool: &PgPool,
    owner: Option<Uuid>,
    name: &str,
) -> anyhow::Result<Option<ServiceRow>> {
    let sql = format!(
        "SELECT {COLS} FROM service WHERE owner_user_id IS NOT DISTINCT FROM $1::uuid AND name = $2"
    );
    let row = sqlx::query(&sql)
        .bind(owner)
        .bind(name)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(from_row).transpose()?)
}

/// `owner`: `None` = any owner; `Some(None)` = operator rows only; `Some(Some(u))` = that user's rows.
pub async fn list_services(
    pool: &PgPool,
    owner: Option<Option<Uuid>>,
    status: Option<ServiceStatus>,
) -> anyhow::Result<Vec<ServiceRow>> {
    list_services_page(pool, owner, status, i64::MAX, None).await
}

/// [`list_services`], keyset-paginated: oldest first, `after` = `(created_at, id)` of the previous page's last row.
pub async fn list_services_page(
    pool: &PgPool,
    owner: Option<Option<Uuid>>,
    status: Option<ServiceStatus>,
    limit: i64,
    after: Option<(chrono::DateTime<chrono::Utc>, Uuid)>,
) -> anyhow::Result<Vec<ServiceRow>> {
    let sql = format!(
        "SELECT {COLS} FROM service \
         WHERE ($1::bool = false OR owner_user_id IS NOT DISTINCT FROM $2::uuid) \
           AND ($3::text IS NULL OR status = $3::text) \
           AND ($4::timestamptz IS NULL OR (created_at, id) > ($4, $5::uuid)) \
         ORDER BY created_at, id LIMIT $6"
    );
    let rows = sqlx::query(&sql)
        .bind(owner.is_some())
        .bind(owner.flatten())
        .bind(status.map(ServiceStatus::as_str))
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(limit)
        .fetch_all(pool)
        .await?;
    rows.iter()
        .map(|r| from_row(r).map_err(anyhow::Error::from))
        .collect()
}

/// Every row the user owns, whatever its status: a rejected row still counts against the quota until it is deleted.
pub async fn count_user_services(pool: &PgPool, owner: Uuid) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM service WHERE owner_user_id = $1")
            .bind(owner)
            .fetch_one(pool)
            .await?,
    )
}

/// Moves the service to `to` only when its CURRENT status is one of `from`. `false` = no row changed (unknown id, or
/// the status was not in `from`).
pub async fn set_service_status(
    pool: &PgPool,
    id: Uuid,
    from: &[ServiceStatus],
    to: ServiceStatus,
) -> anyhow::Result<bool> {
    let from: Vec<String> = from.iter().map(|s| s.as_str().to_string()).collect();
    let n = sqlx::query(
        "UPDATE service SET status = $3, updated_at = now() WHERE id = $1 AND status = ANY($2)",
    )
    .bind(id)
    .bind(&from)
    .bind(to.as_str())
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

pub async fn delete_service_row(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    let n = sqlx::query("DELETE FROM service WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(n > 0)
}

/// True when ANY user owns a service called `name` (operator rows are ignored): the collision check an operator
/// service name must pass (spec section 3, name rules).
pub async fn user_service_name_exists(pool: &PgPool, name: &str) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM service WHERE owner_user_id IS NOT NULL AND name = $1)",
    )
    .bind(name)
    .fetch_one(pool)
    .await?)
}

/// The names of the operator services (`SELECT name FROM service WHERE owner_user_id IS NULL`).
pub async fn operator_service_names(
    db: impl sqlx::PgExecutor<'_>,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT name FROM service WHERE owner_user_id IS NULL")
        .fetch_all(db)
        .await
}

/// The ids of the services a user owns (`SELECT id FROM service WHERE owner_user_id = $1`).
pub async fn service_ids_owned_by(
    db: impl sqlx::PgExecutor<'_>,
    owner: Uuid,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM service WHERE owner_user_id = $1")
        .bind(owner)
        .fetch_all(db)
        .await
}

/// The reaper's phase (a): up to `limit` `deleting` services, least recently attempted first.
pub async fn deleting_service_ids(
    db: impl sqlx::PgExecutor<'_>,
    limit: i64,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT id FROM service WHERE status = 'deleting' ORDER BY updated_at, id LIMIT $1",
    )
    .bind(limit)
    .fetch_all(db)
    .await
}

/// The reaper's phase (b): up to `limit` per-user services (not `deleting`) whose owner user no longer exists, least
/// recently attempted first.
pub async fn orphaned_service_ids(
    db: impl sqlx::PgExecutor<'_>,
    limit: i64,
) -> Result<Vec<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        r#"SELECT s.id FROM service s
           WHERE s.owner_user_id IS NOT NULL AND s.status <> 'deleting'
             AND NOT EXISTS (SELECT 1 FROM "user" u WHERE u.id = s.owner_user_id)
           ORDER BY s.updated_at, s.id
           LIMIT $1"#,
    )
    .bind(limit)
    .fetch_all(db)
    .await
}

#[cfg(test)]
mod all_lists_servicescope {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `ServiceScope::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: ServiceScope) -> usize {
        match v {
            ServiceScope::Shared => 0,
            ServiceScope::PerUser => 1,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = ServiceScope::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..2).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod all_lists_servicestatus {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `ServiceStatus::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: ServiceStatus) -> usize {
        match v {
            ServiceStatus::Pending => 0,
            ServiceStatus::Active => 1,
            ServiceStatus::Rejected => 2,
            ServiceStatus::Disabled => 3,
            ServiceStatus::Deleting => 4,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = ServiceStatus::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..5).collect::<Vec<_>>());
    }
}
