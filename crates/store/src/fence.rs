//! The turn fence (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D2, section 8 item 13).
//!
//! A turn runs under one `(owner_instance, execution)` pair. [`take_over`](crate::turn::take_over) changes the pair, so a write that
//! carries the pair it started with is stale exactly when another process took the row. A guarded write either checks the pair inline
//! (single statements) or calls [`fence`] first in its own transaction: `FOR SHARE` makes the check and a concurrent `take_over` (which
//! takes the row lock `FOR NO KEY UPDATE`) serialise in both directions.
//!
//! A row that does not exist is [`FenceState::Absent`] and passes: a turn without a durable row (a key-only admission, a test turn)
//! legitimately runs and writes. Only a row held by another owner or execution is `Lost`.

use sqlx::{PgConnection, PgExecutor, Row};
use std::fmt;
use uuid::Uuid;

use crate::turn::TurnRow;

/// The `(owner, execution)` pair a turn's writes carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    pub turn: Uuid,
    pub owner: Uuid,
    pub execution: i32,
}

impl Fence {
    /// The fence of the row as read: its owner and execution.
    pub fn of(row: &TurnRow) -> Fence {
        Fence {
            turn: row.id,
            owner: row.owner_instance,
            execution: row.execution,
        }
    }

    /// The fence of a row this process just admitted: execution 0, the first execution.
    pub fn fresh(turn: Uuid, owner: Uuid) -> Fence {
        Fence {
            turn,
            owner,
            execution: 0,
        }
    }
}

/// Another owner or execution holds the turn row (or it has ended under another holder): the writer is stale and must write nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fenced;

impl fmt::Display for Fenced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("turn fenced: another owner or execution holds the turn row")
    }
}

impl std::error::Error for Fenced {}

/// A guarded write's error: [`Fenced`], or a database error. A statement or lock timeout while waiting behind a taker (SQLSTATE
/// `57014`, `55P03`) is `Fenced` (HA-D2: the waiter cannot tell a slow taker from a lost row, and writing is the unsafe answer).
#[derive(Debug)]
pub enum FenceError {
    Fenced,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for FenceError {
    fn from(e: sqlx::Error) -> Self {
        let timed_out = e
            .as_database_error()
            .and_then(|d| d.code())
            .is_some_and(|c| c == "57014" || c == "55P03");
        if timed_out {
            FenceError::Fenced
        } else {
            FenceError::Db(e)
        }
    }
}

impl FenceError {
    /// For a caller whose error type is `sqlx::Error` (recovery's settle path, until it handles `Fenced` itself): a fenced write
    /// becomes a protocol error carrying the [`Fenced`] text.
    pub fn into_sqlx(self) -> sqlx::Error {
        match self {
            FenceError::Fenced => sqlx::Error::Protocol(Fenced.to_string()),
            FenceError::Db(e) => e,
        }
    }
}

impl fmt::Display for FenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FenceError::Fenced => Fenced.fmt(f),
            FenceError::Db(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for FenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FenceError::Fenced => Some(&Fenced),
            FenceError::Db(e) => Some(e),
        }
    }
}

/// Whether `e` is, or wraps, a fenced write.
pub fn is_fenced(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<Fenced>() || matches!(c.downcast_ref::<FenceError>(), Some(FenceError::Fenced))
    })
}

/// What a turn row says about a [`Fence`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FenceState {
    /// The row carries the fence's owner and execution.
    Held,
    /// No such row: passes.
    Absent,
    /// Another owner or execution holds the row (or it has ended).
    Lost,
}

/// Locks the turn row `FOR SHARE` in the caller's transaction and checks the fence: `Held` and `Absent` are `Ok`, `Lost` is
/// `Err(Fenced)`. The lock lasts to the end of the transaction, so a concurrent `take_over` waits for the caller's commit, and a
/// fence behind an open `take_over` waits and then sees the new pair.
pub async fn fence(conn: &mut PgConnection, f: &Fence) -> Result<(), FenceError> {
    let row: Option<(Uuid, i32, String)> =
        sqlx::query_as("SELECT owner_instance, execution, state FROM turn WHERE id = $1 FOR SHARE")
            .bind(f.turn)
            .fetch_optional(&mut *conn)
            .await?;
    match row {
        Some((owner, execution, state))
            if owner != f.owner || execution != f.execution || state == "ended" =>
        {
            Err(FenceError::Fenced)
        }
        _ => Ok(()),
    }
}

/// The fence's state without a lock (zero-row classification of an inline-predicate write, and the lease loop). An ended row of the
/// fence's own owner and execution is `Held`: a repeat of the first `end` is a no-op, not a lost turn.
pub async fn state(exec: impl PgExecutor<'_>, f: &Fence) -> Result<FenceState, sqlx::Error> {
    let row: Option<(Uuid, i32)> =
        sqlx::query_as("SELECT owner_instance, execution FROM turn WHERE id = $1")
            .bind(f.turn)
            .fetch_optional(exec)
            .await?;
    Ok(match row {
        None => FenceState::Absent,
        Some((o, e)) if o == f.owner && e == f.execution => FenceState::Held,
        Some(_) => FenceState::Lost,
    })
}

/// Opens the transaction of a guarded multi-statement write: with `Some(f)` the first statement is [`fence`] (its `FOR SHARE` lock lasts
/// to the commit), with `None` this is a plain `begin` (the write is not attributed to a turn: the old behaviour).
pub(crate) async fn begin_guarded(
    pool: &sqlx::PgPool,
    f: Option<&Fence>,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, FenceError> {
    let mut tx = pool.begin().await?;
    if let Some(f) = f {
        fence(&mut tx, f).await?;
    }
    Ok(tx)
}

/// Runs a guarded single-statement write and classifies a zero-row result in the SAME statement, so `exec` (a pool or a connection) is
/// used once. `update` is an `UPDATE turn SET ... WHERE id = $1 AND <conditions> AND owner_instance = $2 AND execution = $3` WITHOUT a
/// `RETURNING` clause; `bind` adds the parameters from `$4`. The row is read `FOR NO KEY UPDATE` in a sibling CTE: a locking read waits
/// behind a taker and then returns the NEWEST version of the row (a plain read would show the pre-takeover snapshot), so a write that
/// lost the race to a takeover is `Err(Fenced)`, not a quiet `false`. When the update itself changed the row the locking read finds it
/// already updated by this statement and returns nothing, which is fine: the count says it wrote.
pub(crate) async fn guarded<B>(
    exec: impl PgExecutor<'_>,
    f: &Fence,
    update: &str,
    bind: B,
) -> Result<bool, FenceError>
where
    B: for<'q> FnOnce(
        sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
    ) -> sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>,
{
    let sql = format!(
        "WITH cur AS (SELECT owner_instance, execution FROM turn WHERE id = $1 FOR NO KEY UPDATE), \
         upd AS ({update} RETURNING 1) \
         SELECT (SELECT count(*) FROM upd) AS n, (SELECT owner_instance FROM cur) AS o, (SELECT execution FROM cur) AS e"
    );
    let q = sqlx::query(&sql)
        .bind(f.turn)
        .bind(f.owner)
        .bind(f.execution);
    let row = bind(q).fetch_one(exec).await?;
    if row.try_get::<i64, _>("n")? == 1 {
        return Ok(true);
    }
    let lost = match (
        row.try_get::<Option<Uuid>, _>("o")?,
        row.try_get::<Option<i32>, _>("e")?,
    ) {
        (Some(o), Some(e)) => o != f.owner || e != f.execution,
        _ => false,
    };
    if lost {
        Err(FenceError::Fenced)
    } else {
        Ok(false)
    }
}
