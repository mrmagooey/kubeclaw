//! The login limiter as rows (HA-D19): brute-force state for `POST /v1/session` shared by every replica. Two independent counters, one per
//! attempted username (`user:` keys) and one per source IP (`ip:` keys), each counting CONSECUTIVE failures: after `FREE_FAILURES` the key is
//! backed off for 1 s, doubling per further failure up to 15 min. The semantics are those of the former in-memory limiter.
//!
//! Check-and-reserve is one transaction: `INSERT .. ON CONFLICT DO NOTHING` for each key, then `SELECT .. FOR UPDATE`, always `ip:` before
//! `user:` so two logins cannot deadlock. An admitted attempt counts as a provisional failure through `in_flight`; a reservation whose row
//! has been untouched for `RESERVE_STALE_SECS` (its process died) is folded into `failures` at the next reserve. Time is the
//! transaction's own `now()` unless a test passes one.

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Transaction};
use std::time::Duration;

pub const FREE_FAILURES: u32 = 5;
pub const INITIAL_BACKOFF_SECS: i64 = 1;
pub const MAX_BACKOFF_SECS: i64 = 15 * 60;
pub const IDLE_PRUNE_SECS: i64 = 15 * 60;
pub const RESERVE_STALE_SECS: i64 = 60;
pub const DEFAULT_MAX_ENTRIES: usize = 10_000;
/// Usernames are attacker-controlled; keys are cut to this many bytes.
const MAX_KEY_BYTES: usize = 256;

/// Table-size cap per key kind.
#[derive(Debug, Clone, Copy)]
pub struct Caps {
    pub max_entries: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }
}

/// The outcome of a check-and-reserve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserve {
    Admitted,
    /// `audit` is true for the first refusal of a window per key: write one audit row.
    Refused {
        wait: Duration,
        audit: bool,
    },
}

/// 1 s at the 5th consecutive failure, doubling thereafter, capped at 15 min.
pub fn backoff_secs(failures: u32) -> i64 {
    let doublings = failures.saturating_sub(FREE_FAILURES).min(20);
    (INITIAL_BACKOFF_SECS << doublings).min(MAX_BACKOFF_SECS)
}

fn cut(s: &str) -> &str {
    let mut end = s.len().min(MAX_KEY_BYTES);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Cut, then escaped so a NUL (which a `text` column refuses) cannot turn a bad username into a 500; `\\` is escaped too so the
/// mapping stays injective.
fn clean(s: &str) -> String {
    cut(s).replace('\\', "\\\\").replace('\0', "\\0")
}

fn ukey(s: &str) -> String {
    format!("user:{}", clean(s))
}

fn ikey(s: &str) -> String {
    format!("ip:{}", clean(s))
}

/// The keys to touch, `ip:` first (the lock order).
fn ordered(user: Option<&str>, ip: &str) -> Vec<String> {
    let mut v = vec![ikey(ip)];
    v.extend(user.filter(|u| !u.is_empty()).map(ukey));
    v
}

#[derive(Debug, Clone, sqlx::FromRow)]
struct Row {
    failures: i32,
    in_flight: i32,
    blocked_secs: f64,
    audited: bool,
    /// Freshness clock: `updated_at` is touched by every reserve, so a hot key keeps deferring the stale fold of an old reservation.
    idle_secs: f64,
    is_new: bool,
}

impl Row {
    /// Can one more attempt be admitted? `Err(wait)` if not (the in-memory `Table::admit`).
    fn admit(&self) -> Result<(), Duration> {
        if self.blocked_secs > 0.0 {
            return Err(Duration::from_secs_f64(self.blocked_secs));
        }
        // Past the free failures the key admits one attempt at a time; below them in-flight attempts count as provisional failures.
        let base = (self.failures.max(0) as u32).min(FREE_FAILURES - 1);
        if base + self.in_flight.max(0) as u32 >= FREE_FAILURES {
            return Err(Duration::from_secs(INITIAL_BACKOFF_SECS as u64));
        }
        Ok(())
    }

    /// Whether the reservations of this row belong to a dead process.
    fn stale(&self) -> bool {
        self.in_flight > 0 && self.idle_secs > RESERVE_STALE_SECS as f64
    }
}

struct Locked {
    key: String,
    row: Row,
    is_new: bool,
}

async fn resolve_now(
    tx: &mut Transaction<'_, Postgres>,
    now: Option<DateTime<Utc>>,
) -> sqlx::Result<DateTime<Utc>> {
    match now {
        Some(n) => Ok(n),
        None => {
            sqlx::query_scalar("SELECT now()")
                .fetch_one(&mut **tx)
                .await
        }
    }
}

fn prefix_of(key: &str) -> &str {
    &key[..key.find(':').map_or(0, |i| i + 1)]
}

async fn count_kind(tx: &mut Transaction<'_, Postgres>, prefix: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT count(*) FROM login_attempt WHERE starts_with(key, $1)")
        .bind(prefix)
        .fetch_one(&mut **tx)
        .await
}

/// Room for the NEW row `key`: evicts the oldest idle, not-blocked, not-in-flight rows of the same kind while the table is over `caps`.
/// False (refuse) if nothing more can be evicted.
async fn make_room(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    now: DateTime<Utc>,
    caps: Caps,
) -> sqlx::Result<bool> {
    let prefix = prefix_of(key);
    let n = count_kind(tx, prefix).await?;
    let over = n - caps.max_entries as i64;
    if over <= 0 {
        return Ok(true);
    }
    // Idle rows first (they are the oldest); rows locked by another transaction are skipped, never waited for.
    sqlx::query(
        "DELETE FROM login_attempt WHERE key IN (\
           SELECT key FROM login_attempt \
           WHERE starts_with(key, $1) AND key <> $2 AND in_flight = 0 AND backoff_until <= $3 \
           ORDER BY updated_at LIMIT $4 FOR UPDATE SKIP LOCKED)",
    )
    .bind(prefix)
    .bind(key)
    .bind(now)
    .bind(over)
    .execute(&mut **tx)
    .await?;
    Ok(count_kind(tx, prefix).await? <= caps.max_entries as i64)
}

/// The former in-memory limiter forgot a key idle for `IDLE_PRUNE_SECS`: such a row (no live backoff, nothing in flight) starts afresh.
async fn forget_idle(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    row: &mut Row,
) -> sqlx::Result<()> {
    if !row.is_new
        && row.failures > 0
        && row.in_flight == 0
        && row.blocked_secs <= 0.0
        && row.idle_secs > IDLE_PRUNE_SECS as f64
    {
        sqlx::query("UPDATE login_attempt SET failures = 0, audited = false WHERE key = $1")
            .bind(key)
            .execute(&mut **tx)
            .await?;
        row.failures = 0;
        row.audited = false;
    }
    Ok(())
}

/// Locks the EXISTING row of `key` without creating one (`None` if there is none): a refusal that is already decided by the other key
/// only needs this row for its wait and audit, and must not cost an upsert, a size check or a delete.
async fn peek_row(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    now: DateTime<Utc>,
) -> sqlx::Result<Option<Locked>> {
    let row: Option<Row> = sqlx::query_as(
        "SELECT failures, in_flight, \
                CASE WHEN backoff_until > $2 THEN EXTRACT(EPOCH FROM (backoff_until - $2))::float8 ELSE 0::float8 END AS blocked_secs, \
                audited, EXTRACT(EPOCH FROM ($2 - updated_at))::float8 AS idle_secs, false AS is_new \
         FROM login_attempt WHERE key = $1 FOR UPDATE",
    )
    .bind(key)
    .bind(now)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(mut row) = row else { return Ok(None) };
    forget_idle(tx, key, &mut row).await?;
    Ok(Some(Locked {
        key: key.to_string(),
        row,
        is_new: false,
    }))
}

/// Insert-if-missing then lock the row of `key`. `None`: a new key at a full table, its fresh row already deleted (fails closed).
async fn lock_row(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    now: DateTime<Utc>,
    caps: Caps,
) -> sqlx::Result<Option<Locked>> {
    // One atomic upsert: the conflict branch locks the existing row, so it cannot vanish between insert and lock.
    let row: Row = sqlx::query_as(
        "INSERT INTO login_attempt AS t (key, updated_at) VALUES ($1, $2) \
         ON CONFLICT (key) DO UPDATE SET key = EXCLUDED.key \
         RETURNING failures, in_flight, \
                CASE WHEN backoff_until > $2 THEN EXTRACT(EPOCH FROM (backoff_until - $2))::float8 ELSE 0::float8 END AS blocked_secs, \
                audited, EXTRACT(EPOCH FROM ($2 - t.updated_at))::float8 AS idle_secs, (xmax = 0) AS is_new",
    )
    .bind(key)
    .bind(now)
    .fetch_one(&mut **tx)
    .await?;
    let mut row = row;
    let is_new = row.is_new;
    forget_idle(tx, key, &mut row).await?;
    if is_new && !make_room(tx, key, now, caps).await? {
        delete_key(tx, key).await?;
        return Ok(None);
    }
    Ok(Some(Locked {
        key: key.to_string(),
        row,
        is_new,
    }))
}

async fn delete_key(tx: &mut Transaction<'_, Postgres>, key: &str) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM login_attempt WHERE key = $1")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Folds the reservations of a dead process into failures (as of `now`).
async fn fold_stale(
    tx: &mut Transaction<'_, Postgres>,
    l: &mut Locked,
    now: DateTime<Utc>,
) -> sqlx::Result<()> {
    if !l.row.stale() {
        return Ok(());
    }
    let failures = l.row.failures.saturating_add(l.row.in_flight).max(0) as u32;
    let backoff = if failures >= FREE_FAILURES {
        backoff_secs(failures)
    } else {
        0
    };
    sqlx::query(
        "UPDATE login_attempt SET failures = $2, in_flight = 0, audited = false, updated_at = $3, \
         backoff_until = CASE WHEN $4 > 0 THEN $3 + make_interval(secs => $4::double precision) ELSE backoff_until END \
         WHERE key = $1",
    )
    .bind(&l.key)
    .bind(failures as i32)
    .bind(now)
    .bind(backoff)
    .execute(&mut **tx)
    .await?;
    l.row.failures = failures as i32;
    l.row.in_flight = 0;
    l.row.audited = false;
    l.row.blocked_secs = backoff as f64;
    Ok(())
}

/// Atomically checks both keys and, if both admit, reserves a slot on each. `user_key: None` (an empty username) has no per-user counter.
/// `now: None` reads the transaction's `now()`.
pub async fn reserve_at(
    pool: &PgPool,
    now: Option<DateTime<Utc>>,
    user_key: Option<&str>,
    ip_key: &str,
    caps: Caps,
) -> sqlx::Result<Reserve> {
    let mut tx = pool.begin().await?;
    let now = resolve_now(&mut tx, now).await?;
    let mut locked = Vec::new();
    let mut full = false;
    let mut ip_refuses = false;
    for k in ordered(user_key, ip_key) {
        // `ip:` comes first; once it refuses, a `user:` key is only read, never created (an attacker on a backed-off IP spraying
        // random usernames must not cost upserts and size scans).
        let got = if ip_refuses {
            peek_row(&mut tx, &k, now).await?
        } else {
            lock_row(&mut tx, &k, now, caps).await?
        };
        match got {
            Some(mut l) => {
                fold_stale(&mut tx, &mut l, now).await?;
                ip_refuses |= l.row.admit().is_err();
                locked.push(l);
            }
            None if ip_refuses => {}
            None => full = true,
        }
    }
    let verdicts: Vec<Result<(), Duration>> = locked.iter().map(|l| l.row.admit()).collect();
    if !full && verdicts.iter().all(Result::is_ok) {
        for l in &locked {
            sqlx::query(
                "UPDATE login_attempt SET in_flight = in_flight + 1, updated_at = $2 WHERE key = $1",
            )
            .bind(&l.key)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        return Ok(Reserve::Admitted);
    }
    let mut audit = false;
    let mut wait: Option<Duration> = None;
    for (l, v) in locked.iter().zip(&verdicts) {
        match v {
            Err(w) => {
                wait = wait.max(Some(*w));
                if !l.row.audited {
                    audit = true;
                    sqlx::query("UPDATE login_attempt SET audited = true WHERE key = $1")
                        .bind(&l.key)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            // A fresh row of an admitted key must not outlive a refusal.
            Ok(()) if l.is_new => delete_key(&mut tx, &l.key).await?,
            Ok(()) => {}
        }
    }
    tx.commit().await?;
    Ok(Reserve::Refused {
        wait: wait.unwrap_or(Duration::from_secs(MAX_BACKOFF_SECS as u64)),
        audit,
    })
}

/// Turns a reservation (or, without one, a bare event) into a failure on both keys.
pub async fn fail_at(
    pool: &PgPool,
    now: Option<DateTime<Utc>>,
    user_key: Option<&str>,
    ip_key: &str,
    caps: Caps,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    let now = resolve_now(&mut tx, now).await?;
    for k in ordered(user_key, ip_key) {
        let Some(l) = lock_row(&mut tx, &k, now, caps).await? else {
            continue;
        };
        let failures = l.row.failures.saturating_add(1).max(0) as u32;
        sqlx::query(
            "UPDATE login_attempt SET in_flight = GREATEST(in_flight - 1, 0), failures = $2, updated_at = $3, audited = false, \
             backoff_until = CASE WHEN $4 > 0 THEN $3 + make_interval(secs => $4::double precision) ELSE backoff_until END \
             WHERE key = $1",
        )
        .bind(&l.key)
        .bind(failures as i32)
        .bind(now)
        .bind(if failures >= FREE_FAILURES {
            backoff_secs(failures)
        } else {
            0
        })
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Success: the user counter is cleared; the IP's slot is freed but its failures stay (they decay by time alone, so one valid account
/// cannot launder a spraying IP). Other in-flight attempts keep their slots.
pub async fn succeed_at(
    pool: &PgPool,
    now: Option<DateTime<Utc>>,
    user_key: Option<&str>,
    ip_key: &str,
) -> sqlx::Result<()> {
    let mut tx = pool.begin().await?;
    // Counter resets need no clock; `now` is kept for symmetry with the other `_at` forms.
    let _ = now;
    let ip = ikey(ip_key);
    // Same lock order as reserve: ip first.
    sqlx::query("UPDATE login_attempt SET in_flight = GREATEST(in_flight - 1, 0) WHERE key = $1")
        .bind(&ip)
        .execute(&mut *tx)
        .await?;
    // An empty username has no per-user counter.
    if let Some(u) = user_key.filter(|u| !u.is_empty()) {
        sqlx::query(
            "UPDATE login_attempt SET in_flight = GREATEST(in_flight - 1, 0), failures = 0, \
             backoff_until = '-infinity', audited = false WHERE key = $1",
        )
        .bind(ukey(u))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query("DELETE FROM login_attempt WHERE key = ANY($1) AND in_flight = 0 AND failures = 0")
        .bind(ordered(user_key, ip_key))
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

/// Releases a reservation without counting it either way (tests).
#[doc(hidden)]
pub async fn release_at(pool: &PgPool, user_key: Option<&str>, ip_key: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE login_attempt SET in_flight = GREATEST(in_flight - 1, 0) WHERE key = ANY($1)",
    )
    .bind(ordered(user_key, ip_key))
    .execute(pool)
    .await?;
    Ok(())
}

/// Rows per key kind: `(user, ip)` (tests).
#[doc(hidden)]
pub async fn key_counts(pool: &PgPool) -> sqlx::Result<(i64, i64)> {
    sqlx::query_as(
        "SELECT count(*) FILTER (WHERE starts_with(key, 'user:')), count(*) FILTER (WHERE starts_with(key, 'ip:')) FROM login_attempt",
    )
    .fetch_one(pool)
    .await
}

/// Deletes rows idle past `IDLE_PRUNE_SECS`, whatever their `in_flight`, except active backoffs; returns how many.
pub async fn prune_idle(pool: &PgPool) -> sqlx::Result<u64> {
    let r = sqlx::query(
        "DELETE FROM login_attempt WHERE key IN (\
           SELECT key FROM login_attempt \
           WHERE updated_at < now() - make_interval(secs => $1::double precision) AND backoff_until <= now() \
           ORDER BY key FOR UPDATE SKIP LOCKED)",
    )
    .bind(IDLE_PRUNE_SECS as f64)
    .execute(pool)
    .await?;
    Ok(r.rows_affected())
}
