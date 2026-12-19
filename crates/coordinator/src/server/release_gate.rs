//! The release gate and the mode gate (HA-D6, HA R11): what a starting replica checks against the live `coordinator_instance` rows before
//! it migrates. It runs before the replica row exists, so a waiting binary shows no row; `/readyz` answers 503 with the phase text.
//!
//! * A release with a migration is a full stop: while this binary embeds a migration the database lacks and a live peer runs another
//!   schema, wait (log every [`GATE_LOG_EVERY`], retry every [`GATE_RETRY`]).
//! * Mode switches are a full stop too, enforced on the active side: an active replica waits while a live `single` replica exists.
//! * ...and on the single side: a single replica that finds a live `active` replica gives up the singleton lock (its key is the active
//!   leader lock's), waits WITHOUT it while a live `active` replica exists, then takes the lock again and re-runs the gate.
//! * A database newer than the binary is refused (exit 70); sqlx's own unknown-migration error stays the second line.

use std::time::{Duration, Instant};

use anyhow::Context;
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::coordinator_instance::PeerSchema;
use sqlx::PgPool;

use crate::config::{CoordinatorConfig, CoordinatorMode};
use crate::readiness::Readiness;
use crate::replica::StartupRefused;

/// How often the gate re-reads the peers while waiting.
pub const GATE_RETRY: Duration = Duration::from_secs(5);
/// How often the reason is logged while waiting.
pub const GATE_LOG_EVERY: Duration = Duration::from_secs(30);
/// The readiness phase (and log text) of the release gate.
pub const FULL_STOP_PHASE: &str = "waiting for a full stop: this release carries a migration; scale the coordinator to 0, apply, scale up";
/// The readiness phase (and log text) of the mode gate.
pub const MODE_SWITCH_PHASE: &str = "waiting for a full stop: a single-mode coordinator is running; scale to 0 before switching modes";

/// The readiness phase (and log text) of a single-mode replica that finds active replicas alive.
pub const ACTIVE_RUNNING_PHASE: &str = "waiting for a full stop: active-mode coordinators are running; scale to 0 before switching modes";

/// Logged when a read fails while the gate already waits; the gate reads again at the next retry (HA R11 fix wave M3).
pub const GATE_READ_RETRY: &str = "the release gate could not read the replicas; retrying";

/// What the gate decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    Proceed,
    WaitFullStop,
    WaitModeSwitch,
    /// A single-mode replica holds the singleton lock while active replicas are alive.
    WaitActiveRunning,
}

/// The pure decision. `pending`: this binary embeds a migration the database lacks; `known`: the highest migration this binary embeds.
pub fn decide(mode: CoordinatorMode, pending: bool, known: i64, peers: &[PeerSchema]) -> Gate {
    if mode == CoordinatorMode::Single {
        // The singleton lock shares its key with the active leader lock, so a leader gap lets a single replica win it beside live
        // active replicas: wait for the full stop instead (HA-D27).
        return if peers.iter().any(|p| p.mode == "active") {
            Gate::WaitActiveRunning
        } else {
            Gate::Proceed
        };
    }
    if peers.iter().any(|p| p.mode == "single") {
        return Gate::WaitModeSwitch;
    }
    if pending && peers.iter().any(|p| i64::from(p.schema_version) != known) {
        return Gate::WaitFullStop;
    }
    Gate::Proceed
}

/// Refuses a database whose applied schema `applied` is newer than this binary's `known` (exit 70). `None` (an empty database) and a
/// lower version pass.
pub fn refuse_newer_schema(applied: Option<i64>, known: i64) -> anyhow::Result<()> {
    match applied {
        Some(a) if a > known => Err(anyhow::Error::from(StartupRefused { code: 70 }).context(format!(
            "the database schema {a} is newer than this binary ({known}): run the newer image or restore the database"
        ))),
        _ => Ok(()),
    }
}

/// How [`wait`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    Proceed,
    /// The shutdown signal arrived while waiting (the caller exits 0).
    Shutdown,
    /// A single-mode replica found active replicas alive. The readiness phase and the first log line are set; the caller must give up
    /// the singleton lock (it is the active leader lock's key) and call [`wait_for_active_stop`] before taking it again.
    ActiveRunning,
}

/// Waits until [`decide`] says proceed, or returns [`Waited::ActiveRunning`] for a single replica that must let go of its lock first.
/// Sets the readiness phase while waiting and restores `migrating` on proceed.
pub async fn wait(
    pool: &PgPool,
    config: &CoordinatorConfig,
    readiness: &Readiness,
    shutdown: Shutdown,
) -> anyhow::Result<Waited> {
    let known = kubeclaw_store::known_schema_version();
    let mut last_log: Option<Instant> = None;
    loop {
        // The first read's error stops startup as before; once the gate waits, a failed read keeps the readiness text and is retried.
        let (pending, peers) = match read(pool).await {
            Ok(r) => r,
            Err(e) if last_log.is_some() => {
                tracing::warn!(error = %format!("{e:#}"), "{GATE_READ_RETRY}");
                tokio::select! {
                    _ = shutdown.clone().wait() => return Ok(Waited::Shutdown),
                    _ = tokio::time::sleep(GATE_RETRY) => {}
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        let phase = match decide(config.mode, pending, known, &peers) {
            Gate::Proceed => {
                readiness.set_phase("migrating");
                return Ok(Waited::Proceed);
            }
            Gate::WaitActiveRunning => {
                readiness.set_phase(ACTIVE_RUNNING_PHASE);
                tracing::warn!("{ACTIVE_RUNNING_PHASE}");
                return Ok(Waited::ActiveRunning);
            }
            Gate::WaitFullStop => FULL_STOP_PHASE,
            Gate::WaitModeSwitch => MODE_SWITCH_PHASE,
        };
        readiness.set_phase(phase);
        if last_log.is_none_or(|t| t.elapsed() >= GATE_LOG_EVERY) {
            tracing::warn!("{phase}");
            last_log = Some(Instant::now());
        }
        tokio::select! {
            _ = shutdown.clone().wait() => return Ok(Waited::Shutdown),
            _ = tokio::time::sleep(GATE_RETRY) => {}
        }
    }
}

/// Waits, holding no lock, until no live `active` replica remains (same retry and log cadence as [`wait`]). `false`: the shutdown signal
/// arrived. A failed read keeps the phase and is retried.
pub async fn wait_for_active_stop(
    pool: &PgPool,
    readiness: &Readiness,
    shutdown: Shutdown,
) -> bool {
    let mut last_log = Instant::now();
    loop {
        tokio::select! {
            _ = shutdown.clone().wait() => return false,
            _ = tokio::time::sleep(GATE_RETRY) => {}
        }
        match kubeclaw_store::coordinator_instance::live_schema_peers(pool).await {
            Ok(peers) if !peers.iter().any(|p| p.mode == "active") => return true,
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "{GATE_READ_RETRY}"),
        }
        readiness.set_phase(ACTIVE_RUNNING_PHASE);
        if last_log.elapsed() >= GATE_LOG_EVERY {
            tracing::warn!("{ACTIVE_RUNNING_PHASE}");
            last_log = Instant::now();
        }
    }
}

/// What the gate reads: whether this binary has migrations to apply, and the live replicas.
async fn read(pool: &PgPool) -> anyhow::Result<(bool, Vec<PeerSchema>)> {
    let pending = kubeclaw_store::pending_migrations(pool)
        .await
        .context("reading the pending migrations")?;
    let peers = kubeclaw_store::coordinator_instance::live_schema_peers(pool)
        .await
        .context("reading the live replicas")?;
    Ok((pending, peers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn peer(schema: i32, mode: &str) -> PeerSchema {
        PeerSchema {
            id: Uuid::new_v4(),
            schema_version: schema,
            mode: mode.into(),
        }
    }

    #[test]
    fn decide_proceeds_without_pending_migrations() {
        let peers = [peer(5, "active")];
        assert_eq!(
            decide(CoordinatorMode::Active, false, 9, &peers),
            Gate::Proceed
        );
        assert_eq!(decide(CoordinatorMode::Active, true, 9, &[]), Gate::Proceed);
        assert_eq!(
            decide(CoordinatorMode::Active, true, 9, &[peer(9, "active")]),
            Gate::Proceed
        );
    }

    #[test]
    fn decide_waits_for_a_full_stop_when_a_live_peer_runs_another_schema() {
        let peers = [peer(9, "active"), peer(8, "active")];
        assert_eq!(
            decide(CoordinatorMode::Active, true, 9, &peers),
            Gate::WaitFullStop
        );
    }

    #[test]
    fn decide_waits_for_a_mode_switch_while_a_single_peer_is_alive() {
        let peers = [peer(9, "single")];
        assert_eq!(
            decide(CoordinatorMode::Active, false, 9, &peers),
            Gate::WaitModeSwitch
        );
    }

    #[test]
    fn single_mode_ignores_migrations_and_single_peers_but_waits_for_active_ones() {
        let peers = [peer(1, "single")];
        assert_eq!(
            decide(CoordinatorMode::Single, true, 9, &peers),
            Gate::Proceed
        );
        assert_eq!(decide(CoordinatorMode::Single, true, 9, &[]), Gate::Proceed);
        let peers = [peer(1, "single"), peer(1, "active")];
        assert_eq!(
            decide(CoordinatorMode::Single, false, 9, &peers),
            Gate::WaitActiveRunning
        );
    }

    #[test]
    fn refuse_newer_schema_passes_none_and_lower() {
        assert!(refuse_newer_schema(None, 119).is_ok());
        assert!(refuse_newer_schema(Some(118), 119).is_ok());
        assert!(refuse_newer_schema(Some(119), 119).is_ok());
        let e = refuse_newer_schema(Some(120), 119).unwrap_err();
        assert_eq!(e.downcast_ref::<StartupRefused>().unwrap().code, 70);
        let text = format!("{e:#}");
        assert!(text.contains("120") && text.contains("119"), "{text}");
    }
}
