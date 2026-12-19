//! Conversation slots in Postgres (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9, HA-D10; migration `0114`).
//!
//! One `running` row per conversation key is the slot (a unique partial index); `queued` rows wait in `queue_seq` order. Every taker of
//! a slot (an inbound admission, a schedule fire, a delivery, a maintenance holder) serialises on the per-key ADMISSION LOCK, a
//! transaction-level advisory lock, so "no row holds the key, insert `running`" is not a race, and a cancel flagger ordered before or
//! after an admission never sees a half state. The unique index is the backstop: a violation demotes an inbound admission to `queued`
//! and is [`InsertRunning::SlotBusy`] elsewhere.
//!
//! Everything here runs on the CALLER's connection (and so inside its transaction) except [`promote`], one statement.

use crate::fence::Fence;
use crate::inbound::try_mark_inbound_seen;
use crate::signal::{notify, Channel};
use crate::turn::{insert_row, is_slot_violation, secs, NewTurn, TurnKind, TurnState};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgExecutor, PgPool, Row};
use std::time::Duration;
use uuid::Uuid;

pub use crate::turn::InsertRunning;

/// How long a blocking admission or flag waits for the admission lock; a timeout fails closed (an `Err`, SQLSTATE `55P03`).
pub const ADMISSION_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// The most `kc_cancel` notifies one flag statement sends; the owners' poll covers the rest.
pub const MAX_CANCEL_NOTIFIES: usize = 500;

/// The payload of `kc_queue` for a key: the lowercase hex SHA-256 of `<octet_length(instance)>:<instance>:<ref>`. The twin of the
/// trigger of migration 0114 (`turn_notify_slot_free`); a test pins them equal for non-ASCII text.
pub fn key_hash(instance: &str, conversation_ref: &str) -> String {
    let mut h = Sha256::new();
    h.update(format!("{}:{instance}:{conversation_ref}", instance.len()));
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// The advisory-lock key text of one conversation (the instance is length-prefixed so `("a:b", "c")` and `("a", "b:c")` differ).
pub fn admission_key(instance: &str, conversation_ref: &str) -> String {
    format!(
        "turn_admit:{}:{instance}:{conversation_ref}",
        instance.len()
    )
}

/// The queue caps of one key (HA-D9): `queued` rows per key, and per owner within the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    pub per_key: i64,
    pub per_owner: i64,
    /// The admitting replica is draining (HA-D22): the row is stored `queued` even when the key is free, so a peer runs it.
    pub force_queued: bool,
}

/// What [`admit_active`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admit {
    /// The key was free: the row is `running`.
    Running,
    /// The key is held (or a queued head waits): the row is `queued` at `queue_seq`.
    Queued { queue_seq: i64 },
    /// The dedupe key was already recorded: nothing was written.
    Duplicate,
    /// The key already holds `Caps::per_key` queued rows: nothing was written (the dedupe key is not recorded).
    QueueFull,
    /// The owner already holds `Caps::per_owner` queued rows of the key: nothing was written.
    OwnerCap,
}

async fn set_lock_timeout(conn: &mut PgConnection, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT set_config('lock_timeout', $1, true)")
        .bind(value)
        .execute(conn)
        .await?;
    Ok(())
}

/// Debug builds only: a transaction-level advisory lock taken by an earlier statement and still held now proves the connection is
/// inside a transaction block (outside one the lock would have been released at the end of its own statement). Every function of this
/// module that takes the admission lock REQUIRES the caller's transaction; without it the lock protects nothing.
async fn debug_assert_in_transaction(conn: &mut PgConnection) -> Result<(), sqlx::Error> {
    if cfg!(debug_assertions) {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'advisory' AND granted",
        )
        .fetch_one(conn)
        .await?;
        debug_assert!(
            held > 0,
            "turn_slot: the admission lock was taken outside a transaction"
        );
    }
    Ok(())
}

async fn lock_key(
    conn: &mut PgConnection,
    instance: &str,
    conversation_ref: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(admission_key(instance, conversation_ref))
        .execute(&mut *conn)
        .await?;
    debug_assert_in_transaction(conn).await
}

/// Takes the admission lock of a key, waiting at most [`ADMISSION_LOCK_TIMEOUT`], and returns the `lock_timeout` setting that was in
/// force (the caller restores it with [`restore_lock_timeout`] so the wait bound does not leak into its transaction).
async fn lock_admission(
    conn: &mut PgConnection,
    instance: &str,
    conversation_ref: &str,
) -> Result<String, sqlx::Error> {
    let prev: String = sqlx::query_scalar("SELECT current_setting('lock_timeout')")
        .fetch_one(&mut *conn)
        .await?;
    set_lock_timeout(conn, &format!("{}ms", ADMISSION_LOCK_TIMEOUT.as_millis())).await?;
    lock_key(conn, instance, conversation_ref).await?;
    Ok(prev)
}

async fn restore_lock_timeout(conn: &mut PgConnection, prev: &str) -> Result<(), sqlx::Error> {
    set_lock_timeout(conn, prev).await
}

/// Tries the admission lock of a key without waiting (held to the end of the caller's transaction, which is required); `false` = busy.
pub async fn try_lock_admission(
    conn: &mut PgConnection,
    instance: &str,
    conversation_ref: &str,
) -> Result<bool, sqlx::Error> {
    let got: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(admission_key(instance, conversation_ref))
        .fetch_one(&mut *conn)
        .await?;
    if got {
        debug_assert_in_transaction(conn).await?;
    }
    Ok(got)
}

/// The statement of [`occupied`] (public so the plan test can EXPLAIN it).
#[doc(hidden)]
pub const OCCUPIED_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 \
                                AND state IN ('running', 'queued'))";

/// The statement of the admission count (public so the plan test can EXPLAIN it).
#[doc(hidden)]
pub const HOLDING_SQL: &str = "SELECT count(*) FILTER (WHERE state = 'running') AS running, \
                count(*) FILTER (WHERE state = 'queued') AS queued, \
                count(*) FILTER (WHERE state = 'queued' AND principal_id = $3 AND owner_subject IS NOT DISTINCT FROM $4) AS owner_queued \
         FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 AND state IN ('running', 'queued')";

/// True when any `running` or `queued` row holds the key (today's "busy").
pub async fn occupied(
    exec: impl PgExecutor<'_>,
    instance: &str,
    conversation_ref: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(OCCUPIED_SQL)
        .bind(instance)
        .bind(conversation_ref)
        .fetch_one(exec)
        .await
}

/// What the key holds, for one admission.
struct Holding {
    running: i64,
    queued: i64,
    owner_queued: i64,
}

async fn holding(conn: &mut PgConnection, row: &NewTurn) -> Result<Holding, sqlx::Error> {
    let r = sqlx::query(HOLDING_SQL)
        .bind(&row.channel_instance_id)
        .bind(&row.conversation_ref)
        .bind(row.principal_id)
        .bind(&row.owner_subject)
        .fetch_one(conn)
        .await?;
    Ok(Holding {
        running: r.try_get("running")?,
        queued: r.try_get("queued")?,
        owner_queued: r.try_get("owner_queued")?,
    })
}

/// Admits an inbound row in the caller's transaction (HA-D9). Takes the admission lock (waits at most 2 s; a timeout is an `Err`),
/// checks the caps against the `queued` rows, records the dedupe key, and inserts `running` only when the key holds no `running` and no
/// `queued` row (a newcomer never passes a queued head); otherwise `queued`. The `running` insert runs in a savepoint: a unique
/// violation of the slot index (a row the lock does not cover) demotes it to a `queued` insert in the same transaction. A cap refusal
/// returns before the key is recorded; an already recorded key is `Duplicate` before any cap is looked at. REQUIRES the caller's
/// transaction (the admission lock is transaction-level; debug builds assert it).
pub async fn admit_active(
    conn: &mut PgConnection,
    dedupe: Option<&str>,
    row: &NewTurn,
    caps: Caps,
) -> Result<Admit, sqlx::Error> {
    let prev = lock_admission(conn, &row.channel_instance_id, &row.conversation_ref).await?;
    let out = admit_locked(conn, dedupe, row, caps).await?;
    restore_lock_timeout(conn, &prev).await?;
    Ok(out)
}

async fn already_seen(
    conn: &mut PgConnection,
    instance: &str,
    key: &str,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM inbound_seen WHERE channel_instance_id = $1 AND dedupe_key = $2)",
    )
    .bind(instance)
    .bind(key)
    .fetch_one(conn)
    .await
}

async fn admit_locked(
    conn: &mut PgConnection,
    dedupe: Option<&str>,
    row: &NewTurn,
    caps: Caps,
) -> Result<Admit, sqlx::Error> {
    // A redelivery answers Duplicate whatever the queue holds; the key is only RECORDED after the caps pass.
    if let Some(key) = dedupe {
        if already_seen(conn, &row.channel_instance_id, key).await? {
            return Ok(Admit::Duplicate);
        }
    }
    let held = holding(conn, row).await?;
    let busy = held.running > 0 || held.queued > 0;
    if busy && held.queued >= caps.per_key {
        return Ok(Admit::QueueFull);
    }
    if busy && held.owner_queued >= caps.per_owner {
        return Ok(Admit::OwnerCap);
    }
    if let Some(key) = dedupe {
        if !try_mark_inbound_seen(&mut *conn, &row.channel_instance_id, key).await? {
            return Ok(Admit::Duplicate);
        }
    }
    if !busy && !caps.force_queued {
        let mut sp = sqlx::Connection::begin(&mut *conn).await?;
        match insert_row(&mut sp, row, TurnState::Running).await {
            Ok(_) => {
                sp.commit().await?;
                return Ok(Admit::Running);
            }
            Err(e) if is_slot_violation(&e) => sp.rollback().await?,
            Err(e) => return Err(e),
        }
    }
    let queue_seq = insert_row(conn, row, TurnState::Queued).await?;
    Ok(Admit::Queued { queue_seq })
}

/// Takes a conversation slot for a maintenance holder (retention, conversation delete, erase, orphan heal) in the caller's
/// transaction: try-locks the key, checks occupancy (`require_empty`: no `running` and no `queued` row; otherwise no `running` row) and
/// inserts `row` as a `running` row of kind `maintenance`. `false` = busy (lock held, key occupied or the slot index refused it);
/// nothing was written and the transaction is still usable. REQUIRES the caller's transaction. A `false` return KEEPS the admission lock
/// when it was taken (it is held to the end of the transaction): the caller must end the transaction promptly.
pub async fn acquire_maintenance(
    conn: &mut PgConnection,
    row: &NewTurn,
    require_empty: bool,
) -> Result<bool, sqlx::Error> {
    debug_assert_eq!(row.kind, TurnKind::Maintenance);
    let (instance, key) = (&row.channel_instance_id, &row.conversation_ref);
    if !try_lock_admission(conn, instance, key).await? {
        return Ok(false);
    }
    let held: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM turn WHERE channel_instance_id = $1 AND conversation_ref = $2 \
                        AND (state = 'running' OR ($3 AND state = 'queued')))",
    )
    .bind(instance)
    .bind(key)
    .bind(require_empty)
    .fetch_one(&mut *conn)
    .await?;
    if held {
        return Ok(false);
    }
    Ok(crate::turn::insert_running(conn, row).await? == InsertRunning::Inserted)
}

/// What [`promote`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Promote {
    /// The row is `running` under the fence (this call, or an earlier one with the same fence).
    Promoted,
    /// The row waits: a row of the key runs, or it is not the head yet.
    NotYet,
    /// The row carries a cancel request (and is still `queued`); its waiter ends it.
    Cancelled { by: Option<Uuid> },
    /// The row has ended or is gone.
    Ended,
    /// Another owner or execution holds the row (a takeover): the caller is stale.
    Fenced,
}

/// `queued -> running` by compare-and-set: only the head (minimum `queue_seq`) of its key, only while no row of the key runs, only
/// under the fence's owner and execution, and not while flagged. A unique violation of the slot index (a `running` row the check
/// could not see) is `NotYet`. Zero rows updated are classified by one read of the row.
pub async fn promote(pool: &PgPool, f: &Fence, lease: Duration) -> Result<Promote, sqlx::Error> {
    let res = sqlx::query(
        "UPDATE turn t SET state = 'running', started_at = now(), lease_until = now() + make_interval(secs => $4) \
         WHERE t.id = $1 AND t.state = 'queued' AND t.owner_instance = $2 AND t.execution = $3 AND t.cancel_requested_at IS NULL \
           AND NOT EXISTS (SELECT 1 FROM turn r WHERE r.channel_instance_id = t.channel_instance_id \
                           AND r.conversation_ref = t.conversation_ref AND r.state = 'running') \
           AND t.queue_seq = (SELECT min(q.queue_seq) FROM turn q WHERE q.channel_instance_id = t.channel_instance_id \
                              AND q.conversation_ref = t.conversation_ref AND q.state = 'queued')",
    )
    .bind(f.turn)
    .bind(f.owner)
    .bind(f.execution)
    .bind(secs(lease))
    .execute(pool)
    .await;
    match res {
        Ok(r) if r.rows_affected() == 1 => Ok(Promote::Promoted),
        Ok(_) => classify(pool, f).await,
        Err(e) if is_slot_violation(&e) => Ok(Promote::NotYet),
        Err(e) => Err(e),
    }
}

/// Why a [`promote`] updated nothing: the row's state, read once.
async fn classify(pool: &PgPool, f: &Fence) -> Result<Promote, sqlx::Error> {
    let row = sqlx::query(
        "SELECT state, owner_instance, execution, cancel_requested_at IS NOT NULL AS flagged, cancel_requested_by FROM turn WHERE id = $1",
    )
    .bind(f.turn)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(Promote::Ended);
    };
    let state: String = row.try_get("state")?;
    let ours = row.try_get::<Uuid, _>("owner_instance")? == f.owner
        && row.try_get::<i32, _>("execution")? == f.execution;
    Ok(match (state.as_str(), ours) {
        ("ended", _) => Promote::Ended,
        (_, false) => Promote::Fenced,
        ("running", true) => Promote::Promoted,
        _ if row.try_get::<bool, _>("flagged")? => Promote::Cancelled {
            by: row.try_get("cancel_requested_by")?,
        },
        _ => Promote::NotYet,
    })
}

/// Takes over a `queued` row for `me` ([`crate::turn::take_over`] plus `admitted_by = me`, bumping `execution`, so the former holder's
/// [`promote`] is `Fenced`), only while the row still carries `seen`'s owner and execution (the pair the caller read). `false` when the
/// row is not `queued`, or another replica claimed or took it since the read. The caller holds the row lock of its read
/// (`FOR UPDATE SKIP LOCKED`, as [`crate::turn::claim_recoverable_excluding`] takes it) in the same transaction, so nobody else can
/// change the row in between; the predicates keep the write a compare-and-set for a caller that read without the lock.
pub async fn claim_queued(
    conn: &mut PgConnection,
    seen: &Fence,
    me: Uuid,
    lease: Duration,
) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET owner_instance = $2, admitted_by = $2, lease_until = now() + make_interval(secs => $3), \
                         execution = execution + 1 \
         WHERE id = $1 AND state = 'queued' AND owner_instance = $4 AND execution = $5",
    )
    .bind(seen.turn)
    .bind(me)
    .bind(secs(lease))
    .bind(seen.owner)
    .bind(seen.execution)
    .execute(conn)
    .await?
    .rows_affected()
        == 1)
}

/// Clears `admitted_by` on `me`'s own `queued` rows so any replica may claim them (R11's drain calls this); returns how many.
pub async fn clear_admitted_by(exec: impl PgExecutor<'_>, me: Uuid) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE turn SET admitted_by = NULL WHERE admitted_by = $1 AND state = 'queued'",
    )
    .bind(me)
    .execute(exec)
    .await?
    .rows_affected())
}

/// Whose unfinished turns a flag statement covers.
#[derive(Debug, Clone, Copy)]
pub enum CancelScope<'a> {
    /// Every turn of one conversation key (conversation delete).
    Conversation {
        instance: &'a str,
        conversation_ref: &'a str,
    },
    /// Every turn of one principal, on every key (principal erase).
    Principal(Uuid),
    /// One owner's turns of one key (`/stop`): the principal, and for an anonymous principal also the subject. A `None` subject of an
    /// anonymous principal matches nothing (fail closed: it cannot tell anonymous users apart).
    Owner {
        instance: &'a str,
        conversation_ref: &'a str,
        principal: Uuid,
        subject: Option<&'a str>,
    },
}

/// Flags every unfinished, unflagged, non-maintenance turn of `scope` as cancel-requested by `by` and sends one `kc_cancel` notify per
/// flagged id (the first [`MAX_CANCEL_NOTIFIES`]; the owners' poll covers the rest), all in the caller's transaction. The two
/// key-scoped variants take the admission lock first (waiting at most 2 s), so an admission is ordered wholly before or after the
/// flag. Returns the flagged ids. REQUIRES the caller's transaction (debug builds assert it for the key-scoped variants).
pub async fn request_cancel_scope(
    conn: &mut PgConnection,
    scope: CancelScope<'_>,
    by: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let key = match scope {
        CancelScope::Conversation {
            instance,
            conversation_ref,
        }
        | CancelScope::Owner {
            instance,
            conversation_ref,
            ..
        } => Some((instance, conversation_ref)),
        CancelScope::Principal(_) => None,
    };
    let prev = match key {
        Some((i, r)) => Some(lock_admission(conn, i, r).await?),
        None => None,
    };
    let ids = flag_rows(conn, scope, by).await?;
    for id in ids.iter().take(MAX_CANCEL_NOTIFIES) {
        notify(conn, Channel::Cancel, &id.to_string()).await?;
    }
    if let Some(prev) = prev {
        restore_lock_timeout(conn, &prev).await?;
    }
    Ok(ids)
}

async fn flag_rows(
    conn: &mut PgConnection,
    scope: CancelScope<'_>,
    by: Option<Uuid>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let (instance, conversation_ref, principal, subject, owner) = match scope {
        CancelScope::Conversation {
            instance,
            conversation_ref,
        } => (Some(instance), Some(conversation_ref), None, None, false),
        CancelScope::Principal(p) => (None, None, Some(p), None, false),
        CancelScope::Owner {
            instance,
            conversation_ref,
            principal,
            subject,
        } => (
            Some(instance),
            Some(conversation_ref),
            Some(principal),
            subject,
            true,
        ),
    };
    // The rows are locked in id order (`ORDER BY id FOR UPDATE` under the update), so two flag statements over overlapping rows, a
    // principal scope and a conversation scope say, never wait on each other in a cycle.
    sqlx::query_scalar(
        "WITH pick AS ( \
             SELECT id FROM turn \
             WHERE state <> 'ended' AND kind <> 'maintenance' AND cancel_requested_at IS NULL \
               AND ($2::text IS NULL OR channel_instance_id = $2) AND ($3::text IS NULL OR conversation_ref = $3) \
               AND ($4::uuid IS NULL OR principal_id = $4) \
               AND (NOT $6 OR (owner_subject IS NOT DISTINCT FROM $5 AND ($5::text IS NOT NULL OR principal_id <> $7))) \
             ORDER BY id FOR UPDATE) \
         UPDATE turn t SET cancel_requested_at = now(), cancel_requested_by = $1 \
         FROM pick WHERE t.id = pick.id RETURNING t.id",
    )
    .bind(by)
    .bind(instance)
    .bind(conversation_ref)
    .bind(principal)
    .bind(subject)
    .bind(owner)
    .bind(crate::ANONYMOUS_PRINCIPAL)
    .fetch_all(conn)
    .await
}
