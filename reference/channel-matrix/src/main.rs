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
//! (`sync_loop`, spawned once, running independently of gRPC reconnects).
//!
//! A reply's `OutboundEnd` carries only a `turn_id`, not the room -- so this
//! adapter needs its own `turn_id -> room_id` map, `TurnRooms`, populated
//! from `OutboundStart`. That relies on real coordinator behaviour, not a
//! guess: `RegistryOutboundSink::send_start`
//! (`crates/coordinator/src/channel/sink.rs`) is called unconditionally for
//! every turn, regardless of what a channel declared for `streaming` at
//! Register -- only `send_chunk` is gated on that flag. (An earlier version
//! of this adapter instead paired each `OutboundEnd` with the *first*
//! still-unresolved room in FIFO send order, on the mistaken assumption
//! that a non-streaming channel never sees `OutboundStart` at all. With two
//! rooms' turns in flight and the coordinator finishing them out of order,
//! that FIFO pairing silently misrouted a reply into the wrong room.)
//! `TurnRooms`'s binding, once made, is *kept* (bounded, FIFO-evicted)
//! rather than released after first use -- `send_path`'s `txn = turn_id`
//! (M9) is what makes a redelivered `OutboundEnd` land on the exact same
//! homeserver-side transaction as the first, and that only works if the
//! room is still resolvable the second time too. An `OutboundEnd` whose
//! `turn_id` was never bound (no preceding `OutboundStart` was ever seen,
//! or its binding was evicted) is logged and dropped -- never sent
//! anywhere, since there is no room to send it to.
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
use tonic::Request;

use kubeclaw_channel_matrix::{
    encrypted_invites, encrypted_rooms, invites_to_accept, is_unsafe_path_segment,
    messages_from_sync, redact_path, redaction_txn_id, send_path, to_inbound,
    BACKLOG_EVENTS_PER_ROOM,
};
use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, ChannelMsg,
    CoordinatorMsg, Error as ProtoError, Features, Inbound, Register,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

/// The `End` error code the coordinator uses for a refused `/secret` command (secret-backends spec §5.2).
const SECRET_REFUSED_CODE: &str = "secret_refused";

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
                // m.room.redaction on a coordinator Redact (secret-backends spec §5.3)
                redaction: true,
                presence: false,
                ..Default::default()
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

/// `None` if `room_id` [`is_unsafe_path_segment`] (fix round 3, item 1: a
/// `..`/`.`/empty room_id -- room ids are homeserver-controlled, from
/// `/sync` -- must never reach a built URL at all, encoding alone is not
/// sufficient; see that function's doc comment). Callers must log and skip,
/// never send, on `None`.
fn join_url(base: &str, room_id: &str) -> Option<String> {
    if is_unsafe_path_segment(room_id) {
        return None;
    }
    Some(format!(
        "{base}/_matrix/client/v3/rooms/{}/join",
        percent_encode(room_id)
    ))
}

/// Same contract as [`join_url`].
fn leave_url(base: &str, room_id: &str) -> Option<String> {
    if is_unsafe_path_segment(room_id) {
        return None;
    }
    Some(format!(
        "{base}/_matrix/client/v3/rooms/{}/leave",
        percent_encode(room_id)
    ))
}

/// Spec §5: an `OutboundEnd` that carries an error sends the fixed
/// `MATRIX_ERROR_TEXT` instead of its (possibly-empty, possibly internal)
/// `text` field -- never the error detail itself.
///
/// One exception: a refused `/secret` command (code `secret_refused`). Its message is coordinator-authored (a fixed string
/// picked by the `/secret` handler, at most a validated service name interpolated, never any part of the user's message, so it
/// cannot contain the pasted value) and short and bounded; the user needs it (a key pasted in a group is told to revoke it at the
/// provider) and the fixed text would hide it.
fn reply_text_for(text: &str, error: Option<&ProtoError>) -> String {
    match error {
        Some(e) if e.code == SECRET_REFUSED_CODE && !e.message.is_empty() => e.message.clone(),
        Some(_) => MATRIX_ERROR_TEXT.to_string(),
        None => text.to_string(),
    }
}

// ---------- turn -> room correlation ----------

/// Bound on how many `turn_id -> room_id` bindings are kept. Not a TTL -- a
/// plain FIFO cap, same shape as `channel-web`'s `IdempotencyCache`
/// eviction. Generous relative to how many turns could plausibly be in
/// flight or freshly completed at once; a binding evicted this way just
/// means a very late redelivery gets logged and dropped rather than
/// mis-sent, which is the safe failure mode.
const BOUND_TURNS_CAP: usize = 1024;

/// Maps `turn_id -> room_id`, populated from `OutboundStart{turn_id,
/// conversation_ref}` and consulted on `OutboundEnd{turn_id}` -- see this
/// module's doc comment for why keying on `turn_id` (never on send order)
/// is required. A binding is kept, not removed, after `OutboundEnd` looks
/// it up: a redelivered `OutboundEnd` for the same `turn_id` must still
/// resolve to the same room.
#[derive(Default)]
struct TurnRooms {
    rooms: Mutex<HashMap<String, String>>,
    order: Mutex<VecDeque<String>>,
}

impl TurnRooms {
    /// Records the room a turn belongs to. A redelivered `OutboundStart`
    /// for a `turn_id` already bound is a no-op -- otherwise a legitimate
    /// resend would burn a second slot of the eviction budget for no
    /// reason.
    fn record_start(&self, turn_id: String, room_id: String) {
        let mut rooms = self.rooms.lock().unwrap();
        if rooms.contains_key(&turn_id) {
            return;
        }
        rooms.insert(turn_id.clone(), room_id);
        let mut order = self.order.lock().unwrap();
        order.push_back(turn_id);
        if order.len() > BOUND_TURNS_CAP {
            if let Some(old) = order.pop_front() {
                rooms.remove(&old);
            }
        }
    }

    /// The room a turn belongs to, or `None` if no `OutboundStart` for this
    /// `turn_id` was ever seen (or its binding has since been evicted).
    fn room_for(&self, turn_id: &str) -> Option<String> {
        self.rooms.lock().unwrap().get(turn_id).cloned()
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
/// `outbox_tx` -- the room each eventual reply belongs to is *not* tracked
/// here; it comes back from the coordinator on `OutboundStart` and is
/// recorded by `dispatch`/`TurnRooms` instead (see this module's doc
/// comment). Runs independently of the gRPC link's own reconnect loop -- a
/// dropped coordinator connection does not pause this loop, matching M11's
/// "stateless" framing (the `since` token is this loop's only memory, held
/// here, never persisted).
async fn sync_loop(cfg: Config, http: reqwest::Client, outbox_tx: mpsc::Sender<Inbound>) {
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

        match handle_sync_response(&cfg, &http, &outbox_tx, &body).await {
            SyncStep::Advance(next_batch) => since = Some(next_batch),
            SyncStep::Retry => {
                // No body logged: a malformed/incomplete sync response is
                // not this process's business to echo verbatim, and a real
                // homeserver's /sync body can be large.
                tracing::warn!(
                    "matrix /sync response carried no usable next_batch; treating it as a \
                     transient failure and retrying without acting on it"
                );
                tokio::time::sleep(SYNC_RETRY_DELAY).await;
            }
            SyncStep::Shutdown => {
                // The outbox receiver only ever drops on process shutdown
                // -- the gRPC link loops forever otherwise.
                return;
            }
        }
    }
}

/// What happened while handling one `/sync` response body.
enum SyncStep {
    /// `next_batch` was a usable string; its rooms and messages (if any)
    /// were processed, and the loop should continue from this token.
    Advance(String),
    /// The response had no string `next_batch` to advance past. Nothing in
    /// the body was processed -- acting on a response the loop can't
    /// advance past risks reprocessing the same events forever, and a
    /// missing `next_batch` is itself evidence the response may be
    /// malformed in other ways too. The caller should back off and retry.
    Retry,
    /// The outbox receiver is gone; the caller should stop looping.
    Shutdown,
}

/// The single per-response decision `sync_loop` needs (extracted so it's
/// unit-testable without the loop's own polling/backoff machinery): does
/// this body have a usable `next_batch`? If not, nothing else in it --
/// not `handle_rooms`'s invite/encryption side effects, not
/// `messages_from_sync`'s `Inbound`s -- is acted on at all.
async fn handle_sync_response(
    cfg: &Config,
    http: &reqwest::Client,
    outbox_tx: &mpsc::Sender<Inbound>,
    body: &serde_json::Value,
) -> SyncStep {
    let Some(next_batch) = body.get("next_batch").and_then(serde_json::Value::as_str) else {
        return SyncStep::Retry;
    };
    let next_batch = next_batch.to_string();

    handle_rooms(cfg, http, body).await;

    for msg in messages_from_sync(body, &cfg.bot_user_id) {
        // e2e observability only (M2d Task 7 fix round 1, quality review
        // Important #2): the adapter has no visibility into whether the
        // coordinator's own dedupe gate (M7, `inbound_seen`) accepts or
        // drops what it forwards here -- this is the only point in this
        // process where "we are about to forward event X" is knowable at
        // all, which a live test needs positive evidence of (e.g. to prove
        // a post-restart initial sync actually replayed a specific event,
        // rather than inferring it from a timed sleep). Event id only,
        // never the message body.
        tracing::info!(event_id = %msg.event_id, room_id = %msg.room_id, "forwarding matrix message to the coordinator");
        if outbox_tx.send(to_inbound(&msg)).await.is_err() {
            return SyncStep::Shutdown;
        }
    }

    SyncStep::Advance(next_batch)
}

/// The invite-join and encrypted-room-refusal side effects of one `/sync`
/// response body (spec §5/M10). Extracted from `sync_loop` so it's directly
/// unit-testable against a wiremock broker, independent of the loop's own
/// polling/outbox machinery.
///
/// An encrypted invite is refused outright (never joined); a room already
/// joined that turns out to carry `m.room.encryption` -- e.g. its
/// encryption only became visible in a later sync than the one that
/// carried its invite, or the room was reconfigured to add it after this
/// adapter joined -- is left, not just logged, so "refuses encrypted
/// rooms" is actually true of every room this bot is a member of, not only
/// true of rooms it never joins in the first place.
async fn handle_rooms(cfg: &Config, http: &reqwest::Client, body: &serde_json::Value) {
    let encrypted_invited: std::collections::HashSet<String> =
        encrypted_invites(body).into_iter().collect();

    for room_id in invites_to_accept(body, &cfg.server_name) {
        if encrypted_invited.contains(&room_id) {
            tracing::warn!(room_id = %room_id, "refusing an encrypted invite (E2EE is out of scope, spec M10)");
            continue;
        }
        match join_room(
            http,
            &cfg.broker_matrix_url,
            &cfg.broker_token_file,
            &room_id,
        )
        .await
        {
            Ok(()) => tracing::info!(room_id = %room_id, "joined invited room"),
            Err(e) => tracing::warn!(room_id = %room_id, error = %e, "failed to join invited room"),
        }
    }

    for room_id in encrypted_rooms(body) {
        tracing::warn!(room_id = %room_id, "leaving an encrypted room (E2EE is out of scope, spec M10)");
        if let Err(e) = leave_room(
            http,
            &cfg.broker_matrix_url,
            &cfg.broker_token_file,
            &room_id,
        )
        .await
        {
            tracing::warn!(room_id = %room_id, error = %e, "failed to leave encrypted room");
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

fn whoami_url(base: &str) -> String {
    format!("{base}/_matrix/client/v3/account/whoami")
}

/// A `fetch_whoami` failure, classified by whether retrying could ever help
/// (fix round 4, item 2 quality review Critical: the previous version
/// treated every failure -- including a 4xx that will never stop being a
/// 4xx -- as transient and retried it forever, with no probe on this pod
/// and the `KUBECLAW_CHANNEL_MATRIX_STARTED` marker only printed AFTER this
/// check, making a permanent misconfiguration an invisible hang).
///
/// `Fatal`: a permanent misconfiguration, never fixed by retrying --
/// any 4xx status (the workload token doesn't authorize `matrix-client`, or
/// the URL/method is simply wrong), a 2xx body that doesn't parse as JSON
/// or lacks a string `user_id` (a homeserver/broker that will keep
/// returning the identical malformed body), or an unreadable token file
/// (a missing/misconfigured mount, not a network blip).
///
/// `Transient`: worth retrying -- a network/transport error, or a 5xx
/// (the broker or homeserver itself is unhealthy right now, which a later
/// attempt may find recovered).
enum WhoamiError {
    Fatal(String),
    Transient(String),
}

async fn fetch_whoami(
    http: &reqwest::Client,
    url: &str,
    broker_token_file: &str,
) -> Result<String, WhoamiError> {
    let token =
        read_broker_token(broker_token_file).map_err(|e| WhoamiError::Fatal(e.to_string()))?;
    let resp = http
        .get(url)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .send()
        .await
        .map_err(|e| WhoamiError::Transient(format!("whoami request failed: {e}")))?;
    let status = resp.status();
    if status.is_client_error() {
        return Err(WhoamiError::Fatal(format!(
            "whoami endpoint returned status {status}"
        )));
    }
    if !status.is_success() {
        return Err(WhoamiError::Transient(format!(
            "whoami endpoint returned status {status}"
        )));
    }
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| WhoamiError::Fatal(format!("whoami response was not valid JSON: {e}")))?;
    body.get("user_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| {
            WhoamiError::Fatal("whoami response missing a string user_id field".to_string())
        })
}

/// The decided outcome of comparing the homeserver's own view of this
/// token's identity (`GET .../account/whoami`) against the configured
/// `MATRIX_BOT_USER_ID`. A wrong `bot_user_id` would never filter the
/// bot's own messages out of `messages_from_sync` (M12), so it relays its
/// own replies back to itself as new inbound turns -- a self-echo loop
/// bounded only by quota (observed in e2e). `verify_bot_identity` never
/// produces `Matches`/`Mismatch` from a merely transient error; only a
/// definite mismatch, or a [`WhoamiError::Fatal`] (surfaced here as
/// `Fatal`), decides a non-`Matches` outcome.
enum IdentityCheck {
    Matches,
    Mismatch { configured: String, actual: String },
    Fatal(String),
}

/// Polls whoami until it produces a decisive answer. A [`WhoamiError::
/// Transient`] (network error or 5xx) is retried every `retry_delay`,
/// forever, never escalated into `Fatal` or `Mismatch` on its own. A
/// [`WhoamiError::Fatal`] (any 4xx, a malformed/incomplete 2xx body, or an
/// unreadable token file) is returned immediately as `IdentityCheck::Fatal`
/// -- exactly one request is ever made for a fatal failure, since retrying
/// it can never produce a different answer. Only a homeserver that actually
/// answers, with a `user_id` different from `cfg.bot_user_id`, decides
/// `Mismatch`. Split out from `main` (which supplies [`SYNC_RETRY_DELAY`])
/// so it's unit-testable without `std::process::exit`.
async fn verify_bot_identity(
    cfg: &Config,
    http: &reqwest::Client,
    retry_delay: Duration,
) -> IdentityCheck {
    let url = whoami_url(&cfg.broker_matrix_url);
    loop {
        match fetch_whoami(http, &url, &cfg.broker_token_file).await {
            Ok(actual) if actual == cfg.bot_user_id => return IdentityCheck::Matches,
            Ok(actual) => {
                return IdentityCheck::Mismatch {
                    configured: cfg.bot_user_id.clone(),
                    actual,
                };
            }
            Err(WhoamiError::Fatal(reason)) => return IdentityCheck::Fatal(reason),
            Err(WhoamiError::Transient(reason)) => {
                tracing::warn!(error = %reason, "matrix whoami check failed, retrying");
                tokio::time::sleep(retry_delay).await;
            }
        }
    }
}

async fn join_room(
    http: &reqwest::Client,
    broker_matrix_url: &str,
    broker_token_file: &str,
    room_id: &str,
) -> anyhow::Result<()> {
    let Some(url) = join_url(broker_matrix_url, room_id) else {
        anyhow::bail!("room_id is empty or a dot-segment; refusing to build a join URL from it");
    };
    let token = read_broker_token(broker_token_file)?;
    let resp = http
        .post(url)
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

async fn leave_room(
    http: &reqwest::Client,
    broker_matrix_url: &str,
    broker_token_file: &str,
    room_id: &str,
) -> anyhow::Result<()> {
    let Some(url) = leave_url(broker_matrix_url, room_id) else {
        anyhow::bail!("room_id is empty or a dot-segment; refusing to build a leave URL from it");
    };
    let token = read_broker_token(broker_token_file)?;
    let resp = http
        .post(url)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&serde_json::json!({}))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("leave request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("leave endpoint returned status {status}");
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
    let Some(path) = send_path(room_id, txn_id) else {
        anyhow::bail!(
            "room_id or txn_id is empty or a dot-segment; refusing to build a send URL from it"
        );
    };
    let token = read_broker_token(broker_token_file)?;
    let url = format!("{broker_matrix_url}{path}");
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

/// `PUT redact_path(room_id, event_id, txn)` with `{"reason": ...}` (secret-backends spec §5.3). Best-effort: the coordinator never
/// gates storage on it and the caller only logs a failure (the bot may lack the room's redact power level). The reason is
/// fixed text; it says nothing about the message.
async fn send_redaction(
    http: &reqwest::Client,
    broker_matrix_url: &str,
    broker_token_file: &str,
    room_id: &str,
    event_id: &str,
) -> anyhow::Result<()> {
    let txn = redaction_txn_id(event_id);
    let Some(path) = redact_path(room_id, event_id, &txn) else {
        anyhow::bail!(
            "room_id or event_id is empty or a dot-segment; refusing to build a redact URL from it"
        );
    };
    let token = read_broker_token(broker_token_file)?;
    let url = format!("{broker_matrix_url}{path}");
    let resp = http
        .put(&url)
        .header(kubeclaw_proto::TOKEN_HEADER, &token)
        .json(&serde_json::json!({"reason": "removed by the assistant"}))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("redact request failed: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("redact endpoint returned status {status}");
    }
    Ok(())
}

async fn dispatch(msg: CoordinatorMsg, rooms: &TurnRooms, cfg: &Config, http: &reqwest::Client) {
    match msg.payload {
        // Sent unconditionally for every turn by the real coordinator
        // (`RegistryOutboundSink::send_start`,
        // `crates/coordinator/src/channel/sink.rs`) regardless of the
        // `streaming` feature this adapter declared -- only `OutboundChunk`
        // is gated on that. This is the sole source of a turn's room.
        Some(coordinator_msg::Payload::OutboundStart(s)) => {
            rooms.record_start(s.turn_id, s.conversation_ref);
        }
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            let Some(room_id) = rooms.room_for(&e.turn_id) else {
                tracing::warn!(
                    turn_id = %e.turn_id,
                    "OutboundEnd for a turn with no known room (no preceding OutboundStart was ever seen, or its binding was evicted); dropping"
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
        // Secret-backends spec §5.3: the coordinator consumed a `/secret` message in this room and asks for it to be removed.
        // `conversation_ref` is the room (this adapter's M8 mapping); `native_message_id` is the event id `to_inbound` sent.
        Some(coordinator_msg::Payload::Redact(r)) => {
            if let Err(err) = send_redaction(
                http,
                &cfg.broker_matrix_url,
                &cfg.broker_token_file,
                &r.conversation_ref,
                &r.native_message_id,
            )
            .await
            {
                tracing::warn!(room_id = %r.conversation_ref, event_id = %r.native_message_id, error = %err, "failed to redact matrix event");
            }
        }
        // This adapter declares threads: false at Register (spec M8:
        // `conversation_ref` is the room, there are no threads), and
        // Presence has no Matrix typing-indicator surface this adapter
        // implements (out of scope, spec §2). OutboundChunk never arrives
        // for a channel that declared streaming: false, but is matched
        // here (rather than folded into the wildcard) precisely because
        // that "never" is a coordinator-side contract, not something this
        // match should silently assume.
        Some(coordinator_msg::Payload::Registered(r)) => {
            tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
        }
        Some(coordinator_msg::Payload::OutboundChunk(_))
        | Some(coordinator_msg::Payload::Presence(_))
        // Approval frames are only sent to adapters that declared Features.approvals; this one does not.
        | Some(coordinator_msg::Payload::ApprovalRequest(_))
        | Some(coordinator_msg::Payload::ApprovalResolved(_))
        | Some(coordinator_msg::Payload::ToolActivityEvent(_))
        | Some(coordinator_msg::Payload::ThinkingDelta(_))
        | None => {}
    }
}

type SharedOutboxRx = Arc<tokio::sync::Mutex<mpsc::Receiver<Inbound>>>;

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
    outbox_rx: SharedOutboxRx,
    rooms: Arc<TurnRooms>,
    http: reqwest::Client,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let credential = std::fs::read_to_string(&cfg.credential_file)?
        .trim()
        .to_string();

    let channel = coordinator_endpoint(&cfg.coordinator_addr)?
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
    // `Session` returning Ok proves nothing: a rejected credential arrives
    // as UNAUTHENTICATED from the first read. Connected = `Registered` seen.
    let _closed = ClosedOnDrop;
    while let Some(msg) = inbound.message().await? {
        LINK.observe(&msg);
        dispatch(msg, &rooms, cfg, &http).await;
    }
    Ok(())
}

async fn run_channel_link(
    cfg: Config,
    outbox_rx: mpsc::Receiver<Inbound>,
    rooms: Arc<TurnRooms>,
    http: reqwest::Client,
) {
    let outbox_rx: SharedOutboxRx = Arc::new(tokio::sync::Mutex::new(outbox_rx));
    let mut backoff = MIN_BACKOFF;
    loop {
        let outcome = connect_once(&cfg, outbox_rx.clone(), rooms.clone(), http.clone()).await;
        if let Err(e) = &outcome {
            tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
        }
        let registered = LINK.take_registered();
        let (delay, next) = backoff_step(&outcome, backoff, registered);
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

    let (outbox_tx, outbox_rx) = mpsc::channel::<Inbound>(256);
    let rooms = Arc::new(TurnRooms::default());

    // One generous timeout covers every call this process makes: `/join`
    // and `/send` are quick, but the steady-state `/sync` deliberately
    // long-polls up to 30s (spec M2), so this must comfortably exceed that
    // rather than being tuned per-call.
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build");

    // Fail fast on a misconfigured MATRIX_BOT_USER_ID, before the sync loop
    // (and therefore messages_from_sync's own-message filter, M12) ever
    // starts -- see verify_bot_identity's doc comment for why a wrong id is
    // dangerous, not just wrong.
    match verify_bot_identity(&cfg, &http, SYNC_RETRY_DELAY).await {
        IdentityCheck::Matches => {}
        IdentityCheck::Mismatch { configured, actual } => {
            tracing::error!(
                configured = %configured,
                actual = %actual,
                "MATRIX_BOT_USER_ID does not match the homeserver's own identity for this \
                 broker-fronted token; refusing to start rather than risk relaying the bot's \
                 own replies back to itself as new inbound turns"
            );
            std::process::exit(1);
        }
        // Never the token itself -- WhoamiError::Fatal's reason strings
        // (status codes, parse errors, a token-file read error) never
        // include it.
        IdentityCheck::Fatal(reason) => {
            tracing::error!(
                reason = %reason,
                "matrix whoami check failed with a permanent error; refusing to start rather \
                 than retry a misconfiguration forever"
            );
            std::process::exit(1);
        }
    }

    tokio::spawn(sync_loop(cfg.clone(), http.clone(), outbox_tx));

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
    use kubeclaw_proto::channel::OutboundEnd;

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
            Some(
                "http://broker/matrix-client/_matrix/client/v3/rooms/%21room%3Aserver/join"
                    .to_string()
            )
        );
    }

    #[test]
    fn join_url_rejects_a_dot_dot_room_id_control_a_normal_room_id_succeeds() {
        assert_eq!(join_url("http://broker/matrix-client", ".."), None);
        // Positive control: an otherwise-identical call with a normal
        // room_id succeeds.
        assert!(join_url("http://broker/matrix-client", "!room:server").is_some());
    }

    #[test]
    fn leave_url_percent_encodes_the_room_id() {
        assert_eq!(
            leave_url("http://broker/matrix-client", "!room:server"),
            Some(
                "http://broker/matrix-client/_matrix/client/v3/rooms/%21room%3Aserver/leave"
                    .to_string()
            )
        );
    }

    #[test]
    fn leave_url_rejects_a_dot_dot_room_id_control_a_normal_room_id_succeeds() {
        assert_eq!(leave_url("http://broker/matrix-client", ".."), None);
        // Positive control: an otherwise-identical call with a normal
        // room_id succeeds.
        assert!(leave_url("http://broker/matrix-client", "!room:server").is_some());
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

    #[test]
    fn a_refused_secret_command_shows_the_coordinators_own_refusal_text() {
        let text = reply_text_for(
            "",
            Some(&ProtoError {
                code: "secret_refused".into(),
                message: "Not stored. You posted in a group conversation.".into(),
            }),
        );
        assert_eq!(text, "Not stored. You posted in a group conversation.");
        // Only that one code is let through: any other code still gets the fixed text.
        let other = reply_text_for(
            "",
            Some(&ProtoError {
                code: "turn_failed".into(),
                message: "Not stored. detail".into(),
            }),
        );
        assert_eq!(other, MATRIX_ERROR_TEXT);
        // An empty message falls back to the fixed text rather than posting an empty reply.
        let empty = reply_text_for(
            "",
            Some(&ProtoError {
                code: "secret_refused".into(),
                message: String::new(),
            }),
        );
        assert_eq!(empty, MATRIX_ERROR_TEXT);
    }

    // ---- TurnRooms ----

    #[test]
    fn room_for_returns_the_room_recorded_by_its_own_turn_id_not_send_order() {
        let rooms = TurnRooms::default();
        // room-b's Start arrives before room-a's -- order must not matter,
        // only the turn_id each was recorded under.
        rooms.record_start("turn-b".to_string(), "!room-b:s".to_string());
        rooms.record_start("turn-a".to_string(), "!room-a:s".to_string());
        assert_eq!(rooms.room_for("turn-a"), Some("!room-a:s".to_string()));
        assert_eq!(rooms.room_for("turn-b"), Some("!room-b:s".to_string()));
    }

    #[test]
    fn a_redelivered_start_does_not_overwrite_the_original_binding() {
        let rooms = TurnRooms::default();
        rooms.record_start("turn-1".to_string(), "!room-a:s".to_string());
        // A redelivered OutboundStart for the same turn_id is a no-op, not
        // a fresh (and possibly different) binding.
        rooms.record_start("turn-1".to_string(), "!room-different:s".to_string());
        assert_eq!(rooms.room_for("turn-1"), Some("!room-a:s".to_string()));
    }

    #[test]
    fn room_for_is_stable_across_repeated_lookups_so_a_redelivered_end_still_finds_it() {
        let rooms = TurnRooms::default();
        rooms.record_start("turn-1".to_string(), "!room-a:s".to_string());
        // A redelivery of the SAME turn_id (spec M9: gRPC at-least-once
        // delivery may resend OutboundEnd) must resolve to the same room
        // again, not silently fail.
        assert_eq!(rooms.room_for("turn-1"), Some("!room-a:s".to_string()));
        assert_eq!(rooms.room_for("turn-1"), Some("!room-a:s".to_string()));
    }

    #[test]
    fn room_for_an_unknown_turn_returns_none() {
        let rooms = TurnRooms::default();
        assert_eq!(rooms.room_for("turn-never-started"), None);
        // Positive control: a turn that WAS started resolves fine.
        rooms.record_start("turn-known".to_string(), "!room:s".to_string());
        assert_eq!(rooms.room_for("turn-known"), Some("!room:s".to_string()));
    }

    #[test]
    fn the_oldest_binding_is_evicted_once_the_cap_is_exceeded_the_newest_still_resolves() {
        let rooms = TurnRooms::default();
        for i in 0..=BOUND_TURNS_CAP {
            rooms.record_start(format!("turn-{i}"), format!("!room-{i}:s"));
        }
        // BOUND_TURNS_CAP + 1 insertions, over a cap of BOUND_TURNS_CAP:
        // exactly the oldest (turn-0) must have been evicted.
        assert_eq!(
            rooms.room_for("turn-0"),
            None,
            "the oldest binding must be evicted once the cap is exceeded"
        );
        assert_eq!(
            rooms.room_for(&format!("turn-{BOUND_TURNS_CAP}")),
            Some(format!("!room-{BOUND_TURNS_CAP}:s")),
            "the newest binding must still resolve"
        );
    }

    // ---- reconnect backoff (identical contract to reference/channel-web) ----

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

    fn delays(outcome: fn() -> Result<(), Box<dyn std::error::Error + Send + Sync>>) -> Vec<u64> {
        let mut backoff = MIN_BACKOFF;
        (0..8)
            .map(|_| {
                let (delay, next) = backoff_step(&outcome(), backoff, false);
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

    // ---- turn -> room routing (fix round 1, item 1) ----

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

    fn outbound_end(turn_id: &str, text: &str) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(OutboundEnd {
                turn_id: turn_id.to_string(),
                text: text.to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            })),
        }
    }

    /// Reads back which room each turn's reply actually landed in, from the
    /// wiremock server's recorded PUT calls, by matching each request's
    /// path against `send_path(room, turn)` for the given candidates.
    async fn puts_by_room(
        server: &wiremock::MockServer,
        candidates: &[(&str, &str)], // (room_id, turn_id)
    ) -> std::collections::HashMap<String, String> {
        let requests = server.received_requests().await.unwrap();
        let mut out = std::collections::HashMap::new();
        for (room, turn) in candidates {
            let expected_path = format!(
                "/matrix-client{}",
                kubeclaw_channel_matrix::send_path(room, turn)
                    .expect("test candidates are always safe path segments")
            );
            if let Some(req) = requests.iter().find(|r| r.url.path() == expected_path) {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                out.insert(
                    room.to_string(),
                    body["body"].as_str().unwrap_or_default().to_string(),
                );
            }
        }
        out
    }

    #[tokio::test]
    async fn out_of_order_ends_route_by_turn_id_not_finish_order() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"event_id": "$sent"})),
            )
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        let rooms = TurnRooms::default();

        // Two Inbounds' turns start, in order: room A's turn, then room B's
        // -- exactly what the real coordinator sends before every turn's
        // End (crates/coordinator/src/channel/sink.rs's send_start, called
        // unconditionally).
        dispatch(outbound_start("turn-a", "!room-a:s"), &rooms, &cfg, &http).await;
        dispatch(outbound_start("turn-b", "!room-b:s"), &rooms, &cfg, &http).await;

        // The coordinator finishes them out of order: B before A.
        dispatch(outbound_end("turn-b", "reply for B"), &rooms, &cfg, &http).await;
        dispatch(outbound_end("turn-a", "reply for A"), &rooms, &cfg, &http).await;

        let landed =
            puts_by_room(&server, &[("!room-a:s", "turn-a"), ("!room-b:s", "turn-b")]).await;
        // The claim under test: turn-b's reply, though finished FIRST,
        // still lands in room-b (its own room, from its own OutboundStart),
        // and turn-a's (finished second) lands in room-a -- never swapped
        // by finish order.
        assert_eq!(
            landed.get("!room-b:s").map(String::as_str),
            Some("reply for B")
        );
        assert_eq!(
            landed.get("!room-a:s").map(String::as_str),
            Some("reply for A")
        );
    }

    #[tokio::test]
    async fn in_order_ends_also_route_correctly() {
        // Positive control for the test above: when turns finish in the
        // same order they started, routing must still be correct (not just
        // "correct because it degenerates to FIFO").
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"event_id": "$sent"})),
            )
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        let rooms = TurnRooms::default();

        dispatch(outbound_start("turn-a", "!room-a:s"), &rooms, &cfg, &http).await;
        dispatch(outbound_start("turn-b", "!room-b:s"), &rooms, &cfg, &http).await;
        dispatch(outbound_end("turn-a", "reply for A"), &rooms, &cfg, &http).await;
        dispatch(outbound_end("turn-b", "reply for B"), &rooms, &cfg, &http).await;

        let landed =
            puts_by_room(&server, &[("!room-a:s", "turn-a"), ("!room-b:s", "turn-b")]).await;
        assert_eq!(
            landed.get("!room-a:s").map(String::as_str),
            Some("reply for A")
        );
        assert_eq!(
            landed.get("!room-b:s").map(String::as_str),
            Some("reply for B")
        );
    }

    #[tokio::test]
    async fn an_end_with_no_preceding_start_is_dropped_never_sent_anywhere() {
        let server = wiremock::MockServer::start().await;
        // No mock mounted at all: any attempted send is itself a failure
        // this test would catch (a connection-refused/404-shaped error from
        // send_reply, surfaced as a tracing::warn, not a panic -- so the
        // real assertion is the received_requests() check below).
        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        let rooms = TurnRooms::default();

        // No OutboundStart for "turn-orphan" was ever seen.
        dispatch(
            outbound_end("turn-orphan", "should never be sent"),
            &rooms,
            &cfg,
            &http,
        )
        .await;

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.is_empty(),
            "an OutboundEnd with no preceding OutboundStart must never send anywhere: {requests:#?}"
        );
    }

    // ---- broker HTTP calls ----

    #[tokio::test]
    async fn send_reply_puts_to_send_path_with_the_capability_token_and_body() {
        let server = wiremock::MockServer::start().await;
        let expected_path = format!(
            "/matrix-client{}",
            kubeclaw_channel_matrix::send_path("!r:s", "turn-1").unwrap()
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

    // ---- bot identity check (fix round 3, item 2) ----

    #[tokio::test]
    async fn whoami_matching_the_configured_id_proceeds_control_a_different_id_mismatches() {
        let matching = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"user_id": "@bot:kubeclaw.example"})),
            )
            .mount(&matching)
            .await;
        let cfg = test_cfg(matching.uri());
        let http = reqwest::Client::new();
        let outcome = verify_bot_identity(&cfg, &http, Duration::from_millis(1)).await;
        assert!(
            matches!(outcome, IdentityCheck::Matches),
            "a whoami response matching the configured MATRIX_BOT_USER_ID must proceed"
        );

        // Positive control's counterpart: an otherwise-identical whoami
        // response naming a DIFFERENT user_id must be reported as a
        // mismatch, never silently accepted.
        let mismatching = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"user_id": "@someone-else:kubeclaw.example"}),
                ),
            )
            .mount(&mismatching)
            .await;
        let cfg = test_cfg(mismatching.uri());
        let outcome = verify_bot_identity(&cfg, &http, Duration::from_millis(1)).await;
        match outcome {
            IdentityCheck::Mismatch { configured, actual } => {
                assert_eq!(configured, "@bot:kubeclaw.example");
                assert_eq!(actual, "@someone-else:kubeclaw.example");
            }
            IdentityCheck::Matches => {
                panic!("expected a Mismatch when whoami names a different user_id, got Matches")
            }
            IdentityCheck::Fatal(reason) => {
                panic!("expected a Mismatch when whoami names a different user_id, got Fatal({reason})")
            }
        }
    }

    // ---- fix round 4, item 2: 4xx and a malformed body are Fatal, never retried ----

    #[tokio::test]
    async fn a_401_is_fatal_with_exactly_one_request_made() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(wiremock::ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let cfg = test_cfg(server.uri());
        let http = reqwest::Client::new();

        // Bounded: a regression to retry-forever must fail, not hang the suite.
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bot_identity(&cfg, &http, Duration::from_millis(5)),
        )
        .await
        .expect("verify_bot_identity retried instead of returning Fatal");
        assert!(
            matches!(outcome, IdentityCheck::Fatal(_)),
            "a 401 is a permanent misconfiguration (the workload token doesn't authorize \
             matrix-client) and must be Fatal, not retried forever"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "a 401 must never be retried: expected exactly one request, got {}",
            requests.len()
        );
    }

    #[tokio::test]
    async fn a_403_is_fatal() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let cfg = test_cfg(server.uri());
        let http = reqwest::Client::new();

        // Bounded: a regression to retry-forever must fail, not hang the suite.
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bot_identity(&cfg, &http, Duration::from_millis(5)),
        )
        .await
        .expect("verify_bot_identity retried instead of returning Fatal");
        assert!(
            matches!(outcome, IdentityCheck::Fatal(_)),
            "a 403 must be Fatal, same as a 401"
        );
    }

    #[tokio::test]
    async fn a_2xx_with_a_malformed_body_is_fatal() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&server)
            .await;
        let cfg = test_cfg(server.uri());
        let http = reqwest::Client::new();

        // Bounded: a regression to retry-forever must fail, not hang the suite.
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            verify_bot_identity(&cfg, &http, Duration::from_millis(5)),
        )
        .await
        .expect("verify_bot_identity retried instead of returning Fatal");
        assert!(
            matches!(outcome, IdentityCheck::Fatal(_)),
            "a 2xx response whose body doesn't parse must be Fatal -- retrying will keep \
             getting the identical malformed body, never a different answer"
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(
            requests.len(),
            1,
            "a malformed body must never be retried: expected exactly one request, got {}",
            requests.len()
        );
    }

    /// Responds 500 to the first `fail_first_n` requests, then 200 with a
    /// fixed `user_id` -- stands in for a homeserver/broker having a
    /// transient blip before answering for real.
    struct FlakyThenOk {
        calls: std::sync::atomic::AtomicU32,
        fail_first_n: u32,
        user_id: &'static str,
    }

    impl wiremock::Respond for FlakyThenOk {
        fn respond(&self, _request: &wiremock::Request) -> wiremock::ResponseTemplate {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < self.fail_first_n {
                wiremock::ResponseTemplate::new(500)
            } else {
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"user_id": self.user_id}))
            }
        }
    }

    #[tokio::test]
    async fn a_transient_whoami_failure_is_retried_not_treated_as_a_mismatch() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/_matrix/client/v3/account/whoami",
            ))
            .respond_with(FlakyThenOk {
                calls: std::sync::atomic::AtomicU32::new(0),
                fail_first_n: 2,
                user_id: "@bot:kubeclaw.example",
            })
            .mount(&server)
            .await;
        let cfg = test_cfg(server.uri());
        let http = reqwest::Client::new();

        let outcome = verify_bot_identity(&cfg, &http, Duration::from_millis(5)).await;
        assert!(
            matches!(outcome, IdentityCheck::Matches),
            "two transient 500s must be retried, eventually reaching the real \
             (matching) identity -- never surfaced as a Mismatch"
        );
        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.len() >= 3,
            "expected at least 3 requests (2 failures + 1 success), got {}",
            requests.len()
        );
    }

    // ---- handle_sync_response: a missing next_batch retries without acting (fix round 2, item 1) ----

    fn body_with_a_message_and_an_invite(next_batch: Option<&str>) -> serde_json::Value {
        let mut body = serde_json::json!({
            "rooms": {
                "join": {
                    "!r:kubeclaw.example": {
                        "state": { "events": [] },
                        "timeline": {
                            "events": [{
                                "event_id": "$1",
                                "sender": "@alice:kubeclaw.example",
                                "origin_server_ts": 1,
                                "type": "m.room.message",
                                "content": { "msgtype": "m.text", "body": "hi" },
                            }]
                        }
                    }
                },
                "invite": {
                    "!invited:kubeclaw.example": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": "@bob:kubeclaw.example", "content": {"membership": "invite"}},
                            ]
                        }
                    }
                }
            }
        });
        if let Some(next) = next_batch {
            body["next_batch"] = serde_json::Value::String(next.to_string());
        }
        body
    }

    #[tokio::test]
    async fn a_response_without_next_batch_processes_nothing_and_retries_control_with_next_batch_advances(
    ) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/join$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();

        // The claim under test: no next_batch -> Retry, and neither the
        // message nor the invite is acted on.
        let (tx, mut rx) = mpsc::channel::<Inbound>(4);
        let step =
            handle_sync_response(&cfg, &http, &tx, &body_with_a_message_and_an_invite(None)).await;
        assert!(
            matches!(step, SyncStep::Retry),
            "expected Retry, got a different step"
        );
        assert!(
            rx.try_recv().is_err(),
            "no message should have been forwarded to the outbox"
        );
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "no join (or any other) HTTP call should have been made"
        );

        // Positive control: the identical body, but WITH a next_batch, is
        // fully processed and advances.
        let (tx, mut rx) = mpsc::channel::<Inbound>(4);
        let step = handle_sync_response(
            &cfg,
            &http,
            &tx,
            &body_with_a_message_and_an_invite(Some("s-next")),
        )
        .await;
        match step {
            SyncStep::Advance(next) => assert_eq!(next, "s-next"),
            _ => panic!("expected Advance(\"s-next\"), got a different step"),
        }
        let inbound = rx
            .try_recv()
            .expect("the message should have been forwarded");
        assert_eq!(inbound.text, "hi");
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            1,
            "the invite should have been joined"
        );
    }

    // ---- handle_rooms: encrypted invites refused, encrypted joined rooms left (fix round 1, item 3) ----

    #[tokio::test]
    async fn an_encrypted_invite_is_refused_control_an_unencrypted_invite_is_joined() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/join$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        let body = serde_json::json!({
            "rooms": {
                "invite": {
                    "!encrypted-invite:kubeclaw.example": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": "@alice:kubeclaw.example", "content": {"membership": "invite"}},
                                {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}},
                            ]
                        }
                    },
                    "!plain-invite:kubeclaw.example": {
                        "invite_state": {
                            "events": [
                                {"type": "m.room.member", "sender": "@bob:kubeclaw.example", "content": {"membership": "invite"}},
                            ]
                        }
                    },
                }
            }
        });

        handle_rooms(&cfg, &http, &body).await;

        let requests = server.received_requests().await.unwrap();
        let joined_paths: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
        let path_for = |room_id: &str| format!("/matrix-client{}", join_url("", room_id).unwrap());
        assert!(
            !joined_paths.contains(&path_for("!encrypted-invite:kubeclaw.example")),
            "must never join an encrypted invite: {joined_paths:#?}"
        );
        // Positive control: the unencrypted invite is still joined.
        assert!(
            joined_paths.contains(&path_for("!plain-invite:kubeclaw.example")),
            "an unencrypted invite must still be joined: {joined_paths:#?}"
        );
    }

    #[tokio::test]
    async fn an_encrypted_joined_room_is_left_control_an_unencrypted_room_stays() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/leave$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        let body = serde_json::json!({
            "rooms": {
                "join": {
                    "!encrypted-room:kubeclaw.example": {
                        "state": { "events": [ {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}} ] },
                        "timeline": { "events": [] },
                    },
                    "!plain-room:kubeclaw.example": {
                        "state": { "events": [ {"type": "m.room.name", "content": {"name": "plain"}} ] },
                        "timeline": { "events": [] },
                    },
                }
            }
        });

        handle_rooms(&cfg, &http, &body).await;

        let requests = server.received_requests().await.unwrap();
        let left_paths: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
        let path_for = |room_id: &str| format!("/matrix-client{}", leave_url("", room_id).unwrap());
        assert!(
            left_paths.contains(&path_for("!encrypted-room:kubeclaw.example")),
            "an encrypted joined room must be left: {left_paths:#?}"
        );
        // Positive control: the unencrypted room is never left.
        assert!(
            !left_paths.contains(&path_for("!plain-room:kubeclaw.example")),
            "an unencrypted room must not be left: {left_paths:#?}"
        );
    }

    // ---- dot-segment room_id: no HTTP request ever built from it (fix round 3, item 1) ----

    #[tokio::test]
    async fn a_dot_dot_joined_room_produces_no_http_request_control_a_normal_room_does() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path_regex(r"/leave$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));
        let http = reqwest::Client::new();
        // Both rooms are joined and encrypted, so both would normally be
        // left -- the only difference is the room key ".." on one of them.
        // Room ids come from the homeserver's own /sync, so this fixture
        // stands in for a homeserver (compromised, buggy, or malicious)
        // handing back exactly that key.
        let body = serde_json::json!({
            "rooms": {
                "join": {
                    "..": {
                        "state": { "events": [ {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}} ] },
                        "timeline": { "events": [] },
                    },
                    "!normal-room:kubeclaw.example": {
                        "state": { "events": [ {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}} ] },
                        "timeline": { "events": [] },
                    },
                }
            }
        });

        handle_rooms(&cfg, &http, &body).await;

        let requests = server.received_requests().await.unwrap();
        let left_paths: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
        let normal_path = format!(
            "/matrix-client{}",
            leave_url("", "!normal-room:kubeclaw.example").unwrap()
        );
        // Positive control: the normal room's leave request DOES go out --
        // proving the assertion below is about the dot-segment specifically,
        // not that handle_rooms stopped making requests altogether.
        assert!(
            left_paths.contains(&normal_path),
            "the normal room must still be left: {left_paths:#?}"
        );
        // Exactly one request total: the room keyed ".." never produced a
        // second one, since leave_url("", "..") returns None and leave_room
        // bails before any URL is built.
        assert_eq!(
            requests.len(),
            1,
            "a room keyed \"..\" must never produce an HTTP request built from that room_id: {requests:#?}"
        );
    }

    // ---- redaction (secret-backends spec §5.3) ----

    #[test]
    fn register_declares_redaction() {
        let cfg = test_cfg("http://broker/matrix-client".to_string());
        let features = cfg.register().features.expect("features must be set");
        assert!(
            features.redaction,
            "this adapter implements Redact (m.room.redaction)"
        );
    }

    fn redact_msg(room: &str, event: &str) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::Redact(
                kubeclaw_proto::channel::Redact {
                    conversation_ref: room.to_string(),
                    native_message_id: event.to_string(),
                },
            )),
        }
    }

    #[tokio::test]
    async fn send_redaction_puts_to_the_redact_path_with_the_capability_token_and_a_reason() {
        let server = wiremock::MockServer::start().await;
        let expected_path = format!(
            "/matrix-client{}",
            kubeclaw_channel_matrix::redact_path(
                "!r:s",
                "$evt:s",
                &kubeclaw_channel_matrix::redaction_txn_id("$evt:s")
            )
            .unwrap()
        );
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(&expected_path))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"event_id": "$redaction"})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("token");
        std::fs::write(&token_path, "cap-token").unwrap();

        send_redaction(
            &reqwest::Client::new(),
            &format!("{}/matrix-client", server.uri()),
            token_path.to_str().unwrap(),
            "!r:s",
            "$evt:s",
        )
        .await
        .expect("send_redaction should succeed");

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
        assert!(body["reason"].is_string(), "{body}");
        assert!(
            !body.to_string().contains("secret"),
            "the redaction body must not repeat anything about the message"
        );
    }

    #[tokio::test]
    async fn dispatch_redact_sends_exactly_one_redaction_for_the_named_event() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"event_id": "$r"})),
            )
            .mount(&server)
            .await;
        let cfg = test_cfg(format!("{}/matrix-client", server.uri()));

        dispatch(
            redact_msg("!room:s", "$evt:s"),
            &TurnRooms::default(),
            &cfg,
            &reqwest::Client::new(),
        )
        .await;

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .url
                .path()
                .ends_with("/rooms/%21room%3As/redact/%24evt%3As/kc%2Dredact%2D%24evt%3As"),
            "{}",
            requests[0].url.path()
        );
    }

    #[tokio::test]
    async fn a_failing_homeserver_does_not_stop_the_adapter_and_unsafe_ids_send_nothing() {
        let failing = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(403))
            .mount(&failing)
            .await;
        let cfg = test_cfg(format!("{}/matrix-client", failing.uri()));
        // best-effort: a 403 (no redact power) is logged, never a panic or a retry loop
        dispatch(
            redact_msg("!room:s", "$evt:s"),
            &TurnRooms::default(),
            &cfg,
            &reqwest::Client::new(),
        )
        .await;
        assert_eq!(failing.received_requests().await.unwrap().len(), 1);

        let quiet = wiremock::MockServer::start().await;
        let cfg = test_cfg(format!("{}/matrix-client", quiet.uri()));
        for (room, event) in [("..", "$e"), ("!r:s", ""), ("", "$e")] {
            dispatch(
                redact_msg(room, event),
                &TurnRooms::default(),
                &cfg,
                &reqwest::Client::new(),
            )
            .await;
        }
        assert!(
            quiet.received_requests().await.unwrap().is_empty(),
            "unsafe ids must never reach the wire"
        );
    }
}
