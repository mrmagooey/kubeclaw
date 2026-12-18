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

/// What an owner lookup found (HA R11): the alive owner, a finished subject (terminal: it never comes back), or nobody alive to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerLookup {
    Alive(OwnerRow),
    /// The turn is `ended` / the run's status is terminal (not `pending`, `running` or `waiting`). Terminal, so a caller may cache it.
    Ended,
    /// Missing, a maintenance row, a non-uuid id, or an owner that is stopped or stale. Never cache this.
    NoLiveOwner,
}

const OWNER_COLS: &str = "c.id AS instance, c.pod_ip, c.gateway_port, c.admin_port";

/// The owner of the non-maintenance turn `turn_id`, told apart from the ways there is none (HA R11). The turn is matched on its primary key
/// through the canonical-uuid guard of `approval_live::owner_of_approval` (a test id or any other non-uuid text names no turn and cannot
/// make the cast fail): such an id is `NoLiveOwner`, as is a missing or maintenance row or a stopped or stale owner.
pub async fn lookup_turn_owner(pool: &PgPool, turn_id: &str) -> anyhow::Result<OwnerLookup> {
    let row: Option<OwnerProbe> = sqlx::query_as(&format!(
        "SELECT (t.state = 'ended') AS ended, c.id AS instance, c.pod_ip, c.gateway_port, c.admin_port \
         FROM turn t LEFT JOIN coordinator_instance c ON c.id = t.owner_instance AND c.{ALIVE_SQL} \
         WHERE t.id = CASE WHEN $1 ~ '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$' THEN $1::uuid END \
           AND t.kind <> 'maintenance'"
    ))
    .bind(turn_id)
    .fetch_optional(pool)
    .await?;
    Ok(classify(row))
}

/// The owner of the agent run `run` (HA R11): `Ended` when its status is terminal (not `pending`, `running` or `waiting`).
pub async fn lookup_run_owner(pool: &PgPool, run: Uuid) -> anyhow::Result<OwnerLookup> {
    let row: Option<OwnerProbe> = sqlx::query_as(&format!(
        "SELECT (r.status NOT IN ('pending', 'running', 'waiting')) AS ended, c.id AS instance, c.pod_ip, c.gateway_port, c.admin_port \
         FROM agent_run r LEFT JOIN coordinator_instance c ON c.id = r.owner_instance AND r.status = 'running' AND c.{ALIVE_SQL} \
         WHERE r.id = $1"
    ))
    .bind(run)
    .fetch_optional(pool)
    .await?;
    Ok(classify(row))
}

/// What an owner lookup reads: whether the subject is finished, and the owner's columns when the owner is alive (all `NULL` otherwise).
#[derive(sqlx::FromRow)]
struct OwnerProbe {
    ended: bool,
    instance: Option<Uuid>,
    pod_ip: Option<String>,
    gateway_port: Option<i32>,
    admin_port: Option<i32>,
}

fn classify(row: Option<OwnerProbe>) -> OwnerLookup {
    match row {
        None => OwnerLookup::NoLiveOwner,
        Some(OwnerProbe { ended: true, .. }) => OwnerLookup::Ended,
        Some(OwnerProbe {
            instance: Some(instance),
            pod_ip: Some(pod_ip),
            gateway_port: Some(gateway_port),
            admin_port: Some(admin_port),
            ..
        }) => OwnerLookup::Alive(OwnerRow {
            instance,
            pod_ip,
            gateway_port,
            admin_port,
        }),
        Some(_) => OwnerLookup::NoLiveOwner,
    }
}

/// The alive owner of the unfinished, non-maintenance turn `turn_id` (HA R10); `None` when the turn is ended, missing or a maintenance row,
/// or when its owner row is stopped or stale. See [`lookup_turn_owner`] for the three-way answer.
pub async fn owner_of_turn(pool: &PgPool, turn_id: &str) -> anyhow::Result<Option<OwnerRow>> {
    Ok(match lookup_turn_owner(pool, turn_id).await? {
        OwnerLookup::Alive(row) => Some(row),
        OwnerLookup::Ended | OwnerLookup::NoLiveOwner => None,
    })
}

/// The alive owner of the agent run `run` while its status is `running` (HA R10); `None` otherwise.
pub async fn owner_of_run(pool: &PgPool, run: Uuid) -> anyhow::Result<Option<OwnerRow>> {
    Ok(match lookup_run_owner(pool, run).await? {
        OwnerLookup::Alive(row) => Some(row),
        OwnerLookup::Ended | OwnerLookup::NoLiveOwner => None,
    })
}

/// The alive last owner of the ENDED, non-maintenance turn `turn_id` whose `ended_at >= since` (HA R11: an ended turn's detail is only
/// served by the replica whose hub still holds it, which is the last owner; `since` is the activity retention cutoff).
pub async fn owner_of_ended_turn(
    pool: &PgPool,
    turn_id: &str,
    since: DateTime<Utc>,
) -> anyhow::Result<Option<OwnerRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {OWNER_COLS} FROM turn t JOIN coordinator_instance c ON c.id = t.owner_instance \
         WHERE t.id = CASE WHEN $1 ~ '^[0-9a-f]{{8}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{4}}-[0-9a-f]{{12}}$' THEN $1::uuid END \
           AND t.state = 'ended' AND t.kind <> 'maintenance' AND t.ended_at >= $2 AND c.{ALIVE_SQL}"
    ))
    .bind(turn_id)
    .bind(since)
    .fetch_optional(pool)
    .await?)
}

/// The alive owner of the agent run whose activity entry id is `activity_turn_id` (`agent_run.activity_turn_id`, migration 0119), in any
/// run status: a finished run's entry may still sit in its owner's hub.
pub async fn owner_of_activity_run(
    pool: &PgPool,
    activity_turn_id: &str,
) -> anyhow::Result<Option<OwnerRow>> {
    Ok(sqlx::query_as(&format!(
        "SELECT {OWNER_COLS} FROM agent_run r JOIN coordinator_instance c ON c.id = r.owner_instance \
         WHERE r.activity_turn_id = $1 AND c.{ALIVE_SQL} ORDER BY r.created_at DESC LIMIT 1"
    ))
    .bind(activity_turn_id)
    .fetch_optional(pool)
    .await?)
}

/// The user an activity entry belongs to: the `principal_id` of the `turn` row with this id, else the `principal` of the background run
/// whose `activity_turn_id` it is; `None` for an id that is neither. A delegated stream is followed to its owner only for an entry of a
/// user the caller holds a grant on. The turn is matched on its primary key through the canonical-uuid guard of [`lookup_turn_owner`].
pub async fn activity_entry_principal(
    pool: &PgPool,
    entry_id: &str,
) -> Result<Option<Uuid>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT principal_id FROM turn \
         WHERE id = CASE WHEN $1 ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$' THEN $1::uuid END \
         UNION ALL SELECT principal FROM agent_run WHERE activity_turn_id = $1 LIMIT 1",
    )
    .bind(entry_id)
    .fetch_optional(pool)
    .await
}

/// Starts `me`'s drain in ONE transaction (HA-D22): `draining_since = now()` (kept if already set), `ready_since` cleared, then
/// `turn_slot::clear_admitted_by` so peers may claim `me`'s queued rows. Returns how many rows were cleared.
pub async fn begin_drain(pool: &PgPool, me: Uuid) -> Result<u64, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "UPDATE coordinator_instance SET draining_since = COALESCE(draining_since, now()), ready_since = NULL WHERE id = $1",
    )
    .bind(me)
    .execute(&mut *tx)
    .await?;
    let cleared = crate::turn_slot::clear_admitted_by(&mut *tx, me).await?;
    tx.commit().await?;
    Ok(cleared)
}

/// A live replica as the release gate and mode gate see it.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PeerSchema {
    pub id: Uuid,
    pub schema_version: i32,
    pub mode: String,
}

/// The live rows' schema version and mode. Runs before migrations, so an empty `Vec` when `coordinator_instance` does not exist yet
/// (a database not migrated through 0110).
pub async fn live_schema_peers(pool: &PgPool) -> Result<Vec<PeerSchema>, sqlx::Error> {
    let present: bool =
        sqlx::query_scalar("SELECT to_regclass('coordinator_instance') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !present {
        return Ok(Vec::new());
    }
    sqlx::query_as(&format!(
        "SELECT id, schema_version, mode FROM coordinator_instance WHERE {ALIVE_SQL} ORDER BY started_at, id"
    ))
    .fetch_all(pool)
    .await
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
