//! Per-key wake-ups over one bus subscription (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D9; R7). Many waiters share one
//! [`Subscription`]: a single plain task reads it and wakes only the [`Handle`]s registered under the signal's key. The dispatcher
//! holds no authority and has no loop name: every waiter also keeps its own poll, so a dead dispatcher costs latency only.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::signal_bus::{Subscription, Topic, Wake};

type Entry = (u64, Arc<Notify>);

struct Registry<K> {
    next: u64,
    by_key: HashMap<K, Vec<Entry>>,
}

/// Waiters registered by key, woken by [`wake`](Self::wake) and [`wake_all`](Self::wake_all).
pub struct KeyedWaiters<K: Hash + Eq + Clone + Send + 'static> {
    inner: Mutex<Registry<K>>,
}

impl<K: Hash + Eq + Clone + Send + 'static> KeyedWaiters<K> {
    pub fn new() -> Arc<Self> {
        Arc::new(KeyedWaiters {
            inner: Mutex::new(Registry {
                next: 0,
                by_key: HashMap::new(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Registry<K>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a waiter under `key`. Register BEFORE the first read of the rows the key stands for: a wake between the two is kept
    /// as a permit, so the first [`Handle::wait`] returns at once.
    pub fn register(self: &Arc<Self>, key: K) -> Handle<K> {
        let notify = Arc::new(Notify::new());
        let mut inner = self.lock();
        let id = inner.next;
        inner.next += 1;
        inner
            .by_key
            .entry(key.clone())
            .or_default()
            .push((id, notify.clone()));
        drop(inner);
        Handle {
            owner: self.clone(),
            key,
            id,
            notify,
        }
    }

    /// Wakes every waiter registered under `key`.
    pub fn wake(&self, key: &K) {
        if let Some(entries) = self.lock().by_key.get(key) {
            entries.iter().for_each(|(_, n)| n.notify_one());
        }
    }

    /// Wakes every waiter (a resync: signals may have been missed).
    pub fn wake_all(&self) {
        let inner = self.lock();
        inner
            .by_key
            .values()
            .flatten()
            .for_each(|(_, n)| n.notify_one());
    }

    /// How many waiters are registered (tests).
    #[doc(hidden)]
    pub fn registered(&self) -> usize {
        self.lock().by_key.values().map(Vec::len).sum()
    }

    /// The one plain task reading `sub`: `Signal(p)` wakes `key_of(p)`, `Resync` wakes everyone, `Poll` does nothing. It ends with
    /// `shutdown`; the returned handle lets a test abort it.
    pub fn spawn_dispatch<T: Topic + 'static>(
        self: &Arc<Self>,
        mut sub: Subscription<T>,
        key_of: fn(&T::Payload) -> K,
        poll: Duration,
        shutdown: Shutdown,
    ) -> JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut stop = Box::pin(shutdown.wait());
            loop {
                tokio::select! {
                    _ = &mut stop => return,
                    wake = sub.wait(poll) => match wake {
                        Wake::Signal(p) => this.wake(&key_of(&p)),
                        Wake::Resync => this.wake_all(),
                        Wake::Poll => {}
                    },
                }
            }
        })
    }
}

/// One registered waiter. Dropping it deregisters.
pub struct Handle<K: Hash + Eq + Clone + Send + 'static> {
    owner: Arc<KeyedWaiters<K>>,
    key: K,
    id: u64,
    notify: Arc<Notify>,
}

impl<K: Hash + Eq + Clone + Send + 'static> Handle<K> {
    /// Returns on a wake for this key, or after `poll`, whichever is first. The caller re-reads its rows either way.
    pub async fn wait(&mut self, poll: Duration) {
        let _ = tokio::time::timeout(poll, self.notify.notified()).await;
    }
}

impl<K: Hash + Eq + Clone + Send + 'static> Drop for Handle<K> {
    fn drop(&mut self) {
        let mut inner = self.owner.lock();
        if let Some(entries) = inner.by_key.get_mut(&self.key) {
            entries.retain(|(id, _)| *id != self.id);
            if entries.is_empty() {
                inner.by_key.remove(&self.key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signal_bus::{QueueTopic, SignalBus};
    use kubeclaw_store::signal::Channel;

    const LONG: Duration = Duration::from_secs(3600);

    /// Runs `f` once; true when it completed without the paused clock having to advance to an hour.
    async fn woke(h: &mut Handle<String>) -> bool {
        let start = tokio::time::Instant::now();
        h.wait(LONG).await;
        start.elapsed() < Duration::from_secs(60)
    }

    fn dispatch(
        w: &Arc<KeyedWaiters<String>>,
        bus: &Arc<SignalBus>,
    ) -> (JoinHandle<()>, kubeclaw_broker::shutdown::Trigger) {
        let (trigger, shutdown) = Shutdown::channel();
        let h = w.spawn_dispatch(bus.subscribe::<QueueTopic>(), |p| p.clone(), LONG, shutdown);
        (h, trigger)
    }

    #[tokio::test(start_paused = true)]
    async fn a_signal_wakes_only_the_waiters_of_its_key() {
        let (w, bus) = (KeyedWaiters::<String>::new(), SignalBus::new());
        let (_d, _t) = dispatch(&w, &bus);
        let mut a = w.register("a".into());
        let mut b = w.register("b".into());
        bus.publish(Channel::Queue, "a");
        assert!(woke(&mut a).await);
        // `b` was not woken: only its poll ends the wait.
        assert!(!woke(&mut b).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_resync_wakes_every_waiter_once() {
        let (w, bus) = (KeyedWaiters::<String>::new(), SignalBus::new());
        let (_d, _t) = dispatch(&w, &bus);
        let mut a = w.register("a".into());
        let mut b = w.register("b".into());
        bus.bump_epoch();
        assert!(woke(&mut a).await);
        assert!(woke(&mut b).await);
        // once: a second wait has no permit left.
        assert!(!woke(&mut a).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_handle_deregisters_and_a_late_signal_wakes_nobody() {
        let w = KeyedWaiters::<String>::new();
        let a = w.register("a".into());
        assert_eq!(w.registered(), 1);
        drop(a);
        assert_eq!(w.registered(), 0);
        w.wake(&"a".to_string());
        // Nothing was registered for the wake to reach, so a handle registered after it is not woken by it.
        let mut late = w.register("a".into());
        assert!(!woke(&mut late).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_handle_returns_after_its_poll_with_no_signal() {
        let w = KeyedWaiters::<String>::new();
        let mut h = w.register("a".into());
        let start = tokio::time::Instant::now();
        h.wait(Duration::from_millis(500)).await;
        assert_eq!(start.elapsed(), Duration::from_millis(500));
    }
}
