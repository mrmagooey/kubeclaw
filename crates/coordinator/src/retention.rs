//! The `retention` loop (docs/specs/2026-11-29-v2-retention.md T2-T8, T12): one pass deletes aged operational rows class by class in
//! bounded batches, so lock time and WAL per statement stay small. The pass is [`run_pass`], callable from tests.
//!
//! Classes, in order: `audit`, `lifecycle_outbox`, `task_event_outbox`, `task_result`, `agent_run`, `turn`, `usage`, `usage_daily`, `egress_event`, `egress_workload`, `blob`. A class whose day setting
//! is 0 is skipped (`blob` has no setting: the orphan sweep always runs). Each class has its own error scope: an error ends that class
//! for this pass, is recorded in the report and the next class still runs.
//!
//! After the store classes the loop runs the coordinator-side conversation step ([`run_conversation_pass`], docs/specs/2026-12-01-v2-data-governance.md
//! 6.3): idle conversations are erased whole through the conversation erase, never cancelling a running turn. It is not one of
//! [`CLASSES`] (those are the store classes [`run_pass_until`] iterates); its metric series is [`CONVERSATION_CLASS`].

use crate::config::CoordinatorConfig;
use crate::supervise::{self, FailureEpisode, PassResult, Transition};
use futures::FutureExt;
use crate::turn::control::{Admission, Owner, SlotKey};
use crate::turn::TurnDeps;
use kubeclaw_metrics::CounterVec;
use kubeclaw_store::conversation::{self, EraseBy, Scope};
use kubeclaw_store::retention as store;
use sqlx::PgPool;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

/// The `class` label values, in pass order.
pub const CLASSES: &[&str] = &["audit", "lifecycle_outbox", "task_event_outbox", "task_result", "agent_run", "turn", "usage", "usage_daily", "egress_event", "egress_workload", "blob"];

/// The `class` label value of the conversation step (its series is created at 0 with the store classes').
pub const CONVERSATION_CLASS: &str = "conversation";
/// Conversations per candidate query, and queries per pass (500 conversations per pass).
pub const CONVERSATION_BATCH: i64 = 50;
pub const CONVERSATION_MAX_BATCHES: u32 = 10;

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
    DELETED.with(&[CONVERSATION_CLASS]);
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
    /// `KUBECLAW_EGRESS_EVENT_RETENTION_DAYS` (default 30): both egress tables (`egress_event` by `last_seen`, `egress_workload` by `created_at`).
    pub egress_event_days: u32,
    /// `KUBECLAW_RETENTION_CONVERSATION_DAYS`: the deployment default idle age of a conversation (0 = keep). Used only by the
    /// coordinator-side conversation step ([`run_conversation_pass`]), never by [`run_pass_until`]'s store classes.
    pub conversation_days: u32,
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
            egress_event_days: c.retention_egress_event_days,
            conversation_days: c.retention_conversation_days,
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
            "egress_event" | "egress_workload" => settings.egress_event_days > 0,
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
                if r.conversations_deleted > 0 {
                    // The API runs' own `run:<id>` conversations went with their runs; their warm sandbox and volume rows are marked for the sweeps.
                    DELETED.add(&[CONVERSATION_CLASS], r.conversations_deleted);
                    tracing::info!(
                        conversations_deleted = r.conversations_deleted, warm_stopped = r.warm_stopped, volumes_erasing = r.volumes_erasing,
                        "agent run retention deleted the conversations of pruned API runs"
                    );
                }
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
        "egress_event" | "egress_workload" => {
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let n = if class == "egress_event" {
                    store::prune_egress_events_batch(pool, days(s.egress_event_days), batch).await?
                } else {
                    store::prune_egress_workloads_batch(pool, days(s.egress_event_days), batch).await?
                };
                p.record(class, n);
                if counted_done(n, batch) {
                    break;
                }
            }
        }
        "blob" => {
            // The orphan sweep (the ONLY blob sweeper: uploads no longer sweep) keeps its own fixed predicate (age, no reference, no pending task output), one batch at a time.
            while !cap_reached(p.batches, opts.max_batches) {
                if p.batches > 0 && before_next_batch(opts, stop).await {
                    return Ok(true);
                }
                let n = kubeclaw_store::attachment::sweep_orphaned_blobs_batch(pool, batch).await?;
                p.record(class, n);
                if counted_done(n, batch) {
                    break;
                }
            }
        }
        other => anyhow::bail!("unknown retention class {other:?}"),
    }
    Ok(false)
}

/// Batch size and cap of the conversation step.
#[derive(Debug, Clone, Copy)]
pub struct ConversationOptions {
    pub batch: i64,
    pub max_batches: u32,
}

impl ConversationOptions {
    pub const PRODUCTION: Self = Self { batch: CONVERSATION_BATCH, max_batches: CONVERSATION_MAX_BATCHES };
}

/// What one conversation step did. Counts and ids only (content-free).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationReport {
    /// Candidates looked at.
    pub examined: u64,
    pub erased: u64,
    /// Skipped: a turn is running or queued on the conversation (the step never cancels).
    pub busy: u64,
    /// Skipped: a pending approval, a running task, a non-terminal agent run or a live schedule.
    pub open_work: u64,
    /// Skipped: the erase found it held or active again once locked.
    pub changed: u64,
    /// The open-work check or the erase failed; logged at WARN, the next candidate ran.
    pub failed: u64,
    /// Up to [`MAX_LISTED`] skipped conversations with their reason, for the second INFO line.
    pub skipped: Vec<(uuid::Uuid, &'static str)>,
    /// The step stopped early because the process is shutting down.
    pub stopped: bool,
    /// The candidate query failed: the step ended there (conversations already erased stay counted).
    pub error: Option<String>,
}

/// Skipped conversation ids listed in the second INFO line.
const MAX_LISTED: usize = 20;

impl ConversationReport {
    fn skip(&mut self, id: uuid::Uuid, reason: &'static str) {
        match reason {
            "busy" => self.busy += 1,
            "open_work" => self.open_work += 1,
            "changed" => self.changed += 1,
            _ => self.failed += 1,
        }
        if self.skipped.len() < MAX_LISTED {
            self.skipped.push((id, reason));
        }
    }

    /// The per-pass INFO lines (spec 6.3). `held_skipped` is always 0: held conversations are filtered by the candidate query.
    fn log(&self) {
        tracing::info!(
            "conversation retention: examined={} erased={} held_skipped=0 busy={} open_work={} changed={} failed={}",
            self.examined, self.erased, self.busy, self.open_work, self.changed, self.failed
        );
        if !self.skipped.is_empty() {
            let list: Vec<String> = self.skipped.iter().map(|(id, why)| format!("{id}={why}")).collect();
            tracing::info!("conversation retention skipped: {}", list.join(" "));
        }
    }
}

/// One conversation retention step (spec 6.3). Candidates are the idle, not held conversations of the effective policy
/// (`default_days` plus each instance's override; 0 = keep), oldest first, in keyset batches. For each: stop on `stop()`; take the
/// conversation's turn slot with a NON-cancelling `try_start` (`None` = busy, skipped); with the slot held skip a conversation with open
/// work; erase it through `erase_by_id_as(Retention)` (which re-checks hold and idleness under the row lock) and run the same
/// post-commit steps as the admin and channel deletes. Never cancels a turn. Per-conversation failures are counted and the next one runs.
pub async fn run_conversation_pass(deps: &Arc<TurnDeps>, default_days: u32, opts: ConversationOptions, stop: &(dyn Fn() -> bool + Sync)) -> ConversationReport {
    let mut r = ConversationReport::default();
    let gate = deps.background.singletons().gate();
    let default = i32::try_from(default_days).unwrap_or(i32::MAX);
    let mut after = None;
    for _ in 0..opts.max_batches {
        // Leader duty (HA-D7): the in-memory slot cannot see a turn on another replica, so only the leader runs this step. Verified
        // before every batch, so a replica that loses leadership partway through a pass stops erasing.
        if !gate.verify().await {
            break;
        }
        let batch = match conversation::idle_candidates(&deps.pool, default, Scope::Policy(None), after, opts.batch).await {
            Ok(b) => b,
            Err(e) => {
                r.error = Some(format!("{e:#}"));
                break;
            }
        };
        let Some(last) = batch.last() else { break };
        after = Some((last.last_activity, last.id));
        let full = batch.len() as i64 >= opts.batch;
        for c in batch {
            if stop() || !gate.is_leader() {
                r.stopped = true;
                return r;
            }
            r.examined += 1;
            let key = SlotKey::new(&c.instance, &c.conversation_ref);
            let admission = Admission {
                turn_id: format!("retention-{}", uuid::Uuid::new_v4()),
                owner: Owner::new(kubeclaw_store::PrincipalId(kubeclaw_store::ANONYMOUS_PRINCIPAL), ""),
                idempotency_key: None,
            };
            let Some(_slot) = deps.turn_control.try_start(key, admission) else {
                r.skip(c.id, "busy");
                continue;
            };
            match conversation::has_open_work(&deps.pool, c.id).await {
                Ok(false) => {}
                Ok(true) => {
                    r.skip(c.id, "open_work");
                    continue;
                }
                Err(e) => {
                    tracing::warn!(conversation_id = %c.id, error = %format!("{e:#}"), "conversation retention: open-work check failed; skipped");
                    r.skip(c.id, "error");
                    continue;
                }
            }
            // The locked erase transaction reads the effective days itself (override else the default) and re-checks them.
            match conversation::erase_by_id_as(&deps.pool, c.id, EraseBy::Retention { default_days: default }).await {
                Ok(Some(e)) => {
                    crate::turn::approval_row::announce_erased_approvals(&deps.pool, &deps.turn_control, &e.cancelled_approvals).await;
                    crate::turn::warm::delete_pods(deps.jobs.as_ref(), &e.warm_pods).await;
                    crate::turn::volume::delete_pvcs(deps.jobs.as_ref(), &e.volumes_pending).await;
                    deps.turn_control.activity().notify_roster_changed(e.conversation_id);
                    DELETED.add(&[CONVERSATION_CLASS], 1);
                    r.erased += 1;
                }
                Ok(None) => r.skip(c.id, "changed"),
                Err(e) => {
                    tracing::warn!(conversation_id = %c.id, error = %format!("{e:#}"), "conversation retention: erase failed; the next candidate runs");
                    r.skip(c.id, "error");
                }
            }
            // `_slot` drops here, after the commit: a message that queued meanwhile creates a fresh conversation.
        }
        if !full {
            break;
        }
    }
    r
}

/// The classes whose age setting is 0 (keep forever), by `class` label: the audit log, task results, agent runs and conversations by
/// default. The other classes have a nonzero default, but `0` (keep forever) is accepted for every one of them (`usage_daily` too: its floor of 32
/// applies only to a nonzero value), so each is listed when set to 0.
pub fn keep_forever_classes(s: &RetentionSettings) -> Vec<&'static str> {
    [
        ("audit", s.audit_days),
        ("lifecycle_outbox", s.outbox_days),
        ("task_result", s.task_result_days),
        ("agent_run", s.agent_run_days),
        ("turn", s.turn_days),
        ("usage", s.usage_days),
        ("usage_daily", s.usage_daily_days),
        ("egress_event", s.egress_event_days),
        ("egress_workload", s.egress_event_days),
        (CONVERSATION_CLASS, s.conversation_days),
    ]
    .into_iter()
    .filter(|(_, days)| *days == 0)
    .map(|(class, _)| class)
    .collect()
}

/// Starts the `retention` loop: the first pass after `tick` (or 5 minutes), then one every `tick` (or hour). A pass is the store
/// classes, then the conversation step (own error scope, same panic guard). Started by `server::loops::spawn_background_loops`, where
/// the turn dependencies the conversation step needs exist.
pub fn spawn(deps: Arc<TurnDeps>, settings: RetentionSettings, tick: Option<u64>) -> tokio::task::JoinHandle<()> {
    init_metrics();
    let forever = keep_forever_classes(&settings);
    if !forever.is_empty() {
        tracing::info!("retention: classes kept forever (no age limit set): {}; see KUBECLAW_RETENTION_*_DAYS", forever.join(", "));
    }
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
            let report = match AssertUnwindSafe(run_pass(&deps.pool, &settings)).catch_unwind().await {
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
            let mut failed = report.failed();
            if !report.stopped {
                match AssertUnwindSafe(run_conversation_pass(&deps, settings.conversation_days, ConversationOptions::PRODUCTION, &supervise::is_shutting_down)).catch_unwind().await {
                    Ok(cr) => {
                        let errored = cr.error.is_some();
                        let t = episodes.entry(CONVERSATION_CLASS).or_default().observe(errored);
                        match t {
                            Transition::Failed => tracing::warn!(class = CONVERSATION_CLASS, error = cr.error.as_deref().unwrap_or(""), "retention class failed; it will retry next pass"),
                            Transition::Recovered => tracing::info!(class = CONVERSATION_CLASS, "retention class recovered"),
                            Transition::Unchanged => {}
                        }
                        cr.log();
                        if cr.stopped {
                            tracing::info!("conversation retention stopped early: shutting down");
                        }
                        failed |= errored;
                    }
                    Err(panic) => {
                        tracing::error!(panic = %crate::panic_message(&*panic), "conversation retention panicked; continuing");
                        failed = true;
                    }
                }
            }
            handle.pass(if failed { PassResult::Failed } else { PassResult::Ok });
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

    fn settings(days: u32) -> RetentionSettings {
        RetentionSettings { audit_days: days, outbox_days: days, task_result_days: days, agent_run_days: days, turn_days: days, usage_days: days, usage_daily_days: days, conversation_days: days, egress_event_days: days }
    }

    #[test]
    fn the_default_keep_forever_classes_are_listed() {
        let defaults = RetentionSettings {
            audit_days: 0,
            outbox_days: 30,
            task_result_days: 0,
            agent_run_days: 0,
            turn_days: 30,
            usage_days: 90,
            usage_daily_days: 400,
            conversation_days: 0,
            egress_event_days: 30,
        };
        assert_eq!(keep_forever_classes(&defaults), ["audit", "task_result", "agent_run", "conversation"]);
        assert!(keep_forever_classes(&settings(7)).is_empty(), "every class set: nothing to log");
        let zero_daily = RetentionSettings { usage_daily_days: 0, ..settings(7) };
        assert_eq!(keep_forever_classes(&zero_daily), ["usage_daily"], "0 is accepted for usage_daily and keeps it forever");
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
