//! `channel-web`: the M2c web channel adapter
//! (`docs/specs/2026-09-15-v2-m2c-identity.md` S2/S3, Task 7). A T1 channel
//! that completes an OIDC Authorization Code + PKCE flow and forwards the
//! resulting ID token to the coordinator in `Inbound.signed_payload`. The
//! coordinator -- never this adapter -- verifies that token
//! (`crates/coordinator/src/auth/oidc.rs`, `channel/mod.rs`'s
//! `verify_and_resolve_oidc_principal`); an adapter that verified and then
//! asserted an identity would put the coordinator back to trusting an
//! unverified claim.
//!
//! This is an adapter serving an API, not a UI (architecture spec S8: "No
//! web UI, ever, in v2"). `/login` and `/callback` are the two HTTP legs of
//! the OAuth2 redirect dance; `/message` is the ordinary channel surface,
//! shaped like `reference/channel-http`'s.
//!
//! **This adapter never holds the OIDC client secret.** The `/token`
//! exchange in `exchange_code_for_id_token` goes through the broker, which
//! stamps the secret in via Task 1's body/basic `CredentialPosition`
//! (`crates/broker/src/proxy.rs`) -- this process sends no `client_secret`
//! field at all, and reads no such value from its own config, because it
//! never has one to send.
//!
//! This reference adapter keeps its login state in the in-process `LoginStore` and supports one replica only.
//!
//! Never logs a token, a code, or a verifier -- every error path below is
//! careful to describe *why* something failed without embedding the
//! sensitive value itself.
//!
//! ## What this adapter omits
//!
//! This adapter is a reference implementation of the OIDC protocol surface,
//! not a production pattern. It deliberately omits:
//!
//! - **Session handling**: no cookies or server-side sessions. `/callback`
//!   returns the ID token to the caller, who must present it as a Bearer token
//!   on every `/message`. The only server state is `LoginStore`, an in-process
//!   map of pending PKCE/CSRF login state (lost on restart, not shared across
//!   replicas).
//! - **Token refresh**: does not handle token expiry or request a refresh token.
//!   Token expiry is enforced only by the coordinator.
//! - **Conversation ownership check**: does not verify the caller owns the
//!   conversation they are writing to (see `build_inbound`).
//! - **`conversation_kind`**: always DIRECT (see `build_inbound`): a web conversation is owned by the signed-in user and the
//!   coordinator refuses any other user in it, so it is one-person by construction.
//! - **Attachments**: not declared in Features (see `register`), not accepted in
//!   `post_message`.
//! - **Error rendering**: no typed error codes or localized user-facing messages
//!   (see `render_error`) — only protocol-level `code` and `message` fields.

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, Sse},
        Redirect,
    },
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures::stream::{self, BoxStream};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tonic::metadata::MetadataValue;
use tonic::Request;

use kubeclaw_proto::channel::{
    channel_msg, channel_service_client::ChannelServiceClient, coordinator_msg, Ack, ChannelMsg,
    ConversationKind, CoordinatorMsg, Features, Inbound, Register,
};

const CRED_HEADER: &str = "x-kubeclaw-channel-credential";

// ---------- configuration ----------

#[derive(Clone)]
struct Config {
    coordinator_addr: String,
    instance_id: String,
    credential_file: String,
    http_bind: String,
    max_message_bytes: u32,
    declare_streaming: bool,
    /// The IdP's real `/authorize` endpoint. Hit directly by the user's
    /// browser via a 302 -- never by this process's own egress, so the
    /// T1 NetworkPolicy (broker + coordinator only) has no bearing on it.
    oidc_authorize_url: String,
    /// Public by definition (RFC 6749 S2.2), unlike the client secret this
    /// process deliberately never holds.
    oidc_client_id: String,
    oidc_redirect_uri: String,
    /// Space-separated scopes requested at `/authorize`. Defaults to
    /// `"openid"` alone -- backward compatible, and no group claim is ever
    /// requested unless a deployer opts in via `KUBECLAW_OIDC_SCOPES`. This
    /// matters because the coordinator's group-based RBAC sync
    /// (`crates/coordinator/src/auth/oidc.rs`'s `groups` claim, reconciled
    /// by `kubeclaw_store::identity::reconcile_groups` on every turn) can
    /// only ever see a `groups` claim if the ID token's *requesting scope*
    /// asked for it -- an IdP has no other way to know this deployment
    /// wants it. Not requested by default because some IdPs reject an
    /// unrecognized scope outright, so widening the request is the
    /// deployer's call, not this adapter's.
    oidc_scopes: String,
    /// The full broker-fronted URL for the credentialled token-exchange
    /// catalog entry, e.g.
    /// `http://broker.kubeclaw-e2e.svc.cluster.local:8443/oidc-token/token`.
    /// This *is* this process's own egress -- it goes through the broker
    /// because this pod has none of its own (spec S3).
    broker_token_url: String,
    /// Path to the mounted capability token file authorizing this workload
    /// to spend the token-exchange catalog credential. A file, not an env
    /// var, for the same reason `reference/tool-http-get`'s `TOKEN_PATH`
    /// is: env leaks to `ps`, crash dumps and child processes. Read fresh
    /// on every callback (not cached at startup) so a rotated Secret volume
    /// takes effect without restarting this process.
    broker_token_file: String,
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
            max_message_bytes: 65_536,
            declare_streaming: std::env::var("KUBECLAW_CHANNEL_DECLARE_STREAMING")
                .map(|v| v != "false")
                .unwrap_or(true),
            oidc_authorize_url: std::env::var("KUBECLAW_OIDC_AUTHORIZE_URL")
                .expect("KUBECLAW_OIDC_AUTHORIZE_URL must be set"),
            oidc_client_id: std::env::var("KUBECLAW_OIDC_CLIENT_ID")
                .expect("KUBECLAW_OIDC_CLIENT_ID must be set"),
            oidc_redirect_uri: std::env::var("KUBECLAW_OIDC_REDIRECT_URI")
                .expect("KUBECLAW_OIDC_REDIRECT_URI must be set"),
            oidc_scopes: {
                let raw =
                    std::env::var("KUBECLAW_OIDC_SCOPES").unwrap_or_else(|_| "openid".to_string());
                validate_oidc_scopes(&raw)
                    .unwrap_or_else(|e| panic!("KUBECLAW_OIDC_SCOPES invalid: {e}"))
            },
            broker_token_url: std::env::var("KUBECLAW_BROKER_TOKEN_URL")
                .expect("KUBECLAW_BROKER_TOKEN_URL must be set"),
            broker_token_file: std::env::var("KUBECLAW_BROKER_TOKEN_FILE")
                .expect("KUBECLAW_BROKER_TOKEN_FILE must be set"),
        }
    }

    fn register(&self) -> Register {
        Register {
            instance_id: self.instance_id.clone(),
            channel_type: "web".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            features: Some(Features {
                streaming: self.declare_streaming,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: self.max_message_bytes,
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

/// Builds the `Inbound` the coordinator will receive. `native_identity` is
/// always empty: per spec S2, a channel manifest with
/// `verification: oidc_jwt` means the coordinator derives the principal
/// entirely from the verified OIDC subject inside `signed_payload`
/// (`crates/coordinator/src/channel/mod.rs`'s
/// `verify_and_resolve_oidc_principal`) and never consults
/// `native_identity` on this path -- there is no separate native identity
/// this adapter could assert that would mean anything.
///
/// Every conversation is declared DIRECT: a web conversation belongs to the
/// signed-in user (each message carries that user's own ID token, the first
/// principal claims the conversation) and the coordinator refuses any other
/// user in it, so it is one-person by construction.
fn build_inbound(
    conversation: &str,
    text: &str,
    idempotency_key: &str,
    signed_payload: Vec<u8>,
) -> Inbound {
    Inbound {
        conversation_ref: conversation.to_string(),
        native_identity: String::new(),
        text: text.to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: idempotency_key.to_string(),
        ts: now_millis(),
        signed_payload,
        signed_request: None,
        control: 0,
        conversation_kind: ConversationKind::Direct as i32,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

// ---------- PKCE + CSRF state ----------

/// `n_bytes` random bytes, base64url (no padding) encoded. base64url's
/// alphabet (`A-Za-z0-9-_`) is a subset of RFC 7636's `unreserved`
/// character set, so this is always a valid `code_verifier`/`state` on its
/// own -- no extra filtering needed. 32 bytes encodes to 43 characters,
/// RFC 7636's minimum `code_verifier` length.
fn generate_random_urlsafe(n_bytes: usize) -> String {
    let mut bytes = vec![0u8; n_bytes];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn generate_code_verifier() -> String {
    generate_random_urlsafe(32)
}

fn generate_state() -> String {
    generate_random_urlsafe(32)
}

/// RFC 7636 S4.2: `code_challenge = BASE64URL(SHA256(ASCII(code_verifier)))`.
/// This is the *only* challenge method this adapter ever computes --
/// there is no `plain` branch to accidentally fall into.
fn code_challenge_s256(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

/// What `/login` stashes for the matching `/callback` to find. Keyed by
/// `state` in `LoginStore`, never handed to the browser directly -- the
/// verifier only ever travels between this process's own handlers.
struct PendingLogin {
    verifier: String,
    conversation: String,
    created_at: Instant,
}

/// Bounds how long a `state`/`verifier` pair survives un-consumed -- an
/// abandoned login (browser closed mid-flow) must not accumulate in this
/// map forever. Generous relative to how long a human takes to authenticate
/// at an IdP; irrelevant to the CSRF property itself, which comes from
/// single-use consumption, not from this expiry.
const LOGIN_TTL: Duration = Duration::from_secs(300);

/// Binds a PKCE verifier to the `state` CSRF token that will accompany its
/// matching callback, and consumes that binding exactly once. This -- not
/// the IdP, not TLS -- is the entire CSRF defense for `/callback`: a state
/// value that was never issued, or one already consumed, is rejected.
// ponytail: a single in-process HashMap behind a Mutex, no persistence
// across restarts and no cross-replica sharing -- fine for a reference
// adapter with one replica; a multi-replica deployment would need this
// moved to a shared store (Redis, Postgres) keyed the same way.
#[derive(Default)]
struct LoginStore {
    pending: Mutex<HashMap<String, PendingLogin>>,
}

impl LoginStore {
    fn begin(&self, conversation: String) -> (String, String) {
        let state = generate_state();
        let verifier = generate_code_verifier();
        self.pending.lock().unwrap().insert(
            state.clone(),
            PendingLogin {
                verifier: verifier.clone(),
                conversation,
                created_at: Instant::now(),
            },
        );
        (state, verifier)
    }

    /// Removes and returns the entry for `state` iff it exists and has not
    /// expired. Single-use by construction -- a second call with the same
    /// `state`, whether from a legitimate double-submit or a replayed
    /// callback URL, finds nothing, because the first call already removed
    /// it from the map.
    fn consume(&self, state: &str) -> Option<PendingLogin> {
        let entry = self.pending.lock().unwrap().remove(state)?;
        if entry.created_at.elapsed() > LOGIN_TTL {
            return None;
        }
        Some(entry)
    }
}

/// Validates and normalizes a space-separated OIDC scope list: refuses
/// (returns `Err`) unless `openid` is one of the tokens (OIDC Core S3.1.2.1
/// requires it on every request), and collapses any stray whitespace by
/// re-joining the split tokens with a single space. Failing this at
/// startup beats sending a non-OIDC-compliant request the IdP could reject
/// downstream in a far more confusing way.
fn validate_oidc_scopes(raw: &str) -> Result<String, String> {
    let scopes: Vec<&str> = raw.split_whitespace().collect();
    if !scopes.contains(&"openid") {
        return Err(format!("must include \"openid\", got {raw:?}"));
    }
    Ok(scopes.join(" "))
}

/// The IdP-bound URL `/login` redirects the browser to. A pure function of
/// its inputs so it can be unit-tested without a running server.
fn build_authorize_url(cfg: &Config, oauth_state: &str, challenge: &str) -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("response_type", "code")
        .append_pair("client_id", &cfg.oidc_client_id)
        .append_pair("redirect_uri", &cfg.oidc_redirect_uri)
        .append_pair("scope", &cfg.oidc_scopes)
        .append_pair("state", oauth_state)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .finish();
    format!("{}?{}", cfg.oidc_authorize_url, query)
}

/// Exchanges an authorization `code` (plus the PKCE `code_verifier` it was
/// begun with) for tokens, through the broker's credentialled
/// token-exchange catalog entry. Deliberately sends no `client_secret`
/// field -- the broker's `CredentialPosition::Body`/`Basic` stamping
/// (`crates/broker/src/proxy.rs`) is what supplies it, from a secret this
/// process never reads. `broker_token` is this workload's capability
/// token, authorizing it to spend that catalog credential -- sent via
/// `kubeclaw_proto::TOKEN_HEADER`, never `Authorization` (the broker strips
/// `Authorization` unconditionally before it even looks at the capability
/// token header).
async fn exchange_code_for_id_token(
    cfg: &Config,
    http: &reqwest::Client,
    code: &str,
    code_verifier: &str,
    broker_token: &str,
) -> anyhow::Result<String> {
    let body = form_urlencoded::Serializer::new(String::new())
        .append_pair("grant_type", "authorization_code")
        .append_pair("code", code)
        .append_pair("redirect_uri", &cfg.oidc_redirect_uri)
        .append_pair("client_id", &cfg.oidc_client_id)
        .append_pair("code_verifier", code_verifier)
        .finish();

    let resp = http
        .post(&cfg.broker_token_url)
        .header(kubeclaw_proto::TOKEN_HEADER, broker_token)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("token exchange request failed: {e}"))?;

    let status = resp.status();
    if !status.is_success() {
        // Deliberately no response body in this message -- an error page
        // from the token endpoint is not this adapter's business to embed
        // verbatim, and it must never be able to smuggle a token/secret
        // fragment into a log line via a crafted error response.
        anyhow::bail!("token endpoint returned status {status}");
    }
    let value: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| anyhow::anyhow!("token endpoint response was not valid JSON: {e}"))?;
    value
        .get("id_token")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("token endpoint response carried no id_token field"))
}

/// The token is a FILE, not an env var (same reasoning as
/// `reference/tool-http-get`'s `read_token`): env leaks to `ps`, crash
/// dumps and child processes. Read fresh on every callback rather than
/// cached at startup, so a rotated Secret volume takes effect without
/// restarting this long-running process.
fn read_broker_token(path: &str) -> anyhow::Result<String> {
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .map_err(|e| anyhow::anyhow!("reading broker capability token at {path}: {e}"))
}

// ---------- idempotency (identical machinery to reference/channel-http) ----------

enum IdemState {
    New,
    Pending(Arc<PendingResult>),
    Done(String),
}

struct PendingResult {
    result: Mutex<Option<String>>,
    notify: Notify,
}

async fn await_pending(p: Arc<PendingResult>) -> String {
    loop {
        if let Some(t) = p.result.lock().unwrap().clone() {
            return t;
        }
        p.notify.notified().await;
    }
}

const IDEMPOTENCY_CACHE_CAP: usize = 1024;

#[derive(Default)]
struct IdempotencyCache {
    pending: Mutex<HashMap<String, Arc<PendingResult>>>,
    done: Mutex<HashMap<String, String>>,
    order: Mutex<VecDeque<String>>,
}

impl IdempotencyCache {
    fn check_or_reserve(&self, key: &str) -> IdemState {
        if let Some(text) = self.done.lock().unwrap().get(key) {
            return IdemState::Done(text.clone());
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

    fn complete(&self, key: &str, text: String) {
        // ponytail: bounded FIFO eviction, not a real LRU -- fine for a
        // reference adapter's single-instance idempotency window.
        let mut done = self.done.lock().unwrap();
        done.insert(key.to_string(), text.clone());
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
            *p.result.lock().unwrap() = Some(text);
            p.notify.notify_waiters();
        }
    }
}

// ---------- turn correlation (identical machinery to reference/channel-http) ----------

enum TurnEvent {
    Chunk(String),
    Done {
        turn_id: String,
        text: String,
        error: Option<String>,
    },
}

#[derive(Default)]
struct TurnBinder {
    waiting: Mutex<VecDeque<mpsc::Sender<TurnEvent>>>,
    bound: Mutex<HashMap<String, mpsc::Sender<TurnEvent>>>,
    /// Messages sent but not yet answered by an `OutboundEnd`, with the sender's channel: replayed with the SAME
    /// idempotency_key after a reconnect (guide section 3), so a coordinator that dropped mid-turn still sees them.
    inflight: Mutex<HashMap<String, (Inbound, mpsc::Sender<TurnEvent>, std::time::Instant)>>,
}

/// Replay buffer bounds (see `TurnBinder::track_inflight` / `expire_inflight`).
const INFLIGHT_CAP: usize = 256;
const INFLIGHT_TTL: Duration = Duration::from_secs(5 * 60);

impl TurnBinder {
    fn register_waiter(&self, tx: mpsc::Sender<TurnEvent>) {
        self.waiting.lock().unwrap().push_back(tx);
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

    /// The unanswered messages to resend on a new session, each with its waiter back in the queue so the
    /// replay's reply (a new turn id) reaches the original request.
    fn replay_inflight(&self) -> Vec<Inbound> {
        self.expire_inflight(INFLIGHT_TTL);
        let inflight = self.inflight.lock().unwrap();
        let mut waiting = self.waiting.lock().unwrap();
        inflight
            .values()
            .map(|(inbound, tx, _)| {
                if !waiting.iter().any(|w| w.same_channel(tx)) {
                    waiting.push_back(tx.clone());
                }
                inbound.clone()
            })
            .collect()
    }

    fn resolve(&self, turn_id: &str) -> Option<mpsc::Sender<TurnEvent>> {
        let mut bound = self.bound.lock().unwrap();
        if let Some(tx) = bound.get(turn_id) {
            return Some(tx.clone());
        }
        let tx = self.waiting.lock().unwrap().pop_front()?;
        bound.insert(turn_id.to_string(), tx.clone());
        Some(tx)
    }

    fn forget_waiter(&self, tx: &mpsc::Sender<TurnEvent>) {
        self.waiting.lock().unwrap().retain(|w| !w.same_channel(tx));
    }

    fn release(&self, turn_id: &str) {
        self.bound.lock().unwrap().remove(turn_id);
    }

    /// Handles an End carrying `duplicate_delivery` (guide: never render it). It answers a RESEND of a message the
    /// coordinator already has, so it must not complete the waiter (the original turn's real reply is still
    /// coming, under its own turn id) nor be cached as the reply: just forget the duplicate's own turn.
    fn on_duplicate_end(&self, turn_id: &str) {
        self.release(turn_id);
    }
}

/// TEST VEHICLE (D4, D26): the only oidc reference adapter had no cancel endpoint, so the e2e suite could not drive an
/// oidc CANCEL. Not a production pattern.
const CANCEL_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

fn fresh_cancel_key() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("cancel-{nanos}-{n}")
}

fn build_cancel(conversation: &str, signed_payload: Vec<u8>) -> Inbound {
    let mut i = build_inbound(conversation, "", &fresh_cancel_key(), signed_payload);
    i.control = kubeclaw_proto::channel::Control::Cancel as i32;
    i
}

fn cancel_succeeded(text: &str, error: &Option<String>) -> bool {
    error.is_none() && text == "cancelled"
}

#[derive(Deserialize)]
struct CancelRequest {
    conversation: String,
}

async fn post_cancel(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CancelRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let id_token = bearer_token(&headers).ok_or((
        StatusCode::UNAUTHORIZED,
        "missing Authorization: Bearer <id_token>".to_string(),
    ))?;
    let (tx, mut rx) = mpsc::channel::<TurnEvent>(8);
    state.turns.register_waiter(tx.clone());
    let cancel = build_cancel(&req.conversation, id_token.into_bytes());
    if state
        .outbox_tx
        .send(Outbox::Inbound(Box::new(cancel)))
        .await
        .is_err()
    {
        state.turns.forget_waiter(&tx);
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            "coordinator link down".to_string(),
        ));
    }
    let reply = tokio::time::timeout(CANCEL_REPLY_TIMEOUT, async {
        while let Some(ev) = rx.recv().await {
            if let TurnEvent::Done {
                turn_id,
                text,
                error,
            } = ev
            {
                return Some((turn_id, text, error));
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    match reply {
        Some((turn_id, text, error)) => {
            state.turns.release(&turn_id);
            Ok(Json(
                serde_json::json!({"cancelled": cancel_succeeded(&text, &error), "text": text, "error": error}),
            ))
        }
        None => {
            state.turns.forget_waiter(&tx);
            Err((
                StatusCode::GATEWAY_TIMEOUT,
                "no reply from the coordinator to the cancel request".to_string(),
            ))
        }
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
    logins: LoginStore,
    http: reqwest::Client,
}

#[derive(Deserialize)]
struct LoginQuery {
    conversation: String,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: String,
    state: String,
}

#[derive(Deserialize)]
struct MessageRequest {
    conversation: String,
    text: String,
    idempotency_key: String,
}

type EventStream = BoxStream<'static, Result<Event, Infallible>>;

fn render_chunk(delta: &str) -> serde_json::Value {
    serde_json::json!({ "delta": delta })
}

fn render_done(text: &str) -> serde_json::Value {
    serde_json::json!({ "done": true, "text": text })
}

fn final_only_stream(text: String) -> Sse<EventStream> {
    let event = Event::default().data(render_done(&text).to_string());
    Sse::new(Box::pin(stream::once(async move { Ok(event) })))
}

async fn healthz() -> &'static str {
    "ok"
}

/// Starts the Authorization Code + PKCE flow: mints a fresh verifier/state
/// pair, binds them to `conversation`, and 302s the browser to the IdP.
/// This redirect is the browser's own network hop, not this pod's egress --
/// the T1 NetworkPolicy (broker + coordinator only) has no bearing on it.
async fn login(State(state): State<Arc<AppState>>, Query(q): Query<LoginQuery>) -> Redirect {
    let (oauth_state, verifier) = state.logins.begin(q.conversation);
    let challenge = code_challenge_s256(&verifier);
    Redirect::to(&build_authorize_url(&state.cfg, &oauth_state, &challenge))
}

/// The IdP redirects the browser back here with `code` and `state`.
/// `state` must match a still-pending, unconsumed login (the CSRF check);
/// on success, the bound verifier completes the token exchange through the
/// broker and the resulting ID token is handed back to the caller -- this
/// is an API response, not a rendered page (spec S8).
async fn callback(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CallbackQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, String)> {
    let pending = state.logins.consume(&q.state).ok_or((
        StatusCode::BAD_REQUEST,
        "invalid, expired, or already-used state".to_string(),
    ))?;

    let broker_token = read_broker_token(&state.cfg.broker_token_file).map_err(|e| {
        tracing::error!(error = %e, "reading broker capability token failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "broker capability token unavailable".to_string(),
        )
    })?;

    let id_token = exchange_code_for_id_token(
        &state.cfg,
        &state.http,
        &q.code,
        &pending.verifier,
        &broker_token,
    )
    .await
    .map_err(|e| {
        // `e` is one of exchange_code_for_id_token's own fixed-shape
        // messages (status code, JSON-parse failure, missing field) --
        // never the token/code/verifier themselves. See that function's
        // doc comment.
        tracing::warn!(error = %e, "OIDC token exchange failed");
        (StatusCode::BAD_GATEWAY, "token exchange failed".to_string())
    })?;

    Ok(Json(serde_json::json!({
        "conversation": pending.conversation,
        "id_token": id_token,
    })))
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(|s| s.to_string())
}

/// The ordinary channel surface, shaped like `reference/channel-http`'s
/// `post_message`, plus the one thing that makes this a web *OIDC* channel:
/// the caller's `Authorization: Bearer <id_token>` becomes
/// `Inbound.signed_payload` verbatim. A request with no bearer token is
/// rejected here rather than forwarded with an empty payload -- this
/// adapter has nothing else it could assert as an identity (see
/// `build_inbound`'s doc comment).
async fn post_message(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<MessageRequest>,
) -> Result<Sse<EventStream>, (StatusCode, String)> {
    let id_token = bearer_token(&headers).ok_or((
        StatusCode::UNAUTHORIZED,
        "missing Authorization: Bearer <id_token> (obtain one via /login + /callback)".to_string(),
    ))?;

    if exceeds_limit(&req.text, state.cfg.max_message_bytes) {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "text exceeds max_message_bytes={}",
                state.cfg.max_message_bytes
            ),
        ));
    }

    match state.idempotency.check_or_reserve(&req.idempotency_key) {
        IdemState::Done(text) => return Ok(final_only_stream(text)),
        IdemState::Pending(p) => return Ok(final_only_stream(await_pending(p).await)),
        IdemState::New => {}
    }

    let (tx, mut rx) = mpsc::channel::<TurnEvent>(32);
    state.turns.register_waiter(tx.clone());

    let inbound = build_inbound(
        &req.conversation,
        &req.text,
        &req.idempotency_key,
        id_token.into_bytes(),
    );
    state
        .turns
        .track_inflight(&req.idempotency_key, inbound.clone(), tx);
    state
        .outbox_tx
        .send(Outbox::Inbound(Box::new(inbound)))
        .await
        .map_err(|_| {
            state.turns.untrack_inflight(&req.idempotency_key);
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "coordinator link down".to_string(),
            )
        })?;

    let idem = req.idempotency_key.clone();
    let idem_cache = state.idempotency.clone();
    let outbox_tx = state.outbox_tx.clone();
    let turns = state.turns.clone();

    let (render_tx, mut render_rx) = mpsc::channel::<TurnEvent>(32);
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            match ev {
                TurnEvent::Chunk(delta) => {
                    let _ = render_tx.send(TurnEvent::Chunk(delta)).await;
                }
                TurnEvent::Done {
                    turn_id,
                    text,
                    error,
                } => {
                    let shown = error.unwrap_or(text);
                    idem_cache.complete(&idem, shown.clone());
                    turns.release(&turn_id);
                    turns.untrack_inflight(&idem);
                    let _ = outbox_tx
                        .send(Outbox::Ack(Ack {
                            turn_id: turn_id.clone(),
                            native_message_id: format!("web:{idem}"),
                            error: None,
                        }))
                        .await;
                    let _ = render_tx
                        .send(TurnEvent::Done {
                            turn_id,
                            text: shown,
                            error: None,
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
                TurnEvent::Done { text, .. } => {
                    yield Ok(Event::default().data(render_done(&text).to_string()));
                    break;
                }
            }
        }
    };

    Ok(Sse::new(Box::pin(stream)))
}

// ---------- coordinator link (identical machinery to reference/channel-http) ----------

/// Renders a coordinator error as a human-readable message built from the
/// error's code and message fields, avoiding Debug-format markers like `{` or `Error {`.
fn render_error(err: &kubeclaw_proto::channel::Error) -> String {
    let code = &err.code;
    let message = &err.message;
    if message.is_empty() {
        code.clone()
    } else {
        format!("{}: {}", code, message)
    }
}

async fn dispatch(msg: CoordinatorMsg, turns: &TurnBinder) {
    match msg.payload {
        Some(coordinator_msg::Payload::OutboundStart(s)) => {
            turns.resolve(&s.turn_id);
        }
        Some(coordinator_msg::Payload::OutboundChunk(c)) => {
            if let Some(tx) = turns.resolve(&c.turn_id) {
                let _ = tx.send(TurnEvent::Chunk(c.text_delta)).await;
            }
        }
        Some(coordinator_msg::Payload::OutboundEnd(e)) => {
            if e.error
                .as_ref()
                .is_some_and(|err| err.code == "duplicate_delivery")
            {
                turns.on_duplicate_end(&e.turn_id);
                return;
            }
            if let Some(tx) = turns.resolve(&e.turn_id) {
                let error = e.error.map(|err| render_error(&err));
                let _ = tx
                    .send(TurnEvent::Done {
                        turn_id: e.turn_id,
                        text: e.text,
                        error,
                    })
                    .await;
            }
        }
        Some(coordinator_msg::Payload::Registered(r)) => {
            tracing::info!(instance_id = %r.instance_id, "registered with the coordinator");
        }
        // Redact is only sent to adapters that declared Features.redaction; this one does not.
        Some(coordinator_msg::Payload::Presence(_))
        | Some(coordinator_msg::Payload::Redact(_))
        // Approval frames are only sent to adapters that declared Features.approvals; this one does not.
        | Some(coordinator_msg::Payload::ApprovalRequest(_))
        | Some(coordinator_msg::Payload::ApprovalResolved(_))
        | Some(coordinator_msg::Payload::ToolActivityEvent(_))
        | Some(coordinator_msg::Payload::ThinkingDelta(_))
        | None => {}
    }
}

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
mod error_rendering_tests {
    use super::*;

    #[test]
    fn error_rendering_contains_no_debug_markers() {
        // Test with both code and message
        let err = kubeclaw_proto::channel::Error {
            code: "test_error".to_string(),
            message: "this is a test message".to_string(),
        };
        let rendered = render_error(&err);
        assert!(!rendered.contains("{"), "rendered error should not contain Debug marker");
        assert!(!rendered.contains("Error {"), "rendered error should not contain Debug marker");
        assert_eq!(rendered, "test_error: this is a test message");

        // Test with code only (empty message)
        let err2 = kubeclaw_proto::channel::Error {
            code: "another_error".to_string(),
            message: String::new(),
        };
        let rendered2 = render_error(&err2);
        assert!(!rendered2.contains("{"), "rendered error should not contain Debug marker");
        assert_eq!(rendered2, "another_error");
    }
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
        dispatch(msg, &turns).await;
    }
    Ok(())
}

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

    tokio::spawn(run_channel_link(cfg.clone(), outbox_rx, turns.clone()));

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .expect("reqwest client with only a timeout set cannot fail to build");

    let state = Arc::new(AppState {
        cfg: cfg.clone(),
        outbox_tx,
        turns,
        idempotency: Arc::new(IdempotencyCache::default()),
        logins: LoginStore::default(),
        http,
    });

    let app = Router::new()
        .route("/login", get(login))
        .route("/callback", get(callback))
        .route("/message", post(post_message))
        .route("/cancel", post(post_cancel))
        .route("/healthz", get(healthz))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(&cfg.http_bind).await.unwrap();
    // Report the address actually bound, as a single stable stdout line,
    // before serving -- lets a test that spawns this adapter as a child
    // process learn its real ephemeral port with no bind/close/rebind race.
    // Mirrors reference/channel-http's identical convention exactly.
    let bound_addr = listener.local_addr().unwrap();
    println!("KUBECLAW_HTTP_BOUND={bound_addr}");
    tracing::info!(%bound_addr, "web channel adapter listening");
    axum::serve(listener, app).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn test_cfg(broker_token_url: String) -> Config {
        Config {
            coordinator_addr: "http://coordinator:9000".to_string(),
            instance_id: "web-test".to_string(),
            credential_file: "/dev/null".to_string(),
            http_bind: "0.0.0.0:0".to_string(),
            max_message_bytes: 65_536,
            declare_streaming: true,
            oidc_authorize_url: "https://idp.example.com/authorize".to_string(),
            oidc_client_id: "kubeclaw-web".to_string(),
            oidc_redirect_uri: "https://web.example.com/callback".to_string(),
            oidc_scopes: "openid".to_string(),
            broker_token_url,
            broker_token_file: "/dev/null".to_string(),
        }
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

    // ---- PKCE derivation ----

    #[test]
    fn code_challenge_matches_the_rfc7636_appendix_b_test_vector() {
        // RFC 7636 Appendix B's worked example: a fixed verifier and its
        // known-correct S256 challenge. A real, independently-published
        // positive control -- this is not just "some challenge came out",
        // it is *the* correct challenge for this exact verifier.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = code_challenge_s256(verifier);
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn code_challenge_is_a_hash_never_the_verifier_itself() {
        // Guards against a regression to the RFC's forbidden `plain`
        // method (challenge == verifier), which this code never offers as
        // an option in the first place -- pinned here so it stays that way.
        let verifier = generate_code_verifier();
        let challenge = code_challenge_s256(&verifier);
        assert_ne!(challenge, verifier);
        // Positive control: the same verifier always derives the same
        // challenge (deterministic), so the inequality above is about the
        // hash actually differing, not about non-determinism.
        assert_eq!(challenge, code_challenge_s256(&verifier));
    }

    #[test]
    fn random_verifiers_and_states_are_unique_and_url_safe() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..200 {
            let v = generate_code_verifier();
            let s = generate_state();
            assert_ne!(v, s, "a verifier must never equal its own state");
            assert!(v.len() >= 43, "RFC 7636 minimum code_verifier length");
            for value in [&v, &s] {
                assert!(
                    value
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
                    "must use only RFC 7636 unreserved characters: {value}"
                );
                assert!(seen.insert(value.clone()), "collision on {value}");
            }
        }
    }

    // ---- CSRF state handling ----

    #[test]
    fn login_store_consumes_a_state_exactly_once() {
        let store = LoginStore::default();
        let (state, verifier) = store.begin("conv-1".to_string());

        // Positive control: the freshly-issued state consumes successfully
        // and returns exactly what begin() bound to it.
        let pending = store.consume(&state).expect("first consume must succeed");
        assert_eq!(pending.verifier, verifier);
        assert_eq!(pending.conversation, "conv-1");

        // The claim under test: a replayed callback (same state again) is
        // the CSRF attack this whole store exists to prevent.
        assert!(
            store.consume(&state).is_none(),
            "a state must not be consumable twice"
        );
    }

    #[test]
    fn login_store_binds_each_verifier_to_its_own_state_only() {
        let store = LoginStore::default();
        let (state_a, verifier_a) = store.begin("conv-a".to_string());
        let (state_b, verifier_b) = store.begin("conv-b".to_string());
        assert_ne!(state_a, state_b);
        assert_ne!(verifier_a, verifier_b);

        let pending_b = store.consume(&state_b).expect("state_b is pending");
        assert_eq!(pending_b.verifier, verifier_b);
        assert_eq!(pending_b.conversation, "conv-b");

        // Positive control that state_a is a real, independent, still-live
        // entry -- not merely that state_b's consume happened to work.
        let pending_a = store.consume(&state_a).expect("state_a is still pending");
        assert_eq!(pending_a.verifier, verifier_a);
        assert_eq!(pending_a.conversation, "conv-a");
    }

    #[test]
    fn login_store_rejects_a_state_it_never_issued() {
        let store = LoginStore::default();
        assert!(store.consume("never-issued").is_none());

        // Positive control: consume() is not simply always None -- a real
        // pending entry does consume successfully.
        let (state, _) = store.begin("conv-1".to_string());
        assert!(store.consume(&state).is_some());
    }

    // ---- authorize URL ----

    #[test]
    fn authorize_url_requests_s256_and_carries_the_challenge_and_state() {
        let cfg = test_cfg("http://broker/oidc-token/token".to_string());
        let url = build_authorize_url(&cfg, "the-state", "the-challenge");
        let (_, query) = url.split_once('?').expect("must have a query string");
        let pairs: HashMap<String, String> = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();

        assert_eq!(
            pairs.get("code_challenge_method"),
            Some(&"S256".to_string())
        );
        assert_eq!(
            pairs.get("code_challenge"),
            Some(&"the-challenge".to_string())
        );
        assert_eq!(pairs.get("state"), Some(&"the-state".to_string()));
        assert_eq!(pairs.get("client_id"), Some(&cfg.oidc_client_id));
        assert_eq!(pairs.get("redirect_uri"), Some(&cfg.oidc_redirect_uri));
        assert_eq!(pairs.get("response_type"), Some(&"code".to_string()));
        // Default config requests `openid` alone -- no group claim unless a
        // deployer opts in via KUBECLAW_OIDC_SCOPES (see the two tests
        // below).
        assert_eq!(pairs.get("scope"), Some(&"openid".to_string()));
        // The claim under test, stated positively: never "plain".
        assert_ne!(
            pairs.get("code_challenge_method"),
            Some(&"plain".to_string())
        );
    }

    #[test]
    fn authorize_url_carries_configured_scopes_beyond_openid_correctly_encoded() {
        let mut cfg = test_cfg("http://broker/oidc-token/token".to_string());
        cfg.oidc_scopes =
            validate_oidc_scopes("openid groups email profile").expect("valid scope list");
        let url = build_authorize_url(&cfg, "the-state", "the-challenge");

        // Encoded correctly: the raw query string carries no literal space
        // (form_urlencoded's own escaping, `+` or `%20`), and decoding it
        // back yields the exact space-separated scope string requested.
        let (_, query) = url.split_once('?').expect("must have a query string");
        assert!(
            !query.contains(' '),
            "the scope value must be encoded, not a literal space in the URL: {query}"
        );
        let pairs: HashMap<String, String> = form_urlencoded::parse(query.as_bytes())
            .into_owned()
            .collect();
        assert_eq!(
            pairs.get("scope"),
            Some(&"openid groups email profile".to_string())
        );
    }

    #[test]
    fn oidc_scopes_missing_openid_is_refused() {
        assert!(
            validate_oidc_scopes("groups email").is_err(),
            "a scope list without openid must be refused, not silently accepted"
        );
        // Positive control, same function: openid alone, and openid plus
        // extras, are both accepted -- proving the refusal above is about
        // the missing token, not validate_oidc_scopes rejecting everything.
        assert!(validate_oidc_scopes("openid").is_ok());
        assert!(validate_oidc_scopes("openid groups").is_ok());
    }

    // ---- Inbound construction ----

    #[test]
    fn build_inbound_never_namespaces_and_forwards_the_signed_payload_verbatim() {
        let inbound = build_inbound("conv-1", "hello", "idem-1", b"the-id-token".to_vec());
        assert_eq!(inbound.native_identity, "");
        assert_eq!(inbound.signed_payload, b"the-id-token".to_vec());
        // Positive control: the payload is not silently dropped -- it's
        // non-empty and exactly what was passed in.
        assert!(!inbound.signed_payload.is_empty());
    }

    #[test]
    fn build_inbound_declares_every_conversation_direct() {
        let inbound = build_inbound("conv-1", "hello", "idem-1", b"the-id-token".to_vec());
        assert_eq!(inbound.conversation_kind, ConversationKind::Direct as i32);
        assert_ne!(inbound.conversation_kind, ConversationKind::Unspecified as i32);
    }

    #[test]
    fn oversized_message_is_rejected() {
        assert!(!exceeds_limit("short", 65_536));
        assert!(exceeds_limit(&"x".repeat(65_537), 65_536));
        assert!(!exceeds_limit(&"x".repeat(65_536), 65_536));
    }

    // ---- broker token exchange ----

    /// Contract-seam regression test, same shape as
    /// `reference/tool-http-get`'s: the broker reads the capability token
    /// from `x-kubeclaw-token`, never `Authorization`, and this exchange
    /// must never send a `client_secret` field -- the whole security
    /// property this task exists to enforce (spec S3). Inspects the mock
    /// server's recorded request directly, since a mock that requires a
    /// field to be *absent* can't be expressed as "does this mock match".
    #[tokio::test]
    async fn exchange_sends_the_verifier_and_capability_token_but_never_a_client_secret() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oidc-token/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id_token": "the-real-id-token",
                "access_token": "irrelevant-here",
            })))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/oidc-token/token", server.uri()));
        let http = reqwest::Client::new();
        let id_token =
            exchange_code_for_id_token(&cfg, &http, "auth-code", "the-verifier", "cap-token")
                .await
                .expect("exchange should succeed");
        // Positive control: the success path genuinely works end to end,
        // not merely "no error was raised".
        assert_eq!(id_token, "the-real-id-token");

        let requests = server.received_requests().await.expect("recording enabled");
        assert_eq!(requests.len(), 1);
        let sent = &requests[0];

        assert_eq!(
            sent.headers
                .get("x-kubeclaw-token")
                .map(|v| v.to_str().unwrap()),
            Some("cap-token"),
            "the capability token must be sent via the broker's header"
        );
        assert!(
            sent.headers.get("authorization").is_none(),
            "the capability token must never be sent via Authorization"
        );

        let body: HashMap<String, String> =
            form_urlencoded::parse(&sent.body).into_owned().collect();
        // The claim under test.
        assert!(
            !body.contains_key("client_secret"),
            "this adapter must never send a client_secret field -- the broker stamps it"
        );
        // Positive control: the body is real, not empty -- proving the
        // absence check above isn't passing because nothing was sent at all.
        assert_eq!(body.get("code_verifier"), Some(&"the-verifier".to_string()));
        assert_eq!(body.get("code"), Some(&"auth-code".to_string()));
        assert_eq!(
            body.get("grant_type"),
            Some(&"authorization_code".to_string())
        );
    }

    #[tokio::test]
    async fn exchange_fails_when_the_token_endpoint_omits_id_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oidc-token/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"access_token": "no-id-token-here"})),
            )
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/oidc-token/token", server.uri()));
        let http = reqwest::Client::new();
        let err = exchange_code_for_id_token(&cfg, &http, "code", "verifier", "cap-token")
            .await
            .expect_err("a response with no id_token must be an error");
        assert!(err.to_string().contains("id_token"));
    }

    #[tokio::test]
    async fn exchange_fails_on_a_non_success_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oidc-token/token"))
            .respond_with(ResponseTemplate::new(400).set_body_string("invalid_grant"))
            .mount(&server)
            .await;

        let cfg = test_cfg(format!("{}/oidc-token/token", server.uri()));
        let http = reqwest::Client::new();
        assert!(
            exchange_code_for_id_token(&cfg, &http, "code", "verifier", "cap-token")
                .await
                .is_err()
        );
    }

    // ---- idempotency / turn binding machinery ----

    #[tokio::test]
    async fn idempotency_cache_dedupes_same_key() {
        let cache = IdempotencyCache::default();
        assert!(matches!(cache.check_or_reserve("k1"), IdemState::New));
        assert!(matches!(
            cache.check_or_reserve("k1"),
            IdemState::Pending(_)
        ));
        cache.complete("k1", "final answer".to_string());
        match cache.check_or_reserve("k1") {
            IdemState::Done(text) => assert_eq!(text, "final answer"),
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
            cache2.complete("k2", "done later".to_string());
        });
        assert_eq!(await_pending(pending).await, "done later");
    }

    #[test]
    fn turn_binder_binds_on_first_sight_regardless_of_message_kind() {
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter(tx);
        assert!(binder.resolve("turn-9").is_some());
        assert!(binder.resolve("turn-9").is_some());
        assert!(binder.resolve("turn-unrelated").is_none());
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
        let binder = TurnBinder::default();
        let (tx, _rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter(tx.clone());
        let inbound = Inbound {
            idempotency_key: "k1".into(),
            text: "hi".into(),
            ..Default::default()
        };
        binder.track_inflight("k1", inbound.clone(), tx.clone());
        // The first session: the Start binds the waiter to a turn that never ends.
        assert!(binder.resolve("cut-off").is_some());
        let replay = binder.replay_inflight();
        assert_eq!(replay, vec![inbound]);
        assert!(
            binder.resolve("replayed").unwrap().same_channel(&tx),
            "the replay's reply reaches the original request"
        );
        binder.untrack_inflight("k1");
        assert!(binder.replay_inflight().is_empty());
    }

    #[tokio::test]
    async fn a_duplicate_delivery_end_never_completes_the_waiter_and_leaves_the_original_binding() {
        let binder = TurnBinder::default();
        let (tx, mut rx) = mpsc::channel::<TurnEvent>(4);
        binder.register_waiter(tx.clone());
        binder.track_inflight("k1", Inbound::default(), tx);
        // The original turn T1 is running; the link blips and the message is replayed.
        let start = |t: &str| CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundStart(
                kubeclaw_proto::channel::OutboundStart {
                    turn_id: t.into(),
                    ..Default::default()
                },
            )),
        };
        dispatch(start("t1"), &binder).await;
        assert_eq!(binder.replay_inflight().len(), 1);
        // The coordinator answers the resend with the duplicate pair.
        dispatch(start("t2"), &binder).await;
        let end = |t: &str, text: &str, code: Option<&str>| CoordinatorMsg {
            payload: Some(coordinator_msg::Payload::OutboundEnd(
                kubeclaw_proto::channel::OutboundEnd {
                    turn_id: t.into(),
                    text: text.into(),
                    error: code.map(|c| kubeclaw_proto::channel::Error {
                        code: c.into(),
                        message: "m".into(),
                    }),
                    ..Default::default()
                },
            )),
        };
        dispatch(end("t2", "", Some("duplicate_delivery")), &binder).await;
        assert!(
            rx.try_recv().is_err(),
            "the duplicate End is not delivered as the reply"
        );
        assert!(
            !binder.bound.lock().unwrap().contains_key("t2"),
            "T2's binding is released"
        );
        dispatch(end("t1", "real reply", None), &binder).await;
        match rx.recv().await {
            Some(TurnEvent::Done { text, error, .. }) => {
                assert_eq!(text, "real reply");
                assert!(error.is_none());
            }
            _ => panic!("expected Done"),
        }
    }

    #[test]
    fn done_with_no_preceding_chunk_renders_final_message_only() {
        let rendered = render_done("final answer");
        assert_eq!(rendered["done"], true);
        assert_eq!(rendered["text"], "final answer");
        assert!(rendered.get("delta").is_none());
    }

    #[test]
    fn build_cancel_sets_control_cancel_a_fresh_key_and_the_bearer_token() {
        let a = build_cancel("conv", b"tok".to_vec());
        let b = build_cancel("conv", b"tok".to_vec());
        assert_eq!(a.control, kubeclaw_proto::channel::Control::Cancel as i32);
        assert!(a.text.is_empty() && a.attachments.is_empty());
        assert_eq!(a.signed_payload, b"tok".to_vec());
        assert_ne!(
            a.idempotency_key, b.idempotency_key,
            "a replayed key would be deduplicated (guide section 10)"
        );
    }

    #[test]
    fn cancel_succeeded_only_for_the_positive_ack() {
        assert!(cancel_succeeded("cancelled", &None));
        assert!(!cancel_succeeded("", &Some("nothing_to_cancel: ...".into())));
        assert!(!cancel_succeeded("cancelled", &Some("x".into())));
    }

    #[test]
    fn forget_waiter_removes_only_that_waiter() {
        let b = TurnBinder::default();
        let (t1, _r1) = mpsc::channel::<TurnEvent>(1);
        let (t2, _r2) = mpsc::channel::<TurnEvent>(1);
        b.register_waiter(t1.clone());
        b.register_waiter(t2.clone());
        b.forget_waiter(&t1);
        let w = b.waiting.lock().unwrap();
        assert_eq!(w.len(), 1);
        assert!(w[0].same_channel(&t2));
    }

    #[test]
    fn bearer_token_extracts_exactly_the_token_after_the_prefix() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("abc.def.ghi".to_string()));
    }

    #[test]
    fn bearer_token_is_none_when_missing_or_wrong_scheme() {
        assert_eq!(bearer_token(&HeaderMap::new()), None);
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Basic dXNlcjpwYXNz".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }
}
