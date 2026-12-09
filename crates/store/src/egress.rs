//! `egress_event` and `egress_workload` (migration 0109; docs/specs/2026-12-09-v2-egress-visibility.md V5 and V6).
//!
//! `register_workload` records which user, turn, call and tool a tool Job (or background task) belongs to, before the Job exists.
//! `ingest` stores a batch of broker events aggregated by (source, scope, entry, dest, reason), where the scope is the attribution key:
//! the job, else the turn, else the principal, else `unattributed`. Per-scope caps (50 distinct rows per job or turn, 10000 unattributed)
//! fold the excess into one `*`/`other` row. An event stored before its workload row existed is moved under the job once the row appears.
//!
//! Every write of `egress_event` holds one transaction-level advisory lock, so the cap checks cannot race and a backfill cannot miss a row
//! an ingest is still committing; the mapping lookup of an ingest happens after the lock is held.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use std::collections::HashMap;
use uuid::Uuid;

/// Distinct (dest, reason) rows one job or turn may hold before the fold row takes the rest.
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
    fn of_workload(w: &Workload) -> Attr {
        Attr {
            principal: Some(w.principal),
            job_id: Some(w.job_id),
            turn_id: w.turn_id.clone(),
            call_id: w.call_id.clone(),
            tool: w.tool.clone(),
            task_id: w.task_id,
            agent_run_id: w.agent_run_id,
        }
    }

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

async fn lock(conn: &mut PgConnection) -> anyhow::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_KEY)
        .execute(conn)
        .await?;
    Ok(())
}

/// Records a tool Job's attribution BEFORE the Job is created (idempotent on `job_id`), then moves any events that were stored for
/// this workload before the row existed. Returns how many stored rows were backfilled.
pub async fn register_workload(pool: &PgPool, w: &Workload) -> anyhow::Result<u64> {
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
    .execute(pool)
    .await?;
    // The common case has nothing to backfill: one indexed probe, no lock.
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM egress_event WHERE workload = $1 AND job_id IS NULL)",
    )
    .bind(w.job_id.to_string())
    .fetch_one(pool)
    .await?;
    if !waiting {
        return Ok(0);
    }
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let moved = backfill(&mut tx, w).await?;
    tx.commit().await?;
    Ok(moved)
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

/// Moves every row of `w`'s workload that has no job under the job, merging into the job's own rows and respecting its cap. Columns already
/// set on a row are kept; a row that already has a job is never touched, so a second run moves nothing.
async fn backfill(conn: &mut PgConnection, w: &Workload) -> anyhow::Result<u64> {
    let rows: Vec<StoredRow> = sqlx::query_as(
        "DELETE FROM egress_event WHERE workload = $1 AND job_id IS NULL \
         RETURNING source, entry, dest, reason, workload, principal, turn_id, call_id, tool, task_id, agent_run_id, count, first_seen, last_seen",
    )
    .bind(w.job_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let mapping = Attr::of_workload(w);
    let mut used = HashMap::new();
    let moved = rows.len() as u64;
    for (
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
        let attr = own.or(&mapping);
        add_row(
            conn,
            &Row {
                source: &source,
                entry: &entry,
                dest: &dest,
                reason: &reason,
                workload: workload.as_deref(),
                attr: &attr,
                count,
                first_seen,
                last_seen,
            },
            &mut used,
        )
        .await?;
    }
    Ok(moved)
}

/// Stores a batch: attribution, aggregation and caps, in one transaction.
pub async fn ingest(pool: &PgPool, events: &[NewEvent]) -> anyhow::Result<Ingested> {
    let mut tx = pool.begin().await?;
    lock(&mut tx).await?;
    let mut out = Ingested::default();
    let mut mappings: HashMap<String, Option<Attr>> = HashMap::new();
    let mut used: HashMap<String, i64> = HashMap::new();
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
        let own = Attr {
            principal: e.principal,
            turn_id: e.turn.clone(),
            ..Attr::default()
        };
        // A registered workload is authoritative for the user and the turn; the event only fills what the mapping lacks.
        let attr = match mapped {
            Some(m) => m.or(&own),
            None => own,
        };
        let row = Row {
            source: e.source,
            entry: &e.entry,
            dest: &e.dest,
            reason: &e.reason,
            workload: e.workload.as_deref(),
            attr: &attr,
            count: e.count,
            first_seen: e.at,
            last_seen: e.at,
        };
        if add_row(&mut tx, &row, &mut used).await? {
            out.folded += 1;
        } else {
            out.stored += 1;
        }
    }
    tx.commit().await?;
    Ok(out)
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

/// Adds `row` to its scope: into its own row when one exists or the scope has room, else into the scope's fold row. `true` = folded.
/// The caller holds the lock.
async fn add_row(
    conn: &mut PgConnection,
    row: &Row<'_>,
    used: &mut HashMap<String, i64>,
) -> anyhow::Result<bool> {
    let scope = row.attr.scope();
    if upsert(conn, &scope, row, row.entry, row.dest, row.reason).await? {
        return Ok(false);
    }
    let is_fold = row.dest == FOLD_DEST && row.reason == FOLD_REASON;
    let cap = if scope == UNATTRIBUTED {
        MAX_UNATTRIBUTED_ROWS
    } else {
        MAX_ROWS_PER_SCOPE
    };
    if !is_fold {
        // Counted once per scope per transaction (the lock is held, so nobody else adds rows meanwhile), then kept up to date here.
        // `LIMIT cap` bounds the count's work: all that matters is whether `cap` rows exist.
        if !used.contains_key(&scope) {
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM (SELECT 1 FROM egress_event WHERE scope = $1 AND NOT (dest = '*' AND reason = 'other') LIMIT $2) t",
            )
            .bind(&scope)
            .bind(cap)
            .fetch_one(&mut *conn)
            .await?;
            used.insert(scope.clone(), n);
        }
        let n = used.get_mut(&scope).expect("just inserted");
        if *n < cap {
            insert(conn, &scope, row, row.entry, row.dest, row.reason).await?;
            *n += 1;
            return Ok(false);
        }
    }
    if !upsert(conn, &scope, row, FOLD_ENTRY, FOLD_DEST, FOLD_REASON).await? {
        insert(conn, &scope, row, FOLD_ENTRY, FOLD_DEST, FOLD_REASON).await?;
    }
    Ok(!is_fold)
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
