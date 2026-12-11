//! The coordinator's turn lease clock (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D2 and HA-D11 rule 0b).
//!
//! The `turn_lease` loop confirms a renewal of this process's turn rows by the instant it took BEFORE the statement. A turn whose
//! confirmation is older than `SELF_STOP_AFTER` (`LEASE - RENEW_EVERY`) stops itself locally as `Fenced`, before its row's 60 s lease can
//! lapse and let a peer recover it. The same clock gates owner admission (`LiveTurns::admit`): a thawed process whose renewals stopped is
//! refused before its lease tick has run. Same shape as the agent-run self-stop (`task/background.rs`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::durable::RENEW_EVERY;

/// The client timeout of one renewal statement; a timeout counts as unconfirmed. Short enough that a retry which starts at the 35 s
/// mark can still finish before the 40 s self-stop (`SELF_STOP_AFTER`): 35 s + 5 s.
pub const RENEW_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a turn that stopped itself (`LeaseLost`) keeps asking the database whether its row is still its own, before it leaves the
/// row to the orphan sweep (`LiveTurns::note_locally_fenced`).
pub const RECHECK_BOUND: Duration = Duration::from_secs(30);
/// The client timeout of one such row check, and the pause between two.
pub const RECHECK_TIMEOUT: Duration = Duration::from_secs(5);
pub const RECHECK_PAUSE: Duration = Duration::from_secs(1);
/// The next renewal after a failed or timed-out one runs this soon, not after the full [`RENEW_EVERY`] (the self-stop allows 40 s, so a
/// single lost renewal must leave room for a retry).
pub const RETRY_AFTER: Duration = Duration::from_secs(5);
/// A turn whose last confirmed renewal is older than this stops itself (`LEASE - RENEW_EVERY`).
pub const SELF_STOP_AFTER: Duration = Duration::from_secs(40);

/// The instant of the last confirmed renewal and how long it stays good.
pub struct LeaseClock {
    allowed: Duration,
    /// [`RECHECK_BOUND`]; tests shorten it.
    recheck_bound: Duration,
    confirmed: watch::Sender<Instant>,
    self_stop_disabled: AtomicBool,
}

impl Default for LeaseClock {
    fn default() -> Self {
        Self::new(SELF_STOP_AFTER)
    }
}

impl LeaseClock {
    /// A clock confirmed now, good for `allowed`.
    pub fn new(allowed: Duration) -> Self {
        Self {
            allowed,
            recheck_bound: RECHECK_BOUND,
            confirmed: watch::channel(Instant::now()).0,
            self_stop_disabled: AtomicBool::new(false),
        }
    }

    /// Records a renewal that STARTED at `started` and succeeded. Monotonic: an older instant changes nothing.
    pub fn confirm(&self, started: Instant) {
        self.confirmed.send_if_modified(|c| {
            let newer = started > *c;
            if newer {
                *c = started;
            }
            newer
        });
    }

    pub fn last_confirmed(&self) -> Instant {
        *self.confirmed.borrow()
    }

    /// Whether the last confirmation is still within the allowed time.
    pub fn is_fresh(&self) -> bool {
        Instant::now() < self.last_confirmed() + self.allowed
    }

    pub fn allowed(&self) -> Duration {
        self.allowed
    }

    /// How long a self-stopped turn keeps checking its row (tests shorten it).
    pub fn with_recheck_bound(mut self, bound: Duration) -> Self {
        self.recheck_bound = bound;
        self
    }

    pub fn recheck_bound(&self) -> Duration {
        self.recheck_bound
    }

    pub fn subscribe(&self) -> watch::Receiver<Instant> {
        self.confirmed.subscribe()
    }

    /// Tests only: keeps the self-stop timer from firing (a frozen-process stand-in). The fence flag still stops a turn.
    #[doc(hidden)]
    pub fn disable_self_stop(&self, disabled: bool) {
        self.self_stop_disabled.store(disabled, Ordering::SeqCst);
    }

    pub(crate) fn self_stop_disabled(&self) -> bool {
        self.self_stop_disabled.load(Ordering::SeqCst)
    }
}

/// How often the lease loop renews and how long one renewal may take.
#[derive(Debug, Clone, Copy)]
pub struct LeaseTiming {
    pub every: Duration,
    pub timeout: Duration,
}

impl LeaseTiming {
    /// How soon after a failed or timed-out renewal the next one runs: [`RETRY_AFTER`], never later than the regular interval.
    pub fn retry(&self) -> Duration {
        RETRY_AFTER.min(self.every)
    }
}

impl Default for LeaseTiming {
    fn default() -> Self {
        Self {
            every: RENEW_EVERY,
            timeout: RENEW_TIMEOUT,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn confirm_only_moves_forward() {
        let clock = LeaseClock::default();
        let t0 = clock.last_confirmed();
        let later = t0 + Duration::from_secs(5);
        clock.confirm(later);
        assert_eq!(clock.last_confirmed(), later);
        clock.confirm(t0 + Duration::from_secs(2));
        assert_eq!(
            clock.last_confirmed(),
            later,
            "an older confirmation changes nothing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_clock_is_fresh_until_allowed_after_the_last_confirmation() {
        let clock = LeaseClock::new(Duration::from_secs(40));
        assert!(clock.is_fresh());
        tokio::time::advance(Duration::from_secs(39)).await;
        assert!(clock.is_fresh());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(
            !clock.is_fresh(),
            "exactly allowed after the confirmation is stale"
        );
        clock.confirm(Instant::now());
        assert!(clock.is_fresh());
    }
}
