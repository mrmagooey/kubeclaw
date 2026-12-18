//! The coordinator side of the signal bus (docs/specs/2026-12-11-v2-coordinator-ha.md HA-D8, HA-D21; R6). One dedicated LISTEN
//! connection per process (`kubeclaw_store::signal::Listener`, outside the pool) feeds a dispatcher that fans each notification out
//! to the typed [`Subscription`]s of its channel.
//!
//! The bus holds no authority and promises nothing: a signal carries an identifier only, a consumer always re-reads its rows, and
//! every [`Subscription::wait`] has its poll armed whatever the LISTEN state is. "No error" from the connection is never taken as
//! liveness (a frozen postmaster or a blackholed link leaves `recv` silent), so a dead, silent or absent listener degrades every
//! consumer to its poll and nothing else. A (re)connect wakes every subscriber once ([`Wake::Resync`]) because notifies sent while
//! the connection was down are lost. The loop never ends the process.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_broker::shutdown::Shutdown;
use kubeclaw_metrics::{Counter, Gauge};
use kubeclaw_store::signal::{Channel, Event, Listener};
use sqlx::PgPool;
use tokio::sync::{broadcast, watch, Notify};
use uuid::Uuid;

use crate::supervise::{FailureEpisode, PassResult, Transition};

/// Per-channel broadcast buffer; a subscriber that falls this far behind is told to resync.
const BUFFER: usize = 256;
/// Reconnect backoff: first retry after `BACKOFF_MIN`, doubling to `BACKOFF_MAX`.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(5);

static RECONNECTS: Counter = Counter::new(
    "kubeclaw_signal_bus_reconnects_total",
    "Times the signal bus LISTEN connection was re-established after the first successful connect.",
);
/// How often the LISTEN connection is probed (HA R11): a `kc_ping` is sent and must come back on the same connection.
pub const PROBE_EVERY: Duration = Duration::from_secs(30);
/// How long a probe waits for its own ping before it counts a miss and rebuilds the connection.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(10);

static PROBE_FAILURES: Counter = Counter::new(
    "kubeclaw_signal_bus_probe_failures_total",
    "LISTEN probes whose own ping was sent but did not come back in time; each rebuilt the LISTEN connection, so each also increments kubeclaw_signal_bus_reconnects_total.",
);
static PROBE_SEND_FAILURES: Counter = Counter::new(
    "kubeclaw_signal_bus_probe_send_failures_total",
    "LISTEN probes skipped because the ping could not be sent (no pool connection in time, or a send error); the LISTEN connection is left alone.",
);
static PROBE_ROUNDTRIP: Gauge = Gauge::new(
    "kubeclaw_signal_bus_probe_roundtrip_seconds",
    "Seconds the last successful LISTEN probe took from NOTIFY to delivery on the LISTEN connection.",
);
static CONNECTED: Gauge = Gauge::new(
    "kubeclaw_signal_bus_connected",
    "1 while the signal bus LISTEN connection is up, 0 otherwise.",
);

/// Appends the bus series (HELP and TYPE always), for `metrics::render_all`.
pub fn render(out: &mut String) {
    RECONNECTS.render(out);
    CONNECTED.render(out);
    PROBE_FAILURES.render(out);
    PROBE_SEND_FAILURES.render(out);
    PROBE_ROUNDTRIP.render(out);
}

/// A typed channel: its Postgres channel, its payload type and how a raw payload is read. A payload that does not parse is dropped.
pub trait Topic {
    const CHANNEL: Channel;
    type Payload: Send + 'static;
    fn parse(raw: &str) -> Option<Self::Payload>;
    /// The raw payload a sender puts on the channel: the inverse of [`parse`](Self::parse), at most
    /// [`MAX_PAYLOAD`](kubeclaw_store::signal::MAX_PAYLOAD) bytes for every payload a topic parses.
    fn encode(p: &Self::Payload) -> String;
}

fn identifier(raw: &str) -> Option<String> {
    (!raw.is_empty() && raw.len() <= kubeclaw_store::signal::MAX_PAYLOAD).then(|| raw.to_string())
}

macro_rules! topic {
    ($doc:literal, $name:ident, $chan:ident, $payload:ty, $parse:expr, $encode:expr) => {
        #[doc = $doc]
        pub struct $name;
        impl Topic for $name {
            const CHANNEL: Channel = Channel::$chan;
            type Payload = $payload;
            fn parse(raw: &str) -> Option<$payload> {
                let f: fn(&str) -> Option<$payload> = $parse;
                f(raw)
            }
            fn encode(p: &$payload) -> String {
                let f: fn(&$payload) -> String = $encode;
                f(p)
            }
        }
    };
}

topic!(
    "`kc_cancel`: the turn id.",
    CancelTopic,
    Cancel,
    Uuid,
    |r| Uuid::parse_str(r).ok(),
    |p| p.to_string()
);
topic!(
    "`kc_queue`: the conversation key hash.",
    QueueTopic,
    Queue,
    String,
    identifier,
    |p| p.clone()
);
topic!(
    "`kc_approval`: the approval id.",
    ApprovalTopic,
    Approval,
    Uuid,
    |r| Uuid::parse_str(r).ok(),
    |p| p.to_string()
);
topic!(
    "`kc_outbox`: the channel instance id.",
    OutboxTopic,
    Outbox,
    String,
    identifier,
    |p| p.clone()
);
topic!(
    "`kc_revoke`: the channel instance id.",
    RevokeTopic,
    Revoke,
    String,
    identifier,
    |p| p.clone()
);
topic!(
    "`kc_registry`: the new registry generation.",
    RegistryTopic,
    Registry,
    i64,
    |r| r.parse().ok(),
    |p| p.to_string()
);
topic!(
    "`kc_mcp_cancel`: the lowercase hex SHA-256 of the cancelled call's key.",
    McpCancelTopic,
    McpCancel,
    String,
    |r| {
        (r.len() == 64
            && r.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| r.to_string())
    },
    |p| p.clone()
);
topic!(
    "`kc_session`: the session id.",
    SessionTopic,
    Session,
    String,
    identifier,
    |p| p.clone()
);

/// Why a [`Subscription::wait`] returned. A consumer re-reads its rows on every variant; they exist so tests and metrics can tell them apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Wake<P> {
    /// A notify arrived.
    Signal(P),
    /// The poll period elapsed with nothing.
    Poll,
    /// The listener (re)connected, or this subscriber lagged the broadcast buffer: signals may have been missed.
    Resync,
}

pub struct SignalBus {
    senders: Vec<broadcast::Sender<String>>,
    epoch: watch::Sender<u64>,
    connected: AtomicBool,
    dropping: AtomicBool,
    /// Asks the loop to drop its connection and listen again (a probe miss).
    rebuild: Notify,
    /// Test hook: asks the loop to `UNLISTEN *` on its live connection, and counts the answers.
    unlisten_req: Notify,
    unlisten_done: watch::Sender<u64>,
}

/// What the LISTEN probe needs: a pool to send the ping on, this replica's identity (a replica answers only to its own pings) and the timing.
pub struct Probe {
    pub pool: PgPool,
    pub instance: Uuid,
    pub every: Duration,
    pub deadline: Duration,
}

impl Probe {
    /// The production timing ([`PROBE_EVERY`], [`PROBE_DEADLINE`]).
    pub fn new(pool: PgPool, instance: Uuid) -> Probe {
        Probe {
            pool,
            instance,
            every: PROBE_EVERY,
            deadline: PROBE_DEADLINE,
        }
    }
}

/// The `kc_ping` payload: `<instance>:<sequence>`, at most 57 bytes.
pub fn ping_payload(instance: Uuid, seq: u64) -> String {
    format!("{instance}:{seq}")
}

/// Waits up to `deadline` for the ping of `instance` with sequence `seq` on `rx`. Pings of other replicas and other sequences are
/// ignored. True when it arrived.
pub async fn wait_for_ping(
    rx: &mut broadcast::Receiver<String>,
    instance: Uuid,
    seq: u64,
    deadline: Duration,
) -> bool {
    let want = ping_payload(instance, seq);
    let arrived = async {
        loop {
            match rx.recv().await {
                Ok(p) if p == want => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => std::future::pending::<()>().await,
            }
        }
    };
    tokio::time::timeout(deadline, arrived).await.is_ok()
}

impl SignalBus {
    /// A bus with no connection: it works on polls alone, which is what a test `Wiring` gets. [`spawn`](Self::spawn) starts the loop.
    pub fn new() -> Arc<SignalBus> {
        Arc::new(SignalBus {
            senders: Channel::ALL
                .iter()
                .map(|_| broadcast::channel(BUFFER).0)
                .collect(),
            epoch: watch::channel(0).0,
            connected: AtomicBool::new(false),
            dropping: AtomicBool::new(false),
            rebuild: Notify::new(),
            unlisten_req: Notify::new(),
            unlisten_done: watch::channel(0).0,
        })
    }

    fn sender(&self, c: Channel) -> &broadcast::Sender<String> {
        let i = Channel::ALL
            .iter()
            .position(|x| *x == c)
            .expect("every channel is in ALL");
        &self.senders[i]
    }

    /// A subscription to one topic. Create it BEFORE the first read of the consumer's rows, so a notify between the two is not lost
    /// (the first connect is itself an epoch the subscription sees as a [`Wake::Resync`]).
    pub fn subscribe<T: Topic>(&self) -> Subscription<T> {
        Subscription {
            rx: self.sender(T::CHANNEL).subscribe(),
            epoch: self.epoch.subscribe(),
            seen: *self.epoch.borrow(),
            _topic: PhantomData,
        }
    }

    /// A receiver of every ping the LISTEN connection hears (the probe's answers).
    pub fn ping_receiver(&self) -> broadcast::Receiver<String> {
        self.sender(Channel::Ping).subscribe()
    }

    /// Whether the LISTEN connection is up.
    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn dispatch(&self, c: Channel, payload: &str) {
        if self.dropping.load(Ordering::SeqCst) {
            return;
        }
        // No receiver is not an error.
        let _ = self.sender(c).send(payload.to_string());
    }

    /// Injects a signal without Postgres (routing tests).
    #[doc(hidden)]
    pub fn publish(&self, c: Channel, payload: &str) {
        self.dispatch(c, payload);
    }

    /// Makes the dispatcher discard every notify (not epochs), so a test proves each consumer is covered by its poll.
    #[doc(hidden)]
    pub fn drop_notifications(&self, on: bool) {
        self.dropping.store(on, Ordering::SeqCst);
    }

    /// Simulates a reconnect: every subscription yields one [`Wake::Resync`].
    #[doc(hidden)]
    pub fn bump_epoch(&self) {
        self.epoch.send_modify(|e| *e += 1);
    }

    /// Stops the live LISTEN connection from hearing anything while it stays up, and returns once it has. Test only: the failure the
    /// probe exists to catch.
    #[doc(hidden)]
    pub async fn unlisten_all(&self) {
        let mut done = self.unlisten_done.subscribe();
        self.unlisten_req.notify_one();
        let _ = done.changed().await;
    }

    fn set_connected(&self, up: bool) {
        self.connected.store(up, Ordering::SeqCst);
        CONNECTED.set(if up { 1.0 } else { 0.0 });
    }

    /// Starts the supervised `signal_bus` loop: connect, set the gauge, bump the epoch, forward events; on an error or a
    /// `Reconnected` count and retry with backoff (1 s doubling to 5 s) until `shutdown`.
    pub fn spawn(self: &Arc<Self>, database_url: String, shutdown: Shutdown) {
        let this = self.clone();
        crate::supervise::spawn_loop("signal_bus", move |handle| async move {
            let mut run = Run {
                bus: this,
                handle,
                episode: FailureEpisode::default(),
                backoff: BACKOFF_MIN,
                connects: 0,
            };
            let mut stop = Box::pin(shutdown.wait());
            tokio::select! { _ = &mut stop => {}, _ = run.run(&database_url) => {} }
            run.bus.set_connected(false);
            run.handle.finish();
        });
    }
}

impl SignalBus {
    /// Starts the LISTEN probe: while the connection is up, a ping goes out every `probe.every` (the first as soon as it is up) and has to
    /// come back on the connection within `probe.deadline`. A miss counts, and the connection is rebuilt (every subscriber resyncs).
    /// "No error" from a connection is not liveness; this is the check that does not trust it. The task ends with `shutdown`.
    pub fn spawn_probe(self: &Arc<Self>, probe: Probe, shutdown: Shutdown) {
        let bus = self.clone();
        let probe = Arc::new(probe);
        tokio::spawn(async move {
            let mut stop = Box::pin(shutdown.wait());
            tokio::select! { _ = &mut stop => {}, _ = bus.supervise_probe(probe) => {} }
        });
    }

    /// Runs the probe loop on a task of its own and starts it again after a panic (logged at ERROR), so a bug in one probe cannot end
    /// probing silently. The inner task is aborted when this future is dropped (the shutdown).
    async fn supervise_probe(self: Arc<Self>, probe: Arc<Probe>) {
        struct AbortOnDrop(tokio::task::JoinHandle<()>);
        impl Drop for AbortOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        loop {
            let (bus, p) = (self.clone(), probe.clone());
            let mut task = AbortOnDrop(tokio::spawn(async move { bus.probe_loop(&p).await }));
            match (&mut task.0).await {
                Err(e) if e.is_panic() => {
                    tracing::error!(error = %e, "the signal bus LISTEN probe panicked; restarting it");
                    tokio::time::sleep(probe.every).await;
                }
                _ => return,
            }
        }
    }

    async fn probe_loop(&self, probe: &Probe) {
        let mut epoch = self.epoch.subscribe();
        let mut seq = 0u64;
        loop {
            while !self.connected() {
                if epoch.changed().await.is_err() {
                    return;
                }
            }
            seq += 1;
            self.probe_once(probe, seq).await;
            tokio::time::sleep(probe.every).await;
        }
    }

    async fn probe_once(&self, probe: &Probe, seq: u64) {
        let mut rx = self.ping_receiver();
        let started = tokio::time::Instant::now();
        let payload = ping_payload(probe.instance, seq);
        // Only a ping that was actually sent can be missed: a failed send says nothing about the listener, and rebuilding a healthy one
        // under pool exhaustion would make every subscriber re-query the exhausted pool.
        let sent = tokio::time::timeout(
            probe.deadline,
            kubeclaw_store::signal::notify_pool_checked(&probe.pool, Channel::Ping, &payload),
        )
        .await;
        match sent {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return self.send_failed(&e.to_string()),
            Err(_) => return self.send_failed("no pool connection within the deadline"),
        }
        let left = probe.deadline.saturating_sub(started.elapsed());
        if wait_for_ping(&mut rx, probe.instance, seq, left).await {
            PROBE_ROUNDTRIP.set(started.elapsed().as_secs_f64());
        } else {
            PROBE_FAILURES.inc();
            tracing::warn!(deadline = ?probe.deadline, "the signal bus LISTEN probe got no answer; rebuilding the connection");
            self.rebuild.notify_one();
        }
    }
}

struct Run {
    bus: Arc<SignalBus>,
    handle: crate::supervise::LoopHandle,
    episode: FailureEpisode,
    backoff: Duration,
    /// Successful connects and reconnects so far (the first is not counted in the metric).
    connects: u64,
}

impl SignalBus {
    fn send_failed(&self, why: &str) {
        PROBE_SEND_FAILURES.inc();
        tracing::warn!(
            error = why,
            "the signal bus LISTEN probe could not send its ping; skipping this probe"
        );
    }
}

impl Run {
    /// A connection (or reconnection) is up: gauge, metric, one epoch for every subscriber.
    fn up(&mut self) {
        self.connects += 1;
        if self.connects > 1 {
            RECONNECTS.inc();
        }
        // A rebuild requested while no select was waiting would invalidate this fresh connection for nothing.
        let _ = futures::FutureExt::now_or_never(self.bus.rebuild.notified());
        self.bus.set_connected(true);
        self.bus.bump_epoch();
        self.backoff = BACKOFF_MIN;
        self.handle.pass(PassResult::Ok);
        if self.episode.observe(false) == Transition::Recovered {
            tracing::info!("signal bus recovered");
        }
    }

    fn failed(&mut self, e: &anyhow::Error) {
        self.bus.set_connected(false);
        self.handle.pass(PassResult::Failed);
        // ERROR once, when the outage starts; repeats are WARN.
        if self.episode.observe(true) == Transition::Failed {
            tracing::error!(error = %e, "signal bus LISTEN connection lost; consumers fall back to their polls");
        } else {
            tracing::warn!(error = %e, "signal bus still not connected; consumers keep polling");
        }
    }

    async fn pause(&mut self) {
        tokio::time::sleep(self.backoff).await;
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
    }

    async fn handle(&mut self, event: anyhow::Result<Event>) {
        match event {
            Ok(Event::Notification { channel, payload }) => self.bus.dispatch(channel, &payload),
            Ok(Event::Reconnected) => self.up(),
            Err(e) => {
                // A later `recv` retries the reconnect and yields `Reconnected`.
                self.failed(&e);
                self.pause().await;
            }
        }
    }

    /// Never returns (the caller races it with shutdown).
    async fn run(&mut self, url: &str) {
        loop {
            let mut listener = match Listener::connect(url).await {
                Ok(l) => l,
                Err(e) => {
                    self.failed(&e);
                    self.pause().await;
                    continue;
                }
            };
            self.up();
            loop {
                tokio::select! {
                    event = listener.recv() => self.handle(event).await,
                    () = self.bus.rebuild.notified() => listener.invalidate(),
                    () = self.bus.unlisten_req.notified() => {
                        if let Err(e) = listener.unlisten_all().await {
                            tracing::warn!(error = %e, "test hook: UNLISTEN failed");
                        }
                        self.bus.unlisten_done.send_modify(|n| *n += 1);
                    }
                }
            }
        }
    }
}

/// One consumer's view of a topic.
pub struct Subscription<T: Topic> {
    rx: broadcast::Receiver<String>,
    epoch: watch::Receiver<u64>,
    seen: u64,
    _topic: PhantomData<fn() -> T>,
}

impl<T: Topic> Subscription<T> {
    /// A pending reconnect epoch, consumed one at a time.
    fn resync_due(&mut self) -> bool {
        if *self.epoch.borrow_and_update() > self.seen {
            self.seen += 1;
            return true;
        }
        false
    }

    /// Waits for a signal, a resync or the end of `poll`, whichever is first. The poll is armed whatever the connection does.
    pub async fn wait(&mut self, poll: Duration) -> Wake<T::Payload> {
        let sleep = tokio::time::sleep(poll);
        tokio::pin!(sleep);
        loop {
            if self.resync_due() {
                return Wake::Resync;
            }
            tokio::select! {
                _ = &mut sleep => return Wake::Poll,
                changed = self.epoch.changed() => {
                    // The bus is gone: no epoch will come, so only the poll can end this wait (never spin on the closed channel).
                    if changed.is_err() {
                        (&mut sleep).await;
                        return Wake::Poll;
                    }
                }
                r = self.rx.recv() => match r {
                    Ok(raw) => match T::parse(&raw) {
                        Some(p) => return Wake::Signal(p),
                        None => tracing::debug!(channel = T::CHANNEL.name(), "dropped a malformed signal payload"),
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => return Wake::Resync,
                    Err(broadcast::error::RecvError::Closed) => {
                        // Same as a closed epoch: only the poll can end this wait.
                        (&mut sleep).await;
                        return Wake::Poll;
                    }
                },
            }
        }
    }

    /// Waits for a signal only (no poll, no resync); `None` only when the bus is gone.
    pub async fn next_signal(&mut self) -> Option<T::Payload> {
        loop {
            match self.rx.recv().await {
                Ok(raw) => match T::parse(&raw) {
                    Some(p) => return Some(p),
                    None => tracing::debug!(
                        channel = T::CHANNEL.name(),
                        "dropped a malformed signal payload"
                    ),
                },
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Duration = Duration::from_millis(500);

    fn round_trip<T: Topic>(p: T::Payload)
    where
        T::Payload: PartialEq + std::fmt::Debug,
    {
        let raw = T::encode(&p);
        assert!(raw.len() <= kubeclaw_store::signal::MAX_PAYLOAD, "{raw}");
        assert_eq!(T::parse(&raw), Some(p));
    }

    #[test]
    fn encode_round_trips_through_parse_for_every_topic_and_stays_under_200_bytes() {
        round_trip::<CancelTopic>(Uuid::new_v4());
        round_trip::<QueueTopic>("a".repeat(64));
        round_trip::<ApprovalTopic>(Uuid::new_v4());
        round_trip::<OutboxTopic>("ci-1".into());
        round_trip::<RevokeTopic>("ci-2".into());
        round_trip::<RegistryTopic>(i64::MAX);
        round_trip::<RegistryTopic>(-1);
        round_trip::<McpCancelTopic>("0123456789abcdef".repeat(4));
        round_trip::<SessionTopic>("s".repeat(200));
    }

    #[tokio::test]
    async fn the_dispatcher_routes_each_channel_to_its_own_topic_only() {
        let bus = SignalBus::new();
        let mut cancel = bus.subscribe::<CancelTopic>();
        let mut queue = bus.subscribe::<QueueTopic>();
        let mut approval = bus.subscribe::<ApprovalTopic>();
        let mut outbox = bus.subscribe::<OutboxTopic>();
        let mut revoke = bus.subscribe::<RevokeTopic>();
        let mut registry = bus.subscribe::<RegistryTopic>();
        let mut mcp = bus.subscribe::<McpCancelTopic>();
        let mut session = bus.subscribe::<SessionTopic>();
        let (t, a) = (Uuid::new_v4(), Uuid::new_v4());
        let hash = "a".repeat(64);
        bus.publish(Channel::Cancel, &t.to_string());
        bus.publish(Channel::Queue, "qh");
        bus.publish(Channel::Approval, &a.to_string());
        bus.publish(Channel::Outbox, "ci1");
        bus.publish(Channel::Revoke, "ci2");
        bus.publish(Channel::Registry, "42");
        bus.publish(Channel::McpCancel, &hash);
        bus.publish(Channel::Session, "s1");
        assert_eq!(cancel.next_signal().await, Some(t));
        assert_eq!(queue.next_signal().await.as_deref(), Some("qh"));
        assert_eq!(approval.next_signal().await, Some(a));
        assert_eq!(outbox.next_signal().await.as_deref(), Some("ci1"));
        assert_eq!(revoke.next_signal().await.as_deref(), Some("ci2"));
        assert_eq!(registry.next_signal().await, Some(42));
        assert_eq!(mcp.next_signal().await, Some(hash));
        assert_eq!(session.next_signal().await.as_deref(), Some("s1"));
        // each saw exactly its own: nothing else is queued
        assert_eq!(
            cancel.rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        );
        assert_eq!(
            registry.rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        );
        assert_eq!(
            queue.rx.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_malformed_payload_is_dropped_not_delivered() {
        let bus = SignalBus::new();
        let mut cancel = bus.subscribe::<CancelTopic>();
        let mut registry = bus.subscribe::<RegistryTopic>();
        let mut mcp = bus.subscribe::<McpCancelTopic>();
        bus.publish(Channel::Cancel, "not-a-uuid");
        bus.publish(Channel::Registry, "x");
        bus.publish(Channel::McpCancel, "0123456789");
        bus.publish(Channel::McpCancel, &"A".repeat(64));
        let t = Uuid::new_v4();
        bus.publish(Channel::Cancel, &t.to_string());
        bus.publish(Channel::Registry, "7");
        bus.publish(Channel::McpCancel, &"b".repeat(64));
        assert_eq!(cancel.wait(P).await, Wake::Signal(t));
        assert_eq!(registry.wait(P).await, Wake::Signal(7));
        assert_eq!(mcp.wait(P).await, Wake::Signal("b".repeat(64)));
        assert_eq!(cancel.wait(P).await, Wake::Poll);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_returns_poll_when_nothing_arrives_within_the_period() {
        let bus = SignalBus::new();
        let mut q = bus.subscribe::<QueueTopic>();
        let start = tokio::time::Instant::now();
        assert_eq!(q.wait(P).await, Wake::Poll);
        assert_eq!(start.elapsed(), P);
    }

    #[tokio::test(start_paused = true)]
    async fn a_notify_wakes_wait_before_the_poll_period() {
        let bus = SignalBus::new();
        let mut q = bus.subscribe::<QueueTopic>();
        let start = tokio::time::Instant::now();
        let b = bus.clone();
        let (w, ()) = tokio::join!(q.wait(Duration::from_secs(60)), async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            b.publish(Channel::Queue, "k");
        });
        assert_eq!(w, Wake::Signal("k".to_string()));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn a_reconnect_yields_one_resync_per_epoch_per_subscriber() {
        let bus = SignalBus::new();
        let mut a = bus.subscribe::<QueueTopic>();
        let mut b = bus.subscribe::<RegistryTopic>();
        bus.bump_epoch();
        bus.bump_epoch();
        for _ in 0..2 {
            assert_eq!(a.wait(P).await, Wake::Resync);
            assert_eq!(b.wait(P).await, Wake::Resync);
        }
        assert_eq!(a.wait(P).await, Wake::Poll);
        assert_eq!(b.wait(P).await, Wake::Poll);
    }

    #[tokio::test(start_paused = true)]
    async fn a_subscriber_created_after_an_epoch_does_not_see_it() {
        let bus = SignalBus::new();
        bus.bump_epoch();
        let mut late = bus.subscribe::<QueueTopic>();
        assert_eq!(late.wait(P).await, Wake::Poll);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lagging_subscriber_gets_resync_and_does_not_block_the_others() {
        let bus = SignalBus::new();
        let mut slow = bus.subscribe::<QueueTopic>();
        let mut fast = bus.subscribe::<QueueTopic>();
        let mut other = bus.subscribe::<OutboxTopic>();
        for i in 0..1000 {
            bus.publish(Channel::Queue, &i.to_string());
            if i % 100 == 0 {
                // the fast one keeps up
                while let Ok(p) = fast.rx.try_recv() {
                    assert!(!p.is_empty());
                }
            }
        }
        bus.publish(Channel::Outbox, "o");
        assert_eq!(slow.wait(P).await, Wake::Resync);
        assert_eq!(other.wait(P).await, Wake::Signal("o".to_string()));
        while fast.rx.try_recv().is_ok() {}
        bus.publish(Channel::Queue, "last");
        assert_eq!(fast.wait(P).await, Wake::Signal("last".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn drop_notifications_discards_signals_but_not_epochs() {
        let bus = SignalBus::new();
        let mut q = bus.subscribe::<QueueTopic>();
        bus.drop_notifications(true);
        bus.publish(Channel::Queue, "k");
        bus.bump_epoch();
        assert_eq!(q.wait(P).await, Wake::Resync);
        assert_eq!(q.wait(P).await, Wake::Poll);
        bus.drop_notifications(false);
        bus.publish(Channel::Queue, "k2");
        assert_eq!(q.wait(P).await, Wake::Signal("k2".to_string()));
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_bus_leaves_wait_on_its_poll_without_spinning() {
        let bus = SignalBus::new();
        let mut q = bus.subscribe::<QueueTopic>();
        drop(bus);
        let start = tokio::time::Instant::now();
        assert_eq!(q.wait(P).await, Wake::Poll);
        assert_eq!(start.elapsed(), P);
        assert_eq!(q.wait(P).await, Wake::Poll);
    }

    /// Which of the closed epoch and closed broadcast arms wins the select is random, so repeat: neither may hang `wait`.
    #[tokio::test(start_paused = true)]
    async fn wait_on_a_dropped_bus_returns_poll_after_the_period_every_time() {
        for _ in 0..50 {
            let bus = SignalBus::new();
            let mut q = bus.subscribe::<QueueTopic>();
            drop(bus);
            let start = tokio::time::Instant::now();
            let woke = tokio::time::timeout(P * 4, q.wait(P)).await;
            assert_eq!(woke, Ok(Wake::Poll), "wait must not hang on a closed bus");
            assert_eq!(start.elapsed(), P);
        }
    }

    #[test]
    fn render_always_emits_help_and_type_for_both_series() {
        let mut out = String::new();
        render(&mut out);
        for (n, k) in [
            ("kubeclaw_signal_bus_reconnects_total", "counter"),
            ("kubeclaw_signal_bus_connected", "gauge"),
        ] {
            assert!(out.contains(&format!("# HELP {n} ")), "{out}");
            assert!(out.contains(&format!("# TYPE {n} {k}\n")), "{out}");
        }
    }
}
