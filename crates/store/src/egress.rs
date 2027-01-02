//! `egress_event` and `egress_workload` (migration 0109; docs/specs/2026-12-09-v2-egress-visibility.md V5 and V6).
//!
//! `register_live_workload` records which user, turn, call and tool a tool Job (or background task) belongs to, before the Job exists.
//! `ingest` stores a batch of broker events aggregated by (source, scope, entry, dest, reason), where the scope is the attribution key:
//! a registered job, else (an event that names a workload with no row yet) `workload:<id>`, else the turn, else the principal, else
//! `unattributed`. Per-scope caps (50 distinct rows per job or turn; 10000 for `unattributed` and `workload:*` together) fold the excess into
//! one `*`/`other` row. Rows stored under `workload:<id>` are moved under the job by the first ingest that finds the workload registered.
//!
//! Every write of `egress_event` holds one transaction-level advisory lock (taken with a 2 s `lock_timeout`; a timeout is `LockTimeout`),
//! so the cap checks cannot race; the mapping lookup of an ingest happens after the lock is held.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, HashMap};
use uuid::Uuid;

/// Distinct (entry, dest, reason) rows one job or turn may hold before the fold row takes the rest.
pub const MAX_ROWS_PER_SCOPE: i64 = 50;
/// Distinct rows of the `unattributed` scope before the fold row takes the rest.
pub const MAX_UNATTRIBUTED_ROWS: i64 = 10_000;
/// The scope of an event no job, turn or principal could be attached to.
pub const UNATTRIBUTED: &str = "unattributed";
/// The `dest`, `reason` and `entry` of a fold row.
pub const FOLD_DEST: &str = "*";
pub const FOLD_REASON: &str = "other";
pub const FOLD_ENTRY: &str = "*";

const LOCK_KEY: i64 = 0x4547_5245_5353_0001; // "EGRESS" + 1

/// One tool Job's attribution, as `egress_workload` stores it.
#[derive(Debug, Clone)]
pub struct Workload {
    pub job_id: Uuid,
    pub principal: Uuid,
    pub turn_id: Option<String>,
    pub call_id: Option<String>,
    pub tool: Option<String>,
    pub task_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
}

/// One validated event of a batch (`count` identical attempts, the latest at `at`).
#[derive(Debug, Clone)]
pub struct NewEvent {
    pub source: &'static str,
    pub entry: String,
    pub dest: String,
    pub reason: String,
    pub workload: Option<String>,
    pub principal: Option<Uuid>,
    pub turn: Option<String>,
    pub at: DateTime<Utc>,
    pub count: i64,
}

/// What `ingest` did with a batch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Ingested {
    /// Events that landed in their own row.
    pub stored: u32,
    /// Events whose scope was over its cap, so they were added to the scope's fold row.
    pub folded: u32,
    /// Events dropped because their user (the token's, or the registered workload's) is erased: an erased principal is never re-attributed.
    pub dropped_erased: u32,
}

/// The attribution columns of a row, before the scope is derived.
#[derive(Debug, Clone, Default)]
struct Attr {
    principal: Option<Uuid>,
    job_id: Option<Uuid>,
    turn_id: Option<String>,
    call_id: Option<String>,
    tool: Option<String>,
    task_id: Option<Uuid>,
    agent_run_id: Option<Uuid>,
}

impl Attr {
    /// `self` wins where it is set; `other` fills the rest.
    fn or(self, other: &Attr) -> Attr {
        Attr {
            principal: self.principal.or(other.principal),
            job_id: self.job_id.or(other.job_id),
            turn_id: self.turn_id.or_else(|| other.turn_id.clone()),
            call_id: self.call_id.or_else(|| other.call_id.clone()),
            tool: self.tool.or_else(|| other.tool.clone()),
            task_id: self.task_id.or(other.task_id),
            agent_run_id: self.agent_run_id.or(other.agent_run_id),
        }
    }

    /// The attribution key: job, else turn, else principal, else unattributed.
    fn scope(&self) -> String {
        if let Some(j) = self.job_id {
            format!("job:{j}")
        } else if let Some(t) = &self.turn_id {
            format!("turn:{t}")
        } else if let Some(p) = self.principal {
            format!("principal:{p}")
        } else {
            UNATTRIBUTED.to_string()
        }
    }
}

/// One row to add: the key columns, the attribution and the count.
#[derive(Clone, Copy)]
struct Row<'a> {
    source: &'a str,
    entry: &'a str,
    dest: &'a str,
    reason: &'a str,
    workload: Option<&'a str>,
    attr: &'a Attr,
    count: i64,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
}

/// The ingest could not get the write lock in time; the caller answers 503 and the broker retries.
#[derive(Debug)]
pub struct LockTimeout;

impl std::fmt::Display for LockTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the egress event write lock timed out")
    }
}
impl std::error::Error for LockTimeout {}

/// How long an ingest waits for the write lock (and any row lock) before it gives up.
const LOCK_TIMEOUT: &str = "2s";

async fn lock(conn: &mut PgConnection) -> anyhow::Result<()> {
    sqlx::query(&format!("SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'"))
        .execute(&mut *conn)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

/// The advisory key an ingest serialises on (a test holds it to provoke the timeout).
#[doc(hidden)]
pub const WRITE_LOCK_KEY: i64 = LOCK_KEY;

fn timed_out(e: anyhow::Error) -> anyhow::Error {
    let lock_not_available = e
        .downcast_ref::<sqlx::Error>()
        .and_then(|e| e.as_database_error())
        .and_then(|d| d.code())
        .is_some_and(|c| c == "55P03");
    if lock_not_available {
        LockTimeout.into()
    } else {
        e
    }
}

/// What a registration left behind for its Job id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterOutcome {
    /// The row exists and has not ended.
    Live,
    /// The user is erased, so no row was written. (A user row that does not exist is not checked: the insert goes ahead and reads back `Live`.)
    ErasedPrincipal,
    /// A row for this id exists and has already ended (a reused id): the caller must not start a Job under it.
    Ended,
}

/// Records a tool Job's attribution BEFORE the Job is created: idempotent on `job_id`, and never for an erased user. A fresh job id has no
/// earlier events, so nothing is backfilled here; events that arrived under `workload:<id>` anyway are moved by the next ingest that names it.
/// The user row is read `FOR SHARE` first: a principal erase holds it `FOR UPDATE` for its whole transaction, so a registration either
/// commits before the erase (and the erase deletes it) or waits for the erase, sees `erased_at` and registers nothing.
/// It then reads the row back: `Live` only when it exists with `ended_at IS NULL`.
pub async fn register_live_workload(
    pool: &PgPool,
    w: &Workload,
) -> anyhow::Result<RegisterOutcome> {
    let mut tx = pool.begin().await?;
    // Bounded: an erase holds this user row while it waits for the ingest lock; a tool dispatch must not stall behind it
    // (the caller refuses the call on the 55P03 this produces).
    sqlx::query("SET LOCAL lock_timeout = '2s'")
        .execute(&mut *tx)
        .await?;
    let erased: Option<bool> =
        sqlx::query_scalar(r#"SELECT erased_at IS NOT NULL FROM "user" WHERE id = $1 FOR SHARE"#)
            .bind(w.principal)
            .fetch_optional(&mut *tx)
            .await?;
    if erased == Some(true) {
        return Ok(RegisterOutcome::ErasedPrincipal);
    }
    sqlx::query(
        "INSERT INTO egress_workload (job_id, principal, turn_id, call_id, tool, task_id, agent_run_id) VALUES ($1, $2, $3, $4, $5, $6, $7) \
         ON CONFLICT (job_id) DO NOTHING",
    )
    .bind(w.job_id)
    .bind(w.principal)
    .bind(&w.turn_id)
    .bind(&w.call_id)
    .bind(&w.tool)
    .bind(w.task_id)
    .bind(w.agent_run_id)
    .execute(&mut *tx)
    .await?;
    let ended: Option<bool> =
        sqlx::query_scalar("SELECT ended_at IS NOT NULL FROM egress_workload WHERE job_id = $1")
            .bind(w.job_id)
            .fetch_optional(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(match ended {
        Some(false) => RegisterOutcome::Live,
        Some(true) => RegisterOutcome::Ended,
        None => anyhow::bail!("egress_workload row missing right after its insert"),
    })
}

/// Whether a Job is live, and the address of its pod once known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobLiveness {
    Live {
        pod_ip: Option<std::net::IpAddr>,
    },
    Ended,
    /// No row (never registered, pruned, or erased with its user).
    Unknown,
}

/// The newest tool Job registered for agent run `run` of `principal` (the principal bounds the read through its index): `(job_id,
/// tool, turn_id)`, from which the Job's name is derived. A row is written before the Job is created, so it names the Job the call
/// was registered under even when the runner never created it. `None` before the first registration, for a call refused before
/// dispatch, and once retention or an erase removed the row.
pub async fn job_of_run(
    pool: &PgPool,
    run: Uuid,
    principal: Uuid,
) -> anyhow::Result<Option<(Uuid, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT job_id, tool, turn_id FROM egress_workload \
          WHERE principal = $2 AND agent_run_id = $1 AND tool IS NOT NULL AND turn_id IS NOT NULL \
          ORDER BY created_at DESC, job_id DESC LIMIT 1",
    )
    .bind(run)
    .bind(principal)
    .fetch_optional(pool)
    .await?)
}

/// The liveness of a Job id. A stored address that does not parse is an error, never a silent `None`.
pub async fn job_liveness(pool: &PgPool, job_id: Uuid) -> anyhow::Result<JobLiveness> {
    let row: Option<(bool, Option<String>)> = sqlx::query_as(
        "SELECT ended_at IS NOT NULL, host(pod_ip) FROM egress_workload WHERE job_id = $1",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    Ok(match row {
        None => JobLiveness::Unknown,
        Some((true, _)) => JobLiveness::Ended,
        Some((false, ip)) => JobLiveness::Live {
            pod_ip: ip.map(|t| t.parse()).transpose()?,
        },
    })
}

/// Records the pod address and uid of a live Job once. True when written; false when already set, ended or unknown.
pub async fn record_pod(
    pool: &PgPool,
    job_id: Uuid,
    ip: std::net::IpAddr,
    uid: &str,
) -> anyhow::Result<bool> {
    // The uid is recorded for operators and debugging; nothing reads it back.
    let r = sqlx::query(
        "UPDATE egress_workload SET pod_ip = $2::inet, pod_uid = $3 WHERE job_id = $1 AND pod_ip IS NULL AND ended_at IS NULL",
    )
    .bind(job_id)
    .bind(ip.to_string())
    .bind(uid)
    .execute(pool)
    .await?;
    Ok(r.rows_affected() == 1)
}

/// The most ids a caller binds to one `end_jobs` statement.
pub const MAX_END_BATCH: usize = 500;

/// Marks Jobs ended (write once: an already ended row keeps its first time). Returns the rows changed. The rows are locked in `job_id`
/// order before they are written, so two `end_jobs` statements over overlapping sets cannot deadlock with each other. The task end paths
/// end rows inside their own statements, in scan order, so an overlap with one of those can in rare cases still be chosen as a
/// deadlock victim (SQLSTATE 40P01): that statement fails, nothing is lost, and the sweep's next tick (or the caller) retries it.
pub async fn end_jobs(exec: impl sqlx::PgExecutor<'_>, ids: &[Uuid]) -> anyhow::Result<u64> {
    let r = sqlx::query(
        "WITH locked AS ( \
             SELECT job_id FROM egress_workload WHERE job_id = ANY($1) AND ended_at IS NULL ORDER BY job_id FOR UPDATE) \
         UPDATE egress_workload w SET ended_at = now() FROM locked WHERE w.job_id = locked.job_id",
    )
    .bind(ids)
    .execute(exec)
    .await?;
    Ok(r.rows_affected())
}

/// A live registry row, as the sweep reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveRow {
    pub job_id: Uuid,
    pub task_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
    /// Whole seconds since `created_at` by the database clock, so a skewed coordinator clock cannot shorten or lengthen it.
    pub age_secs: u64,
}

/// Live rows created more than `age` ago, oldest first, after the `(created_at, job_id)` cursor.
pub async fn live_rows_older_than(
    pool: &PgPool,
    age: std::time::Duration,
    after: Option<(DateTime<Utc>, Uuid)>,
    limit: i64,
) -> anyhow::Result<Vec<LiveRow>> {
    let (after_at, after_id) = match after {
        Some((t, i)) => (Some(t), Some(i)),
        None => (None, None),
    };
    let rows: Vec<(Uuid, Option<Uuid>, DateTime<Utc>, f64)> = sqlx::query_as(
        "SELECT job_id, task_id, created_at, extract(epoch FROM now() - created_at)::float8 FROM egress_workload \
         WHERE ended_at IS NULL AND created_at < now() - $1 \
           AND ($2::timestamptz IS NULL OR (created_at, job_id) > ($2, $3)) \
         ORDER BY created_at, job_id LIMIT $4",
    )
    .bind(age)
    .bind(after_at)
    .bind(after_id)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(job_id, task_id, created_at, age)| LiveRow {
            job_id,
            task_id,
            created_at,
            age_secs: age.max(0.0) as u64,
        })
        .collect())
}

/// Of the live rows among `ids`, those that belong to a task which is no longer running (or no longer exists). A row with no task
/// (a foreground call's) is never returned.
pub async fn live_rows_of_ended_tasks(pool: &PgPool, ids: &[Uuid]) -> anyhow::Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT w.job_id FROM egress_workload w \
         WHERE w.job_id = ANY($1) AND w.ended_at IS NULL AND w.task_id IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM task t WHERE t.id = w.task_id AND t.status = 'running')",
    )
    .bind(ids)
    .fetch_all(pool)
    .await?)
}

/// `principal, turn_id, call_id, tool, task_id, agent_run_id` of an `egress_workload` row.
type WorkloadCols = (
    Uuid,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    Option<Uuid>,
);

/// Whether `job_id` has a registered workload row.
pub async fn workload_exists(pool: &PgPool, job_id: Uuid) -> anyhow::Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM egress_workload WHERE job_id = $1)")
            .bind(job_id)
            .fetch_one(pool)
            .await?,
    )
}

type StoredRow = (
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<Uuid>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Uuid>,
    Option<Uuid>,
    i64,
    DateTime<Utc>,
    DateTime<Utc>,
);

/// Rows moved per statement of a backfill.
const BACKFILL_CHUNK: i64 = 500;

/// Moves every row stored under `workload:<job>` under the job, in chunks, keeping each row's id (so a list walked by id does not skip or
/// repeat it): a row whose target key does not exist is re-scoped in place when the job's scope has room (the registered mapping wins over
/// a column the row got from its event); a row whose target key exists is merged into it and deleted; a row beyond the job's cap is added
/// to the job's fold row and deleted. Fold rows never carry a workload, so they are never here.
async fn backfill(
    conn: &mut PgConnection,
    w: &Attr,
    job: Uuid,
    used: &mut HashMap<String, i64>,
) -> anyhow::Result<u64> {
    let (from, to) = (format!("workload:{job}"), format!("job:{job}"));
    let mut moved = 0;
    loop {
        let rows: Vec<StoredRow> = sqlx::query_as(
            "SELECT id, source, entry, dest, reason, workload, principal, turn_id, call_id, tool, task_id, agent_run_id, count, first_seen, last_seen \
             FROM egress_event WHERE scope = $1 ORDER BY id LIMIT $2",
        )
        .bind(&from)
        .bind(BACKFILL_CHUNK)
        .fetch_all(&mut *conn)
        .await?;
        if rows.is_empty() {
            break;
        }
        // The unattributed group is about to lose rows: recount it before it is next used.
        used.remove(UNATTRIBUTED);
        moved += rows.len() as u64;
        for (
            id,
            source,
            entry,
            dest,
            reason,
            workload,
            principal,
            turn_id,
            call_id,
            tool,
            task_id,
            agent_run_id,
            count,
            first_seen,
            last_seen,
        ) in rows
        {
            let own = Attr {
                principal,
                job_id: None,
                turn_id,
                call_id,
                tool,
                task_id,
                agent_run_id,
            };
            let attr = w.clone().or(&own);
            let row = Row {
                source: &source,
                entry: &entry,
                dest: &dest,
                reason: &reason,
                workload: workload.as_deref(),
                attr: &attr,
                count,
                first_seen,
                last_seen,
            };
            if has_room(conn, &to, used).await? && !key_exists(conn, &to, &row).await? {
                sqlx::query(
                    "UPDATE egress_event SET scope = $2, principal = $3, job_id = $4, turn_id = $5, call_id = $6, tool = $7, task_id = $8, agent_run_id = $9 WHERE id = $1",
                )
                .bind(id)
                .bind(&to)
                .bind(attr.principal)
                .bind(attr.job_id)
                .bind(&attr.turn_id)
                .bind(&attr.call_id)
                .bind(&attr.tool)
                .bind(attr.task_id)
                .bind(attr.agent_run_id)
                .execute(&mut *conn)
                .await?;
                note_added(&to, used);
            } else {
                // The key exists (merge) or the job is over its cap (fold): add the counts, then drop the source row.
                add_row(conn, &row, &to, used).await?;
                sqlx::query("DELETE FROM egress_event WHERE id = $1")
                    .bind(id)
                    .execute(&mut *conn)
                    .await?;
            }
        }
    }
    Ok(moved)
}

async fn key_exists(conn: &mut PgConnection, scope: &str, r: &Row<'_>) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM egress_event WHERE source = $1 AND scope = $2 AND entry = $3 AND dest = $4 AND reason = $5)")
        .bind(r.source)
        .bind(scope)
        .bind(r.entry)
        .bind(r.dest)
        .bind(r.reason)
        .fetch_one(conn)
        .await?)
}

/// One distinct key of a batch: its events folded into one count.
struct Agg {
    source: &'static str,
    entry: String,
    dest: String,
    reason: String,
    workload: Option<String>,
    attr: Attr,
    scope: String,
    count: i64,
    first_seen: DateTime<Utc>,
    last_seen: DateTime<Utc>,
    events: u32,
}

/// Stores a batch in one transaction: attribution, then one write per distinct (scope, source, entry, dest, reason), with caps.
/// A registered workload's mapping wins over the event's own user and turn, and moves rows stored under `workload:<id>` under the job.
pub async fn ingest(pool: &PgPool, events: &[NewEvent]) -> anyhow::Result<Ingested> {
    ingest_inner(pool, events).await.map_err(timed_out)
}

async fn ingest_inner(pool: &PgPool, events: &[NewEvent]) -> anyhow::Result<Ingested> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let mut mappings: HashMap<String, Option<Attr>> = HashMap::new();
    let mut used: HashMap<String, i64> = HashMap::new();
    let mut aggs: BTreeMap<(String, &'static str, String, String, String), Agg> = BTreeMap::new();
    let mut erased: HashMap<Uuid, bool> = HashMap::new();
    let mut out = Ingested::default();
    let mut backfilled: std::collections::HashSet<String> = std::collections::HashSet::new();
    for e in events {
        let mapped = match &e.workload {
            Some(w) => {
                if !mappings.contains_key(w) {
                    let found = match Uuid::parse_str(w) {
                        Ok(id) => workload_attr(&mut tx, id).await?,
                        Err(_) => None,
                    };
                    mappings.insert(w.clone(), found);
                }
                mappings[w].clone()
            }
            None => None,
        };
        // An erased user is never attributed again (principal erase keeps the user row as a tombstone with `erased_at` set, and this
        // check runs under the same lock the erase takes before it deletes the user's rows): the event is dropped, not stored anonymously.
        // The check comes BEFORE the backfill, so rows parked under an erased user's job are never moved under it.
        let who = mapped.as_ref().and_then(|m| m.principal).or(e.principal);
        if let Some(who) = who {
            let gone = match erased.get(&who) {
                Some(g) => *g,
                None => {
                    let g = is_erased(&mut tx, who).await?;
                    erased.insert(who, g);
                    g
                }
            };
            if gone {
                out.dropped_erased += 1;
                continue;
            }
        }
        if let (Some(m), Some(w)) = (&mapped, &e.workload) {
            if backfilled.insert(w.clone()) {
                let job = m.job_id.expect("a mapping has its job");
                backfill(&mut tx, m, job, &mut used).await?;
            }
        }
        let own = Attr {
            principal: e.principal,
            turn_id: e.turn.clone(),
            ..Attr::default()
        };
        let (attr, scope) = match (mapped, &e.workload) {
            (Some(m), _) => {
                let a = m.or(&own);
                let sc = a.scope();
                (a, sc)
            }
            // Only a job id can ever be registered; `capability:<name>` and other workloads attribute by turn, principal or nothing.
            (None, Some(w)) if Uuid::parse_str(w).is_ok() => (own, format!("workload:{w}")),
            (None, _) => {
                let sc = own.scope();
                (own, sc)
            }
        };
        let key = (
            scope.clone(),
            e.source,
            e.entry.clone(),
            e.dest.clone(),
            e.reason.clone(),
        );
        let a = aggs.entry(key).or_insert_with(|| Agg {
            source: e.source,
            entry: e.entry.clone(),
            dest: e.dest.clone(),
            reason: e.reason.clone(),
            workload: e.workload.clone(),
            attr,
            scope,
            count: 0,
            first_seen: e.at,
            last_seen: e.at,
            events: 0,
        });
        a.count += e.count;
        a.events += 1;
        a.first_seen = a.first_seen.min(e.at);
        a.last_seen = a.last_seen.max(e.at);
    }
    for a in aggs.values() {
        let row = Row {
            source: a.source,
            entry: &a.entry,
            dest: &a.dest,
            reason: &a.reason,
            workload: a.workload.as_deref(),
            attr: &a.attr,
            count: a.count,
            first_seen: a.first_seen,
            last_seen: a.last_seen,
        };
        if add_row(&mut tx, &row, &a.scope, &mut used).await? {
            out.folded += a.events;
        } else {
            out.stored += a.events;
        }
    }
    tx.commit().await?;
    Ok(out)
}

async fn is_erased(conn: &mut PgConnection, user: Uuid) -> anyhow::Result<bool> {
    Ok(sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM "user" WHERE id = $1 AND erased_at IS NOT NULL)"#,
    )
    .bind(user)
    .fetch_one(conn)
    .await?)
}

/// Deletes every `egress_event` and `egress_workload` row of `user` inside the caller's erase transaction, and returns how many. Takes
/// the ingest write lock first (held to the end of the erase), so an ingest either committed before this runs (its rows are deleted
/// here) or runs after the erase committed (it sees `erased_at` and drops the event); nothing can be attributed in between.
///
/// The lock wait is bounded (`lock_timeout` 10 s for the rest of the erase transaction): a timeout is SQLSTATE 55P03, which
/// `erase_principal_rows` retries like a deadlock; if every attempt times out the erase fails (nothing is committed) and can be re-run.
pub async fn erase_principal(conn: &mut PgConnection, user: Uuid) -> Result<u64, sqlx::Error> {
    sqlx::query("SET LOCAL lock_timeout = '10s'")
        .execute(&mut *conn)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *conn)
        .await?;
    let events = sqlx::query("DELETE FROM egress_event WHERE principal = $1")
        .bind(user)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    let workloads = sqlx::query("DELETE FROM egress_workload WHERE principal = $1")
        .bind(user)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    Ok(events + workloads)
}

/// Deletes the `egress_event` and `egress_workload` rows of every direct tool call bound to one of `subject`'s tasks
/// (`agent_run.subject_principal`, docs/specs/2027-01-01-v2-task-bound-tool-calls.md), which [`erase_principal`] does not reach: they
/// carry the key user as their principal. Under the same ingest write lock, so an ingest cannot attribute a row in between.
///
/// Inside a principal erase this runs BEFORE the run rows are deleted (it finds the rows through them), so the erase transaction takes
/// `lock_timeout` 10 s and the ingest lock earlier than [`erase_principal`] alone did: ingest waits for the rest of the erase. The lock is
/// an advisory lock no erase step takes in another order, and a timeout is retried like a deadlock (SQLSTATE 55P03).
pub async fn erase_runs_of_subject(
    conn: &mut PgConnection,
    subject: Uuid,
) -> Result<u64, sqlx::Error> {
    sqlx::query("SET LOCAL lock_timeout = '10s'")
        .execute(&mut *conn)
        .await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(&mut *conn)
        .await?;
    let mut removed = 0;
    for sql in [
        "DELETE FROM egress_event WHERE agent_run_id IN (SELECT id FROM agent_run WHERE subject_principal = $1)",
        "DELETE FROM egress_workload WHERE agent_run_id IN (SELECT id FROM agent_run WHERE subject_principal = $1)",
    ] {
        removed += sqlx::query(sql).bind(subject).execute(&mut *conn).await?.rows_affected();
    }
    Ok(removed)
}

async fn workload_attr(conn: &mut PgConnection, job_id: Uuid) -> anyhow::Result<Option<Attr>> {
    let row: Option<WorkloadCols> =
        sqlx::query_as("SELECT principal, turn_id, call_id, tool, task_id, agent_run_id FROM egress_workload WHERE job_id = $1")
            .bind(job_id)
            .fetch_optional(conn)
            .await?;
    Ok(row.map(
        |(principal, turn_id, call_id, tool, task_id, agent_run_id)| Attr {
            principal: Some(principal),
            job_id: Some(job_id),
            turn_id,
            call_id,
            tool,
            task_id,
            agent_run_id,
        },
    ))
}

/// The cap group of a scope: the rows that share one budget, its size, and the scope that holds the group's fold row. Workload scopes
/// count against the unattributed budget and fold into the unattributed row.
fn group_of(scope: &str) -> (&'static str, i64) {
    if scope == UNATTRIBUTED || scope.starts_with("workload:") {
        (UNATTRIBUTED, MAX_UNATTRIBUTED_ROWS)
    } else {
        ("", MAX_ROWS_PER_SCOPE)
    }
}

/// The key of `used` for a scope: its group, or the scope itself.
fn used_key(scope: &str) -> String {
    let (group, _) = group_of(scope);
    if group.is_empty() {
        scope.to_string()
    } else {
        group.to_string()
    }
}

/// Whether the scope's cap group can take one more distinct (non-fold) row. Counted once per group per transaction (the lock is held, so
/// nobody else adds rows meanwhile), then kept up to date by [`note_added`]. `LIMIT cap` bounds the count's work.
async fn has_room(
    conn: &mut PgConnection,
    scope: &str,
    used: &mut HashMap<String, i64>,
) -> anyhow::Result<bool> {
    let (group, cap) = group_of(scope);
    let key = used_key(scope);
    if !used.contains_key(&key) {
        let n: i64 = if group.is_empty() {
            sqlx::query_scalar(
                "SELECT count(*) FROM (SELECT 1 FROM egress_event WHERE scope = $1 AND NOT (dest = '*' AND reason = 'other') LIMIT $2) t",
            )
            .bind(scope)
            .bind(cap)
            .fetch_one(&mut *conn)
            .await?
        } else {
            sqlx::query_scalar(
                "SELECT count(*) FROM (SELECT 1 FROM egress_event WHERE (scope = 'unattributed' OR scope LIKE 'workload:%') \
                 AND NOT (dest = '*' AND reason = 'other') LIMIT $1) t",
            )
            .bind(cap)
            .fetch_one(&mut *conn)
            .await?
        };
        used.insert(key.clone(), n);
    }
    Ok(used[&key] < cap)
}

fn note_added(scope: &str, used: &mut HashMap<String, i64>) {
    if let Some(n) = used.get_mut(&used_key(scope)) {
        *n += 1;
    }
}

/// Adds `row` under `scope`: into its own row when one exists or the group has room, else into the group's fold row (no workload).
/// `true` = folded. The caller holds the lock.
async fn add_row(
    conn: &mut PgConnection,
    row: &Row<'_>,
    scope: &str,
    used: &mut HashMap<String, i64>,
) -> anyhow::Result<bool> {
    if upsert(conn, scope, row, row.entry, row.dest, row.reason).await? {
        return Ok(false);
    }
    let (group, _) = group_of(scope);
    if has_room(conn, scope, used).await? {
        insert(conn, scope, row, row.entry, row.dest, row.reason).await?;
        note_added(scope, used);
        return Ok(false);
    }
    let none = Attr::default();
    let (fold_scope, fold) = if group.is_empty() {
        (
            scope,
            Row {
                workload: None,
                ..*row
            },
        )
    } else {
        (
            UNATTRIBUTED,
            Row {
                workload: None,
                attr: &none,
                ..*row
            },
        )
    };
    if !upsert(conn, fold_scope, &fold, FOLD_ENTRY, FOLD_DEST, FOLD_REASON).await? {
        insert(conn, fold_scope, &fold, FOLD_ENTRY, FOLD_DEST, FOLD_REASON).await?;
    }
    Ok(true)
}

/// Adds to an existing row of the key; `false` when there is none. Columns already set are kept; empty ones are filled.
async fn upsert(
    conn: &mut PgConnection,
    scope: &str,
    r: &Row<'_>,
    entry: &str,
    dest: &str,
    reason: &str,
) -> anyhow::Result<bool> {
    let n = sqlx::query(
        "UPDATE egress_event SET count = count + $6, first_seen = LEAST(first_seen, $7), last_seen = GREATEST(last_seen, $8), \
         workload = COALESCE(workload, $9), principal = COALESCE(principal, $10), job_id = COALESCE(job_id, $11), turn_id = COALESCE(turn_id, $12), \
         call_id = COALESCE(call_id, $13), tool = COALESCE(tool, $14), task_id = COALESCE(task_id, $15), agent_run_id = COALESCE(agent_run_id, $16) \
         WHERE source = $1 AND scope = $2 AND entry = $3 AND dest = $4 AND reason = $5",
    )
    .bind(r.source)
    .bind(scope)
    .bind(entry)
    .bind(dest)
    .bind(reason)
    .bind(r.count)
    .bind(r.first_seen)
    .bind(r.last_seen)
    .bind(r.workload)
    .bind(r.attr.principal)
    .bind(r.attr.job_id)
    .bind(&r.attr.turn_id)
    .bind(&r.attr.call_id)
    .bind(&r.attr.tool)
    .bind(r.attr.task_id)
    .bind(r.attr.agent_run_id)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(n > 0)
}

async fn insert(
    conn: &mut PgConnection,
    scope: &str,
    r: &Row<'_>,
    entry: &str,
    dest: &str,
    reason: &str,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO egress_event (source, scope, entry, dest, reason, workload, principal, job_id, turn_id, call_id, tool, task_id, agent_run_id, count, first_seen, last_seen) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16)",
    )
    .bind(r.source)
    .bind(scope)
    .bind(entry)
    .bind(dest)
    .bind(reason)
    .bind(r.workload)
    .bind(r.attr.principal)
    .bind(r.attr.job_id)
    .bind(&r.attr.turn_id)
    .bind(&r.attr.call_id)
    .bind(&r.attr.tool)
    .bind(r.attr.task_id)
    .bind(r.attr.agent_run_id)
    .bind(r.count)
    .bind(r.first_seen)
    .bind(r.last_seen)
    .execute(conn)
    .await?;
    Ok(())
}

/// The filters of [`list`]; every one is optional and they combine with AND.
#[derive(Debug, Clone, Default)]
pub struct ListFilters {
    pub principal: Option<Uuid>,
    pub turn: Option<String>,
    pub tool: Option<String>,
    pub reason: Option<String>,
    pub source: Option<String>,
    /// `last_seen >= since`.
    pub since: Option<DateTime<Utc>>,
}

/// One stored event with its principal's name (`None` when the user row is gone or erased).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct EventRow {
    pub id: i64,
    pub source: String,
    pub scope: String,
    pub entry: String,
    pub dest: String,
    pub reason: String,
    pub workload: Option<String>,
    pub principal: Option<Uuid>,
    pub principal_username: Option<String>,
    pub principal_integration: Option<bool>,
    pub job_id: Option<Uuid>,
    pub turn_id: Option<String>,
    pub call_id: Option<String>,
    pub tool: Option<String>,
    pub task_id: Option<Uuid>,
    pub agent_run_id: Option<Uuid>,
    pub count: i64,
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
}

/// The stored events, newest id first (keyset: `id < before_id`), at most `limit`.
pub async fn list(
    pool: &PgPool,
    f: &ListFilters,
    before_id: Option<i64>,
    limit: i64,
) -> anyhow::Result<Vec<EventRow>> {
    let mut q = sqlx::QueryBuilder::new(
        r#"SELECT e.id, e.source, e.scope, e.entry, e.dest, e.reason, e.workload, e.principal, u.username AS principal_username,
                  u.integration AS principal_integration, e.job_id, e.turn_id, e.call_id, e.tool, e.task_id, e.agent_run_id,
                  e.count, e.first_seen, e.last_seen
           FROM egress_event e LEFT JOIN "user" u ON u.id = e.principal AND u.erased_at IS NULL WHERE TRUE"#,
    );
    if let Some(p) = f.principal {
        q.push(" AND e.principal = ").push_bind(p);
    }
    if let Some(t) = &f.turn {
        q.push(" AND e.turn_id = ").push_bind(t.clone());
    }
    if let Some(t) = &f.tool {
        q.push(" AND e.tool = ").push_bind(t.clone());
    }
    if let Some(r) = &f.reason {
        q.push(" AND e.reason = ").push_bind(r.clone());
    }
    if let Some(s) = &f.source {
        q.push(" AND e.source = ").push_bind(s.clone());
    }
    if let Some(s) = f.since {
        q.push(" AND e.last_seen >= ").push_bind(s);
    }
    if let Some(b) = before_id {
        q.push(" AND e.id < ").push_bind(b);
    }
    q.push(" ORDER BY e.id DESC LIMIT ").push_bind(limit);
    Ok(q.build_query_as().fetch_all(pool).await?)
}

/// How many denied destinations a job's summary lists.
pub const SUMMARY_ITEMS: i64 = 5;

/// One refused destination of a job, as the tool-call tag shows it (never a principal).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeniedItem {
    pub dest: String,
    pub reason: String,
    pub source: String,
}

/// What a job's egress events add up to: `count` is the sum over every row of the job (the fold row included); `items` are at most
/// [`SUMMARY_ITEMS`] non-fold rows, most refused first; `fold` is whether the job has a fold row (refusals beyond its row cap).
/// A job with only fold rows has `count > 0`, `fold` and no items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeniedSummary {
    pub count: i64,
    pub fold: bool,
    pub items: Vec<DeniedItem>,
}

/// The summary of `job_id`'s egress events (`None` when it has none), read in one REPEATABLE READ transaction so the total, the fold flag
/// and the items agree. A background task's job id is its task id (docs/specs/2026-12-09-v2-egress-visibility.md V6).
pub async fn denied_for_job(pool: &PgPool, job_id: Uuid) -> anyhow::Result<Option<DeniedSummary>> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let (total, fold): (Option<i64>, Option<bool>) = sqlx::query_as(
        "SELECT SUM(count)::BIGINT, bool_or(dest = $2) FROM egress_event WHERE job_id = $1",
    )
    .bind(job_id)
    .bind(FOLD_DEST)
    .fetch_one(&mut *tx)
    .await?;
    let count = total.unwrap_or(0);
    if count <= 0 {
        return Ok(None);
    }
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT dest, reason, source FROM egress_event WHERE job_id = $1 AND dest <> $2 \
         ORDER BY count DESC, last_seen DESC, id LIMIT $3",
    )
    .bind(job_id)
    .bind(FOLD_DEST)
    .bind(SUMMARY_ITEMS)
    .fetch_all(&mut *tx)
    .await?;
    let items = rows
        .into_iter()
        .map(|(dest, reason, source)| DeniedItem {
            dest,
            reason,
            source,
        })
        .collect();
    Ok(Some(DeniedSummary {
        count,
        fold: fold.unwrap_or(false),
        items,
    }))
}
