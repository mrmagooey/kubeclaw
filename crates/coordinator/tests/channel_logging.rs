//! Issue #71: turn lifecycle logging (`turn started` / `turn finished`, the debug verification line) and that no
//! secret reaches the log. Real Postgres, in-process gRPC like `channel_limits.rs`, whose helpers are duplicated on purpose.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{
    channel_server, ChannelServiceImpl, MAX_INBOUND_TEXT_BYTES, MESSAGE_TOO_LARGE_CODE,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, OidcVerifier, RegistryOutboundSink,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, CoordinatorMsg, Features, Inbound, OutboundEnd,
    OutboundStart, Register, Registered,
};
use rsa::pkcs1::{EncodeRsaPrivateKey, LineEnding};
use rsa::traits::PublicKeyParts;
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde::Serialize;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OIDC_ISSUER: &str = "https://idp.example.com";
const OIDC_AUDIENCE: &str = "kubeclaw-web";
const OIDC_JWKS_PATH: &str = "/oidc-jwks/jwks.json";

// ---------- OIDC helpers ----------

#[derive(Serialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: String,
    exp: i64,
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn claims(sub: &str, exp: i64) -> Claims {
    Claims {
        iss: OIDC_ISSUER.to_string(),
        sub: sub.to_string(),
        aud: OIDC_AUDIENCE.to_string(),
        exp,
    }
}

fn sign(private: &RsaPrivateKey, c: &Claims) -> Vec<u8> {
    let pem = private.to_pkcs1_pem(LineEnding::LF).unwrap();
    let key = EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap();
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("kid-a".to_string());
    jsonwebtoken::encode(&header, c, &key).unwrap().into_bytes()
}

async fn oidc_fixture() -> (RsaPrivateKey, MockServer, Arc<OidcVerifier>) {
    let private = RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap();
    let public: RsaPublicKey = private.to_public_key();
    let jwk = serde_json::json!({
        "kty": "RSA", "use": "sig", "alg": "RS256", "kid": "kid-a",
        "n": URL_SAFE_NO_PAD.encode(public.n().to_bytes_be()),
        "e": URL_SAFE_NO_PAD.encode(public.e().to_bytes_be()),
    });
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(OIDC_JWKS_PATH))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "keys": [jwk] })),
        )
        .mount(&server)
        .await;
    let verifier = Arc::new(OidcVerifier::new(
        OIDC_ISSUER.to_string(),
        OIDC_AUDIENCE.to_string(),
        format!("{}{}", server.uri(), OIDC_JWKS_PATH),
    ));
    (private, server, verifier)
}

// ---------- fixtures ----------

async fn insert_channel(pool: &PgPool, id: &str, verification: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verification, features) \
         VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .bind(verification)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref) \
         VALUES ($1, $2, '{}'::jsonb, $3)",
    )
    .bind(id)
    .bind(&ty)
    .bind(kubeclaw_store::registry::hash_credential("cred"))
    .execute(pool)
    .await
    .unwrap();
}

async fn link_identity(pool: &PgPool, instance: &str, native: &str) -> uuid::Uuid {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{instance}"))
        .bind(native)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
    user_id
}

fn scripted(replies: usize) -> FakeLlm {
    FakeLlm::scripted(
        (0..replies)
            .map(|i| {
                vec![
                    kubeclaw_coordinator::llm::StreamEvent::TextDelta(format!("reply-{i}")),
                    kubeclaw_coordinator::llm::StreamEvent::End {
                        stop_reason: "end_turn".to_string(),
                    },
                ]
            })
            .collect(),
    )
}

async fn spawn(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
    oidc: Option<Arc<OidcVerifier>>,
) -> SocketAddr {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        services: Default::default(),
        usage: Default::default(),
        egress_tag_grace: Default::default(),
        background: Arc::new(kubeclaw_coordinator::task::background::BackgroundJobs::new(
            kubeclaw_coordinator::config::BackgroundConfig::default(),
        )),
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm,
        jobs: Arc::new(FakeJobRunner::new(HashMap::new())),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: Duration::from_secs(60),
        identity_token_max_bytes:
            kubeclaw_coordinator::principal_claims::DEFAULT_IDENTITY_TOKEN_MAX_BYTES,
        model: "test-model".to_string(),
        context_window_tokens: 200_000,
        max_output_tokens: 4096,
        thinking_budget: None,
        large_attachment_max_bytes: 5_242_880,
        pending_attachments: Default::default(),
        default_system_prompt: None,
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry, deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(channel_server(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

type Tx = mpsc::Sender<ChannelMsg>;
type Rx = tonic::Streaming<CoordinatorMsg>;

async fn connect_with_registered(addr: SocketAddr, instance: &str) -> (Tx, Rx, Registered) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.to_string(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".to_string(),
            features: Some(Features {
                max_message_bytes: 65_536,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = tokio::time::timeout(Duration::from_secs(5), stream.message())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let Some(coordinator_msg::Payload::Registered(registered)) = first.payload else {
        panic!("the first frame must be Registered");
    };
    (tx, stream, registered)
}

async fn connect(addr: SocketAddr, instance: &str) -> (Tx, Rx) {
    let (tx, s, _) = connect_with_registered(addr, instance).await;
    (tx, s)
}

fn inbound(native: &str, conv: &str, key: &str, signed_payload: Vec<u8>) -> Inbound {
    Inbound {
        conversation_ref: conv.to_string(),
        native_identity: native.to_string(),
        text: "hi there".to_string(),
        attachments: vec![],
        reply_to: String::new(),
        idempotency_key: key.to_string(),
        ts: 0,
        signed_payload,
        signed_request: None,
        control: 0,
        conversation_kind: 0,
        attested_fingerprint: String::new(),
        native_message_id: String::new(),
        approval_id: String::new(),
        arguments_sha256: String::new(),
    }
}

async fn send(tx: &Tx, i: Inbound) {
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(i)),
    })
    .await
    .unwrap();
}

async fn recv<T>(stream: &mut Rx, pick: impl Fn(coordinator_msg::Payload) -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let m = stream.message().await.unwrap().expect("stream ended");
            if let Some(f) = m.payload.and_then(&pick) {
                return f;
            }
        }
    })
    .await
    .expect("expected message never arrived")
}

async fn recv_start(s: &mut Rx) -> OutboundStart {
    recv(s, |p| match p {
        coordinator_msg::Payload::OutboundStart(x) => Some(x),
        _ => None,
    })
    .await
}

async fn recv_end(s: &mut Rx) -> OutboundEnd {
    recv(s, |p| match p {
        coordinator_msg::Payload::OutboundEnd(x) => Some(x),
        _ => None,
    })
    .await
}

fn ran(end: &OutboundEnd) -> bool {
    end.error.is_none() && end.text.starts_with("reply-")
}

fn with_text(mut i: Inbound, text: String) -> Inbound {
    i.text = text;
    i
}

/// Sends `i` and returns its (Start, End) pair.
async fn run_pair(tx: &Tx, s: &mut Rx, i: Inbound) -> (OutboundStart, OutboundEnd) {
    send(tx, i).await;
    let start = recv_start(s).await;
    let end = recv_end(s).await;
    assert_eq!(start.turn_id, end.turn_id);
    (start, end)
}

fn code(end: &OutboundEnd) -> &str {
    end.error.as_ref().map(|e| e.code.as_str()).unwrap_or("")
}

// ---------- log capture (one global subscriber: per-call-site Interest caching makes scoped ones flaky) ----------

#[derive(Clone, Default)]
struct Cap(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Cap {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Cap {
    type Writer = Cap;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn log_buf() -> Arc<std::sync::Mutex<Vec<u8>>> {
    static BUF: std::sync::OnceLock<Arc<std::sync::Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(Cap(buf.clone()))
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .finish();
        let _ = tracing::subscriber::set_global_default(subscriber);
        buf
    })
    .clone()
}

fn all_log() -> String {
    String::from_utf8_lossy(&log_buf().lock().unwrap()).into_owned()
}

/// The log lines mentioning `needle` and ending in `msg` text `msg`.
fn lines(needle: &str, msg: &str) -> Vec<String> {
    all_log()
        .lines()
        .filter(|l| l.contains(needle) && l.contains(msg))
        .map(str::to_string)
        .collect()
}

/// A provider that never answers, signalling when it was reached.
struct Stall(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for Stall {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        self.0.notify_one();
        std::future::pending().await
    }
}

async fn end_for(s: &mut Rx, turn_id: &str) -> OutboundEnd {
    loop {
        let e = recv_end(s).await;
        if e.turn_id == turn_id {
            return e;
        }
    }
}

fn assert_finished(turn_id: &str, outcome: &str) -> String {
    assert_finished_for(turn_id, outcome, None)
}

fn assert_finished_for(turn_id: &str, outcome: &str, principal: Option<uuid::Uuid>) -> String {
    let finished = lines(turn_id, "turn finished");
    assert_eq!(
        finished.len(),
        1,
        "exactly one finish for {turn_id}: {finished:?}"
    );
    let f = finished.into_iter().next().unwrap();
    assert!(f.contains("INFO"), "{f}");
    assert!(
        f.contains(&format!("outcome=\"{outcome}\"")) || f.contains(&format!("outcome={outcome}")),
        "{f}"
    );
    assert!(
        outcome == "refused" && f.contains("refusal=") || f.contains("duration_ms="),
        "{f}"
    );
    assert!(f.contains("instance_id="), "{f}");
    assert!(f.contains(&format!("turn_id={turn_id}")), "{f}");
    if let Some(p) = principal {
        assert!(f.contains(&format!("principal_id={p}")), "{f}");
    }
    f
}

#[tokio::test]
async fn completed_failed_cancelled_and_refused_turns_each_log_one_started_and_one_finished() {
    log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;

    // completed
    insert_channel(&pool, "chan-log-ok", "none").await;
    let alice = link_identity(&pool, "chan-log-ok", "alice-native").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-log-ok").await;
    let (start, end) = run_pair(
        &tx,
        &mut s,
        inbound("alice-native", "room-ok", "k1", vec![]),
    )
    .await;
    assert!(ran(&end));
    let t = start.turn_id.clone();
    let started = lines(&t, "turn started");
    assert_eq!(started.len(), 1, "{started:?}");
    assert!(started[0].contains("INFO"));
    assert!(
        started[0].contains("instance_id=chan-log-ok"),
        "{}",
        started[0]
    );
    assert!(
        started[0].contains(&format!("principal_id={alice}")),
        "{}",
        started[0]
    );
    let f = assert_finished(&t, "completed");
    assert!(f.contains(&format!("principal_id={alice}")), "{f}");
    assert!(f.contains("instance_id=chan-log-ok"), "{f}");
    // Verification success is at debug and names scheme + principal, not the identity.
    let v = lines("chan-log-ok", "inbound verified");
    assert_eq!(v.len(), 1, "{v:?}");
    assert!(
        v[0].contains("DEBUG") && v[0].contains(&alice.to_string()),
        "{}",
        v[0]
    );

    // failed (the LLM has nothing scripted)
    insert_channel(&pool, "chan-log-fail", "none").await;
    let bob = link_identity(&pool, "chan-log-fail", "bob-native").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(0)), None).await;
    let (tx, mut s) = connect(addr, "chan-log-fail").await;
    let (start, end) = run_pair(&tx, &mut s, inbound("bob-native", "room-f", "k1", vec![])).await;
    assert!(end.error.is_some());
    assert_finished_for(&start.turn_id, "failed", Some(bob));
    assert_eq!(lines(&start.turn_id, "turn started").len(), 1);

    // refused by policy (disabled principal)
    insert_channel(&pool, "chan-log-dis", "none").await;
    let carol = link_identity(&pool, "chan-log-dis", "carol-native").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(carol)
        .execute(&pool)
        .await
        .unwrap();
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-log-dis").await;
    let (start, end) = run_pair(&tx, &mut s, inbound("carol-native", "room-d", "k1", vec![])).await;
    assert!(end.error.is_some());
    assert_finished_for(&start.turn_id, "refused", Some(carol));
    assert_eq!(lines(&start.turn_id, "turn started").len(), 1);

    // refused at admission (over-long text)
    let big = with_text(
        inbound("bob-native", "room-big", "k2", vec![]),
        "a".repeat(MAX_INBOUND_TEXT_BYTES + 1),
    );
    let addr = spawn(pool.clone(), Arc::new(scripted(0)), None).await;
    let (tx, mut s) = connect(addr, "chan-log-fail").await;
    let (start, end) = run_pair(&tx, &mut s, big).await;
    assert_eq!(code(&end), MESSAGE_TOO_LARGE_CODE);
    let f = assert_finished(&start.turn_id, "refused");
    assert!(!f.contains("room-big") && !f.contains("bob-native"), "{f}");

    // cancelled
    insert_channel(&pool, "chan-log-can", "none").await;
    let dan = link_identity(&pool, "chan-log-can", "dan-native").await;
    let reached = Arc::new(tokio::sync::Notify::new());
    let addr = spawn(pool.clone(), Arc::new(Stall(reached.clone())), None).await;
    let (tx, mut s) = connect(addr, "chan-log-can").await;
    send(&tx, inbound("dan-native", "room-c", "k1", vec![])).await;
    let start = recv_start(&mut s).await;
    tokio::time::timeout(Duration::from_secs(10), reached.notified())
        .await
        .expect("the turn never reached the LLM");
    let mut c = inbound("dan-native", "room-c", "k2", vec![]);
    c.control = 1;
    send(&tx, c).await;
    let end = end_for(&mut s, &start.turn_id).await;
    assert!(end.error.is_some());
    assert_finished_for(&start.turn_id, "cancelled", Some(dan));
    assert_eq!(lines(&start.turn_id, "turn started").len(), 1);
}

#[tokio::test]
async fn an_oidc_turn_never_logs_the_token_the_payload_bytes_the_username_or_the_native_identity() {
    log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-log-oidc", "oidc_jwt").await;
    let (private, _jwks, verifier) = oidc_fixture().await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), Some(verifier)).await;
    let (tx, mut s) = connect(addr, "chan-log-oidc").await;

    let native = "native-secret-handle-71";
    let sub = "oidc-subject-71";
    let payload = sign(&private, &claims(sub, now() + 3600));
    let token = String::from_utf8(payload.clone()).unwrap();
    let (start, end) = run_pair(
        &tx,
        &mut s,
        inbound(native, "room-secret-ref-71", "k-secret-71", payload),
    )
    .await;
    assert!(ran(&end), "{end:?}");

    let f = assert_finished(&start.turn_id, "completed");
    let principal: uuid::Uuid =
        sqlx::query_scalar("SELECT user_id FROM identity WHERE subject = $1")
            .bind(sub)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(f.contains(&principal.to_string()), "{f}");
    let username: String = sqlx::query_scalar(r#"SELECT username FROM "user" WHERE id = $1"#)
        .bind(principal)
        .fetch_one(&pool)
        .await
        .unwrap();

    let log = all_log();
    let (header, rest) = token.split_once('.').unwrap();
    let signature = token.rsplit('.').next().unwrap();
    for secret in [
        token.as_str(),
        header,
        signature,
        rest.split('.').next().unwrap(),
        native,
        "room-secret-ref-71",
        "k-secret-71",
        "hi there",
    ] {
        assert!(!log.contains(secret), "the log leaks {secret:?}");
    }
    assert!(!username.is_empty());
    assert!(
        !log.contains(&username),
        "the log leaks the username {username:?}"
    );
    assert!(!lines("chan-log-oidc", "inbound verified").is_empty());
}

/// A provider that panics.
struct Boom;

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for Boom {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        panic!("boom-71");
    }
}

#[tokio::test]
async fn a_panicking_turn_still_logs_one_finished_failed() {
    log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-log-panic", "none").await;
    let eve = link_identity(&pool, "chan-log-panic", "eve-native").await;
    let addr = spawn(pool.clone(), Arc::new(Boom), None).await;
    let (tx, mut s) = connect(addr, "chan-log-panic").await;
    send(&tx, inbound("eve-native", "room-p", "k1", vec![])).await;
    let start = recv_start(&mut s).await;
    let _ = end_for(&mut s, &start.turn_id).await;
    assert_eq!(lines(&start.turn_id, "turn started").len(), 1);
    assert_finished_for(&start.turn_id, "failed", Some(eve));
}

#[tokio::test]
async fn a_rejected_control_frame_is_not_a_turn_and_logs_no_turn_finished() {
    log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    // Cancel is not honoured on a signed_webhook-less oidc channel without proof; use an unknown control value.
    insert_channel(&pool, "chan-log-ctl", "none").await;
    link_identity(&pool, "chan-log-ctl", "fay-native").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(0)), None).await;
    let (tx, mut s) = connect(addr, "chan-log-ctl").await;
    let mut c = inbound("fay-native", "room-x", "k1", vec![]);
    c.control = 99;
    let (start, end) = run_pair(&tx, &mut s, c).await;
    assert_eq!(code(&end), "unsupported_control");
    assert!(lines(&start.turn_id, "turn finished").is_empty());
    assert!(lines(&start.turn_id, "turn started").is_empty());
}

/// #151: an unlinked (anonymous) sender on an instance with no `llm_turn` bucket is refused. The WIRE text is the unchanged
/// generic one (it never reveals identity state); the LOG names the cause as `anonymous_no_bucket`.
#[tokio::test]
async fn an_anonymous_no_bucket_refusal_keeps_the_generic_wire_text_and_logs_its_reason() {
    log_buf();
    let (pool, _g) = kubeclaw_test_support::fresh_db().await;
    insert_channel(&pool, "chan-anon-nb", "none").await;
    let addr = spawn(pool.clone(), Arc::new(scripted(1)), None).await;
    let (tx, mut s) = connect(addr, "chan-anon-nb").await;
    let (start, end) = run_pair(&tx, &mut s, inbound("stranger", "room-a", "k1", vec![])).await;
    assert_eq!(
        end.error.as_ref().expect("refused").message,
        kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE,
        "wire text unchanged"
    );
    assert!(
        !end.error
            .as_ref()
            .unwrap()
            .message
            .contains("anonymous_no_bucket"),
        "the reason never reaches the wire"
    );
    let finished = assert_finished(&start.turn_id, "refused");
    assert!(finished.contains("anonymous_no_bucket"), "{finished}");
    assert!(
        lines(&start.turn_id, "run_turn_body failed")
            .iter()
            .any(|l| l.contains("anonymous_no_bucket")),
        "the failure line names the reason too"
    );
}
