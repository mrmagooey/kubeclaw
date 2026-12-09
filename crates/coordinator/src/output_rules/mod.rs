//! Operator-managed tool output rules (docs/specs/2026-11-29-v2-tool-output-rules.md 7): redact or withhold text matching a literal
//! or a regex in the output of chosen tools. One engine, [`OutputRules::apply`], over a compiled snapshot; the snapshot is rebuilt from
//! the stored rows on every admin write and refreshed every [`REFRESH_EVERY`] when the rows' fingerprint changed.
//!
//! Fail closed: a scan that overruns its budget, panics, waits too long for a scan slot or would grow its text past the bound
//! withholds the result and counts. Rule names and matcher values never reach a log line, a metric label or a model-visible text.

mod apply;
mod engine;
pub mod metrics;
mod snapshot;
pub mod validate;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use kubeclaw_store::tool_output_rule::ToolOutputRule;
use serde_json::Value;

pub(crate) use self::apply::withheld_value;
use self::engine::{Ctx, Hooks};
use self::snapshot::Snapshot;

/// The text a withheld result becomes. A constant that names no rule, tool or count.
pub const WITHHELD: &str = "tool output withheld";

/// How often the refresher looks at the stored rows' fingerprint.
pub const REFRESH_EVERY: Duration = Duration::from_secs(5);

/// Consecutive failed refreshes after which the log line is an error rather than a warning.
const REFRESH_ERROR_AFTER: u32 = 3;

/// What the rules did to a result. Ordered: `None < Redacted < Withheld`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, PartialOrd, Ord)]
pub enum Filtered {
    None,
    Redacted,
    Withheld,
}

impl Filtered {
    /// Every variant (a unit test ties it to an exhaustive `match`, so a new variant cannot be forgotten).
    pub const ALL: &'static [Self] = &[Self::None, Self::Redacted, Self::Withheld];

    /// The stronger of two passes.
    pub fn max(self, o: Self) -> Self {
        std::cmp::max(self, o)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Filtered::None => "none",
            Filtered::Redacted => "redacted",
            Filtered::Withheld => "withheld",
        }
    }

    pub fn stored(self) -> kubeclaw_store::task::ResultFiltered {
        use kubeclaw_store::task::ResultFiltered;
        match self {
            Filtered::None => ResultFiltered::None,
            Filtered::Redacted => ResultFiltered::Redacted,
            Filtered::Withheld => ResultFiltered::Withheld,
        }
    }
}

/// The form of the value handed to [`OutputRules::apply`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Shape {
    /// `{content: [...], isError}`.
    McpResult,
    /// A bare content block array.
    Blocks,
    /// A JSON string.
    Plain,
}

/// Which rules a scan takes (spec 2026-12-07 tool-exec C6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// A model-facing result: every rule applies, `apply_to_nested` ignored.
    Model,
    /// A nested result (a forwarded `/mcp` result at the workload gateway): only rules with `apply_to_nested`.
    Nested,
}

impl Scope {
    fn selects(self, apply_to_nested: bool) -> bool {
        match self {
            Scope::Model => true,
            Scope::Nested => apply_to_nested,
        }
    }
}

/// An applicable rule that hit in one pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub rule: String,
    pub withhold: bool,
}

/// The outcome of one pass.
pub struct Applied {
    pub value: Value,
    pub filtered: Filtered,
    /// The applicable rules that hit, in name order. Empty after an overrun.
    pub hits: Vec<Hit>,
    /// A `rich: drop` rule matched and non-text blocks were removed.
    pub dropped_rich: bool,
    /// The scan overran its budget, panicked, waited too long for a slot or hit the growth bound; the value is the withhold form.
    pub overrun: bool,
}

pub struct OutputRules {
    snap: RwLock<Arc<Snapshot>>,
    budget: Duration,
    slots: Arc<tokio::sync::Semaphore>,
    /// Serializes read-then-install of a reload.
    reload_lock: tokio::sync::Mutex<()>,
    /// The store fingerprint the installed snapshot was read at (none until a reload).
    last_fingerprint: Mutex<Option<String>>,
    generation: AtomicU64,
    /// Hits per rule name since process start, on this replica. Rules that no longer exist are dropped at install.
    rule_hits: Mutex<BTreeMap<String, u64>>,
    overruns: AtomicU64,
    hooks: Arc<Hooks>,
}

fn scan_slots() -> usize {
    let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    (cpus / 2).max(2)
}

impl OutputRules {
    /// No rules, the default budget.
    pub fn empty() -> Arc<Self> {
        Self::with_budget(crate::config::DEFAULT_TOOL_OUTPUT_SCAN_BUDGET)
    }

    /// A handle that withholds every result of every tool: what a path that was never wired to the real handle must use, so a wiring
    /// bug fails closed instead of letting results through unfiltered.
    pub fn withhold_all() -> Arc<Self> {
        Self::with_snapshot(crate::config::DEFAULT_TOOL_OUTPUT_SCAN_BUDGET, Snapshot::withhold_all())
    }

    pub fn with_budget(budget: Duration) -> Arc<Self> {
        Self::with_snapshot(budget, Snapshot::empty())
    }

    fn with_snapshot(budget: Duration, snap: Snapshot) -> Arc<Self> {
        Arc::new(OutputRules {
            snap: RwLock::new(Arc::new(snap)),
            budget,
            slots: Arc::new(tokio::sync::Semaphore::new(scan_slots())),
            reload_lock: tokio::sync::Mutex::new(()),
            last_fingerprint: Mutex::new(None),
            generation: AtomicU64::new(0),
            rule_hits: Mutex::new(BTreeMap::new()),
            overruns: AtomicU64::new(0),
            hooks: Arc::new(Hooks::default()),
        })
    }

    /// The first build: an unreadable database is an error (startup fails).
    pub async fn load(pool: &sqlx::PgPool, budget: Duration) -> anyhow::Result<Arc<Self>> {
        let rules = Self::with_budget(budget);
        rules.reload(pool).await?;
        Ok(rules)
    }

    /// Reads the stored rows and installs a snapshot built from them. Serialized: a reload that starts after another one read the
    /// database installs after it, so the last read wins. On `Err` the previous snapshot stays.
    pub async fn reload(&self, pool: &sqlx::PgPool) -> anyhow::Result<()> {
        let _serialized = self.reload_lock.lock().await;
        // The fingerprint is read first: a write between the two reads leaves the recorded fingerprint behind the installed rows,
        // which only costs the refresher one more reload.
        let fingerprint = kubeclaw_store::tool_output_rule::fingerprint(pool).await?;
        let rows = kubeclaw_store::tool_output_rule::list(pool).await?;
        self.install_rows(rows);
        *self.last_fingerprint.lock().unwrap_or_else(|p| p.into_inner()) = Some(fingerprint);
        Ok(())
    }

    /// Builds a snapshot from `rows` and installs it. Never fails: a rule that cannot compile becomes a synthetic withhold.
    pub fn install_rows(&self, rows: Vec<ToolOutputRule>) {
        let names: Vec<String> = rows.iter().map(|r| r.name.clone()).collect();
        // Built outside the lock (compiling can take a while); the generation is taken inside the write guard so that two concurrent
        // installs cannot leave the lower generation installed after the higher one.
        let mut snap = snapshot::build(rows, 0);
        {
            let mut installed = self.snap.write().unwrap_or_else(|p| p.into_inner());
            snap.generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            *installed = Arc::new(snap);
        }
        self.rule_hits.lock().unwrap_or_else(|p| p.into_inner()).retain(|name, _| names.contains(name));
    }

    /// Starts the periodic refresh. It reloads only when the stored rows' fingerprint differs from the installed snapshot's, counts a
    /// failed read in `kubeclaw_tool_output_rule_refresh_failures_total` (no labels), logs it at warn (at error from the third
    /// consecutive failure; no rule data either way) and keeps the old snapshot. It holds a `Weak` and stops when the handle is dropped.
    pub fn spawn_refresher(self: &Arc<Self>, pool: sqlx::PgPool, every: Duration) {
        let weak = Arc::downgrade(self);
        crate::supervise::spawn_loop("output_rules_refresher", move |handle| async move {
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut consecutive_failures = 0u32;
            loop {
                tick.tick().await;
                let Some(this) = weak.upgrade() else {
                    handle.finish(); // the owner is gone: a normal end
                    break;
                };
                match this.refresh_once(&pool).await {
                    Ok(()) => {
                        consecutive_failures = 0;
                        handle.pass(crate::supervise::PassResult::Ok);
                    }
                    Err(e) => {
                        handle.pass(crate::supervise::PassResult::Failed);
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        metrics::record_refresh_failure();
                        if consecutive_failures >= REFRESH_ERROR_AFTER {
                            tracing::error!(error = %e, failures = consecutive_failures, "tool output rule refresh keeps failing; this replica is running on stale rules");
                        } else {
                            tracing::warn!(error = %e, "tool output rule refresh failed; keeping the current rules");
                        }
                    }
                }
            }
        });
    }

    /// One refresher tick: reloads when the stored fingerprint differs from the installed one. An `Err` keeps the current snapshot.
    pub(crate) async fn refresh_once(&self, pool: &sqlx::PgPool) -> anyhow::Result<()> {
        let fingerprint = kubeclaw_store::tool_output_rule::fingerprint(pool).await?;
        let known = self.last_fingerprint.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if known.as_deref() == Some(fingerprint.as_str()) {
            return Ok(());
        }
        self.reload(pool).await
    }

    /// Applies the rules to one tool result. Owns the value: with no hit it comes back untouched. A rule applies to `tool` when it
    /// lists the name or `*`; `None` has only the `*` rules. No applicable rule: no scan, nothing counted.
    pub async fn apply(&self, value: Value, shape: Shape, tool: Option<&str>) -> Applied {
        self.apply_scoped(value, shape, tool, Scope::Model).await
    }

    /// [`Self::apply`] with a scope: `Scope::Model` takes every rule (the `apply_to_nested` flag is ignored), `Scope::Nested` only the
    /// rules that have `apply_to_nested`.
    pub async fn apply_scoped(&self, value: Value, shape: Shape, tool: Option<&str>, scope: Scope) -> Applied {
        self.apply_scoped_within(value, shape, tool, scope, self.budget).await
    }

    /// The scan budget one call of [`Self::apply_scoped`] gets.
    pub fn budget(&self) -> Duration {
        self.budget
    }

    /// True when some enabled rule has `apply_to_nested` AND applies to `tool` (a `*` rule and the fail-closed handle apply to every
    /// tool): the nested gateway pass runs, and its leaf cap holds, only for such a tool.
    pub fn any_nested_for(&self, tool: &str) -> bool {
        self.snap
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .rules
            .iter()
            .any(|r| Scope::Nested.selects(r.apply_to_nested) && r.tools.applies(Some(tool)))
    }

    /// [`Self::apply_scoped`] under an explicit `budget` (a pass that shares one budget over several scans). A zero budget with an
    /// applicable rule is an overrun without a scan.
    pub async fn apply_scoped_within(&self, value: Value, shape: Shape, tool: Option<&str>, scope: Scope, budget: Duration) -> Applied {
        let snap = self.snap.read().unwrap_or_else(|p| p.into_inner()).clone();
        let applicable: Vec<bool> = snap.rules.iter().map(|r| scope.selects(r.apply_to_nested) && r.tools.applies(tool)).collect();
        if !applicable.iter().any(|a| *a) {
            return Applied { value, filtered: Filtered::None, hits: Vec::new(), dropped_rich: false, overrun: false };
        }
        if budget.is_zero() {
            return self.overrun(shape);
        }
        let ctx = Arc::new(Ctx::new(budget, self.hooks.clone()));
        let slots = self.slots.clone();
        let scan_ctx = ctx.clone();
        let scan = async move {
            // The wait for a slot is inside the budget; the permit is held by the blocking thread until it ends, so a timed-out scan
            // that has not noticed its cancel flag yet still occupies its slot.
            let permit = slots.acquire_owned().await.ok();
            tokio::task::spawn_blocking(move || {
                let _slot = permit;
                apply::run(&snap, &applicable, value, shape, &scan_ctx)
            })
            .await
        };
        match tokio::time::timeout(budget, scan).await {
            Ok(Ok(Ok(done))) => {
                self.count(&done.hits);
                Applied { value: done.value, filtered: done.filtered, hits: done.hits, dropped_rich: done.dropped_rich, overrun: false }
            }
            Ok(Ok(Err(_))) | Ok(Err(_)) => self.overrun(shape),
            Err(_) => {
                ctx.cancel.store(true, Ordering::SeqCst);
                self.overrun(shape)
            }
        }
    }

    fn count(&self, hits: &[Hit]) {
        if hits.is_empty() {
            return;
        }
        let mut map = self.rule_hits.lock().unwrap_or_else(|p| p.into_inner());
        for h in hits {
            metrics::record_hit(h.withhold);
            *map.entry(h.rule.clone()).or_insert(0) += 1;
        }
    }

    fn overrun(&self, shape: Shape) -> Applied {
        metrics::record_overrun();
        self.overruns.fetch_add(1, Ordering::Relaxed);
        Applied { value: apply::withheld_value(shape), filtered: Filtered::Withheld, hits: Vec::new(), dropped_rich: false, overrun: true }
    }

    /// Hits per rule name since this process started, on this replica (for the admin API; never a metric label).
    pub fn rule_hits(&self) -> BTreeMap<String, u64> {
        self.rule_hits.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The installed snapshot's generation (0 before any install).
    pub fn generation(&self) -> u64 {
        self.snap.read().unwrap_or_else(|p| p.into_inner()).generation
    }

    /// Overruns seen by this handle.
    pub fn overruns(&self) -> u64 {
        self.overruns.load(Ordering::Relaxed)
    }

    /// Sleep at every scan checkpoint (0 = off). A test hook that makes a scan slow.
    #[doc(hidden)]
    pub fn set_test_scan_delay(&self, delay: Duration) {
        self.hooks.delay_ms.store(u64::try_from(delay.as_millis()).unwrap_or(u64::MAX), Ordering::SeqCst);
    }

    /// The next scan panics once (the join-error path). A test hook.
    #[doc(hidden)]
    pub fn set_test_scan_panic(&self) {
        self.hooks.panic_next.store(true, Ordering::SeqCst);
    }

    /// Holds every scan slot until the permit is dropped. A test hook.
    #[doc(hidden)]
    pub fn hold_all_scan_slots(&self) -> tokio::sync::OwnedSemaphorePermit {
        let n = u32::try_from(scan_slots()).unwrap_or(u32::MAX);
        self.slots.clone().try_acquire_many_owned(n).expect("no scan is running")
    }

    /// `(RegexSet passes, automaton passes, span passes)` since creation. A test hook.
    #[doc(hidden)]
    pub fn scan_counts(&self) -> (u64, u64, u64) {
        (
            self.hooks.set_scans.load(Ordering::Relaxed),
            self.hooks.ac_scans.load(Ordering::Relaxed),
            self.hooks.find_iters.load(Ordering::Relaxed),
        )
    }

    /// Scans that stopped at a checkpoint because of the cancel flag or the deadline. A test hook.
    #[doc(hidden)]
    pub fn cancelled_scans(&self) -> u64 {
        self.hooks.cancel_exits.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod all_lists_filtered {
    use super::*;

    /// Exhaustive on purpose: a new variant stops this compiling until `Filtered::ALL` (and so the OpenAPI enum) is updated.
    fn index(v: Filtered) -> usize {
        match v {
            Filtered::None => 0,
            Filtered::Redacted => 1,
            Filtered::Withheld => 2,
        }
    }

    #[test]
    fn all_lists_every_variant_once_in_order() {
        let indexes: Vec<usize> = Filtered::ALL.iter().map(|v| index(*v)).collect();
        assert_eq!(indexes, (0..3).collect::<Vec<_>>());
    }
}
