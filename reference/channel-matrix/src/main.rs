//! `channel-matrix`: the M2d part 1 Matrix channel adapter
//! (`docs/specs/2026-09-23-v2-m2d-matrix.md` §5, decisions M8-M12). A T1
//! channel that long-polls a Matrix homeserver's client-server API
//! (`/sync`) *through the broker* (spec M2 -- this process has no egress of
//! its own), forwards accepted messages to the coordinator over the §6.1
//! gRPC protocol, and posts replies back as `m.room.message`/`m.text`
//! events.
//!
//! Modelled on `reference/channel-web/src/main.rs`: the same `Config`
//! shape, the same Session/Register plumbing, and the identical
//! reconnect/backoff (`backoff_step`, including the `Unauthenticated`
//! short-ceiling case). The one structural difference is *where* Inbound
//! messages come from: channel-web/http derive one per inbound HTTP
//! request; this adapter derives them from its own `/sync` poll loop
//! (`sync_loop`, spawned once, running independently of gRPC
//! reconnects) -- so there is no request handler around to remember which
//! room a later `OutboundEnd` belongs to. `PendingRoomBinder` below is
//! `channel-web`'s `TurnBinder` idiom adapted for that: a room_id is
//! queued when its Inbound is sent, and paired with the first `turn_id` that
//! resolves against it. Unlike `TurnBinder`, a resolved binding is *kept*
//! (bounded, FIFO-evicted) rather than released -- because `send_path`'s
//! `txn = turn_id` (M9) is what makes a redelivered `OutboundEnd` land on
//! the exact same homeserver-side transaction as the first, and that only
//! works if the room_id is still resolvable the second time too.
//!
//! Every Matrix HTTP call (`/sync`, `/join`, `/send`) goes through the
//! broker's `matrix-client` catalog entry, authenticated with this
//! workload's own capability token (`broker_token_file`, read fresh on
//! every call -- same reasoning as channel-web's `read_broker_token`: env
//! leaks to `ps`/crash dumps, and a rotated Secret volume must take effect
//! without a restart). The broker stamps the bot's own Matrix access token
//! in; this process never holds it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tonic::metadata::MetadataValue;
use tonic::transport::Channel as TonicChannel;
use tonic::Request;

use kubeclaw_channel_matrix::{
    encrypted_rooms, invites_to_accept, messages_from_sync, send_path, to_inbound,
    BACKLOG_EVENTS_PER_ROOM,
};
use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, ChannelMsg,
    CoordinatorMsg, Error as ProtoError, Features, Inbound, Register,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

/// Fixed, short reply sent in place of the real turn text when an
/// `OutboundEnd` carries an error (spec §5) -- never the error detail
/// itself, which may not be fit for a room full of humans.
const MATRIX_ERROR_TEXT: &str = "Sorry, something went wrong processing that message.";

// ---------- configuration ----------

#[derive(Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    credential_file: String,
    /// The broker-fronted base URL for the credentialled `matrix-client`
    /// catalog entry (spec M2), e.g.
    /// `http://broker.kubeclaw-e2e.svc.cluster.local:8443/matrix-client`.
    /// Every Matrix client-server path in this file is appended to this.
    broker_matrix_url: String,
    /// Path to the mounted capability token file authorizing this workload
    /// to spend the `matrix-client` catalog credential. See this module's
    /// doc comment for why it's a file, read fresh, not a cached env var.
    broker_token_file: String,
    /// The bot's own mxid, e.g. `@kubeclaw:kubeclaw.example` -- messages it
    /// sent itself are never relayed as Inbound (M12).
    bot_user_id: String,
    /// The homeserver's own server_name, used to filter auto-accepted
    /// invites (M10): only an inviter whose server_name matches this one.
    server_name: String,
    max_message_bytes: u32,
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
            broker_matrix_url: std::env::var("KUBECLAW_BROKER_MATRIX_URL")
                .expect("KUBECLAW_BROKER_MATRIX_URL must be set"),
            broker_token_file: std::env::var("KUBECLAW_BROKER_TOKEN_FILE")
                .expect("KUBECLAW_BROKER_TOKEN_FILE must be set"),
            bot_user_id: std::env::var("MATRIX_BOT_USER_ID")
                .expect("MATRIX_BOT_USER_ID must be set"),
            server_name: std::env::var("MATRIX_SERVER_NAME")
                .expect("MATRIX_SERVER_NAME must be set"),
            max_message_bytes: 65_536,
        }
    }

    /// Spec §5: `streaming: false` (replies are final-text-only, M9),
    /// `threads: false` (M8: `conversation_ref` is the room, there are no
    /// threads), `attachments: false` (out of scope, spec §2).
    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: "matrix".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: self.max_message_bytes,
            }),
        }
    }
}

/// The token is a FILE, not an env var (see this module's doc comment).
/// Read fresh on every call, not cached at startup.
fn read_broker_token(path: &str) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("reading broker capability token at {path}: {e}"))
}

// ---------- Matrix client-server URL building ----------

fn percent_encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// The initial `/sync`: no `since` token, `timeout=0` (don't block -- this
/// is a one-shot catch-up of whatever's already there), and a filter
/// bounding each room's timeline to `BACKLOG_EVENTS_PER_ROOM` (M11).
/// Subsequent syncs are already incremental and need no filter.
fn initial_sync_url(base: &str) -> String {
    let filter = serde_json::json!({"room": {"timeline": {"limit": BACKLOG_EVENTS_PER_ROOM}}});
    format!(
        "{base}/_matrix/client/v3/sync?timeout=0&filter={}",
        percent_encode(&filter.to_string())
    )
}

/// The steady-state long-poll: `since` the last `next_batch`, blocking up
/// to 30s (spec M2: the broker sets no request timeout, so this is safe).
fn next_sync_url(base: &str, since: &str) -> String {
    format!(
        "{base}/_matrix/client/v3/sync?since={}&timeout=30000",
        percent_encode(since)
    )
}

fn join_url(base: &str, room_id: &str) -> String {
    format!(
        "{base}/_matrix/client/v3/rooms/{}/join",
        percent_encode(room_id)
    )
}

/// Spec §5: an `OutboundEnd` that carries an error sends the fixed
/// `MATRIX_ERROR_TEXT` instead of its (possibly-empty, possibly internal)
/// `text` field -- never the error detail itself.
fn reply_text_for(text: &str, error: Option<&ProtoError>) -> String {
    match error {
        Some(_) => MATRIX_ERROR_TEXT.to_string(),
        None => text.to_string(),
    }
}

// ---------- turn -> room correlation ----------

/// Bound on how many resolved `turn_id -> room_id` bindings are kept. Not a
/// TTL -- a plain FIFO cap, same shape as `channel-web`'s
/// `IdempotencyCache` eviction. Generous relative to how many turns could
/// plausibly be in flight or freshly completed at once; a binding evicted
/// this way just means a very late redelivery gets logged and dropped
/// rather than mis-sent, which is the safe failure mode.
const BOUND_TURNS_CAP: usize = 1024;

/// `channel-web`'s `TurnBinder` idiom, adapted: binds a `turn_id` to the
/// `room_id` (conversation_ref) of the Inbound that produced it, in FIFO
/// order of arrival. Unlike `TurnBinder`, a resolved binding is *not*
/// released after first use -- see this module's doc comment for why a
/// redelivered `OutboundEnd` must still resolve to the same room.
#[derive(Default)]
struct PendingRoomBinder {
    waiting: Mutex<VecDeque<String>>,
    bound: Mutex<HashMap<String, String>>,
    order: Mutex<VecDeque<String>>,
}

impl PendingRoomBinder {
    fn register_waiter(&self, room_id: String) {
        self.waiting.lock().unwrap().push_back(room_id);
    }

    fn resolve(&self, turn_id: &str) -> Option<String> {
        let mut bound = self.bound.lock().unwrap();
        if let Some(room) = bound.get(turn_id) {
            return Some(room.clone());
        }
        let room = self.waiting.lock().unwrap().pop_front()?;
        bound.insert(turn_id.to_string(), room.clone());
        let mut order = self.order.lock().unwrap();
        order.push_back(turn_id.to_string());
        if order.len() > BOUND_TURNS_CAP {
            if let Some(old) = order.pop_front() {
                bound.remove(&old);
            }
        }
        Some(room)
    }
}

// ---------- the /sync loop ----------

/// Bound on the retry delay after a failed `/sync`, `/join` request, or a
/// malformed response -- fixed, not exponential: unlike the gRPC link's
/// `backoff_step` (which must not hot-loop against a genuinely rejected
/// credential), a `/sync` failure is almost always transient network noise
/// against a homeserver that's still there, so a short fixed pause is
/// enough and keeps latency low when it recovers immediately.
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(2);

/// Runs forever: the initial bounded-backlog `/sync`, then `since`-based
/// long-polling (spec §5). Accepted messages become `Inbound`s on
/// `outbox_tx`; each one first registers its room with `rooms` so the
/// eventual `OutboundEnd` reply can find its way back to the right room
/// (see `PendingRoomBinder`'s doc comment). Runs independently of the gRPC
/// link's own reconnect loop -- a dropped coordinator connection does not
/// pause this loop, matching M11's "stateless" framing (the `since` token
/// is this loop's only memory, held here, never persisted).
async fn sync_loop(
    cfg: Config,
    http: reqwest::Client,
    outbox_tx: mpsc::Sender<Inbound>,
    rooms: Arc<PendingRoomBinder>,
) {
    let mut since: Option<String> = None;
    loop {
        let url = match &since {
            None => initial_sync_url(&cfg.broker_matrix_url),
            Some(s) => next_sync_url(&cfg.broker_matrix_url, s),
        };

        let body = match fetch_sync(&http, &url, &cfg.broker_token_file).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(error = %e, "matrix /sync failed, retrying");
                tokio::time::sleep(SYNC_RETRY_DELAY).await;
                continue;
            }
        };

        for room_id in encrypted_rooms(&body) {
            tracing::warn!(room_id = %room_id, "refusing encrypted room (E2EE is out of scope, spec M10)");
        }

        for room_id in invites_to_accept(&body, &cfg.server_name) {
            match join_room(
                &http,
                &cfg.broker_matrix_url,
                &cfg.broker_token_file,
                &room_id,
            )
            .await
            {
                Ok(()) => tracing::info!(room_id = %room_id, "joined invited room"),
                Err(e) => {
                    tracing::warn!(room_id = %room_id, error = %e, "failed to join invited room")
                }
            }
        }

        for msg in messages_from_sync(&body, &cfg.bot_user_id) {
            rooms.register_waiter(msg.room_id.clone());
            if outbox_tx.send(to_inbound(&msg)).await.is_err() {
                // The receiver only ever drops on process shutdown -- the
                // gRPC link loops forever otherwise.
                return;
            }
        }

        if let Some(next) = body.get("next_batch").and_then(serde_json::Value::as_str) {
            since = Some(next.to_string());
        }
    }
}

async fn fetch_sync(
    http: &reqwest::Client,
    url: &str,
    broker_token_file: &str,
) -> anyhow::Result<serde_json::Value> {
    let token = read_broker_token(broker_token_file)?;
    let resp = http
        .get(url)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("sync request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("sync endpoint returned status {status}");
    }
    resp.json()
        .await
        .map_err(|e| anyhow::anyhow!("sync response was not valid JSON: {e}"))
}

async fn join_room(
    http: &reqwest::Client,
    broker_matrix_url: &str,
    broker_token_file: &str,
    room_id: &str,
) -> anyhow::Result<()> {
    let token = read_broker_token(broker_token_file)?;
    let resp = http
        .post(join_url(broker_matrix_url, room_id))
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("join request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("join endpoint returned status {status}");
    }
    Ok(())
}

/// `PUT send_path(room_id, txn_id)` (M9: `txn = turn_id`) with
/// `{"msgtype":"m.text","body":text}`.
async fn send_reply(
    http: &reqwest::Client,
    broker_matrix_url: &str,
    broker_token_file: &str,
    room_id: &str,
    txn_id: &str,
    text: &str,
) -> anyhow::Result<()> {
    let token = read_broker_token(broker_token_file)?;
    let url = format!("{broker_matrix_url}{}", send_path(room_id, txn_id));
    let resp = http
        .put(&url)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&serde_json::json!({"msgtype": "m.text", "body": text}))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("send request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("send endpoint returned status {status}");
    }
    Ok(())
}

// ---------- coordinator link ----------

async fn dispatch(
    msg: CoordinatorMsg,
    rooms: &PendingRoomBinder,
    cfg: &Config,
    http: &reqwest::Client,
) {
    match msg.payload {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            let Some(room_id) = rooms.resolve(&e.turn_id) else {
                tracing::warn!(
                    turn_id = %e.turn_id,
                    "OutboundEnd for a turn with no known room (no matching Inbound was ever sent); dropping"
                );
                return;
            };
            let text = reply_text_for(&e.text, e.error.as_ref());
            if let Err(err) = send_reply(
                http,
                &cfg.broker_matrix_url,
                &cfg.broker_token_file,
                &room_id,
                &e.turn_id,
                &text,
            )
            .await
            {
                tracing::warn!(room_id = %room_id, turn_id = %e.turn_id, error = %err, "failed to send matrix reply");
            }
        }
        // This adapter declares streaming: false and threads: false at
        // Register (spec §5) -- the coordinator never sends
        // OutboundStart/OutboundChunk to a non-streaming adapter, and
        // Presence has no Matrix typing-indicator surface this adapter
        // implements (out of scope, spec §2).
        Some(coordinator_msg::Payload::OutboundStart(_))
        | Some(coordinator_msg::Payload::OutboundChunk(_))
        | Some(coordinator_msg::Payload::Presence(_))
        | None => {}
    }
}

type SharedOutboxRx = Arc<tokio::sync::Mutex<mpsc::Receiver<Inbound>>>;

async fn connect_once(
    cfg: &Config,
    outbox_rx: SharedOutboxRx,
    rooms: Arc<PendingRoomBinder>,
    http: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let credential = std::fs::read_to_string(&cfg.credential_file)?
        .trim()
        .to_string();

    let channel = TonicChannel::from_shared(cfg.coordinator_addr.clone())?
        .connect()
        .await?;
    let mut client = ChannelServiceClient::new(channel);

    let register = cfg.register();
    let outbound = async_stream::stream! {
        yield ChannelMsg { payload: Some(channel_msg::Payload::Register(register)) };
        let mut rx = outbox_rx.lock().await;
        while let Some(inbound) = rx.recv().await {
            yield ChannelMsg { payload: Some(channel_msg::Payload::Inbound(inbound)) };
        }
    };

    let mut req = Request::new(outbound);
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential.as_str())?);

    let mut inbound = client.session(req).await?.into_inner();
    while let Some(msg) = inbound.message().await? {
        dispatch(msg, &rooms, cfg, &http).await;
    }
    Ok(())
}

async fn run_channel_link(
    cfg: Config,
    outbox_rx: mpsc::Receiver<Inbound>,
    rooms: Arc<PendingRoomBinder>,
    http: reqwest::Client,
) {
    let outbox_rx: SharedOutboxRx = Arc::new(tokio::sync::Mutex::new(outbox_rx));
    let mut backoff = MIN_BACKOFF;
    loop {
        let outcome = connect_once(&cfg, outbox_rx.clone(), rooms.clone(), http.clone()).await;
        if let Err(e) = &outcome {
            tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
        }
        let (delay, next) = backoff_step(&outcome, backoff);
        tokio::time::sleep(delay).await;
        backoff = next;
    }
}

const MIN_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Ceiling for a rejected credential -- identical reasoning to
/// `reference/channel-web`'s constant of the same name: the coordinator
/// answers a mismatch with `Unauthenticated` rather than a clean close, so
/// this must back off instead of hot-looping, but the usual cause (a Secret
/// the kubelet hasn't re-synced yet) resolves in seconds, and
/// `connect_once` re-reads the credential file every attempt.
const MAX_AUTH_BACKOFF: Duration = Duration::from_secs(2);

/// Returns (how long to sleep now, the backoff to carry into the next
/// attempt). Identical to `reference/channel-web`'s function of the same
/// name -- the gRPC reconnect contract does not vary by adapter.
fn backoff_step(
    outcome: &Result<(), Box<dyn std::error::Error + Send + Sync>>,
    backoff: Duration,
) -> (Duration, Duration) {
    let delay = match outcome {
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

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let cfg = Config::from_env();

    let (outbox_tx, outbox_rx) = mpsc::channel::<Inbound>(256);
    let rooms = Arc::new(PendingRoomBinder::default());

    // One generous timeout covers every call this process makes: `/join`
    // and `/send` are quick, but the steady-state `/sync` deliberately
    // long-polls up to 30s (spec M2), so this must comfortably exceed that
    // rather than being tuned per-call.
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build");

    tokio::spawn(sync_loop(
        cfg.clone(),
        http.clone(),
        outbox_tx,
        rooms.clone(),
    ));

    // Printed once, before the link ever attempts a connection, purely as
    // a startup-liveness marker a supervising test can watch for --
    // mirrors reference/channel-web's KUBECLAW_HTTP_BOUND convention, but
    // this adapter has no bound address to report (it serves no HTTP
    // surface of its own).
    println!(
        "KUBECLAW_CHANNEL_MATRIX_STARTED instance_id={}",
        cfg.instance_id
    );
    tracing::info!(instance_id = %cfg.instance_id, "matrix channel adapter starting");

    run_channel_link(cfg, outbox_rx, rooms, http).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg(broker_matrix_url: String) -> Config {
        Config {
            coordinator_addr: "http://coordinator:9000".to_string(),
            instance_id: "matrix-test".to_string(),
            credential_file: "/dev/null".to_string(),
            broker_matrix_url,
            broker_token_file: "/dev/null".to_string(),
            bot_user_id: "@bot:kubeclaw.example".to_string(),
            server_name: "kubeclaw.example".to_string(),
            max_message_bytes: 65_536,
        }
    }

    // ---- Register ----

    #[test]
    fn register_declares_no_streaming_threads_or_attachments() {
        let cfg = test_cfg("http://broker/matrix-client".to_string());
        let register = cfg.register();
        let features = register.features.expect("features must be set");
        assert!(!features.streaming, "spec §5: streaming: false");
        assert!(!features.threads, "spec M8: no threads");
        assert!(!features.attachments, "spec §2: attachments out of scope");
        assert_eq!(register.channel_type, "matrix");
    }

    // ---- URL building ----

    #[test]
    fn initial_sync_url_carries_timeout_zero_and_the_backlog_limit_filter() {
        let url = initial_sync_url("http://broker/matrix-client");
        assert!(url.starts_with("http://broker/matrix-client/_matrix/client/v3/sync?"));
        assert!(url.contains("timeout=0"));
        // The filter is percent-encoded JSON; assert on its decoded form
        // rather than a literal substring match on encoding details.
        let (_, query) = url.split_once('?').unwrap();
        let filter_encoded = query.split("filter=").nth(1).expect("filter param present");
        let filter_json = percent_encoding::percent_decode_str(filter_encoded)
            .decode_utf8()
            .unwrap();
        let filter: serde_json::Value = serde_json::from_str(&filter_json).unwrap();
        assert_eq!(filter["room"]["timeline"]["limit"], BACKLOG_EVENTS_PER_ROOM);
    }

    #[test]
    fn next_sync_url_carries_since_and_a_long_poll_timeout() {
        let url = next_sync_url("http://broker/matrix-client", "s123");
        assert_eq!(
            url,
            "http://broker/matrix-client/_matrix/client/v3/sync?since=s123&timeout=30000"
        );
    }

    #[test]
    fn join_url_percent_encodes_the_room_id() {
        assert_eq!(
            join_url("http://broker/matrix-client", "!room:server"),
            "http://broker/matrix-client/_matrix/client/v3/rooms/%21room%3Aserver/join"
        );
    }

    // ---- reply text ----

    #[test]
    fn a_successful_end_sends_its_own_text_an_errored_end_sends_the_fixed_text() {
        assert_eq!(reply_text_for("the real reply", None), "the real reply");
        assert_eq!(
            reply_text_for(
                "the real reply",
                Some(&ProtoError {
                    code: "boom".into(),
                    message: "detail".into()
                })
            ),
            MATRIX_ERROR_TEXT
        );
        // The claim under test, stated positively: the error's own detail
        // never leaks into the room.
        let text = reply_text_for(
            "irrelevant",
            Some(&ProtoError {
                code: "internal".into(),
                message: "stack trace or secret-shaped detail".into(),
            }),
        );
        assert!(!text.contains("stack trace"));
    }

    // ---- PendingRoomBinder ----

    #[test]
    fn resolve_binds_the_first_waiting_room_in_fifo_order() {
        let binder = PendingRoomBinder::default();
        binder.register_waiter("!room-a:s".to_string());
        binder.register_waiter("!room-b:s".to_string());
        assert_eq!(binder.resolve("turn-1"), Some("!room-a:s".to_string()));
        assert_eq!(binder.resolve("turn-2"), Some("!room-b:s".to_string()));
    }

    #[test]
    fn a_redelivered_end_resolves_to_the_same_room_not_a_fresh_one() {
        let binder = PendingRoomBinder::default();
        binder.register_waiter("!room-a:s".to_string());
        binder.register_waiter("!room-b:s".to_string());

        // First resolution of turn-1 consumes room-a.
        assert_eq!(binder.resolve("turn-1"), Some("!room-a:s".to_string()));
        // A redelivery of the SAME turn_id (spec M9: gRPC at-least-once
        // delivery may resend OutboundEnd) must resolve to the same room
        // again, not silently fail and not steal room-b.
        assert_eq!(binder.resolve("turn-1"), Some("!room-a:s".to_string()));
        assert_eq!(binder.resolve("turn-1"), Some("!room-a:s".to_string()));
        // Positive control: room-b is still there for its own turn, proving
        // the repeated resolves above didn't consume it.
        assert_eq!(binder.resolve("turn-2"), Some("!room-b:s".to_string()));
    }

    #[test]
    fn resolve_with_nothing_waiting_returns_none() {
        let binder = PendingRoomBinder::default();
        assert_eq!(binder.resolve("turn-orphan"), None);
    }

    // ---- reconnect backoff (identical contract to reference/channel-web) ----

    fn failed(status: tonic::Status) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err(Box::new(status))
    }

    #[test]
    fn a_rejected_credential_waits_at_most_the_short_ceiling_not_the_generic_one() {
        let long = Duration::from_secs(16);
        assert_eq!(
            backoff_step(&failed(tonic::Status::unavailable("x")), long).0,
            long
        );
        assert_eq!(
            backoff_step(&failed(tonic::Status::unauthenticated("x")), long).0,
            MAX_AUTH_BACKOFF
        );
    }

    fn delays(outcome: fn() -> Result<(), Box<dyn std::error::Error + Send + Sync>>) -> Vec<u64> {
        let mut backoff = MIN_BACKOFF;
        (0..8)
            .map(|_| {
                let (delay, next) = backoff_step(&outcome(), backoff);
                backoff = next;
                delay.as_millis() as u64
            })
            .collect()
    }

    #[test]
    fn a_rejected_credential_still_backs_off_rather_than_hot_looping() {
        assert_eq!(
            delays(|| failed(tonic::Status::unauthenticated("x"))),
            [500, 1000, 2000, 2000, 2000, 2000, 2000, 2000]
        );
    }

    #[test]
    fn other_failures_keep_the_doubling_schedule_up_to_30s() {
        assert_eq!(
            delays(|| failed(tonic::Status::unavailable("x"))),
            [500, 1000, 2000, 4000, 8000, 16000, 30000, 30000]
        );
    }

    #[test]
    fn a_clean_close_resets_the_backoff() {
        assert_eq!(backoff_step(&Ok(()), MAX_BACKOFF).0, MIN_BACKOFF);
    }

    // ---- broker HTTP calls ----

    #[tokio::test]
    async fn send_reply_puts_to_send_path_with_the_capability_token_and_body() {
        let server = wiremock::MockServer::start().await;
        let expected_path = format!(
            "/matrix-client{}",
            kubeclaw_channel_matrix::send_path("!r:s", "turn-1")
        );
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(&expected_path))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"event_id": "$sent"})),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "cap-token").unwrap();

        let http = reqwest::Client::new();
        send_reply(
            &http,
            &format!("{}/matrix-client", server.uri()),
            token_path.to_str().unwrap(),
            "!r:s",
            "turn-1",
            "hello back",
        )
        .await
        .expect("send_reply should succeed");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0]
                .headers
                .get("x-kubeclaw-token")
                .map(|v| v.to_str().unwrap()),
            Some("cap-token")
        );
        let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(body["msgtype"], "m.text");
        assert_eq!(body["body"], "hello back");
    }
}
