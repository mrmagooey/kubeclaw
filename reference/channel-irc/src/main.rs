//! `channel-irc`: the IRC channel adapter over the M2e local-credential
//! tunnel (docs/specs/2026-09-26-v2-irc-channel.md, decisions I1-I17).
//! Modelled on `reference/channel-matrix/src/main.rs`: the same `Config`
//! shape, the same gRPC Session/Register plumbing, and the identical
//! reconnect/backoff (`backoff_step`). Unlike channel-matrix (which reaches
//! its provider through a *credentialled* broker proxy route), this adapter
//! reaches its own IRC server through a `credential_mode: local` byte-opaque
//! tunnel (T1-T19) -- the broker never sees the SASL password, only the
//! tunnel token naming the `irc-ergo` catalog entry.
//!
//! Scope note (controller ruling, 2026-09-26): this adapter is a reference
//! vehicle proving the core interfaces, not a production IRC client. There
//! is deliberately no flood-control pacing (I8, spec delta), no in-channel
//! suppression of turn errors (I6, spec delta -- every reply, including an
//! error, goes back to wherever the message came from), and no nick-retry
//! logic (`Registration` fails closed on 432/433; this loop just
//! reconnects with backoff like any other failure).
//!
//! Two independent loops, connected only by channels:
//! - `run_channel_link`/`connect_once` -- the gRPC Session to the
//!   coordinator (Register, then an outbox of `Inbound`, dispatching
//!   `CoordinatorMsg` back).
//! - `run_irc_link`/`irc_connection_once` -- the tunnelled IRC connection
//!   (CONNECT -> TLS -> `Registration` -> PRIVMSG/PING traffic).
//!
//! `Inbound`s flow IRC -> gRPC on `inbox_tx`; reply lines flow gRPC -> IRC
//! on `outgoing_tx`. Neither loop's reconnects pause the other: an IRC
//! message that arrives while the gRPC link is down just queues in the
//! bounded `inbox_tx` channel until the link comes back, exactly like
//! channel-matrix's `sync_loop` decoupling.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LinesCodec, LinesCodecError};
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_channel_irc::{
    connect_through_tunnel, inbound_from_privmsg, parse_line, read_token, reply_lines,
    serialize_line, wrap_tls, ConnectOutcome, IrcLine, RegState, Registration, TunnelTokenRejected,
    TOKEN_REJECTED_BACKOFF,
};
use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, ChannelMsg,
    CoordinatorMsg, Features, Inbound, Register,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

// ---------- configuration ----------

#[derive(Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    credential_file: String,
    broker_connect_addr: String,
    broker_token_file: String,
    /// I3: the host:port authority matched against the catalog Tunnel
    /// entry (`KUBECLAW_IRC_TARGET`).
    irc_target: String,
    /// The TLS verification name -- may be an IP address, since the e2e
    /// Ergo cert's SAN is the minikube bridge IP, not a DNS name.
    server_name: String,
    ca_file: Option<String>,
    nick: String,
    account: String,
    password_file: String,
    channels: Vec<String>,
}

impl Config {
    fn from_env() -> Self {
        Config {
            coordinator_addr: std::env::var("KUBECLAW_COORDINATOR_ADDR")
                .expect("KUBECLAW_COORDINATOR_ADDR must be set"),
            instance_id: std::env::var("KUBECLAW_CHANNEL_INSTANCE_ID")
                .expect("KUBECLAW_CHANNEL_INSTANCE_ID must be set"),
            credential_file: std::env::var("KUBECLAW_CHANNEL_CREDENTIAL_FILE")
                .expect("KUBECLAW_CHANNEL_CREDENTIAL_FILE must be set"),
            broker_connect_addr: std::env::var("KUBECLAW_BROKER_CONNECT_ADDR")
                .expect("KUBECLAW_BROKER_CONNECT_ADDR must be set"),
            broker_token_file: std::env::var("KUBECLAW_BROKER_TOKEN_FILE")
                .expect("KUBECLAW_BROKER_TOKEN_FILE must be set"),
            irc_target: std::env::var("KUBECLAW_IRC_TARGET")
                .expect("KUBECLAW_IRC_TARGET must be set"),
            server_name: std::env::var("KUBECLAW_IRC_SERVER_NAME")
                .expect("KUBECLAW_IRC_SERVER_NAME must be set"),
            ca_file: std::env::var("KUBECLAW_IRC_CA_FILE").ok(),
            nick: std::env::var("KUBECLAW_IRC_NICK").expect("KUBECLAW_IRC_NICK must be set"),
            account: std::env::var("KUBECLAW_IRC_ACCOUNT")
                .expect("KUBECLAW_IRC_ACCOUNT must be set"),
            password_file: std::env::var("KUBECLAW_IRC_PASSWORD_FILE")
                .expect("KUBECLAW_IRC_PASSWORD_FILE must be set"),
            channels: std::env::var("KUBECLAW_IRC_CHANNELS")
                .expect("KUBECLAW_IRC_CHANNELS must be set (comma-separated)")
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }

    /// I13: every optional feature false, max_message_bytes 4096.
    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: "irc".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: 4096,
                ..Default::default()
            }),
        }
    }
}

/// Secrets are files, read fresh on every use, never cached or logged --
/// same reasoning as channel-matrix's `read_broker_token`: env leaks to
/// `ps`/crash dumps, and a rotated Secret volume must take effect without a
/// restart. I5/I15: this is what lets an operator re-mint the tunnel token
/// and have the very next reconnect pick it up.
fn read_secret_file(path: &str, what: &str) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("reading {what} at {path}: {e}"))
}

// ---------- turn -> conversation_ref correlation (same shape as
// channel-matrix's TurnRooms) ----------

const BOUND_TURNS_CAP: usize = 1024;

/// Maps `turn_id -> conversation_ref`, populated from `OutboundStart` and
/// consulted on `OutboundEnd` -- an `OutboundEnd` carries only a `turn_id`,
/// never the target. Bounded, FIFO-evicted, identical contract to
/// channel-matrix's `TurnRooms`.
#[derive(Default)]
struct TurnTargets {
    targets: Mutex<HashMap<String, String>>,
    order: Mutex<VecDeque<String>>,
}

impl TurnTargets {
    fn record_start(&self, turn_id: String, conversation_ref: String) {
        let mut targets = self.targets.lock().unwrap();
        if targets.contains_key(&turn_id) {
            return;
        }
        targets.insert(turn_id.clone(), conversation_ref);
        let mut order = self.order.lock().unwrap();
        order.push_back(turn_id);
        if order.len() > BOUND_TURNS_CAP {
            if let Some(old) = order.pop_front() {
                targets.remove(&old);
            }
        }
    }

    fn target_for(&self, turn_id: &str) -> Option<String> {
        self.targets.lock().unwrap().get(turn_id).cloned()
    }
}

// ---------- IRC connection loop ----------

const IRC_PING_INTERVAL: Duration = Duration::from_secs(60);

/// Bounds how many bytes the line reader will buffer while hunting for a
/// `\n` (see `irc_connection_once`'s use of `LinesCodec::new_with_max_length`
/// below) -- matches `kubeclaw_channel_irc::MAX_LINE_LEN` (private to that
/// crate's codec module), the same figure `parse_line`'s own defence-in-depth
/// length check uses. Without a bound at the READER, a peer that sends bytes
/// forever without a newline can grow an unbounded buffer and exhaust
/// memory -- `parse_line`'s cap only runs *after* a whole line has already
/// been buffered, so it doesn't prevent that on its own.
const MAX_IRC_LINE_LEN: usize = 8191;

/// One IRC connection attempt: read the tunnel token fresh, CONNECT through
/// the broker, TLS, drive `Registration` to `Ready`, then serve traffic
/// until the connection drops or `outgoing_rx` closes (process shutdown).
///
/// PING/PONG is answered in EVERY state, including mid-registration --
/// `Registration` deliberately never answers `PING` itself (Task 2's
/// controller ruling), so this loop must. A server `PING` never reaches
/// `Registration::on_line`; a `PRIVMSG` never does either (registration
/// traffic and chat traffic are disjoint on the wire, and only the latter
/// is ever forwarded).
///
/// Also detects a silently dead connection: a peer that stops sending
/// anything at all (no traffic, not even in response to our own keepalive
/// PING) is indistinguishable from a live-but-idle one by any single read,
/// so `idle_bound` caps how long "no line at all" is tolerated before
/// treating the connection as dead and reconnecting -- in production this
/// is 3x the ping interval (comfortably past one missed keepalive round
/// trip), but it's an independent parameter (not derived internally) so a
/// test can pin it directly rather than only indirectly via the ping
/// interval.
async fn irc_connection_once(
    cfg: &Config,
    inbox_tx: &mpsc::Sender<Inbound>,
    outgoing_rx: &mut mpsc::Receiver<Vec<IrcLine>>,
    ping_interval: Duration,
    idle_bound: Duration,
    fallback_seq: &AtomicU64,
) -> anyhow::Result<()> {
    let token = read_token(&cfg.broker_token_file)?;
    let outcome = connect_through_tunnel(&cfg.broker_connect_addr, &cfg.irc_target, &token).await;
    let tcp = match outcome {
        ConnectOutcome::Ok(s) => s,
        ConnectOutcome::TokenRejected(rejected) => return Err(rejected_error(rejected)),
        ConnectOutcome::Denied(code) => anyhow::bail!("tunnel CONNECT denied: status {code}"),
        ConnectOutcome::Error(detail) => anyhow::bail!("tunnel CONNECT failed: {detail}"),
    };

    // I3: certificate verification is never disabled -- every connection,
    // test or production, is TLS-wrapped through the real `wrap_tls` path.
    let stream = wrap_tls(tcp, &cfg.server_name, cfg.ca_file.as_deref()).await?;
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = FramedRead::new(read_half, LinesCodec::new_with_max_length(MAX_IRC_LINE_LEN));

    let password = read_secret_file(&cfg.password_file, "IRC SASL password")?;
    let mut reg = Registration::new(
        cfg.nick.clone(),
        cfg.account.clone(),
        password,
        cfg.channels.clone(),
    );
    for l in reg.on_line(None) {
        write_irc_line(&mut write_half, &l).await?;
    }

    let mut last_line_at = tokio::time::Instant::now();
    let mut last_ping_at = tokio::time::Instant::now();

    loop {
        if let RegState::Failed(reason) = reg.state() {
            anyhow::bail!("IRC registration failed: {reason}");
        }

        tokio::select! {
            line = reader.next() => {
                let raw = match line {
                    Some(Ok(raw)) => raw,
                    // The reader itself refuses to buffer past MAX_IRC_LINE_LEN
                    // hunting for a '\n' -- a peer that never sends one hits
                    // this instead of growing an unbounded String. Never log
                    // the (possibly huge, possibly adversarial) buffered
                    // content; the fact that it happened is all that matters.
                    Some(Err(LinesCodecError::MaxLineLengthExceeded)) => {
                        anyhow::bail!(
                            "IRC line exceeded {MAX_IRC_LINE_LEN} bytes without a newline; \
                             treating the connection as dead (line contents not logged)"
                        );
                    }
                    Some(Err(LinesCodecError::Io(e))) => return Err(e.into()),
                    None => anyhow::bail!("IRC connection closed by peer"),
                };
                last_line_at = tokio::time::Instant::now();
                let Some(parsed) = parse_line(&raw) else { continue };

                if parsed.command == "PING" {
                    let pong = IrcLine { command: "PONG".to_string(), params: parsed.params.clone(), ..Default::default() };
                    write_irc_line(&mut write_half, &pong).await?;
                    continue;
                }

                if parsed.command == "PRIVMSG" {
                    let seq = fallback_seq.fetch_add(1, Ordering::Relaxed);
                    if let Some(inbound) = inbound_from_privmsg(&parsed, &cfg.nick, &cfg.instance_id, seq) {
                        let _ = inbox_tx.send(inbound).await;
                    }
                    continue;
                }

                for out in reg.on_line(Some(&parsed)) {
                    write_irc_line(&mut write_half, &out).await?;
                }
            }
            Some(lines) = outgoing_rx.recv() => {
                for out in lines {
                    write_irc_line(&mut write_half, &out).await?;
                }
            }
            _ = tokio::time::sleep(ping_interval.saturating_sub(last_ping_at.elapsed())) => {
                let ping = IrcLine { command: "PING".to_string(), params: vec![cfg.instance_id.clone()], ..Default::default() };
                write_irc_line(&mut write_half, &ping).await?;
                last_ping_at = tokio::time::Instant::now();
            }
            _ = tokio::time::sleep(idle_bound.saturating_sub(last_line_at.elapsed())) => {
                anyhow::bail!("no data received from the IRC server within {idle_bound:?}; treating the connection as dead");
            }
        }
    }
}

/// `serialize_line` refuses (never rewrites) a line it can't represent on
/// the wire -- every line built inside this crate is already known-valid,
/// so a refusal here would mean a bug elsewhere. Logged and dropped rather
/// than panicking: never worth taking the whole connection down over one
/// line this adapter itself constructed.
async fn write_irc_line(
    write_half: &mut (impl AsyncWrite + Unpin),
    line: &IrcLine,
) -> anyhow::Result<()> {
    match serialize_line(line) {
        Ok(wire) => {
            write_half.write_all(wire.as_bytes()).await?;
            Ok(())
        }
        Err(e) => {
            tracing::warn!(error = %e, command = %line.command, "refusing to write an unserialisable IRC line; dropping it");
            Ok(())
        }
    }
}

/// Wraps a [`TunnelTokenRejected`] as an `anyhow::Error` so `run_irc_link`
/// can downcast to detect it -- exactly the same idiom the gRPC link uses
/// to detect `tonic::Status::Unauthenticated` in `backoff_step`.
fn rejected_error(rejected: TunnelTokenRejected) -> anyhow::Error {
    anyhow::Error::new(rejected)
}

/// I15: the IRC connection loop's own backoff step, the same shape as the
/// gRPC link's `backoff_step` but keyed on [`TunnelTokenRejected`] instead
/// of `tonic::Status::Unauthenticated`. A tunnel-token rejection (401/403)
/// is the one case with its own fixed, much slower cadence
/// (`token_rejected_backoff` -- [`TOKEN_REJECTED_BACKOFF`] in production)
/// that never grows -- nothing about a rejected token resolves itself
/// without an operator re-minting it, so retrying faster only spams the
/// broker's audit log, and `read_token` re-reads the token file on every
/// attempt so the very next reconnect picks up a re-mint with no restart.
/// Any other failure uses the ordinary doubling backoff up to
/// [`MAX_BACKOFF`]; a clean close resets to [`MIN_BACKOFF`].
/// `token_rejected_backoff` is a parameter (not the bare constant) so a
/// test can pin it to something far shorter than the real 5 minutes and
/// assert the two paths' timing deterministically.
fn irc_backoff_step(
    outcome: &anyhow::Result<()>,
    backoff: Duration,
    token_rejected_backoff: Duration,
) -> (Duration, Duration) {
    let is_token_rejected = outcome
        .as_ref()
        .err()
        .is_some_and(|e| e.downcast_ref::<TunnelTokenRejected>().is_some());
    match outcome {
        Ok(()) => (MIN_BACKOFF, MIN_BACKOFF),
        Err(_) if is_token_rejected => (token_rejected_backoff, backoff),
        Err(_) => (backoff, (backoff * 2).min(MAX_BACKOFF)),
    }
}

async fn run_irc_link(
    cfg: Config,
    inbox_tx: mpsc::Sender<Inbound>,
    mut outgoing_rx: mpsc::Receiver<Vec<IrcLine>>,
    ping_interval: Duration,
    idle_bound: Duration,
    token_rejected_backoff: Duration,
) {
    let fallback_seq = AtomicU64::new(0);
    let mut backoff = MIN_BACKOFF;
    loop {
        let outcome = irc_connection_once(
            &cfg,
            &inbox_tx,
            &mut outgoing_rx,
            ping_interval,
            idle_bound,
            &fallback_seq,
        )
        .await;
        if let Err(e) = &outcome {
            tracing::warn!(error = %e, "IRC connection dropped, reconnecting");
        }
        let (delay, next) = irc_backoff_step(&outcome, backoff, token_rejected_backoff);
        tokio::time::sleep(delay).await;
        backoff = next;
    }
}

// ---------- gRPC coordinator link (same shape as channel-matrix) ----------

/// I6/I8: dispatches one `CoordinatorMsg`. `OutboundStart` records the
/// turn's target; `OutboundEnd` is the single reply path -- `reply_lines`
/// (Task 4) handles both the normal case and the error case (posting the
/// fixed `IRC_ERROR_TEXT` instead of the turn's own error detail) with no
/// suppression and no branch on channel-vs-DM here at all.
async fn dispatch(
    msg: CoordinatorMsg,
    turns: &TurnTargets,
    outgoing_tx: &mpsc::Sender<Vec<IrcLine>>,
) {
    match msg.payload {
        Some(coordinator_msg::Payload::OutboundStart(s)) => {
            turns.record_start(s.turn_id, s.conversation_ref);
        }
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            let Some(target) = turns.target_for(&e.turn_id) else {
                tracing::warn!(turn_id = %e.turn_id, "OutboundEnd for a turn with no known target (no preceding OutboundStart was ever seen, or its binding was evicted); dropping");
                return;
            };
            let error_marker = e.error.as_ref().map(|err| err.message.as_str());
            let reply = reply_lines(&target, &e.text, error_marker);
            if reply.skipped > 0 {
                tracing::warn!(turn_id = %e.turn_id, skipped = reply.skipped, "reply_lines produced chunks that could not be serialised; dropped");
            }
            if !reply.lines.is_empty() && outgoing_tx.send(reply.lines).await.is_err() {
                tracing::warn!(turn_id = %e.turn_id, "IRC outgoing channel closed; reply dropped");
            }
        }
        Some(coordinator_msg::Payload::Registered(r)) => {
            tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
        }
        Some(coordinator_msg::Payload::OutboundChunk(_))
        // Redact is only sent to adapters that declared Features.redaction; this one does not.
        | Some(coordinator_msg::Payload::Presence(_))
        | Some(coordinator_msg::Payload::Redact(_))
        // Approval frames are only sent to adapters that declared Features.approvals; this one does not.
        | Some(coordinator_msg::Payload::ApprovalRequest(_))
        | Some(coordinator_msg::Payload::ApprovalResolved(_))
        | Some(coordinator_msg::Payload::ToolActivityEvent(_))
        | Some(coordinator_msg::Payload::ThinkingDelta(_))
        | None => {}
    }
}

type SharedInboxRx = Arc<tokio::sync::Mutex<mpsc::Receiver<Inbound>>>;

/// Client-side liveness settings for the coordinator link (guide section 3).
/// The coordinator never closes a healthy idle stream itself; a half-open path
/// (NAT drop, killed route) is only ever detected by these client pings.
struct LinkTuning {
    keep_alive_interval: Duration,
    keep_alive_timeout: Duration,
    keep_alive_while_idle: bool,
    tcp_keepalive: Duration,
    connect_timeout: Duration,
}

const LINK_TUNING: LinkTuning = LinkTuning {
    keep_alive_interval: Duration::from_secs(15),
    keep_alive_timeout: Duration::from_secs(10),
    keep_alive_while_idle: true,
    tcp_keepalive: Duration::from_secs(60),
    connect_timeout: Duration::from_secs(10),
};

/// The ONLY place a coordinator endpoint is built.
fn coordinator_endpoint(addr: &str) -> Result<tonic::transport::Endpoint, tonic::transport::Error> {
    Ok(tonic::transport::Endpoint::from_shared(addr.to_string())?
        .http2_keep_alive_interval(LINK_TUNING.keep_alive_interval)
        .keep_alive_timeout(LINK_TUNING.keep_alive_timeout)
        .keep_alive_while_idle(LINK_TUNING.keep_alive_while_idle)
        .tcp_keepalive(Some(LINK_TUNING.tcp_keepalive))
        .connect_timeout(LINK_TUNING.connect_timeout))
}

#[cfg(test)]
mod link_tuning_tests {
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
}

/// "Connected" is reported only once the coordinator's `Registered` frame has
/// arrived: a rejected credential surfaces as UNAUTHENTICATED on the first
/// read, after `session()` already returned Ok, so stream-open proves nothing.
/// `registered` additionally remembers that the session got that far, so the
/// reconnect loop can reset its backoff even when the session later dies on a
/// keepalive failure (an `Err`).
#[derive(Default)]
struct LinkState {
    connected: std::sync::atomic::AtomicBool,
    registered: std::sync::atomic::AtomicBool,
}

impl LinkState {
    const fn new() -> Self {
        Self {
            connected: std::sync::atomic::AtomicBool::new(false),
            registered: std::sync::atomic::AtomicBool::new(false),
        }
    }
    fn observe(&self, msg: &CoordinatorMsg) {
        if matches!(msg.payload, Some(coordinator_msg::Payload::Registered(_))) {
            self.connected
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.registered
                .store(true, std::sync::atomic::Ordering::Relaxed);
            tracing::info!("connected to the coordinator");
        }
    }
    fn closed(&self) {
        self.connected
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }
    /// Whether the session that just ended saw `Registered`; clears the mark.
    fn take_registered(&self) -> bool {
        self.registered
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    }
    #[cfg(test)]
    fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Relaxed)
    }
}

static LINK: LinkState = LinkState::new();

/// Clears `LINK`'s connected flag when the session future ends or is dropped.
struct ClosedOnDrop;

impl Drop for ClosedOnDrop {
    fn drop(&mut self) {
        LINK.closed();
    }
}

#[cfg(test)]
mod link_state_tests {
    use super::*;

    fn registered() -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::Registered(Default::default())),
        }
    }

    #[test]
    fn connected_only_after_registered() {
        let s = LinkState::default();
        assert!(!s.is_connected());
        s.observe(&CoordinatorMsg { payload: None });
        assert!(
            !s.is_connected(),
            "stream open / other frames are not Registered"
        );
        assert!(!s.take_registered());
        s.observe(&registered());
        assert!(s.is_connected());
        s.closed();
        assert!(!s.is_connected());
        assert!(s.take_registered(), "closing must not forget Registered");
        assert!(!s.take_registered(), "take clears the mark");
    }

    #[test]
    fn dropping_the_guard_clears_connected() {
        LINK.observe(&registered());
        assert!(LINK.is_connected());
        drop(ClosedOnDrop);
        assert!(!LINK.is_connected());
        LINK.take_registered();
    }
}

async fn connect_once(
    cfg: &Config,
    inbox_rx: SharedInboxRx,
    turns: Arc<TurnTargets>,
    outgoing_tx: mpsc::Sender<Vec<IrcLine>>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let credential = read_secret_file(&cfg.credential_file, "channel credential")?;
    let channel = coordinator_endpoint(&cfg.coordinator_addr)?
        .connect()
        .await?;
    let mut client = ChannelServiceClient::new(channel);

    let register = cfg.register();
    let outbound = async_stream::stream! {
        yield ChannelMsg { payload: Some(channel_msg::Payload::Register(register)) };
        let mut rx = inbox_rx.lock().await;
        while let Some(inbound) = rx.recv().await {
            yield ChannelMsg { payload: Some(channel_msg::Payload::Inbound(inbound)) };
        }
    };

    let mut req = Request::new(outbound);
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential.as_str())?);

    let mut inbound = client.session(req).await?.into_inner();
    let _closed = ClosedOnDrop;
    while let Some(msg) = inbound.message().await? {
        LINK.observe(&msg);
        dispatch(msg, &turns, &outgoing_tx).await;
    }
    Ok(())
}

const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const MAX_AUTH_BACKOFF: Duration = Duration::from_secs(2);

/// Identical contract to channel-matrix's function of the same name.
fn backoff_step(
    outcome: &Result<(), Box<dyn std::error::Error + Send + Sync>>,
    backoff: Duration,
    registered: bool,
) -> (Duration, Duration) {
    let delay = match outcome {
        // A session that got as far as `Registered` was healthy, however it
        // ended (clean close or keepalive failure): start over from the floor.
        _ if registered => MIN_BACKOFF,
        Ok(()) => MIN_BACKOFF,
        Err(e)
            if e.downcast_ref::<tonic::Status>()
                .is_some_and(|s| s.code() == tonic::Code::Unauthenticated) =>
        {
            backoff.min(MAX_AUTH_BACKOFF)
        }
        Err(_) => backoff,
    };
    (delay, (delay * 2).min(MAX_BACKOFF))
}

async fn run_channel_link(
    cfg: Config,
    inbox_rx: mpsc::Receiver<Inbound>,
    turns: Arc<TurnTargets>,
    outgoing_tx: mpsc::Sender<Vec<IrcLine>>,
) {
    let inbox_rx: SharedInboxRx = Arc::new(tokio::sync::Mutex::new(inbox_rx));
    let mut backoff = MIN_BACKOFF;
    loop {
        let outcome =
            connect_once(&cfg, inbox_rx.clone(), turns.clone(), outgoing_tx.clone()).await;
        if let Err(e) = &outcome {
            tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
        }
        let registered = LINK.take_registered();
        let (delay, next) = backoff_step(&outcome, backoff, registered);
        tokio::time::sleep(delay).await;
        backoff = next;
    }
}

#[tokio::main]
async fn main() {
    // PID 1 gets no default SIGTERM action: exit promptly (0) instead of
    // making the kubelet wait out the grace period. Test vehicle, so no drain.
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install SIGINT handler");
        tokio::spawn(async move {
            tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
            std::process::exit(0);
        });
    }
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();

    // ponytail: test-only seams so neither the 60s keepalive (I9) nor the
    // 5-minute token-rejected backoff (I15) forces an integration test to
    // run that long; unset in production, where the real defaults apply.
    let ping_interval = std::env::var("KUBECLAW_IRC_PING_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(IRC_PING_INTERVAL);
    // The dead-connection bound defaults to 3x the ping interval (see
    // irc_connection_once's doc comment) but is independently overridable,
    // so a test can pin it directly instead of only indirectly through the
    // ping interval.
    let idle_bound = std::env::var("KUBECLAW_IRC_DEAD_CONNECTION_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| ping_interval.saturating_mul(3));
    let token_rejected_backoff = std::env::var("KUBECLAW_IRC_TOKEN_REJECTED_BACKOFF_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map(Duration::from_millis)
        .unwrap_or(TOKEN_REJECTED_BACKOFF);

    let (inbox_tx, inbox_rx) = mpsc::channel::<Inbound>(256);
    let (outgoing_tx, outgoing_rx) = mpsc::channel::<Vec<IrcLine>>(256);
    let turns = Arc::new(TurnTargets::default());

    tokio::spawn(run_irc_link(
        cfg.clone(),
        inbox_tx,
        outgoing_rx,
        ping_interval,
        idle_bound,
        token_rejected_backoff,
    ));

    println!(
        "KUBECLAW_CHANNEL_IRC_STARTED instance_id={}",
        cfg.instance_id
    );
    tracing::info!(instance_id = %cfg.instance_id, "irc channel adapter starting");

    run_channel_link(cfg, inbox_rx, turns, outgoing_tx).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> Config {
        Config {
            coordinator_addr: "http://coordinator:9000".to_string(),
            instance_id: "irc-test".to_string(),
            credential_file: "/dev/null".to_string(),
            broker_connect_addr: "127.0.0.1:1".to_string(),
            broker_token_file: "/dev/null".to_string(),
            irc_target: "ergo.example:6697".to_string(),
            server_name: "ergo.example".to_string(),
            ca_file: None,
            nick: "kubeclaw".to_string(),
            account: "kubeclaw".to_string(),
            password_file: "/dev/null".to_string(),
            channels: vec!["#kubeclaw".to_string()],
        }
    }

    // ---- Register ----

    #[test]
    fn register_declares_every_feature_false_and_the_4096_byte_ceiling() {
        let register = test_cfg().register();
        let features = register.features.expect("features must be set");
        assert!(!features.streaming, "I13: streaming false");
        assert!(!features.attachments, "I13: attachments false");
        assert!(!features.threads, "I13: threads false");
        assert!(!features.reactions, "I13: reactions false");
        assert_eq!(features.max_message_bytes, 4096, "I13: 4096-byte ceiling");
        assert_eq!(register.channel_type, "irc");
    }

    // ---- TurnTargets (identical contract to channel-matrix's TurnRooms) ----

    #[test]
    fn target_for_returns_the_target_recorded_by_its_own_turn_id_not_send_order() {
        let turns = TurnTargets::default();
        turns.record_start("turn-b".to_string(), "chan:#b".to_string());
        turns.record_start("turn-a".to_string(), "chan:#a".to_string());
        assert_eq!(turns.target_for("turn-a"), Some("chan:#a".to_string()));
        assert_eq!(turns.target_for("turn-b"), Some("chan:#b".to_string()));
    }

    #[test]
    fn a_redelivered_start_does_not_overwrite_the_original_binding() {
        let turns = TurnTargets::default();
        turns.record_start("turn-1".to_string(), "chan:#a".to_string());
        turns.record_start("turn-1".to_string(), "chan:#different".to_string());
        assert_eq!(turns.target_for("turn-1"), Some("chan:#a".to_string()));
    }

    #[test]
    fn an_unknown_turn_returns_none_control_a_known_one_resolves() {
        let turns = TurnTargets::default();
        assert_eq!(turns.target_for("turn-never-started"), None);
        turns.record_start("turn-known".to_string(), "chan:#k".to_string());
        assert_eq!(turns.target_for("turn-known"), Some("chan:#k".to_string()));
    }

    #[test]
    fn the_oldest_binding_is_evicted_once_the_cap_is_exceeded_the_newest_still_resolves() {
        let turns = TurnTargets::default();
        for i in 0..=BOUND_TURNS_CAP {
            turns.record_start(format!("turn-{i}"), format!("chan:#{i}"));
        }
        assert_eq!(turns.target_for("turn-0"), None);
        assert_eq!(
            turns.target_for(&format!("turn-{BOUND_TURNS_CAP}")),
            Some(format!("chan:#{BOUND_TURNS_CAP}"))
        );
    }

    // ---- dispatch: OutboundEnd -> reply_lines -> outgoing_tx, no suppression ----

    fn outbound_start(turn_id: &str, conversation_ref: &str) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundStart(
                kubeclaw_proto::channel::OutboundStart {
                    turn_id: turn_id.to_string(),
                    conversation_ref: conversation_ref.to_string(),
                    ..Default::default()
                },
            )),
        }
    }

    fn outbound_end(
        turn_id: &str,
        text: &str,
        error: Option<kubeclaw_proto::channel::Error>,
    ) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: turn_id.to_string(),
                    text: text.to_string(),
                    attachments: vec![],
                    error,
                    ..Default::default()
                },
            )),
        }
    }

    #[tokio::test]
    async fn a_normal_end_produces_a_privmsg_to_the_recorded_target() {
        let turns = TurnTargets::default();
        let (tx, mut rx) = mpsc::channel(4);
        dispatch(outbound_start("t1", "chan:#kubeclaw"), &turns, &tx).await;
        dispatch(outbound_end("t1", "hello back", None), &turns, &tx).await;

        let lines = rx.try_recv().expect("a reply must have been sent");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].command, "PRIVMSG");
        assert_eq!(lines[0].params, vec!["#kubeclaw", "hello back"]);
    }

    #[tokio::test]
    async fn an_errored_end_in_a_channel_still_posts_the_fixed_error_text_control_no_suppression() {
        // I6 (trimmed 2026-09-26): there is no in-channel suppression --
        // a turn error is posted back exactly like a normal reply, only
        // the text differs.
        let turns = TurnTargets::default();
        let (tx, mut rx) = mpsc::channel(4);
        dispatch(outbound_start("t1", "chan:#kubeclaw"), &turns, &tx).await;
        dispatch(
            outbound_end(
                "t1",
                "irrelevant",
                Some(kubeclaw_proto::channel::Error {
                    code: "boom".to_string(),
                    message: "stack trace or secret-shaped detail".to_string(),
                }),
            ),
            &turns,
            &tx,
        )
        .await;

        let lines = rx.try_recv().expect("an error reply must still be sent");
        assert_eq!(lines.len(), 1);
        assert!(!lines[0].params[1].contains("stack trace"));
        assert!(lines[0].params[1].contains("something went wrong"));
    }

    #[tokio::test]
    async fn an_end_with_no_preceding_start_is_dropped_never_sent_anywhere() {
        let turns = TurnTargets::default();
        let (tx, mut rx) = mpsc::channel(4);
        dispatch(
            outbound_end("turn-orphan", "should never be sent", None),
            &turns,
            &tx,
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "no OutboundStart means nowhere to send a reply"
        );
    }

    // ---- reconnect backoff (identical contract to channel-matrix) ----

    fn failed(status: tonic::Status) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err(Box::new(status))
    }

    #[test]
    fn a_rejected_credential_waits_at_most_the_short_ceiling_not_the_generic_one() {
        let long = Duration::from_secs(16);
        assert_eq!(
            backoff_step(&failed(tonic::Status::unavailable("x")), long, false).0,
            long
        );
        assert_eq!(
            backoff_step(&failed(tonic::Status::unauthenticated("x")), long, false).0,
            MAX_AUTH_BACKOFF
        );
    }

    #[test]
    fn a_clean_close_resets_the_backoff() {
        assert_eq!(backoff_step(&Ok(()), MAX_BACKOFF, false).0, MIN_BACKOFF);
    }

    #[test]
    fn a_session_that_registered_resets_the_backoff_even_if_it_then_errored() {
        let (delay, next) = backoff_step(
            &failed(tonic::Status::unavailable("keepalive")),
            MAX_BACKOFF,
            true,
        );
        assert_eq!(delay, MIN_BACKOFF);
        assert_eq!(next, MIN_BACKOFF * 2);
        // Control: the same error without Registered keeps growing.
        assert_eq!(
            backoff_step(&failed(tonic::Status::unavailable("x")), MAX_BACKOFF, false).0,
            MAX_BACKOFF
        );
    }

    #[test]
    fn other_failures_keep_the_doubling_schedule_up_to_30s() {
        let mut backoff = MIN_BACKOFF;
        let mut delays = Vec::new();
        for _ in 0..8 {
            let (delay, next) =
                backoff_step(&failed(tonic::Status::unavailable("x")), backoff, false);
            delays.push(delay.as_millis() as u64);
            backoff = next;
        }
        assert_eq!(delays, [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]);
    }

    // ---- rejected_error downcasts back to TunnelTokenRejected ----

    #[test]
    fn rejected_error_downcasts_back_to_tunnel_token_rejected() {
        let err = rejected_error(TunnelTokenRejected);
        assert!(err.downcast_ref::<TunnelTokenRejected>().is_some());
        assert_eq!(
            err.to_string(),
            "tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"
        );
    }

    // ---- irc_backoff_step (I15): token rejection gets its own fixed, capped
    // cadence; every other failure keeps the ordinary doubling schedule;
    // control: a clean close resets to MIN_BACKOFF ----

    #[test]
    fn a_token_rejection_waits_the_fixed_slow_cadence_and_never_grows() {
        let err: anyhow::Result<()> = Err(rejected_error(TunnelTokenRejected));
        let (delay1, next1) = irc_backoff_step(&err, MIN_BACKOFF, TOKEN_REJECTED_BACKOFF);
        assert_eq!(delay1, TOKEN_REJECTED_BACKOFF);
        // The carried-forward backoff is untouched by a token rejection --
        // it neither grows past TOKEN_REJECTED_BACKOFF nor resets.
        assert_eq!(next1, MIN_BACKOFF);
        let (delay2, _) = irc_backoff_step(&err, next1, TOKEN_REJECTED_BACKOFF);
        assert_eq!(delay2, TOKEN_REJECTED_BACKOFF);
    }

    #[test]
    fn a_shorter_injected_token_rejected_backoff_is_honoured() {
        // The parameter (not the bare constant) is what's actually used --
        // this is what lets an integration test pin it far below the real
        // 5 minutes and assert deterministically.
        let err: anyhow::Result<()> = Err(rejected_error(TunnelTokenRejected));
        let short = Duration::from_millis(300);
        let (delay, _) = irc_backoff_step(&err, MIN_BACKOFF, short);
        assert_eq!(delay, short);
    }

    #[test]
    fn an_ordinary_failure_doubles_up_to_the_cap_control_a_token_rejection_does_not() {
        let ordinary: anyhow::Result<()> = Err(anyhow::anyhow!("transient IO error"));
        let mut backoff = MIN_BACKOFF;
        let mut delays = Vec::new();
        for _ in 0..8 {
            let (delay, next) = irc_backoff_step(&ordinary, backoff, TOKEN_REJECTED_BACKOFF);
            delays.push(delay.as_millis() as u64);
            backoff = next;
        }
        assert_eq!(delays, [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]);
    }

    #[test]
    fn a_clean_close_resets_the_irc_backoff() {
        let ok: anyhow::Result<()> = Ok(());
        assert_eq!(
            irc_backoff_step(&ok, MAX_BACKOFF, TOKEN_REJECTED_BACKOFF),
            (MIN_BACKOFF, MIN_BACKOFF)
        );
    }
}
