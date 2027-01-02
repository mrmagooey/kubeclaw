//! Process-global registry of the coordinator's background loops (spec decision V5). Until a loop adopts it nothing says whether it
//! is alive or when it last succeeded; with it `/metrics` carries, per loop:
//!
//! * `kubeclaw_loop_passes_total{loop,result}` (`result` is `ok`, `failed` or `panicked`),
//! * `kubeclaw_loop_last_success_timestamp_seconds{loop}` (unix time of the last `ok` pass; 0 until the first),
//! * `kubeclaw_loop_running{loop}` (1 from registration until the loop's future ends or is dropped, then 0).
//!
//! A loop registers by [`spawn_loop`] (a spawner that owns the `tokio::spawn`) or by [`guarded`] (a `run_*` function that the caller
//! spawns itself: the registration happens when the function is CALLED, the guard lives in the returned future). Each pass then calls
//! [`LoopHandle::pass`] once. A loop whose future ends (returns, panics or is dropped) while the process is not shutting down logs an
//! error naming it and `/healthz` on the blob and admin listeners answers 503 (see [`LoopHealth`]), so the kubelet's liveness probe restarts the pod; there is no in-process restart. The binary hands its `Shutdown` to [`watch_shutdown`] (so a loop that ends on the signal itself is never mistaken for a crash); [`mark_shutting_down`] is the manual flag.
//!
//! Loop names are static snake_case words. [`LOOP_NAMES`] are the loops every coordinator starts (an integration test asserts each is
//! `running` on `/metrics`); [`CONDITIONAL_LOOP_NAMES`] register only when their feature or setting starts them. A source test pins
//! both lists to the names actually registered in `src/`.

use kubeclaw_metrics::{CounterVec, GaugeVec};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// The loops started unconditionally by `kubeclaw-coordinator`.
pub const LOOP_NAMES: &[&str] = &[
    "admin_state_prune",
    "channel_outbox",
    "service_notice",
    "hook_notice",
    "output_rules_refresher",
    "background_heartbeat",
    "scheduler",
    "capability_prober",
    "inbound_pruner",
    "link_code_pruner",
    "approval_pruner",
    "service_reaper",
    "lifecycle_worker",
    "task_event_worker",
    "readiness_checker",
    "outbox_sampler",
    "replica_prune",
    "retention",
    "signal_bus",
    "turn_cancel_poll",
    "turn_lease",
    "turn_recovery",
];

/// Loops started only when configured: `parked_notice` (`KUBECLAW_PARKED_APPROVAL_NOTICES`), `activity_sweeper` (the activity hub enabled),
/// `singleton_lock` (the singleton lock hook, on in production), `instance_heartbeat`, `instance_lock`, `leader_lock` and `leader_try` (the replica loops, which
/// exist only when a `Replica` does), `registry_sync`, `channel_session_watch`, `channel_outbox_drain` and `peer_check` (active mode only),
/// `egress_profiles_reload` (`KUBECLAW_EGRESS_PROFILES_PATH` set).
pub const CONDITIONAL_LOOP_NAMES: &[&str] = &[
    "parked_notice",
    "activity_sweeper",
    "singleton_lock",
    "instance_lock",
    "leader_lock",
    "instance_heartbeat",
    "leader_try",
    "registry_sync",
    "channel_session_watch",
    "channel_outbox_drain",
    "peer_check",
    "egress_profiles_reload",
];

/// How a loop behaves when several coordinators run active/active (HA-D7), pinned by [`LOOP_CLASSES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopClass {
    /// Acts outside a transaction: every pass goes through the leader gate (`LeaderGate::pass` / `verify`).
    Leader,
    /// Safe on every replica through a compare-and-set, an owner or lease predicate (some duties inside are leader-gated).
    Cas,
    /// A `SKIP LOCKED` worker: nothing needed.
    SkipLocked,
    /// An idempotent delete or write, safe on every replica.
    Idempotent,
    /// Per-process memory, metric or connection: nothing to do.
    PerReplica,
}

/// The class of every loop in [`LOOP_NAMES`] and [`CONDITIONAL_LOOP_NAMES`] (a unit test pins the two to each other). A new loop must be
/// classified here, which forces the question "what happens when two replicas run it".
pub const LOOP_CLASSES: &[(&str, LoopClass)] = &[
    ("activity_sweeper", LoopClass::PerReplica),
    ("admin_state_prune", LoopClass::Leader),
    ("approval_pruner", LoopClass::Idempotent),
    ("background_heartbeat", LoopClass::Cas),
    ("capability_prober", LoopClass::Leader),
    ("channel_outbox", LoopClass::SkipLocked),
    ("channel_outbox_drain", LoopClass::Cas),
    ("channel_session_watch", LoopClass::PerReplica),
    ("egress_profiles_reload", LoopClass::PerReplica),
    ("hook_notice", LoopClass::SkipLocked),
    ("inbound_pruner", LoopClass::Idempotent),
    ("instance_heartbeat", LoopClass::Idempotent),
    ("instance_lock", LoopClass::PerReplica),
    ("leader_lock", LoopClass::PerReplica),
    ("leader_try", LoopClass::PerReplica),
    ("lifecycle_worker", LoopClass::SkipLocked),
    ("link_code_pruner", LoopClass::Idempotent),
    ("outbox_sampler", LoopClass::PerReplica),
    ("output_rules_refresher", LoopClass::PerReplica),
    ("parked_notice", LoopClass::SkipLocked),
    ("peer_check", LoopClass::PerReplica),
    ("readiness_checker", LoopClass::PerReplica),
    ("registry_sync", LoopClass::PerReplica),
    ("replica_prune", LoopClass::Leader),
    ("retention", LoopClass::Idempotent),
    ("scheduler", LoopClass::Cas),
    ("service_notice", LoopClass::SkipLocked),
    ("service_reaper", LoopClass::Leader),
    ("signal_bus", LoopClass::PerReplica),
    ("singleton_lock", LoopClass::PerReplica),
    ("task_event_worker", LoopClass::SkipLocked),
    ("turn_cancel_poll", LoopClass::PerReplica),
    ("turn_lease", LoopClass::Cas),
    ("turn_recovery", LoopClass::Cas),
];

/// The outcome of one pass of a loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassResult {
    Ok,
    Failed,
    Panicked,
}

impl PassResult {
    /// The worse of two results: `Panicked` over `Failed` over `Ok`.
    pub const fn worse(self, other: PassResult) -> PassResult {
        match (self, other) {
            (PassResult::Panicked, _) | (_, PassResult::Panicked) => PassResult::Panicked,
            (PassResult::Failed, _) | (_, PassResult::Failed) => PassResult::Failed,
            _ => PassResult::Ok,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            PassResult::Ok => "ok",
            PassResult::Failed => "failed",
            PassResult::Panicked => "panicked",
        }
    }
}

static PASSES: CounterVec = CounterVec::new(
    "kubeclaw_loop_passes_total",
    "Passes of a background loop by result (ok, failed, panicked).",
    &["loop", "result"],
);
static LAST_SUCCESS: GaugeVec = GaugeVec::new(
    "kubeclaw_loop_last_success_timestamp_seconds",
    "Unix time of the last successful pass of a background loop (0 before the first).",
    &["loop"],
);
static RUNNING: GaugeVec = GaugeVec::new(
    "kubeclaw_loop_running",
    "1 while a background loop's task is alive, 0 once it has ended.",
    &["loop"],
);
/// Loops that called [`LoopHandle::finish`] and whose guard has not yet dropped: their end is normal and is not logged.
static FINISHED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
/// Loops that ended unexpectedly (outside shutdown, without `finish`) and have not registered again: the set `/healthz` reports.
static ENDED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static SHUTDOWN: std::sync::OnceLock<kubeclaw_broker::shutdown::Shutdown> =
    std::sync::OnceLock::new();

/// Called by the binary once graceful shutdown is requested: loops ending after this are expected to.
pub fn mark_shutting_down() {
    SHUTTING_DOWN.store(true, Ordering::SeqCst);
}

/// Alternative to [`mark_shutting_down`] that cannot race a loop which itself ends ON the shutdown signal (the capability prober): the
/// binary hands over the `Shutdown` it installed and [`is_shutting_down`] asks it directly.
pub fn watch_shutdown(shutdown: kubeclaw_broker::shutdown::Shutdown) {
    let _ = SHUTDOWN.set(shutdown);
}

/// Calls [`mark_shutting_down`] when dropped. The binary holds one for the whole of its server function, so a server function that
/// returns early (a startup failure after some loops were spawned) marks the process as ending before the runtime drops the loops'
/// tasks; otherwise every one of them would log "ended outside shutdown" and bury the real error.
pub struct MarkShuttingDownOnDrop;

impl Drop for MarkShuttingDownOnDrop {
    fn drop(&mut self) {
        mark_shutting_down();
    }
}

/// The process's shutdown handle, once the binary installed it (`None` in tests): long-lived streams end when it fires.
pub fn shutdown_handle() -> Option<kubeclaw_broker::shutdown::Shutdown> {
    SHUTDOWN.get().cloned()
}

pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::SeqCst) || SHUTDOWN.get().is_some_and(|s| s.is_triggered())
}

/// What one observation of a repeatedly checked thing changed about its failure episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    /// It was fine (or never checked) and just failed: log once, with the error.
    Failed,
    /// It was failing and just succeeded: log once.
    Recovered,
    /// Nothing changed: log nothing (the failure is still going on, or all is well).
    Unchanged,
}

/// Tracks one thing's failure episodes so a loop logs on transitions only (one warn when it starts failing, one info when it
/// recovers) instead of once per pass for as long as, say, the database is down.
#[derive(Debug, Default)]
pub struct FailureEpisode {
    failing: bool,
}

impl FailureEpisode {
    pub fn observe(&mut self, failed: bool) -> Transition {
        match (self.failing, failed) {
            (false, true) => {
                self.failing = true;
                Transition::Failed
            }
            (true, false) => {
                self.failing = false;
                Transition::Recovered
            }
            _ => Transition::Unchanged,
        }
    }
}

/// A loop's reporting handle (cheap to clone).
#[derive(Debug, Clone, Copy)]
pub struct LoopHandle {
    name: &'static str,
}

impl LoopHandle {
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Declares that this loop is about to end NORMALLY (for example a loop holding a `Weak` whose owner is gone): when its future
    /// ends, `kubeclaw_loop_running` goes to 0 as usual but no "ended outside shutdown" error is logged. Call it on the path that
    /// returns; a loop that ends without calling it is reported as a crash.
    pub fn finish(&self) {
        let mut f = FINISHED.lock().unwrap_or_else(|p| p.into_inner());
        if !f.contains(&self.name) {
            f.push(self.name);
        }
    }

    /// Records one pass; an `Ok` also moves the last-success timestamp.
    pub fn pass(&self, result: PassResult) {
        PASSES.inc(&[self.name, result.as_str()]);
        if result == PassResult::Ok {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64().floor());
            LAST_SUCCESS.set(&[self.name], now);
        }
    }
}

/// Marks `name` running and makes its families visible before the first pass. Registering a name again (a test, a restart of the
/// loop in one process) just sets it running again, and two loops registered under the same name share ONE `kubeclaw_loop_running`
/// gauge (and one set of pass counters): the gauge is 0 as soon as either of them ends. Names are meant to be unique per process; this
/// is not enforced, so tests may re-register.
pub fn register(name: &'static str) -> LoopHandle {
    FINISHED.lock().unwrap_or_else(|p| p.into_inner()).retain(|n| *n != name);
    ENDED.lock().unwrap_or_else(|p| p.into_inner()).retain(|n| *n != name);
    RUNNING.set(&[name], 1.0);
    for r in [PassResult::Ok, PassResult::Failed, PassResult::Panicked] {
        PASSES.add(&[name, r.as_str()], 0);
    }
    // Creates the series at 0 on the first registration; a re-registered loop keeps its last success.
    LAST_SUCCESS.with(&[name]);
    LoopHandle { name }
}

/// Sets running to 0 when dropped (the future ended, panicked or was dropped) and logs it unless the process is shutting down.
struct EndGuard(&'static str);

impl Drop for EndGuard {
    fn drop(&mut self) {
        RUNNING.set(&[self.0], 0.0);
        if end_is_unexpected(self.0, is_shutting_down()) {
            let mut ended = ENDED.lock().unwrap_or_else(|p| p.into_inner());
            if !ended.contains(&self.0) {
                ended.push(self.0);
            }
            drop(ended);
            tracing::error!(
                name = self.0,
                panicked = std::thread::panicking(),
                "a background loop ended outside shutdown; it is not restarted"
            );
        }
    }
}

/// Whether the end of loop `name` deserves the error log: not during shutdown, and not when the loop called [`LoopHandle::finish`]
/// (consumed here, so a later loop under the same name starts clean).
fn end_is_unexpected(name: &'static str, shutting_down: bool) -> bool {
    let mut f = FINISHED.lock().unwrap_or_else(|p| p.into_inner());
    let finished = f.iter().position(|n| *n == name).map(|i| f.swap_remove(i)).is_some();
    !shutting_down && !finished
}

/// The sorted names of loops that ended unexpectedly and have not registered again (the registry view behind [`LoopHealth::global`]).
fn ended_loops() -> Vec<&'static str> {
    let mut v = ENDED.lock().unwrap_or_else(|p| p.into_inner()).clone();
    v.sort_unstable();
    v
}

/// What `/healthz` asks: which registered loops ended unexpectedly. Production uses [`LoopHealth::global`]; a test injects its own
/// ([`LoopHealth::fixed`] or [`LoopHealth::from_fn`]) so process-global state poisoned by another test cannot fail a health test.
#[derive(Clone)]
pub struct LoopHealth(std::sync::Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>);

impl LoopHealth {
    /// The process-global registry.
    pub fn global() -> Self {
        Self(std::sync::Arc::new(ended_loops))
    }

    /// A fixed set of ended loops.
    pub fn fixed(names: Vec<&'static str>) -> Self {
        Self(std::sync::Arc::new(move || names.clone()))
    }

    /// A caller-supplied view (a test's own set, which a loop under test can change).
    pub fn from_fn(f: impl Fn() -> Vec<&'static str> + Send + Sync + 'static) -> Self {
        Self(std::sync::Arc::new(f))
    }

    /// The names of the loops that ended unexpectedly, sorted.
    pub fn ended(&self) -> Vec<&'static str> {
        let mut v = (self.0)();
        v.sort_unstable();
        v
    }
}

/// Registers `name` NOW (so it is visible as soon as this is called) and returns the loop's future, which reports running 0 when it
/// ends. For `run_*` functions whose caller owns the spawn.
pub fn guarded<F, Fut>(name: &'static str, f: F) -> impl Future<Output = ()> + Send + 'static
where
    F: FnOnce(LoopHandle) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let handle = register(name);
    let guard = EndGuard(name);
    let fut = f(handle);
    async move {
        let _guard = guard;
        fut.await;
    }
}

/// [`guarded`] on a fresh task.
pub fn spawn_loop<F, Fut>(name: &'static str, f: F) -> tokio::task::JoinHandle<()>
where
    F: FnOnce(LoopHandle) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(guarded(name, f))
}

/// The three families, for `metrics::render_all`.
pub fn render(out: &mut String) {
    PASSES.render(out);
    LAST_SUCCESS.render(out);
    RUNNING.render(out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn passes(name: &str, result: &str) -> u64 {
        PASSES.with(&[name, result]).get()
    }

    #[test]
    fn worse_orders_panicked_over_failed_over_ok() {
        use PassResult::*;
        assert_eq!(Ok.worse(Ok), Ok);
        assert_eq!(Ok.worse(Failed), Failed);
        assert_eq!(Failed.worse(Ok), Failed);
        assert_eq!(Failed.worse(Panicked), Panicked);
        assert_eq!(Panicked.worse(Ok), Panicked);
    }

    #[test]
    fn passes_are_counted_per_result_and_only_ok_moves_last_success() {
        let h = register("t_counting");
        assert_eq!(LAST_SUCCESS.with(&["t_counting"]).get(), 0.0);
        h.pass(PassResult::Failed);
        h.pass(PassResult::Panicked);
        h.pass(PassResult::Failed);
        assert_eq!(
            LAST_SUCCESS.with(&["t_counting"]).get(),
            0.0,
            "a failure is not a success"
        );
        h.pass(PassResult::Ok);
        assert_eq!(
            (
                passes("t_counting", "ok"),
                passes("t_counting", "failed"),
                passes("t_counting", "panicked")
            ),
            (1, 2, 1)
        );
        assert!(LAST_SUCCESS.with(&["t_counting"]).get() > 1.6e9);
    }

    #[test]
    fn a_failure_episode_reports_only_its_start_and_its_end() {
        let mut e = FailureEpisode::default();
        let seen: Vec<_> = [false, true, true, true, false, false, true].map(|f| e.observe(f)).into();
        use Transition::*;
        assert_eq!(seen, [Unchanged, Failed, Unchanged, Unchanged, Recovered, Unchanged, Failed]);
    }

    #[tokio::test]
    async fn a_loop_that_finishes_is_not_an_unexpected_end() {
        // A loop that ends without `finish` is reported (outside shutdown); one that calls it first is not, and only once.
        assert!(end_is_unexpected("t_unfinished", false));
        assert!(!end_is_unexpected("t_unfinished", true), "shutdown is never unexpected");
        register("t_finished").finish();
        assert!(!end_is_unexpected("t_finished", false));
        assert!(end_is_unexpected("t_finished", false), "the finish is consumed by the end it announced");
        // Through the real guard: running goes to 0 either way.
        let j = spawn_loop("t_finishes", |h| async move { h.finish() });
        j.await.unwrap();
        assert_eq!(RUNNING.with(&["t_finishes"]).get(), 0.0);
        assert!(end_is_unexpected("t_finishes", false), "the guard consumed the finish");
    }

    fn ended(name: &str) -> bool {
        ended_loops().contains(&name)
    }

    #[tokio::test]
    async fn an_unexpected_end_flips_health_and_registering_again_clears_it() {
        let health = LoopHealth::global();
        let j = spawn_loop("t_ended_returns", |h| async move { h.pass(PassResult::Ok) });
        j.await.unwrap();
        assert!(ended("t_ended_returns"));
        assert!(health.ended().contains(&"t_ended_returns"));
        // A panic is an unexpected end too, and the name is listed once.
        let j = spawn_loop("t_ended_panics", |_| async move { panic!("boom") });
        assert!(j.await.unwrap_err().is_panic());
        assert!(ended("t_ended_panics"));
        let j = spawn_loop("t_ended_panics", |_| async move { panic!("boom") });
        let _ = j.await;
        assert_eq!(ended_loops().iter().filter(|n| **n == "t_ended_panics").count(), 1);
        // Registering the name again (a restart of the loop) clears it.
        let _h = register("t_ended_returns");
        assert!(!ended("t_ended_returns"));
    }

    #[tokio::test]
    async fn an_expected_end_does_not_flip_health() {
        let j = spawn_loop("t_ended_finishes", |h| async move { h.finish() });
        j.await.unwrap();
        assert!(!ended("t_ended_finishes"), "finish() is a normal end");
        // Shutdown: the end-guard's own check, without touching the process-global flag.
        assert!(!end_is_unexpected("t_ended_shutdown", true));
        assert!(!ended("t_ended_shutdown"));
    }

    #[test]
    fn loop_health_views_are_sorted_and_injectable() {
        assert!(LoopHealth::fixed(vec![]).ended().is_empty());
        assert_eq!(LoopHealth::fixed(vec!["b", "a"]).ended(), vec!["a", "b"]);
        assert_eq!(LoopHealth::from_fn(|| vec!["z", "y"]).ended(), vec!["y", "z"]);
    }

    #[tokio::test]
    async fn a_loop_that_returns_ends_running() {
        let j = spawn_loop("t_returns", |h| async move { h.pass(PassResult::Ok) });
        j.await.unwrap();
        assert_eq!(RUNNING.with(&["t_returns"]).get(), 0.0);
        assert_eq!(passes("t_returns", "ok"), 1);
    }

    #[tokio::test]
    async fn a_loop_is_running_while_alive_and_a_panicking_loop_ends_running() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let j = spawn_loop("t_alive", |_| async move {
            let _ = rx.await;
        });
        assert_eq!(RUNNING.with(&["t_alive"]).get(), 1.0);
        tx.send(()).unwrap();
        j.await.unwrap();
        assert_eq!(RUNNING.with(&["t_alive"]).get(), 0.0);

        let j = spawn_loop("t_panics", |_| async move {
            panic!("boom");
        });
        assert!(j.await.unwrap_err().is_panic());
        assert_eq!(RUNNING.with(&["t_panics"]).get(), 0.0);
    }

    #[test]
    fn render_contains_the_three_families() {
        register("t_render").pass(PassResult::Ok);
        let mut out = String::new();
        render(&mut out);
        for (name, kind) in [
            ("kubeclaw_loop_passes_total", "counter"),
            ("kubeclaw_loop_last_success_timestamp_seconds", "gauge"),
            ("kubeclaw_loop_running", "gauge"),
        ] {
            assert!(
                out.contains(&format!("# TYPE {name} {kind}\n")),
                "{name}: {out}"
            );
        }
        assert!(
            out.contains("kubeclaw_loop_running{loop=\"t_render\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_loop_passes_total{loop=\"t_render\",result=\"ok\"} 1\n"),
            "{out}"
        );
        assert!(
            out.contains("kubeclaw_loop_passes_total{loop=\"t_render\",result=\"panicked\"} 0\n"),
            "{out}"
        );
    }

    /// The name lists are exactly the names registered in `src/`: a loop added without a list entry (or the reverse) fails here.
    #[test]
    fn the_name_lists_match_the_registrations_in_the_source() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push(p);
                }
            }
        }
        let mut files = Vec::new();
        walk(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let mut found = std::collections::BTreeSet::new();
        for f in files.iter().filter(|f| !f.ends_with("supervise.rs")) {
            let src = std::fs::read_to_string(f).unwrap();
            let src = src.split("\n#[cfg(test)]").next().unwrap();
            // Whitespace is dropped so a call that rustfmt broke after the opening parenthesis is still found.
            let src: String = src.split_whitespace().collect();
            for marker in [
                "supervise::register(\"",
                "supervise::guarded(\"",
                "supervise::spawn_loop(\"",
            ] {
                for part in src.split(marker).skip(1) {
                    found.insert(part.split('"').next().unwrap().to_string());
                }
            }
        }
        let mut listed: Vec<&str> = LOOP_NAMES
            .iter()
            .chain(CONDITIONAL_LOOP_NAMES)
            .copied()
            .collect();
        let n = listed.len();
        listed.sort_unstable();
        listed.dedup();
        assert_eq!(listed.len(), n, "a name is listed twice");
        assert_eq!(found.iter().map(String::as_str).collect::<Vec<_>>(), listed);
    }

    #[test]
    fn every_loop_name_has_exactly_one_class() {
        let mut named: Vec<&str> = LOOP_NAMES.iter().chain(CONDITIONAL_LOOP_NAMES).copied().collect();
        named.sort_unstable();
        let classed: Vec<&str> = LOOP_CLASSES.iter().map(|(n, _)| *n).collect();
        let mut sorted = classed.clone();
        sorted.sort_unstable();
        assert_eq!(classed, sorted, "LOOP_CLASSES is kept sorted by name");
        sorted.dedup();
        assert_eq!(sorted.len(), classed.len(), "a loop is classified twice");
        assert_eq!(classed, named);
        let leaders: Vec<&str> = LOOP_CLASSES.iter().filter(|(_, c)| *c == LoopClass::Leader).map(|(n, _)| *n).collect();
        assert_eq!(leaders, ["admin_state_prune", "capability_prober", "replica_prune", "service_reaper"]);
    }

    #[test]
    fn loop_classes_pin_the_session_loops() {
        let class = |n: &str| LOOP_CLASSES.iter().find(|(x, _)| *x == n).map(|(_, c)| *c);
        assert_eq!(class("channel_session_watch"), Some(LoopClass::PerReplica));
        assert_eq!(class("replica_prune"), Some(LoopClass::Leader));
        assert!(CONDITIONAL_LOOP_NAMES.contains(&"channel_session_watch"));
        // The prune also runs in single mode (`LeaderGate::always`), so it is started unconditionally.
        assert!(LOOP_NAMES.contains(&"replica_prune"));
    }
}
