//! The replica identity (HA-D3, HA-D4): the instance lock, the `coordinator_instance` row and the 5 s heartbeat.
//!
//! The types force HA-D4's order. [`open_instance_session`] opens the dedicated session (no lock); [`InstanceSession::pooler_ok`]
//! checks it is session-mode; [`InstanceSession::take`] takes the lock and yields an [`InstanceLockHeld`]; only
//! [`Replica::register`], which consumes that token, writes the row. A row is never visible before its lock is held.
//!
//! The heartbeat is its own loop on its own tick; its failure never ends the process (the lock sessions are the authority: their
//! loss action exits 70). Shutdown order in [`Replica::stop`]: clear ready, mark stopped, release the leader session, and the instance
//! lock LAST, so a peer that sees the lock takeable sees a row that is already stopped.

use std::time::Duration;

use anyhow::Context;
use kubeclaw_broker::shutdown::{Shutdown, Trigger};
use kubeclaw_store::coordinator_instance as store;
use kubeclaw_store::singleton::{instance_lock_name, LOCK_NAME};
use sqlx::PgPool;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::config::{CoordinatorConfig, CoordinatorMode};
use crate::leader::LeaderGate;
use crate::singleton::{open_session, LockKind, LockLossAction, LoopTiming, SingletonLock};

/// The heartbeat period (`instance_alive` is 15 s: three beats).
pub const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// Bound of one heartbeat (and of every other row write here).
pub const HEARTBEAT_BOUND: Duration = Duration::from_secs(5);

/// A startup refusal that ends the process with `code` (the binary's `main` maps it; every other startup error exits 1). Carried as an
/// `anyhow` source under a context that says why.
#[derive(Debug)]
pub struct StartupRefused {
    pub code: i32,
}

impl std::fmt::Display for StartupRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "startup refused (exit code {})", self.code)
    }
}

impl std::error::Error for StartupRefused {}

/// Test hook: makes [`InstanceSession::pooler_ok`] report a failed check. Set only by tests (process-global, so tests that set it
/// take a lock and clear it).
#[doc(hidden)]
pub static FORCE_POOLER_CHECK_FAILURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Test hook: makes [`InstanceSession::pooler_ok`] return an error (a statement timeout, a connection error). Same discipline as
/// [`FORCE_POOLER_CHECK_FAILURE`]: tests that set it take a lock and clear it.
#[doc(hidden)]
pub static FORCE_POOLER_CHECK_ERROR: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The instance session before its lock is taken.
pub struct InstanceSession {
    id: Uuid,
    lock: SingletonLock,
    leader: Option<SingletonLock>,
}

/// Proof that the instance lock is held. [`Replica::register`] takes it.
pub struct InstanceLockHeld {
    id: Uuid,
    lock: SingletonLock,
    leader: Option<SingletonLock>,
}

/// HA-D4 step 1: the dedicated instance session for `id`. No lock yet.
pub async fn open_instance_session(url: &str, id: Uuid) -> anyhow::Result<InstanceSession> {
    let lock = open_session(url, LockKind::Instance, &instance_lock_name(id)).await?;
    Ok(InstanceSession {
        id,
        lock,
        leader: None,
    })
}

impl InstanceSession {
    /// HA-D4 step 1 for active mode: also opens the leader session (same connect path and keepalives, no lock), so both sessions exist
    /// before the instance lock is taken. Pass the instance session through [`take`](Self::take) to [`Replica::register`].
    pub async fn open_leader(mut self, url: &str) -> anyhow::Result<InstanceSession> {
        self.leader = Some(open_session(url, LockKind::Leader, LOCK_NAME).await?);
        Ok(self)
    }

    /// HA-D4 step 2: whether the session is session-mode (no transaction pooler in front of it).
    pub async fn pooler_ok(&self) -> anyhow::Result<bool> {
        if FORCE_POOLER_CHECK_ERROR.load(std::sync::atomic::Ordering::SeqCst) {
            anyhow::bail!("forced pooler self-check error (test hook)");
        }
        if FORCE_POOLER_CHECK_FAILURE.load(std::sync::atomic::Ordering::SeqCst) {
            return Ok(false);
        }
        self.lock
            .pooler_self_check(&format!("kubeclaw-pooler-check:{}", self.id))
            .await
    }

    /// HA-D4 step 3: takes the instance lock. The key embeds a fresh uuid, so a refusal is a bug and an error, never a wait.
    pub async fn take(self) -> anyhow::Result<InstanceLockHeld> {
        anyhow::ensure!(
            self.lock.try_take().await?,
            "the instance lock for {} is already held by another session",
            self.id
        );
        Ok(InstanceLockHeld {
            id: self.id,
            lock: self.lock,
            leader: self.leader,
        })
    }
}

/// `(pod_name, pod_ip)` from `HOSTNAME` and `KUBECLAW_POD_IP`; empty or unset reads as `local` and `127.0.0.1`.
pub fn pod_identity(lookup: impl Fn(&str) -> Option<String>) -> (String, String) {
    let get = |k: &str, d: &str| {
        lookup(k)
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| d.to_string())
    };
    (
        get("HOSTNAME", "local"),
        get("KUBECLAW_POD_IP", "127.0.0.1"),
    )
}

/// Active mode must know its own address: a peer forwards calls to `pod_ip`, and the `127.0.0.1` default would send them back to the caller.
/// Refuses (exit 70) when `KUBECLAW_POD_IP` is unset or empty in active mode; single mode keeps the default.
pub fn require_pod_ip(
    mode: crate::config::CoordinatorMode,
    lookup: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<()> {
    if mode == crate::config::CoordinatorMode::Active
        && lookup("KUBECLAW_POD_IP").is_none_or(|v| v.is_empty())
    {
        return Err(anyhow::Error::from(StartupRefused { code: 70 }).context(
            "KUBECLAW_POD_IP is unset or empty: an active coordinator needs its own pod address (the coordinator-peers component sets it \
             from the status.podIP downward API)",
        ));
    }
    Ok(())
}

/// Active mode serves its admin and gateway forwards over plain `http://` and `peer_check` is a bare TCP connect (HA-D24), so listener
/// TLS (`KUBECLAW_LISTENER_TLS_CERT_FILE`/`_KEY_FILE`) is refused with several coordinators: exit 70 naming both variables.
/// Single mode is never refused.
pub fn refuse_listener_tls(
    mode: crate::config::CoordinatorMode,
    lookup: impl Fn(&str) -> Option<String>,
) -> anyhow::Result<()> {
    let set = |k: &str| lookup(k).is_some_and(|v| !v.is_empty());
    if mode == crate::config::CoordinatorMode::Active
        && (set("KUBECLAW_LISTENER_TLS_CERT_FILE") || set("KUBECLAW_LISTENER_TLS_KEY_FILE"))
    {
        return Err(anyhow::Error::from(StartupRefused { code: 70 }).context(
            "KUBECLAW_LISTENER_TLS_CERT_FILE / KUBECLAW_LISTENER_TLS_KEY_FILE are set: listener TLS is unsupported with several coordinators \
             (peers forward over plain http); unset both or run KUBECLAW_COORDINATOR_MODE=single",
        ));
    }
    Ok(())
}

/// Timings of the replica loops; tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct ReplicaTiming {
    pub heartbeat_every: Duration,
    pub lock_ping: LoopTiming,
}

impl Default for ReplicaTiming {
    fn default() -> Self {
        Self {
            heartbeat_every: HEARTBEAT_EVERY,
            lock_ping: LoopTiming::default(),
        }
    }
}

/// This process's identity among the replicas: its id, mode, lock sessions and leader gate.
pub struct Replica {
    id: Uuid,
    version: crate::turn::claim_gate::ReplicaVersion,
    mode: CoordinatorMode,
    instance: SingletonLock,
    gate: LeaderGate,
    leader_poll: Duration,
    /// Ends the heartbeat and the instance-lock ping. Fired by [`stop`](Self::stop) (or by dropping the replica), NOT by the process
    /// shutdown signal: a draining replica is alive, so its row and its lock session keep beating until the row is marked stopped.
    loops_stop: StopOnDrop,
    loops_stopped: Shutdown,
}

impl Replica {
    /// HA-D4 step 5: writes the (not ready) row and builds the gate from the leader session opened earlier (active mode). Consumes the
    /// lock token. A failure after the row is written marks the row stopped before the error returns.
    pub async fn register(
        pool: &PgPool,
        lock: InstanceLockHeld,
        config: &CoordinatorConfig,
        mode: CoordinatorMode,
    ) -> anyhow::Result<Replica> {
        let (pod_name, pod_ip) = pod_identity(|k| std::env::var(k).ok());
        let schema_version =
            tokio::time::timeout(HEARTBEAT_BOUND, store::applied_schema_version(pool))
                .await
                .context("reading the applied schema version timed out")?
                .context("reading the applied schema version")?;
        let binary_version = config
            .binary_version
            .clone()
            .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
        let version = crate::turn::claim_gate::ReplicaVersion {
            id: lock.id,
            schema: schema_version,
            binary: binary_version.clone(),
        };
        let row = store::NewInstance {
            id: lock.id,
            pod_name,
            pod_ip,
            gateway_port: i32::from(config.gateway_bind.port()),
            admin_port: i32::from(config.admin_bind.port()),
            grpc_port: i32::from(config.grpc_bind.port()),
            tls: config.listener_tls.is_some(),
            binary_version,
            schema_version,
            mode: mode.as_str().to_string(),
        };
        tokio::time::timeout(HEARTBEAT_BOUND, store::register(pool, &row))
            .await
            .context("registering the coordinator instance timed out")?
            .context("registering the coordinator instance")?;
        let InstanceLockHeld {
            id,
            lock: instance,
            leader,
        } = lock;
        // Everything after the insert can fail only here; a failure marks the row stopped before the error returns.
        let gate = match build_gate(mode, leader) {
            Ok(g) => g,
            Err(e) => {
                match tokio::time::timeout(HEARTBEAT_BOUND, store::mark_stopped(pool, id)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e2)) => {
                        tracing::warn!(error = %e2, "marking the half-registered instance stopped failed")
                    }
                    Err(_) => {
                        tracing::warn!("marking the half-registered instance stopped timed out")
                    }
                }
                return Err(e);
            }
        };
        let (loops_stop, loops_stopped) = Shutdown::channel();
        Ok(Replica {
            loops_stop: StopOnDrop(loops_stop),
            loops_stopped,
            id,
            version,
            mode,
            instance,
            gate,
            leader_poll: config.leader_poll,
        })
    }

    pub fn id(&self) -> Uuid {
        self.id
    }

    /// The id and the versions this replica wrote to its row, for the version gate.
    pub fn version(&self) -> crate::turn::claim_gate::ReplicaVersion {
        self.version.clone()
    }

    pub fn mode(&self) -> CoordinatorMode {
        self.mode
    }

    /// The leader gate (cheap clone).
    pub fn gate(&self) -> LeaderGate {
        self.gate.clone()
    }

    /// [`spawn_loops_with`](Self::spawn_loops_with) at the production timings.
    pub fn spawn_loops(
        &self,
        pool: PgPool,
        shutdown: Shutdown,
        on_loss: LockLossAction,
    ) -> Vec<JoinHandle<()>> {
        self.spawn_loops_with(pool, shutdown, on_loss, ReplicaTiming::default())
    }

    /// Both groups: [`spawn_identity_loops_with`](Self::spawn_identity_loops_with) and
    /// [`spawn_leader_loops_with`](Self::spawn_leader_loops_with).
    pub fn spawn_loops_with(
        &self,
        pool: PgPool,
        shutdown: Shutdown,
        on_loss: LockLossAction,
        timing: ReplicaTiming,
    ) -> Vec<JoinHandle<()>> {
        let mut handles = self.spawn_identity_loops_with(pool, on_loss.clone(), timing);
        handles.extend(self.spawn_leader_loops_with(shutdown, on_loss, timing));
        handles
    }

    /// [`spawn_identity_loops_with`](Self::spawn_identity_loops_with) at the production timings.
    pub fn spawn_identity_loops(
        &self,
        pool: PgPool,
        on_loss: LockLossAction,
    ) -> Vec<JoinHandle<()>> {
        self.spawn_identity_loops_with(pool, on_loss, ReplicaTiming::default())
    }

    /// Spawns `instance_lock` (the instance session's ping) and `instance_heartbeat`. They end only when [`stop`](Self::stop) fires
    /// (or the replica is dropped), never on the process shutdown signal: a draining replica is alive.
    pub fn spawn_identity_loops_with(
        &self,
        pool: PgPool,
        on_loss: LockLossAction,
        timing: ReplicaTiming,
    ) -> Vec<JoinHandle<()>> {
        let mut handles =
            vec![self
                .instance
                .spawn_loop(self.loops_stopped.clone(), on_loss, timing.lock_ping)];
        let (id, every, sd) = (self.id, timing.heartbeat_every, self.loops_stopped.clone());
        handles.push(crate::supervise::spawn_loop(
            "instance_heartbeat",
            move |h| heartbeat_loop(h, pool, id, every, sd),
        ));
        handles
    }

    /// [`spawn_leader_loops_with`](Self::spawn_leader_loops_with) at the production timings.
    pub fn spawn_leader_loops(
        &self,
        shutdown: Shutdown,
        on_loss: LockLossAction,
    ) -> Vec<JoinHandle<()>> {
        self.spawn_leader_loops_with(shutdown, on_loss, ReplicaTiming::default())
    }

    /// In active mode, `leader_lock` (the leader session's ping) and the leader try task; none in single mode. A lost leader session
    /// demotes the gate before `on_loss` runs. They end on `shutdown`.
    pub fn spawn_leader_loops_with(
        &self,
        shutdown: Shutdown,
        on_loss: LockLossAction,
        timing: ReplicaTiming,
    ) -> Vec<JoinHandle<()>> {
        let mut handles = Vec::new();
        if let Some(session) = self.gate.session() {
            let gate = self.gate.clone();
            let loss: LockLossAction = std::sync::Arc::new(move || {
                gate.demote();
                on_loss();
            });
            handles.push(session.spawn_loop(shutdown.clone(), loss, timing.lock_ping));
            let (gate, poll) = (self.gate.clone(), self.leader_poll);
            handles.push(crate::supervise::spawn_loop("leader_try", move |h| {
                crate::leader::try_loop(h, gate, poll, shutdown)
            }));
        }
        handles
    }

    /// HA-D4 step 6: the row becomes ready (peers may count on this replica).
    pub async fn mark_ready(&self, pool: &PgPool) -> anyhow::Result<()> {
        tokio::time::timeout(HEARTBEAT_BOUND, store::mark_ready(pool, self.id))
            .await
            .context("marking the instance ready timed out")?
            .context("marking the instance ready")
    }

    /// HA-D22: the row says draining and not ready, and this replica's queued rows lose their admitter (one transaction), bounded by
    /// [`HEARTBEAT_BOUND`]. Returns how many rows were cleared.
    pub async fn begin_drain(&self, pool: &PgPool) -> anyhow::Result<u64> {
        tokio::time::timeout(HEARTBEAT_BOUND, store::begin_drain(pool, self.id))
            .await
            .context("beginning the drain timed out")?
            .context("beginning the drain")
    }

    /// Clear ready, mark stopped (each bounded, failures logged), release the leader session, and the instance lock LAST.
    pub async fn stop(self, pool: &PgPool) {
        // The heartbeat and the instance ping end here, just before the row is marked stopped (a `finish`, not a failure).
        self.loops_stop.fire();
        self.gate.demote();
        for (what, r) in [
            (
                "clear_ready",
                tokio::time::timeout(HEARTBEAT_BOUND, store::clear_ready(pool, self.id)).await,
            ),
            (
                "mark_stopped",
                tokio::time::timeout(HEARTBEAT_BOUND, store::mark_stopped(pool, self.id)).await,
            ),
        ] {
            match r {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!(error = %e, what, "stopping the instance row"),
                Err(_) => tracing::warn!(what, "stopping the instance row timed out"),
            }
        }
        if let Some(s) = self.gate.session() {
            s.release_shared().await;
        }
        self.instance.release().await;
    }
}

/// Fires its trigger on drop (and by [`fire`](Self::fire)); firing twice is harmless. A [`Replica`] holds one so that dropping it
/// without `stop` still ends its loops.
struct StopOnDrop(Trigger);

impl StopOnDrop {
    fn fire(&self) {
        self.0.fire();
    }
}

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.fire();
    }
}

/// The gate of `mode`: always-leader for single, contending on the pre-opened leader session for active.
fn build_gate(mode: CoordinatorMode, leader: Option<SingletonLock>) -> anyhow::Result<LeaderGate> {
    match (mode, leader) {
        (CoordinatorMode::Single, _) => {
            crate::leader::set_single_gauge();
            Ok(LeaderGate::always())
        }
        (CoordinatorMode::Active, Some(s)) => Ok(LeaderGate::contending(std::sync::Arc::new(s))),
        (CoordinatorMode::Active, None) => {
            anyhow::bail!("active mode needs the leader session opened before the instance lock is taken (InstanceSession::open_leader)")
        }
    }
}

/// One heartbeat, bounded; true when a live row was touched.
async fn beat(pool: &PgPool, id: Uuid) -> bool {
    match tokio::time::timeout(HEARTBEAT_BOUND, store::heartbeat(pool, id)).await {
        Ok(Ok(touched)) => touched,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "instance heartbeat failed");
            false
        }
        Err(_) => {
            tracing::warn!("instance heartbeat timed out");
            false
        }
    }
}

/// Heartbeats every `every`; a failure (or a false return) logs once per episode and never ends the loop. It deletes nothing (the
/// leader's `replica_prune` loop prunes old rows). Ends when `shutdown` (the replica's own stop signal, not the process one) fires.
async fn heartbeat_loop(
    h: crate::supervise::LoopHandle,
    pool: PgPool,
    id: Uuid,
    every: Duration,
    shutdown: Shutdown,
) {
    let mut failing = false;
    loop {
        if shutdown.is_triggered() {
            h.finish();
            return;
        }
        if beat(&pool, id).await {
            if failing {
                tracing::info!("instance heartbeat recovered");
                failing = false;
            }
            h.pass(crate::supervise::PassResult::Ok);
        } else {
            if !failing {
                tracing::warn!(%id, "instance heartbeat is not landing; peers may see this replica as dead");
                failing = true;
            }
            h.pass(crate::supervise::PassResult::Failed);
        }
        // `wait` resolving is a stop (the signal fired, or its trigger is gone): end rather than spin.
        tokio::select! {
            _ = shutdown.clone().wait() => {
                h.finish();
                return;
            }
            _ = tokio::time::sleep(every) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_listener_tls_in_active_mode_names_both_variables() {
        use crate::config::CoordinatorMode::Active;
        for (cert, key) in [
            (Some("/c"), None),
            (None, Some("/k")),
            (Some("/c"), Some("/k")),
        ] {
            let e = refuse_listener_tls(Active, |k| match k {
                "KUBECLAW_LISTENER_TLS_CERT_FILE" => cert.map(String::from),
                "KUBECLAW_LISTENER_TLS_KEY_FILE" => key.map(String::from),
                _ => None,
            })
            .unwrap_err();
            let text = format!("{e:#}");
            assert!(
                text.contains("KUBECLAW_LISTENER_TLS_CERT_FILE")
                    && text.contains("KUBECLAW_LISTENER_TLS_KEY_FILE"),
                "{text}"
            );
            assert_eq!(e.downcast_ref::<StartupRefused>().map(|r| r.code), Some(70));
        }
        assert!(refuse_listener_tls(Active, |_| None).is_ok());
        assert!(refuse_listener_tls(Active, |_| Some(String::new())).is_ok());
    }

    #[test]
    fn single_mode_with_listener_tls_is_not_refused() {
        assert!(
            refuse_listener_tls(crate::config::CoordinatorMode::Single, |_| Some(
                "/x".into()
            ))
            .is_ok()
        );
    }

    #[test]
    fn pod_identity_defaults_are_local_when_the_environment_is_empty() {
        assert_eq!(
            pod_identity(|_| None),
            ("local".to_string(), "127.0.0.1".to_string())
        );
        assert_eq!(
            pod_identity(|_| Some(String::new())),
            ("local".to_string(), "127.0.0.1".to_string())
        );
        let env = |k: &str| match k {
            "HOSTNAME" => Some("kc-0".to_string()),
            "KUBECLAW_POD_IP" => Some("10.1.2.3".to_string()),
            _ => None,
        };
        assert_eq!(
            pod_identity(env),
            ("kc-0".to_string(), "10.1.2.3".to_string())
        );
    }

    #[test]
    fn active_mode_refuses_an_unset_or_empty_pod_ip() {
        use crate::config::CoordinatorMode::{Active, Single};
        for lookup in [None, Some(String::new())] {
            let l = lookup.clone();
            let err = require_pod_ip(Active, move |_| l.clone()).unwrap_err();
            assert!(format!("{err:#}").contains("KUBECLAW_POD_IP"), "{err:#}");
            assert_eq!(err.downcast_ref::<StartupRefused>().unwrap().code, 70);
        }
        require_pod_ip(Active, |_| Some("10.1.2.3".to_string())).unwrap();
        require_pod_ip(Single, |_| None).unwrap();
        require_pod_ip(Single, |_| Some(String::new())).unwrap();
        assert_eq!(pod_identity(|_| None).1, "127.0.0.1");
    }
}
