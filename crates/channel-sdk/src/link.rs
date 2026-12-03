//! The coordinator link: connect, `Register` first, forward the outbox, dispatch what the coordinator sends, reconnect forever.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use kubeclaw_proto::channel::{
    channel_service_client::ChannelServiceClient, ChannelMsg, CoordinatorMsg, Inbound, Register,
};
use kubeclaw_proto::tonic::metadata::MetadataValue;
use kubeclaw_proto::tonic::transport::{Endpoint, Error as TransportError};
use kubeclaw_proto::tonic::Request;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::frames;

/// The link was dropped, so nothing will ever send the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SendError;

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the coordinator link was dropped")
    }
}

impl std::error::Error for SendError {}

/// Why [`LinkSender::try_send`] did not queue the frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrySendError {
    /// The outbox (256 frames) is full.
    Full,
    /// The link was dropped.
    Closed,
}

impl std::fmt::Display for TrySendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            TrySendError::Full => "the outbox is full",
            TrySendError::Closed => "the coordinator link was dropped",
        })
    }
}

impl std::error::Error for TrySendError {}

/// The metadata header carrying the channel credential on every session.
pub const CREDENTIAL_HEADER: &str = "x-kubeclaw-channel-credential";
/// The optional metadata header naming the channel instance (only sent when [`LinkConfig::instance_header`] is set).
pub const INSTANCE_HEADER: &str = "x-kubeclaw-channel-instance";

/// Capacity of the outbox between [`LinkSender`] and the link.
const OUTBOX_CAPACITY: usize = 256;

/// How long a session waits for the coordinator's first frame before it starts forwarding the outbox anyway.
const FIRST_FRAME_GRACE: Duration = Duration::from_secs(10);

/// Client-side liveness settings for the coordinator link (guide section 3).
/// The coordinator never closes a healthy idle stream itself; a half-open path
/// (NAT drop, killed route) is only ever detected by these client pings.
#[derive(Debug, Clone, Copy)]
pub struct LinkTuning {
    /// How often an HTTP/2 PING is sent on the link.
    pub keep_alive_interval: Duration,
    /// How long a PING may stay unanswered before the link is declared dead.
    pub keep_alive_timeout: Duration,
    /// Whether PINGs are sent while no stream is active.
    pub keep_alive_while_idle: bool,
    /// The TCP keepalive time of the socket.
    pub tcp_keepalive: Duration,
    /// The timeout of establishing the connection.
    pub connect_timeout: Duration,
}

/// The tuning every link uses: ping every 15 s (also while idle), give up on a ping unanswered after 10 s, TCP keepalive
/// 60 s, connect timeout 10 s.
pub const LINK_TUNING: LinkTuning = LinkTuning {
    keep_alive_interval: Duration::from_secs(15),
    keep_alive_timeout: Duration::from_secs(10),
    keep_alive_while_idle: true,
    tcp_keepalive: Duration::from_secs(60),
    connect_timeout: Duration::from_secs(10),
};

/// The one place the SDK builds a coordinator endpoint (keep-alive and connect tuning, [`LINK_TUNING`]). `ChannelLink` uses it, and an adapter
/// that does not use `ChannelLink` can call it too; of the seven reference adapters only `channel-webhook` and `channel-device` use the SDK, so
/// `channel-http`, `channel-irc`, `channel-matrix` and `channel-web` still build their own endpoint (risk 431), and `channel-local` does not dial the coordinator.
pub fn coordinator_endpoint(addr: &str) -> Result<Endpoint, TransportError> {
    Ok(Endpoint::from_shared(addr.to_string())?
        .http2_keep_alive_interval(LINK_TUNING.keep_alive_interval)
        .keep_alive_timeout(LINK_TUNING.keep_alive_timeout)
        .keep_alive_while_idle(LINK_TUNING.keep_alive_while_idle)
        .tcp_keepalive(Some(LINK_TUNING.tcp_keepalive))
        .connect_timeout(LINK_TUNING.connect_timeout))
}

/// How long the link waits between sessions: sleep `current`, then double it up to `cap`.
///
/// The wait starts over from the initial value after a session that WORKED: one in which the coordinator sent at least one
/// frame (its `Registered`, normally) AND which then lasted at least `max(initial, 1 s)` (the coordinator sends `Registered`
/// before a credential recheck that can still drop the session at once), or which lasted longer than `cap`. So a link that ran for a day and then lost its
/// connection reconnects after `initial`, not after the cap; a coordinator that keeps refusing or dropping the link keeps
/// the doubling. [`reset_on_clean_close`](Self::reset_on_clean_close) additionally starts over after any session the
/// coordinator closed cleanly, even one that never got a frame.
///
/// Both values are clamped when the link runs, so a bad value cannot make a busy loop: `initial` is at least
/// [`Backoff::MIN_WAIT`] (50 ms) and at most the cap, and the cap is at least `MIN_WAIT`.
///
/// ```
/// use std::time::Duration;
/// use kubeclaw_channel_sdk::Backoff;
/// // 500 ms, 1 s, 2 s, 4 s, 5 s, 5 s ...; a session that worked, or a clean server close, starts over from 500 ms.
/// let b = Backoff::new(Duration::from_secs(5)).reset_on_clean_close();
/// # let _ = b;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    initial: Duration,
    cap: Duration,
    reset_on_clean_close: bool,
}

impl Backoff {
    /// The shortest wait the link ever sleeps between sessions.
    pub const MIN_WAIT: Duration = Duration::from_millis(50);

    /// Initial wait 500 ms, doubling up to `cap`; starts over after a session that worked (see the type docs).
    pub fn new(cap: Duration) -> Self {
        Backoff {
            initial: Duration::from_millis(500),
            cap,
            reset_on_clean_close: false,
        }
    }

    /// Replaces the initial wait (clamped to `MIN_WAIT..=cap` when the link runs).
    pub fn initial(mut self, initial: Duration) -> Self {
        self.initial = initial;
        self
    }

    /// Also start over from the initial wait after ANY session the coordinator closed cleanly, whether or not it sent a frame.
    pub fn reset_on_clean_close(mut self) -> Self {
        self.reset_on_clean_close = true;
        self
    }

    /// The `(initial, cap)` the link really uses.
    fn effective(&self) -> (Duration, Duration) {
        let cap = self.cap.max(Self::MIN_WAIT);
        (self.initial.clamp(Self::MIN_WAIT, cap), cap)
    }
}

/// How a session went, for the backoff.
#[derive(Debug, Clone, Copy, Default)]
struct SessionEnd {
    /// The coordinator closed the stream without an error.
    clean: bool,
    /// Frames the coordinator sent during the session.
    frames: u64,
    /// How long the stream was open (zero when it never opened).
    lasted: Duration,
}

/// The running state of a [`Backoff`]: sleep `current`, then double it up to the cap.
struct BackoffState {
    cfg: Backoff,
    initial: Duration,
    cap: Duration,
    current: Duration,
}

impl BackoffState {
    fn new(cfg: Backoff) -> Self {
        let (initial, cap) = cfg.effective();
        BackoffState {
            cfg,
            initial,
            cap,
            current: initial,
        }
    }

    /// The wait after a session that ended as `end` describes.
    fn next(&mut self, end: SessionEnd) -> Duration {
        // The coordinator sends `Registered` before its post-attach credential recheck, which can then drop the session: a
        // frame alone is not proof of work, the session must also have lasted a moment.
        let min_life = self.initial.max(Duration::from_secs(1));
        let worked = (end.frames > 0 && end.lasted >= min_life) || end.lasted > self.cap;
        if worked || (end.clean && self.cfg.reset_on_clean_close) {
            self.current = self.initial;
        }
        let wait = self.current;
        self.current = self.current.saturating_mul(2).min(self.cap);
        wait
    }
}

/// Everything a link needs to connect.
#[derive(Debug, Clone)]
pub struct LinkConfig {
    coordinator_addr: String,
    credential_file: PathBuf,
    register: Register,
    instance_header: Option<String>,
    backoff: Backoff,
}

impl LinkConfig {
    /// `coordinator_addr` is a URI (`http://coordinator:9000`); `credential_file` holds the channel credential, re-read on every
    /// connect attempt; `register` is sent as the first frame of every session. Default backoff: `Backoff::new(30 s)`.
    pub fn new(
        coordinator_addr: impl Into<String>,
        credential_file: impl Into<PathBuf>,
        register: Register,
    ) -> Self {
        LinkConfig {
            coordinator_addr: coordinator_addr.into(),
            credential_file: credential_file.into(),
            register,
            instance_header: None,
            backoff: Backoff::new(Duration::from_secs(30)),
        }
    }

    /// Also send the `x-kubeclaw-channel-instance` header with this value.
    pub fn instance_header(mut self, instance_id: impl Into<String>) -> Self {
        self.instance_header = Some(instance_id.into());
        self
    }

    /// Replaces the reconnect backoff.
    pub fn backoff(mut self, backoff: Backoff) -> Self {
        self.backoff = backoff;
        self
    }
}

type SharedOutbox = Arc<tokio::sync::Mutex<mpsc::Receiver<ChannelMsg>>>;
type LinkError = Box<dyn std::error::Error + Send + Sync>;

/// Queues frames for the coordinator. Cheap to clone; frames queued while the link is down are sent on the next session.
#[derive(Debug, Clone)]
pub struct LinkSender {
    tx: mpsc::Sender<ChannelMsg>,
}

impl LinkSender {
    /// A standalone sender and its receiver (capacity `capacity`), for unit tests of an adapter's HTTP surface that
    /// assert on the queued frames without a coordinator. [`ChannelLink::new`] makes the real one. A test helper, not part
    /// of the supported API.
    #[doc(hidden)]
    pub fn channel(capacity: usize) -> (LinkSender, mpsc::Receiver<ChannelMsg>) {
        let (tx, rx) = mpsc::channel(capacity);
        (LinkSender { tx }, rx)
    }

    /// Queues `msg`, waiting while the outbox is full. Fails only when the link was dropped.
    pub async fn send(&self, msg: ChannelMsg) -> Result<(), SendError> {
        self.tx.send(msg).await.map_err(|_| SendError)
    }

    /// Queues an `Inbound` frame.
    pub async fn send_inbound(&self, inbound: Inbound) -> Result<(), SendError> {
        self.send(frames::inbound(inbound)).await
    }

    /// Queues `msg` without waiting; fails when the outbox is full or the link was dropped.
    pub fn try_send(&self, msg: ChannelMsg) -> Result<(), TrySendError> {
        self.tx.try_send(msg).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => TrySendError::Full,
            mpsc::error::TrySendError::Closed(_) => TrySendError::Closed,
        })
    }
}

/// The adapter's connection to the coordinator.
///
/// No ack, redelivery, attach or resume machinery lives here: an adapter that declares `Features.acks` follows
/// `reference/channel-http` and the channel adapter guide ("Durable delivery").
pub struct ChannelLink {
    cfg: LinkConfig,
    outbox: SharedOutbox,
}

impl ChannelLink {
    /// Creates the link and the sender that feeds it. The link owns the outbox receiver for its whole life, so frames queued
    /// while the link is down are sent on the next session.
    ///
    /// What can still be lost: frames the transport had already pulled from the outbox when a session failed. To keep that
    /// window small the link does not touch the outbox until the coordinator has sent its first frame (`Registered`) on the
    /// session, so a session that is refused (a bad credential, a rejected `Register`) loses nothing; if no frame arrives
    /// within 10 s it starts forwarding anyway. A session that dies after the first frame can still lose the frames the
    /// transport had accepted but not yet delivered, so nothing here is at-least-once: an adapter that must not lose a frame
    /// declares `Features.acks` and keeps its own unacknowledged queue, as `reference/channel-http` does.
    pub fn new(cfg: LinkConfig) -> (ChannelLink, LinkSender) {
        let (sender, rx) = LinkSender::channel(OUTBOX_CAPACITY);
        let link = ChannelLink {
            cfg,
            outbox: Arc::new(tokio::sync::Mutex::new(rx)),
        };
        (link, sender)
    }

    /// Connects, sends `Register`, forwards the outbox and calls `on_msg` (awaited before the next read) for every
    /// `CoordinatorMsg`; when the session ends it waits per the [`Backoff`] and reconnects, forever. It never returns: to stop
    /// the link cleanly use [`run_until`](Self::run_until).
    ///
    /// A panic in `on_msg` is not caught: it unwinds out of this future (so out of a task started with
    /// [`spawn`](Self::spawn), which then ends and reports the panic through its `JoinHandle`). Make the handler
    /// panic-free, or catch panics inside it.
    pub async fn run<F, Fut>(self, on_msg: F) -> !
    where
        F: FnMut(CoordinatorMsg) -> Fut,
        Fut: Future<Output = ()>,
    {
        self.run_until(on_msg, std::future::pending()).await;
        unreachable!("a pending() future never completes")
    }

    /// [`run`](Self::run) until `shutdown` completes, then returns `()`.
    ///
    /// `shutdown` is polled while the link connects and opens a session, while it waits for the next frame and while it sleeps
    /// between sessions (so a shutdown during a connect to an unreachable coordinator returns promptly). A handler call that
    /// is already running is NOT interrupted: it finishes, then the link stops. Stopping closes the stream abruptly (the
    /// coordinator sees the adapter disconnect) and leaves frames still in the outbox queued, so the same link value is not
    /// reusable (it is consumed) but a [`LinkSender`] kept by the adapter reports [`SendError`] afterwards.
    ///
    /// ```no_run
    /// # use kubeclaw_channel_sdk::ChannelLink;
    /// # async fn demo(link: ChannelLink) {
    /// let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    /// let task = tokio::spawn(link.run_until(|_msg| async {}, async { let _ = stopped.await; }));
    /// // ... later, on SIGTERM:
    /// let _ = stop.send(());
    /// task.await.unwrap();
    /// # }
    /// ```
    pub async fn run_until<F, Fut, S>(self, mut on_msg: F, shutdown: S)
    where
        F: FnMut(CoordinatorMsg) -> Fut,
        Fut: Future<Output = ()>,
        S: Future<Output = ()>,
    {
        tokio::pin!(shutdown);
        let mut wait = BackoffState::new(self.cfg.backoff);
        loop {
            let mut end = SessionEnd::default();
            let mut opened = None;
            let result = self
                .session(&mut on_msg, shutdown.as_mut(), &mut end, &mut opened)
                .await;
            if let Some(at) = opened {
                end.lasted = at.elapsed();
            }
            match result {
                Ok(SessionExit::Shutdown) => return,
                Ok(SessionExit::Closed) => end.clean = true,
                Err(e) => {
                    tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
                }
            }
            tokio::select! {
                _ = tokio::time::sleep(wait.next(end)) => {}
                _ = shutdown.as_mut() => return,
            }
        }
    }

    /// [`run`](Self::run) on a new tokio task.
    pub fn spawn<F, Fut>(self, on_msg: F) -> JoinHandle<()>
    where
        F: FnMut(CoordinatorMsg) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send,
    {
        tokio::spawn(async move { self.run(on_msg).await })
    }

    /// [`run_until`](Self::run_until) on a new tokio task; the handle completes when `shutdown` has stopped the link.
    pub fn spawn_until<F, Fut, S>(self, on_msg: F, shutdown: S) -> JoinHandle<()>
    where
        F: FnMut(CoordinatorMsg) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
        S: Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(self.run_until(on_msg, shutdown))
    }

    async fn session<F, Fut, S>(
        &self,
        on_msg: &mut F,
        mut shutdown: std::pin::Pin<&mut S>,
        end: &mut SessionEnd,
        opened: &mut Option<Instant>,
    ) -> Result<SessionExit, LinkError>
    where
        F: FnMut(CoordinatorMsg) -> Fut,
        Fut: Future<Output = ()>,
        S: Future<Output = ()>,
    {
        // Re-read on every attempt: a rotated credential needs no rebuild.
        let credential = std::fs::read_to_string(&self.cfg.credential_file)
            .map_err(|e| {
                format!(
                    "reading the channel credential file {}: {e}",
                    self.cfg.credential_file.display()
                )
            })?
            .trim()
            .to_string();
        // Fires when the coordinator's first frame arrives: only then does the outbox start draining.
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        // Held until this function returns, however it returns: the outbound stream of THIS session stops pulling from the outbox then,
        // so a frame queued between two sessions goes to the next session, not to a stream the transport has not dropped yet.
        let (session_over, mut over) = tokio::sync::oneshot::channel::<()>();
        let _session_over = session_over;
        // The whole connect + open is raced against shutdown, so a shutdown during a connect to an unreachable coordinator
        // returns promptly instead of waiting for the connect to fail.
        let connecting = async {
            let channel = coordinator_endpoint(&self.cfg.coordinator_addr)?
                .connect()
                .await?;
            let mut client = ChannelServiceClient::new(channel);
            let register = self.cfg.register.clone();
            let outbox = self.outbox.clone();
            let outbound = async_stream::stream! {
                // Register MUST be the first message on every (re)connect.
                yield frames::register(register);
                // Hold the outbox until the coordinator has answered (so a refused session consumes nothing); an old coordinator
                // that sends no first frame is given the grace period.
                if let Ok(Err(_)) = tokio::time::timeout(FIRST_FRAME_GRACE, ready_rx).await {
                    // The session ended without a frame (refused, dropped): nothing is pulled from the outbox.
                    return;
                }
                let mut rx = tokio::select! {
                    biased;
                    _ = &mut over => return,
                    rx = outbox.lock() => rx,
                };
                loop {
                    let m = tokio::select! {
                        biased;
                        _ = &mut over => break,
                        m = rx.recv() => m,
                    };
                    let Some(m) = m else { break };
                    yield m;
                }
            };
            let mut req = Request::new(outbound);
            req.metadata_mut().insert(
                CREDENTIAL_HEADER,
                MetadataValue::try_from(credential.as_str())?,
            );
            if let Some(instance) = &self.cfg.instance_header {
                req.metadata_mut()
                    .insert(INSTANCE_HEADER, MetadataValue::try_from(instance.as_str())?);
            }
            Ok::<_, LinkError>(client.session(req).await?.into_inner())
        };
        let mut inbound = tokio::select! {
            biased;
            _ = shutdown.as_mut() => return Ok(SessionExit::Shutdown),
            r = connecting => r?,
        };
        *opened = Some(Instant::now());
        let mut ready_tx = Some(ready_tx);
        loop {
            let msg = tokio::select! {
                biased;
                _ = shutdown.as_mut() => return Ok(SessionExit::Shutdown),
                m = inbound.message() => m?,
            };
            let Some(msg) = msg else {
                return Ok(SessionExit::Closed);
            };
            end.frames += 1;
            if let Some(tx) = ready_tx.take() {
                let _ = tx.send(());
            }
            on_msg(msg).await;
        }
    }
}

/// How a session that did not fail ended.
enum SessionExit {
    /// The coordinator closed the stream cleanly.
    Closed,
    /// The shutdown future completed.
    Shutdown,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tuning_values_are_the_documented_ones() {
        assert_eq!(LINK_TUNING.keep_alive_interval, Duration::from_secs(15));
        assert_eq!(LINK_TUNING.keep_alive_timeout, Duration::from_secs(10));
        assert!(LINK_TUNING.keep_alive_while_idle);
        assert_eq!(LINK_TUNING.tcp_keepalive, Duration::from_secs(60));
        assert_eq!(LINK_TUNING.connect_timeout, Duration::from_secs(10));
    }

    #[test]
    fn endpoint_builder_accepts_a_uri_and_rejects_garbage() {
        assert!(coordinator_endpoint("http://coordinator:9000").is_ok());
        assert!(coordinator_endpoint("not a uri").is_err());
    }

    #[test]
    fn backoff_defaults_and_builders() {
        let b = Backoff::new(Duration::from_secs(30));
        assert_eq!(b.initial, Duration::from_millis(500));
        assert!(!b.reset_on_clean_close);
        let b = b.initial(Duration::from_millis(100)).reset_on_clean_close();
        assert_eq!(b.initial, Duration::from_millis(100));
        assert!(b.reset_on_clean_close);
    }

    const FAILED: SessionEnd = SessionEnd {
        clean: false,
        frames: 0,
        lasted: Duration::ZERO,
    };
    const CLEAN: SessionEnd = SessionEnd {
        clean: true,
        frames: 0,
        lasted: Duration::ZERO,
    };
    /// A session that got its `Registered`, stayed up past the minimum life and then dropped with an error.
    const WORKED: SessionEnd = SessionEnd {
        clean: false,
        frames: 1,
        lasted: Duration::from_millis(1500),
    };
    /// A session that got its `Registered` and was dropped at once (the coordinator's post-attach credential recheck).
    const DROPPED_AT_ONCE: SessionEnd = SessionEnd {
        clean: false,
        frames: 1,
        lasted: Duration::from_millis(1),
    };

    fn waits(b: Backoff, ends: &[SessionEnd]) -> Vec<u64> {
        let mut st = BackoffState::new(b);
        ends.iter()
            .map(|e| st.next(*e).as_millis() as u64)
            .collect()
    }

    #[test]
    fn backoff_sequence_doubles_to_the_cap() {
        let b = Backoff::new(Duration::from_secs(5));
        // The SDK sequence (the device vehicle's own loop used to start at 1 s).
        assert_eq!(waits(b, &[FAILED; 6]), [500, 1000, 2000, 4000, 5000, 5000]);
        let b = Backoff::new(Duration::from_secs(30));
        assert_eq!(waits(b, &[FAILED; 8])[5..], [16_000, 30_000, 30_000]);
    }

    #[test]
    fn a_clean_close_resets_only_when_configured() {
        let plain = Backoff::new(Duration::from_secs(5));
        assert_eq!(
            waits(plain, &[FAILED, FAILED, CLEAN, FAILED]),
            [500, 1000, 2000, 4000]
        );
        let reset = plain.reset_on_clean_close();
        assert_eq!(
            waits(reset, &[FAILED, FAILED, CLEAN, FAILED]),
            [500, 1000, 500, 1000]
        );
        assert_eq!(
            waits(reset.initial(Duration::from_millis(100)), &[CLEAN, CLEAN]),
            [100, 100]
        );
    }

    #[test]
    fn a_session_that_worked_resets_by_default() {
        let b = Backoff::new(Duration::from_secs(5));
        // A frame from the coordinator, even when the session then failed.
        assert_eq!(
            waits(b, &[FAILED, FAILED, FAILED, WORKED, FAILED]),
            [500, 1000, 2000, 500, 1000]
        );
        // A frame followed by an immediate drop does not reset.
        assert_eq!(
            waits(b, &[FAILED, FAILED, DROPPED_AT_ONCE, FAILED]),
            [500, 1000, 2000, 4000]
        );
        // A session that lasted longer than the cap, without any frame.
        let long = SessionEnd {
            lasted: Duration::from_millis(5001),
            ..FAILED
        };
        let exactly = SessionEnd {
            lasted: Duration::from_secs(5),
            ..FAILED
        };
        assert_eq!(
            waits(b, &[FAILED, FAILED, long, FAILED]),
            [500, 1000, 500, 1000]
        );
        assert_eq!(
            waits(b, &[FAILED, FAILED, exactly]),
            [500, 1000, 2000],
            "exactly the cap is not longer than the cap"
        );
        // A clean close with no frame and a short life is NOT a session that worked.
        assert_eq!(waits(b, &[FAILED, CLEAN, FAILED]), [500, 1000, 2000]);
    }

    #[test]
    fn the_wait_never_overflows_and_is_clamped() {
        let huge = Backoff::new(Duration::MAX).initial(Duration::MAX / 2 + Duration::from_secs(1));
        let mut st = BackoffState::new(huge);
        for _ in 0..4 {
            st.next(FAILED); // saturating_mul: no panic
        }
        // initial ZERO is raised to the minimum, initial above the cap is lowered to the cap.
        let zero = Backoff::new(Duration::from_secs(1)).initial(Duration::ZERO);
        assert_eq!(waits(zero, &[FAILED; 3]), [50, 100, 200]);
        let above = Backoff::new(Duration::from_secs(1)).initial(Duration::from_secs(9));
        assert_eq!(waits(above, &[FAILED; 2]), [1000, 1000]);
        // A cap below the minimum is raised to it.
        let tiny = Backoff::new(Duration::from_millis(1)).initial(Duration::ZERO);
        assert_eq!(waits(tiny, &[FAILED; 2]), [50, 50]);
    }

    #[tokio::test]
    async fn a_credential_read_error_names_the_file() {
        let cfg = LinkConfig::new(
            "http://127.0.0.1:1",
            "/nonexistent/dir/channel-credential",
            Register::default(),
        );
        let (link, _sender) = ChannelLink::new(cfg);
        let shutdown = std::future::pending::<()>();
        tokio::pin!(shutdown);
        let err = link
            .session(
                &mut |_m| std::future::ready(()),
                shutdown.as_mut(),
                &mut SessionEnd::default(),
                &mut None,
            )
            .await
            .err()
            .expect("a missing credential file is an error");
        let text = err.to_string();
        assert!(
            text.contains("/nonexistent/dir/channel-credential"),
            "{text}"
        );
        assert!(text.contains("channel credential"), "{text}");
    }

    #[tokio::test]
    async fn sender_queues_frames_in_order_and_try_send_reports_full() {
        let (tx, mut rx) = LinkSender::channel(1);
        tx.send_inbound(Inbound {
            text: "a".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(
            tx.try_send(frames::inbound(Inbound::default())),
            Err(TrySendError::Full)
        );
        assert!(matches!(
            rx.recv().await.unwrap().payload,
            Some(kubeclaw_proto::channel::channel_msg::Payload::Inbound(i)) if i.text == "a"
        ));
    }
}
