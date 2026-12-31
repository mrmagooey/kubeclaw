//! G5c background tool Jobs after the start: the in-flight set, the supervisor (one detached task per Job), the pure
//! `decide` shared with the reconciler, the reconciler (adoption after a restart) and the reaper — the ONLY code that
//! deletes Kubernetes objects (docs/specs/2026-10-07-v2-background-tool-jobs.md §8-§10).

use super::audit_task;
use super::background_text::{TOOL_COULD_NOT_BE_RUN, TOOL_POD_LOST};
use crate::config::BackgroundConfig;
use crate::config::BACKGROUND_TOKEN_SLACK;
use crate::jobs::{
    BackgroundStart, BgObservation, DeleteOutcome, JobResult, JobRunner, StartOutcome,
    ToolInvocation, ToolManifestRow, WorkspaceAttachment,
};
use crate::quota::{self, QuotaDecision, QuotaKind};
use crate::turn::{delegation, job_result_to_content, TurnContext, TurnDeps};
use chrono::{DateTime, Utc};
use futures::FutureExt;
use kubeclaw_store::task::{self, CompleteOutcome, SupervisedJob, TaskId, TaskRow, TaskStatus};
use kubeclaw_store::task::{CreateOutcome, NewTask};
use serde_json::{json, Value};
use sqlx::PgPool;
use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant as MonoInstant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const RECONCILE_BATCH: i64 = 100;
pub const REAP_BATCH: i64 = 50;
/// `finish` retries a failing database write after these pauses; if all fail the supervisor returns and the
/// reconciler re-collects on the next tick (the Job and its log still exist).
const FINISH_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(15),
];

/// The longest ONE attempt of a background subagent's completion transaction may take, acquire to commit (`task::agent::complete_run`).
/// It is enforced client side with a `tokio::time::timeout` around the whole attempt (which bounds the pool acquire too); inside, the
/// transaction sets `lock_timeout = 2 s` and `statement_timeout = 5 s` as the server-side backstop, so a stuck lock fails the attempt
/// first (at 2 s) and a statement the client gave up on cannot linger on the server.
pub const AGENT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);
/// The smallest lease the configuration allows (L7).
const MIN_LEASE: Duration = Duration::from_secs(15);
/// The pauses between the attempts of a background subagent's completion transaction. Each attempt is one transaction; the sleeps are
/// outside it. The whole budget is `(backoffs + 1)` attempts of at most `AGENT_ATTEMPT_TIMEOUT` plus the backoffs: 4 x 3 s + 1.75 s =
/// 13.75 s.
///
/// The invariant is NOT "the budget fits inside the lease that remains after the last renewal" (2/3 of the lease, 10 s at the minimum,
/// which 13.75 s exceeds): the run stays registered until `complete_run` returns, so the heartbeat renews the row during the whole write.
/// What the assert pins is the fallback: when the database is unwell enough that the beats fail too, the lease runs from the last
/// successful beat, and a completion that outlasts it is fenced by a recovering process (every write is owner-conditional), never
/// duplicated. The budget below one full minimum lease keeps that window bounded: a retrying owner is gone within one lease of its
/// run's end, so recovery is never starved by a completion that retries for ever.
pub const AGENT_FINISH_BACKOFFS: [Duration; 3] = [Duration::from_millis(250), Duration::from_millis(500), Duration::from_secs(1)];
const _: () = {
    let mut backoffs = 0;
    let mut i = 0;
    while i < AGENT_FINISH_BACKOFFS.len() {
        backoffs += AGENT_FINISH_BACKOFFS[i].as_millis();
        i += 1;
    }
    let attempts = AGENT_FINISH_BACKOFFS.len() as u128 + 1;
    assert!(attempts * AGENT_ATTEMPT_TIMEOUT.as_millis() + backoffs < MIN_LEASE.as_millis());
};

/// Runs `fut` for at most `cap`, and never past `deadline` (the tick budget; `None` outside a tick). `None` = it timed
/// out: the caller treats that exactly like an error of the call (an observation error decides nothing, a failed delete
/// is retried next tick).
async fn bounded<T>(
    deadline: Option<tokio::time::Instant>,
    cap: Duration,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let limit = match deadline {
        Some(d) => cap.min(d.saturating_duration_since(tokio::time::Instant::now())),
        None => cap,
    };
    tokio::time::timeout(limit, fut).await.ok()
}

struct Inflight {
    set: Mutex<HashSet<TaskId>>,
    changed: Notify,
}

/// ponytail: supervisors are `tokio::spawn`ed from the turn (always on the runtime); the ceiling is that nothing can
/// spawn one outside a Tokio runtime, which no caller does.
pub struct BackgroundJobs {
    pub config: BackgroundConfig,
    inflight: Arc<Inflight>,
    /// Subagent runs in flight in THIS process (spec Q16, R2): the task ids the agent pass spawned and not yet finished.
    agent_inflight: Arc<Inflight>,
    /// Signalled by `kubeclaw/start_agent`; the scheduler loop waits on it too, so a start is immediate, not a tick later. One permit
    /// coalesces many wakes, which is why the agent pass drains pending rows in batches.
    agent_wake: Notify,
    /// L2: this process's identity, `Uuid::new_v4()` at construction (one per `BackgroundJobs`, never a global, so a test can run two
    /// instances against one database). It owns the `agent_run` rows this process acquires.
    instance_id: Uuid,
    /// The leader gate, the mode and the shared lock probe of the singleton duties (HA-D7).
    singletons: crate::singletons::Singletons,
    /// The background runs in flight in THIS process by run id, each with its stop handle (L5): the heartbeat aborts the ones the
    /// database no longer lists as ours, and shutdown aborts all of them.
    run_stops: Arc<Mutex<HashMap<Uuid, Arc<RunStop>>>>,
    /// L5: the monotonic instant taken BEFORE the last successful heartbeat statement. A run self-stops when this (or its own claim
    /// instant, if later) plus `lease - lease/6` passes.
    confirmed: tokio::sync::watch::Sender<MonoInstant>,
    /// Test seam: while set the heartbeat does nothing (as a dead or partitioned process would).
    heartbeat_paused: std::sync::atomic::AtomicBool,
    /// When this process last ran the warm sandbox sweep (`task::warm_sweep::tick` runs it at most every 30 s).
    warm_sweep_last: Mutex<Option<std::time::Instant>>,
    /// When this process last ran the managed volume sweep (`task::volume_sweep::tick` runs it at most every 60 s).
    volume_sweep_last: Mutex<Option<std::time::Instant>>,
    /// When this process last ran the per-task network policy sweep (`task::scope_policy_sweep::tick` runs it at most every 30 s).
    scope_policy_sweep_last: Mutex<Option<std::time::Instant>>,
    /// When this process last ran the Job registry sweep (`task::job_registry_sweep::tick`, at most every 30 s).
    job_registry_sweep_last: Mutex<Option<std::time::Instant>>,
    /// When this process last ran the export sweep (`task::export_sweep::tick`, at most every 60 s).
    export_sweep_last: Mutex<Option<std::time::Instant>>,
    /// Policies whose replacement create has not finished (leader-process local; see `task::scope_policy_sweep`).
    scope_policy_owed: crate::task::scope_policy_sweep::Owed,
    /// Test seam: while set the runs' self-stop timers never fire (a process frozen as a whole cannot stop itself either; it finds out
    /// it was fenced when it wakes and its heartbeat comes back without the id).
    self_stop_disabled: Arc<std::sync::atomic::AtomicBool>,
    /// Set by `shutdown_agents`: no heartbeat starts after it.
    stopping: std::sync::atomic::AtomicBool,
    /// Held across one heartbeat, so `shutdown_agents` can wait for an in-flight one before releasing the leases.
    heartbeat_gate: tokio::sync::Mutex<()>,
    /// Test seam: when set, a heartbeat pauses between its registry snapshot and its statement (see `BeatHook`).
    beat_hook: Mutex<Option<Arc<BeatHook>>>,
    stopped: Notify,
    /// Held by one agent pass (`task::agent::start_pending`) from its stopping check to its last claim. `shutdown_agents` takes it before
    /// the final release, so a `claim_pending` that was already past the stopping check cannot commit a fresh lease after the release.
    agent_pass_gate: tokio::sync::Mutex<()>,
    /// The pauses between attempts to store a subagent run's result (production: the supervisor's 1 s, 5 s, 15 s).
    agent_backoffs: Mutex<Vec<Duration>>,
    /// The tool output rules a finished Job's result is filtered by (the empty handle until `with_output_rules`).
    rules: Arc<crate::output_rules::OutputRules>,
}

/// Test seam (`BackgroundJobs::set_beat_hook`): a heartbeat that has taken its registry snapshot signals `reached` and waits for `proceed`
/// before it runs its statement, so a test can register a run, or start a shutdown, while a beat is in flight.
#[doc(hidden)]
#[derive(Default)]
pub struct BeatHook {
    pub reached: Notify,
    pub proceed: Notify,
}

/// How long `shutdown_agents` waits for the stopped runs to leave the in-flight set.
const SHUTDOWN_RUN_WAIT: Duration = Duration::from_secs(5);

/// The longest one heartbeat statement (pool acquire included) may take: a sixth of the lease, at least a second.
fn heartbeat_timeout(lease: Duration) -> Duration {
    (lease / 6).max(Duration::from_secs(1))
}

/// Why a background run was stopped from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStopped {
    /// The heartbeat found the row no longer ours (recovered by another process): the run writes nothing.
    Fenced,
    /// This process is shutting down: the run writes nothing, the next process recovers it.
    Shutdown,
    /// No heartbeat was confirmed for `lease - lease/6`: the run ends itself while its lease still holds.
    LeaseLost,
}

pub(crate) struct RunStop {
    token: CancellationToken,
    reason: Mutex<Option<RunStopped>>,
    /// Set once the run's future ended and only its final write remains (see `RunHandle::finishing`).
    finishing: std::sync::atomic::AtomicBool,
}

impl RunStop {
    fn cancel(&self, why: RunStopped) {
        self.reason.lock().unwrap().get_or_insert(why);
        self.token.cancel();
    }
}

/// One background run's registration: its stop handle and its lease clock. Dropped with the run.
pub(crate) struct RunHandle {
    run_id: Uuid,
    stop: Arc<RunStop>,
    claimed: MonoInstant,
    confirmed: tokio::sync::watch::Receiver<MonoInstant>,
    lease: Duration,
    registry: Arc<Mutex<HashMap<Uuid, Arc<RunStop>>>>,
    self_stop_disabled: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for RunHandle {
    fn drop(&mut self) {
        self.registry.lock().unwrap().remove(&self.run_id);
    }
}

impl RunHandle {
    /// The run's future ended; only its final write remains. The handle STAYS registered (the heartbeat keeps renewing the row while the
    /// write retries); this only tells the heartbeat that a row it no longer finds `running` was finished by this run, not lost.
    pub(crate) fn finishing(&self) {
        self.stop.finishing.store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Completes when the run must stop: it was fenced or the process is shutting down (the stop handle), or `lease - lease/6` passed since
    /// the later of its claim and the last heartbeat confirmation (the self-stop, L5). Cancel-safe; `execute` selects on it.
    pub(crate) async fn stopped(&mut self) -> RunStopped {
        let allowed = self.lease - self.lease / 6;
        loop {
            let at = (*self.confirmed.borrow()).max(self.claimed) + allowed;
            tokio::select! {
                () = self.stop.token.cancelled() => return self.stop.reason.lock().unwrap().unwrap_or(RunStopped::Fenced),
                () = tokio::time::sleep_until(at) => {
                    let now_at = (*self.confirmed.borrow()).max(self.claimed) + allowed;
                    if MonoInstant::now() >= now_at {
                        if !self.self_stop_disabled.load(std::sync::atomic::Ordering::SeqCst) {
                            return RunStopped::LeaseLost;
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await; // a frozen process: look again shortly
                    }
                }
                changed = self.confirmed.changed() => {
                    if changed.is_err() {
                        return RunStopped::LeaseLost;
                    }
                }
            }
        }
    }
}

/// L5: the heartbeat task. Every `lease / 3` it renews this process's rows and fences the runs it lost. It runs until
/// `BackgroundJobs::shutdown_agents` (graceful shutdown) stops it, NOT at the shutdown signal: the process keeps its rows alive while
/// it still drains, and hands them over only after the runs are stopped. A failed beat is logged and retried at the next tick.
///
/// Reports to the `background_heartbeat` loop (registered when this is called). Its normal end after `shutdown_agents` is expected.
pub fn run_heartbeat(background: Arc<BackgroundJobs>, pool: PgPool) -> impl std::future::Future<Output = ()> + Send + 'static {
    crate::supervise::guarded("background_heartbeat", move |handle| async move {
        let mut interval = tokio::time::interval(background.agent_lease() / 3);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    if let Err(error) = background.heartbeat_once(&pool).await {
                        handle.pass(crate::supervise::PassResult::Failed);
                        tracing::warn!(?error, "the agent run lease heartbeat failed; retrying at the next tick");
                    } else {
                        handle.pass(crate::supervise::PassResult::Ok);
                    }
                }
                () = background.stopped.notified() => {
                    handle.finish(); // `shutdown_agents` stopped it: a normal end
                    return;
                }
            }
            if background.stopping.load(std::sync::atomic::Ordering::SeqCst) {
                handle.finish();
                return;
            }
        }
    })
}

/// Removes the id on EVERY exit of the supervisor, including a panic (unwinding drops locals) and the early return of
/// a refused `create_task`.
pub struct InflightGuard {
    id: TaskId,
    inner: Arc<Inflight>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.inner.set.lock().unwrap().remove(&self.id);
        self.inner.changed.notify_waiters();
    }
}

/// Why `try_register_run` refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegisterRefused {
    Stopping,
    Present,
}

impl BackgroundJobs {
    pub fn new(config: BackgroundConfig) -> Self {
        BackgroundJobs {
            config,
            inflight: Arc::new(Inflight {
                set: Mutex::new(HashSet::new()),
                changed: Notify::new(),
            }),
            agent_inflight: Arc::new(Inflight {
                set: Mutex::new(HashSet::new()),
                changed: Notify::new(),
            }),
            agent_wake: Notify::new(),
            instance_id: Uuid::new_v4(),
            singletons: crate::singletons::Singletons::local(),
            run_stops: Arc::new(Mutex::new(HashMap::new())),
            confirmed: tokio::sync::watch::channel(MonoInstant::now()).0,
            heartbeat_paused: std::sync::atomic::AtomicBool::new(false),
            warm_sweep_last: Mutex::new(None),
            volume_sweep_last: Mutex::new(None),
            scope_policy_sweep_last: Mutex::new(None),
            job_registry_sweep_last: Mutex::new(None),
            export_sweep_last: Mutex::new(None),
            scope_policy_owed: Default::default(),
            self_stop_disabled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stopping: std::sync::atomic::AtomicBool::new(false),
            heartbeat_gate: tokio::sync::Mutex::new(()),
            beat_hook: Mutex::new(None),
            stopped: Notify::new(),
            agent_pass_gate: tokio::sync::Mutex::new(()),
            agent_backoffs: Mutex::new(AGENT_FINISH_BACKOFFS.to_vec()),
            rules: crate::output_rules::OutputRules::empty(),
        }
    }

    /// Hands the one rules handle to the finish paths.
    pub fn with_output_rules(mut self, rules: Arc<crate::output_rules::OutputRules>) -> Self {
        self.rules = rules;
        self
    }

    pub(crate) fn output_rules(&self) -> &Arc<crate::output_rules::OutputRules> {
        &self.rules
    }

    /// Test accessor: the rules handle a finished Job's result is filtered by (the startup wiring tests compare it to the process's one handle).
    #[cfg(any(test, feature = "test-fakes"))]
    pub fn output_rules_handle(&self) -> Arc<crate::output_rules::OutputRules> {
        self.rules.clone()
    }

    /// `None` when a run of this task is already in flight in this process.
    pub fn register_agent(&self, id: TaskId) -> Option<InflightGuard> {
        if self.agent_inflight.set.lock().unwrap().insert(id) {
            Some(InflightGuard {
                id,
                inner: self.agent_inflight.clone(),
            })
        } else {
            None
        }
    }

    /// True while a run with this id is registered in the run registry (an execution of it is alive in this process).
    #[cfg(test)]
    pub(crate) fn is_run_registered(&self, run_id: Uuid) -> bool {
        self.run_stops.lock().unwrap().contains_key(&run_id)
    }

    pub fn is_agent_inflight(&self, id: TaskId) -> bool {
        self.agent_inflight.set.lock().unwrap().contains(&id)
    }

    /// Returns once no subagent run is in flight (an event, not a sleep). Callers in tests wrap it in a timeout.
    pub async fn wait_agents_idle(&self) {
        loop {
            let notified = self.agent_inflight.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.agent_inflight.set.lock().unwrap().is_empty() {
                return;
            }
            notified.await;
        }
    }

    /// Wakes the scheduler loop so the agent pass starts a freshly created pending run at once.
    pub fn wake_agents(&self) {
        self.agent_wake.notify_one();
    }

    /// Completes after `wake_agents` (a stored permit counts).
    pub async fn wake_notified(&self) {
        self.agent_wake.notified().await;
    }

    pub(crate) fn agent_backoffs(&self) -> Vec<Duration> {
        self.agent_backoffs.lock().unwrap().clone()
    }

    /// Test hook: the pauses between attempts to store a run's result (empty = one attempt).
    #[doc(hidden)]
    pub fn set_agent_backoffs(&self, backoffs: Vec<Duration>) {
        *self.agent_backoffs.lock().unwrap() = backoffs;
    }

    /// True (and the clock restarts) when `every` has passed since this process's last warm sandbox sweep.
    pub fn warm_sweep_due(&self, every: Duration) -> bool {
        let mut last = self.warm_sweep_last.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// True (and the clock restarts) when `every` has passed since this process's last managed volume sweep.
    pub fn volume_sweep_due(&self, every: Duration) -> bool {
        let mut last = self.volume_sweep_last.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// True (and the clock restarts) when `every` has passed since this process's last per-task network policy sweep. A process that has
    /// not swept yet is always due, so the first leader tick after start sweeps at once.
    pub fn scope_policy_sweep_due(&self, every: Duration) -> bool {
        let mut last = self.scope_policy_sweep_last.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// True (and the clock restarts) when `every` has passed since this process's last Job registry sweep; a process that has not swept
    /// yet is always due.
    pub fn job_registry_sweep_due(&self, every: Duration) -> bool {
        let mut last = self.job_registry_sweep_last.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// True (and the clock restarts) when `every` has passed since this process's last export sweep; a process that has not swept yet is
    /// always due.
    pub fn export_sweep_due(&self, every: Duration) -> bool {
        let mut last = self.export_sweep_last.lock().unwrap();
        let now = std::time::Instant::now();
        if last.is_some_and(|t| now.duration_since(t) < every) {
            return false;
        }
        *last = Some(now);
        true
    }

    /// The policies the sweep owes a create.
    pub fn scope_policy_owed(&self) -> &crate::task::scope_policy_sweep::Owed {
        &self.scope_policy_owed
    }

    /// Uses `id` as this process's instance id (the replica row's id), so the turn and agent-run owner id equals the row id.
    pub fn with_instance_id(mut self, id: Uuid) -> Self {
        self.instance_id = id;
        self
    }

    /// Uses `singletons` as this process's gate, mode and lock probe (default: [`Singletons::local`](crate::singletons::Singletons::local)).
    pub fn with_singletons(mut self, singletons: crate::singletons::Singletons) -> Self {
        self.singletons = singletons;
        self
    }

    /// The singleton handle (gate, mode, probe).
    pub fn singletons(&self) -> &crate::singletons::Singletons {
        &self.singletons
    }

    /// This process's instance id (L2): the owner of every `agent_run` row it acquires.
    pub fn instance_id(&self) -> Uuid {
        self.instance_id
    }

    /// The lease an acquire or a heartbeat grants (`KUBECLAW_AGENT_RUN_LEASE_SECONDS`; a test sets a shorter one on the config).
    pub fn agent_lease(&self) -> Duration {
        self.config.agent_run_lease
    }

    /// `KUBECLAW_AGENT_RUN_MAX_RESUMES`: how often a recovered background run is requeued before it is failed.
    pub fn agent_max_resumes(&self) -> i32 {
        self.config.agent_run_max_resumes
    }

    /// Test seam: pauses (`true`) or resumes (`false`) the heartbeat. A paused heartbeat renews nothing and confirms nothing, which is
    /// what a dead or partitioned owner looks like to the rest.
    #[doc(hidden)]
    pub fn pause_heartbeat(&self, paused: bool) {
        self.heartbeat_paused.store(paused, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test seam: while `true` no run stops itself for a missing heartbeat (see `pause_heartbeat`: together they simulate a frozen process).
    #[doc(hidden)]
    pub fn disable_self_stop(&self, disabled: bool) {
        self.self_stop_disabled.store(disabled, std::sync::atomic::Ordering::SeqCst);
    }

    /// Test seam: installs (`Some`) or removes (`None`) the heartbeat hook.
    #[doc(hidden)]
    pub fn set_beat_hook(&self, hook: Option<Arc<BeatHook>>) {
        *self.beat_hook.lock().unwrap() = hook;
    }

    /// Serializes the agent passes of this process and lets `shutdown_agents` wait for the one in flight (see `agent_pass_gate`).
    pub(crate) async fn agent_pass_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.agent_pass_gate.lock().await
    }

    /// True once `shutdown_agents` started: no run is claimed or registered after it.
    pub fn is_stopping(&self) -> bool {
        self.stopping.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Registers a background run's stop handle (L5). `claimed` is the monotonic instant taken before the claim statement that gave the run
    /// its lease. Dropping the returned handle removes it. `None` once the process is stopping: the check is made under the registry lock,
    /// and `shutdown_agents` sets `stopping` before it reads the registry, so a run is either refused or seen (and cancelled) by it.
    #[cfg(test)]
    pub(crate) fn register_run(&self, run_id: Uuid, claimed: MonoInstant) -> Option<RunHandle> {
        self.try_register_run(run_id, claimed).ok()
    }

    /// `register_run` that says why it refused: `Stopping` (shutdown) or `Present` (the id is already registered: an older execution of
    /// the same run is alive in this process; the registry is never overwritten).
    pub(crate) fn try_register_run(&self, run_id: Uuid, claimed: MonoInstant) -> Result<RunHandle, RegisterRefused> {
        let stop = Arc::new(RunStop { token: CancellationToken::new(), reason: Mutex::new(None), finishing: std::sync::atomic::AtomicBool::new(false) });
        {
            let mut registry = self.run_stops.lock().unwrap();
            if self.is_stopping() {
                return Err(RegisterRefused::Stopping);
            }
            if registry.contains_key(&run_id) {
                return Err(RegisterRefused::Present);
            }
            registry.insert(run_id, stop.clone());
        }
        Ok(RunHandle { run_id, stop, claimed, confirmed: self.confirmed.subscribe(), lease: self.agent_lease(), registry: self.run_stops.clone(), self_stop_disabled: self.self_stop_disabled.clone() })
    }

    /// L5: ONE heartbeat. Renews the live `running` rows this process owns (see below) and aborts every
    /// background run that was in flight BEFORE the statement and is missing from its result (recovered by another process: fenced). On
    /// success records the instant taken before the statement as the last confirmation. An `Err` (timeout, database error) confirms
    /// nothing, so the runs' own timers stop them before their lease lapses.
    ///
    /// Only rows that are live HERE are renewed: every foreground row of this owner and the background rows in the registry snapshot. A
    /// background row that left the registry (a self-stop whose write failed, any other drop) is not renewed and lapses, so recovery takes it.
    ///
    /// Documented limit: a FOREGROUND run whose heartbeats keep failing is not stopped by this process (it runs inside its parent turn), so
    /// once its lease lapses a peer can recover it as `failed` while it is still running. Its own later writes are fenced (owner-conditional),
    /// so it cannot overwrite the recovery; its turn still gets its result.
    #[doc(hidden)]
    pub async fn heartbeat_once(&self, pool: &PgPool) -> anyhow::Result<()> {
        if self.heartbeat_paused.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let _gate = self.heartbeat_gate.lock().await;
        if self.stopping.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(());
        }
        let lease = self.agent_lease();
        // The runs registered before the statement starts are in the database as ours already (the claim committed before the
        // registration), so a statement that does not list one really lost it; a run registered later is not judged by this beat.
        let before: Vec<(Uuid, Arc<RunStop>)> = self.run_stops.lock().unwrap().iter().map(|(id, s)| (*id, s.clone())).collect();
        let live_ids: Vec<Uuid> = before.iter().map(|(id, _)| *id).collect();
        let hook = self.beat_hook.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook.reached.notify_one();
            hook.proceed.notified().await;
        }
        let started = MonoInstant::now();
        let renewed = tokio::time::timeout(heartbeat_timeout(lease), kubeclaw_store::agent_run::renew_leases(pool, self.instance_id, lease, &live_ids))
            .await
            .map_err(|_| anyhow::anyhow!("the lease heartbeat timed out"))??;
        self.confirmed.send_if_modified(|c| {
            let newer = started > *c;
            if newer {
                *c = started;
            }
            newer
        });
        for (id, stop) in before {
            if !renewed.contains(&id) && !stop.finishing.load(std::sync::atomic::Ordering::SeqCst) {
                tracing::warn!(run = %id, "a background subagent run is no longer owned by this process (recovered elsewhere): stopping it");
                stop.cancel(RunStopped::Fenced);
            }
        }
        Ok(())
    }

    /// L11: graceful shutdown. Stops the heartbeat for good (waiting for one in flight), stops every background run without a write (the
    /// next process recovers them), waits for them to leave the in-flight set (bounded), then releases the lease of every row this process
    /// still owns, so the next process's first pass recovers them instead of waiting a lease.
    pub async fn shutdown_agents(&self, pool: &PgPool) {
        self.stopping.store(true, std::sync::atomic::Ordering::SeqCst);
        let _gate = self.heartbeat_gate.lock().await;
        self.stopped.notify_waiters();
        let all: Vec<Arc<RunStop>> = self.run_stops.lock().unwrap().values().cloned().collect();
        for stop in all {
            stop.cancel(RunStopped::Shutdown);
        }
        if tokio::time::timeout(SHUTDOWN_RUN_WAIT, self.wait_agents_idle()).await.is_err() {
            tracing::warn!("background subagent runs were still in flight after the shutdown wait; releasing their leases anyway");
        }
        // An agent pass already past its stopping check may still be inside `claim_pending`; a row it commits after the release below would
        // keep a fresh lease until it lapses. Passes check `stopping` under this gate, so once it is taken here no pass is mid-claim and
        // none will start one. Bounded: a pass stuck on a sick database must not hold the shutdown; then the (documented) residue is one lease.
        let _pass = match tokio::time::timeout(SHUTDOWN_RUN_WAIT, self.agent_pass_gate.lock()).await {
            Ok(guard) => Some(guard),
            Err(_) => {
                tracing::warn!("an agent pass was still running after the shutdown wait; a row it claims now keeps its lease until it lapses");
                None
            }
        };
        match kubeclaw_store::agent_run::release_leases(pool, self.instance_id).await {
            Ok(n) => tracing::info!(released = n, instance = %self.instance_id, "agent run leases released"),
            Err(error) => tracing::warn!(?error, "releasing the agent run leases failed; they lapse on their own"),
        }
    }

    /// `None` when the id is already present, so the reconciler can never double-drive a task.
    pub fn register(&self, id: TaskId) -> Option<InflightGuard> {
        if self.inflight.set.lock().unwrap().insert(id) {
            Some(InflightGuard {
                id,
                inner: self.inflight.clone(),
            })
        } else {
            None
        }
    }

    pub fn is_inflight(&self, id: TaskId) -> bool {
        self.inflight.set.lock().unwrap().contains(&id)
    }

    /// Returns once the set is empty (an event, not a sleep). Callers in tests wrap it in a timeout.
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.inflight.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // armed BEFORE the check: a drop between check and await is not missed
            if self.inflight.set.lock().unwrap().is_empty() {
                return;
            }
            notified.await;
        }
    }
}

pub enum Mode {
    Fresh(Box<BackgroundStart>),
    Adopt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Wait,
    Adopt,
    Collect,
    Fail(&'static str),
    Timeout,
}

/// The pure function of spec §9.2, shared by the supervisor and the reconciler. `age` is measured from the task row's
/// `created_at`; `start_bound` is `KUBECLAW_BACKGROUND_JOB_START_SECONDS`. A failed observation never reaches it.
pub fn decide(obs: &BgObservation, age: Duration, start_bound: Duration) -> Decision {
    let overdue = age > start_bound;
    match obs {
        BgObservation::Missing => Decision::Fail(TOOL_COULD_NOT_BE_RUN),
        BgObservation::Terminating | BgObservation::PodLost => Decision::Fail(TOOL_POD_LOST),
        BgObservation::DeadlineExceeded => Decision::Timeout,
        BgObservation::Finished { fed: true, .. } => Decision::Collect,
        // SD9: a result produced without ever receiving the invocation is not trustworthy.
        BgObservation::Finished { fed: false, .. } => Decision::Fail(TOOL_COULD_NOT_BE_RUN),
        BgObservation::Pending { fed: true } => Decision::Fail(TOOL_POD_LOST),
        BgObservation::Pending { fed: false } | BgObservation::Running { fed: false } => {
            if overdue {
                Decision::Fail(TOOL_COULD_NOT_BE_RUN)
            } else {
                Decision::Wait
            }
        }
        BgObservation::Running { fed: true } => Decision::Adopt,
    }
}

fn age_of(created_at: DateTime<Utc>) -> Duration {
    (Utc::now() - created_at).to_std().unwrap_or(Duration::ZERO)
}

fn failed_result(text: &str) -> JobResult {
    JobResult::Error {
        exit_code: 1,
        stderr_tail: text.to_string(),
    }
}

/// Maps the result to MCP content and completes the row (`source = 'job'`). `true` when THIS call stored the result.
#[doc(hidden)] // pub for tests/ (a separate crate), same idiom as task_tick_and_wait
pub async fn finish(pool: &PgPool, row: &TaskRow, result: JobResult) -> bool {
    finish_with(pool, row, result, &FINISH_BACKOFFS).await
}

/// The activity hub a finished job reports `task.settled` to (`None` in tests that drive `finish` directly).
type Hub<'a> = Option<&'a Arc<crate::activity::ActivityHub>>;

/// The replacement result of a row with a finished output (spec 4.6): only when the process exited 0 and its log was unusable
/// (too large, not one JSON value, not UTF-8). Every other result, including every failed-start result (exit code 1) and a
/// timeout, is the Job's own.
pub fn output_replacement(result: &JobResult) -> Option<serde_json::Value> {
    matches!(result, JobResult::Error { exit_code: 0, .. })
        .then(|| serde_json::json!([{"type": "text", "text": super::background_text::OUTPUT_RESULT_TEXT}]))
}

#[doc(hidden)]
pub async fn finish_with(
    pool: &PgPool,
    row: &TaskRow,
    result: JobResult,
    backoffs: &[Duration],
) -> bool {
    finish_reporting(pool, &crate::output_rules::OutputRules::empty(), None, row, result, backoffs).await
}

/// `finish_with` over the given rules (tests of the output rules; production passes its handle through `supervise`).
#[doc(hidden)]
pub async fn finish_with_rules(
    pool: &PgPool,
    rules: &crate::output_rules::OutputRules,
    row: &TaskRow,
    result: JobResult,
    backoffs: &[Duration],
) -> bool {
    finish_reporting(pool, rules, None, row, result, backoffs).await
}

/// E2 (V9): a failed task's result gets the egress note when the broker refused connections for it (the task id is its Job id; one
/// query, no wait; a task that failed within the broker's flush window (about 200 ms) can miss events that have not arrived yet). The note is a fixed-phrase text block; a store error adds nothing.
async fn add_egress_note(pool: &PgPool, task_id: uuid::Uuid, content: &mut serde_json::Value) {
    let Some(found) = crate::turn::egress_tag::lookup(pool, task_id, Duration::ZERO, false).await else {
        return;
    };
    if let Some(blocks) = content.as_array_mut() {
        blocks.push(serde_json::json!({"type": "text", "text": crate::turn::egress_tag::note(&found)}));
    }
}

/// `finish_with`, publishing `task.settled` to the origin turn's activity entry once the row is completed.
async fn finish_reporting(
    pool: &PgPool,
    rules: &crate::output_rules::OutputRules,
    hub: Hub<'_>,
    row: &TaskRow,
    result: JobResult,
    backoffs: &[Duration],
) -> bool {
    let mut result = result;
    // E11, E13: the same `_meta."kubeclaw/exec"` handling as a foreground result, on every variant. The tool is looked up by name (an
    // adopted or reconciled Job has no manifest in hand); an unknown tool or a failed lookup is treated as a wrapper (the key is stripped).
    let exec = match kubeclaw_store::registry::get_tool(pool, &row.capability).await {
        Ok(found) => found.and_then(|m| m.exec),
        Err(e) => {
            tracing::warn!(task = %row.id.0, error = ?e, "looking up a background tool for its exec shape failed");
            None
        }
    };
    let argv = exec.as_ref().and_then(|e| e.get("argv")).and_then(serde_json::Value::as_array);
    let argv0 = argv.and_then(|a| a.first()).and_then(serde_json::Value::as_str).unwrap_or("");
    crate::turn::handle_exec_meta_shape(&row.capability, exec.as_ref().map(|_| (argv0, argv.map_or(0, Vec::len))), &mut result);
    // Before `job_result_to_content` consumes the result: the replacement a finished output earns (spec 4.6).
    let replacement = output_replacement(&result);
    // job_result_to_content is MCP-shaped; the task row stores the block ARRAY and the flag separately (as G5b's completion does).
    let wrapped = job_result_to_content(result);
    let is_error = wrapped
        .get("isError")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let mut content = wrapped
        .get("content")
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]));
    if is_error {
        add_egress_note(pool, row.id.0, &mut content).await;
    }
    // The scan runs ONCE, before the retry loop: a retry never rescans or double counts. The replacement above is core text and is
    // never scanned. A failed scan stores nothing (the reconciler retries the row).
    let writer = super::store_result::Writer::for_row(row);
    let prepared = match super::store_result::prepare(rules, &writer, &content, is_error).await {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(task = %row.id.0, error = ?e, "filtering a background Job's result failed; nothing was stored");
            return false;
        }
    };
    for attempt in 0..=backoffs.len() {
        match super::store_result::complete(pool, &writer, &prepared, replacement.as_ref()).await
        {
            Ok(CompleteOutcome::Completed(done)) => {
                audit_task(
                    pool,
                    &done,
                    "allow",
                    &format!("task completed by tool {}", done.capability),
                )
                .await;
                if let Some(hub) = hub {
                    super::report_task_settled(hub, &done);
                }
                return true;
            }
            Ok(other) => {
                // The result is discarded by design (cancelled, timed out, already completed). Never `{other:?}`:
                // the row carries up to 16 MiB of result.
                let what = match other {
                    CompleteOutcome::AlreadyCompleted(_) => "already completed",
                    CompleteOutcome::NotRunning => "no longer running",
                    CompleteOutcome::NotFound => "not found",
                    CompleteOutcome::Completed(_) => unreachable!("handled above"),
                };
                tracing::info!(task = %row.id.0, "a background Job's result was discarded: the row is {what}");
                return false;
            }
            Err(e) => {
                tracing::warn!(task = %row.id.0, error = ?e, "storing a background Job's result failed");
                if let Some(pause) = backoffs.get(attempt) {
                    tokio::time::sleep(*pause).await;
                }
            }
        }
    }
    false
}

/// Spawns the supervisor with the guard already registered. A panic is caught, logged and the guard dropped; the
/// reconciler then adopts the Job (fed) or fails it (not fed past the bound).
pub fn spawn_supervisor(
    pool: PgPool,
    jobs: Arc<dyn JobRunner>,
    bg: Arc<BackgroundJobs>,
    guard: InflightGuard,
    row: TaskRow,
    mode: Mode,
) {
    spawn_supervisor_reporting(pool, jobs, bg, guard, row, mode, None);
}

/// `spawn_supervisor`, whose job completion also publishes `task.settled` to `hub`.
pub fn spawn_supervisor_reporting(
    pool: PgPool,
    jobs: Arc<dyn JobRunner>,
    bg: Arc<BackgroundJobs>,
    guard: InflightGuard,
    row: TaskRow,
    mode: Mode,
    hub: Option<Arc<crate::activity::ActivityHub>>,
) {
    tokio::spawn(async move {
        let id = row.id;
        let ran = AssertUnwindSafe(supervise(
            &pool,
            jobs.as_ref(),
            &bg.config,
            bg.output_rules(),
            hub.as_ref(),
            row,
            mode,
        ))
        .catch_unwind()
        .await;
        if let Err(panic) = ran {
            tracing::error!(task = %id.0, panic = %crate::panic_message(&*panic), "PANIC in a background Job supervisor -- recovered; the reconciler takes over");
        }
        drop(guard); // after the final `complete_task` returned: the reconciler cannot see "not in set, still running" mid-finish
    });
}

async fn supervise(
    pool: &PgPool,
    jobs: &dyn JobRunner,
    cfg: &BackgroundConfig,
    rules: &crate::output_rules::OutputRules,
    hub: Hub<'_>,
    row: TaskRow,
    mode: Mode,
) {
    let id = row.id;
    let start_bound = Duration::from_secs(cfg.start_seconds);
    if let Mode::Fresh(req) = mode {
        // The bound is measured from the ROW (the clock the reconciler uses): a slow supervisor eats its own budget.
        let remaining = start_bound.saturating_sub(age_of(row.created_at));
        let failure = if remaining.is_zero() {
            Some(failed_result(TOOL_COULD_NOT_BE_RUN))
        } else {
            match tokio::time::timeout(remaining, jobs.start_background(&req)).await {
                Ok(Ok(StartOutcome::Fed)) => None,
                Ok(Ok(StartOutcome::Failed(result))) => Some(result),
                Ok(Err(e)) => {
                    tracing::warn!(task = %id.0, error = ?e, "starting a background Job failed");
                    Some(failed_result(TOOL_COULD_NOT_BE_RUN))
                }
                Err(_) => {
                    tracing::warn!(task = %id.0, "a background Job was not running and fed within the start bound");
                    Some(failed_result(TOOL_COULD_NOT_BE_RUN))
                }
            }
        };
        if let Some(result) = failure {
            // NO delete here (round-3 (a)): the row is now terminal and the reaper deletes the Job within a tick.
            finish_reporting(pool, rules, hub, &row, result, &FINISH_BACKOFFS).await;
            return;
        }
    }
    loop {
        match task::get_task(pool, id).await {
            Ok(Some(r)) if r.status == TaskStatus::Running => {}
            Ok(_) => return, // terminal (cancelled / timed out / completed elsewhere) or gone: stop, never cancel
            Err(e) => {
                tracing::warn!(task = %id.0, error = ?e, "reading a background task row failed; retrying")
            }
        }
        match bounded(None, cfg.bounds.call, jobs.observe_background(id)).await {
            // A failed (or timed out) measurement is never a decision (SD4).
            None => {
                tracing::warn!(task = %id.0, "observing a background Job timed out; retrying")
            }
            Some(Err(e)) => {
                tracing::warn!(task = %id.0, error = ?e, "observing a background Job failed; retrying")
            }
            Some(Ok(obs)) => match decide(&obs, age_of(row.created_at), start_bound) {
                Decision::Wait | Decision::Adopt => {}
                Decision::Collect => {
                    match bounded(None, cfg.bounds.collect, jobs.collect_background(id)).await {
                        Some(Ok(result)) => {
                            finish_reporting(pool, rules, hub, &row, result, &FINISH_BACKOFFS).await;
                            return;
                        }
                        Some(Err(e)) => {
                            tracing::warn!(task = %id.0, error = ?e, "collecting a background Job's result failed; retrying")
                        }
                        None => {
                            tracing::warn!(task = %id.0, "collecting a background Job's result timed out; retrying")
                        }
                    }
                }
                Decision::Fail(text) => {
                    finish_reporting(pool, rules, hub, &row, failed_result(text), &FINISH_BACKOFFS).await;
                    return;
                }
                Decision::Timeout => {
                    finish_reporting(pool, rules, hub, &row, JobResult::Timeout, &FINISH_BACKOFFS).await;
                    return;
                }
            },
        }
        tokio::time::sleep(cfg.poll_interval).await;
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub adopted: usize,
    pub completed: usize,
}

/// Spec §9.1. For every running job row NOT in the in-flight set: observe, `decide`, apply. It never creates, feeds,
/// mints for or deletes anything. Bounded: every runner call has a timeout, the pass stops at the tick budget
/// (the rest wait for the next tick), and a failing write is not retried inline (`finish_with` without backoffs: the Job
/// and its log still exist, so the next tick re-collects).
pub async fn reconcile(deps: &TurnDeps) -> anyhow::Result<ReconcileReport> {
    reconcile_until(
        deps,
        tokio::time::Instant::now() + deps.background.config.bounds.tick_budget,
    )
    .await
}

pub async fn reconcile_until(
    deps: &TurnDeps,
    deadline: tokio::time::Instant,
) -> anyhow::Result<ReconcileReport> {
    let start_bound = Duration::from_secs(deps.background.config.start_seconds);
    let bounds = deps.background.config.bounds;
    let mut report = ReconcileReport::default();
    let mut admission = super::supervision::Admission::new(deps);
    for SupervisedJob { row, supervisor } in admission.running_rows(RECONCILE_BATCH).await? {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("the background Job reconcile hit its tick budget; the remaining rows wait for the next tick");
            break;
        }
        if deps.background.is_inflight(row.id) || !admission.admit(row.id, supervisor, true).await {
            continue;
        }
        let obs = match bounded(
            Some(deadline),
            bounds.call,
            deps.jobs.observe_background(row.id),
        )
        .await
        {
            Some(Ok(o)) => o,
            Some(Err(e)) => {
                tracing::warn!(task = %row.id.0, error = ?e, "observing a background Job failed; no decision this tick");
                continue;
            }
            None => {
                tracing::warn!(task = %row.id.0, "observing a background Job timed out; no decision this tick");
                continue;
            }
        };
        match decide(&obs, age_of(row.created_at), start_bound) {
            Decision::Wait => {}
            Decision::Adopt => {
                if let Some(guard) = deps.background.register(row.id) {
                    report.adopted += 1;
                    spawn_supervisor_reporting(
                        deps.pool.clone(),
                        deps.jobs.clone(),
                        deps.background.clone(),
                        guard,
                        row,
                        Mode::Adopt,
                        Some(deps.turn_control.activity().clone()),
                    );
                }
            }
            Decision::Collect => {
                match bounded(
                    Some(deadline),
                    bounds.collect,
                    deps.jobs.collect_background(row.id),
                )
                .await
                {
                    Some(Ok(result)) => {
                        report.completed += usize::from(
                            finish_reporting(
                                &deps.pool,
                                deps.background.output_rules(),
                                Some(deps.turn_control.activity()),
                                &row,
                                result,
                                &[],
                            )
                            .await,
                        )
                    }
                    Some(Err(e)) => {
                        tracing::warn!(task = %row.id.0, error = ?e, "collecting a background Job's result failed; retrying next tick")
                    }
                    None => {
                        tracing::warn!(task = %row.id.0, "collecting a background Job's result timed out; retrying next tick")
                    }
                }
            }
            Decision::Fail(text) => {
                report.completed += usize::from(
                    finish_reporting(
                        &deps.pool,
                        deps.background.output_rules(),
                        Some(deps.turn_control.activity()),
                        &row,
                        failed_result(text),
                        &[],
                    )
                    .await,
                )
            }
            Decision::Timeout => {
                report.completed += usize::from(
                    finish_reporting(
                        &deps.pool,
                        deps.background.output_rules(),
                        Some(deps.turn_control.activity()),
                        &row,
                        JobResult::Timeout,
                        &[],
                    )
                    .await,
                )
            }
        }
    }
    Ok(report)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReapReport {
    pub reaped: usize,
    pub failed: usize,
}

/// Spec §10.1. The ONLY deleter: terminal job rows with `job_reaped_at IS NULL`, oldest first. `Deleted` and `NotFound`
/// (a Job that was never created, or is already TTL-deleted) mark the row reaped; any other error leaves it for the next
/// tick. The token Secret is garbage-collected through its ownerReference.
pub async fn reap(deps: &TurnDeps) -> anyhow::Result<ReapReport> {
    reap_until(
        deps,
        tokio::time::Instant::now() + deps.background.config.bounds.tick_budget,
    )
    .await
}

/// Ends the Job's registry row before its Job is deleted, so the Job's token stops working first. A failed write is logged and the
/// delete still runs; the leader sweep ends a row left live.
async fn end_registry_row(deps: &TurnDeps, id: task::TaskId) {
    if let Err(e) = kubeclaw_store::egress::end_jobs(&deps.pool, &[id.0]).await {
        tracing::warn!(task = %id.0, error = ?e, "ending a background job's registry row failed; the sweep ends it");
    }
}

/// `reap` with an explicit tick deadline: each delete is bounded, the pass stops at the deadline, and a
/// timed-out delete is a failed delete (retried next tick). A database error marking one row reaped skips that row
/// (the Job is already gone, the delete is idempotent next tick) instead of aborting the batch.
pub async fn reap_until(
    deps: &TurnDeps,
    deadline: tokio::time::Instant,
) -> anyhow::Result<ReapReport> {
    let mut report = ReapReport::default();
    let mut admission = super::supervision::Admission::new(deps);
    for SupervisedJob { row, supervisor } in admission.unreaped_rows(REAP_BATCH).await? {
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("the background Job reaper hit its tick budget; the remaining rows wait for the next tick");
            break;
        }
        // The supervisor still owns it (it may be inside start_background); the next tick reaps.
        if deps.background.is_inflight(row.id) || !admission.admit(row.id, supervisor, false).await {
            continue;
        }
        end_registry_row(deps, row.id).await;
        let gone = match bounded(
            Some(deadline),
            deps.background.config.bounds.call,
            deps.jobs.delete_background(row.id),
        )
        .await
        {
            Some(Ok(DeleteOutcome::Deleted)) => true,
            Some(Ok(DeleteOutcome::NotFound)) => true, // 404: the Job was never created, or is already gone
            Some(Err(e)) => {
                tracing::warn!(task = %row.id.0, error = ?e, "deleting a background Job failed; retried next tick");
                false
            }
            None => {
                tracing::warn!(task = %row.id.0, "deleting a background Job timed out; retried next tick");
                false
            }
        };
        if gone {
            match task::mark_job_reaped(&deps.pool, row.id).await {
                Ok(_) => report.reaped += 1,
                Err(e) => {
                    tracing::error!(task = %row.id.0, error = ?e, "marking a background Job reaped failed; retried next tick");
                    report.failed += 1;
                }
            }
        } else {
            report.failed += 1;
        }
    }
    Ok(report)
}
fn tool_error(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// `background tool <name>` clipped to 200 CHARACTERS (the table CHECK counts characters), never inside one (SD6).
pub fn job_description(tool: &str) -> String {
    format!("background tool {tool}")
        .chars()
        .take(task::MAX_DESCRIPTION_CHARS)
        .collect()
}

/// Spec §5 steps 1-5. Returns the MCP-shaped tool result; every failure is a model-visible `isError`, never an `Err`.
/// The second element is the typed failure classification (`from_background_start` for the quota family and every other
/// start refusal; `internal_error` for a delegation or identity mint failure, which `start_inner` flags itself).
pub async fn start(
    deps: &TurnDeps,
    ctx: &TurnContext,
    manifest: &ToolManifestRow,
    invocation: ToolInvocation,
    attachments: Vec<WorkspaceAttachment>,
    grant: crate::jobs::ServiceGrant,
) -> (Value, Option<crate::turn::failure::FailureCode>) {
    let mut internal = false;
    let result = start_inner(deps, ctx, manifest, invocation, attachments, grant, &mut internal).await;
    let failure = if internal {
        Some(crate::turn::failure::FailureCode::InternalError)
    } else {
        crate::turn::failure::from_background_start(&result)
    };
    (result, failure)
}

/// The chain check of a Job start: a turn deeper than `KUBECLAW_AGENT_MAX_CHAIN_DEPTH` starts nothing. It runs first, before the
/// delegation mint, the supervisor registration, the quota and the row.
fn chain_refusal(deps: &TurnDeps, ctx: &TurnContext) -> Option<Value> {
    let depth = deps.live_turns.chain_depth(&ctx.turn_id.0);
    let limit = deps.turn_control.agent_run_limits().max_chain_depth;
    super::chain_limit_refused(depth, limit).then(|| tool_error(crate::turn::agent::CHAIN_LIMIT_REACHED))
}

async fn start_inner(
    deps: &TurnDeps,
    ctx: &TurnContext,
    manifest: &ToolManifestRow,
    invocation: ToolInvocation,
    attachments: Vec<WorkspaceAttachment>,
    grant: crate::jobs::ServiceGrant,
    internal: &mut bool,
) -> Value {
    use super::background_text::*;
    if let Some(refused) = chain_refusal(deps, ctx) {
        return refused;
    }
    let name = manifest.name.as_str();
    let Some(declared) = manifest
        .background_deadline_seconds
        .and_then(|d| u32::try_from(d).ok())
        .filter(|d| *d >= 1)
    else {
        tracing::error!(tool = ?name, "a background tool row carries an out-of-range deadline");
        return tool_error(JOB_REGISTRATION_FAILED_TEXT);
    };
    let eff = deps.background.config.effective_deadline(declared);
    let task_id = task::TaskId(uuid::Uuid::new_v4()); // SD1: the supervisor-set registration needs the id BEFORE the insert
    let ttl = Duration::from_secs(eff) + BACKGROUND_TOKEN_SLACK;
    // 1. Tokens BEFORE the row (SD2): a mint failure is a tool error with no row, no cap slot and no follow-up.
    let delegation = match deps.keyring.as_ref() {
        Some(keyring) => {
            match delegation::job_task_delegation(keyring, ctx, task_id, name, &manifest.uses, manifest.background_reporting, ttl, &invocation.scope)
            {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!(error = ?e, tool = ?name, "minting a background tool delegation failed");
                    if crate::turn::scope_mint_oversize(&e) {
                        crate::target_scope_metrics::record_scoped_refusal(crate::target_scope_metrics::ScopedRefusal::MintOversize);
                        return tool_error(crate::turn::SCOPE_MINT_REFUSAL);
                    }
                    *internal = true;
                    return tool_error(&format!(
                        "tool {name} could not be run: delegation unavailable for this turn"
                    ));
                }
            }
        }
        None => None, // no keyring: a tool simply gets none (as foreground)
    };
    let identity = match crate::turn::tool_job_identity(deps, ctx, manifest, ttl).await {
        Ok(i) => i,
        Err(failed) => {
            *internal = true;
            return failed;
        }
    };
    // 2. Register the supervisor id BEFORE the insert; the guard drops on every early return below.
    let Some(guard) = deps.background.register(task_id) else {
        tracing::error!(task = %task_id.0, "a fresh task id was already in flight");
        return tool_error(JOB_REGISTRATION_FAILED_TEXT);
    };
    // 3. task_create quota, charged to the ORIGINAL principal (as `task::create::run`). A token is spent even when the cap refuses below.
    if crate::turn::durable::admit(deps, ctx).is_err() {
        // Owner admission before the consume; a fenced turn consumes and creates nothing.
        *internal = true;
        return tool_error(JOB_REGISTRATION_FAILED_TEXT);
    }
    let refuse = match quota::check_and_consume(
        &deps.pool,
        &ctx.principal,
        Some(&ctx.channel_instance),
        QuotaKind::TaskCreate,
    )
    .await
    {
        Ok(QuotaDecision::Allow) => None,
        Ok(QuotaDecision::Exceeded { .. }) => Some("quota"),
        Ok(QuotaDecision::AnonymousDenied) => {
            tracing::warn!(reason = crate::turn::ANONYMOUS_NO_BUCKET_REASON, instance_id = %ctx.channel_instance, "task creation refused: anonymous sender with no task_create bucket");
            Some("anonymous")
        }
        Err(e) => {
            tracing::error!(error = ?e, "the task_create quota check failed");
            return tool_error(JOB_REGISTRATION_FAILED_TEXT);
        }
    };
    // 4. The row (the cap check is INSIDE create_task, after the quota, under the fixed lock order).
    let description = job_description(name);
    let external_id = task::job_external_id(task_id.0);
    let fence = crate::turn::durable::fence_of(deps, &ctx.turn_id.0);
    let outcome = task::create_task_supervised(
        &deps.pool,
        &NewTask {
            chain_depth: deps.live_turns.chain_depth(&ctx.turn_id.0),
            source: "job",
            id: Some(task_id.0),
            global_cap: Some(deps.background.config.max_jobs),
            capability: name,
            external_id: &external_id,
            principal: ctx.principal,
            channel_instance: &ctx.channel_instance,
            conversation_ref: &ctx.conversation_ref,
            conversation_id: ctx.conversation.0,
            origin_turn_id: &ctx.turn_id.0,
            description: &description,
            deadline_seconds: eff,
            refuse,
            origin_tool: None,
            parent: None,
            scope_from: ctx.scope_task(),
            budget: None,
            max_running_per_principal: deps.turn_control.max_running_tasks_per_principal(),
        },
        fence.as_ref(),
        Some(deps.background.instance_id()),
    )
    .await;
    match outcome {
        Ok(CreateOutcome::Created(row)) => {
            if register_or_end(deps, ctx, name, &row).await.is_err() {
                return tool_error(JOB_REGISTRATION_FAILED_TEXT);
            }
            let started = job_started_json(&row, name);
            let audited = row.clone();
            let req = BackgroundStart {
                services: grant,
                task: task_id,
                tool: manifest.clone(),
                inv: invocation,
                principal: ctx.principal,
                attachments,
                delegation,
                identity,
                deadline_seconds: eff,
                created_at: row.created_at,
            };
            // Before the spawn: a job that completes at once publishes `task.settled`, which must follow `task.started`.
            super::report_task_started(deps.turn_control.activity(), &audited, "job");
            spawn_supervisor_reporting(
                deps.pool.clone(),
                deps.jobs.clone(),
                deps.background.clone(),
                guard,
                row,
                Mode::Fresh(Box::new(req)),
                Some(deps.turn_control.activity().clone()),
            );
            // After the spawn: no await sits between the insert and the supervisor owning the registration, so a
            // cancel or reconciler tick during the audit write finds a supervised job.
            audit_task(&deps.pool, &audited, "allow", "task created").await;
            started
        }
        Ok(CreateOutcome::Refused { row, reason }) => {
            audit_task(
                &deps.pool,
                &row,
                "deny",
                &format!("task creation refused: {reason}"),
            )
            .await;
            tool_error(&match reason {
                "quota" => JOB_QUOTA_TEXT.to_string(),
                "anonymous" => JOB_ANONYMOUS_TEXT.to_string(),
                _ => job_limit_text(deps.turn_control.max_running_tasks_per_principal()),
            })
        }
        // `parent` is always None here, so a parent refusal cannot occur; fail closed like the global cap.
        Ok(
            CreateOutcome::CapacityReached
            | CreateOutcome::ParentNotRunning
            | CreateOutcome::ParentDeadlineTooClose
            | CreateOutcome::TooManyChildren
            | CreateOutcome::TaskBudgetExceeded
            | CreateOutcome::TaskLimit
            | CreateOutcome::TargetScopeRequired
            | CreateOutcome::TargetScopeConflict
            | CreateOutcome::TargetScopeTooLate,
        ) => tool_error(JOB_CAPACITY_TEXT),
        // A fresh UUID cannot be Existing / InUse: an internal error, logged.
        Ok(CreateOutcome::Existing(_) | CreateOutcome::InUse) => {
            tracing::error!(task = %task_id.0, "create_task reported a duplicate for a fresh job id");
            tool_error(JOB_REGISTRATION_FAILED_TEXT)
        }
        Err(e) => {
            if kubeclaw_store::fence::is_fenced(&e) {
                // HA-D2: another process holds the turn; no task row was written and the turn ends `Fenced`.
                tracing::info!(tool = ?name, "a background task was not created: the turn is fenced");
            } else {
                tracing::error!(error = ?e, tool = ?name, "registering a background task failed");
            }
            tool_error(JOB_REGISTRATION_FAILED_TEXT)
        }
    }
}

/// Registers the just-created task's Job id. A refusal ends the row as failed (the reaper finds no Job to delete) and starts nothing.
async fn register_or_end(deps: &TurnDeps, ctx: &TurnContext, tool: &str, row: &TaskRow) -> Result<(), ()> {
    if crate::turn::egress::register_task(deps, ctx, tool, row.id.0).await.is_ok() {
        return Ok(());
    }
    let result = failed_result(TOOL_COULD_NOT_BE_RUN);
    // No settled notice and no delivery: the model was told this task never started. If the finish fails, the reconciler fails the
    // row at its start bound.
    if finish_reporting(&deps.pool, deps.background.output_rules(), None, row, result, &FINISH_BACKOFFS).await {
        let _ = task::mark_undeliverable(&deps.pool, row.id, "the job could not be registered").await;
    }
    Err(())
}

fn job_started_json(row: &TaskRow, tool: &str) -> Value {
    json!({"content": [{"type": "text", "text": super::background_text::job_started(&row.id.0.to_string(), tool)}], "isError": false})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::BgObservation::*;
    use crate::task::background_text::{TOOL_COULD_NOT_BE_RUN as NOT_RUN, TOOL_POD_LOST as LOST};

    const B: Duration = Duration::from_secs(300);

    /// Drift test (typed tool failures 4.3): the texts `decide` really produces are classified `tool_unavailable`.
    #[test]
    fn decide_failure_texts_are_classified_tool_unavailable() {
        for obs in [PodLost, Terminating, Missing, Pending { fed: true }] {
            let Decision::Fail(text) = decide(&obs, Duration::ZERO, B) else { panic!("{obs:?} must fail") };
            assert_eq!(
                crate::turn::failure::from_job_error_tail(text),
                crate::turn::failure::FailureCode::ToolUnavailable,
                "{text}"
            );
        }
    }
    fn fin(fed: bool) -> BgObservation {
        Finished {
            exit_code: 0,
            reason: Some("Completed".into()),
            fed,
        }
    }

    #[test]
    fn decide_has_one_case_per_row_of_the_table() {
        let young = Duration::from_secs(10);
        // 1 / 2 / 5 / 8 / 9 (PodLost) / 3.
        assert_eq!(decide(&Missing, young, B), Decision::Fail(NOT_RUN));
        assert_eq!(decide(&Terminating, young, B), Decision::Fail(LOST));
        assert_eq!(decide(&PodLost, young, B), Decision::Fail(LOST));
        assert_eq!(decide(&DeadlineExceeded, young, B), Decision::Timeout);
        // 4 / 6: finished AND fed -> collect. 7: finished, NOT fed -> fail, even with a valid log (SD9, mutation 13).
        assert_eq!(decide(&fin(true), young, B), Decision::Collect);
        assert_eq!(decide(&fin(false), young, B), Decision::Fail(NOT_RUN));
        // 12: pending but fed is anomalous.
        assert_eq!(
            decide(&Pending { fed: true }, young, B),
            Decision::Fail(LOST)
        );
        // 13: running and fed.
        assert_eq!(decide(&Running { fed: true }, young, B), Decision::Adopt);
        // 10 / 11 / 14: not fed -> wait while age <= bound, fail after. The boundary is exact.
        for obs in [Pending { fed: false }, Running { fed: false }] {
            assert_eq!(decide(&obs, young, B), Decision::Wait);
            assert_eq!(
                decide(&obs, B, B),
                Decision::Wait,
                "age == start_bound waits"
            );
            assert_eq!(
                decide(&obs, B + Duration::from_secs(1), B),
                Decision::Fail(NOT_RUN),
                "start_bound + 1 s fails"
            );
        }
        // Age is irrelevant to the fed / finished rows (a 7-day Job is not "too old").
        let week = Duration::from_secs(604_800);
        assert_eq!(decide(&Running { fed: true }, week, B), Decision::Adopt);
        assert_eq!(decide(&fin(true), week, B), Decision::Collect);
    }

    #[tokio::test]
    async fn register_run_refuses_a_present_id_and_never_overwrites() {
        let jobs = BackgroundJobs::new(BackgroundConfig::default());
        let id = Uuid::new_v4();
        let first = jobs.register_run(id, MonoInstant::now()).expect("first registration");
        assert!(jobs.register_run(id, MonoInstant::now()).is_none(), "a present id is refused");
        assert_eq!(jobs.try_register_run(id, MonoInstant::now()).err(), Some(RegisterRefused::Present));
        assert!(jobs.is_run_registered(id), "the first registration is untouched");
        drop(first);
        assert!(!jobs.is_run_registered(id));
        assert!(jobs.register_run(id, MonoInstant::now()).is_some());
    }

    #[test]
    fn the_inflight_set_registers_once_and_the_guard_removes_the_id_even_on_a_panic() {
        let bg = BackgroundJobs::new(BackgroundConfig::default());
        let id = TaskId(uuid::Uuid::new_v4());
        let g = bg.register(id).expect("first registration");
        assert!(bg.is_inflight(id));
        assert!(
            bg.register(id).is_none(),
            "a present id cannot be registered twice (the reconciler never double-drives)"
        );
        drop(g);
        assert!(!bg.is_inflight(id));
        let g2 = bg.register(id).expect("registrable again after the drop");
        // A panic inside the guarded future unwinds through the guard (mutation 27).
        let bg2 = Arc::new(bg);
        let bgc = bg2.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = g2;
            let _ = &bgc;
            panic!("supervisor panic");
        }));
        assert!(r.is_err());
        assert!(!bg2.is_inflight(id), "the guard dropped during unwinding");
        assert!(bg2.register(id).is_some());
    }

    #[tokio::test]
    async fn wait_idle_returns_when_the_last_guard_drops_and_immediately_when_empty() {
        let bg = Arc::new(BackgroundJobs::new(BackgroundConfig::default()));
        tokio::time::timeout(Duration::from_secs(5), bg.wait_idle())
            .await
            .expect("empty set is idle");
        let g = bg.register(TaskId(uuid::Uuid::new_v4())).unwrap();
        let waiter = {
            let bg = bg.clone();
            tokio::spawn(async move { bg.wait_idle().await })
        };
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished(), "a held guard keeps the set busy");
        drop(g);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("idle after the drop")
            .unwrap();
    }

    #[test]
    fn the_task_description_is_clipped_on_a_character_boundary() {
        assert_eq!(job_description("scan_site"), "background tool scan_site");
        let long = "é".repeat(300); // two-byte characters: a byte clip would split one
        let d = job_description(&long);
        assert_eq!(d.chars().count(), 200);
        assert!(
            d.starts_with("background tool é")
                && d.chars()
                    .all(|c| c == 'é' || "background tool ".contains(c))
        );
        assert!(
            kubeclaw_store::task::valid_description(&d),
            "the clipped text satisfies the table CHECK rule"
        );
        let exactly = "a".repeat(200 - "background tool ".len());
        assert_eq!(
            job_description(&exactly).chars().count(),
            200,
            "exactly 200 is untouched"
        );
    }
}
