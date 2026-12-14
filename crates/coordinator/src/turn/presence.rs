//! The typing indicator of a running turn (S4, D27/D29). A guard owns the 5 s refresher: every exit path stops it and sends
//! `typing = false` exactly once -- `finish` (awaited, so it precedes the `OutboundEnd`) on the normal path, `Drop` (a spawned,
//! best-effort send) when the owning future is dropped, panics or is aborted.
use std::sync::Arc;
use std::time::Duration;

use super::OutboundSink;

pub const PRESENCE_REFRESH: Duration = Duration::from_secs(5);

pub struct PresenceGuard {
    sink: Arc<dyn OutboundSink>,
    turn_id: String,
    refresher: Option<tokio::task::JoinHandle<()>>,
    finished: bool,
}

impl PresenceGuard {
    /// `None` when the adapter did not declare presence (nothing is sent, no Start is forced). Otherwise: makes sure the
    /// turn's Start precedes the first frame (idempotent: the registry dedupes `(turn, start)`), sends `typing = true`, and
    /// starts the refresher.
    pub async fn start_if_enabled(
        sink: &Arc<dyn OutboundSink>,
        turn_id: &str,
        conversation_ref: &str,
    ) -> Option<PresenceGuard> {
        if !sink.presence_enabled_for(turn_id).await {
            return None;
        }
        let _ = sink.send_start(turn_id, conversation_ref).await;
        let _ = sink.send_presence(turn_id, true).await;
        let (s, t) = (sink.clone(), turn_id.to_string());
        let refresher = tokio::spawn(async move {
            let mut tick = tokio::time::interval_at(
                tokio::time::Instant::now() + PRESENCE_REFRESH,
                PRESENCE_REFRESH,
            );
            // a stalled runtime must not fire a burst of catch-up typing frames
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                let _ = s.send_presence(&t, true).await;
            }
        });
        Some(PresenceGuard {
            sink: sink.clone(),
            turn_id: turn_id.to_string(),
            refresher: Some(refresher),
            finished: false,
        })
    }

    /// Stops the refresher and sends nothing: a fenced turn (another process owns it) must not speak for it, not even `typing = false`.
    pub fn abandon(mut self) {
        if let Some(h) = self.refresher.take() {
            h.abort();
        }
        self.finished = true;
    }

    /// Stops the refresher and sends the one `typing = false`, awaited.
    pub async fn finish(mut self) {
        if let Some(h) = self.refresher.take() {
            h.abort();
            let _ = h.await;
        }
        // `finished` flips only after the false was sent: a future dropped while awaiting the send leaves it false, so
        // `Drop` still sends the false (never zero; the send is a non-suspending live route, so never a duplicate in practice).
        let _ = self.sink.send_presence(&self.turn_id, false).await;
        self.finished = true;
    }
}

impl Drop for PresenceGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if let Some(h) = self.refresher.take() {
            h.abort();
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let (sink, id) = (self.sink.clone(), std::mem::take(&mut self.turn_id));
            rt.spawn(async move {
                let _ = sink.send_presence(&id, false).await;
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Rec {
        calls: Mutex<Vec<(String, bool)>>,
        starts: Mutex<u32>,
        enabled: bool,
    }
    #[async_trait::async_trait]
    impl OutboundSink for Rec {
        fn bind_turn(&self, _: &str, _: &str) {}
        async fn send_start(&self, _: &str, _: &str) -> anyhow::Result<()> {
            *self.starts.lock().unwrap() += 1;
            Ok(())
        }
        async fn send_chunk(&self, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        async fn send_end(
            &self,
            _: &str,
            _: &str,
            _: Option<String>,
            _: crate::turn::OutboundRich,
        ) -> anyhow::Result<crate::channel::registry::RouteOutcome> {
            Ok(crate::channel::registry::RouteOutcome::Delivered)
        }
        fn presence_enabled(&self, _: &str) -> bool {
            self.enabled
        }
        async fn send_presence(&self, t: &str, typing: bool) -> anyhow::Result<()> {
            self.calls.lock().unwrap().push((t.to_string(), typing));
            Ok(())
        }
    }
    fn rec(enabled: bool) -> (Arc<Rec>, Arc<dyn OutboundSink>) {
        let r = Arc::new(Rec {
            enabled,
            ..Default::default()
        });
        (r.clone(), r)
    }
    fn calls(r: &Rec) -> Vec<bool> {
        r.calls.lock().unwrap().iter().map(|c| c.1).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn true_at_start_refreshed_every_five_seconds_then_one_false_and_no_leak() {
        let (r, sink) = rec(true);
        let g = PresenceGuard::start_if_enabled(&sink, "t1", "conv")
            .await
            .expect("enabled");
        assert_eq!(calls(&r), vec![true]);
        tokio::time::sleep(Duration::from_millis(5_100)).await;
        assert_eq!(calls(&r), vec![true, true], "refresh at 5 s");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(calls(&r), vec![true, true, true], "refresh at 10 s");
        g.finish().await;
        assert_eq!(
            calls(&r),
            vec![true, true, true, false],
            "exactly one false"
        );
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(
            calls(&r).len(),
            4,
            "the refresher is stopped: nothing after the false"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_guard_dropped_without_finish_sends_one_false_and_stops_refreshing() {
        // panic / abort / early return all end in a plain drop
        let (r, sink) = rec(true);
        let g = PresenceGuard::start_if_enabled(&sink, "t1", "conv")
            .await
            .unwrap();
        drop(g);
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(calls(&r), vec![true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_panicking_task_that_owns_the_guard_still_clears_the_indicator() {
        let (r, sink) = rec(true);
        let g = PresenceGuard::start_if_enabled(&sink, "t1", "conv")
            .await
            .unwrap();
        let h = tokio::spawn(async move {
            let _g = g;
            panic!("boom")
        });
        assert!(h.await.is_err());
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(calls(&r), vec![true, false]);
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_sent_and_no_start_is_forced_when_the_adapter_did_not_declare_presence() {
        let (r, sink) = rec(false);
        assert!(PresenceGuard::start_if_enabled(&sink, "t1", "conv")
            .await
            .is_none());
        assert!(calls(&r).is_empty());
        assert_eq!(*r.starts.lock().unwrap(), 0);
    }
}
