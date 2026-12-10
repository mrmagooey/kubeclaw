//! The SQL of the coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md section 1): a Postgres SESSION advisory lock
//! on a dedicated connection. The coordinator's `singleton` module owns the connection, the wait and the liveness loop; every statement
//! it runs is here (the store boundary, `docs/specs/2026-11-30-v2-store-boundary.md`).

use chrono::{DateTime, Utc};
use sqlx::PgConnection;
use uuid::Uuid;

/// The text the advisory key is hashed from.
pub const LOCK_NAME: &str = "kubeclaw-coordinator-singleton";

/// Who a session is: its backend pid, when its backend started and when the server did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockIdentity {
    pub pid: i32,
    /// `pg_stat_activity.backend_start`; `None` when the role cannot see it.
    pub backend_start: Option<DateTime<Utc>>,
    pub postmaster_start: DateTime<Utc>,
}

const KEEPALIVES: [&str; 3] = [
    "SET tcp_keepalives_idle = 10",
    "SET tcp_keepalives_interval = 5",
    "SET tcp_keepalives_count = 3",
];

/// Sets the server-side TCP keepalives on the session (a dead peer's session, and its lock, is gone within ~25 s). Returns the
/// statements that failed (any user may set them, so none is expected).
pub async fn set_keepalives(conn: &mut PgConnection) -> Vec<(&'static str, sqlx::Error)> {
    let mut failed = Vec::new();
    for set in KEEPALIVES {
        if let Err(e) = sqlx::query(set).execute(&mut *conn).await {
            failed.push((set, e));
        }
    }
    failed
}

/// The signed bigint key, `hashtextextended('kubeclaw-coordinator-singleton', 0)`.
pub async fn lock_key(conn: &mut PgConnection) -> Result<i64, sqlx::Error> {
    lock_key_for(conn, LOCK_NAME).await
}

/// The signed bigint key `hashtextextended(name, 0)` for any lock name.
pub async fn lock_key_for(conn: &mut PgConnection, name: &str) -> Result<i64, sqlx::Error> {
    let (k,): (i64,) = sqlx::query_as("SELECT hashtextextended($1, 0)")
        .bind(name)
        .fetch_one(conn)
        .await?;
    Ok(k)
}

/// The lock name of one coordinator instance (HA-D4): held for the life of its process on a dedicated connection.
pub fn instance_lock_name(id: Uuid) -> String {
    format!("kubeclaw-coordinator-instance:{id}")
}

/// `pg_backend_pid()` of `conn`.
pub async fn backend_pid(conn: &mut PgConnection) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(conn)
        .await
}

/// Whether backend `pid` holds the session advisory lock `key` (a non-acquiring `pg_locks` read). `classid` is the high 32 bits of the
/// key, `objid` the low 32 bits.
pub async fn lock_held_by(
    conn: &mut PgConnection,
    pid: i32,
    key: i64,
) -> Result<bool, sqlx::Error> {
    let (classid, objid) = ((key >> 32) & 0xFFFF_FFFF, key & 0xFFFF_FFFF);
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype = 'advisory' AND pid = $1 AND granted AND objsubid = 1 \
         AND classid = $2::bigint::oid AND objid = $3::bigint::oid \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))",
    )
    .bind(pid)
    .bind(classid)
    .bind(objid)
    .fetch_one(conn)
    .await
}

/// Whether `key` is free: `try_lock`, and on success `unlock` at once on the same connection. True means its holder is dead.
pub async fn lock_takeable(conn: &mut PgConnection, key: i64) -> Result<bool, sqlx::Error> {
    if try_lock(&mut *conn, key).await? {
        unlock(&mut *conn, key).await?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Whether consecutive statements on `conn` stay on one backend (no transaction pooler): `backend_pid`, `try_lock(probe_key)`, then in a
/// second statement `lock_held_by(pid, probe_key)`, then `unlock`. False means the statements did not stay on one backend.
pub async fn pooler_session_ok(
    conn: &mut PgConnection,
    probe_key: i64,
) -> Result<bool, sqlx::Error> {
    let pid = backend_pid(&mut *conn).await?;
    if !try_lock(&mut *conn, probe_key).await? {
        return Ok(false);
    }
    let held = lock_held_by(&mut *conn, pid, probe_key).await?;
    unlock(&mut *conn, probe_key).await?;
    Ok(held)
}

/// `pg_try_advisory_lock(key)` on `conn`.
pub async fn try_lock(conn: &mut PgConnection, key: i64) -> Result<bool, sqlx::Error> {
    let (got,): (bool,) = sqlx::query_as("SELECT pg_try_advisory_lock($1)")
        .bind(key)
        .fetch_one(conn)
        .await?;
    Ok(got)
}

/// `pg_advisory_unlock(key)` on `conn`.
pub async fn unlock(conn: &mut PgConnection, key: i64) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(key)
        .execute(conn)
        .await?;
    Ok(())
}

/// `SELECT 1`: whether the session still answers.
pub async fn ping(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(conn).await?;
    Ok(())
}

/// Pid, server start and backend start of `conn`'s own session, in one statement.
pub async fn read_identity(conn: &mut PgConnection) -> Result<LockIdentity, sqlx::Error> {
    let (pid, postmaster_start, backend_start): (i32, DateTime<Utc>, Option<DateTime<Utc>>) =
        sqlx::query_as(
            "SELECT pg_backend_pid(), pg_postmaster_start_time(), \
         (SELECT backend_start FROM pg_stat_activity WHERE pid = pg_backend_pid())",
        )
        .fetch_one(conn)
        .await?;
    Ok(LockIdentity {
        pid,
        backend_start,
        postmaster_start,
    })
}
