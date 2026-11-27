use axum::{
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::sse::{Event, Sse},
    routing::{get, post},
    Json, Router,
};
use futures::stream::{self, BoxStream};
use serde::Deserialize;
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, Notify};
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, Ack, ChannelMsg,
    CoordinatorMsg, Features, Inbound, Register,
};
use kubeclaw_proto::channel::{
    AttachmentRef, Link, ReplyMode, ThinkingLevel, ToolActivityLevel, ToolActivityPhase, ToolFailure,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";
/// Names the instance whose credential is presented on the unary `History` rpc.
const INSTANCE_HEADER: &str = "x-kubeclaw-channel-instance";

/// A12 (quality fix round): ceiling for one blob upload leg, sized for a
/// worst-case 5 MiB attachment (`kubeclaw_coordinator::blob::MAX_ATTACHMENT_BYTES`)
/// over a slow link -- long enough that a genuinely slow-but-working upload
/// still completes, short enough that a hung coordinator/network path can't
/// wedge `POST /message` (and the idempotency key it already reserved)
/// forever.
const BLOB_UPLOAD_TIMEOUT: Duration = Duration::from_secs(60);

/// A12 (quality fix round): the fixed, caller-facing message every
/// upstream-side `upload_attachment` failure returns. Never the
/// interpolated `reqwest`/`serde_json` error text -- `reqwest`'s `Display`
/// for a connect/timeout error includes the request URL (`blob_base_url`:
/// internal cluster topology in a real deployment, a port-forwarded
/// loopback address in e2e), which must never reach the external
/// `/message` caller. The real error is logged server-side, Debug-escaped,
/// at the call site instead.
const ATTACHMENT_UPLOAD_FAILED: &str = "attachment upload failed";

// ---------- configuration ----------

#[derive(Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    /// Sent as `Register.channel_type`; must equal the instance's registered type.
    channel_type: String,
    credential_file: String,
    http_bind: String,
    max_message_bytes: u32,
    declare_streaming: bool,
    declare_attachments: bool,
    declare_consulted_links: bool,
    declare_presence: bool,
    declare_tool_events: bool,
    declare_approvals: bool,
    /// TEST VEHICLE: `Features.reply_mode` (narrated|final|summary; anything else declares nothing).
    declare_reply_mode: ReplyMode,
    /// TEST VEHICLE: `Features.tool_activity` (status|detail; anything else declares nothing).
    declare_tool_activity: ToolActivityLevel,
    /// TEST VEHICLE: `Features.thinking` (`stream`; anything else declares nothing).
    declare_thinking: ThinkingLevel,
    /// A12: the coordinator's blob upload origin (e.g.
    /// `http://127.0.0.1:<port-forwarded-9001>` in e2e, or the in-cluster
    /// Service DNS name in a real deployment) -- a second address from
    /// `coordinator_addr`'s gRPC one, since the blob server is a plain
    /// HTTP listener on a different port, not part of the gRPC stream.
    blob_base_url: String,
}

fn parse_reply_mode(v: Option<&str>) -> ReplyMode {
    match v {
        Some("narrated") => ReplyMode::Narrated,
        Some("final") => ReplyMode::Final,
        Some("summary") => ReplyMode::Summary,
        _ => ReplyMode::Unspecified,
    }
}

fn parse_thinking(v: Option<&str>) -> ThinkingLevel {
    match v {
        Some("stream") => ThinkingLevel::ThinkingStream,
        _ => ThinkingLevel::ThinkingUnspecified,
    }
}

fn parse_tool_activity(v: Option<&str>) -> ToolActivityLevel {
    match v {
        Some("status") => ToolActivityLevel::ToolActivityStatus,
        Some("detail") => ToolActivityLevel::ToolActivityDetail,
        _ => ToolActivityLevel::ToolActivityUnspecified,
    }
}

impl Config {
    fn from_env() -> Self {
        Config {
            coordinator_addr: std::env::var("KUBECLAW_COORDINATOR_ADDR")
                .expect("KUBECLAW_COORDINATOR_ADDR must be set"),
            instance_id: std::env::var("KUBECLAW_CHANNEL_INSTANCE_ID")
                .expect("KUBECLAW_CHANNEL_INSTANCE_ID must be set"),
            channel_type: std::env::var("KUBECLAW_CHANNEL_TYPE")
                .unwrap_or_else(|_| "http".to_string()),
            credential_file: std::env::var("KUBECLAW_CHANNEL_CREDENTIAL_FILE")
                .expect("KUBECLAW_CHANNEL_CREDENTIAL_FILE must be set"),
            http_bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
            // Deployment knob, same reasoning as `declare_streaming` below: an
            // operator whose upstream messages legitimately run larger than
            // the 64KiB default (e.g. to exercise the coordinator's own
            // render cap, which only engages well above this default) needs
            // a way to raise it without a rebuild. Unset OR non-numeric both
            // fall back to the 65,536 default (`.ok()` on the parse discards
            // the error either way). `0` IS accepted as an explicit value --
            // not treated as unset -- so it rejects every non-empty message.
            max_message_bytes: std::env::var("KUBECLAW_MAX_MESSAGE_BYTES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(65_536),
            // Deployment knob, not a test-only backdoor: an operator behind a
            // response-buffering gateway, or fronting a transport with no
            // incremental-edit API, legitimately wants streaming: false. Only
            // the exact value "false" turns it off; unset or any other value
            // keeps the default of true.
            declare_streaming: std::env::var("KUBECLAW_CHANNEL_DECLARE_STREAMING")
                .map(|v| v != "false")
                .unwrap_or(true),
            // Deployment knobs, same reasoning as `declare_streaming`: only the
            // exact value "false" turns a rich feature off (this is how the
            // conformance suite plays an old adapter that declared neither).
            declare_attachments: std::env::var("KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS")
                .map(|v| v != "false")
                .unwrap_or(true),
            declare_consulted_links: std::env::var("KUBECLAW_CHANNEL_DECLARE_CONSULTED_LINKS")
                .map(|v| v != "false")
                .unwrap_or(true),
            // TEST VEHICLE: default off; only the exact value "true" declares presence.
            declare_presence: std::env::var("KUBECLAW_CHANNEL_DECLARE_PRESENCE")
                .map(|v| v == "true")
                .unwrap_or(false),
            // TEST VEHICLE: default off; only the exact value "true" declares tool_events.
            declare_tool_events: std::env::var("KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS")
                .map(|v| v == "true")
                .unwrap_or(false),
            // TEST VEHICLE: default off; only the exact value "true" declares approvals.
            declare_approvals: std::env::var("KUBECLAW_CHANNEL_DECLARE_APPROVALS")
                .map(|v| v == "true")
                .unwrap_or(false),
            // TEST VEHICLE: default declares nothing (UNSPECIFIED); an unknown value also declares nothing.
            declare_reply_mode: parse_reply_mode(
                std::env::var("KUBECLAW_CHANNEL_DECLARE_REPLY_MODE").ok().as_deref(),
            ),
            declare_tool_activity: parse_tool_activity(
                std::env::var("KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY").ok().as_deref(),
            ),
            declare_thinking: parse_thinking(std::env::var("KUBECLAW_CHANNEL_DECLARE_THINKING").ok().as_deref()),
            blob_base_url: std::env::var("KUBECLAW_BLOB_BASE_URL")
                .expect("KUBECLAW_BLOB_BASE_URL must be set"),
        }
    }

    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: self.channel_type.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: self.declare_streaming,
                attachments: self.declare_attachments,
                consulted_links: self.declare_consulted_links,
                redaction: false,
                presence: self.declare_presence,
                acks: true,
                threads: false,
                reactions: false,
                max_message_bytes: self.max_message_bytes,
                tool_events: self.declare_tool_events,
                retractions: false,
                approvals: self.declare_approvals,
                reply_mode: self.declare_reply_mode as i32,
                tool_activity: self.declare_tool_activity as i32,
                thinking: self.declare_thinking as i32,
                ..Default::default()
            }),
        }
    }
}

fn exceeds_limit(text: &str, max_message_bytes: u32) -> bool {
    text.len() as u64 > max_message_bytes as u64
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Builds the Inbound the coordinator will receive. native_identity is the
/// raw platform id, never namespaced -- per spec S4.5 the coordinator alone
/// applies the `channel:<instance_id>` prefix, so a compromised adapter can
/// only ever misrepresent identities within its own namespace, never escape
/// it. signed_payload is always empty: this reference adapter declares
/// verification: none (no provider signature to forward).
fn build_inbound(
    conversation: &str,
    user: &str,
    text: &str,
    idempotency_key: &str,
    attachments: Vec<kubeclaw_proto::channel::AttachmentRef>,
) -> Inbound {
    Inbound {
        conversation_ref: conversation.to_string(),
        native_identity: user.to_string(),
        text: text.to_string(),
        attachments,
        reply_to: String::new(),
        idempotency_key: idempotency_key.to_string(),
        ts: now_millis(),
        signed_payload: Vec::new(),
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

/// How long `POST /cancel` waits for the coordinator's single reply to a CANCEL.
const CANCEL_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// A key no earlier or later cancel shares. The coordinator deduplicates a CANCEL carrying a
/// non-empty key (a replay must not cancel the sender's next turn), so every `POST /cancel` is a
/// distinct request and needs its own.
fn fresh_cancel_key() -> String {
    fresh_key("cancel")
}

/// A key unique to this process run: `<prefix>-<unix nanos>-<counter>`. The counter alone separates keys made in the
/// same nanosecond, and the prefix keeps each kind of control in its own namespace.
fn fresh_key(prefix: &str) -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{prefix}-{nanos}-{n}")
}

/// The CANCEL `Inbound` (docs/specs/2026-10-05-v2-turn-control.md §3): `text` and attachments are
/// empty (the coordinator ignores them) and the idempotency key is FRESH per cancel (a non-empty
/// key is deduplicated, spec §14 C2); `native_identity` is the raw platform id, exactly as
/// `build_inbound` sends it.
fn build_cancel(conversation: &str, user: &str) -> Inbound {
    Inbound {
        conversation_ref: conversation.to_string(),
        native_identity: user.to_string(),
        text: String::new(),
        attachments: Vec::new(),
        reply_to: String::new(),
        idempotency_key: fresh_cancel_key(),
        ts: now_millis(),
        signed_payload: Vec::new(),
        signed_request: None,
        control: kubeclaw_proto::channel::Control::Cancel as i32,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

/// The approve/deny control `Inbound` (docs/specs/2026-11-20-v2-structured-approvals.md section 4.4): no text, no
/// attachments, the approval id and the digest of the arguments the user saw. The idempotency key is always fresh (the
/// coordinator deduplicates on it, and a client-chosen key could collide with another waiter's).
fn build_approval_control(
    conversation: &str,
    user: &str,
    approve: bool,
    approval_id: &str,
    arguments_sha256: &str,
) -> Inbound {
    use kubeclaw_proto::channel::Control;
    let mut i = build_cancel(conversation, user);
    i.control = if approve { Control::Approve } else { Control::Deny } as i32;
    i.approval_id = approval_id.to_string();
    i.arguments_sha256 = arguments_sha256.to_string();
    i.idempotency_key = fresh_key("approval");
    i
}

/// The coordinator's positive ack text for a CANCEL that cancelled something (spec R4).
const CANCEL_ACK_TEXT: &str = "cancelled";

/// Success is the positive ack, never merely "no error": an unexpected reply must not read as success.
fn cancel_succeeded(text: &str, error: &Option<String>) -> bool {
    error.is_none() && text == CANCEL_ACK_TEXT
}

/// The coordinator answers EVERY control (CANCEL, approve, deny) with exactly one End on its own turn id (spec R4):
/// success `text = "cancelled"`, otherwise a coded error. No reply within `timeout` is `None`
/// -- never inferred as success.
async fn await_control_reply(
    rx: &mut mpsc::Receiver<TurnEvent>,
    timeout: Duration,
) -> Option<(String, String, Option<String>)> {
    tokio::time::timeout(timeout, async {
        while let Some(ev) = rx.recv().await {
            if let TurnEvent::Done {
                turn_id,
                text,
                error,
                ..
            } = ev
            {
                return Some((turn_id, text, error));
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[derive(Deserialize)]
struct AttachmentUpload {
    mime: String,
    data_base64: String,
    /// The user's filename, forwarded raw; the COORDINATOR sanitises it.
    #[serde(default)]
    name: Option<String>,
}

/// A12: uploads one attachment's decoded bytes to the coordinator's blob
/// server, using the SAME per-instance credential this adapter already
/// presents on its gRPC stream (A3) -- read fresh from `credential_file`
/// each call, matching this adapter's existing reconnect-time re-read
/// convention rather than caching it.
async fn upload_attachment(
    http: &reqwest::Client,
    blob_base_url: &str,
    instance_id: &str,
    credential: &str,
    upload: &AttachmentUpload,
) -> Result<kubeclaw_proto::channel::AttachmentRef, (StatusCode, String)> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&upload.data_base64)
        .map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                format!("attachment data_base64 is not valid base64: {e}"),
            )
        })?;
    // Minor fix: validate the caller-supplied mime forms a legal header
    // value BEFORE it ever reaches the request builder -- otherwise a bad
    // mime surfaces through the generic `.send()` failure below as a
    // BAD_GATEWAY, mischaracterizing a bad caller input as an upstream
    // failure.
    let mime_header = reqwest::header::HeaderValue::from_str(&upload.mime).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            "attachment mime is not a valid header value".to_string(),
        )
    })?;
    let resp = http
        .post(format!("{}/v1/blobs", blob_base_url.trim_end_matches('/')))
        .header("x-kubeclaw-instance", instance_id)
        .header("authorization", format!("Bearer {credential}"))
        .header(reqwest::header::CONTENT_TYPE, mime_header)
        .timeout(BLOB_UPLOAD_TIMEOUT)
        .body(bytes)
        .send()
        .await
        .map_err(|e| {
            tracing::warn!(error = ?e, "uploading attachment to the coordinator's blob server failed");
            (StatusCode::BAD_GATEWAY, ATTACHMENT_UPLOAD_FAILED.to_string())
        })?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        tracing::warn!(status = %status, body = %body, "coordinator rejected attachment upload");
        return Err((
            StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
            format!("coordinator rejected attachment upload: {body}"),
        ));
    }
    let json: serde_json::Value = resp.json().await.map_err(|e| {
        tracing::warn!(error = ?e, "coordinator blob response was not valid JSON");
        (
            StatusCode::BAD_GATEWAY,
            ATTACHMENT_UPLOAD_FAILED.to_string(),
        )
    })?;
    Ok(kubeclaw_proto::channel::AttachmentRef {
        uri: json["uri"].as_str().unwrap_or_default().to_string(),
        mime: json["mime"].as_str().unwrap_or_default().to_string(),
        size: json["size"].as_u64().unwrap_or(0),
        sha256: json["sha256"].as_str().unwrap_or_default().to_string(),
        name: upload.name.clone().unwrap_or_default(),
    })
}

// ---------- idempotency ----------

/// The terminal outcome of a turn, cached so a replayed idempotency key
/// returns the same text, attachments and links.
#[derive(Clone, Default)]
struct DonePayload {
    text: String,
    attachments: Vec<AttachmentRef>,
    consulted_links: Vec<Link>,
    tool_failures: Vec<ToolFailure>,
}

enum IdemState {
    New,
    Pending(Arc<PendingResult>),
    Done(DonePayload),
}

struct PendingResult {
    result: Mutex<Option<DonePayload>>,
    notify: Notify,
}

async fn await_pending(p: Arc<PendingResult>) -> DonePayload {
    loop {
        if let Some(t) = p.result.lock().unwrap().clone() {
            return t;
        }
        p.notify.notified().await;
    }
}

const IDEMPOTENCY_CACHE_CAP: usize = 1024;

/// Length-prefixed join, so a tuple of parts is unambiguous (`("a","bc")` differs from `("ab","c")`).
fn scoped(parts: &[&str]) -> String {
    parts.iter().map(|p| format!("{}:{p}", p.len())).collect()
}

/// The reply cache is keyed by (conversation, sender, idempotency_key), matching the coordinator's scoping
/// (issues #66, #63): the same key in two conversations, or from two senders, is two messages. The wire
/// `idempotency_key` stays the client's raw key.
fn cache_key(conversation: &str, user: &str, key: &str) -> String {
    scoped(&[conversation, user, key])
}

/// The in-flight (replay) key: (conversation, idempotency_key), the pair a reply's Start names.
fn inflight_key(conversation: &str, key: &str) -> String {
    scoped(&[conversation, key])
}

#[derive(Default)]
struct IdempotencyCache {
    pending: Mutex<HashMap<String, Arc<PendingResult>>>,
    done: Mutex<HashMap<String, DonePayload>>,
    order: Mutex<VecDeque<String>>,
}

impl IdempotencyCache {
    /// New the first time a key is seen (caller sends Inbound); Pending if a
    /// request for the same key is already in flight (caller awaits the
    /// shared result instead of sending a second Inbound); Done(payload) if the
    /// key already completed (caller replays the cached payload). This is what
    /// keeps a retried POST /message from producing a second Inbound.
    fn check_or_reserve(&self, key: &str) -> IdemState {
        if let Some(p) = self.done.lock().unwrap().get(key) {
            return IdemState::Done(p.clone());
        }
        let mut pending = self.pending.lock().unwrap();
        if let Some(p) = pending.get(key) {
            return IdemState::Pending(p.clone());
        }
        pending.insert(
            key.to_string(),
            Arc::new(PendingResult {
                result: Mutex::new(None),
                notify: Notify::new(),
            }),
        );
        IdemState::New
    }

    fn complete(&self, key: &str, payload: DonePayload) {
        // ponytail: bounded FIFO eviction, not a real LRU -- fine for a
        // reference adapter's single-instance idempotency window.
        let mut done = self.done.lock().unwrap();
        done.insert(key.to_string(), payload.clone());
        let mut order = self.order.lock().unwrap();
        order.push_back(key.to_string());
        if order.len() > IDEMPOTENCY_CACHE_CAP {
            if let Some(old) = order.pop_front() {
                done.remove(&old);
            }
        }
        drop(done);
        drop(order);
        if let Some(p) = self.pending.lock().unwrap().remove(key) {
            *p.result.lock().unwrap() = Some(payload);
            p.notify.notify_waiters();
        }
    }
}

/// A12 (quality fix round): releases the `Pending` reservation
/// `check_or_reserve` already made for `key`, on an early-return path that
/// happens BEFORE a turn is ever sent to the coordinator (the credential
/// read, or an attachment upload failure). Without this, nothing would
/// ever call `complete` for that key: a retry of this exact
/// `idempotency_key` would hit `IdemState::Pending` and `await_pending`
/// forever, and any concurrent duplicate request already waiting on the
/// same key would hang forever too. Reuses `complete`'s existing
/// mechanism -- the same one a real turn error already relies on (see the
/// `Done { error, .. }` handling below) -- so a retry of this key simply
/// replays `err.1` via the ordinary SSE final-text path instead of ever
/// hanging. Returns `err` unchanged so callers can use this directly in a
/// `map_err`.
fn release_idempotency_reservation(
    idempotency: &IdempotencyCache,
    key: &str,
    err: (StatusCode, String),
) -> (StatusCode, String) {
    idempotency.complete(
        key,
        DonePayload {
            text: err.1.clone(),
            ..Default::default()
        },
    );
    err
}

fn render_typing(conversation: &str, typing: bool) -> serde_json::Value {
    serde_json::json!({ "conversation": conversation, "typing": typing })
}

// ---------- turn correlation ----------

enum TurnEvent {
    Chunk(String),
    /// TEST VEHICLE: a typing indicator, surfaced as an SSE `typing` event only so the e2e suite can observe it.
    Typing { conversation: String, typing: bool },
    /// TEST VEHICLE: an `approval_request` / `approval_resolved` SSE event (event name and JSON data).
    Approval { event: &'static str, data: serde_json::Value },
    /// TEST VEHICLE: a `tool_activity` SSE event (one `ToolActivityEvent` frame, live-only).
    Activity { data: serde_json::Value },
    /// TEST VEHICLE: a `thinking` SSE event (one `ThinkingDelta` frame, live-only).
    Thinking { data: serde_json::Value },
    Done {
        turn_id: String,
        text: String,
        error: Option<String>,
        attachments: Vec<AttachmentRef>,
        consulted_links: Vec<Link>,
        tool_failures: Vec<ToolFailure>,
    },
}

/// Which rich `OutboundEnd` extras this adapter declared at `Register`.
struct Declared {
    attachments: bool,
    consulted_links: bool,
    tool_events: bool,
}

impl From<&Config> for Declared {
    fn from(c: &Config) -> Self {
        Declared {
            attachments: c.declare_attachments,
            consulted_links: c.declare_consulted_links,
            tool_events: c.declare_tool_events,
        }
    }
}

/// Binds a coordinator turn_id to the HTTP request that triggered it. The coordinator answers each Inbound with an
/// OutboundStart (echoing the Inbound's `idempotency_key`, origin REPLY) -> N x OutboundChunk -> OutboundEnd, so a
/// reply is bound to its waiting request BY KEY, never by arrival order. A Start with origin UNSOLICITED (a task
/// follow-up, a scheduled turn) never claims a waiter: its turn is remembered as unclaimed and its End is recorded.
/// Only a Start with origin UNSPECIFIED (a coordinator that predates the field) or a message for a turn whose Start
/// was never seen falls back to the legacy rule of claiming the oldest waiter.
#[derive(Default)]
struct TurnBinder {
    /// Requests awaiting their reply, oldest first, with the (conversation, idempotency_key) each sent.
    waiting: Mutex<VecDeque<(String, String, mpsc::Sender<TurnEvent>)>>,
    /// Turns whose Start was seen but matched no waiter (UNSOLICITED, or a REPLY whose request is gone).
    unclaimed: Mutex<HashSet<String>>,
    bound: Mutex<HashMap<String, mpsc::Sender<TurnEvent>>>,
    unsolicited: Mutex<VecDeque<Unsolicited>>,
    /// Messages sent but not yet answered by an `OutboundEnd`, with the sender's channel: replayed with the SAME
    /// idempotency_key after a reconnect (guide section 3), so a coordinator that dropped mid-turn still sees them.
    inflight: Mutex<HashMap<String, (Inbound, mpsc::Sender<TurnEvent>, std::time::Instant)>>,
    /// TEST VEHICLE (D4): the stored copy of each Inbound's text, insertion-ordered, keyed (conversation, key).
    /// Removed when a Start/End carries `inbound_consumed_secret`.
    sent: Mutex<Vec<((String, String), String)>>,
    /// turn_id -> (conversation, key) from the Start, so a flagged End can name its copy.
    turn_keys: Mutex<HashMap<String, (String, String)>>,
    /// Turns whose consumed-secret flag was already acted on (by Start or End), bounded at `INFLIGHT_CAP`: a replayed
    /// flagged frame for one of them is a no-op, so it cannot fall back to deleting an unrelated copy.
    handled: Mutex<(VecDeque<String>, HashSet<String>)>,
    /// Turns already acknowledged (bounded at `INFLIGHT_CAP`): a repeat of one is re-acked, never rendered again.
    acked: Mutex<(VecDeque<String>, HashSet<String>)>,
    /// Ends with no waiting request, per conversation (at most `INBOX_CAP`, oldest dropped), served and cleared by
    /// `GET /v1/conversations/{conversation_ref}/inbox`.
    inbox: Mutex<HashMap<String, VecDeque<Unsolicited>>>,
    /// The link's outbox, set once by `main` for an adapter that declared `acks`. Its presence also switches the
    /// binder to strict binding: an End whose Start was never seen (every redelivered end) is never given to an
    /// unrelated waiter by the legacy oldest-waiter rule.
    ack_outbox: std::sync::OnceLock<mpsc::Sender<Outbox>>,
    /// approval id -> the waiter its `approval_request` was shown on, so the matching `approval_resolved` (which
    /// carries no turn id) reaches the same SSE stream. Removed when the resolution is forwarded.
    approval_waiters: Mutex<HashMap<String, mpsc::Sender<TurnEvent>>>,
}

/// Ends kept per conversation inbox (spec 2026-10-19 section 8).
const INBOX_CAP: usize = 32;

/// The End of a turn that had no waiting `POST /message` (a task follow-up, a scheduled turn): kept so a test or an
/// operator can see that the adapter received it. An End whose waiting request already disconnected (a client that
/// timed out or was cancelled) is recorded too: the adapter cannot tell it from an unasked-for one. At most
/// `MAX_UNSOLICITED`, oldest dropped first.
const MAX_UNSOLICITED: usize = 64;

#[derive(Clone, Debug, PartialEq)]
struct Unsolicited {
    turn_id: String,
    text: String,
    error: Option<String>,
    attachments: Vec<AttachmentRef>,
}

/// Replay buffer bounds (see `TurnBinder::track_inflight` / `expire_inflight`).
const INFLIGHT_CAP: usize = 256;
const INFLIGHT_TTL: Duration = Duration::from_secs(5 * 60);

impl TurnBinder {
    fn store_sent(&self, conv: &str, key: &str, text: &str) {
        let mut sent = self.sent.lock().unwrap();
        let k = (conv.to_string(), key.to_string());
        sent.retain(|(e, _)| *e != k);
        if sent.len() >= INFLIGHT_CAP {
            sent.remove(0);
        }
        sent.push((k, text.to_string()));
    }

    fn sent(&self, conv: &str, key: &str) -> Option<String> {
        let sent = self.sent.lock().unwrap();
        sent.iter()
            .find(|((c, k), _)| c == conv && k == key)
            .map(|(_, t)| t.clone())
    }

    /// Remembers `turn_id` as acknowledged (bounded at `INFLIGHT_CAP`, oldest forgotten first).
    fn mark_acked(&self, turn_id: &str) {
        let mut a = self.acked.lock().unwrap();
        if !a.1.insert(turn_id.to_string()) {
            return;
        }
        a.0.push_back(turn_id.to_string());
        if a.0.len() > INFLIGHT_CAP {
            if let Some(old) = a.0.pop_front() {
                a.1.remove(&old);
            }
        }
    }

    fn is_acked(&self, turn_id: &str) -> bool {
        self.acked.lock().unwrap().1.contains(turn_id)
    }

    /// Records `turn_id` as acknowledged and sends its `Ack` on the link (`recipient_gone` when `error_code` is set).
    /// Without an outbox (an adapter that did not declare `acks`) nothing is sent.
    async fn ack(&self, turn_id: &str, native_message_id: String, error_code: Option<&str>) {
        let Some(outbox) = self.ack_outbox.get() else {
            return;
        };
        self.mark_acked(turn_id);
        let _ = outbox
            .send(Outbox::Ack(Ack {
                turn_id: turn_id.to_string(),
                native_message_id,
                error: error_code.map(|code| kubeclaw_proto::channel::Error {
                    code: code.to_string(),
                    message: String::new(),
                }),
            }))
            .await;
    }

    fn inbox_push(&self, conversation: &str, end: Unsolicited) {
        let mut inbox = self.inbox.lock().unwrap();
        let q = inbox.entry(conversation.to_string()).or_default();
        if q.len() == INBOX_CAP {
            q.pop_front();
        }
        q.push_back(end);
    }

    /// Returns and clears the ends stored for `conversation`.
    fn inbox_take(&self, conversation: &str) -> Vec<Unsolicited> {
        self.inbox
            .lock()
            .unwrap()
            .remove(conversation)
            .map(Vec::from)
            .unwrap_or_default()
    }

    /// The conversation an End belongs to: its own field, else the one its Start named.
    fn end_conversation(&self, turn_id: &str, from_end: &str) -> String {
        if !from_end.is_empty() {
            return from_end.to_string();
        }
        self.turn_keys
            .lock()
            .unwrap()
            .get(turn_id)
            .map(|(c, _)| c.clone())
            .unwrap_or_default()
    }

    /// True the first time `turn_id`'s flag is acted on; false for a replay.
    fn mark_handled(&self, turn_id: &str) -> bool {
        let mut h = self.handled.lock().unwrap();
        if !h.1.insert(turn_id.to_string()) {
            return false;
        }
        h.0.push_back(turn_id.to_string());
        if h.0.len() > INFLIGHT_CAP {
            if let Some(old) = h.0.pop_front() {
                h.1.remove(&old);
            }
        }
        true
    }

    fn on_start_flagged(&self, turn_id: &str, conv: &str, key: &str, flagged: bool) {
        let mut keys = self.turn_keys.lock().unwrap();
        if keys.len() >= INFLIGHT_CAP {
            keys.clear();
        }
        keys.insert(turn_id.to_string(), (conv.to_string(), key.to_string()));
        if flagged && self.mark_handled(turn_id) {
            self.sent
                .lock()
                .unwrap()
                .retain(|((c, k), _)| !(c == conv && k == key));
        }
    }

    /// A flagged End names no idempotency key (spec gap G2): use the Start's, else the oldest copy in `conv`.
    fn on_end_flagged(&self, turn_id: &str, conv: &str, flagged: bool) {
        let remembered = self.turn_keys.lock().unwrap().remove(turn_id);
        if !flagged || !self.mark_handled(turn_id) {
            return;
        }
        let mut sent = self.sent.lock().unwrap();
        match remembered {
            Some(k) => sent.retain(|(e, _)| *e != k),
            None => {
                // Spec's documented limit for an End-only flag: it names only the conversation, so this can delete
                // another turn's copy whose Start is still pending.
                if let Some(i) = sent.iter().position(|((c, _), _)| c == conv) {
                    sent.remove(i);
                }
            }
        }
    }

    /// Bounded: at `INFLIGHT_CAP` entries the oldest is evicted (and logged), so an adapter whose coordinator
    /// never answers cannot grow this without limit.
    fn track_inflight(&self, idempotency_key: &str, inbound: Inbound, tx: mpsc::Sender<TurnEvent>) {
        let mut inflight = self.inflight.lock().unwrap();
        if inflight.len() >= INFLIGHT_CAP && !inflight.contains_key(idempotency_key) {
            let oldest = inflight
                .iter()
                .min_by_key(|(_, (_, _, at))| *at)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                tracing::warn!(idempotency_key = %k, "in-flight replay buffer full: evicting the oldest unanswered message");
                inflight.remove(&k);
            }
        }
        inflight.insert(
            idempotency_key.to_string(),
            (inbound, tx, std::time::Instant::now()),
        );
    }

    /// Drops unanswered messages older than `max_age` (they are no longer replayed).
    fn expire_inflight(&self, max_age: Duration) {
        self.inflight.lock().unwrap().retain(|k, (_, _, at)| {
            let keep = at.elapsed() <= max_age;
            if !keep {
                tracing::warn!(idempotency_key = %k, "dropping an unanswered message from the replay buffer: too old");
            }
            keep
        });
    }

    fn untrack_inflight(&self, idempotency_key: &str) {
        self.inflight.lock().unwrap().remove(idempotency_key);
    }

    /// The unanswered messages to resend on a new session, each with its waiter re-registered so the replay's
    /// reply (a new turn id) reaches the original request.
    fn replay_inflight(&self) -> Vec<Inbound> {
        self.expire_inflight(INFLIGHT_TTL);
        let inflight = self.inflight.lock().unwrap();
        let mut waiting = self.waiting.lock().unwrap();
        inflight
            .iter()
            .map(|(_, (inbound, tx, _))| {
                let (conv, key) = (&inbound.conversation_ref, &inbound.idempotency_key);
                waiting.retain(|(c, k, _)| c != conv || k != key);
                waiting.push_back((conv.clone(), key.clone(), tx.clone()));
                inbound.clone()
            })
            .collect()
    }

    fn register_waiter(&self, conversation: &str, idempotency_key: &str, tx: mpsc::Sender<TurnEvent>) {
        self.waiting.lock().unwrap().push_back((
            conversation.to_string(),
            idempotency_key.to_string(),
            tx,
        ));
    }

    /// Handles an `OutboundStart`: a REPLY binds `turn_id` to the waiter that sent `idempotency_key` in
    /// `conversation` (the same key in two conversations is two messages, issue #66); an
    /// UNSOLICITED one (or a REPLY matching no waiter) binds nothing and marks the turn unclaimed.
    fn on_start(&self, turn_id: &str, conversation: &str, idempotency_key: &str, origin: i32) {
        use kubeclaw_proto::channel::OutboundOrigin;
        if origin == OutboundOrigin::OriginUnspecified as i32 {
            // Legacy coordinator: no correlation fields, arrival order is all there is.
            self.resolve(turn_id);
            return;
        }
        let mut bound = self.bound.lock().unwrap();
        if bound.contains_key(turn_id) {
            return;
        }
        let claimed = if origin == OutboundOrigin::OriginReply as i32 && !idempotency_key.is_empty()
        {
            let mut waiting = self.waiting.lock().unwrap();
            waiting
                .iter()
                .position(|(c, k, _)| c == conversation && k == idempotency_key)
                .and_then(|i| waiting.remove(i))
        } else {
            None
        };
        match claimed {
            Some((_, _, tx)) => {
                bound.insert(turn_id.to_string(), tx);
            }
            None => {
                self.unclaimed.lock().unwrap().insert(turn_id.to_string());
            }
        }
    }

    /// The waiter bound to `turn_id`. An unclaimed turn resolves to nothing. A turn never announced by a Start
    /// (a coordinator that sends a bare End) falls back to claiming the oldest waiter.
    fn resolve(&self, turn_id: &str) -> Option<mpsc::Sender<TurnEvent>> {
        let mut bound = self.bound.lock().unwrap();
        if let Some(tx) = bound.get(turn_id) {
            return Some(tx.clone());
        }
        if self.unclaimed.lock().unwrap().contains(turn_id) {
            return None;
        }
        let (_, _, tx) = self.waiting.lock().unwrap().pop_front()?;
        bound.insert(turn_id.to_string(), tx.clone());
        Some(tx)
    }

    /// The waiter already bound to `turn_id`, without claiming one (Presence must never bind a turn).
    fn peek_bound(&self, turn_id: &str) -> Option<mpsc::Sender<TurnEvent>> {
        self.bound.lock().unwrap().get(turn_id).cloned()
    }

    /// Remembers which waiter an approval request went to; entries whose request has gone away are dropped.
    fn track_approval(&self, approval_id: &str, tx: mpsc::Sender<TurnEvent>) {
        let mut m = self.approval_waiters.lock().unwrap();
        m.retain(|_, w| !w.is_closed());
        m.insert(approval_id.to_string(), tx);
    }

    fn take_approval_waiter(&self, approval_id: &str) -> Option<mpsc::Sender<TurnEvent>> {
        self.approval_waiters.lock().unwrap().remove(approval_id)
    }

    /// Forgets an unclaimed turn once its End has been handled.
    fn forget_unclaimed(&self, turn_id: &str) {
        self.unclaimed.lock().unwrap().remove(turn_id);
    }

    fn record_unsolicited(&self, turn_id: String, text: String, error: Option<String>, attachments: Vec<AttachmentRef>) {
        let mut ring = self.unsolicited.lock().unwrap();
        if ring.len() == MAX_UNSOLICITED {
            ring.pop_front();
        }
        ring.push_back(Unsolicited {
            turn_id,
            text,
            error,
            attachments,
        });
    }

    fn unsolicited_snapshot(&self) -> Vec<Unsolicited> {
        self.unsolicited.lock().unwrap().iter().cloned().collect()
    }

    fn release(&self, turn_id: &str) {
        let released = self.bound.lock().unwrap().remove(turn_id);
        if let Some(tx) = released {
            // Approvals shown on that waiter can no longer be resolved onto it.
            self.approval_waiters.lock().unwrap().retain(|_, w| !w.same_channel(&tx));
        }
    }

    /// Handles an End carrying `duplicate_delivery` (guide: never render it). It answers a RESEND of a message the
    /// coordinator already has, so it must not complete the waiter (the original turn's real reply is still
    /// coming, under its own turn id) nor be cached as the reply: just forget the duplicate's own turn.
    fn on_duplicate_end(&self, turn_id: &str) {
        self.release(turn_id);
        self.forget_unclaimed(turn_id);
    }

    /// Removes a waiter that will never be served (a `POST /cancel` that timed out), so a stale
    /// entry cannot claim a LATER turn's first message from the FIFO.
    fn forget_waiter(&self, tx: &mpsc::Sender<TurnEvent>) {
        self.waiting
            .lock()
            .unwrap()
            .retain(|(_, _, w)| !w.same_channel(tx));
    }
}

// ---------- HTTP surface ----------

enum Outbox {
    Inbound(Box<Inbound>),
    Ack(Ack),
}

struct AppState {
    cfg: Config,
    outbox_tx: mpsc::Sender<Outbox>,
    turns: Arc<TurnBinder>,
    idempotency: Arc<IdempotencyCache>,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct MessageRequest {
    user: String,
    conversation: String,
    text: String,
    idempotency_key: String,
    #[serde(default)]
    attachments: Vec<AttachmentUpload>,
    /// TEST VEHICLE: `Inbound.conversation_kind` (`direct` | `group`; absent or anything else = unspecified, as before).
    #[serde(default)]
    kind: Option<String>,
}

fn conversation_kind_of(kind: Option<&str>) -> i32 {
    match kind {
        Some("direct") => kubeclaw_proto::channel::ConversationKind::Direct as i32,
        Some("group") => kubeclaw_proto::channel::ConversationKind::Group as i32,
        _ => 0,
    }
}

#[derive(Deserialize)]
struct CancelRequest {
    user: String,
    conversation: String,
}

/// `POST /cancel`: asks the coordinator to cancel `user`'s running turn and queued messages in
/// `conversation`. The reply says what the coordinator said: `cancelled: true` only on its
/// positive ack; `false` with the coded error otherwise (e.g. `nothing_to_cancel`,
/// `cancel_not_supported`); `504` when it never replied.
async fn post_cancel(
    State(state): State<Arc<AppState>>,
    Json(req): Json<CancelRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let cancel = build_cancel(&req.conversation, &req.user);
    let (_, text, error) = send_control_and_await_reply(&state, cancel, "cancel").await?;
    Ok(Json(serde_json::json!({
        "cancelled": cancel_succeeded(&text, &error),
        "text": text,
        "error": error,
    })))
}

/// Sends a control `Inbound` and waits for the coordinator's single reply (`what` names the control in the ack's
/// native id and the 504 message). The reply's turn is released and acknowledged; `503` if the link is down, `504` if
/// no reply came in time. Returns `(turn_id, text, error)`.
async fn send_control_and_await_reply(
    state: &AppState,
    control: Inbound,
    what: &str,
) -> Result<(String, String, Option<String>), (StatusCode, String)> {
    let (tx, mut rx) = mpsc::channel::<TurnEvent>(8);
    state
        .turns
        .register_waiter(&control.conversation_ref, &control.idempotency_key, tx.clone());
    state
        .outbox_tx
        .send(Outbox::Inbound(Box::new(control)))
        .await
        .map_err(|_| {
            state.turns.forget_waiter(&tx);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "coordinator link down".to_string(),
            )
        })?;
    match await_control_reply(&mut rx, CANCEL_REPLY_TIMEOUT).await {
        Some((turn_id, text, error)) => {
            state.turns.release(&turn_id);
            state.turns.mark_acked(&turn_id);
            let _ = state
                .outbox_tx
                .send(Outbox::Ack(Ack {
                    turn_id: turn_id.clone(),
                    native_message_id: format!("http:{what}:{turn_id}"),
                    error: None,
                }))
                .await;
            Ok((turn_id, text, error))
        }
        None => {
            state.turns.forget_waiter(&tx);
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                format!("no reply from the coordinator to the {what} request"),
            ))
        }
    }
}

#[derive(Deserialize)]
struct ApprovalDecisionRequest {
    user: String,
    conversation_ref: String,
    approval_id: String,
    /// `"approve"` or `"deny"`.
    decision: String,
    arguments_sha256: String,
}

/// `POST /approval`: sends an approve/deny control for a pending approval
/// (docs/specs/2026-11-20-v2-structured-approvals.md section 4.4) and returns the coordinator's single reply the way
/// `/cancel` does: `accepted: true` only when the reply carries no error (the coordinator answers "Approved." or
/// "Denied." immediately; the real outcome follows as an `approval_resolved` event); the coded error otherwise
/// (e.g. `no_pending_approval`, `approval_control_not_supported`); `504` when it never replied.
async fn post_approval(
    State(state): State<Arc<AppState>>,
    Json(req): Json<ApprovalDecisionRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let approve = match req.decision.as_str() {
        "approve" => true,
        "deny" => false,
        _ => return Err((StatusCode::BAD_REQUEST, "decision must be \"approve\" or \"deny\"".to_string())),
    };
    let control = build_approval_control(
        &req.conversation_ref,
        &req.user,
        approve,
        &req.approval_id,
        &req.arguments_sha256,
    );
    let (_, text, error) = send_control_and_await_reply(&state, control, "approval").await?;
    Ok(Json(serde_json::json!({
        "accepted": error.is_none(),
        "text": text,
        "error": error,
    })))
}

type EventStream = BoxStream<'static, Result<Event, Infallible>>;

/// The SSE payload for one streamed delta. Used whether or not this adapter
/// declared `streaming: true` at Register -- a coordinator that ignores a
/// declared `streaming: false` and sends chunks anyway still gets a correct
/// rendering, since declaring a preference doesn't license mishandling the
/// other shape.
fn render_chunk(delta: &str) -> serde_json::Value {
    serde_json::json!({ "delta": delta })
}

/// The SSE payload for the final message, whether it arrives after zero
/// chunks (bare OutboundEnd -- the `streaming: false` shape) or after N
/// chunks (OutboundStart -> N x OutboundChunk -> OutboundEnd).
///
/// Attachments are echoed as refs; the adapter does not fetch them (a client
/// fetches `GET <blob base>/v1/blobs/<sha256>` with the instance credential).
/// Links are rendered as data, never fetched. Absent keys when empty.
fn render_attachments(a: &[AttachmentRef]) -> serde_json::Value {
    a.iter()
        .map(|a| serde_json::json!({"uri": a.uri, "mime": a.mime, "size": a.size, "sha256": a.sha256, "name": a.name}))
        .collect()
}

/// The `approval_request` SSE data: the `Approval` with its proto field names, plus the canonical arguments string
/// and the text prompt. `source_json` / `reasons_json` are passed through as the JSON strings the proto carries.
fn render_approval_request(r: &kubeclaw_proto::channel::ApprovalRequest) -> serde_json::Value {
    let default = kubeclaw_proto::channel::Approval::default();
    let a = r.approval.as_ref().unwrap_or(&default);
    serde_json::json!({
        "approval": {
            "id": a.id,
            "state": a.state,
            "resolution": a.resolution,
            "tool": a.tool,
            "source_json": a.source_json,
            "reasons_json": a.reasons_json,
            "rewritten_by": a.rewritten_by,
            "arguments_sha256": a.arguments_sha256,
            "turn_id": a.turn_id,
            "channel_instance": a.channel_instance,
            "conversation_ref": a.conversation_ref,
            "created_at": a.created_at,
            "expires_at": a.expires_at,
            "decided_at": a.decided_at,
        },
        "arguments_json": r.arguments_json,
        "prompt_text": r.prompt_text,
    })
}

/// A `ThinkingDelta` as the SSE `thinking` event's data. The text is untrusted model output: it only ever travels as a JSON string
/// value (escaped by serialization), never interpreted, logged or acted on.
fn render_thinking(e: &kubeclaw_proto::channel::ThinkingDelta) -> serde_json::Value {
    serde_json::json!({
        "turn_id": e.turn_id,
        "model_call": e.model_call,
        "text": e.text_delta,
        "redacted": e.redacted,
    })
}

/// A `ToolActivityEvent` as the SSE `tool_activity` event's data. The detail fields are present only when the frame carries
/// them (a STATUS frame has none), so a client can tell the levels apart.
fn render_tool_activity(e: &kubeclaw_proto::channel::ToolActivityEvent) -> serde_json::Value {
    let phase = match ToolActivityPhase::try_from(e.phase) {
        Ok(ToolActivityPhase::Started) => "started",
        Ok(ToolActivityPhase::Finished) => "finished",
        _ => "unspecified",
    };
    let mut v = serde_json::json!({
        "turn_id": e.turn_id,
        "conversation": e.conversation_ref,
        "call_index": e.call_index,
        "tool": e.tool,
        "phase": phase,
    });
    if phase == "finished" {
        v["ok"] = serde_json::json!(e.ok);
        if !e.code.is_empty() {
            v["code"] = serde_json::json!(e.code);
        }
    }
    if !e.arguments_json.is_empty() {
        v["arguments_json"] = serde_json::json!(e.arguments_json);
    }
    if e.arguments_truncated {
        v["arguments_truncated"] = serde_json::json!(true);
    }
    if !e.result_text.is_empty() {
        v["result_text"] = serde_json::json!(e.result_text);
    }
    if e.result_truncated {
        v["result_truncated"] = serde_json::json!(true);
    }
    v
}

fn render_approval_resolved(r: &kubeclaw_proto::channel::ApprovalResolved) -> serde_json::Value {
    serde_json::json!({
        "approval_id": r.approval_id,
        "state": r.state,
        "resolution": r.resolution,
        "conversation_ref": r.conversation_ref,
    })
}

fn render_done(
    text: &str,
    attachments: &[AttachmentRef],
    consulted_links: &[Link],
    tool_failures: &[ToolFailure],
) -> serde_json::Value {
    let mut v = serde_json::json!({ "done": true, "text": text });
    if !attachments.is_empty() {
        v["attachments"] = render_attachments(attachments);
    }
    if !consulted_links.is_empty() {
        v["consulted_links"] = consulted_links
            .iter()
            .map(|l| serde_json::json!({"uri": l.uri, "title": l.title}))
            .collect();
    }
    if !tool_failures.is_empty() {
        // Codes and messages are passed through verbatim: an unknown code is rendered by its message (the guide's rule).
        v["tool_failures"] = tool_failures
            .iter()
            .map(|f| serde_json::json!({"tool": f.tool, "code": f.code, "message": f.message}))
            .collect();
    }
    v
}

fn final_only_stream(p: DonePayload) -> Sse<EventStream> {
    let event =
        Event::default().data(render_done(&p.text, &p.attachments, &p.consulted_links, &p.tool_failures).to_string());
    Sse::new(Box::pin(stream::once(async move { Ok(event) })))
}

async fn healthz() -> &'static str {
    "ok"
}

/// The real production `Router` -- factored out of `main` (final-review fix,
/// I1) so a test can exercise the SAME layer stack `main` serves with,
/// specifically the `/message` route's `DefaultBodyLimit::max(8 MiB)` (A12).
/// Every pre-existing test that calls `post_message` directly as a bare fn
/// bypasses this entirely; a test that wants to prove the raised body limit
/// itself must go through this fn via `tower::ServiceExt::oneshot`, not
/// reconstruct an equivalent-looking `Router` of its own that could drift
/// from what `main` actually serves.
fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/message",
            post(post_message).layer(DefaultBodyLimit::max(8 * 1024 * 1024)),
        )
        .route("/cancel", post(post_cancel))
        .route("/approval", post(post_approval))
        .route("/healthz", get(healthz))
        .route("/unsolicited", get(get_unsolicited))
        .route("/history", get(get_history))
        .route("/delete", post(post_delete))
        .route("/sent", get(get_sent))
        .route("/v1/conversations/:conversation_ref/inbox", get(get_inbox))
        .with_state(state)
}

/// `GET /unsolicited`: the Ends of turns nobody asked for (G5b vehicle; see `Unsolicited`).
///
/// UNAUTHENTICATED test vehicle: it returns the reply text of every unsolicited turn to any caller. It exists so
/// the e2e suite can observe a background task's follow-up; never expose this adapter's port to untrusted peers.
async fn get_unsolicited(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let ends: Vec<serde_json::Value> = state
        .turns
        .unsolicited_snapshot()
        .into_iter()
        .map(|u| {
            let mut v = serde_json::json!({"turn_id": u.turn_id, "text": u.text, "error": u.error});
            if !u.attachments.is_empty() {
                v["attachments"] = render_attachments(&u.attachments);
            }
            v
        })
        .collect();
    Json(serde_json::json!({ "ends": ends }))
}

/// `GET /v1/conversations/{conversation_ref}/inbox`: returns and clears the Ends stored for that conversation (those
/// that had no waiting request: schedules, tasks, redeliveries after a restart).
///
/// Caller scoping: this adapter has no caller authentication (its `/message` trusts the `user` field, and `/history`,
/// `/unsolicited`, `/sent` are open test endpoints), so the only scope there is is the conversation: a caller names the
/// conversation it owns in the path and gets exactly that inbox; another conversation's inbox is a different path
/// and a different caller gets an empty list for a ref it did not use. It never answers 403 because it has no
/// identity to refuse. Never expose this adapter's port to untrusted peers.
async fn get_inbox(
    State(state): State<Arc<AppState>>,
    axum::extract::Path(conversation_ref): axum::extract::Path<String>,
) -> Json<serde_json::Value> {
    let ends: Vec<serde_json::Value> = state
        .turns
        .inbox_take(&conversation_ref)
        .into_iter()
        .map(|u| serde_json::json!({"turn_id": u.turn_id, "text": u.text, "error": u.error}))
        .collect();
    Json(serde_json::json!({ "ends": ends }))
}

#[derive(Deserialize)]
struct SentQuery {
    conversation: String,
    key: String,
}

/// TEST VEHICLE (D4): shows whether this adapter still holds its stored copy of an Inbound's text.
///
/// UNAUTHENTICATED test vehicle: it returns the stored text of any message of this instance to any caller. Never expose
/// this adapter's port to untrusted peers.
async fn get_sent(
    State(state): State<Arc<AppState>>,
    Query(q): Query<SentQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    state
        .turns
        .sent(&q.conversation, &q.key)
        .map(|t| Json(serde_json::json!({"text": t})))
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
struct HistoryQuery {
    conversation: String,
    #[serde(default)]
    before: String,
    #[serde(default)]
    limit: u32,
}

/// The HTTP status a `History` rpc failure is reported with.
fn history_status(code: tonic::Code) -> StatusCode {
    match code {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn history_json(r: kubeclaw_proto::channel::HistoryResponse) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = r
        .messages
        .into_iter()
        .map(|m| {
            serde_json::json!({
                "id": m.id,
                "role": m.role,
                "text": m.text,
                "ts": m.ts,
                "native_identity": m.native_identity,
                "attachments": m.attachments.into_iter().map(|a| serde_json::json!({
                    "uri": a.uri, "mime": a.mime, "size": a.size, "sha256": a.sha256, "name": a.name,
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::json!({ "messages": messages, "next_before": r.next_before })
}

/// `GET /history?conversation=<ref>&before=&limit=`: reads the transcript back over the coordinator's `History` rpc, using
/// this adapter's own credential (re-read from the file each call, like `connect_once`).
///
/// UNAUTHENTICATED test vehicle: it returns the full transcript of any conversation of this instance to any caller. It exists so
/// the e2e suite can observe `History`; never expose this adapter's port to untrusted peers.
async fn get_history(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let bad_gateway = |what: &str, e: &dyn std::fmt::Display| {
        tracing::warn!(error = %e, "{what}");
        (StatusCode::BAD_GATEWAY, what.to_string())
    };
    let credential = std::fs::read_to_string(&state.cfg.credential_file)
        .map_err(|e| bad_gateway("reading the channel credential failed", &e))?
        .trim()
        .to_string();
    let channel = coordinator_endpoint(&state.cfg.coordinator_addr)
        .map_err(|e| bad_gateway("coordinator address is invalid", &e))?
        .connect()
        .await
        .map_err(|e| bad_gateway("connecting to the coordinator failed", &e))?;
    let mut req = Request::new(kubeclaw_proto::channel::HistoryRequest {
        conversation_ref: q.conversation,
        before: q.before,
        limit: q.limit,
    });
    let md = req.metadata_mut();
    md.insert(
        CRED_HEADER,
        MetadataValue::try_from(credential.as_str())
            .map_err(|e| bad_gateway("the channel credential is not valid metadata", &e))?,
    );
    md.insert(
        INSTANCE_HEADER,
        MetadataValue::try_from(state.cfg.instance_id.as_str())
            .map_err(|e| bad_gateway("the instance id is not valid metadata", &e))?,
    );
    match ChannelServiceClient::new(channel).history(req).await {
        Ok(r) => Ok(Json(history_json(r.into_inner()))),
        Err(s) => Err((history_status(s.code()), s.message().to_string())),
    }
}

#[derive(Deserialize)]
struct DeleteBody {
    conversation: String,
}

/// The HTTP status a `DeleteConversation` rpc failure is reported with.
fn delete_status(code: tonic::Code) -> StatusCode {
    match code {
        tonic::Code::NotFound => StatusCode::NOT_FOUND,
        tonic::Code::InvalidArgument => StatusCode::BAD_REQUEST,
        tonic::Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        tonic::Code::Aborted => StatusCode::CONFLICT,
        tonic::Code::Unimplemented => StatusCode::NOT_IMPLEMENTED,
        _ => StatusCode::BAD_GATEWAY,
    }
}

/// `POST /delete` `{"conversation": "<ref>"}`: erases the conversation over the coordinator's `DeleteConversation` rpc with
/// this adapter's own credential (re-read from the file each call, like `get_history`). 204 on success.
///
/// UNAUTHENTICATED test vehicle: it lets any caller erase any conversation of this instance. It exists so the e2e suite can
/// observe `DeleteConversation`; never expose this adapter's port to untrusted peers and do not copy it.
async fn post_delete(
    State(state): State<Arc<AppState>>,
    Json(body): Json<DeleteBody>,
) -> Result<StatusCode, (StatusCode, String)> {
    let bad_gateway = |what: &str, e: &dyn std::fmt::Display| {
        tracing::warn!(error = %e, "{what}");
        (StatusCode::BAD_GATEWAY, what.to_string())
    };
    let credential = std::fs::read_to_string(&state.cfg.credential_file)
        .map_err(|e| bad_gateway("reading the channel credential failed", &e))?
        .trim()
        .to_string();
    let channel = coordinator_endpoint(&state.cfg.coordinator_addr)
        .map_err(|e| bad_gateway("coordinator address is invalid", &e))?
        .connect()
        .await
        .map_err(|e| bad_gateway("connecting to the coordinator failed", &e))?;
    let mut req = Request::new(kubeclaw_proto::channel::DeleteConversationRequest {
        conversation_ref: body.conversation,
    });
    let md = req.metadata_mut();
    md.insert(
        CRED_HEADER,
        MetadataValue::try_from(credential.as_str())
            .map_err(|e| bad_gateway("the channel credential is not valid metadata", &e))?,
    );
    md.insert(
        INSTANCE_HEADER,
        MetadataValue::try_from(state.cfg.instance_id.as_str())
            .map_err(|e| bad_gateway("the instance id is not valid metadata", &e))?,
    );
    match ChannelServiceClient::new(channel)
        .delete_conversation(req)
        .await
    {
        Ok(_) => Ok(StatusCode::NO_CONTENT),
        Err(s) => Err((delete_status(s.code()), s.message().to_string())),
    }
}

async fn post_message(
    State(state): State<Arc<AppState>>,
    Json(req): Json<MessageRequest>,
) -> Result<Sse<EventStream>, (StatusCode, String)> {
    if exceeds_limit(&req.text, state.cfg.max_message_bytes) {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "text exceeds max_message_bytes={}",
                state.cfg.max_message_bytes
            ),
        ));
    }

    let ckey = cache_key(&req.conversation, &req.user, &req.idempotency_key);
    match state.idempotency.check_or_reserve(&ckey) {
        IdemState::Done(p) => return Ok(final_only_stream(p)),
        IdemState::Pending(p) => return Ok(final_only_stream(await_pending(p).await)),
        IdemState::New => {}
    }

    let credential = std::fs::read_to_string(&state.cfg.credential_file)
        .map_err(|e| {
            release_idempotency_reservation(
                &state.idempotency,
                &ckey,
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("reading credential file failed: {e}"),
                ),
            )
        })?
        .trim()
        .to_string();
    let mut attachment_refs = Vec::with_capacity(req.attachments.len());
    for upload in &req.attachments {
        let a = upload_attachment(
            &state.http,
            &state.cfg.blob_base_url,
            &state.cfg.instance_id,
            &credential,
            upload,
        )
        .await
        .map_err(|e| {
            release_idempotency_reservation(&state.idempotency, &ckey, e)
        })?;
        attachment_refs.push(a);
    }

    state
        .turns
        .store_sent(&req.conversation, &req.idempotency_key, &req.text);
    let (tx, mut rx) = mpsc::channel::<TurnEvent>(32);
    state
        .turns
        .register_waiter(&req.conversation, &req.idempotency_key, tx.clone());

    let mut inbound = build_inbound(
        &req.conversation,
        &req.user,
        &req.text,
        &req.idempotency_key,
        attachment_refs,
    );
    inbound.conversation_kind = conversation_kind_of(req.kind.as_deref());
    state
        .turns
        .track_inflight(
            &inflight_key(&req.conversation, &req.idempotency_key),
            inbound.clone(),
            tx,
        );
    state
        .outbox_tx
        .send(Outbox::Inbound(Box::new(inbound)))
        .await
        .map_err(|_| {
            state
                .turns
                .untrack_inflight(&inflight_key(&req.conversation, &req.idempotency_key));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "coordinator link down".to_string(),
            )
        })?;

    let idem = req.idempotency_key.clone();
    let inflight = inflight_key(&req.conversation, &req.idempotency_key);
    let idem_cache = state.idempotency.clone();
    let outbox_tx = state.outbox_tx.clone();
    let turns = state.turns.clone();

    // The turn's bookkeeping (completing the idempotency cache, releasing the
    // TurnBinder slot, sending the Ack) must happen regardless of whether the
    // original HTTP client is still around to read the SSE response -- a
    // client that disconnects early (a proxy timeout, an impatient caller)
    // must not leave a *different*, concurrently pending request for the
    // same idempotency_key waiting forever on a completion that never
    // arrives. So this runs as its own task, decoupled from the response
    // stream below: it owns `rx` and always drains it to completion, while
    // forwarding renderable events to `render_rx` purely for display. If the
    // HTTP response is dropped early, only `render_tx` stops being read;
    // this task keeps going.
    let (render_tx, mut render_rx) = mpsc::channel::<TurnEvent>(32);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                TurnEvent::Chunk(delta) => {
                    let _ = render_tx.send(TurnEvent::Chunk(delta)).await;
                }
                TurnEvent::Typing { conversation, typing } => {
                    let _ = render_tx.send(TurnEvent::Typing { conversation, typing }).await;
                }
                TurnEvent::Approval { event, data } => {
                    let _ = render_tx.send(TurnEvent::Approval { event, data }).await;
                }
                TurnEvent::Activity { data } => {
                    let _ = render_tx.send(TurnEvent::Activity { data }).await;
                }
                TurnEvent::Thinking { data } => {
                    let _ = render_tx.send(TurnEvent::Thinking { data }).await;
                }
                TurnEvent::Done {
                    turn_id,
                    text,
                    error,
                    attachments,
                    consulted_links,
                    tool_failures,
                } => {
                    // An error turn carries no attachments or links (it keeps its tool failures).
                    let (attachments, consulted_links) = if error.is_some() {
                        (vec![], vec![])
                    } else {
                        (attachments, consulted_links)
                    };
                    let shown = error.unwrap_or(text);
                    idem_cache.complete(
                        &ckey,
                        DonePayload {
                            text: shown.clone(),
                            attachments: attachments.clone(),
                            consulted_links: consulted_links.clone(),
                            tool_failures: tool_failures.clone(),
                        },
                    );
                    // The client that asked has gone away (its SSE response was dropped): the End reached nobody.
                    let gone = render_tx.is_closed();
                    turns.mark_acked(&turn_id);
                    turns.release(&turn_id);
                    turns.untrack_inflight(&inflight);
                    let _ = outbox_tx
                        .send(Outbox::Ack(Ack {
                            turn_id: turn_id.clone(),
                            native_message_id: format!("http:{idem}"),
                            error: gone.then(|| kubeclaw_proto::channel::Error {
                                code: "recipient_gone".to_string(),
                                message: String::new(),
                            }),
                        }))
                        .await;
                    let _ = render_tx
                        .send(TurnEvent::Done {
                            turn_id,
                            text: shown,
                            error: None,
                            attachments,
                            consulted_links,
                            tool_failures,
                        })
                        .await;
                    break;
                }
            }
        }
    });

    let stream = async_stream::stream! {
        while let Some(ev) = render_rx.recv().await {
            match ev {
                TurnEvent::Chunk(delta) => {
                    yield Ok(Event::default().data(render_chunk(&delta).to_string()));
                }
                TurnEvent::Typing { conversation, typing } => {
                    yield Ok(Event::default().event("typing").data(render_typing(&conversation, typing).to_string()));
                }
                TurnEvent::Approval { event, data } => {
                    yield Ok(Event::default().event(event).data(data.to_string()));
                }
                TurnEvent::Activity { data } => {
                    yield Ok(Event::default().event("tool_activity").data(data.to_string()));
                }
                TurnEvent::Thinking { data } => {
                    yield Ok(Event::default().event("thinking").data(data.to_string()));
                }
                TurnEvent::Done { text, attachments, consulted_links, tool_failures, .. } => {
                    yield Ok(Event::default().data(render_done(&text, &attachments, &consulted_links, &tool_failures).to_string()));
                    break;
                }
            }
        }
    };

    Ok(Sse::new(Box::pin(stream)))
}

// ---------- coordinator link ----------

fn is_duplicate_delivery(e: &kubeclaw_proto::channel::OutboundEnd) -> bool {
    e.error
        .as_ref()
        .is_some_and(|err| err.code == "duplicate_delivery")
}

/// Strict binding (an End never claims a waiter by the legacy oldest-waiter rule) is enabled by the presence of
/// `turns.ack_outbox`, i.e. for an adapter that declared `acks`.
async fn dispatch(msg: CoordinatorMsg, turns: &TurnBinder, declared: &Declared) {
    match msg.payload {
        Some(coordinator_msg::Payload::OutboundStart(s)) => {
            turns.on_start(&s.turn_id, &s.conversation_ref, &s.idempotency_key, s.origin);
            turns.on_start_flagged(
                &s.turn_id,
                &s.conversation_ref,
                &s.idempotency_key,
                s.inbound_consumed_secret,
            );
        }
        Some(coordinator_msg::Payload::OutboundChunk(c)) => {
            if let Some(tx) = turns.resolve(&c.turn_id) {
                let _ = tx.send(TurnEvent::Chunk(c.text_delta)).await;
            }
        }
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            let conversation = turns.end_conversation(&e.turn_id, &e.conversation_ref);
            turns.on_end_flagged(&e.turn_id, &e.conversation_ref, e.inbound_consumed_secret);
            if is_duplicate_delivery(&e) {
                turns.on_duplicate_end(&e.turn_id);
                // The coordinator stores this End for an `acks` instance: acknowledge it (once), render nothing.
                turns
                    .ack(&e.turn_id, format!("http:duplicate:{}", e.turn_id), None)
                    .await;
                return;
            }
            if turns.is_acked(&e.turn_id) {
                // A repeat of a delivered turn: acknowledge again, render nothing.
                turns.forget_unclaimed(&e.turn_id);
                turns
                    .ack(&e.turn_id, format!("http:repeat:{}", e.turn_id), None)
                    .await;
                return;
            }
            let error = e.error.map(|err| format!("{err:?}"));
            let waiter = if turns.ack_outbox.get().is_some() {
                turns.peek_bound(&e.turn_id)
            } else {
                turns.resolve(&e.turn_id)
            };
            if let Some(tx) = waiter {
                let turn_id = e.turn_id.clone();
                let sent = tx
                    .send(TurnEvent::Done {
                        turn_id: e.turn_id,
                        text: e.text,
                        error,
                        // The coordinator never sends undeclared extras;
                        // ignoring them here is defence in depth.
                        attachments: if declared.attachments {
                            e.attachments
                        } else {
                            vec![]
                        },
                        consulted_links: if declared.consulted_links {
                            e.consulted_links
                        } else {
                            vec![]
                        },
                        tool_failures: if declared.tool_events {
                            e.tool_failures
                        } else {
                            vec![]
                        },
                    })
                    .await;
                if sent.is_err() {
                    // The bound request is gone (its receiver was dropped): nobody saw this End.
                    turns.release(&turn_id);
                    turns
                        .ack(&turn_id, String::new(), Some("recipient_gone"))
                        .await;
                }
            } else {
                turns.forget_unclaimed(&e.turn_id);
                let end = Unsolicited {
                    turn_id: e.turn_id.clone(),
                    text: e.text,
                    error,
                    attachments: if declared.attachments { e.attachments } else { vec![] },
                };
                turns.record_unsolicited(end.turn_id.clone(), end.text.clone(), end.error.clone(), end.attachments.clone());
                turns.inbox_push(&conversation, end);
                turns
                    .ack(&e.turn_id, format!("http:inbox:{}", e.turn_id), None)
                    .await;
            }
        }
        Some(coordinator_msg::Payload::Registered(r)) => {
            tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
        }
        Some(coordinator_msg::Payload::Presence(p)) => {
            if let Some(tx) = turns.peek_bound(&p.turn_id) {
                let _ = tx
                    .send(TurnEvent::Typing {
                        conversation: p.conversation_ref,
                        typing: p.typing,
                    })
                    .await;
            }
        }
        // Redact is only sent to adapters that declared Features.redaction; this one does not.
        Some(coordinator_msg::Payload::Redact(_)) | None => {}
        // Approval frames are sent only to a session that declared Features.approvals, and are live-only. The request
        // names its turn (`approval.turn_id`), so it is shown on the SSE stream of the `POST /message` that is
        // waiting on that turn; the resolution (no turn id) follows to the same stream. With no such waiter
        // (an unsolicited turn, a client that went away) the frame is dropped: nothing is stored or resent.
        Some(coordinator_msg::Payload::ApprovalRequest(r)) => {
            if let Some(a) = r.approval.as_ref() {
                if let Some(tx) = turns.peek_bound(&a.turn_id) {
                    let data = render_approval_request(&r);
                    turns.track_approval(&a.id, tx.clone());
                    let _ = tx.send(TurnEvent::Approval { event: "approval_request", data }).await;
                }
            }
        }
        Some(coordinator_msg::Payload::ApprovalResolved(r)) => {
            if let Some(tx) = turns.take_approval_waiter(&r.approval_id) {
                let data = render_approval_resolved(&r);
                let _ = tx.send(TurnEvent::Approval { event: "approval_resolved", data }).await;
            }
        }
        // Sent only to a session whose effective tool activity for the turn is at least STATUS; live-only. Shown on the
        // SSE stream of the request waiting on the turn; with no such waiter the frame is dropped (never stored or resent).
        Some(coordinator_msg::Payload::ToolActivityEvent(e)) => {
            if let Some(tx) = turns.peek_bound(&e.turn_id) {
                let _ = tx.send(TurnEvent::Activity { data: render_tool_activity(&e) }).await;
            }
        }
        // Sent only to a session whose effective thinking level for the turn is STREAM; live-only, like tool activity: shown on the
        // SSE stream of the request waiting on the turn, dropped with no such waiter.
        Some(coordinator_msg::Payload::ThinkingDelta(e)) => {
            if let Some(tx) = turns.peek_bound(&e.turn_id) {
                let _ = tx.send(TurnEvent::Thinking { data: render_thinking(&e) }).await;
            }
        }
    }
}

// The outbound stream handed to tonic's `session` call must be `'static`
// (it's boxed into the request body for the lifetime of the RPC), so the
// shared receiver can't be borrowed `&mut` across a reconnect the way a
// plain function parameter would suggest -- it has to be an owned handle
// the stream generator can hold onto directly. An async Mutex around the
// single mpsc::Receiver lets every reconnect attempt lock it, drain it
// until the connection drops, then release it for the next attempt, while
// AppState's outbox_tx (cloned into every HTTP handler) keeps working
// across reconnects unchanged.
type SharedOutboxRx = Arc<tokio::sync::Mutex<mpsc::Receiver<Outbox>>>;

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
    turns: Arc<TurnBinder>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let credential = std::fs::read_to_string(&cfg.credential_file)?
        .trim()
        .to_string();

    let channel = coordinator_endpoint(&cfg.coordinator_addr)?
        .connect()
        .await?;
    let mut client = ChannelServiceClient::new(channel);

    let register = cfg.register();
    let replay_turns = turns.clone();
    let outbound = async_stream::stream! {
        // Register MUST be the first message on every (re)connect, before
        // any Inbound -- it's the only way the coordinator learns our
        // instance_id, channel_type and declared Features.
        yield ChannelMsg { payload: Some(channel_msg::Payload::Register(register)) };
        // Replay what the previous session never got a reply for, with the same idempotency_keys.
        for inbound in replay_turns.replay_inflight() {
            yield ChannelMsg { payload: Some(channel_msg::Payload::Inbound(inbound)) };
        }
        let mut rx = outbox_rx.lock().await;
        while let Some(item) = rx.recv().await {
            yield match item {
                Outbox::Inbound(i) => ChannelMsg { payload: Some(channel_msg::Payload::Inbound(*i)) },
                Outbox::Ack(a) => ChannelMsg { payload: Some(channel_msg::Payload::Ack(a)) },
            };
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
        dispatch(msg, &turns, &Declared::from(cfg)).await;
    }
    Ok(())
}

/// Reconnects and re-registers on any stream failure instead of exiting --
/// the coordinator dials nobody (S6.1: "the channel dials in"), so a dead
/// process here means a permanently silent channel until an operator
/// notices, not a coordinator-side retry.
async fn run_channel_link(cfg: Config, outbox_rx: mpsc::Receiver<Outbox>, turns: Arc<TurnBinder>) {
    let outbox_rx: SharedOutboxRx = Arc::new(tokio::sync::Mutex::new(outbox_rx));
    let mut backoff = MIN_BACKOFF;
    loop {
        let outcome = connect_once(&cfg, outbox_rx.clone(), turns.clone()).await;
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
/// Ceiling for a rejected credential. The coordinator answers a mismatch
/// with `Unauthenticated` rather than a clean close, so this must back off
/// instead of hot-looping -- but the usual cause is a Secret the kubelet has
/// not re-synced yet, and `connect_once` re-reads the file every attempt, so
/// recovery should take seconds, not the 30s generic ceiling.
const MAX_AUTH_BACKOFF: Duration = Duration::from_secs(2);

/// Returns (how long to sleep now, the backoff to carry into the next attempt).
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

    let (outbox_tx, outbox_rx) = mpsc::channel::<Outbox>(256);
    let turns = Arc::new(TurnBinder::default());
    // This adapter declares `acks` (Config::register): acknowledge every End it takes.
    let _ = turns.ack_outbox.set(outbox_tx.clone());

    tokio::spawn(run_channel_link(cfg.clone(), outbox_rx, turns.clone()));

    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        outbox_tx,
        turns,
        idempotency: Arc::new(IdempotencyCache::default()),
        http: reqwest::Client::new(),
    });

    let app = build_router(state);

    let listener = tokio::net::TcpListener::bind(&cfg.http_bind).await.unwrap();
    // Report the address actually bound, as a single stable stdout line,
    // before serving. This is a real production improvement, not test-only
    // scaffolding: `KUBECLAW_HTTP_BIND=127.0.0.1:0` (or `0.0.0.0:0`) is a
    // legitimate deployment configuration, and a server that binds an
    // ephemeral port should say where it ended up. It also happens to be
    // the only way a test that spawns this adapter as a child process can
    // learn its real port with no bind/close/rebind-by-number race.
    let bound_addr = listener.local_addr().unwrap();
    println!("KUBECLAW_HTTP_BOUND={bound_addr}");
    tracing::info!(%bound_addr, "http channel adapter listening");
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_status_maps_the_rpc_codes_an_adapter_must_distinguish() {
        assert_eq!(delete_status(tonic::Code::NotFound), StatusCode::NOT_FOUND);
        assert_eq!(
            delete_status(tonic::Code::Unauthenticated),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(delete_status(tonic::Code::Aborted), StatusCode::CONFLICT);
        assert_eq!(
            delete_status(tonic::Code::Unimplemented),
            StatusCode::NOT_IMPLEMENTED
        );
        assert_eq!(
            delete_status(tonic::Code::InvalidArgument),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            delete_status(tonic::Code::Internal),
            StatusCode::BAD_GATEWAY
        );
    }

    #[test]
    fn history_statuses_and_json_shape() {
        assert_eq!(history_status(tonic::Code::NotFound), StatusCode::NOT_FOUND);
        assert_eq!(
            history_status(tonic::Code::InvalidArgument),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            history_status(tonic::Code::Unauthenticated),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            history_status(tonic::Code::Internal),
            StatusCode::BAD_GATEWAY
        );
        let j = history_json(kubeclaw_proto::channel::HistoryResponse {
            messages: vec![kubeclaw_proto::channel::HistoryMessage {
                id: "7".into(),
                role: "user".into(),
                text: "hi".into(),
                ts: 5,
                native_identity: "U1".into(),
                attachments: vec![],
            }],
            next_before: "m7".into(),
        });
        assert_eq!(j["messages"][0]["text"], "hi");
        assert_eq!(j["messages"][0]["native_identity"], "U1");
        assert_eq!(j["next_before"], "m7");
    }

    // ---- G5a cancel ----

    #[test]
    fn build_cancel_is_a_wellformed_cancel_inbound() {
        let i = build_cancel("conv-1", "U1");
        assert_eq!(i.control, kubeclaw_proto::channel::Control::Cancel as i32);
        assert_eq!(
            (i.conversation_ref.as_str(), i.native_identity.as_str()),
            ("conv-1", "U1")
        );
        assert!(i.text.is_empty() && i.attachments.is_empty());
        assert!(i.signed_payload.is_empty() && i.signed_request.is_none());
    }

    #[test]
    fn every_cancel_carries_its_own_non_empty_idempotency_key() {
        let a = build_cancel("conv-1", "U1");
        let b = build_cancel("conv-1", "U1");
        assert!(!a.idempotency_key.is_empty() && !b.idempotency_key.is_empty());
        assert_ne!(a.idempotency_key, b.idempotency_key);
    }

    #[test]
    fn a_forgotten_waiter_does_not_claim_the_next_turn() {
        let (tx1, _rx1) = mpsc::channel::<TurnEvent>(1);
        let (tx2, _rx2) = mpsc::channel::<TurnEvent>(1);
        // Positive control: without forgetting, the FIFO head claims the first message.
        let kept = TurnBinder::default();
        kept.register_waiter("", "k1", tx1.clone());
        kept.register_waiter("", "k2", tx2.clone());
        assert!(kept.resolve("t").unwrap().same_channel(&tx1));
        // A waiter that will never be served (a cancel that timed out) is removed.
        let binder = TurnBinder::default();
        binder.register_waiter("", "k1", tx1.clone());
        binder.register_waiter("", "k2", tx2.clone());
        binder.forget_waiter(&tx1);
        assert!(binder.resolve("t").unwrap().same_channel(&tx2));
    }

    #[test]
    fn only_the_positive_ack_text_is_a_successful_cancel() {
        // R4: success is the coordinator's ack, NOT the absence of an error.
        assert!(cancel_succeeded("cancelled", &None));
        assert!(
            !cancel_succeeded("something else entirely", &None),
            "no error is not enough"
        );
        assert!(!cancel_succeeded("", &None));
        assert!(!cancel_succeeded(
            "cancelled",
            &Some("Error { code: \"nothing_to_cancel\" }".into())
        ));
    }

    #[tokio::test]
    async fn a_cancel_without_a_reply_is_none_and_a_reply_is_returned() {
        // Silence is NOT success (spec R4): no event within the timeout is `None`.
        let (_tx, mut rx) = mpsc::channel::<TurnEvent>(1);
        assert!(await_control_reply(&mut rx, Duration::from_millis(50))
            .await
            .is_none());
        // Positive control: the coordinator's single reply End is returned.
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(1);
        tx.send(TurnEvent::Done {
            turn_id: "t1".into(),
            text: "cancelled".into(),
            error: None,
            attachments: vec![],
            consulted_links: vec![],
            tool_failures: vec![],
        })
        .await
        .unwrap();
        let (id, text, error) = await_control_reply(&mut rx, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(
            (id.as_str(), text.as_str(), error),
            ("t1", "cancelled", None)
        );
    }

    // ---- reconnect backoff ----

    fn failed(status: tonic::Status) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        Err(Box::new(status))
    }

    #[test]
    fn a_rejected_credential_waits_at_most_the_short_ceiling_not_the_generic_one() {
        let long = Duration::from_secs(16);
        // Control: same starting point, only the status code differs.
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

    #[test]
    fn oversized_message_is_rejected() {
        assert!(!exceeds_limit("short", 65_536));
        assert!(exceeds_limit(&"x".repeat(65_537), 65_536));
        assert!(!exceeds_limit(&"x".repeat(65_536), 65_536));
    }

    #[test]
    fn native_identity_is_never_namespaced() {
        let inbound = build_inbound("C1", "U123", "hello", "k1", vec![]);
        assert_eq!(inbound.native_identity, "U123");
        assert!(!inbound.native_identity.contains(':'));
        assert!(inbound.signed_payload.is_empty());
    }

    #[test]
    fn a_message_request_with_no_attachments_field_deserialises_to_an_empty_vec() {
        let req: MessageRequest = serde_json::from_str(
            r#"{"user":"u","conversation":"c","text":"hi","idempotency_key":"k"}"#,
        )
        .unwrap();
        assert!(req.attachments.is_empty());
    }

    // ---- A12 quality fix round: upload_attachment coverage ----

    fn attachment_upload(mime: &str, raw_bytes: &[u8]) -> AttachmentUpload {
        use base64::Engine;
        AttachmentUpload {
            mime: mime.to_string(),
            data_base64: base64::engine::general_purpose::STANDARD.encode(raw_bytes),
            name: None,
        }
    }

    #[tokio::test]
    async fn upload_attachment_returns_the_attachment_ref_on_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .and(wiremock::matchers::header("x-kubeclaw-instance", "inst-1"))
            .and(wiremock::matchers::bearer_token("cred-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "uri": "blob:sha256:abc",
                    "mime": "image/png",
                    "size": 5,
                    "sha256": "abc",
                })),
            )
            .mount(&server)
            .await;

        let http = reqwest::Client::new();
        let upload = attachment_upload("image/png", b"hello");
        let result = upload_attachment(&http, &server.uri(), "inst-1", "cred-1", &upload)
            .await
            .expect("upload must succeed");
        assert_eq!(result.uri, "blob:sha256:abc");
        assert_eq!(result.mime, "image/png");
        assert_eq!(result.size, 5);
        assert_eq!(result.sha256, "abc");
    }

    #[tokio::test]
    async fn upload_attachment_maps_every_coordinator_error_status_through_unchanged() {
        for status in [413u16, 415, 401, 500] {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path("/v1/blobs"))
                .respond_with(wiremock::ResponseTemplate::new(status).set_body_string("rejected"))
                .mount(&server)
                .await;
            let http = reqwest::Client::new();
            let upload = attachment_upload("image/png", b"hello");
            let (mapped_status, _) =
                upload_attachment(&http, &server.uri(), "inst-1", "cred-1", &upload)
                    .await
                    .expect_err(&format!("status {status} must be rejected"));
            assert_eq!(
                mapped_status.as_u16(),
                status,
                "coordinator status {status} must pass through unchanged"
            );
        }
    }

    #[tokio::test]
    async fn upload_attachment_bad_base64_is_rejected_with_no_network_call() {
        let server = wiremock::MockServer::start().await; // no mocks mounted
        let http = reqwest::Client::new();
        let upload = AttachmentUpload {
            mime: "image/png".to_string(),
            data_base64: "not valid base64!!".to_string(),
            name: None,
        };
        let (status, _) = upload_attachment(&http, &server.uri(), "inst-1", "cred-1", &upload)
            .await
            .expect_err("invalid base64 must be rejected");
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "a bad base64 payload must never reach the network"
        );
    }

    #[tokio::test]
    async fn upload_attachment_invalid_mime_header_is_bad_request_not_bad_gateway() {
        let server = wiremock::MockServer::start().await; // no mocks mounted
        let http = reqwest::Client::new();
        let upload = AttachmentUpload {
            mime: "not a valid header\nvalue".to_string(),
            data_base64: {
                use base64::Engine;
                base64::engine::general_purpose::STANDARD.encode(b"hello")
            },
            name: None,
        };
        let (status, _) = upload_attachment(&http, &server.uri(), "inst-1", "cred-1", &upload)
            .await
            .expect_err("an invalid mime header value must be rejected");
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "a bad caller input must not be mischaracterized as an upstream failure"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn upload_attachment_times_out_and_never_leaks_the_blob_server_address() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;
        // A client with a timeout far below the mock's delay -- proves
        // `upload_attachment`'s own `.timeout(BLOB_UPLOAD_TIMEOUT)` call is
        // load-bearing (this test doesn't rely on BLOB_UPLOAD_TIMEOUT's real
        // 60s value, which would make the test itself take 60s).
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(50))
            .build()
            .unwrap();
        let upload = attachment_upload("image/png", b"hello");
        let (status, body) = upload_attachment(&http, &server.uri(), "inst-1", "cred-1", &upload)
            .await
            .expect_err("a hung upload must time out, never hang forever");
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            body, ATTACHMENT_UPLOAD_FAILED,
            "a timeout must return the fixed generic body, not the reqwest error text"
        );
        assert!(
            !body.contains(&server.uri()),
            "the caller-facing error body must never contain the blob server's address"
        );
        assert!(
            !body.contains("127.0.0.1"),
            "nor any loopback address fragment"
        );
    }

    #[tokio::test]
    async fn upload_attachment_trims_a_trailing_slash_on_blob_base_url() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "uri": "blob:sha256:abc", "mime": "image/png", "size": 5, "sha256": "abc",
                })),
            )
            .mount(&server)
            .await;
        let http = reqwest::Client::new();
        let trailing_slash_url = format!("{}/", server.uri());
        let upload = attachment_upload("image/png", b"hello");
        let result = upload_attachment(&http, &trailing_slash_url, "inst-1", "cred-1", &upload)
            .await
            .expect("a trailing slash on blob_base_url must not produce a double-slash 404");
        assert_eq!(result.sha256, "abc");
    }

    // ---- A12 quality fix round: post_message-level Inbound coverage ----

    fn test_config(
        instance_id: &str,
        credential_file: &std::path::Path,
        blob_base_url: String,
    ) -> Config {
        Config {
            coordinator_addr: "http://127.0.0.1:1".to_string(), // never dialled by these tests
            instance_id: instance_id.to_string(),
            channel_type: "http".to_string(),
            credential_file: credential_file.to_string_lossy().to_string(),
            http_bind: "127.0.0.1:0".to_string(),
            max_message_bytes: 65_536,
            declare_streaming: true,
            declare_attachments: true,
            declare_consulted_links: true,
            declare_presence: false,
            declare_tool_events: false,
            declare_approvals: false,
            declare_reply_mode: ReplyMode::Unspecified,
            declare_tool_activity: ToolActivityLevel::ToolActivityUnspecified,
            declare_thinking: ThinkingLevel::ThinkingUnspecified,
            blob_base_url,
        }
    }

    fn test_state(
        blob_base_url: String,
        dir: &tempfile::TempDir,
    ) -> (Arc<AppState>, mpsc::Receiver<Outbox>) {
        let credential_path = dir.path().join("credential");
        std::fs::write(&credential_path, "test-credential").unwrap();
        let cfg = test_config("inst-1", &credential_path, blob_base_url);
        let (outbox_tx, outbox_rx) = mpsc::channel::<Outbox>(8);
        let state = Arc::new(AppState {
            cfg,
            outbox_tx,
            turns: Arc::new(TurnBinder::default()),
            idempotency: Arc::new(IdempotencyCache::default()),
            http: reqwest::Client::new(),
        });
        (state, outbox_rx)
    }

    #[tokio::test]
    async fn post_message_sends_no_inbound_when_an_attachment_upload_fails() {
        let server = wiremock::MockServer::start().await; // no mocks -> every upload 404s
        let dir = tempfile::tempdir().unwrap();
        let (state, mut outbox_rx) = test_state(server.uri(), &dir);

        let req = MessageRequest {
            kind: None,
            user: "u1".to_string(),
            conversation: "c1".to_string(),
            text: "hello".to_string(),
            idempotency_key: "k-fail".to_string(),
            attachments: vec![attachment_upload("image/png", b"hello")],
        };
        let result = post_message(State(state), Json(req)).await;
        assert!(
            result.is_err(),
            "an upload failure must surface as an error, not a stream"
        );
        assert!(
            outbox_rx.try_recv().is_err(),
            "no Inbound must ever be sent to the coordinator when an attachment upload fails"
        );
    }

    /// Positive control for the test above: a successful upload DOES send
    /// exactly one Inbound, carrying the attachment refs in upload order.
    /// Without this, the assertion above could pass merely because
    /// `post_message` never sends an Inbound at all.
    #[tokio::test]
    async fn post_message_sends_exactly_one_inbound_with_attachment_refs_in_order_on_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .and(wiremock::matchers::header("content-type", "image/png"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "uri": "blob:sha256:first", "mime": "image/png", "size": 5, "sha256": "first",
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .and(wiremock::matchers::header("content-type", "audio/wav"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "uri": "blob:sha256:second", "mime": "audio/wav", "size": 7, "sha256": "second",
                })),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let (state, mut outbox_rx) = test_state(server.uri(), &dir);

        let req = MessageRequest {
            kind: None,
            user: "u1".to_string(),
            conversation: "c1".to_string(),
            text: "hello".to_string(),
            idempotency_key: "k-ok".to_string(),
            attachments: vec![
                attachment_upload("image/png", b"hello"),
                attachment_upload("audio/wav", b"whatever"),
            ],
        };

        let result = post_message(State(state), Json(req)).await;
        assert!(
            result.is_ok(),
            "a successful upload must return the SSE stream, not an error"
        );

        let sent = outbox_rx
            .try_recv()
            .expect("exactly one Inbound must have been sent");
        let inbound = match sent {
            Outbox::Inbound(i) => *i,
            Outbox::Ack(_) => panic!("expected an Inbound, got an Ack"),
        };
        assert_eq!(inbound.attachments.len(), 2);
        assert_eq!(
            inbound.attachments[0].sha256, "first",
            "attachment refs must preserve upload order"
        );
        assert_eq!(inbound.attachments[1].sha256, "second");

        assert!(
            outbox_rx.try_recv().is_err(),
            "exactly one Inbound must be sent, never more"
        );
    }

    #[test]
    fn the_reply_cache_is_scoped_by_conversation() {
        let cache = IdempotencyCache::default();
        assert!(matches!(
            cache.check_or_reserve(&cache_key("c1", "u", "1")),
            IdemState::New
        ));
        assert!(
            matches!(cache.check_or_reserve(&cache_key("c2", "u", "1")), IdemState::New),
            "the same key in another conversation is a new message"
        );
        assert!(matches!(
            cache.check_or_reserve(&cache_key("c1", "u", "1")),
            IdemState::Pending(_)
        ));
        assert_ne!(cache_key("a", "u", "bc"), cache_key("ab", "u", "c"));
    }

    #[tokio::test]
    async fn a_retried_idempotency_key_replays_the_upload_failure_instead_of_hanging_forever() {
        let server = wiremock::MockServer::start().await; // no mocks -> every upload 404s
        let dir = tempfile::tempdir().unwrap();
        let (state, _outbox_rx) = test_state(server.uri(), &dir);

        let req = || MessageRequest {
            kind: None,
            user: "u1".to_string(),
            conversation: "c1".to_string(),
            text: "hello".to_string(),
            idempotency_key: "k-retry".to_string(),
            attachments: vec![attachment_upload("image/png", b"hello")],
        };

        let first = post_message(State(state.clone()), Json(req())).await;
        assert!(first.is_err(), "the first attempt must fail");

        // The regression this test guards: without releasing the
        // idempotency reservation on the upload-failure path, this second
        // call would see `IdemState::Pending` and hang forever in
        // `await_pending`, since nothing would ever call `complete` for a
        // turn that was never sent to the coordinator. A bounded deadline
        // proves it returns instead of hanging.
        let retried = tokio::time::timeout(
            Duration::from_secs(5),
            post_message(State(state), Json(req())),
        )
        .await
        .expect("a retry with the same idempotency_key must not hang forever");
        // Replayed via the ordinary SSE final-text path (IdemState::Done),
        // so this succeeds at the HTTP layer even though the underlying
        // turn never ran -- exactly like a replayed real-turn error would.
        assert!(
            retried.is_ok(),
            "a retried key must replay the cached failure text via the SSE path, not error again"
        );
    }

    // ---- final-review I1 fix: real Router + layer stack coverage ----
    //
    // Every test above calls `post_message` directly as a bare fn, which
    // never exercises the `/message` route's `DefaultBodyLimit::max(8 MiB)`
    // layer (A12, spec §6's "also through channel-http's `/message`, to
    // prove the raised body limit"). These two go through `build_router` --
    // the exact fn `main` calls -- via `tower::ServiceExt::oneshot`, so a
    // regression that drops the layer, moves it to the wrong route, or
    // shrinks the constant would fail these, not just a body-size unit
    // test against a bare struct.

    fn oversized_message_request_body(raw_attachment_bytes: usize) -> String {
        use base64::Engine;
        let raw = vec![7u8; raw_attachment_bytes];
        let data_b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        serde_json::json!({
            "user": "u1",
            "conversation": "c1",
            "text": "hi",
            "idempotency_key": "k-router",
            "attachments": [{"mime": "image/png", "data_base64": data_b64}],
        })
        .to_string()
    }

    /// Positive control for the 413 test below: a body between axum's stock
    /// 2 MiB default (which this exact body would fail under) and the new 8
    /// MiB ceiling must be accepted -- i.e. this proves the raised limit is
    /// actually wired onto the real route, not merely that the 413 case
    /// still 413s (which an entirely MISSING layer would also satisfy).
    #[tokio::test]
    async fn router_accepts_a_message_body_between_2_and_8_mib_through_the_real_layer_stack() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/v1/blobs"))
            .respond_with(
                wiremock::ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "uri": "blob:sha256:big", "mime": "image/png", "size": 2_000_000, "sha256": "big",
                })),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let (state, _outbox_rx) = test_state(server.uri(), &dir);
        let router = build_router(state);

        // 2 MiB raw -> ~2.67 MiB base64 (4/3 inflation) plus a little JSON
        // envelope -- over axum's 2 MiB stock default, comfortably under
        // the new 8 MiB ceiling.
        let body = oversized_message_request_body(2 * 1024 * 1024);
        assert!(
            body.len() > 2 * 1024 * 1024,
            "test body must itself exceed axum's stock 2 MiB default to be a meaningful positive control"
        );
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/message")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "a body between 2 and 8 MiB must be accepted by the real route's layer stack"
        );
    }

    #[tokio::test]
    async fn router_rejects_a_message_body_over_8_mib_with_413() {
        let server = wiremock::MockServer::start().await; // no mocks: must never be reached
        let dir = tempfile::tempdir().unwrap();
        let (state, _outbox_rx) = test_state(server.uri(), &dir);
        let router = build_router(state);

        // 7 MiB raw -> ~9.33 MiB base64, safely over the 8 MiB ceiling
        // regardless of the surrounding JSON envelope's own overhead.
        let body = oversized_message_request_body(7 * 1024 * 1024);
        assert!(body.len() > 8 * 1024 * 1024);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/message")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "a body over the ceiling must be rejected by the layer before ever reaching the \
             handler, so no upload attempt should ever leave this process"
        );
    }

    #[tokio::test]
    async fn idempotency_cache_dedupes_same_key() {
        let cache = IdempotencyCache::default();
        assert!(matches!(cache.check_or_reserve("k1"), IdemState::New));
        assert!(matches!(
            cache.check_or_reserve("k1"),
            IdemState::Pending(_)
        ));
        cache.complete(
            "k1",
            DonePayload {
                text: "final answer".into(),
                ..Default::default()
            },
        );
        match cache.check_or_reserve("k1") {
            IdemState::Done(p) => assert_eq!(p.text, "final answer"),
            _ => panic!("expected Done after complete()"),
        }
    }

    #[tokio::test]
    async fn pending_waiter_observes_completion() {
        let cache = Arc::new(IdempotencyCache::default());
        assert!(matches!(cache.check_or_reserve("k2"), IdemState::New));
        let pending = match cache.check_or_reserve("k2") {
            IdemState::Pending(p) => p,
            _ => panic!("expected Pending"),
        };
        let cache2 = cache.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cache2.complete(
                "k2",
                DonePayload {
                    text: "done later".into(),
                    ..Default::default()
                },
            );
        });
        assert_eq!(await_pending(pending).await.text, "done later");
    }

    #[test]
    fn the_replay_buffer_is_capped_and_expires_old_entries() {
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel::<TurnEvent>(4);
        for i in 0..=INFLIGHT_CAP {
            binder.track_inflight(&format!("k{i}"), Inbound::default(), tx.clone());
        }
        {
            let inflight = binder.inflight.lock().unwrap();
            assert_eq!(inflight.len(), INFLIGHT_CAP);
            assert!(!inflight.contains_key("k0"), "the oldest entry was evicted");
            assert!(inflight.contains_key(&format!("k{INFLIGHT_CAP}")));
        }
        binder.expire_inflight(Duration::ZERO);
        assert!(
            binder.inflight.lock().unwrap().is_empty(),
            "expired entries are gone"
        );
        assert!(binder.replay_inflight().is_empty());
    }

    #[test]
    fn an_unanswered_message_is_replayed_with_its_key_and_its_replay_reply_reaches_the_original_waiter(
    ) {
        use kubeclaw_proto::channel::OutboundOrigin;
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel(4);
        binder.register_waiter("", "k1", tx.clone());
        let inbound = Inbound {
            idempotency_key: "k1".into(),
            text: "hi".into(),
            ..Default::default()
        };
        binder.track_inflight("k1", inbound.clone(), tx.clone());
        // The first session: a Start binds the waiter to a turn that never ends.
        binder.on_start("cut-off", "", "k1", OutboundOrigin::OriginReply as i32);
        assert!(binder.resolve("cut-off").is_some());
        // After the reconnect the message is replayed, unchanged, and its waiter is back.
        let replay = binder.replay_inflight();
        assert_eq!(replay, vec![inbound]);
        binder.on_start("replayed", "", "k1", OutboundOrigin::OriginReply as i32);
        assert!(
            binder.resolve("replayed").unwrap().same_channel(&tx),
            "the replay's reply reaches the original request"
        );
        // Once answered it is not replayed again.
        binder.untrack_inflight("k1");
        assert!(binder.replay_inflight().is_empty());
    }

    #[test]
    fn turn_binder_binds_on_first_sight_regardless_of_message_kind() {
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter("", "k", tx);
        // Simulates a coordinator that skips OutboundStart and sends only
        // OutboundEnd: the first sighting of "turn-9" must still claim the
        // sole registered waiter.
        assert!(binder.resolve("turn-9").is_some());
        assert!(binder.resolve("turn-9").is_some());
        assert!(binder.resolve("turn-unrelated").is_none());
    }

    #[test]
    fn done_with_no_preceding_chunk_renders_final_message_only() {
        // Simulates a coordinator that honours a `streaming: false` Register
        // by sending only OutboundEnd, no OutboundStart/OutboundChunk. The
        // renderer must still produce exactly one correct final-message JSON
        // object, with no dependency on any chunk having rendered first.
        let rendered = render_done("final answer", &[], &[], &[]);
        assert_eq!(rendered["done"], true);
        assert_eq!(rendered["text"], "final answer");
        assert!(rendered.get("delta").is_none());
    }

    use kubeclaw_proto::channel::{AttachmentRef, Link};

    fn att() -> AttachmentRef {
        AttachmentRef {
            uri: format!("blob:sha256:{}", "a".repeat(64)),
            name: String::new(),
            mime: "image/png".into(),
            size: 70,
            sha256: "a".repeat(64),
        }
    }

    #[test]
    fn an_upload_name_becomes_the_attachment_ref_name() {
        let up: AttachmentUpload = serde_json::from_value(serde_json::json!({"mime":"image/png","data_base64":"AA==","name":"../a.png"})).unwrap();
        assert_eq!(up.name.as_deref(), Some("../a.png"), "the adapter forwards the raw name; the COORDINATOR sanitises");
        let none: AttachmentUpload = serde_json::from_value(serde_json::json!({"mime":"image/png","data_base64":"AA=="})).unwrap();
        assert!(none.name.is_none());
    }

    #[test]
    fn rendered_done_and_history_include_the_attachment_name() {
        let a = AttachmentRef { uri: "u".into(), mime: "m".into(), size: 1, sha256: "s".into(), name: "n.txt".into() };
        assert_eq!(render_done("t", &[a.clone()], &[], &[])["attachments"][0]["name"], "n.txt");
        let h = history_json(kubeclaw_proto::channel::HistoryResponse {
            messages: vec![kubeclaw_proto::channel::HistoryMessage { attachments: vec![a], ..Default::default() }],
            ..Default::default()
        });
        assert_eq!(h["messages"][0]["attachments"][0]["name"], "n.txt");
    }

    #[tokio::test]
    async fn a_flagged_start_deletes_the_stored_copy_and_an_unflagged_one_keeps_it() {
        let turns = TurnBinder::default();
        turns.store_sent("conv", "k1", "/secret acme sk-1");
        turns.store_sent("conv", "k2", "hello");
        turns.on_start_flagged("t1", "conv", "k1", true);
        turns.on_start_flagged("t2", "conv", "k2", false);
        assert!(turns.sent("conv", "k1").is_none(), "the consumed secret's stored copy is gone");
        assert_eq!(turns.sent("conv", "k2").as_deref(), Some("hello"));
    }

    #[tokio::test]
    async fn dispatch_deletes_the_stored_copy_on_a_flagged_start_and_on_a_flagged_end() {
        use kubeclaw_proto::channel::{OutboundEnd, OutboundStart};
        let declared = Declared { attachments: false, consulted_links: false, tool_events: false };
        let turns = TurnBinder::default();
        turns.store_sent("c", "k1", "/secret a b");
        turns.store_sent("c", "k2", "/secret c d");
        turns.store_sent("c", "k3", "plain");
        let msg = |p| CoordinatorMsg { payload: Some(p) };
        dispatch(msg(coordinator_msg::Payload::OutboundStart(OutboundStart {
            turn_id: "t1".into(), conversation_ref: "c".into(), idempotency_key: "k1".into(),
            inbound_consumed_secret: true, ..Default::default()
        })), &turns, &declared).await;
        assert!(turns.sent("c", "k1").is_none());
        dispatch(msg(coordinator_msg::Payload::OutboundEnd(OutboundEnd {
            turn_id: "t-unseen".into(), conversation_ref: "c".into(),
            inbound_consumed_secret: true, ..Default::default()
        })), &turns, &declared).await;
        assert!(turns.sent("c", "k2").is_none(), "End-only flag deletes the oldest copy");
        assert!(turns.sent("c", "k3").is_some(), "an unflagged copy stays");
    }

    #[test]
    fn a_replayed_flagged_frame_is_a_no_op_and_never_deletes_an_unrelated_copy() {
        let turns = TurnBinder::default();
        turns.store_sent("c", "a", "/secret a");
        turns.store_sent("c", "b", "plain b");
        turns.store_sent("c", "c1", "/secret c");
        turns.on_start_flagged("A", "c", "a", true);
        assert!(turns.sent("c", "a").is_none());
        turns.on_end_flagged("A", "c", true);
        turns.on_end_flagged("A", "c", true);
        turns.on_start_flagged("A", "c", "a", true);
        assert!(turns.sent("c", "b").is_some(), "B's copy survives replays of A");
        // End-only path: unseen turn C deletes the oldest remaining copy once, its replay deletes nothing more.
        turns.on_end_flagged("C", "c", true);
        assert!(turns.sent("c", "b").is_none());
        turns.on_end_flagged("C", "c", true);
        assert!(turns.sent("c", "c1").is_some(), "the replay of C's End deletes nothing more");
    }

    #[tokio::test]
    async fn a_flagged_end_without_a_seen_start_deletes_the_oldest_copy_in_that_conversation() {
        let turns = TurnBinder::default();
        turns.store_sent("conv", "k1", "/secret acme sk-1");
        turns.store_sent("conv", "k2", "later");
        turns.on_end_flagged("t-unknown", "conv", true);
        assert!(turns.sent("conv", "k1").is_none());
        assert!(turns.sent("conv", "k2").is_some());
    }

    #[test]
    fn done_carries_attachments_and_links_only_when_present() {
        let none = render_done("t", &[], &[], &[]);
        assert!(none.get("attachments").is_none() && none.get("consulted_links").is_none());
        let rich = render_done(
            "t",
            &[att()],
            &[Link {
                uri: "https://example.com/s".into(),
                title: "S".into(),
            }],
            &[],
        );
        assert_eq!(rich["attachments"][0]["mime"], "image/png");
        assert_eq!(rich["attachments"][0]["size"], 70);
        assert_eq!(rich["attachments"][0]["sha256"], "a".repeat(64));
        assert_eq!(
            rich["consulted_links"][0],
            serde_json::json!({"uri": "https://example.com/s", "title": "S"})
        );
        // Only one of the two present: the other key stays absent.
        let only_links = render_done(
            "t",
            &[],
            &[Link {
                uri: "https://e.com".into(),
                title: String::new(),
            }],
            &[],
        );
        assert!(only_links.get("attachments").is_none());
    }

    #[tokio::test]
    async fn dispatch_ignores_rich_fields_the_adapter_did_not_declare() {
        let end = || CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: "t1".into(),
                    text: "hi".into(),
                    attachments: vec![att()],
                    error: None,
                    consulted_links: vec![Link {
                        uri: "https://example.com/s".into(),
                        title: "S".into(),
                    }],
                    tool_failures: Vec::new(),
                    conversation_ref: String::new(),
                    inbound_consumed_secret: false,
                },
            )),
        };
        for (declared, want_att, want_links) in [
            (
                Declared {
                    attachments: false,
                    consulted_links: false,
                    tool_events: false,
                },
                0,
                0,
            ),
            (
                Declared {
                    attachments: true,
                    consulted_links: false,
                    tool_events: false,
                },
                1,
                0,
            ),
            (
                Declared {
                    attachments: false,
                    consulted_links: true,
                    tool_events: false,
                },
                0,
                1,
            ),
            (
                Declared {
                    attachments: true,
                    consulted_links: true,
                    tool_events: false,
                },
                1,
                1,
            ),
        ] {
            let binder = TurnBinder::default();
            let (tx, mut rx) = mpsc::channel(4);
            binder.register_waiter("", "k", tx);
            dispatch(end(), &binder, &declared).await;
            match rx.recv().await {
                Some(TurnEvent::Done {
                    attachments,
                    consulted_links,
                    ..
                }) => {
                    assert_eq!(
                        (attachments.len(), consulted_links.len()),
                        (want_att, want_links)
                    );
                }
                _ => panic!("expected Done"),
            }
        }
    }

    #[test]
    fn a_replayed_idempotency_key_returns_the_same_attachments_and_links() {
        let cache = IdempotencyCache::default();
        assert!(matches!(cache.check_or_reserve("k"), IdemState::New));
        cache.complete(
            "k",
            DonePayload {
                text: "t".into(),
                attachments: vec![att()],
                consulted_links: vec![],
                tool_failures: vec![],
            },
        );
        match cache.check_or_reserve("k") {
            IdemState::Done(p) => assert_eq!((p.text.as_str(), p.attachments.len()), ("t", 1)),
            _ => panic!("expected the cached terminal payload"),
        }
    }

    fn tf(tool: &str, code: &str, message: &str) -> ToolFailure {
        ToolFailure { tool: tool.into(), code: code.into(), message: message.into() }
    }

    #[test]
    fn done_carries_tool_failures_only_when_present_and_passes_unknown_codes_through_verbatim() {
        let none = render_done("t", &[], &[], &[]);
        assert!(none.get("tool_failures").is_none(), "absent when empty");
        let v = render_done(
            "t",
            &[],
            &[],
            &[
                tf("mail__peek", "tool_error", "the tool reported an error"),
                tf("x", "future_code", "a message for a code this adapter does not know"),
            ],
        );
        assert_eq!(
            v["tool_failures"][0],
            serde_json::json!({"tool": "mail__peek", "code": "tool_error", "message": "the tool reported an error"})
        );
        assert_eq!(
            v["tool_failures"][1],
            serde_json::json!({"tool": "x", "code": "future_code", "message": "a message for a code this adapter does not know"}),
            "an unknown code is rendered by its message, never mapped or dropped"
        );
        assert_eq!(v["tool_failures"].as_array().map(Vec::len), Some(2));
    }

    #[tokio::test]
    async fn dispatch_ignores_tool_failures_unless_tool_events_was_declared() {
        let end = || CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(kubeclaw_proto::channel::OutboundEnd {
                turn_id: "t1".into(),
                text: "hi".into(),
                tool_failures: vec![tf("a", "tool_error", "the tool reported an error")],
                ..Default::default()
            })),
        };
        for (declared, want) in [(false, 0usize), (true, 1usize)] {
            let d = Declared { attachments: false, consulted_links: false, tool_events: declared };
            let binder = TurnBinder::default();
            let (tx, mut rx) = mpsc::channel(4);
            binder.register_waiter("", "k", tx);
            dispatch(end(), &binder, &d).await;
            match rx.recv().await {
                Some(TurnEvent::Done { tool_failures, .. }) => assert_eq!(tool_failures.len(), want, "declared={declared}"),
                _ => panic!("expected Done"),
            }
        }
    }

    #[test]
    fn register_declares_tool_events_only_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_config("http-te", &dir.path().join("cred"), "http://127.0.0.1:1".into());
        assert!(!cfg.register().features.unwrap().tool_events, "default off");
        cfg.declare_tool_events = true;
        assert!(cfg.register().features.unwrap().tool_events);
    }

    #[test]
    fn the_conversation_kind_is_unspecified_unless_the_request_names_one() {
        assert_eq!(conversation_kind_of(None), 0);
        assert_eq!(conversation_kind_of(Some("bogus")), 0);
        assert_eq!(conversation_kind_of(Some("direct")), kubeclaw_proto::channel::ConversationKind::Direct as i32);
        assert_eq!(conversation_kind_of(Some("group")), kubeclaw_proto::channel::ConversationKind::Group as i32);
    }

    #[test]
    fn reply_mode_and_tool_activity_are_declared_only_from_known_values() {
        assert_eq!(parse_reply_mode(None), ReplyMode::Unspecified);
        assert_eq!(parse_reply_mode(Some("bogus")), ReplyMode::Unspecified);
        assert_eq!(parse_reply_mode(Some("narrated")), ReplyMode::Narrated);
        assert_eq!(parse_reply_mode(Some("final")), ReplyMode::Final);
        assert_eq!(parse_reply_mode(Some("summary")), ReplyMode::Summary);
        assert_eq!(parse_tool_activity(None), ToolActivityLevel::ToolActivityUnspecified);
        assert_eq!(parse_tool_activity(Some("none")), ToolActivityLevel::ToolActivityUnspecified);
        assert_eq!(parse_tool_activity(Some("status")), ToolActivityLevel::ToolActivityStatus);
        assert_eq!(parse_tool_activity(Some("detail")), ToolActivityLevel::ToolActivityDetail);
        let mut cfg = test_config("inst", std::path::Path::new("/nonexistent-credential"), "http://127.0.0.1:1".to_string());
        let f = cfg.register().features.unwrap();
        assert_eq!((f.reply_mode, f.tool_activity), (0, 0), "default declares nothing");
        cfg.declare_reply_mode = ReplyMode::Final;
        cfg.declare_tool_activity = ToolActivityLevel::ToolActivityDetail;
        let f = cfg.register().features.unwrap();
        assert_eq!((f.reply_mode, f.tool_activity), (ReplyMode::Final as i32, ToolActivityLevel::ToolActivityDetail as i32));
    }

    #[test]
    fn a_status_frame_renders_without_detail_fields_and_a_detail_frame_with_them() {
        use kubeclaw_proto::channel::ToolActivityEvent;
        let status = ToolActivityEvent {
            turn_id: "t1".into(),
            conversation_ref: "c".into(),
            call_index: 1,
            tool: "http_get".into(),
            phase: ToolActivityPhase::Finished as i32,
            ok: false,
            code: "denied".into(),
            ..Default::default()
        };
        assert_eq!(
            render_tool_activity(&status),
            serde_json::json!({"turn_id":"t1","conversation":"c","call_index":1,"tool":"http_get","phase":"finished","ok":false,"code":"denied"})
        );
        let detail = ToolActivityEvent {
            phase: ToolActivityPhase::Started as i32,
            arguments_truncated: true,
            result_text: "r".into(),
            result_truncated: true,
            arguments_json: "{}".into(),
            ..status
        };
        let v = render_tool_activity(&detail);
        assert_eq!(v["phase"], "started");
        assert!(v.get("ok").is_none() && v.get("code").is_none(), "{v}");
        assert_eq!(v["arguments_json"], "{}");
        assert_eq!(v["arguments_truncated"], true);
        assert_eq!(v["result_text"], "r");
        assert_eq!(v["result_truncated"], true);
    }

    #[tokio::test]
    async fn a_tool_activity_frame_reaches_the_bound_waiter_as_an_activity_event() {
        let turns = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        turns.register_waiter("conv-1", "k1", tx);
        turns.on_start("t1", "conv-1", "k1", kubeclaw_proto::channel::OutboundOrigin::OriginReply as i32);
        let declared = Declared { attachments: true, consulted_links: true, tool_events: false };
        let frame = |turn: &str| CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::ToolActivityEvent(kubeclaw_proto::channel::ToolActivityEvent {
                turn_id: turn.into(),
                call_index: 1,
                tool: "http_get".into(),
                phase: ToolActivityPhase::Started as i32,
                ..Default::default()
            })),
        };
        dispatch(frame("unknown-turn"), &turns, &declared).await;
        dispatch(frame("t1"), &turns, &declared).await;
        match rx.recv().await {
            Some(TurnEvent::Activity { data }) => assert_eq!(data["tool"], "http_get"),
            _ => panic!("expected an activity event (and none for the unbound turn)"),
        }
    }

    #[test]
    fn thinking_is_declared_only_from_the_known_value_and_a_frame_renders_as_data() {
        assert_eq!(parse_thinking(None), ThinkingLevel::ThinkingUnspecified);
        assert_eq!(parse_thinking(Some("bogus")), ThinkingLevel::ThinkingUnspecified);
        assert_eq!(parse_thinking(Some("stream")), ThinkingLevel::ThinkingStream);
        let mut cfg = test_config("inst", std::path::Path::new("/nonexistent-credential"), "http://127.0.0.1:1".to_string());
        assert_eq!(cfg.register().features.unwrap().thinking, 0, "default declares nothing");
        cfg.declare_thinking = ThinkingLevel::ThinkingStream;
        assert_eq!(cfg.register().features.unwrap().thinking, ThinkingLevel::ThinkingStream as i32);
        let hostile = "</script><b>\"x\"</b>\n{\"phase\":\"started\"}";
        let v = render_thinking(&kubeclaw_proto::channel::ThinkingDelta {
            turn_id: "t1".into(),
            model_call: 2,
            text_delta: hostile.into(),
            ..Default::default()
        });
        assert_eq!(v, serde_json::json!({"turn_id":"t1","model_call":2,"text":hostile,"redacted":false}));
        // on the wire the text is a JSON string value: the raw newline and quotes are escaped
        let wire = v.to_string();
        assert!(!wire.contains('\n') && wire.contains("\\n"), "{wire}");
        let redacted = render_thinking(&kubeclaw_proto::channel::ThinkingDelta { redacted: true, ..Default::default() });
        assert_eq!(redacted["redacted"], true);
        assert_eq!(redacted["text"], "");
    }

    #[tokio::test]
    async fn a_thinking_frame_reaches_the_bound_waiter_and_is_dropped_for_an_unbound_turn() {
        let turns = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        turns.register_waiter("conv-1", "k1", tx);
        turns.on_start("t1", "conv-1", "k1", kubeclaw_proto::channel::OutboundOrigin::OriginReply as i32);
        let declared = Declared { attachments: true, consulted_links: true, tool_events: false };
        let frame = |turn: &str| CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::ThinkingDelta(kubeclaw_proto::channel::ThinkingDelta {
                turn_id: turn.into(),
                model_call: 1,
                text_delta: "hm".into(),
                ..Default::default()
            })),
        };
        dispatch(frame("unknown-turn"), &turns, &declared).await;
        dispatch(frame("t1"), &turns, &declared).await;
        match rx.recv().await {
            Some(TurnEvent::Thinking { data }) => assert_eq!(data["text"], "hm"),
            _ => panic!("expected a thinking event (and none for the unbound turn)"),
        }
    }

    #[test]
    fn approvals_flag_defaults_off() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_config("http-ap", &dir.path().join("cred"), "http://127.0.0.1:1".into());
        assert!(!cfg.register().features.unwrap().approvals, "default off");
        cfg.declare_approvals = true;
        assert!(cfg.register().features.unwrap().approvals);
    }

    #[test]
    fn approval_post_builds_approve_control_inbound() {
        use kubeclaw_proto::channel::Control;
        let sha = "a".repeat(64);
        let i = build_approval_control("conv-1", "U1", true, "ap-1", &sha);
        assert_eq!(i.control, Control::Approve as i32);
        assert_eq!((i.approval_id.as_str(), i.arguments_sha256.as_str()), ("ap-1", sha.as_str()));
        assert_eq!((i.conversation_ref.as_str(), i.native_identity.as_str()), ("conv-1", "U1"));
        assert!(i.text.is_empty() && i.attachments.is_empty());
        assert!(!i.idempotency_key.is_empty());
        let d = build_approval_control("conv-1", "U1", false, "ap-1", &sha);
        assert_eq!(d.control, Control::Deny as i32);
        assert_ne!(d.idempotency_key, i.idempotency_key, "every control gets its own key");
    }

    #[test]
    fn releasing_a_turn_drops_its_approval_waiters_and_a_closed_waiter_is_pruned() {
        let turns = TurnBinder::default();
        let (tx, rx) = mpsc::channel(4);
        turns.bound.lock().unwrap().insert("t-1".into(), tx.clone());
        turns.track_approval("ap-1", tx);
        turns.release("t-1");
        assert!(turns.take_approval_waiter("ap-1").is_none(), "released with its turn");
        // A receiver that went away is pruned by the next registration.
        let (tx2, rx2) = mpsc::channel(4);
        turns.track_approval("ap-2", tx2);
        drop(rx2);
        let (tx3, _rx3) = mpsc::channel(4);
        turns.track_approval("ap-3", tx3);
        assert!(turns.take_approval_waiter("ap-2").is_none(), "dropped receiver pruned");
        assert!(turns.take_approval_waiter("ap-3").is_some());
        drop(rx);
    }

    fn approval_post(body: serde_json::Value) -> axum::http::Request<axum::body::Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri("/approval")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body.to_string()))
            .unwrap()
    }

    fn approval_body(decision: &str) -> serde_json::Value {
        serde_json::json!({
            "user": "U1", "conversation_ref": "conv-1", "approval_id": "ap-1",
            "decision": decision, "arguments_sha256": "a".repeat(64),
        })
    }

    #[tokio::test]
    async fn post_approval_rejects_an_unknown_decision_with_400_and_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (state, mut outbox_rx) = test_state("http://127.0.0.1:1".into(), &dir);
        let resp = tower::ServiceExt::oneshot(build_router(state), approval_post(approval_body("maybe")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(outbox_rx.try_recv().is_err(), "no control was sent");
    }

    /// Plays the coordinator for one `POST /approval`: takes the control Inbound off the outbox and answers it with a
    /// Start + End on the key it carried. Returns the control and the response JSON.
    async fn approval_round_trip(reply_text: &str, reply_error: Option<&str>) -> (Inbound, serde_json::Value) {
        use kubeclaw_proto::channel::{OutboundEnd, OutboundOrigin, OutboundStart};
        let dir = tempfile::tempdir().unwrap();
        let (state, mut outbox_rx) = test_state("http://127.0.0.1:1".into(), &dir);
        let turns = state.turns.clone();
        let (text, err) = (reply_text.to_string(), reply_error.map(str::to_string));
        let coordinator = tokio::spawn(async move {
            let declared = Declared { attachments: false, consulted_links: false, tool_events: false };
            let inb = match outbox_rx.recv().await {
                Some(Outbox::Inbound(i)) => *i,
                _ => panic!("expected the control Inbound"),
            };
            let msg = |p| CoordinatorMsg { payload: Some(p) };
            dispatch(msg(coordinator_msg::Payload::OutboundStart(OutboundStart {
                turn_id: "t-ctl".into(), conversation_ref: inb.conversation_ref.clone(),
                idempotency_key: inb.idempotency_key.clone(), origin: OutboundOrigin::OriginReply as i32,
                ..Default::default()
            })), &turns, &declared).await;
            dispatch(msg(coordinator_msg::Payload::OutboundEnd(OutboundEnd {
                turn_id: "t-ctl".into(), conversation_ref: inb.conversation_ref.clone(), text,
                error: err.map(|m| kubeclaw_proto::channel::Error { code: m, message: String::new() }),
                ..Default::default()
            })), &turns, &declared).await;
            inb
        });
        let resp = tower::ServiceExt::oneshot(build_router(state), approval_post(approval_body("approve")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20).await.unwrap();
        (coordinator.await.unwrap(), serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn post_approval_reports_accepted_for_an_ack_and_not_for_an_error_reply() {
        let (inb, v) = approval_round_trip("Approved.", None).await;
        assert_eq!(inb.control, kubeclaw_proto::channel::Control::Approve as i32);
        assert_eq!((inb.approval_id.as_str(), inb.conversation_ref.as_str()), ("ap-1", "conv-1"));
        assert_eq!(v["accepted"], true, "{v}");
        assert_eq!(v["text"], "Approved.");
        let (_, v) = approval_round_trip("", Some("no_pending_approval")).await;
        assert_eq!(v["accepted"], false, "{v}");
        assert!(v["error"].as_str().unwrap().contains("no_pending_approval"), "{v}");
    }

    #[tokio::test]
    async fn post_approval_is_503_when_the_coordinator_link_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let (state, outbox_rx) = test_state("http://127.0.0.1:1".into(), &dir);
        drop(outbox_rx);
        let resp = tower::ServiceExt::oneshot(build_router(state), approval_post(approval_body("deny")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn approval_frames_reach_the_stream_of_the_turn_they_name() {
        use kubeclaw_proto::channel::{Approval, ApprovalRequest, ApprovalResolved};
        let turns = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        turns.bound.lock().unwrap().insert("t-1".into(), tx);
        let declared = Declared { attachments: true, consulted_links: true, tool_events: false };
        let req = ApprovalRequest {
            approval: Some(Approval { id: "ap-1".into(), turn_id: "t-1".into(), tool: "x".into(), ..Default::default() }),
            arguments_json: "{}".into(),
            prompt_text: "reply /approve abc".into(),
        };
        dispatch(CoordinatorMsg { payload: Some(coordinator_msg::Payload::ApprovalRequest(req)) }, &turns, &declared).await;
        match rx.recv().await {
            Some(TurnEvent::Approval { event, data }) => {
                assert_eq!(event, "approval_request");
                assert_eq!(data["approval"]["id"], "ap-1");
                assert_eq!(data["arguments_json"], "{}");
                assert_eq!(data["prompt_text"], "reply /approve abc");
            }
            _ => panic!("expected approval_request"),
        }
        let res = ApprovalResolved {
            approval_id: "ap-1".into(),
            state: "approved".into(),
            resolution: "channel".into(),
            conversation_ref: "c".into(),
        };
        dispatch(CoordinatorMsg { payload: Some(coordinator_msg::Payload::ApprovalResolved(res)) }, &turns, &declared).await;
        match rx.recv().await {
            Some(TurnEvent::Approval { event, data }) => {
                assert_eq!(event, "approval_resolved");
                assert_eq!(data["state"], "approved");
                assert_eq!(data["resolution"], "channel");
            }
            _ => panic!("expected approval_resolved"),
        }
    }

    #[test]
    fn presence_is_declared_only_when_the_knob_is_true() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = test_config("i", &dir.path().join("c"), String::new());
        cfg.declare_presence = false;
        assert!(!cfg.register().features.unwrap().presence);
        cfg.declare_presence = true;
        assert!(cfg.register().features.unwrap().presence);
    }

    #[tokio::test]
    async fn presence_for_an_unbound_turn_leaves_the_pending_waiter_unclaimed() {
        let turns = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        turns.register_waiter("conv-1", "k1", tx);
        let declared = Declared { attachments: true, consulted_links: true, tool_events: false };
        dispatch(
            CoordinatorMsg {
                payload: Some(coordinator_msg::Payload::Presence(
                    kubeclaw_proto::channel::Presence {
                        conversation_ref: "conv-1".into(),
                        typing: true,
                        turn_id: "unknown".into(),
                    },
                )),
            },
            &turns,
            &declared,
        )
        .await;
        assert!(rx.try_recv().is_err());
        assert_eq!(turns.waiting.lock().unwrap().len(), 1, "waiter still unclaimed");
        assert!(turns.bound.lock().unwrap().is_empty());
    }

    #[test]
    fn typing_renders_as_a_named_sse_payload() {
        assert_eq!(
            render_typing("conv-1", true),
            serde_json::json!({"conversation": "conv-1", "typing": true})
        );
    }

    #[tokio::test]
    async fn a_presence_frame_reaches_the_bound_waiter_as_a_typing_event() {
        let turns = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        turns.register_waiter("conv-1", "k1", tx);
        turns.on_start(
            "t1",
            "conv-1",
            "k1",
            kubeclaw_proto::channel::OutboundOrigin::OriginReply as i32,
        );
        let declared = Declared { attachments: true, consulted_links: true, tool_events: false };
        dispatch(
            CoordinatorMsg {
                payload: Some(coordinator_msg::Payload::Presence(
                    kubeclaw_proto::channel::Presence {
                        conversation_ref: "conv-1".into(),
                        typing: true,
                        turn_id: "t1".into(),
                    },
                )),
            },
            &turns,
            &declared,
        )
        .await;
        assert!(matches!(rx.recv().await, Some(TurnEvent::Typing { typing: true, .. })));
    }

    #[test]
    fn features_declare_attachments_and_links_from_the_config() {
        let mut cfg = test_config(
            "inst",
            std::path::Path::new("/nonexistent-credential"),
            "http://127.0.0.1:1".to_string(),
        );
        let f = cfg.register().features.unwrap();
        assert!(f.attachments && f.consulted_links, "defaults are declared");
        cfg.declare_attachments = false;
        cfg.declare_consulted_links = false;
        let f = cfg.register().features.unwrap();
        assert!(!f.attachments && !f.consulted_links);
    }

    // ---- G5b: the End of a turn nobody asked for ----

    fn end_msg(turn: &str, text: &str) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: turn.into(),
                    text: text.into(),
                    attachments: vec![],
                    error: None,
                    consulted_links: vec![],
                    conversation_ref: String::new(),
                    inbound_consumed_secret: false,
                    tool_failures: Vec::new(),
                },
            )),
        }
    }

    #[tokio::test]
    async fn an_end_with_no_waiter_is_recorded_as_unsolicited_and_one_with_a_waiter_is_not() {
        let declared = Declared {
            attachments: true,
            consulted_links: true,
            tool_events: false,
        };
        let binder = TurnBinder::default();
        // No waiter: a task follow-up (or a scheduled turn). Recorded.
        dispatch(
            end_msg("t-unasked", "background result"),
            &binder,
            &declared,
        )
        .await;
        let seen = binder.unsolicited_snapshot();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            (
                seen[0].turn_id.as_str(),
                seen[0].text.as_str(),
                seen[0].error.clone()
            ),
            ("t-unasked", "background result", None)
        );
        // Positive control: with a waiter registered the End goes to the waiter and is NOT recorded.
        let (tx, mut rx) = mpsc::channel(4);
        binder.register_waiter("", "k", tx);
        dispatch(end_msg("t-asked", "answer"), &binder, &declared).await;
        assert!(matches!(rx.recv().await, Some(TurnEvent::Done { .. })));
        assert_eq!(
            binder.unsolicited_snapshot().len(),
            1,
            "an asked-for turn is not unsolicited"
        );
    }

    #[test]
    fn the_unsolicited_ring_keeps_the_last_64() {
        let binder = TurnBinder::default();
        for i in 0..70 {
            binder.record_unsolicited(format!("t-{i}"), format!("text-{i}"), None, Vec::new());
        }
        let seen = binder.unsolicited_snapshot();
        assert_eq!(seen.len(), 64);
        assert_eq!(seen[0].turn_id, "t-6", "the oldest were dropped");
        assert_eq!(seen[63].turn_id, "t-69");
    }

    #[tokio::test]
    async fn get_unsolicited_serves_what_the_binder_holds() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let (state, _rx) = test_state("http://127.0.0.1:1".to_string(), &dir);
        state
            .turns
            .record_unsolicited("t-1".into(), "hello".into(), Some("boom".into()), Vec::new());
        let resp = build_router(state)
            .oneshot(
                axum::http::Request::builder()
                    .uri("/unsolicited")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"ends": [{"turn_id": "t-1", "text": "hello", "error": "boom"}]})
        );
    }

    // ---- #14: bind replies by idempotency_key, never by arrival order ----

    fn start_msg(
        turn: &str,
        key: &str,
        origin: kubeclaw_proto::channel::OutboundOrigin,
    ) -> CoordinatorMsg {
        start_msg_in(turn, "", key, origin)
    }

    fn start_msg_in(
        turn: &str,
        conversation: &str,
        key: &str,
        origin: kubeclaw_proto::channel::OutboundOrigin,
    ) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundStart(
                kubeclaw_proto::channel::OutboundStart {
                    turn_id: turn.into(),
                    conversation_ref: conversation.into(),
                    idempotency_key: key.into(),
                    origin: origin as i32,
                    ..Default::default()
                },
            )),
        }
    }

    #[tokio::test]
    async fn replies_bind_to_the_request_with_their_key_even_when_they_arrive_out_of_order() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let declared = Declared {
            attachments: false,
            consulted_links: false,
            tool_events: false,
        };
        let binder = TurnBinder::default();
        let (tx_a, mut rx_a) = mpsc::channel(4);
        let (tx_b, mut rx_b) = mpsc::channel(4);
        binder.register_waiter("", "key-a", tx_a);
        binder.register_waiter("", "key-b", tx_b);
        // B's turn is announced first: arrival order would hand it to A.
        dispatch(start_msg("t-b", "key-b", OriginReply), &binder, &declared).await;
        dispatch(start_msg("t-a", "key-a", OriginReply), &binder, &declared).await;
        dispatch(end_msg("t-b", "for b"), &binder, &declared).await;
        dispatch(end_msg("t-a", "for a"), &binder, &declared).await;
        match rx_a.recv().await {
            Some(TurnEvent::Done { text, .. }) => assert_eq!(text, "for a"),
            _ => panic!("A expected its own reply"),
        }
        match rx_b.recv().await {
            Some(TurnEvent::Done { text, .. }) => assert_eq!(text, "for b"),
            _ => panic!("B expected its own reply"),
        }
    }

    /// Issue #66: two concurrent sends with the SAME key in different conversations each get their own reply,
    /// whichever Start arrives first (a Start names its conversation).
    #[tokio::test]
    async fn the_same_key_in_two_conversations_binds_each_reply_to_its_own_request() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let declared = Declared {
            attachments: false,
            consulted_links: false,
            tool_events: false,
        };
        let binder = TurnBinder::default();
        let (tx_1, mut rx_1) = mpsc::channel(4);
        let (tx_2, mut rx_2) = mpsc::channel(4);
        binder.register_waiter("conv-1", "1", tx_1);
        binder.register_waiter("conv-2", "1", tx_2);
        // conv-2's turn is announced first: raw-key binding would hand it to conv-1's request.
        dispatch(start_msg_in("t-2", "conv-2", "1", OriginReply), &binder, &declared).await;
        dispatch(start_msg_in("t-1", "conv-1", "1", OriginReply), &binder, &declared).await;
        dispatch(end_msg("t-2", "for conv-2"), &binder, &declared).await;
        dispatch(end_msg("t-1", "for conv-1"), &binder, &declared).await;
        match rx_1.recv().await {
            Some(TurnEvent::Done { text, .. }) => assert_eq!(text, "for conv-1"),
            _ => panic!("conv-1 expected its own reply"),
        }
        match rx_2.recv().await {
            Some(TurnEvent::Done { text, .. }) => assert_eq!(text, "for conv-2"),
            _ => panic!("conv-2 expected its own reply"),
        }
    }

    #[test]
    fn two_senders_in_one_conversation_with_the_same_key_do_not_share_a_cached_reply() {
        let cache = IdempotencyCache::default();
        let alice = cache_key("c", "alice", "1");
        let bob = cache_key("c", "bob", "1");
        assert_ne!(alice, bob);
        assert!(matches!(cache.check_or_reserve(&alice), IdemState::New));
        cache.complete(
            &alice,
            DonePayload {
                text: "alice's reply".into(),
                attachments: vec![],
                consulted_links: vec![],
                tool_failures: vec![],
            },
        );
        assert!(
            matches!(cache.check_or_reserve(&bob), IdemState::New),
            "bob's message is not served from alice's cache entry"
        );
        assert!(matches!(
            cache.check_or_reserve(&alice),
            IdemState::Done(_)
        ));
    }

    #[tokio::test]
    async fn an_unsolicited_start_never_claims_a_waiting_request() {
        use kubeclaw_proto::channel::OutboundOrigin::{OriginReply, OriginUnsolicited};
        let declared = Declared {
            attachments: false,
            consulted_links: false,
            tool_events: false,
        };
        let binder = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        binder.register_waiter("", "key-a", tx);
        // A follow-up arrives while A's request is still waiting: it must not steal A's slot.
        dispatch(
            start_msg("t-followup", "", OriginUnsolicited),
            &binder,
            &declared,
        )
        .await;
        dispatch(
            end_msg("t-followup", "background result"),
            &binder,
            &declared,
        )
        .await;
        assert!(
            rx.try_recv().is_err(),
            "the waiter was not given the follow-up"
        );
        let seen = binder.unsolicited_snapshot();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].text, "background result");
        // The waiter is still there for its real reply.
        dispatch(start_msg("t-a", "key-a", OriginReply), &binder, &declared).await;
        dispatch(end_msg("t-a", "answer"), &binder, &declared).await;
        assert!(matches!(rx.recv().await, Some(TurnEvent::Done { text, .. }) if text == "answer"));
    }

    #[tokio::test]
    async fn a_duplicate_delivery_end_never_completes_the_waiter_and_leaves_the_original_binding() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let declared = Declared {
            attachments: false,
            consulted_links: false,
            tool_events: false,
        };
        let binder = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel(4);
        binder.register_waiter("", "replayed", tx.clone());
        binder.track_inflight("replayed", Inbound::default(), tx);
        // The original turn T1 is running; the link blips and the message is replayed.
        dispatch(start_msg("t1", "replayed", OriginReply), &binder, &declared).await;
        assert_eq!(binder.replay_inflight().len(), 1);
        // The coordinator answers the resend with the duplicate pair.
        dispatch(start_msg("t2", "replayed", OriginReply), &binder, &declared).await;
        let end = CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: "t2".into(),
                    error: Some(kubeclaw_proto::channel::Error {
                        code: "duplicate_delivery".into(),
                        message: "duplicate delivery ignored".into(),
                    }),
                    ..Default::default()
                },
            )),
        };
        dispatch(end, &binder, &declared).await;
        assert!(
            rx.try_recv().is_err(),
            "the duplicate End is not delivered as the reply"
        );
        assert!(
            !binder.bound.lock().unwrap().contains_key("t2"),
            "T2's binding is released"
        );
        // The real reply still lands on the original request.
        let real = CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: "t1".into(),
                    text: "real reply".into(),
                    ..Default::default()
                },
            )),
        };
        dispatch(real, &binder, &declared).await;
        match rx.recv().await {
            Some(TurnEvent::Done { text, error, .. }) => {
                assert_eq!(text, "real reply");
                assert!(error.is_none());
            }
            _ => panic!("expected Done"),
        }
    }

    #[test]
    fn a_reply_start_with_no_matching_waiter_claims_nobody_elses() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel::<TurnEvent>(1);
        binder.register_waiter("", "key-a", tx);
        binder.on_start("t-x", "", "key-other", OriginReply as i32);
        assert!(binder.resolve("t-x").is_none());
        assert!(
            binder.resolve("t-y").is_some(),
            "key-a's waiter is untouched (legacy bare-End fallback)"
        );
    }

    // ---- delivery acknowledgement (spec 2026-10-19 section 8) ----

    fn acking_binder() -> (Arc<TurnBinder>, mpsc::Receiver<Outbox>) {
        let (otx, orx) = mpsc::channel::<Outbox>(64);
        let binder = Arc::new(TurnBinder::default());
        assert!(binder.ack_outbox.set(otx).is_ok());
        (binder, orx)
    }

    fn decl() -> Declared {
        Declared {
            attachments: true,
            consulted_links: true,
            tool_events: false,
        }
    }

    fn end_in(turn: &str, conv: &str, text: &str) -> CoordinatorMsg {
        CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: turn.into(),
                    text: text.into(),
                    conversation_ref: conv.into(),
                    ..Default::default()
                },
            )),
        }
    }

    fn next_ack(rx: &mut mpsc::Receiver<Outbox>) -> Ack {
        match rx.try_recv() {
            Ok(Outbox::Ack(a)) => a,
            Ok(Outbox::Inbound(_)) => panic!("expected an Ack, got an Inbound"),
            Err(e) => panic!("expected an Ack: {e}"),
        }
    }

    #[test]
    fn the_adapter_declares_acks() {
        let cfg = test_config(
            "inst",
            std::path::Path::new("/x"),
            "http://127.0.0.1:1".into(),
        );
        assert!(cfg.register().features.unwrap().acks);
    }

    #[tokio::test]
    async fn an_end_put_in_the_inbox_is_acked_ok_once() {
        let (binder, mut orx) = acking_binder();
        dispatch(end_in("t1", "conv-a", "scheduled hello"), &binder, &decl()).await;
        let a = next_ack(&mut orx);
        assert_eq!(a.turn_id, "t1");
        assert!(a.error.is_none());
        assert!(orx.try_recv().is_err(), "exactly one ack per delivery");
        let got = binder.inbox_take("conv-a");
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].text, "scheduled hello");
    }

    #[tokio::test]
    async fn a_redelivered_end_with_no_start_is_inboxed_even_with_a_waiter_pending() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let (binder, mut orx) = acking_binder();
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter("conv-a", "k-live", tx);
        // A bare End (what a redelivery after a restart looks like) must not steal the live waiter.
        dispatch(end_in("t-old", "conv-a", "old reply"), &binder, &decl()).await;
        assert!(
            rx.try_recv().is_err(),
            "the pending request was not given an unrelated End"
        );
        assert_eq!(binder.inbox_take("conv-a").len(), 1);
        assert!(next_ack(&mut orx).error.is_none());
        // The live turn still binds by key.
        dispatch(
            start_msg_in("t-live", "conv-a", "k-live", OriginReply),
            &binder,
            &decl(),
        )
        .await;
        dispatch(end_in("t-live", "conv-a", "live"), &binder, &decl()).await;
        assert!(matches!(rx.recv().await, Some(TurnEvent::Done { .. })));
    }

    #[tokio::test]
    async fn a_repeat_of_an_acked_turn_is_acked_again_without_rendering_twice() {
        let (binder, mut orx) = acking_binder();
        dispatch(end_in("t1", "conv-a", "once"), &binder, &decl()).await;
        dispatch(end_in("t1", "conv-a", "once"), &binder, &decl()).await;
        let (a1, a2) = (next_ack(&mut orx), next_ack(&mut orx));
        assert_eq!((a1.turn_id.as_str(), a2.turn_id.as_str()), ("t1", "t1"));
        assert!(a1.error.is_none() && a2.error.is_none());
        assert_eq!(
            binder.inbox_take("conv-a").len(),
            1,
            "rendered (stored) once"
        );
        assert_eq!(binder.unsolicited_snapshot().len(), 1);
    }

    #[tokio::test]
    async fn a_repeat_of_a_waiter_delivered_turn_is_reacked_not_given_to_another_waiter() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let dir = tempfile::tempdir().unwrap();
        let (state, mut orx) = test_state("http://127.0.0.1:1".to_string(), &dir);
        let _ = state.turns.ack_outbox.set(state.outbox_tx.clone());
        let resp = post_message(
            State(state.clone()),
            Json(MessageRequest {
                kind: None,
                user: "u".into(),
                conversation: "c1".into(),
                text: "hi".into(),
                idempotency_key: "k1".into(),
                attachments: vec![],
            }),
        )
        .await
        .unwrap();
        assert!(matches!(orx.recv().await, Some(Outbox::Inbound(_))));
        dispatch(
            start_msg_in("t1", "c1", "k1", OriginReply),
            &state.turns,
            &decl(),
        )
        .await;
        dispatch(end_in("t1", "c1", "answer"), &state.turns, &decl()).await;
        // Keep the response alive: the client is still there.
        let a = tokio::time::timeout(Duration::from_secs(5), orx.recv())
            .await
            .unwrap();
        match a {
            Some(Outbox::Ack(a)) => assert!(a.turn_id == "t1" && a.error.is_none()),
            _ => panic!("expected the waiter-delivery Ack"),
        }
        drop(resp);
        // Another request is waiting; a repeat of t1 must not feed it.
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(4);
        state.turns.register_waiter("c1", "k2", tx);
        dispatch(end_in("t1", "c1", "answer"), &state.turns, &decl()).await;
        let again = next_ack(&mut orx);
        assert!(again.turn_id == "t1" && again.error.is_none());
        assert!(rx.try_recv().is_err());
        assert!(
            state.turns.inbox_take("c1").is_empty(),
            "not rendered or stored a second time"
        );
    }

    #[tokio::test]
    async fn a_reply_whose_request_went_away_acks_recipient_gone() {
        use kubeclaw_proto::channel::OutboundOrigin::OriginReply;
        let dir = tempfile::tempdir().unwrap();
        let (state, mut orx) = test_state("http://127.0.0.1:1".to_string(), &dir);
        let _ = state.turns.ack_outbox.set(state.outbox_tx.clone());
        let resp = post_message(
            State(state.clone()),
            Json(MessageRequest {
                kind: None,
                user: "u".into(),
                conversation: "c1".into(),
                text: "hi".into(),
                idempotency_key: "k1".into(),
                attachments: vec![],
            }),
        )
        .await
        .unwrap();
        assert!(matches!(orx.recv().await, Some(Outbox::Inbound(_))));
        drop(resp); // the client disconnects mid-turn
        dispatch(
            start_msg_in("t1", "c1", "k1", OriginReply),
            &state.turns,
            &decl(),
        )
        .await;
        dispatch(end_in("t1", "c1", "late answer"), &state.turns, &decl()).await;
        let a = tokio::time::timeout(Duration::from_secs(5), orx.recv())
            .await
            .unwrap();
        match a {
            Some(Outbox::Ack(a)) => {
                assert_eq!(a.turn_id, "t1");
                assert_eq!(a.error.unwrap().code, "recipient_gone");
            }
            _ => panic!("expected an Ack"),
        }
    }

    #[tokio::test]
    async fn the_inbox_keeps_the_newest_32_per_conversation() {
        let (binder, _orx) = acking_binder();
        for i in 0..40 {
            dispatch(
                end_in(&format!("t{i}"), "conv-a", &format!("m{i}")),
                &binder,
                &decl(),
            )
            .await;
        }
        dispatch(end_in("other", "conv-b", "b"), &binder, &decl()).await;
        let a = binder.inbox_take("conv-a");
        assert_eq!(a.len(), 32);
        assert_eq!(a[0].turn_id, "t8", "oldest dropped");
        assert_eq!(a[31].turn_id, "t39");
        assert_eq!(
            binder.inbox_take("conv-b").len(),
            1,
            "conversations do not share a cap"
        );
    }

    async fn get_inbox_json(state: &Arc<AppState>, conv: &str) -> serde_json::Value {
        use tower::ServiceExt;
        let resp = build_router(state.clone())
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/v1/conversations/{conv}/inbox"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 65536).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn the_inbox_endpoint_returns_and_clears_and_is_scoped_to_the_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _orx) = test_state("http://127.0.0.1:1".to_string(), &dir);
        let _ = state.turns.ack_outbox.set(state.outbox_tx.clone());
        dispatch(end_in("t1", "conv-a", "for a"), &state.turns, &decl()).await;
        // Another conversation (another caller) sees nothing of conv-a's.
        assert_eq!(
            get_inbox_json(&state, "conv-b").await,
            serde_json::json!({"ends": []})
        );
        let first = get_inbox_json(&state, "conv-a").await;
        assert_eq!(
            first,
            serde_json::json!({"ends": [{"turn_id": "t1", "text": "for a", "error": null}]})
        );
        assert_eq!(
            get_inbox_json(&state, "conv-a").await,
            serde_json::json!({"ends": []}),
            "cleared"
        );
    }

    #[tokio::test]
    async fn a_duplicate_delivery_end_is_acked_once_and_never_rendered() {
        let (binder, mut orx) = acking_binder();
        let msg = CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: "dup".into(),
                    conversation_ref: "conv-a".into(),
                    error: Some(kubeclaw_proto::channel::Error {
                        code: "duplicate_delivery".into(),
                        message: String::new(),
                    }),
                    ..Default::default()
                },
            )),
        };
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter("conv-a", "k", tx);
        dispatch(msg, &binder, &decl()).await;
        let a = next_ack(&mut orx);
        assert!(a.turn_id == "dup" && a.error.is_none());
        assert!(orx.try_recv().is_err(), "exactly one ack");
        assert!(rx.try_recv().is_err(), "not delivered to a waiter");
        assert!(
            binder.inbox_take("conv-a").is_empty(),
            "not stored for the inbox"
        );
        assert!(binder.unsolicited_snapshot().is_empty());
    }

    #[tokio::test]
    async fn get_unsolicited_shows_the_attachment_refs_of_an_end_only_when_there_are_some() {
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let (state, _rx) = test_state("http://127.0.0.1:1".to_string(), &dir);
        let a = AttachmentRef { uri: "blob:sha256:ab".into(), name: "output.txt".into(), mime: "text/plain".into(), size: 9, sha256: "ab".into() };
        state.turns.record_unsolicited("t-1".into(), "with file".into(), None, vec![a]);
        state.turns.record_unsolicited("t-2".into(), "plain".into(), None, Vec::new());
        let resp = build_router(state)
            .oneshot(axum::http::Request::builder().uri("/unsolicited").body(axum::body::Body::empty()).unwrap())
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"ends": [
                {"turn_id": "t-1", "text": "with file", "error": null,
                 "attachments": [{"uri": "blob:sha256:ab", "mime": "text/plain", "size": 9, "sha256": "ab", "name": "output.txt"}]},
                {"turn_id": "t-2", "text": "plain", "error": null}
            ]})
        );
    }

    #[tokio::test]
    async fn an_unsolicited_end_keeps_its_attachment_refs_when_the_instance_declared_attachments_and_drops_them_when_not() {
        let end = |attachments| CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(kubeclaw_proto::channel::OutboundEnd {
                turn_id: "t-x".into(),
                text: "result".into(),
                attachments,
                error: None,
                consulted_links: vec![],
                conversation_ref: String::new(),
                inbound_consumed_secret: false,
                tool_failures: Vec::new(),
            })),
        };
        let a = AttachmentRef { uri: "blob:sha256:ab".into(), name: "output.txt".into(), mime: "text/plain".into(), size: 9, sha256: "ab".into() };
        for (declared_attachments, want) in [(true, 1usize), (false, 0)] {
            let declared = Declared { attachments: declared_attachments, consulted_links: true, tool_events: false };
            let binder = TurnBinder::default();
            dispatch(end(vec![a.clone()]), &binder, &declared).await;
            assert_eq!(binder.unsolicited_snapshot()[0].attachments.len(), want, "declared = {declared_attachments}");
        }
    }
}
