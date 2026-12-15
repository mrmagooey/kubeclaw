//! `coordinator_instance`: one row per coordinator process (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D3, HA-D4; migration 0110).
//! The row is inserted only after the process holds its instance lock.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

/// A replica is alive when its last heartbeat is newer than this many seconds (and it is not stopped).
pub const ALIVE_WINDOW_SECS: i64 = 15;

/// The liveness predicate, in SQL. One constant so `is_alive` and `list_alive` cannot drift (a test pins it to `ALIVE_WINDOW_SECS`).
pub const ALIVE_SQL: &str = "stopped_at IS NULL AND last_seen_at > now() - interval '15 seconds'";

/// The row a starting process writes.
#[derive(Debug, Clone)]
pub struct NewInstance {
    pub id: Uuid,
    pub pod_name: String,
    pub pod_ip: String,
    pub gateway_port: i32,
    pub admin_port: i32,
    pub grpc_port: i32,
    pub tls: bool,
    pub binary_version: String,
    pub schema_version: i32,
    pub mode: String,
}

/// A stored row, as read back.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct InstanceView {
    pub id: Uuid,
    pub mode: String,
    pub schema_version: i32,
    pub binary_version: String,
    pub tls: bool,
    pub started_at: DateTime<Utc>,
    pub ready_since: Option<DateTime<Utc>>,
    pub draining_since: Option<DateTime<Utc>>,
    pub last_seen_at: DateTime<Utc>,
    pub stopped_at: Option<DateTime<Utc>>,
}

/// The liveness predicate on a row read earlier, by the local clock (callers of `list`).
pub fn is_alive_now(v: &InstanceView) -> bool {
    v.stopped_at.is_none()
        && v.last_seen_at > Utc::now() - chrono::Duration::seconds(ALIVE_WINDOW_SECS)
}

/// Inserts the row (`started_at = last_seen_at = now()`). A reused id is a bug: the primary key makes this fail.
pub async fn register(pool: &PgPool, row: &NewInstance) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO coordinator_instance (id, pod_name, pod_ip, gateway_port, admin_port, grpc_port, tls, binary_version, \
         schema_version, mode, started_at, last_seen_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, now(), now())",
    )
    .bind(row.id)
    .bind(&row.pod_name)
    .bind(&row.pod_ip)
    .bind(row.gateway_port)
    .bind(row.admin_port)
    .bind(row.grpc_port)
    .bind(row.tls)
    .bind(&row.binary_version)
    .bind(row.schema_version)
    .bind(&row.mode)
    .execute(pool)
    .await?;
    Ok(())
}

/// Refreshes `last_seen_at`. True when a live (not stopped) row was touched.
pub async fn heartbeat(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    let n = sqlx::query(
        "UPDATE coordinator_instance SET last_seen_at = now() WHERE id = $1 AND stopped_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?
    .rows_affected();
    Ok(n > 0)
}

/// Sets `ready_since` (keeping an earlier value).
pub async fn mark_ready(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE coordinator_instance SET ready_since = COALESCE(ready_since, now()) WHERE id = $1 AND stopped_at IS NULL",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clears `ready_since`.
pub async fn clear_ready(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE coordinator_instance SET ready_since = NULL WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Sets `stopped_at = now()` and clears `ready_since`.
pub async fn mark_stopped(pool: &PgPool, id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE coordinator_instance SET stopped_at = COALESCE(stopped_at, now()), ready_since = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the row exists and passes the liveness predicate.
pub async fn is_alive(pool: &PgPool, id: Uuid) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(&format!(
        "SELECT EXISTS(SELECT 1 FROM coordinator_instance WHERE id = $1 AND {ALIVE_SQL})"
    ))
    .bind(id)
    .fetch_one(pool)
    .await
}

const VIEW_COLS: &str = "id, mode, schema_version, binary_version, tls, started_at, ready_since, draining_since, last_seen_at, stopped_at";

/// Every row, newest first.
pub async fn list(pool: &PgPool) -> Result<Vec<InstanceView>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {VIEW_COLS} FROM coordinator_instance ORDER BY started_at DESC, id"
    ))
    .fetch_all(pool)
    .await
}

/// The live rows (the predicate evaluated in SQL), newest first.
pub async fn list_alive(pool: &PgPool) -> Result<Vec<InstanceView>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {VIEW_COLS} FROM coordinator_instance WHERE {ALIVE_SQL} ORDER BY started_at DESC, id"
    ))
    .fetch_all(pool)
    .await
}

/// A live peer as the version gate sees it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PeerView {
    pub id: Uuid,
    pub schema_version: i32,
    pub binary_version: String,
    pub ready: bool,
    pub started_age_secs: f64,
}

/// The live rows with readiness (`ready_since` set and not draining) and age by the database clock, newest first.
pub async fn list_alive_peers(pool: &PgPool) -> Result<Vec<PeerView>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT id, schema_version, binary_version, (ready_since IS NOT NULL AND draining_since IS NULL) AS ready, \
         EXTRACT(EPOCH FROM (now() - started_at))::float8 AS started_age_secs \
         FROM coordinator_instance WHERE {ALIVE_SQL} ORDER BY started_at DESC, id"
    ))
    .fetch_all(pool)
    .await
}

/// A live replica as a forwarder addresses it: its id and where its two listeners are.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct OwnerRow {
    pub instance: Uuid,
    pub pod_ip: String,
    pub gateway_port: i32,
    pub admin_port: i32,
}

/// The alive owner of the unfinished, non-maintenance turn `turn_id` (HA R10). The turn is matched on its primary key through the
/// canonical-uuid guard of `approval_live::owner_of_approval` (a test id or any other non-uuid text names no turn and cannot make the cast
/// fail). `None` when the turn is ended, missing or a maintenance row, or when its owner row is stopped or stale.
pub async fn owner_of_turn(pool: &PgPool, turn_id: &str) -> anyhow::Result<Option<OwnerRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT c.id AS instance, c.pod_ip, c.gateway_port, c.admin_port \
         FROM turn t JOIN coordinator_instance c ON c.id = t.owner_instance \
         WHERE t.id = CASE WHEN $1 ~ '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$' THEN $1::uuid END \
           AND t.state <> 'ended' AND t.kind <> 'maintenance' AND c.{ALIVE_SQL}"
    ))
    .bind(turn_id)
    .fetch_optional(pool)
    .await?)
}

/// The alive owner of the agent run `run` while its status is `running` (HA R10); `None` otherwise.
pub async fn owner_of_run(pool: &PgPool, run: Uuid) -> anyhow::Result<Option<OwnerRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT c.id AS instance, c.pod_ip, c.gateway_port, c.admin_port \
         FROM agent_run r JOIN coordinator_instance c ON c.id = r.owner_instance \
         WHERE r.id = $1 AND r.status = 'running' AND c.{ALIVE_SQL}"
    ))
    .bind(run)
    .fetch_optional(pool)
    .await?)
}

/// The alive replicas other than `me`, by id (the peer self-check reads the first).
pub async fn alive_peers(pool: &PgPool, me: Uuid) -> anyhow::Result<Vec<OwnerRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT id AS instance, pod_ip, gateway_port, admin_port FROM coordinator_instance \
         WHERE id <> $1 AND {ALIVE_SQL} ORDER BY id"
    ))
    .bind(me)
    .fetch_all(pool)
    .await?)
}

/// Deletes rows whose `COALESCE(stopped_at, last_seen_at)` is older than `older_than_hours` and that no `channel_session` row references. Idempotent; safe on every replica.
pub async fn prune_old(pool: &PgPool, older_than_hours: i64) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "DELETE FROM coordinator_instance WHERE COALESCE(stopped_at, last_seen_at) < now() - make_interval(hours => $1::int) \
         AND NOT EXISTS (SELECT 1 FROM channel_session s WHERE s.instance = coordinator_instance.id)",
    )
    .bind(older_than_hours)
    .execute(pool)
    .await?
    .rows_affected())
}

/// The highest successfully applied migration version (0 when none).
pub async fn applied_schema_version(pool: &PgPool) -> Result<i32, sqlx::Error> {
    let v: i64 = sqlx::query_scalar(
        "SELECT COALESCE(max(version), 0)::bigint FROM _sqlx_migrations WHERE success",
    )
    .fetch_one(pool)
    .await?;
    Ok(v as i32)
}
