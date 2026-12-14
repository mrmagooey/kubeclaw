//! Keeps this replica's view of its channel sessions in step with the table (HA R9). Per local session it checks that the session's own
//! row still exists (a replica that was frozen and pruned closes its own sessions: `presence_row_gone`), and per instance it recomputes
//! whether a local session is the current one and which sessions are alive, announcing every change on [`SessionWatch::subscribe_current`]. It NEVER closes a
//! session because a newer one exists (controller ruling): an older session stays attached and the table's highest alive `attach_seq`
//! decides where routing goes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::{channel_session, registry as store_registry};
use sqlx::PgPool;
use tokio::sync::broadcast;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::presence::SessionPresence;
use super::registry::{ConnectionRegistry, SessionId};
use crate::signal_bus::{RevokeTopic, SessionTopic, SignalBus};
use crate::supervise::PassResult;

/// Why a session is closed when its own row is gone.
pub const ROW_GONE: &str = "presence_row_gone";

/// How long [`SessionWatch::halt_for_test`] waits for the loop to leave before it panics.
const HALT_WAIT: Duration = Duration::from_secs(30);

/// What a pass saw of one instance: its local current session and the ids of its alive sessions.
type Seen = (Option<SessionId>, Vec<Uuid>);

pub struct SessionWatch {
    pool: PgPool,
    registry: Arc<ConnectionRegistry>,
    presence: Arc<SessionPresence>,
    bus: Arc<SignalBus>,
    poll: Duration,
    shutdown: Shutdown,
    /// The local current session each instance had at the last pass, and the sessions that were alive.
    last: Mutex<HashMap<String, Seen>>,
    changed: broadcast::Sender<String>,
    /// Test hook: ends the loop (see [`Self::halt_for_test`]).
    halt: CancellationToken,
    stopped: AtomicBool,
}

impl SessionWatch {
    pub fn new(
        pool: PgPool,
        registry: Arc<ConnectionRegistry>,
        presence: Arc<SessionPresence>,
        bus: Arc<SignalBus>,
        poll: Duration,
        shutdown: Shutdown,
    ) -> Arc<Self> {
        Arc::new(SessionWatch {
            pool,
            registry,
            presence,
            bus,
            poll,
            shutdown,
            last: Mutex::new(HashMap::new()),
            changed: broadcast::channel(256).0,
            halt: CancellationToken::new(),
            stopped: AtomicBool::new(false),
        })
    }

    /// The outbox drain hook (Task 4 subscribes): one message, the instance id, whenever whether-or-which local session is the
    /// instance's current one changed, or the set of its alive sessions did (a frame addressed to a session that ended is then sent on the
    /// current one, which may not have changed). It is a broadcast with NO replay: a subscriber must do a full scan of its instances when it
    /// starts and again on `Lagged`. A change that comes only from liveness (a peer replica going silent) has no notify behind it and
    /// arrives with the next poll.
    pub fn subscribe_current(&self) -> broadcast::Receiver<String> {
        self.changed.subscribe()
    }

    /// Stops this watch's loop and returns once it has left (an in-flight pass finished), so a test can then change the table
    /// without a background pass racing it and run passes itself. Never used in production.
    #[doc(hidden)]
    pub async fn halt_for_test(&self) {
        self.halt.cancel();
        let left = async {
            while !self.stopped.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(HALT_WAIT, left)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "halt_for_test: the session watch did not leave its loop within {HALT_WAIT:?} \
                 (a pass is stuck, or `spawn` was never called on this watch)"
                )
            });
    }

    /// One pass; returns how many local sessions were closed because their own row is gone.
    pub async fn pass(&self) -> usize {
        let mut closed = 0;
        self.remove_ghosts().await;
        for s in self.presence.locals() {
            match channel_session::exists(&self.pool, s.row).await {
                Ok(true) => {}
                Ok(false) => {
                    if self
                        .registry
                        .close_session(&s.instance_id, s.local, ROW_GONE)
                    {
                        closed += 1;
                    }
                    self.presence.forget(s.local);
                }
                Err(e) => tracing::warn!(error = ?e, "reading a channel session row failed"),
            }
        }
        self.recompute().await;
        self.revoke_pass().await;
        closed
    }

    /// Severs the local sessions whose credential changed on another replica (HA R9): one read of the stored hashes of every instance
    /// with a local session. A missing row ends them all (`instance_deleted`); a different stored hash ends those that proved another
    /// one (`credential_rotated`; the hash-keyed revoke leaves a session that already proved the new hash alone). Returns how many
    /// instances had a session revoked. A failed read changes nothing and is retried by the next wake or poll.
    ///
    /// The read and the revoke are not one atomic step: a session that attaches between them with the new credential is spared by the
    /// hash-keyed revoke, and one that attached with the old credential after the read is caught by the next pass or its own
    /// post-attach re-check.
    pub async fn revoke_pass(&self) -> usize {
        let instances: Vec<String> = self
            .presence
            .locals()
            .into_iter()
            .map(|s| s.instance_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        if instances.is_empty() {
            return 0;
        }
        let states = match store_registry::credential_states(&self.pool, &instances).await {
            Ok(states) => states,
            Err(e) => {
                tracing::warn!(error = ?e, "reading channel credentials for the revoke re-check failed");
                return 0;
            }
        };
        let mut revoked = 0;
        for id in &instances {
            let stored = states.iter().find(|(i, _, _)| i == id);
            let done = match stored {
                None => self.registry.revoke(id, None, "instance_deleted"),
                Some((_, Some(hash), _)) => {
                    self.registry
                        .revoke(id, Some(hash.as_str()), "credential_rotated")
                }
                Some((_, None, _)) => self.registry.revoke(id, None, "credential_rotated"),
            };
            if done {
                revoked += 1;
            }
        }
        revoked
    }

    /// Deletes this replica's rows that no local session stands for (an unregister whose delete failed), so no ghost stays current.
    async fn remove_ghosts(&self) {
        // The snapshot and the delete stay under the lock: a register that inserted its row but is not in the map yet is never a ghost.
        let _settled = self.presence.settled().await;
        let live = self.presence.live_rows();
        match channel_session::delete_own_except(&self.pool, self.presence.me(), &live).await {
            Ok(gone) if !gone.is_empty() => {
                tracing::warn!(
                    rows = gone.len(),
                    "removed channel session rows that no local session holds"
                )
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = ?e, "removing orphaned channel session rows failed"),
        }
    }

    async fn recompute(&self) {
        let mut instances: HashSet<String> = self
            .presence
            .locals()
            .into_iter()
            .map(|s| s.instance_id)
            .collect();
        instances.extend(self.last.lock().unwrap().keys().cloned());
        for instance_id in instances {
            let read = async {
                let now = self
                    .presence
                    .try_current_local(&self.registry, &instance_id)
                    .await?;
                let alive = channel_session::alive_ids(&self.pool, &instance_id).await?;
                anyhow::Ok((now, alive))
            };
            match read.await {
                Ok((now, alive)) => self.note(&instance_id, now, alive),
                Err(e) => {
                    tracing::warn!(error = ?e, instance_id, "recomputing the current session failed")
                }
            }
        }
    }

    fn note(&self, instance_id: &str, now: Option<SessionId>, alive: Vec<Uuid>) {
        let mut last = self.last.lock().unwrap();
        let state = (now, alive);
        let before = last.insert(instance_id.to_string(), state.clone());
        if now.is_none() && self.registry.session_ids(instance_id).is_empty() {
            last.remove(instance_id);
        }
        if before != Some(state) {
            // No receiver is not an error.
            let _ = self.changed.send(instance_id.to_string());
        }
    }

    /// Starts the supervised `channel_session_watch` loop: a pass on every `kc_session` or `kc_revoke` signal, resync and poll, until shutdown.
    pub fn spawn(self: &Arc<Self>) {
        let this = self.clone();
        let mut sub = self.bus.subscribe::<SessionTopic>();
        let mut revoke_sub = self.bus.subscribe::<RevokeTopic>();
        crate::supervise::spawn_loop("channel_session_watch", move |handle| async move {
            // Process shutdown and the test halt end the loop the same way.
            let (shutdown, halt) = (this.shutdown.clone(), this.halt.clone());
            let mut stop = Box::pin(async move {
                tokio::select! {
                    _ = shutdown.wait() => {}
                    _ = halt.cancelled() => {}
                }
            });
            loop {
                this.pass().await;
                handle.pass(PassResult::Ok);
                tokio::select! {
                    _ = &mut stop => {
                        this.stopped.store(true, Ordering::SeqCst);
                        handle.finish();
                        return;
                    }
                    _ = sub.wait(this.poll) => {}
                    _ = revoke_sub.wait(this.poll) => {}
                }
            }
        });
    }
}
