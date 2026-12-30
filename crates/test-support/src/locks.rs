//! Lock-wait probes for tests that hold a lock and wait until another backend queues behind it.
//!
//! Every test of a binary has its own database on one shared server, and `pg_locks` and `pg_stat_activity` show every
//! database's backends, so a server-wide count also sees the lock waits of the tests running alongside and can return
//! before this test's own waiter queued. These probes count only backends of the CURRENT database. They read
//! `pg_stat_activity` (one row per backend) rather than filtering `pg_locks` by database: a row-lock waiter waits on a
//! `transactionid` lock whose `pg_locks.database` is NULL, so a database filter there never sees it.

use sqlx::PgPool;

/// Which waits [`waiting`] counts. The default counts every heavyweight lock wait of this database.
#[derive(Debug, Clone, Copy, Default)]
pub struct LockWait<'a> {
    /// Only waits on this lock type (`pg_stat_activity.wait_event`: `advisory`, `transactionid`, `tuple`, `relation`, ..).
    pub event: Option<&'a str>,
    /// Only backends whose current statement matches this `LIKE` pattern.
    pub query_like: Option<&'a str>,
}

impl<'a> LockWait<'a> {
    /// Every lock wait of this database.
    pub fn any() -> Self {
        Self::default()
    }

    /// Waits on an advisory lock.
    pub fn advisory() -> Self {
        Self {
            event: Some("advisory"),
            query_like: None,
        }
    }

    /// Waits of backends whose statement matches the `LIKE` pattern `pattern`.
    pub fn query(pattern: &'a str) -> Self {
        Self {
            event: None,
            query_like: Some(pattern),
        }
    }
}

/// The number of OTHER backends of this database waiting on a lock, as `which` narrows it.
pub async fn waiting(pool: &PgPool, which: LockWait<'_>) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_stat_activity \
         WHERE datname = current_database() AND wait_event_type = 'Lock' AND pid <> pg_backend_pid() \
           AND ($1::text IS NULL OR wait_event = $1) AND ($2::text IS NULL OR query LIKE $2)",
    )
    .bind(which.event)
    .bind(which.query_like)
    .fetch_one(pool)
    .await
    .expect("count lock waits")
}
