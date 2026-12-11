//! Version-aware claiming (HA-D6): during a rolling upgrade a replica older than a newer ready peer leaves resumable `running` rows
//! to it, so a turn is resumed by the code that understands the newest transcript format.
//!
//! A replica is GATED while some live peer with a strictly higher `(schema_version, binary_version)` (a) is ready now, (b) was ready
//! at any instant of the last [`NEWER_ESCAPE`] (monotonic memory), or (c) is alive but not yet ready and started less than
//! [`NEWER_ESCAPE`] ago. Otherwise it is not gated. A gated replica still claims a `running` row whose lease lapsed more than
//! `HOLD_ESCAPE_LAPSED` ago (decided in SQL by `ClaimScope::hold_resumable`). Queued rows and ended-row work are never gated, and
//! mode `single` builds no gate.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;
use kubeclaw_store::coordinator_instance::{list_alive_peers, PeerView};
use sqlx::PgPool;
use uuid::Uuid;

/// How long a newer peer keeps the gate shut after it was last seen ready, and how long a newer peer that has not become ready yet
/// counts as still starting.
pub const NEWER_ESCAPE: Duration = Duration::from_secs(60);

/// This replica's identity for the comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicaVersion {
    pub id: Uuid,
    pub schema: i32,
    pub binary: String,
}

/// The ordering key of a version: schema first, then the binary version as a hand-parsed `x.y.z` (a `-rc1` or `+build` suffix is
/// ignored). A binary version that does not parse sorts lowest.
pub fn version_key(schema: i32, binary: &str) -> (i32, Option<(u64, u64, u64)>) {
    (schema, parse_triple(binary))
}

fn parse_triple(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut it = core.split('.');
    let mut next = || it.next()?.parse::<u64>().ok();
    let triple = (next()?, next()?, next()?);
    it.next().is_none().then_some(triple)
}

/// The version gate of one replica (see the module doc). The memory is monotonic: it only holds `Instant`s.
pub struct VersionGate {
    me: ReplicaVersion,
    state: Mutex<GateState>,
}

#[derive(Default)]
struct GateState {
    /// When a currently ready newer peer was last seen.
    last_ready_newer: Option<Instant>,
    /// What the last decision was, for the transition log.
    holding: bool,
}

impl VersionGate {
    pub fn new(me: ReplicaVersion) -> Self {
        Self {
            me,
            state: Mutex::new(GateState::default()),
        }
    }

    /// Whether resumable `running` rows are to be left to a newer peer, given the live peers `peers` at `now`. This replica itself is
    /// never its own newer peer.
    pub fn holds(&self, peers: &[PeerView], now: Instant) -> bool {
        let mine = version_key(self.me.schema, &self.me.binary);
        let mut holds = false;
        let mut ready_newer = false;
        for p in peers {
            if p.id == self.me.id || version_key(p.schema_version, &p.binary_version) <= mine {
                continue;
            }
            if p.ready {
                ready_newer = true;
            } else if p.started_age_secs < NEWER_ESCAPE.as_secs_f64() {
                holds = true;
            }
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if ready_newer {
            st.last_ready_newer = Some(now);
            return true;
        }
        holds
            || st
                .last_ready_newer
                .is_some_and(|t| now.saturating_duration_since(t) < NEWER_ESCAPE)
    }

    /// Reads the live peers and decides; logs one INFO line per transition.
    pub async fn hold_now(&self, pool: &PgPool) -> anyhow::Result<bool> {
        let peers = list_alive_peers(pool)
            .await
            .context("listing the live replicas for the version gate")?;
        let holds = self.holds(&peers, Instant::now());
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.holding != holds {
            st.holding = holds;
            if holds {
                tracing::info!("recovery: leaving resumable running rows to a newer ready replica");
            } else {
                tracing::info!("recovery: no newer ready replica; claiming resumable rows");
            }
        }
        Ok(holds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn me() -> ReplicaVersion {
        ReplicaVersion {
            id: Uuid::new_v4(),
            schema: 110,
            binary: "0.1.5".into(),
        }
    }

    fn peer(schema: i32, binary: &str, ready: bool, age: f64) -> PeerView {
        PeerView {
            id: Uuid::new_v4(),
            schema_version: schema,
            binary_version: binary.into(),
            ready,
            started_age_secs: age,
        }
    }

    #[test]
    fn version_keys_order_schema_first_then_numeric_binary_and_unparsable_lowest() {
        assert!(version_key(111, "0.0.1") > version_key(110, "9.9.9"));
        assert!(version_key(110, "0.1.10") > version_key(110, "0.1.9"));
        assert_eq!(version_key(110, "0.1.9-rc1"), version_key(110, "0.1.9"));
        assert_eq!(version_key(110, "0.1.9+b7"), version_key(110, "0.1.9"));
        assert!(version_key(110, "garbage") < version_key(110, "0.0.0"));
        assert_eq!(version_key(110, "1.2"), (110, None));
        assert_eq!(version_key(110, "1.2.3.4"), (110, None));
        assert_eq!(version_key(110, ""), (110, None));
    }

    #[test]
    fn a_currently_ready_newer_peer_holds_the_gate() {
        let g = VersionGate::new(me());
        let t = Instant::now();
        assert!(g.holds(&[peer(110, "0.1.6", true, 1000.0)], t));
        assert!(g.holds(&[peer(111, "0.1.0", true, 1000.0)], t));
        assert!(!g.holds(&[], t + Duration::from_secs(1000)));
    }

    #[test]
    fn a_not_ready_draining_or_stale_newer_peer_does_not_hold_it_once_60_seconds_old() {
        let g = VersionGate::new(me());
        let t = Instant::now();
        assert!(!g.holds(&[peer(110, "0.1.6", false, 60.5)], t));
        assert!(!g.holds(&[peer(110, "0.1.6", false, 3600.0)], t));
    }

    #[test]
    fn a_newer_peer_still_starting_under_60_seconds_holds_it() {
        let g = VersionGate::new(me());
        let t = Instant::now();
        assert!(g.holds(&[peer(110, "0.1.6", false, 12.0)], t));
        assert!(!g.holds(&[peer(110, "0.1.6", false, 61.0)], t));
    }

    #[test]
    fn a_peer_ready_within_the_last_60_seconds_holds_it_after_it_stops_being_ready() {
        let g = VersionGate::new(me());
        let t = Instant::now();
        assert!(g.holds(&[peer(110, "0.1.6", true, 500.0)], t));
        let draining = [peer(110, "0.1.6", false, 500.0)];
        assert!(g.holds(&draining, t + Duration::from_secs(59)));
        assert!(!g.holds(&draining, t + Duration::from_secs(60)));
        assert!(!g.holds(&[], t + Duration::from_secs(61)));
    }

    #[test]
    fn an_equal_or_older_peer_never_holds_it() {
        let g = VersionGate::new(me());
        let t = Instant::now();
        let peers = [
            peer(110, "0.1.5", true, 5.0),
            peer(110, "0.1.4", true, 5.0),
            peer(109, "9.0.0", true, 5.0),
            peer(110, "0.1.5-rc1", false, 5.0),
            peer(110, "junk", true, 5.0),
        ];
        assert!(!g.holds(&peers, t));
        assert!(
            !g.holds(&peers, t + Duration::from_secs(1)),
            "no memory either"
        );
    }

    #[test]
    fn the_replica_itself_is_not_its_own_newer_peer() {
        let m = me();
        let g = VersionGate::new(m.clone());
        let mut p = peer(999, "9.9.9", true, 5.0);
        p.id = m.id;
        assert!(!g.holds(&[p], Instant::now()));
    }
}
