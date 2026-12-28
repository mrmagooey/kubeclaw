//! The one way a production pool is built: [`options`] (or [`guard`] on options a caller already shaped) makes every pooled connection
//! safe against a cancelled `begin()`.
//!
//! sqlx 0.8's `pool.begin()` sends `BEGIN` and only afterwards records that the connection is inside a transaction. A `begin()` future
//! dropped between the two (a `timeout`, a `select!` branch, a cancelled turn body) leaves the server inside a transaction while sqlx
//! believes it is not, so no rollback is queued and the connection returns to the pool "idle in transaction". The next user's writes
//! would then never commit, or would commit with an unrelated `COMMIT`. sqlx exposes no public view of the server's transaction status,
//! so [`guard`] installs a `before_acquire` hook that asks the server instead.
//!
//! The hook replaces sqlx's own acquire-time ping (`test_before_acquire(false)`): it is one simple-protocol query, which also
//! proves the connection is alive, so a healthy acquire makes the same single network exchange it made before (the server parses one
//! trivial statement instead of answering a bare `Sync`). Only a connection that is found inside a transaction pays a second
//! exchange, for the `ROLLBACK`, and that is logged.

use sqlx::pool::PoolConnectionMetadata;
use sqlx::postgres::{PgConnection, PgPoolOptions};
use sqlx::{Executor, Row};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

/// `now()` is the transaction start time and `statement_timestamp()` the start of the current statement; they are equal for a statement
/// run on its own (autocommit) and differ for any statement that follows a `BEGIN`. Run as a simple query: with the extended protocol
/// the implicit transaction starts at `Parse` and the statement time moves on at `Bind`, so the two differ even outside a transaction.
/// The release ping always separates a dropped `BEGIN` from this check by at least one network exchange, so the two timestamps differ.
const IN_TRANSACTION: &str = "SELECT now() <> statement_timestamp()";

/// Connections [`guard`]'s hook has found inside a transaction and rolled back since the process started.
static ROLLED_BACK: AtomicU64 = AtomicU64::new(0);

/// How many connections the hook has rolled back so far: zero while no `begin()` was ever cancelled in the window.
pub fn rolled_back_total() -> u64 {
    ROLLED_BACK.load(Ordering::Relaxed)
}

/// [`PgPoolOptions::new`] with [`guard`] applied. Use this instead of `PgPoolOptions::new()` for every pool the product runs.
///
/// Two rules keep the check from being bypassed, and a source scan in the coordinator's tests checks for the forbidden forms: production code builds
/// no pool except through this constructor, and never checks a connection out with `try_acquire`, `try_begin` or `try_begin_with`
/// (sqlx runs no `before_acquire` hook for those).
pub fn options() -> PgPoolOptions {
    guard(PgPoolOptions::new())
}

/// Installs the `before_acquire` check on `options` (and turns sqlx's own acquire ping off, because the check is the ping). Any
/// `before_acquire` or `test_before_acquire` the caller set earlier is replaced; set neither after this.
pub fn guard(options: PgPoolOptions) -> PgPoolOptions {
    options
        .test_before_acquire(false)
        .before_acquire(check_idle)
}

/// Leaves the connection outside any transaction: one query when it already is, a second `ROLLBACK` when it is not (or when the
/// open transaction is aborted, so the check itself failed with a database error). A transport error is returned and the pool drops
/// the connection.
fn check_idle(
    conn: &mut PgConnection,
    _meta: PoolConnectionMetadata,
) -> Pin<Box<dyn Future<Output = Result<bool, sqlx::Error>> + Send + '_>> {
    Box::pin(async move {
        let open = match Executor::fetch_one(&mut *conn, IN_TRANSACTION).await {
            Ok(row) => row.try_get::<bool, _>(0)?,
            // 25P02: the session is in an aborted transaction (state E); any other database error is a dead session.
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("25P02") => true,
            Err(e) => return Err(e),
        };
        if open {
            tracing::warn!("a pooled connection was found inside a transaction; rolling it back");
            Executor::execute(&mut *conn, "ROLLBACK").await?;
            ROLLED_BACK.fetch_add(1, Ordering::Relaxed);
        }
        Ok(true)
    })
}
