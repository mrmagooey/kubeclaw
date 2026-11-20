//! `reference/channel-webhook`: the minimal vehicle for the
//! `signed_webhook` verification scheme (risk 97 gap-closure,
//! docs/specs/2026-10-01-v2-signed-webhook.md). Unlike
//! `reference/channel-http`, this adapter has exactly ONE HTTP route,
//! `POST /webhook`, and forwards the raw request byte-for-byte: no
//! parsing, no idempotency cache (signed_webhook's dedupe is entirely
//! server-side, V16/V19: "the coordinator alone selects the headers it
//! needs"), no attachment handling (V7 refuses them outright). Mirrors
//! `reference/channel-http`'s `Config`/reconnect/`dispatch` shape, stripped
//! to this scheme's minimum (reference-adapters-are-vehicles: only the
//! core interfaces need exercising, not adapter-only polish).
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, ChannelMsg, Features, Inbound,
    Register, SignedRequest,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";
/// Must match `crates/coordinator/src/auth/signed_webhook.rs::MAX_SIGNED_REQUEST_BODY_BYTES`
/// (V19) -- this adapter refuses an oversized body itself (so the
/// coordinator never even sees it over the wire), but the ceiling value
/// itself is the coordinator's, not this vehicle's own invention.
const MAX_SIGNED_BODY_BYTES: usize = 1_048_576;

#[derive(Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    /// Sent as `Register.channel_type`; must equal the instance's registered type.
    channel_type: String,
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
            channel_type: std::env::var("KUBECLAW_CHANNEL_TYPE")
                .unwrap_or_else(|_| "webhook".to_string()),
            credential_file: std::env::var("KUBECLAW_CHANNEL_CREDENTIAL_FILE")
                .expect("KUBECLAW_CHANNEL_CREDENTIAL_FILE must be set"),
            http_bind: std::env::var("KUBECLAW_HTTP_BIND")
                .unwrap_or_else(|_| "0.0.0.0:8080".to_string()),
        }
    }

    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: self.channel_type.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: false,
                attachments: false,
                threads: true,
                reactions: false,
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        }
    }
}

/// The body of the webhook POST, parsed only far enough to find the one
/// claim the coordinator cross-checks itself (V21's `conversation_ref`
/// formula) -- identity/text/idempotency are NOT this adapter's job for
/// this scheme (V19: "the adapter forwards every header it received ...
/// the coordinator alone selects the headers it needs"). This adapter
/// still has to supply SOME `conversation_ref` claim (it is a required
/// `Inbound` wire field) -- it reads it from the same body the signature
/// covers, via a fixed Slack-shaped pointer, matching the manifest's own
/// `conversation_pointer` convention (spec §10's worked example:
/// `/event/channel`). A genuinely vendor-agnostic adapter would make this
/// configurable too; this reference vehicle is deliberately Slack-shaped
/// (ponytail: a second vendor's own adapter would need its own, equally
/// thin, claim-extraction -- the whole point of this scheme is that only
/// the CLAIM extraction is per-vendor adapter code; the proof itself is
/// not).
fn claimed_conversation_ref(body: &[u8]) -> String {
    serde_json_value_pointer(body, "/event/channel").unwrap_or_default()
}

fn serde_json_value_pointer(body: &[u8], pointer: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(body).ok()?;
    v.pointer(pointer)?.as_str().map(str::to_string)
}

// No `Ack`/`Outbox` wrapper enum: unlike `reference/channel-http` (which
// legitimately sends both `Inbound` and `Ack` frames back over the same
// stream), this vehicle is a strict one-way forward with no idempotency
// cache to ack against (ponytail: an enum of one live variant is a
// speculative abstraction -- add it back only if this adapter ever grows
// a second frame kind to send).
struct AppState {
    outbox_tx: mpsc::Sender<Inbound>,
}

fn lowercased_headers(headers: &HeaderMap) -> HashMap<String, String> {
    headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|v| (k.as_str().to_ascii_lowercase(), v.to_string()))
        })
        .collect()
}

async fn post_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: bytes::Bytes,
) -> StatusCode {
    if body.len() > MAX_SIGNED_BODY_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE;
    }
    let conversation_ref = claimed_conversation_ref(&body);
    let inbound = Inbound {
        conversation_ref,
        native_identity: String::new(), // ignored for signed_webhook -- identity comes from the verified body
        text: String::new(), // ignored for signed_webhook -- text comes from the verified body
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: String::new(), // ignored -- dedupe is server-side (credential+signature)
        ts: now_millis(),
        signed_payload: Vec::new(),
        signed_request: Some(SignedRequest {
            body: body.to_vec(),
            headers: lowercased_headers(&headers),
        }),
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    };
    match state.outbox_tx.send(inbound).await {
        Ok(()) => StatusCode::ACCEPTED,
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route(
            "/webhook",
            post(post_webhook).layer(DefaultBodyLimit::max(MAX_SIGNED_BODY_BYTES + 4096)),
        )
        .with_state(state)
}

async fn dispatch(msg: kubeclaw_proto::channel::CoordinatorMsg) {
    if let Some(kubeclaw_proto::channel::coordinator_msg::Payload::Registered(r)) = msg.payload {
        tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
    }
    // This reference vehicle does not relay replies back to Slack (no real
    // Slack API client, and a real signed_webhook reply would go through a
    // vendor-specific chat API, not this HTTP response) -- an e2e test
    // instead asserts on the reply the coordinator attempted to deliver via
    // the conversation it was addressed to (e.g. a direct DB read), not
    // round-tripped through this adapter's own HTTP surface.
}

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
    outbox_rx: Arc<tokio::sync::Mutex<mpsc::Receiver<Inbound>>>,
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
    while let Some(msg) = inbound.message().await? {
        dispatch(msg).await;
    }
    Ok(())
}

async fn run_channel_link(cfg: Config, outbox_rx: mpsc::Receiver<Inbound>) {
    let outbox_rx = Arc::new(tokio::sync::Mutex::new(outbox_rx));
    let mut backoff = Duration::from_millis(500);
    loop {
        if let Err(e) = connect_once(&cfg, outbox_rx.clone()).await {
            tracing::warn!(error = %e, "coordinator link dropped, reconnecting");
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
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
    let (outbox_tx, outbox_rx) = mpsc::channel::<Inbound>(256);
    tokio::spawn(run_channel_link(cfg.clone(), outbox_rx));
    let state = Arc::new(AppState { outbox_tx });
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(&cfg.http_bind).await.unwrap();
    let bound_addr = listener.local_addr().unwrap();
    println!("KUBECLAW_WEBHOOK_BOUND={bound_addr}");
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claimed_conversation_ref_reads_the_slack_event_channel_pointer() {
        let body = br#"{"event":{"channel":"C123"}}"#;
        assert_eq!(claimed_conversation_ref(body), "C123");
    }

    #[test]
    fn claimed_conversation_ref_is_empty_for_a_non_json_body() {
        assert_eq!(claimed_conversation_ref(b"not json"), "");
    }

    #[test]
    fn lowercased_headers_lowercases_every_key() {
        let mut h = HeaderMap::new();
        h.insert("X-Slack-Signature", "v0=abc".parse().unwrap());
        let got = lowercased_headers(&h);
        assert_eq!(got.get("x-slack-signature"), Some(&"v0=abc".to_string()));
    }

    #[tokio::test]
    async fn post_webhook_rejects_a_body_over_the_size_ceiling() {
        let (tx, _rx) = mpsc::channel(8);
        let state = Arc::new(AppState { outbox_tx: tx });
        let router = build_router(state);
        let oversized = vec![7u8; MAX_SIGNED_BODY_BYTES + 1];
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/webhook")
            .body(axum::body::Body::from(oversized))
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn post_webhook_forwards_an_inbound_with_the_raw_body_and_headers() {
        let (tx, mut rx) = mpsc::channel(8);
        let state = Arc::new(AppState { outbox_tx: tx });
        let router = build_router(state);
        let body = br#"{"event":{"channel":"C1"}}"#.to_vec();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/webhook")
            .header("X-Slack-Signature", "v0=abc")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let inbound = rx.try_recv().unwrap();
        let sr = inbound.signed_request.unwrap();
        assert_eq!(sr.body, body);
        assert_eq!(
            sr.headers.get("x-slack-signature"),
            Some(&"v0=abc".to_string())
        );
        assert_eq!(inbound.conversation_ref, "C1");
    }
}
