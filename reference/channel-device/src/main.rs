//! Reference DEVICE-BOUND channel adapter: a test VEHICLE for docs/specs/2026-10-09-v2-device-bound-identity.md.
//!
//! It implements no cryptography, no transport and no Signal. It exists only to let the e2e harness make "an adapter" send an
//! `Inbound` with a chosen un-namespaced `native_identity` (an ACI-shaped UUID), `attested_fingerprint`, `conversation_kind`
//! and message id (the idempotency key), an `IdentityEvent`, and a `MessageRetracted`, and to read back what the coordinator replied. Production
//! device adapters are third party.
use axum::{
    extract::{Query, State},
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, ChannelMsg,
    Control, ConversationKind, CoordinatorMsg, Features, IdentityEvent, IdentityEventKind, Inbound,
    MessageRetracted, Register,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";
/// Declared in `Register` and enforced here (413), as the conformance suite requires.
const MAX_MESSAGE_BYTES: u32 = 65_536;
const REPLY_RING: usize = 256;
const SEEN_CAP: usize = 4096;

#[derive(Debug, Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    credential_file: String,
    http_bind: String,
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
            http_bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
        }
    }

    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: "device".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                consulted_links: false,
                redaction: false,
                presence: false,
                threads: false,
                reactions: false,
                tool_events: false,
                retractions: true,
                max_message_bytes: MAX_MESSAGE_BYTES,
                acks: false,
                approvals: false,
                ..Default::default()
            }),
        }
    }
}

// ---------- the HTTP -> wire mapping (pure; unit-tested) ----------

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct InboundRequest {
    native_identity: String,
    #[serde(default)]
    conversation_ref: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    message_id: String,
    #[serde(default)]
    fingerprint: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    control: String,
    /// Send even if `message_id` was already sent (the e2e tests of redelivery need the SAME key to reach the coordinator twice).
    #[serde(default)]
    redeliver: bool,
    /// The adapter-native id of this message; what a later `/retract` names.
    #[serde(default)]
    native_message_id: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct IdentityEventRequest {
    native_identity: String,
    kind: String,
    #[serde(default)]
    fingerprint: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RetractRequest {
    conversation_ref: String,
    native_message_id: String,
}

/// `"direct" | "group" | "unspecified" | ""` or a raw integer (so a test can send a value the coordinator does not know).
fn parse_conversation_kind(s: &str) -> Result<i32, String> {
    match s {
        "" | "unspecified" => Ok(ConversationKind::Unspecified as i32),
        "direct" => Ok(ConversationKind::Direct as i32),
        "group" => Ok(ConversationKind::Group as i32),
        n => n
            .parse::<i32>()
            .map_err(|_| format!("unknown conversation kind {n:?}")),
    }
}

fn parse_event_kind(s: &str) -> Result<i32, String> {
    match s {
        "unspecified" => Ok(IdentityEventKind::Unspecified as i32),
        "key_changed" => Ok(IdentityEventKind::KeyChanged as i32),
        "device_added" => Ok(IdentityEventKind::DeviceAdded as i32),
        "device_removed" => Ok(IdentityEventKind::DeviceRemoved as i32),
        n => n
            .parse::<i32>()
            .map_err(|_| format!("unknown identity event kind {n:?}")),
    }
}

fn parse_control(s: &str) -> Result<i32, String> {
    match s {
        "" | "none" => Ok(Control::None as i32),
        "cancel" => Ok(Control::Cancel as i32),
        n => n
            .parse::<i32>()
            .map_err(|_| format!("unknown control {n:?}")),
    }
}

/// `native_identity` goes out EXACTLY as given: the coordinator applies the `channel:<instance_id>` prefix itself (spec 4.5).
fn build_inbound(req: &InboundRequest, now_ms: i64) -> Result<Inbound, String> {
    if req.native_identity.is_empty() {
        return Err("native_identity is required".to_string());
    }
    Ok(Inbound {
        conversation_ref: req.conversation_ref.clone(),
        native_identity: req.native_identity.clone(),
        text: req.text.clone(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: req.message_id.clone(),
        ts: now_ms,
        signed_payload: vec![],
        signed_request: None,
        control: parse_control(&req.control)?,
        conversation_kind: parse_conversation_kind(&req.kind)?,
        attested_fingerprint: req.fingerprint.clone(),
        native_message_id: req.native_message_id.clone(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    })
}

fn build_identity_event(req: &IdentityEventRequest) -> Result<ChannelMsg, String> {
    if req.native_identity.is_empty() {
        return Err("native_identity is required".to_string());
    }
    Ok(ChannelMsg {
        payload: Some(channel_msg::Payload::IdentityEvent(IdentityEvent {
            native_identity: req.native_identity.clone(),
            kind: parse_event_kind(&req.kind)?,
            fingerprint: req.fingerprint.clone(),
        })),
    })
}

/// Forwards exactly what it is given (an empty or over-long id included): the e2e and conformance tests send malformed ids on purpose.
fn build_retraction(req: &RetractRequest) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::MessageRetracted(MessageRetracted {
            conversation_ref: req.conversation_ref.clone(),
            native_message_id: req.native_message_id.clone(),
        })),
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------- what the coordinator said back ----------

#[derive(Debug, Clone, Serialize, PartialEq)]
struct Reply {
    seq: u64,
    turn_id: String,
    conversation_ref: String,
    text: String,
    error_code: Option<String>,
    error_message: Option<String>,
}

#[derive(Default)]
struct Replies {
    next_seq: u64,
    ring: VecDeque<Reply>,
    turn_conv: HashMap<String, String>,
}

impl Replies {
    fn on_start(&mut self, turn_id: &str, conversation_ref: &str) {
        self.turn_conv
            .insert(turn_id.to_string(), conversation_ref.to_string());
    }
    fn on_end(&mut self, turn_id: &str, text: &str, error: Option<(String, String)>) {
        self.next_seq += 1;
        let conversation_ref = self.turn_conv.remove(turn_id).unwrap_or_default();
        self.ring.push_back(Reply {
            seq: self.next_seq,
            turn_id: turn_id.to_string(),
            conversation_ref,
            text: text.to_string(),
            error_code: error.as_ref().map(|e| e.0.clone()),
            error_message: error.map(|e| e.1),
        });
        while self.ring.len() > REPLY_RING {
            self.ring.pop_front();
        }
    }
    fn after(&self, after: u64) -> Vec<Reply> {
        self.ring
            .iter()
            .filter(|r| r.seq > after)
            .cloned()
            .collect()
    }
}

fn dispatch(msg: CoordinatorMsg, replies: &Mutex<Replies>) {
    match msg.payload {
        Some(coordinator_msg::Payload::OutboundStart(s)) => replies
            .lock()
            .unwrap()
            .on_start(&s.turn_id, &s.conversation_ref),
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            let error = e.error.map(|err| (err.code, err.message));
            replies.lock().unwrap().on_end(&e.turn_id, &e.text, error)
        }
        Some(coordinator_msg::Payload::Registered(r)) => {
            tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
        }
        // Chunks (never declared), presence: nothing to record.
        _ => {}
    }
}

// ---------- HTTP control surface ----------

struct AppState {
    outbox: mpsc::Sender<ChannelMsg>,
    replies: Arc<Mutex<Replies>>,
    seen: Mutex<HashSet<String>>,
}

impl AppState {
    /// `true` the first time `key` is seen (bounded; a vehicle needs no eviction policy beyond a cap).
    fn first_sight(&self, key: &str) -> bool {
        let mut seen = self.seen.lock().unwrap();
        if seen.len() >= SEEN_CAP {
            seen.clear();
        }
        seen.insert(key.to_string())
    }
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/inbound", post(post_inbound))
        .route("/identity-event", post(post_identity_event))
        .route("/retract", post(post_retract))
        .route("/replies", get(get_replies))
        .with_state(state)
}

async fn post_inbound(
    State(s): State<Arc<AppState>>,
    Json(req): Json<InboundRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    if req.text.len() as u32 > MAX_MESSAGE_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({"error": "message exceeds max_message_bytes"})),
        );
    }
    let inbound = match build_inbound(&req, now_millis()) {
        Ok(i) => i,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": e})),
            )
        }
    };
    if !req.redeliver
        && !inbound.idempotency_key.is_empty()
        && !s.first_sight(&inbound.idempotency_key)
    {
        return (StatusCode::OK, Json(serde_json::json!({"duplicate": true})));
    }
    let _ = s
        .outbox
        .send(ChannelMsg {
            payload: Some(channel_msg::Payload::Inbound(inbound)),
        })
        .await;
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"sent": true})),
    )
}

async fn post_identity_event(
    State(s): State<Arc<AppState>>,
    Json(req): Json<IdentityEventRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    match build_identity_event(&req) {
        Ok(m) => {
            let _ = s.outbox.send(m).await;
            (
                StatusCode::ACCEPTED,
                Json(serde_json::json!({"sent": true})),
            )
        }
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error": e})),
        ),
    }
}

async fn post_retract(
    State(s): State<Arc<AppState>>,
    Json(req): Json<RetractRequest>,
) -> (StatusCode, Json<serde_json::Value>) {
    let _ = s.outbox.send(build_retraction(&req)).await;
    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({"sent": true})),
    )
}

#[derive(Deserialize)]
struct AfterQuery {
    #[serde(default)]
    after: u64,
}

async fn get_replies(
    State(s): State<Arc<AppState>>,
    Query(q): Query<AfterQuery>,
) -> Json<serde_json::Value> {
    let replies = s.replies.lock().unwrap();
    Json(serde_json::json!({"replies": replies.after(q.after), "last_seq": replies.next_seq}))
}

// ---------- the coordinator link (reconnects forever; a vehicle needs no smarter backoff) ----------

type SharedOutboxRx = Arc<tokio::sync::Mutex<mpsc::Receiver<ChannelMsg>>>;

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

async fn connect_once(
    cfg: &Config,
    outbox_rx: SharedOutboxRx,
    replies: Arc<Mutex<Replies>>,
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
        // Register MUST be the first message on every (re)connect.
        yield ChannelMsg { payload: Some(channel_msg::Payload::Register(register)) };
        let mut rx = outbox_rx.lock().await;
        while let Some(m) = rx.recv().await {
            yield m;
        }
    };
    let mut req = Request::new(outbound);
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(credential.as_str())?);
    let mut inbound = client.session(req).await?.into_inner();
    while let Some(msg) = inbound.message().await? {
        dispatch(msg, &replies);
    }
    Ok(())
}

async fn run_channel_link(
    cfg: Config,
    outbox_rx: mpsc::Receiver<ChannelMsg>,
    replies: Arc<Mutex<Replies>>,
) {
    let outbox_rx: SharedOutboxRx = Arc::new(tokio::sync::Mutex::new(outbox_rx));
    let mut backoff = Duration::from_millis(500);
    loop {
        match connect_once(&cfg, outbox_rx.clone(), replies.clone()).await {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(e) => {
                tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
        tokio::time::sleep(backoff).await;
    }
}

#[tokio::main]
async fn main() {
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
    let (outbox_tx, outbox_rx) = mpsc::channel::<ChannelMsg>(256);
    let replies = Arc::new(Mutex::new(Replies::default()));
    tokio::spawn(run_channel_link(cfg.clone(), outbox_rx, replies.clone()));
    let app = build_router(Arc::new(AppState {
        outbox: outbox_tx,
        replies,
        seen: Mutex::new(HashSet::new()),
    }));
    let listener = tokio::net::TcpListener::bind(&cfg.http_bind).await.unwrap();
    // The conformance harness learns the ephemeral port from this line (same contract as reference/channel-http).
    println!("KUBECLAW_HTTP_BOUND={}", listener.local_addr().unwrap());
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn req(native: &str) -> InboundRequest {
        InboundRequest {
            native_identity: native.into(),
            conversation_ref: "C1".into(),
            text: "hi".into(),
            ..Default::default()
        }
    }

    #[test]
    fn conversation_kind_mapping_covers_names_integers_and_garbage() {
        assert_eq!(parse_conversation_kind("direct"), Ok(1));
        assert_eq!(parse_conversation_kind("group"), Ok(2));
        assert_eq!(parse_conversation_kind("unspecified"), Ok(0));
        assert_eq!(parse_conversation_kind(""), Ok(0));
        assert_eq!(
            parse_conversation_kind("7"),
            Ok(7),
            "a raw integer reaches the wire so the coordinator's fail-closed path can be tested"
        );
        assert!(parse_conversation_kind("dm").is_err());
    }

    #[test]
    fn event_kind_and_control_mapping() {
        assert_eq!(parse_event_kind("key_changed"), Ok(1));
        assert_eq!(parse_event_kind("device_added"), Ok(2));
        assert_eq!(parse_event_kind("device_removed"), Ok(3));
        assert_eq!(parse_event_kind("unspecified"), Ok(0));
        assert_eq!(parse_event_kind("9"), Ok(9));
        assert!(
            parse_event_kind("").is_err(),
            "an event with no kind is a harness bug, not an UNSPECIFIED"
        );
        assert_eq!(parse_control("cancel"), Ok(1));
        assert_eq!(parse_control(""), Ok(0));
    }

    #[test]
    fn build_inbound_maps_every_field_and_never_namespaces_the_identity() {
        let aci = "0b1c2d3e-0000-4000-8000-000000000001";
        let r = InboundRequest {
            message_id: "m-1".into(),
            fingerprint: "ab:cd".into(),
            kind: "direct".into(),
            ..req(aci)
        };
        let i = build_inbound(&r, 42).unwrap();
        assert_eq!(
            i.native_identity, aci,
            "un-namespaced: the coordinator applies channel:<instance> itself"
        );
        assert!(!i.native_identity.starts_with("channel:"));
        assert_eq!(
            (
                i.conversation_ref.as_str(),
                i.text.as_str(),
                i.idempotency_key.as_str(),
                i.ts,
                i.control,
                i.conversation_kind,
                i.attested_fingerprint.as_str()
            ),
            ("C1", "hi", "m-1", 42, 0, 1, "ab:cd")
        );
        assert!(
            i.signed_payload.is_empty() && i.signed_request.is_none() && i.attachments.is_empty()
        );
        assert!(build_inbound(&req(""), 0).is_err());
        assert!(build_inbound(
            &InboundRequest {
                control: "bogus".into(),
                ..req("n")
            },
            0
        )
        .is_err());
    }

    #[test]
    fn identity_event_maps_all_fields() {
        let m = build_identity_event(&IdentityEventRequest {
            native_identity: "aci".into(),
            kind: "key_changed".into(),
            fingerprint: "new".into(),
        })
        .unwrap();
        match m.payload {
            Some(channel_msg::Payload::IdentityEvent(e)) => assert_eq!(
                (e.native_identity.as_str(), e.kind, e.fingerprint.as_str()),
                ("aci", 1, "new")
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn an_unknown_request_field_is_rejected() {
        assert!(
            serde_json::from_str::<InboundRequest>(r#"{"native_identity":"n","bogus":1}"#).is_err()
        );
    }

    #[test]
    fn the_reply_ring_keeps_the_last_256_and_filters_by_seq() {
        let mut r = Replies::default();
        r.on_start("t0", "C-first");
        for i in 0..300 {
            r.on_end(&format!("t{i}"), "x", None);
        }
        assert_eq!(r.ring.len(), REPLY_RING);
        assert_eq!(r.ring.front().unwrap().seq, 300 - 256 + 1);
        assert_eq!(r.after(290).len(), 10);
        let mut r = Replies::default();
        r.on_start("t", "C9");
        r.on_end("t", "", Some(("group_tools_disabled".into(), "m".into())));
        let got = &r.after(0)[0];
        assert_eq!(
            (got.conversation_ref.as_str(), got.error_code.as_deref()),
            ("C9", Some("group_tools_disabled"))
        );
    }

    async fn send(app: &Router, body: serde_json::Value) -> StatusCode {
        app.clone()
            .oneshot(
                HttpRequest::post("/inbound")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn the_router_dedupes_on_message_id_unless_redeliver_and_rejects_oversize() {
        let (tx, mut rx) = mpsc::channel(8);
        let app = build_router(Arc::new(AppState {
            outbox: tx,
            replies: Arc::new(Mutex::new(Replies::default())),
            seen: Mutex::new(HashSet::new()),
        }));
        let body = serde_json::json!({"native_identity": "n", "text": "hi", "message_id": "k1"});
        assert_eq!(send(&app, body.clone()).await, StatusCode::ACCEPTED);
        assert_eq!(
            send(&app, body.clone()).await,
            StatusCode::OK,
            "the second send of the same message_id is deduped"
        );
        let mut redeliver = body.clone();
        redeliver["redeliver"] = serde_json::json!(true);
        assert_eq!(
            send(&app, redeliver).await,
            StatusCode::ACCEPTED,
            "redeliver bypasses the dedupe (positive control)"
        );
        let mut n = 0;
        while rx.try_recv().is_ok() {
            n += 1;
        }
        assert_eq!(
            n, 2,
            "exactly the first send and the redelivery reached the wire"
        );
        let big = serde_json::json!({"native_identity": "n", "text": "x".repeat(65_537)});
        assert_eq!(send(&app, big).await, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(
            rx.try_recv().is_err(),
            "an oversized message never reaches the wire"
        );
    }

    #[test]
    fn inbound_request_passes_native_message_id_through() {
        let r = InboundRequest { native_message_id: "nm-1".into(), ..req("n") };
        assert_eq!(build_inbound(&r, 0).unwrap().native_message_id, "nm-1");
        // absent = empty, as before
        assert_eq!(build_inbound(&req("n"), 0).unwrap().native_message_id, "");
        let parsed: InboundRequest = serde_json::from_str(r#"{"native_identity":"n","native_message_id":"x"}"#).unwrap();
        assert_eq!(parsed.native_message_id, "x");
    }

    #[test]
    fn retract_endpoint_builds_a_message_retracted_frame() {
        let m = build_retraction(&RetractRequest { conversation_ref: "C1".into(), native_message_id: "nm-1".into() });
        match m.payload {
            Some(channel_msg::Payload::MessageRetracted(r)) => {
                assert_eq!((r.conversation_ref.as_str(), r.native_message_id.as_str()), ("C1", "nm-1"));
            }
            other => panic!("{other:?}"),
        }
        // the vehicle forwards whatever it is given (the e2e and conformance tests send malformed ids on purpose)
        let empty = build_retraction(&RetractRequest { conversation_ref: String::new(), native_message_id: String::new() });
        assert!(matches!(empty.payload, Some(channel_msg::Payload::MessageRetracted(_))));
        assert!(serde_json::from_str::<RetractRequest>(r#"{"conversation_ref":"c","native_message_id":"m","bogus":1}"#).is_err());
    }

    #[test]
    fn register_declares_retractions() {
        let cfg = Config {
            coordinator_addr: "http://x".into(),
            instance_id: "i".into(),
            credential_file: "/dev/null".into(),
            http_bind: "127.0.0.1:0".into(),
        };
        let f = cfg.register().features.unwrap();
        assert!(f.retractions);
        assert!(!f.tool_events && !f.attachments, "nothing else changed");
    }

    #[tokio::test]
    async fn the_retract_route_sends_the_frame_on_the_outbox() {
        let (tx, mut rx) = mpsc::channel(8);
        let app = build_router(Arc::new(AppState {
            outbox: tx,
            replies: Arc::new(Mutex::new(Replies::default())),
            seen: Mutex::new(HashSet::new()),
        }));
        let resp = app
            .clone()
            .oneshot(
                HttpRequest::post("/retract")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"conversation_ref":"C1","native_message_id":"nm-1"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        match rx.try_recv().unwrap().payload {
            Some(channel_msg::Payload::MessageRetracted(r)) => assert_eq!(r.native_message_id, "nm-1"),
            other => panic!("{other:?}"),
        }
        // a malformed body is a 4xx and sends nothing (control)
        let bad = app
            .oneshot(HttpRequest::post("/retract").header("content-type", "application/json").body(Body::from(r#"{"bogus":1}"#)).unwrap())
            .await
            .unwrap();
        assert!(bad.status().is_client_error());
        assert!(rx.try_recv().is_err());
    }
}
