//! The handle the singleton duties share (HA-D7): the leader gate, the coordinator mode and the one lock probe of the process.
//! [`Singletons::local`] is the default of a [`BackgroundJobs`](crate::task::BackgroundJobs): single mode, always the leader, no probe.

use std::sync::Arc;

use crate::config::CoordinatorMode;
use crate::leader::LeaderGate;
use crate::turn::dead_owner::{LockProbe, NoProbe};

/// Cheap to clone; the clones share the gate and the probe.
#[derive(Clone)]
pub struct Singletons {
    gate: LeaderGate,
    mode: CoordinatorMode,
    probe: Arc<dyn LockProbe>,
}

impl Singletons {
    /// Single mode: always the leader, an owner with a live row counts as live.
    pub fn local() -> Singletons {
        Singletons {
            gate: LeaderGate::always(),
            mode: CoordinatorMode::Single,
            probe: Arc::new(NoProbe),
        }
    }

    pub fn new(gate: LeaderGate, mode: CoordinatorMode, probe: Arc<dyn LockProbe>) -> Singletons {
        Singletons { gate, mode, probe }
    }

    pub fn gate(&self) -> &LeaderGate {
        &self.gate
    }

    pub fn mode(&self) -> CoordinatorMode {
        self.mode
    }

    /// True in active mode (other replicas may exist).
    pub fn is_active(&self) -> bool {
        self.mode == CoordinatorMode::Active
    }

    /// The process's single lock probe, shared with turn recovery.
    pub fn probe(&self) -> &Arc<dyn LockProbe> {
        &self.probe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn singletons_local_is_single_mode_always_leader() {
        let s = Singletons::local();
        assert!(!s.is_active());
        assert!(s.gate().is_leader());
    }

    #[test]
    fn singletons_new_reports_active_for_active_mode() {
        let probe: Arc<dyn LockProbe> = Arc::new(NoProbe);
        let s = Singletons::new(
            LeaderGate::follower(),
            CoordinatorMode::Active,
            probe.clone(),
        );
        assert!(s.is_active());
        assert!(!s.gate().is_leader());
        assert!(Arc::ptr_eq(s.probe(), &probe));
        let single = Singletons::new(LeaderGate::always(), CoordinatorMode::Single, probe);
        assert!(!single.is_active());
    }
}
