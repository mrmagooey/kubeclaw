//! The SQL of the coordinator singleton lock (docs/specs/2026-12-02-v2-runtime-safety.md section 1): a Postgres SESSION advisory lock
//! on a dedicated connection. The coordinator's `singleton` module owns the connection, the wait and the watchdog loop; every statement
//! it runs is here (the store boundary, `docs/specs/2026-11-30-v2-store-boundary.md`).

use chrono::{DateTime, Utc};
use sqlx::PgConnection;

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

/// One `pg_locks` row for the lock joined to `pg_stat_activity`, plus the server's start time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HolderRow {
    pub pid: i32,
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
    let (k,): (i64,) = sqlx::query_as("SELECT hashtextextended($1, 0)")
        .bind(LOCK_NAME)
        .fetch_one(conn)
        .await?;
    Ok(k)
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

/// The holder of advisory key `$1` in the current database. Postgres stores a bigint key as `classid` = high 32 bits, `objid` = low
/// 32 bits and `objsubid` = 1; the key is signed, so both halves are masked before the `oid` cast.
pub const HOLDER_SQL: &str =
    "SELECT l.pid, a.backend_start, pg_postmaster_start_time() AS postmaster_start \
FROM pg_locks l LEFT JOIN pg_stat_activity a ON a.pid = l.pid \
WHERE l.locktype = 'advisory' AND l.objsubid = 1 AND l.granted \
AND l.database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
AND l.classid = (($1::bigint >> 32) & 4294967295)::oid \
AND l.objid = ($1::bigint & 4294967295)::oid";

/// Reads the holder of `key` with [`HOLDER_SQL`].
pub async fn read_holder(
    conn: &mut PgConnection,
    key: i64,
) -> Result<Option<HolderRow>, sqlx::Error> {
    let row: Option<(i32, Option<DateTime<Utc>>, DateTime<Utc>)> = sqlx::query_as(HOLDER_SQL)
        .bind(key)
        .fetch_optional(conn)
        .await?;
    Ok(row.map(|(pid, backend_start, postmaster_start)| HolderRow {
        pid,
        backend_start,
        postmaster_start,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_holder_sql_masks_both_halves_and_asks_for_the_granted_session_lock() {
        for needle in [
            "objsubid = 1",
            "l.granted",
            "& 4294967295)::oid",
            "current_database()",
            "locktype = 'advisory'",
        ] {
            assert!(HOLDER_SQL.contains(needle), "{needle}");
        }
        assert_eq!(HOLDER_SQL.matches("4294967295").count(), 2);
    }
}
