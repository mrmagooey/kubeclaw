//! The `retention` loop (docs/specs/2026-11-29-v2-retention.md T2-T8, T12): one pass deletes aged operational rows class by class in
//! bounded batches, so lock time and WAL per statement stay small. The pass is [`run_pass`], callable from tests.
//!
//! Classes, in order: `audit`, `lifecycle_outbox`, `task_event_outbox`, `task_result`, `agent_run`, `blob`. A class whose day setting
//! is 0 is skipped (`blob` has no setting: the orphan sweep always runs). Each class has its own error scope: an error ends that class
//! for this pass, is recorded in the report and the next class still runs.

use crate::config::CoordinatorConfig;
use crate::supervise::{self, FailureEpisode, PassResult, Transition};
use kubeclaw_metrics::CounterVec;
use kubeclaw_store::retention as store;
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::time::Duration;

/// The `class` label values, in pass order.
pub const CLASSES: &[&str] = &["audit", "lifecycle_outbox", "task_event_outbox", "task_result", "agent_run", "blob"];

/// Rows per statement.
pub const BATCH: i64 = 5000;
/// Batches per class per pass (100,000 rows per class per pass).
pub const MAX_BATCHES: u32 = 20;
/// Initial delay and period when `KUBECLAW_RETENTION_TICK_SECS` is unset.
pub const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(300);
pub const DEFAULT_PERIOD: Duration = Duration::from_secs(3600);

static DELETED: CounterVec = CounterVec::new(
    "kubeclaw_retention_deleted_total",
    "Rows removed (or, for task_result, cleared) by the retention loop, by class.",
    &["class"],
);

/// Creates every class series at 0 so the family is visible before the first deletion. Idempotent.
pub fn init_metrics() {
    for c in CLASSES {
        DELETED.with(&[c]);
    }
}

/// The counter's current value for `class` (tests assert deltas: the static is process-global).
pub fn deleted_total(class: &str) -> u64 {
    DELETED.with(&[class]).get()
}

pub fn render(out: &mut String) {
    init_metrics();
    DELETED.render(out);
}

/// The day settings of one coordinator (0 = keep forever).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionSettings {
    pub audit_days: u32,
    pub outbox_days: u32,
    pub task_result_days: u32,
    pub agent_run_days: u32,
}

impl RetentionSettings {
    pub fn from_config(c: &CoordinatorConfig) -> Self {
        Self {
            audit_days: c.retention_audit_days,
            outbox_days: c.retention_outbox_days,
            task_result_days: c.retention_task_result_days,
            agent_run_days: c.retention_agent_run_days,
        }
    }
}

/// What one class did in one pass. A class that was skipped reports 0 and no error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassReport {
    pub class: &'static str,
    pub deleted: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub classes: Vec<ClassReport>,
}

impl PassReport {
    pub fn class(&self, name: &str) -> &ClassReport {
        self.classes.iter().find(|c| c.class == name).expect("a known class")
    }
    pub fn deleted(&self, name: &str) -> u64 {
        self.class(name).deleted
    }
    pub fn total_deleted(&self) -> u64 {
        self.classes.iter().map(|c| c.deleted).sum()
    }
    pub fn failed(&self) -> bool {
        self.classes.iter().any(|c| c.error.is_some())
    }
}

fn days(d: u32) -> Duration {
    Duration::from_secs(u64::from(d) * 86_400)
}

/// One pass with the production batch size and cap.
pub async fn run_pass(pool: &PgPool, settings: &RetentionSettings) -> PassReport {
    run_pass_with(pool, settings, BATCH, MAX_BATCHES).await
}

/// [`run_pass`] with explicit `batch` rows per statement and `max_batches` per class (tests use small numbers).
pub async fn run_pass_with(pool: &PgPool, settings: &RetentionSettings, batch: i64, max_batches: u32) -> PassReport {
    let mut classes = Vec::with_capacity(CLASSES.len());
    for class in CLASSES {
        let mut deleted = 0u64;
        let enabled = match *class {
            "audit" => settings.audit_days > 0,
            "lifecycle_outbox" | "task_event_outbox" => settings.outbox_days > 0,
            "task_result" => settings.task_result_days > 0,
            "agent_run" => settings.agent_run_days > 0,
            _ => true,
        };
        let error = if enabled {
            run_class(pool, class, settings, batch, max_batches, &mut deleted).await.err().map(|e| format!("{e:#}"))
        } else {
            None
        };
        classes.push(ClassReport { class, deleted, error });
    }
    PassReport { classes }
}

/// Runs one class's batches; `deleted` is updated (and the counter bumped) after every batch so an error keeps what was done.
async fn run_class(
    pool: &PgPool,
    class: &'static str,
    s: &RetentionSettings,
    batch: i64,
    max_batches: u32,
    deleted: &mut u64,
) -> anyhow::Result<()> {
    let mut record = |n: u64| {
        *deleted += n;
        DELETED.add(&[class], n);
    };
    match class {
        "audit" => {
            for _ in 0..max_batches {
                let o = store::prune_audit_batch(pool, days(s.audit_days), batch).await?;
                record(o.deleted);
                if o.deleted < o.taken {
                    break;
                }
            }
        }
        "lifecycle_outbox" | "task_event_outbox" | "task_result" => {
            for _ in 0..max_batches {
                let n = match class {
                    "lifecycle_outbox" => store::prune_lifecycle_outbox_batch(pool, days(s.outbox_days), batch).await?,
                    "task_event_outbox" => store::prune_task_event_outbox_batch(pool, days(s.outbox_days), batch).await?,
                    _ => store::prune_task_results_batch(pool, days(s.task_result_days), batch).await?,
                };
                record(n);
                if n < batch as u64 {
                    break;
                }
            }
        }
        "agent_run" => {
            let mut cursor = None;
            for _ in 0..max_batches {
                let (n, next) = store::prune_agent_runs_batch(pool, days(s.agent_run_days), batch, cursor).await?;
                record(n);
                match next {
                    Some(c) => cursor = Some(c),
                    None => break,
                }
            }
        }
        _ => {
            // The orphan sweep is one statement with its own fixed predicate (unchanged from the upload-time call).
            record(kubeclaw_store::attachment::sweep_orphaned_blobs(pool).await?);
        }
    }
    Ok(())
}

/// Starts the `retention` loop: the first pass after `tick` (or 5 minutes), then one every `tick` (or hour).
pub fn spawn(pool: PgPool, settings: RetentionSettings, tick: Option<u64>) -> tokio::task::JoinHandle<()> {
    init_metrics();
    let (initial, period) = match tick {
        Some(t) => (Duration::from_secs(t), Duration::from_secs(t)),
        None => (DEFAULT_INITIAL_DELAY, DEFAULT_PERIOD),
    };
    supervise::spawn_loop("retention", move |handle| async move {
        let mut episodes: BTreeMap<&'static str, FailureEpisode> = BTreeMap::new();
        tokio::time::sleep(initial).await;
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let report = run_pass(&pool, &settings).await;
            for c in &report.classes {
                let t = episodes.entry(c.class).or_default().observe(c.error.is_some());
                match t {
                    Transition::Failed => tracing::warn!(class = c.class, error = c.error.as_deref().unwrap_or(""), "retention class failed; it will retry next pass"),
                    Transition::Recovered => tracing::info!(class = c.class, "retention class recovered"),
                    Transition::Unchanged => {}
                }
            }
            if report.total_deleted() > 0 {
                let summary: Vec<String> = report.classes.iter().filter(|c| c.deleted > 0).map(|c| format!("{}={}", c.class, c.deleted)).collect();
                tracing::info!("retention pass deleted rows: {}", summary.join(" "));
            }
            handle.pass(if report.failed() { PassResult::Failed } else { PassResult::Ok });
        }
    })
}
