//! The leader try loop and the [`LeaderGate`] (HA-D4, HA-D7). In `active` mode every replica holds a dedicated LEADER session
//! (never the instance-lock connection) and tries, non-blocking, every `KUBECLAW_COORDINATOR_LEADER_POLL_MS` to take the singleton
//! advisory lock on it. The winner keeps it until its session dies; the session is pinged by the `leader_lock` loop (3 s ping, 5 s
//! bound), whose loss action ends the process. Leadership is therefore never inferred from a stale flag alone: [`LeaderGate::verify`]
//! re-checks `pg_locks` on the leader session, bounded, and every leader duty passes through [`LeaderGate::pass`].
//!
//! In R1 the gate has no duties: no existing loop is wrapped (a later cycle wraps the singleton-only loops). In `single` mode the gate
//! is [`LeaderGate::always`]: that process holds the singleton lock by construction.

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
            }),
        }
    }

    /// Active mode: not the leader until the try loop takes the lock on `session`.
    pub(crate) fn contending(session: Arc<SingletonLock>) -> LeaderGate {
        LeaderGate {
            state: Arc::new(GateState {
                always: false,
                leader: AtomicBool::new(false),
                session: Some(session),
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

    pub(crate) fn promote(&self) {
        self.state.leader.store(true, Ordering::SeqCst);
        LEADER.set(1.0);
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
        let gate = LeaderGate {
            state: Arc::new(GateState {
                always: false,
                leader: AtomicBool::new(false),
                session: None,
            }),
        };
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

    #[tokio::test]
    async fn always_is_leader_and_verifies_true_without_a_connection() {
        let gate = LeaderGate::always();
        assert!(gate.is_leader());
        assert!(gate.verify().await);
    }

    #[test]
    fn render_names_the_leader_gauge() {
        let mut out = String::new();
        render(&mut out);
        assert!(out.contains("# TYPE kubeclaw_coordinator_leader gauge"));
    }
}
