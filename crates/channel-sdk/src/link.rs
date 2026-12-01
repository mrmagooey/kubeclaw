//! The coordinator link: connect, `Register` first, forward the outbox, dispatch what the coordinator sends, reconnect forever.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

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

/// Client-side liveness settings for the coordinator link (guide section 3).
/// The coordinator never closes a healthy idle stream itself; a half-open path
/// (NAT drop, killed route) is only ever detected by these client pings.
#[derive(Debug, Clone, Copy)]
pub struct LinkTuning {
    pub keep_alive_interval: Duration,
    pub keep_alive_timeout: Duration,
    pub keep_alive_while_idle: bool,
    pub tcp_keepalive: Duration,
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

/// The ONLY place a coordinator endpoint is built.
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
/// ```
/// use std::time::Duration;
/// use kubeclaw_channel_sdk::Backoff;
/// // 500 ms, 1 s, 2 s, 4 s, 5 s, 5 s ...; a clean server close starts over from 500 ms.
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
    /// Initial wait 500 ms, doubling up to `cap`, never reset.
    pub fn new(cap: Duration) -> Self {
        Backoff {
            initial: Duration::from_millis(500),
            cap,
            reset_on_clean_close: false,
        }
    }

    /// Replaces the initial wait.
    pub fn initial(mut self, initial: Duration) -> Self {
        self.initial = initial;
        self
    }

    /// After a session the coordinator closed cleanly, start over from the initial wait.
    pub fn reset_on_clean_close(mut self) -> Self {
        self.reset_on_clean_close = true;
        self
    }
}

/// The running state of a [`Backoff`]: sleep `current`, then double it up to the cap.
struct BackoffState {
    cfg: Backoff,
    current: Duration,
}

impl BackoffState {
    fn new(cfg: Backoff) -> Self {
        BackoffState {
            cfg,
            current: cfg.initial,
        }
    }

    /// The wait after a session that ended `clean`ly (server close) or not.
    fn next(&mut self, clean: bool) -> Duration {
        if clean && self.cfg.reset_on_clean_close {
            self.current = self.cfg.initial;
        }
        let wait = self.current;
        self.current = (self.current * 2).min(self.cfg.cap);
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
    /// assert on the queued frames without a coordinator. [`ChannelLink::new`] makes the real one.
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
    /// Creates the link and the sender that feeds it. The link owns the outbox receiver for its whole life, so queued
    /// frames survive reconnects (at most one frame in flight can be lost with a dropped stream).
    pub fn new(cfg: LinkConfig) -> (ChannelLink, LinkSender) {
        let (sender, rx) = LinkSender::channel(OUTBOX_CAPACITY);
        let link = ChannelLink {
            cfg,
            outbox: Arc::new(tokio::sync::Mutex::new(rx)),
        };
        (link, sender)
    }

    /// Connects, sends `Register`, forwards the outbox and calls `on_msg` (awaited before the next read) for every
    /// `CoordinatorMsg`; when the session ends it waits per the [`Backoff`] and reconnects, forever.
    pub async fn run<F, Fut>(self, mut on_msg: F) -> !
    where
        F: FnMut(CoordinatorMsg) -> Fut,
        Fut: Future<Output = ()>,
    {
        let mut wait = BackoffState::new(self.cfg.backoff);
        loop {
            let clean = match self.session(&mut on_msg).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
                    false
                }
            };
            tokio::time::sleep(wait.next(clean)).await;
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

    async fn session<F, Fut>(&self, on_msg: &mut F) -> Result<(), LinkError>
    where
        F: FnMut(CoordinatorMsg) -> Fut,
        Fut: Future<Output = ()>,
    {
        // Re-read on every attempt: a rotated credential needs no rebuild.
        let credential = std::fs::read_to_string(&self.cfg.credential_file)?
            .trim()
            .to_string();
        let channel = coordinator_endpoint(&self.cfg.coordinator_addr)?
            .connect()
            .await?;
        let mut client = ChannelServiceClient::new(channel);
        let register = self.cfg.register.clone();
        let outbox = self.outbox.clone();
        let outbound = async_stream::stream! {
            // Register MUST be the first message on every (re)connect.
            yield frames::register(register);
            let mut rx = outbox.lock().await;
            while let Some(m) = rx.recv().await {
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
        let mut inbound = client.session(req).await?.into_inner();
        while let Some(msg) = inbound.message().await? {
            on_msg(msg).await;
        }
        Ok(())
    }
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

    fn waits(b: Backoff, outcomes: &[bool]) -> Vec<u64> {
        let mut st = BackoffState::new(b);
        outcomes
            .iter()
            .map(|c| st.next(*c).as_millis() as u64)
            .collect()
    }

    #[test]
    fn backoff_sequence_doubles_to_the_cap() {
        let b = Backoff::new(Duration::from_secs(5));
        assert_eq!(
            waits(b, &[false; 6]),
            [500, 1000, 2000, 4000, 5000, 5000],
            "the device sequence"
        );
        let b = Backoff::new(Duration::from_secs(30));
        assert_eq!(waits(b, &[false; 8])[5..], [16_000, 30_000, 30_000]);
    }

    #[test]
    fn a_clean_close_resets_only_when_configured() {
        let plain = Backoff::new(Duration::from_secs(5));
        assert_eq!(
            waits(plain, &[false, false, true, false]),
            [500, 1000, 2000, 4000]
        );
        let reset = plain.reset_on_clean_close();
        assert_eq!(
            waits(reset, &[false, false, true, false]),
            [500, 1000, 500, 1000]
        );
        assert_eq!(
            waits(reset.initial(Duration::from_millis(100)), &[true, true]),
            [100, 100]
        );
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
