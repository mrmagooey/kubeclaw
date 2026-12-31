//! `run_export` (docs/specs/2026-12-30-v2-run-file-export.md 8.3, 8.5, 8.9, 8.10): one row per file a warm-sandbox call moved (or is
//! moving) from `/work/out` to the export bucket. The row is the index, the cap ledger and the state machine
//! `uploading -> ready -> erasing -> (row deleted)`; the bytes are in the bucket and the store never talks to it, so callers delete the
//! objects of the rows the sweep functions return.
//!
//! Every function here is one statement or one short transaction; no lock is held while a file moves.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use std::time::Duration;
use uuid::Uuid;

/// Files per anchor (`uploading` and `ready` rows).
pub const ANCHOR_MAX_FILES: i64 = 1000;

/// The path an erased row keeps (the file name is user data and goes with the export).
pub const ERASED_PATH: &str = "[erased]";

/// The path an expired row keeps (the sweep tells expiry from an erase by it, for its metric).
pub const EXPIRED_PATH: &str = "[expired]";

/// What an export belongs to: the task, the agent run, or the live chat turn whose call left the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Anchor {
    Task(Uuid),
    Run(Uuid),
    Turn(String),
}

impl Anchor {
    pub fn kind(&self) -> &'static str {
        match self {
            Anchor::Task(_) => "task",
            Anchor::Run(_) => "run",
            Anchor::Turn(_) => "turn",
        }
    }

    /// The anchor's id as text, the key of its advisory lock.
    fn id_text(&self) -> String {
        match self {
            Anchor::Task(id) | Anchor::Run(id) => id.to_string(),
            Anchor::Turn(id) => id.clone(),
        }
    }

    /// `(anchor_task, anchor_run, anchor_turn)`, exactly one set.
    fn columns(&self) -> (Option<Uuid>, Option<Uuid>, Option<&str>) {
        match self {
            Anchor::Task(id) => (Some(*id), None, None),
            Anchor::Run(id) => (None, Some(*id), None),
            Anchor::Turn(id) => (None, None, Some(id)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportRow {
    pub id: Uuid,
    pub anchor: Anchor,
    pub capability: Option<String>,
    pub principal: Uuid,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub sandbox: String,
    pub path: String,
    pub size: i64,
    pub sha256: Option<Vec<u8>>,
    pub object_key: String,
    pub upload_id: Option<String>,
    /// `uploading`, `ready` or `erasing`.
    pub state: String,
    pub created_at: DateTime<Utc>,
    pub committed_at: Option<DateTime<Utc>>,
    /// The anchor's end (a turn anchor: the commit) plus the retention given to the read; `None` while the anchor runs, while the row is
    /// uncommitted, and for the sweep batches, which do not compute it.
    pub expires_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: Uuid,
    anchor_task: Option<Uuid>,
    anchor_run: Option<Uuid>,
    anchor_turn: Option<String>,
    capability: Option<String>,
    principal: Uuid,
    conversation_id: Option<Uuid>,
    run_id: Option<Uuid>,
    sandbox: String,
    path: String,
    size: i64,
    sha256: Option<Vec<u8>>,
    object_key: String,
    upload_id: Option<String>,
    state: String,
    created_at: DateTime<Utc>,
    committed_at: Option<DateTime<Utc>>,
    expires_at: Option<DateTime<Utc>>,
}

impl From<Row> for ExportRow {
    fn from(r: Row) -> Self {
        // The one-anchor CHECK guarantees exactly one of the three is set.
        let anchor = match (r.anchor_task, r.anchor_run, r.anchor_turn) {
            (Some(t), _, _) => Anchor::Task(t),
            (None, Some(run), _) => Anchor::Run(run),
            (None, None, turn) => Anchor::Turn(turn.unwrap_or_default()),
        };
        ExportRow {
            id: r.id,
            anchor,
            capability: r.capability,
            principal: r.principal,
            conversation_id: r.conversation_id,
            run_id: r.run_id,
            sandbox: r.sandbox,
            path: r.path,
            size: r.size,
            sha256: r.sha256,
            object_key: r.object_key,
            upload_id: r.upload_id,
            state: r.state,
            created_at: r.created_at,
            committed_at: r.committed_at,
            expires_at: r.expires_at,
        }
    }
}

const BASE_COLUMNS: &str = "e.id, e.anchor_task, e.anchor_run, e.anchor_turn, e.capability, e.principal, e.conversation_id, e.run_id, \
    e.sandbox, e.path, e.size, e.sha256, e.object_key, e.upload_id, e.state, e.created_at, e.committed_at";

/// The anchor's end plus `$n` (a task or run anchor: its `ended_at`; a turn anchor: the commit). NULL while the anchor runs.
fn expiry_expr(retain_param: &str) -> String {
    format!(
        "CASE WHEN e.anchor_task IS NOT NULL THEN t.ended_at WHEN e.anchor_run IS NOT NULL THEN r.ended_at ELSE e.committed_at END \
         + {retain_param}"
    )
}

const JOINS: &str = "FROM run_export e LEFT JOIN task t ON t.id = e.anchor_task LEFT JOIN agent_run r ON r.id = e.anchor_run";

/// A select with the expiry computed from `$1` (the retention).
fn select_with_expiry() -> String {
    format!(
        "SELECT {BASE_COLUMNS}, {} AS expires_at {JOINS}",
        expiry_expr("$1")
    )
}

/// A select without it (the sweep batches).
fn select_plain() -> String {
    format!("SELECT {BASE_COLUMNS}, NULL::timestamptz AS expires_at FROM run_export e")
}

/// The caps a reservation checks. `0` = no limit for the last two; the anchor cap is always enforced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportCaps {
    pub anchor_bytes: i64,
    pub principal_bytes: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone)]
pub struct NewExport<'a> {
    pub id: Uuid,
    pub anchor: &'a Anchor,
    pub principal: Uuid,
    pub conversation_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub sandbox: &'a str,
    pub path: &'a str,
    pub size: i64,
    pub object_key: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reserved {
    /// The row exists in `uploading`; `capability` is the owning capability recorded on it.
    Ok {
        capability: Option<String>,
    },
    AnchorFull,
    PrincipalFull,
    TotalFull,
    /// The task or run is not running any more, or is another principal's, or the principal is erased or unknown.
    AnchorGone,
}

/// The owning capability of an anchor (spec 8.1): a task's `capability` when its `source` is `capability`; a run's `started_via`
/// capability; none otherwise.
fn owner_of_task(source: &str, capability: &str) -> Option<String> {
    (source == "capability").then(|| capability.to_string())
}

fn owner_of_run(started_via: Option<&str>) -> Option<String> {
    started_via
        .and_then(|v| v.strip_prefix("capability:"))
        .map(str::to_string)
}

/// Reserves a file: in one transaction locks the principal's row and the conversation's (both `FOR SHARE`; an erased one is
/// `AnchorGone`), then the anchor row (a running task or a non-terminal run, `FOR SHARE`, so the reservation
/// serialises against the anchor ending), takes the advisory locks of the anchor and of the principal (in that order), checks the anchor,
/// principal and install totals over `uploading` and `ready` rows, and inserts the row in `uploading`. The install total is checked under
/// the two locks only, so concurrent reservations of different principals may overshoot it by what is in flight.
pub async fn reserve(
    pool: &PgPool,
    new: &NewExport<'_>,
    caps: ExportCaps,
) -> anyhow::Result<Reserved> {
    let mut tx = pool.begin().await?;
    // The principal's row, first of all locks (the erase takes it FOR UPDATE before anything else, so taking it first here keeps the
    // order and cannot deadlock): an export of an erased principal is never reserved, whatever the anchor kind. A turn anchor has no
    // row of its own to serialise against the erase.
    let live: Option<i32> =
        sqlx::query_scalar(r#"SELECT 1 FROM "user" WHERE id = $1 AND erased_at IS NULL FOR SHARE"#)
            .bind(new.principal)
            .fetch_optional(&mut *tx)
            .await?;
    if live.is_none() {
        return Ok(Reserved::AnchorGone);
    }
    // The conversation's row, next: the conversation erase locks it FOR UPDATE before its tasks and runs (and a principal erase takes
    // the user row first), so user, conversation, anchor is the order every erase uses (as `warm_sandbox::start` and the volume create
    // do). A reservation waiting behind an erase then finds no row; one that commits first is marked by the erase's later UPDATE.
    if let Some(conv) = new.conversation_id {
        let found: Option<i32> =
            sqlx::query_scalar("SELECT 1 FROM conversation WHERE id = $1 FOR SHARE")
                .bind(conv)
                .fetch_optional(&mut *tx)
                .await?;
        if found.is_none() {
            return Ok(Reserved::AnchorGone);
        }
    }
    let capability = match new.anchor {
        Anchor::Task(id) => {
            let row: Option<(String, String, Uuid)> =
                sqlx::query_as("SELECT source, capability, principal FROM task WHERE id = $1 AND status = 'running' FOR SHARE")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await?;
            match row {
                Some((source, capability, principal)) if principal == new.principal => {
                    owner_of_task(&source, &capability)
                }
                _ => return Ok(Reserved::AnchorGone),
            }
        }
        Anchor::Run(id) => {
            let terminal: Vec<String> = crate::agent_run::TERMINAL_STATUSES
                .iter()
                .map(|s| s.to_string())
                .collect();
            let row: Option<(Option<String>, Uuid)> = sqlx::query_as(
                "SELECT started_via, principal FROM agent_run WHERE id = $1 AND NOT (status = ANY($2)) FOR SHARE",
            )
            .bind(id)
            .bind(&terminal)
            .fetch_optional(&mut *tx)
            .await?;
            match row {
                Some((via, principal)) if principal == new.principal => {
                    owner_of_run(via.as_deref())
                }
                _ => return Ok(Reserved::AnchorGone),
            }
        }
        Anchor::Turn(_) => None,
    };
    advisory_lock(
        &mut tx,
        &format!(
            "run_export:anchor:{}:{}",
            new.anchor.kind(),
            new.anchor.id_text()
        ),
    )
    .await?;
    advisory_lock(&mut tx, &format!("run_export:principal:{}", new.principal)).await?;

    let (col, id_text) = match new.anchor {
        Anchor::Task(id) => ("anchor_task", Some(*id)),
        Anchor::Run(id) => ("anchor_run", Some(*id)),
        Anchor::Turn(_) => ("anchor_turn", None),
    };
    let anchor_sql = format!(
        "SELECT COALESCE(sum(size), 0)::bigint, count(*) FROM run_export WHERE state IN ('uploading', 'ready') AND {col} = {}",
        if id_text.is_some() { "$1::uuid" } else { "$1::text" }
    );
    let anchor_q = sqlx::query_as::<_, (i64, i64)>(&anchor_sql);
    let (anchor_bytes, anchor_files) = match (new.anchor, id_text) {
        (_, Some(id)) => anchor_q.bind(id),
        (Anchor::Turn(t), None) => anchor_q.bind(t),
        _ => unreachable!("a non-turn anchor has an id"),
    }
    .fetch_one(&mut *tx)
    .await?;
    if anchor_files >= ANCHOR_MAX_FILES || anchor_bytes.saturating_add(new.size) > caps.anchor_bytes
    {
        return Ok(Reserved::AnchorFull);
    }
    if caps.principal_bytes > 0 {
        let used: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(size), 0)::bigint FROM run_export WHERE principal = $1 AND state IN ('uploading', 'ready')",
        )
        .bind(new.principal)
        .fetch_one(&mut *tx)
        .await?;
        if used.saturating_add(new.size) > caps.principal_bytes {
            return Ok(Reserved::PrincipalFull);
        }
    }
    if caps.total_bytes > 0 {
        let used: i64 =
            sqlx::query_scalar("SELECT COALESCE(sum(size), 0)::bigint FROM run_export WHERE state IN ('uploading', 'ready')")
                .fetch_one(&mut *tx)
                .await?;
        if used.saturating_add(new.size) > caps.total_bytes {
            return Ok(Reserved::TotalFull);
        }
    }
    let (task, run, turn) = new.anchor.columns();
    sqlx::query(
        "INSERT INTO run_export (id, anchor_task, anchor_run, anchor_turn, capability, principal, conversation_id, run_id, sandbox, path, \
                                 size, object_key, state) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, 'uploading')",
    )
    .bind(new.id)
    .bind(task)
    .bind(run)
    .bind(turn)
    .bind(&capability)
    .bind(new.principal)
    .bind(new.conversation_id)
    .bind(new.run_id)
    .bind(new.sandbox)
    .bind(new.path)
    .bind(new.size)
    .bind(new.object_key)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Reserved::Ok { capability })
}

async fn advisory_lock(tx: &mut Transaction<'_, Postgres>, key: &str) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// The owning capability of an anchor (spec 8.1), by the same rule `reserve` records; the retrieval token is issued for it. `None` when
/// the anchor has no owner (or no longer exists). A read, with no lock and no requirement that the anchor still runs.
pub async fn owner_of(pool: &PgPool, anchor: &Anchor) -> anyhow::Result<Option<String>> {
    Ok(match anchor {
        Anchor::Task(id) => {
            let row: Option<(String, String)> =
                sqlx::query_as("SELECT source, capability FROM task WHERE id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
            row.and_then(|(source, capability)| owner_of_task(&source, &capability))
        }
        Anchor::Run(id) => {
            let via: Option<Option<String>> =
                sqlx::query_scalar("SELECT started_via FROM agent_run WHERE id = $1")
                    .bind(id)
                    .fetch_optional(pool)
                    .await?;
            owner_of_run(via.flatten().as_deref())
        }
        Anchor::Turn(_) => None,
    })
}

/// Records the multipart upload id before the first part, so the sweep can abort it. False = the row is not `uploading`.
pub async fn set_upload_id(pool: &PgPool, id: Uuid, upload_id: &str) -> anyhow::Result<bool> {
    let r =
        sqlx::query("UPDATE run_export SET upload_id = $2 WHERE id = $1 AND state = 'uploading'")
            .bind(id)
            .bind(upload_id)
            .execute(pool)
            .await?;
    Ok(r.rows_affected() == 1)
}

/// `uploading` -> `ready` with the digest. False = the sweep reclaimed the row or an erase marked it `erasing`: the caller deletes
/// its object.
pub async fn commit(pool: &PgPool, id: Uuid, sha256: &[u8; 32]) -> anyhow::Result<bool> {
    let r = sqlx::query("UPDATE run_export SET state = 'ready', sha256 = $2, committed_at = now() WHERE id = $1 AND state = 'uploading'")
        .bind(id)
        .bind(&sha256[..])
        .execute(pool)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// Deletes an `uploading` row (the abort path). False = it is not `uploading` (any more).
pub async fn discard_uploading(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM run_export WHERE id = $1 AND state = 'uploading'")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// One row with its `expires_at` computed from `retain`.
pub async fn get(pool: &PgPool, id: Uuid, retain: Duration) -> anyhow::Result<Option<ExportRow>> {
    let row: Option<Row> = sqlx::query_as(&format!("{} WHERE e.id = $2", select_with_expiry()))
        .bind(retain)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(Into::into))
}

/// Which states [`list`] returns; spelled out at every call site (the user and gateway lists show only `ready`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum States {
    All,
    Only(&'static [&'static str]),
    /// `ready` rows whose retention has not run out (the anchor runs, or it ended less than the retention ago): what a reader may read.
    Readable,
}

/// Only `ready` rows.
pub const READY: States = States::Only(&["ready"]);

/// Only `ready` rows within their retention.
pub const READABLE: States = States::Readable;

/// Filters of [`list`]; every set field narrows. There is no `Default`: `states` must be chosen.
#[derive(Debug, Clone)]
pub struct ListFilter {
    pub principal: Option<Uuid>,
    pub anchor: Option<Anchor>,
    pub capability: Option<String>,
    /// The run whose call moved the file (`run_id`).
    pub run: Option<Uuid>,
    pub states: States,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    OldestFirst,
    NewestFirst,
}

/// Lists by `(created_at, id)` in the given order; `after` is the keyset cursor (the last row of the previous page).
pub async fn list(
    pool: &PgPool,
    f: &ListFilter,
    order: Order,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
    retain: Duration,
) -> anyhow::Result<Vec<ExportRow>> {
    let (cmp, dir) = match order {
        Order::OldestFirst => (">", "ASC"),
        Order::NewestFirst => ("<", "DESC"),
    };
    let (task, run, turn) = f
        .anchor
        .as_ref()
        .map_or((None, None, None), Anchor::columns);
    let (all_states, states, unexpired): (bool, Vec<String>, bool) = match f.states {
        States::All => (true, Vec::new(), false),
        States::Only(list) => (false, list.iter().map(|s| s.to_string()).collect(), false),
        States::Readable => (false, vec!["ready".to_string()], true),
    };
    let sql = format!(
        "{} WHERE ($2::uuid IS NULL OR e.principal = $2) \
           AND ($3::uuid IS NULL OR e.anchor_task = $3) AND ($4::uuid IS NULL OR e.anchor_run = $4) AND ($5::text IS NULL OR e.anchor_turn = $5) \
           AND ($6::text IS NULL OR e.capability = $6) AND ($7::uuid IS NULL OR e.run_id = $7) \
           AND ($12 OR e.state = ANY($8)) \
           AND (NOT $13 OR ({expiry}) IS NULL OR ({expiry}) > now()) \
           AND ($9::timestamptz IS NULL OR (e.created_at, e.id) {cmp} ($9::timestamptz, $10::uuid)) \
         ORDER BY e.created_at {dir}, e.id {dir} LIMIT $11",
        select_with_expiry(),
        expiry = expiry_expr("$1")
    );
    let rows: Vec<Row> = sqlx::query_as(&sql)
        .bind(retain)
        .bind(f.principal)
        .bind(task)
        .bind(run)
        .bind(turn)
        .bind(&f.capability)
        .bind(f.run)
        .bind(&states)
        .bind(after.map(|a| a.0))
        .bind(after.map(|a| a.1))
        .bind(limit)
        .bind(all_states)
        .bind(unexpired)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Any state but `erasing` -> `erasing`, path scrubbed, the sweep's backoff cleared (the sweep deletes the object, then the row). False = no such row, or already
/// `erasing`. An `uploading` row marked here makes its move delete its own object at commit.
pub async fn mark_erasing(pool: &PgPool, id: Uuid) -> anyhow::Result<bool> {
    let r = sqlx::query(
        "UPDATE run_export SET state = 'erasing', path = $2, sweep_after = NULL, sweep_attempts = 0 WHERE id = $1 AND state <> 'erasing'",
    )
    .bind(id)
    .bind(ERASED_PATH)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// The capability's own delete: marks `id` when it is a `ready` row of `anchor` owned by `capability`. True for a match that was
/// `ready` or is already `erasing`; false for anything else (an `uploading` row, another anchor or capability, no such row).
pub async fn mark_erasing_owned(
    pool: &PgPool,
    id: Uuid,
    anchor: &Anchor,
    capability: &str,
) -> anyhow::Result<bool> {
    let (task, run, turn) = anchor.columns();
    let owned =
        "id = $1 AND anchor_task IS NOT DISTINCT FROM $2 AND anchor_run IS NOT DISTINCT FROM $3 \
                 AND anchor_turn IS NOT DISTINCT FROM $4 AND capability = $5";
    let marked = sqlx::query(&format!(
        "UPDATE run_export SET state = 'erasing', path = $6, sweep_after = NULL, sweep_attempts = 0 WHERE {owned} AND state = 'ready'"
    ))
    .bind(id)
    .bind(task)
    .bind(run)
    .bind(turn)
    .bind(capability)
    .bind(ERASED_PATH)
    .execute(pool)
    .await?
    .rows_affected();
    if marked == 1 {
        return Ok(true);
    }
    let already: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM run_export WHERE {owned} AND state = 'erasing')"
    ))
    .bind(id)
    .bind(task)
    .bind(run)
    .bind(turn)
    .bind(capability)
    .fetch_one(pool)
    .await?;
    Ok(already)
}

/// Sweep step 1: up to `limit` `ready` rows whose anchor ended (a turn anchor: was committed) more than `retain` ago go to `erasing`
/// with the path scrubbed. Returns how many.
pub async fn expire(pool: &PgPool, retain: Duration, limit: i64) -> anyhow::Result<u64> {
    let sql = format!(
        "UPDATE run_export SET state = 'erasing', path = $3, sweep_after = NULL, sweep_attempts = 0 WHERE state = 'ready' AND id IN ( \
             SELECT e.id {JOINS} WHERE e.state = 'ready' AND ({}) < now() \
             ORDER BY e.committed_at, e.id LIMIT $2 FOR UPDATE OF e SKIP LOCKED)",
        expiry_expr("$1")
    );
    let r = sqlx::query(&sql)
        .bind(retain)
        .bind(limit)
        .bind(EXPIRED_PATH)
        .execute(pool)
        .await?;
    Ok(r.rows_affected())
}

/// Sweep step 2: up to `limit` `uploading` rows created more than `older_than` ago, oldest first.
pub async fn stale_uploading(
    pool: &PgPool,
    older_than: Duration,
    limit: i64,
) -> anyhow::Result<Vec<ExportRow>> {
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "{} WHERE e.state = 'uploading' AND e.created_at < now() - $1 AND (e.sweep_after IS NULL OR e.sweep_after <= now()) \
         ORDER BY e.sweep_after NULLS FIRST, e.created_at, e.id LIMIT $2",
        select_plain()
    ))
    .bind(older_than)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Sweep step 3: up to `limit` `erasing` rows, oldest first.
pub async fn erasing(pool: &PgPool, limit: i64) -> anyhow::Result<Vec<ExportRow>> {
    let rows: Vec<Row> = sqlx::query_as(&format!(
        "{} WHERE e.state = 'erasing' AND (e.sweep_after IS NULL OR e.sweep_after <= now()) \
         ORDER BY e.sweep_after NULLS FIRST, e.created_at, e.id LIMIT $1",
        select_plain()
    ))
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(Into::into).collect())
}

/// Deletes the row once its object is gone; `state` guards against a row that changed state meanwhile.
pub async fn delete_row(pool: &PgPool, id: Uuid, state: &str) -> anyhow::Result<bool> {
    let r = sqlx::query("DELETE FROM run_export WHERE id = $1 AND state = $2")
        .bind(id)
        .bind(state)
        .execute(pool)
        .await?;
    Ok(r.rows_affected() == 1)
}

/// `(bytes, objects)` over `uploading` and `ready` rows (the caps' view).
pub async fn stored_totals(pool: &PgPool) -> anyhow::Result<(i64, i64)> {
    Ok(sqlx::query_as(
        "SELECT COALESCE(sum(size), 0)::bigint, count(*) FROM run_export WHERE state IN ('uploading', 'ready')",
    )
    .fetch_one(pool)
    .await?)
}

/// `(bytes, objects)` over every row whose object may still be in the bucket: `erasing` rows too (the gauges).
pub async fn held_totals(pool: &PgPool) -> anyhow::Result<(i64, i64)> {
    Ok(
        sqlx::query_as("SELECT COALESCE(sum(size), 0)::bigint, count(*) FROM run_export")
            .fetch_one(pool)
            .await?,
    )
}

/// A bucket call for this row failed: count it and push the next attempt back (60 s doubling, at most an hour), by the database clock.
/// `state` guards against a row that changed state meanwhile.
pub async fn note_sweep_failure(pool: &PgPool, id: Uuid, state: &str) -> anyhow::Result<()> {
    sqlx::query(
        "UPDATE run_export SET sweep_attempts = sweep_attempts + 1, \
             sweep_after = now() + make_interval(secs => least(3600.0, 60.0 * power(2, least(sweep_attempts, 10)))) \
         WHERE id = $1 AND state = $2",
    )
    .bind(id)
    .bind(state)
    .execute(pool)
    .await?;
    Ok(())
}

/// Rows the sweep is backing off from (the gauge).
pub async fn backed_off(pool: &PgPool) -> anyhow::Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT count(*) FROM run_export WHERE sweep_after > now()")
            .fetch_one(pool)
            .await?,
    )
}

/// Every row, whatever its state (the startup warning when exports are switched off while rows remain).
pub async fn row_count(pool: &PgPool) -> anyhow::Result<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM run_export")
        .fetch_one(pool)
        .await?)
}

/// Marks clear the sweep's backoff: an `uploading` row the sweep backed off from is erased at the next pass, not after its old backoff.
const MARK: &str = "UPDATE run_export SET state = 'erasing', path = '[erased]', sweep_after = NULL, sweep_attempts = 0 \
                    WHERE state <> 'erasing' AND ";

/// The erase transaction's step (8.10): every export of `user` goes to `erasing`. Returns how many changed.
pub async fn erase_principal(tx: &mut PgConnection, user: Uuid) -> anyhow::Result<u64> {
    Ok(sqlx::query(&format!("{MARK}principal = $1"))
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected())
}

/// The conversation erase's step: every export of the conversation goes to `erasing`.
pub async fn erase_conversation(tx: &mut PgConnection, conv: Uuid) -> anyhow::Result<u64> {
    Ok(sqlx::query(&format!("{MARK}conversation_id = $1"))
        .bind(conv)
        .execute(&mut *tx)
        .await?
        .rows_affected())
}

/// Run retention's step: exports anchored to the deleted `runs`, and those of the API `conversations` removed with them.
pub async fn erase_runs(
    tx: &mut PgConnection,
    runs: &[Uuid],
    conversations: &[Uuid],
) -> anyhow::Result<u64> {
    if runs.is_empty() && conversations.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(&format!(
        "{MARK}(anchor_run = ANY($1) OR conversation_id = ANY($2))"
    ))
    .bind(runs)
    .bind(conversations)
    .execute(&mut *tx)
    .await?
    .rows_affected())
}
