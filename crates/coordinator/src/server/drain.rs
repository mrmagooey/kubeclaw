//! The drain of an active replica after a stop signal (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D22).
//!
//! Order matters (plan decision 7): the local draining flag first, the row second, and `admitted_by` cleared twice more once every
//! admission that started before the flag has finished. A replica that is draining is alive (its row and lock keep beating) but takes
//! no new work: its sessions close, its queued rows go to peers, and it waits for its running turns up to the window.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::wiring::Wiring;

/// How often the wait for running turns looks again (and closes the sessions of instances whose last turn ended).
const POLL: Duration = Duration::from_millis(100);

/// The reason a session is closed by the drain.
pub const CLOSE_REASON: &str = "draining";

/// What [`run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrainReport {
    /// Queued rows whose `admitted_by` was cleared (all three clears).
    pub cleared: u64,
    pub closed_sessions: usize,
    /// Turns still running when the drain returned (non-zero only at the window).
    pub running_left: usize,
    pub waited: Duration,
}

/// The parts of a replica the drain acts on. [`run`] builds it from a [`Wiring`]; tests build it from smaller worlds.
pub struct Targets<'a> {
    pub pool: &'a sqlx::PgPool,
    pub control: &'a crate::turn::control::TurnControl,
    pub registry: &'a crate::channel::registry::ConnectionRegistry,
    pub outbound: Option<&'a crate::channel::outbound_route::ActiveOutbound>,
    pub readiness: &'a crate::readiness::Readiness,
    /// `Some` writes the draining row; `None` only clears `admitted_by` of `me`.
    pub replica: Option<&'a crate::replica::Replica>,
    pub me: Option<uuid::Uuid>,
}

impl<'a> Targets<'a> {
    pub fn of(wiring: &'a Wiring) -> Self {
        Targets {
            pool: &wiring.pool,
            control: &wiring.turn_control,
            registry: &wiring.registry,
            outbound: wiring.sink.active().map(|a| a.as_ref()),
            readiness: &wiring.readiness,
            replica: wiring.replica.as_ref(),
            me: wiring.replica.as_ref().map(|r| r.id()),
        }
    }
}

/// Clears `admitted_by` of this replica's queued rows; an error is logged and counts as zero.
async fn clear(t: &Targets<'_>) -> u64 {
    let Some(me) = t.me else { return 0 };
    match kubeclaw_store::turn_slot::clear_admitted_by(t.pool, me).await {
        Ok(n) => n,
        Err(e) => {
            tracing::warn!(error = %e, "clearing admitted_by during the drain failed");
            0
        }
    }
}

/// Drains `wiring` for at most `window` (decision 7). Returns when no turn runs here or at the window, whichever is first.
pub async fn run(wiring: &Wiring, window: Duration) -> DrainReport {
    run_with(&Targets::of(wiring), window).await
}

/// [`run`] over explicit [`Targets`].
pub async fn run_with(t: &Targets<'_>, window: Duration) -> DrainReport {
    let started = Instant::now();
    let control = t.control;
    control.begin_drain();
    if let Some(active) = t.outbound {
        active.set_draining();
    }
    t.readiness.mark_draining();
    let mut cleared = 0;
    match t.replica {
        Some(replica) => match replica.begin_drain(t.pool).await {
            Ok(n) => cleared += n,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "writing the draining row failed; the drain continues")
            }
        },
        None => cleared += clear(t).await,
    }
    control.admissions_settled().await;
    cleared += clear(t).await;
    let mut closed = t
        .registry
        .close_sessions_except(&control.running_instances(), CLOSE_REASON)
        .await;
    let deadline = started + window;
    while control.counts().running > 0 && Instant::now() < deadline {
        tokio::time::sleep(POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
        closed += t
            .registry
            .close_sessions_except(&control.running_instances(), CLOSE_REASON)
            .await;
    }
    // Anything admitted after the second clear but before the end of the wait, and the sessions of the last turns.
    cleared += clear(t).await;
    closed += t
        .registry
        .close_sessions_except(&HashSet::new(), CLOSE_REASON)
        .await;
    let report = DrainReport {
        cleared,
        closed_sessions: closed,
        running_left: control.counts().running,
        waited: started.elapsed(),
    };
    tracing::info!(?report, "drain finished");
    report
}
