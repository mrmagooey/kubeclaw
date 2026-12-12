//! The leader try loop and the [`LeaderGate`] (HA-D4, HA-D7). In `active` mode every replica holds a dedicated LEADER session
//! (never the instance-lock connection) and tries, non-blocking, every `KUBECLAW_COORDINATOR_LEADER_POLL_MS` to take the singleton
//! advisory lock on it. The winner keeps it until its session dies; the session is pinged by the `leader_lock` loop (3 s ping, 5 s
//! bound), whose loss action ends the process. Leadership is therefore never inferred from a stale flag alone: [`LeaderGate::verify`]
//! re-checks `pg_locks` on the leader session, bounded, and every leader duty passes through [`LeaderGate::pass`].
//!
//! In `single` mode the gate is [`LeaderGate::always`]: that process holds the singleton lock by construction. A duty that must run
//! again at each later leadership watches [`LeaderGate::promotions`].

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_metrics::Gauge;

use crate::singleton::SingletonLock;
use crate::supervise::{LoopHandle, PassResult};

static LEADER: Gauge = Gauge::new(
    "kubeclaw_coordinator_leader",
    "1 while this coordinator is the leader (holds the singleton lock on its leader session; always 1 in single mode), 0 otherwise.",
);

/// Appends `kubeclaw_coordinator_leader` (HELP and TYPE always), for `metrics::render_all`.
pub fn render(out: &mut String) {
    LEADER.render(out);
}

struct GateState {
    /// Single mode: leader by construction.
    always: bool,
    leader: AtomicBool,
    /// The leader session (active mode only).
    session: Option<Arc<SingletonLock>>,
    /// Counts promotions (never demotions), so a watcher sees each leadership gained.
    promotions: tokio::sync::watch::Sender<u64>,
}

/// Whether this process may do leader-only work. Cheap to clone.
#[derive(Clone)]
pub struct LeaderGate {
    state: Arc<GateState>,
}

impl LeaderGate {
    /// Single mode: always the leader, no connection needed.
    pub fn always() -> LeaderGate {
        LeaderGate {
            state: Arc::new(GateState {
                always: true,
                leader: AtomicBool::new(true),
                session: None,
                promotions: tokio::sync::watch::channel(0).0,
            }),
        }
    }

    /// Never the leader, never verifies, no session: for tests of follower behaviour.
    #[doc(hidden)]
    pub fn follower() -> LeaderGate {
        LeaderGate {
            state: Arc::new(GateState {
                always: false,
                leader: AtomicBool::new(false),
                session: None,
                promotions: tokio::sync::watch::channel(0).0,
            }),
        }
    }

    /// The promotion generation: incremented on every promote, never on a demote.
    ///
    /// `subscribe()` marks the current value as already seen, so a promotion that happened before this call is not reported by
    /// `changed()`; the receiver starts at that generation with `has_changed()` false. A consumer must therefore check
    /// [`is_leader`](Self::is_leader) first and start its leader work when it is already leader, and only then wait on `changed()` for
    /// the next promotion. `LeaderGate::always()` is leader from the start and never promotes, so its receiver never changes.
    pub fn promotions(&self) -> tokio::sync::watch::Receiver<u64> {
        self.state.promotions.subscribe()
    }

    /// Active mode: not the leader until the try loop takes the lock on `session`.
    pub(crate) fn contending(session: Arc<SingletonLock>) -> LeaderGate {
        LeaderGate {
            state: Arc::new(GateState {
                always: false,
                leader: AtomicBool::new(false),
                session: Some(session),
                promotions: tokio::sync::watch::channel(0).0,
            }),
        }
    }

    /// The last known state; use [`verify`](Self::verify) just before a side effect.
    pub fn is_leader(&self) -> bool {
        self.state.always || self.state.leader.load(Ordering::SeqCst)
    }

    /// Single: true. Active: a bounded `pg_locks` check on the leader session; a failed or negative check demotes at once.
    pub async fn verify(&self) -> bool {
        if self.state.always {
            return true;
        }
        if !self.state.leader.load(Ordering::SeqCst) {
            return false;
        }
        let held = match &self.state.session {
            Some(s) => s.held_by_me().await.unwrap_or(false),
            None => false,
        };
        if !held {
            self.demote();
        }
        held
    }

    /// Runs `work` as one pass of `h` only when leadership verifies; otherwise records an `Ok` pass and does nothing.
    pub async fn pass<F, Fut>(&self, h: &LoopHandle, work: F)
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = PassResult>,
    {
        if self.is_leader() && self.verify().await {
            h.pass(work().await);
        } else {
            h.pass(PassResult::Ok);
        }
    }

    /// Marks this gate leader and counts the promotion (the try loop's step; public so tests can drive a gate).
    #[doc(hidden)]
    pub fn promote(&self) {
        self.state.leader.store(true, Ordering::SeqCst);
        LEADER.set(1.0);
        self.state.promotions.send_modify(|g| *g += 1);
    }

    pub(crate) fn demote(&self) {
        if !self.state.always && self.state.leader.swap(false, Ordering::SeqCst) {
            LEADER.set(0.0);
        }
    }

    pub(crate) fn session(&self) -> Option<&Arc<SingletonLock>> {
        self.state.session.as_ref()
    }
}

/// Sets the gauge for a process that is the leader by construction (single mode).
pub(crate) fn set_single_gauge() {
    LEADER.set(1.0);
}

/// Sleeps `d` or until shutdown; true when shutdown ended it.
async fn nap(shutdown: &Shutdown, d: Duration) -> bool {
    tokio::select! {
        _ = shutdown.clone().wait() => true,
        _ = tokio::time::sleep(d) => false,
    }
}

/// The supervised `leader_try` loop: while not leader, one bounded `try_take` per `poll` on the leader session (each attempt is a
/// pass: `Failed` when the attempt errors). Ends on shutdown. A lost session is ended by the session's own ping loop (process exit).
pub(crate) async fn try_loop(h: LoopHandle, gate: LeaderGate, poll: Duration, shutdown: Shutdown) {
    let Some(session) = gate.session().cloned() else {
        h.finish();
        return;
    };
    loop {
        if shutdown.is_triggered() {
            h.finish();
            return;
        }
        if gate.state.leader.load(Ordering::SeqCst) {
            h.pass(PassResult::Ok);
        } else {
            match session.try_take().await {
                Ok(true) => {
                    tracing::info!("this coordinator is now the leader");
                    gate.promote();
                    h.pass(PassResult::Ok);
                }
                Ok(false) => h.pass(PassResult::Ok),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "leader try failed");
                    h.pass(PassResult::Failed);
                }
            }
        }
        if nap(&shutdown, poll).await {
            h.finish();
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[tokio::test]
    async fn a_non_leader_pass_reports_ok_and_does_not_run_the_work() {
        // A contending gate without a session can never verify.
        let gate = LeaderGate::follower();
        let ran = AtomicUsize::new(0);
        let h = crate::supervise::register("leader_gate_unit_test");
        gate.pass(&h, || async {
            ran.fetch_add(1, Ordering::SeqCst);
            PassResult::Failed
        })
        .await;
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        let mut out = String::new();
        crate::supervise::render(&mut out);
        assert!(out.contains(
            "kubeclaw_loop_passes_total{loop=\"leader_gate_unit_test\",result=\"ok\"} 1"
        ));
    }

    #[test]
    fn a_late_promotions_subscriber_sees_the_current_generation_as_already_seen() {
        let gate = LeaderGate::follower();
        gate.promote();
        let rx = gate.promotions();
        assert_eq!(*rx.borrow(), 1);
        assert!(
            !rx.has_changed().unwrap(),
            "subscribe() marks gen 1 as seen"
        );
        assert!(
            gate.is_leader(),
            "so a consumer learns of it from is_leader()"
        );
        gate.promote();
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow(), 2);
    }

    #[tokio::test]
    async fn always_is_leader_and_verifies_true_without_a_connection() {
        let gate = LeaderGate::always();
        assert!(gate.is_leader());
        assert!(gate.verify().await);
    }

    #[test]
    fn promote_increments_the_generation_each_time_and_demote_does_not() {
        let gate = LeaderGate::follower();
        let rx = gate.promotions();
        assert_eq!(*rx.borrow(), 0);
        gate.promote();
        assert_eq!(*rx.borrow(), 1);
        gate.demote();
        assert_eq!(*rx.borrow(), 1);
        gate.promote();
        assert_eq!(*rx.borrow(), 2);
    }

    #[test]
    fn render_names_the_leader_gauge() {
        let mut out = String::new();
        render(&mut out);
        assert!(out.contains("# TYPE kubeclaw_coordinator_leader gauge"));
    }
}
