//! The hourly prune of presence and replica rows (HA-D15, R9), leader-gated like `admin_prune`: dead replicas' `channel_session` rows
//! first, then old `coordinator_instance` rows (which keep any row a `channel_session` still references). Single mode runs it through
//! `LeaderGate::always`. It moved here from the heartbeat loop, which no longer deletes anything.

use crate::leader::LeaderGate;
use crate::supervise::{LoopHandle, PassResult};
use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_store::{channel_session, coordinator_instance};
use sqlx::PgPool;
use std::time::Duration;

/// Time between passes.
pub const PRUNE_EVERY: Duration = Duration::from_secs(3600);

/// Delay of the first pass after the loop starts.
pub const FIRST_PASS: Duration = Duration::from_secs(300);

/// Grace after a replica is dead before its session rows go (dead = 15 s of silence, so 75 s in all).
pub const SESSION_GRACE_SECS: i64 = 60;

/// Replica rows stopped or silent for longer than this are pruned (7 days).
pub const INSTANCE_PRUNE_AFTER_HOURS: i64 = 168;

/// How many rows one pass deleted from each table.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneCounts {
    pub sessions: u64,
    pub instances: u64,
}

/// Session rows first, so a replica row they referenced can go in the same pass or the next; the first error ends the pass.
pub async fn prune_once(pool: &PgPool) -> anyhow::Result<PruneCounts> {
    let sessions = channel_session::prune_dead(pool, SESSION_GRACE_SECS).await?;
    let instances = coordinator_instance::prune_old(pool, INSTANCE_PRUNE_AFTER_HOURS).await?;
    Ok(PruneCounts {
        sessions,
        instances,
    })
}

/// One gated pass of `handle`: a follower records `ok` and deletes nothing.
pub async fn pass(pool: &PgPool, gate: &LeaderGate, handle: &LoopHandle) {
    gate.pass(handle, || async {
        match prune_once(pool).await {
            Ok(c) => {
                if c != PruneCounts::default() {
                    tracing::info!(
                        sessions = c.sessions,
                        instances = c.instances,
                        "pruned channel sessions and coordinator instance rows"
                    );
                }
                PassResult::Ok
            }
            Err(e) => {
                tracing::warn!(error = ?e, "replica prune failed; retried next hour");
                PassResult::Failed
            }
        }
    })
    .await;
}

/// Starts the supervised `replica_prune` loop: the first pass after [`FIRST_PASS`], then every [`PRUNE_EVERY`], until `shutdown`.
pub fn spawn(pool: PgPool, gate: LeaderGate, shutdown: Shutdown) {
    crate::supervise::spawn_loop("replica_prune", move |handle| async move {
        let mut stop = Box::pin(shutdown.wait());
        let mut wait = FIRST_PASS;
        loop {
            tokio::select! {
                _ = &mut stop => {
                    handle.finish();
                    return;
                }
                _ = tokio::time::sleep(wait) => {}
            }
            pass(&pool, &gate, &handle).await;
            wait = PRUNE_EVERY;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schedule_is_five_minutes_then_hourly() {
        assert_eq!(FIRST_PASS, Duration::from_secs(300));
        assert_eq!(PRUNE_EVERY, Duration::from_secs(3600));
    }
}
