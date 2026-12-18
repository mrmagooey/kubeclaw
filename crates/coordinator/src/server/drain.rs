//! The drain of an active replica after a stop signal (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D22).
//!
//! Order matters (plan decision 7): the local draining flag first, the row second, and `admitted_by` cleared twice more once every
//! admission that started before the flag has finished. A replica that is draining is alive (its row and lock keep beating) but takes
//! no new work: its sessions close, its queued rows go to peers, and it waits for its running turns up to the window.
//!
//! Every database step and the wait for admissions are bounded ([`crate::replica::HEARTBEAT_BOUND`] each, and all of them by the window
//! plus [`POST_WINDOW_CAP`]), so a slow or hung database cannot push the drain into the pod's SIGKILL. An admission still in flight at its
//! bound is caught by the last clear when it commits before then.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use super::wiring::Wiring;

/// How often the wait for running turns looks again (and closes the sessions of instances whose last turn ended).
const POLL: Duration = Duration::from_millis(100);

/// The most the drain may run past its window (HA R11 fix wave I3): the clears and session closes after the window, and any database
/// step that straddles it. The pod's grace is the window plus 45 s, of which the fixed stop tail takes 28 s.
pub const POST_WINDOW_CAP: Duration = Duration::from_secs(10);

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

/// How long the next database step may take: [`crate::replica::HEARTBEAT_BOUND`], or less when the hard deadline is nearer.
fn step_bound(hard: Instant) -> Duration {
    crate::replica::HEARTBEAT_BOUND.min(hard.saturating_duration_since(Instant::now()))
}

/// Clears `admitted_by` of this replica's queued rows, bounded by [`step_bound`]; an error or a timeout is logged and counts as zero.
async fn clear(t: &Targets<'_>, hard: Instant) -> u64 {
    let Some(me) = t.me else { return 0 };
    let cleared = kubeclaw_store::turn_slot::clear_admitted_by(t.pool, me);
    match tokio::time::timeout(step_bound(hard), cleared).await {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "clearing admitted_by during the drain failed");
            0
        }
        Err(_) => {
            tracing::warn!("clearing admitted_by during the drain timed out");
            0
        }
    }
}

/// Writes the draining row (and clears `admitted_by` with it), bounded by [`step_bound`]. `None` when it failed (logged).
async fn begin_drain_row(
    t: &Targets<'_>,
    replica: &crate::replica::Replica,
    hard: Instant,
) -> Option<u64> {
    let written = match tokio::time::timeout(step_bound(hard), replica.begin_drain(t.pool)).await {
        Ok(r) => r,
        Err(_) => Err(anyhow::anyhow!("beginning the drain timed out")),
    };
    match written {
        Ok(n) => Some(n),
        Err(e) => {
            tracing::warn!(error = %format!("{e:#}"), "writing the draining row failed; the drain continues");
            None
        }
    }
}

/// Closes the sessions of every instance not in `busy`, their row deletes bounded by [`step_bound`].
async fn close_except(t: &Targets<'_>, busy: &HashSet<String>, hard: Instant) -> usize {
    let rows_by = tokio::time::Instant::now() + step_bound(hard);
    t.registry
        .close_sessions_except_by(busy, CLOSE_REASON, rows_by)
        .await
}

/// Drains `wiring` for at most `window` (decision 7). Returns when no turn runs here or at the window, whichever is first, and never
/// later than [`POST_WINDOW_CAP`] after the window.
pub async fn run(wiring: &Wiring, window: Duration) -> DrainReport {
    run_with(&Targets::of(wiring), window).await
}

/// [`run`] over explicit [`Targets`].
pub async fn run_with(t: &Targets<'_>, window: Duration) -> DrainReport {
    let started = Instant::now();
    let deadline = started + window;
    // Every database step below is bounded by `step_bound(hard)`, so the drain returns by `hard` however slow the database is.
    let hard = deadline + POST_WINDOW_CAP;
    let control = t.control;
    control.begin_drain();
    if let Some(active) = t.outbound {
        active.set_draining();
    }
    t.readiness.mark_draining();
    let mut cleared = 0;
    let mut row_written = true;
    match t.replica {
        Some(replica) => match begin_drain_row(t, replica, hard).await {
            Some(n) => cleared += n,
            None => row_written = false,
        },
        None => cleared += clear(t, hard).await,
    }
    if tokio::time::timeout(step_bound(hard), control.admissions_settled())
        .await
        .is_err()
    {
        tracing::warn!("an admission is still in flight; the drain goes on without it (the last clear catches its row)");
    }
    // A failed row write is tried once more (HA R11 fix wave M2): until it lands, peers count this replica as ready (HA-D6).
    if let (false, Some(replica)) = (row_written, t.replica) {
        if let Some(n) = begin_drain_row(t, replica, hard).await {
            cleared += n;
            row_written = true;
        }
    }
    cleared += clear(t, hard).await;
    let mut closed = close_except(t, &control.running_instances(), hard).await;
    while control.counts().running > 0 && Instant::now() < deadline {
        tokio::time::sleep(POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
        closed += close_except(t, &control.running_instances(), hard).await;
    }
    // Anything admitted after the second clear but before the end of the wait, and the sessions of the last turns.
    cleared += clear(t, hard).await;
    closed += close_except(t, &HashSet::new(), hard).await;
    let report = DrainReport {
        cleared,
        closed_sessions: closed,
        running_left: control.counts().running,
        waited: started.elapsed(),
    };
    tracing::info!(?report, row_written, "drain finished");
    report
}
