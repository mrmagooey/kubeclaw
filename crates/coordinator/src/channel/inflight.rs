//! Per-session tracker of spawned inbound handlers (#171). Each handler holds an `Admitted`
//! token that is released (once) when the handler has sent its `OutboundStart` or its refusal
//! `OutboundEnd`; on a clean half-close the session waits for every token before detaching, so a
//! frame the adapter sent just before closing its side still gets its reply on the open stream.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

/// How many handlers of one session have not yet been admitted (answered).
#[derive(Clone)]
pub struct Inflight {
    pending: Arc<watch::Sender<usize>>,
}

impl Default for Inflight {
    fn default() -> Self {
        Inflight {
            pending: Arc::new(watch::channel(0usize).0),
        }
    }
}

impl Inflight {
    /// Registers one handler. Synchronous, so it is counted before the read loop moves on.
    pub fn register(&self) -> Admitted {
        self.pending.send_modify(|n| *n += 1);
        Admitted {
            pending: Some(self.pending.clone()),
        }
    }

    /// Waits until every registered handler is admitted; `true` when none is left, `false` on timeout.
    pub async fn wait_admitted(&self, timeout: Duration) -> bool {
        let mut rx = self.pending.subscribe();
        let done = tokio::time::timeout(timeout, rx.wait_for(|n| *n == 0)).await;
        matches!(done, Ok(Ok(_)))
    }
}

/// One handler's claim on the tracker. Released by `fire`, or by drop (a handler that ends
/// without a Start, or panics, must not hold the session open).
pub struct Admitted {
    pending: Option<Arc<watch::Sender<usize>>>,
}

impl Admitted {
    pub fn fire(&mut self) {
        if let Some(pending) = self.pending.take() {
            pending.send_modify(|n| *n = n.saturating_sub(1));
        }
    }
}

impl Drop for Admitted {
    fn drop(&mut self) {
        self.fire();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waits_for_every_handler_and_counts_each_once() {
        let t = Inflight::default();
        assert!(
            t.wait_admitted(Duration::from_millis(10)).await,
            "idle: nothing to wait for"
        );
        let mut a = t.register();
        let b = t.register();
        assert!(
            !t.wait_admitted(Duration::from_millis(20)).await,
            "two outstanding"
        );
        a.fire();
        a.fire(); // a second fire must not release b's claim
        assert!(
            !t.wait_admitted(Duration::from_millis(20)).await,
            "b is still outstanding"
        );
        let waiter = tokio::spawn({
            let t = t.clone();
            async move { t.wait_admitted(Duration::from_secs(5)).await }
        });
        tokio::task::yield_now().await;
        drop(b);
        assert!(
            waiter.await.unwrap(),
            "dropping the last token releases the waiter"
        );
    }

    #[tokio::test]
    async fn a_dropped_token_releases_like_a_fire() {
        let t = Inflight::default();
        let a = t.register();
        drop(a);
        assert!(t.wait_admitted(Duration::from_millis(10)).await);
    }
}
