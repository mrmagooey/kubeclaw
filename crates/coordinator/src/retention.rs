//! The `retention` loop (docs/specs/2026-11-29-v2-retention.md T2-T8, T12): one pass deletes aged operational rows class by class in
//! bounded batches, so lock time and WAL per statement stay small. The pass is [`run_pass`], callable from tests.
//!
//! Classes, in order: `audit`, `lifecycle_outbox`, `task_event_outbox`, `task_result`, `agent_run`, `turn`, `usage`, `usage_daily`, `blob`. A class whose day setting
//! is 0 is skipped (`blob` has no setting: the orphan sweep always runs). Each class has its own error scope: an error ends that class
//! for this pass, is recorded in the report and the next class still runs.

use crate::config::CoordinatorConfig;
use crate::supervise::{self, FailureEpisode, PassResult, Transition};
use futures::FutureExt;
use kubeclaw_metrics::CounterVec;
use kubeclaw_store::retention as store;
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::time::Duration;

/// The `class` label values, in pass order.
pub const CLASSES: &[&str] = &["audit", "lifecycle_outbox", "task_event_outbox", "task_result", "agent_run", "turn", "usage", "usage_daily", "blob"];

/// Rows per statement.
pub const BATCH: i64 = 5000;
/// Batches per class per pass (100,000 rows per class per pass).
pub const MAX_BATCHES: u32 = 20;
/// Initial delay and period when `KUBECLAW_RETENTION_TICK_SECS` is unset.
pub const DEFAULT_INITIAL_DELAY: Duration = Duration::from_secs(300);
pub const DEFAULT_PERIOD: Duration = Duration::from_secs(3600);
/// Pause between two batches of one class (production only).
pub const BATCH_PAUSE: Duration = Duration::from_millis(50);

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
    pub turn_days: u32,
    /// The `llm_usage` ledger (`KUBECLAW_RETENTION_USAGE_DAYS`, default 90).
    pub usage_days: u32,
    /// The `llm_usage_daily` rollup (`KUBECLAW_RETENTION_USAGE_DAILY_DAYS`, default 400, at least 32 when set).
    pub usage_daily_days: u32,
}

impl RetentionSettings {
    pub fn from_config(c: &CoordinatorConfig) -> Self {
        Self {
            audit_days: c.retention_audit_days,
            outbox_days: c.retention_outbox_days,
            task_result_days: c.retention_task_result_days,
            agent_run_days: c.retention_agent_run_days,
            turn_days: c.retention_turn_days,
            usage_days: c.retention_usage_days,
            usage_daily_days: c.retention_usage_daily_days,
        }
    }
}

/// What one class did in one pass. A class that was skipped reports 0 and no error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassReport {
    pub class: &'static str,
    pub deleted: u64,
    /// Batch statements issued (an empty or drained table is exactly one).
    pub batches: u32,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassReport {
    pub classes: Vec<ClassReport>,
    /// The pass stopped early because the process is shutting down; the classes not reached report nothing.
    pub stopped: bool,
}

impl PassReport {
    pub fn class(&self, name: &str) -> &ClassReport {
        self.classes.iter().find(|c| c.class == name).expect("a known class")
    }
    pub fn deleted(&self, name: &str) -> u64 {
        self.class(name).deleted
    }
    pub fn batches(&self, name: &str) -> u32 {
        self.class(name).batches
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

/// Batch size, batch cap and the pause between batches of one pass.
#[derive(Debug, Clone, Copy)]
pub struct PassOptions {
    pub batch: i64,
    pub max_batches: u32,
    /// Slept between two batches of a class so a full pass does not issue its statements back to back. Zero in tests.
    pub pause: Duration,
}

impl PassOptions {
    pub const PRODUCTION: Self = Self { batch: BATCH, max_batches: MAX_BATCHES, pause: BATCH_PAUSE };
}

// The stop rules, as pure functions (unit-tested below).

/// Audit: the window is exhausted when a too-new row was among the taken rows (`deleted < taken`) or the table ran out
/// (`taken < batch`: an empty table, or a final short window that was fully deleted).
fn audit_done(o: store::BatchOutcome, batch: i64) -> bool {
    o.deleted < o.taken || (o.taken as i64) < batch
}

/// Outboxes and task results: every row a batch finds is deleted/cleared, so a short batch is the last.
fn counted_done(affected: u64, batch: i64) -> bool {
    affected < batch as u64
}

/// Agent runs: the scan ends when a batch examined fewer than `batch` rows (no cursor).
fn runs_done(next: &Option<store::RunCursor>) -> bool {
    next.is_none()
}

/// All classes: at most `max_batches` batches per pass; `ran` batches have run.
fn cap_reached(ran: u32, max_batches: u32) -> bool {
    ran >= max_batches
}

/// One pass with the production batch size, cap and pause; stops early on shutdown.
pub async fn run_pass(pool: &PgPool, settings: &RetentionSettings) -> PassReport {
    run_pass_until(pool, settings, PassOptions::PRODUCTION, &supervise::is_shutting_down).await
}

/// [`run_pass`] with explicit `batch` rows per statement and `max_batches` per class and no pause (tests use small numbers).
pub async fn run_pass_with(pool: &PgPool, settings: &RetentionSettings, batch: i64, max_batches: u32) -> PassReport {
    let opts = PassOptions { batch, max_batches, pause: Duration::ZERO };
    run_pass_until(pool, settings, opts, &supervise::is_shutting_down).await
}

/// [`run_pass_with`] with explicit options and stop predicate. `stop` is asked before every class and before every batch after a
/// class's first (the production predicate is `supervise::is_shutting_down`, a process-global flag: tests pass their own).
pub async fn run_pass_until(pool: &PgPool, settings: &RetentionSettings, opts: PassOptions, stop: &(dyn Fn() -> bool + Sync)) -> PassReport {
    let mut classes = Vec::with_capacity(CLASSES.len());
    let mut stopped = false;
    for class in CLASSES {
        if stopped || stop() {
            stopped = true;
            classes.push(ClassReport { class, deleted: 0, batches: 0, error: None });
            continue;
        }
        let mut progress = Progress::default();
        let enabled = match *class {
            "audit" => settings.audit_days > 0,
            "lifecycle_outbox" | "task_event_outbox" => settings.outbox_days > 0,
            "task_result" => settings.task_result_days > 0,
            "agent_run" => settings.agent_run_days > 0,
            "turn" => settings.turn_days > 0,
            "usage" => settings.usage_days > 0,
            "usage_daily" => settings.usage_daily_days > 0,
            _ => true,
        };
        let error = if enabled {
            match run_class(pool, class, settings, opts, stop, &mut progress).await {
                Ok(interrupted) => {
                    stopped = interrupted;
                    None
                }
                Err(e) => Some(format!("{e:#}")),
            }
        } else {
            None
        };
        classes.push(ClassReport { class, deleted: progress.deleted, batches: progress.batches, error });
    }
    PassReport { classes, stopped }
}

#[derive(Default)]
struct Progress {
    deleted: u64,
    batches: u32,
}

impl Progress {
    /// Counts one batch; the counter is bumped after every batch so an error keeps what was done.
    fn record(&mut self, class: &'static str, n: u64) {
        self.deleted += n;
        self.batches += 1;
        DELETED.add(&[class], n);
    }
}

/// Waits `pause` before the next batch; `true` when the pass must stop instead (shutdown).
async fn before_next_batch(opts: PassOptions, stop: &(dyn Fn() -> bool + Sync)) -> bool {
    if stop() {
        return true;
    }
    if !opts.pause.is_zero() {
        tokio::time::sleep(opts.pause).await;
    }
    false
}

/// Runs one class's batches; `p` is updated after every batch so an error keeps what was done. `Ok(true)` when it stopped early on
/// `stop`.
async fn run_class(
    pool: &PgPool,
    class: &'static str,
    s: &RetentionSettings,
    opts: PassOptions,
    stop: &(dyn Fn() -> bool + Sync),
    p: &mut Progress,
) -> anyhow::Result<bool> {
    let batch = opts.batch;
    match class {
        "audit" => {
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let o = store::prune_audit_batch(pool, days(s.audit_days), batch).await?;
                p.record(class, o.deleted);
                if audit_done(o, batch) {
                    break;
                }
            }
        }
        "lifecycle_outbox" | "task_event_outbox" | "task_result" => {
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let n = match class {
                    "lifecycle_outbox" => store::prune_lifecycle_outbox_batch(pool, days(s.outbox_days), batch).await?,
                    "task_event_outbox" => store::prune_task_event_outbox_batch(pool, days(s.outbox_days), batch).await?,
                    _ => store::prune_task_results_batch(pool, days(s.task_result_days), batch).await?,
                };
                p.record(class, n);
                if counted_done(n, batch) {
                    break;
                }
            }
        }
        "agent_run" => {
            let mut cursor = None;
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let r = store::prune_agent_runs_batch(pool, days(s.agent_run_days), batch, cursor).await?;
                p.record(class, r.deleted);
                if runs_done(&r.next) {
                    break;
                }
                cursor = r.next;
            }
        }
        "turn" => {
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let n = store::prune_turns_batch(pool, days(s.turn_days), batch).await?;
                p.record(class, n);
                if counted_done(n, batch) {
                    break;
                }
            }
        }
        "usage" | "usage_daily" => {
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let n = if class == "usage" {
                    store::prune_usage_batch(pool, days(s.usage_days), batch).await?
                } else {
                    store::prune_usage_daily_batch(pool, days(s.usage_daily_days), batch).await?
                };
                p.record(class, n);
                if counted_done(n, batch) {
                    break;
                }
            }
        }
        _ => {
            // The orphan sweep is one statement with its own fixed predicate (unchanged from the upload-time call).
            let n = kubeclaw_store::attachment::sweep_orphaned_blobs(pool).await?;
            p.record(class, n);
        }
    }
    Ok(false)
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
            let report = match AssertUnwindSafe(run_pass(&pool, &settings)).catch_unwind().await {
                Ok(r) => r,
                Err(panic) => {
                    handle.pass(PassResult::Panicked);
                    tracing::error!(panic = %crate::panic_message(&*panic), "retention pass panicked; continuing");
                    continue;
                }
            };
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
            if report.stopped {
                tracing::info!("retention pass stopped early: shutting down");
            }
            handle.pass(if report.failed() { PassResult::Failed } else { PassResult::Ok });
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use kubeclaw_store::retention::BatchOutcome;

    #[test]
    fn audit_stops_on_a_kept_row_or_a_short_window() {
        let o = |taken, deleted| BatchOutcome { taken, deleted };
        assert!(!audit_done(o(5, 5), 5), "a full window fully deleted: more may follow");
        assert!(audit_done(o(5, 4), 5), "a too-new row among the taken");
        assert!(audit_done(o(0, 0), 5), "empty table");
        assert!(audit_done(o(3, 3), 5), "a final short window, all deleted");
        assert!(audit_done(o(3, 2), 5));
    }

    #[test]
    fn counted_classes_stop_on_a_short_batch() {
        assert!(!counted_done(5, 5));
        assert!(counted_done(4, 5));
        assert!(counted_done(0, 5));
    }

    #[test]
    fn agent_runs_stop_without_a_cursor() {
        assert!(runs_done(&None));
        assert!(!runs_done(&Some((chrono::Utc::now(), uuid::Uuid::nil()))));
    }

    #[test]
    fn every_class_stops_at_the_batch_cap() {
        assert!(!cap_reached(0, 20));
        assert!(!cap_reached(19, 20));
        assert!(cap_reached(20, 20));
        assert!(cap_reached(0, 0));
    }
}
