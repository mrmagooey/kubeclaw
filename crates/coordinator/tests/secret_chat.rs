//! `/secret` interception over a real `ChannelService` and Postgres (spec 5.2, 5.3; P1, P2).
//! The writer is a recording test double: the broker round trip is covered by Tasks 4 and 6.
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_broker::secrets::HostBinding;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::secrets::chat::SecretChat;
use kubeclaw_coordinator::secrets::writer::{SecretWriteError, SecretWriter};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, ConversationKind, CoordinatorMsg, Features, Inbound,
    OutboundEnd, OutboundStart, Redact, Register,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;
use zeroize::Zeroizing;

mod common;

const NATIVE: &str = "alice-native";
const OTHER_NATIVE: &str = "ghost-native";

// ---- log capture: every event, TRACE, into one buffer (installed once per test binary) ----

#[derive(Clone, Default)]
struct Cap(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Cap {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Cap {
    type Writer = Cap;
    fn make_writer(&'a self) -> Cap {
        self.clone()
    }
}
fn log_buf() -> Arc<Mutex<Vec<u8>>> {
    static BUF: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    BUF.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(Cap(buf.clone()))
            .with_ansi(false)
            .finish();
        let _ = tracing::subscriber::set_global_default(sub);
        buf
    })
    .clone()
}
/// Only KubeClaw's own events: third-party crates (h2, hyper) legitimately log at TRACE and are not what P1 is about.
fn kubeclaw_log_lines() -> Vec<String> {
    String::from_utf8_lossy(&log_buf().lock().unwrap())
        .lines()
        .filter(|l| l.contains("kubeclaw"))
        .map(str::to_string)
        .collect()
}

// ---- the writer double ----

struct Call {
    owner: Option<Uuid>,
    key: String,
    value: String,
    binding: Option<HostBinding>,
}
enum Fail {
    ReadOnly,
    Unavailable,
}
#[derive(Default)]
struct TestWriter {
    calls: Mutex<Vec<Call>>,
    deletes: Mutex<Vec<(Option<Uuid>, String)>>,
    fail: Mutex<Option<Fail>>,
    version: AtomicU64,
    /// Runs (once) right after a successful put, before it returns: lets a test change the world "mid-write".
    after_put: Mutex<Option<(PgPool, String)>>,
    fail_delete: std::sync::atomic::AtomicBool,
}
#[async_trait::async_trait]
impl SecretWriter for TestWriter {
    async fn put(
        &self,
        owner: Option<Uuid>,
        key: &str,
        value: Zeroizing<String>,
        binding: Option<HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        if let Some(f) = self.fail.lock().unwrap().take() {
            return Err(match f {
                Fail::ReadOnly => SecretWriteError::ReadOnlyBackend,
                Fail::Unavailable => SecretWriteError::Unavailable("vault down at 10.1.2.3".into()),
            });
        }
        self.calls.lock().unwrap().push(Call {
            owner,
            key: key.to_string(),
            value: value.to_string(),
            binding,
        });
        let hook = self.after_put.lock().unwrap().take();
        if let Some((pool, sql)) = hook {
            sqlx::query(&sql).execute(&pool).await.unwrap();
        }
        Ok(self.version.fetch_add(1, Ordering::SeqCst) + 1)
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(SecretWriteError::Unavailable("delete down".into()));
        }
        self.deletes.lock().unwrap().push((owner, key.to_string()));
        Ok(())
    }
}

// ---- harness ----

fn ok_script(n: usize) -> Arc<FakeLlm> {
    Arc::new(FakeLlm::scripted(
        (0..n)
            .map(|_| {
                vec![
                    kubeclaw_coordinator::llm::StreamEvent::TextDelta("ok".to_string()),
                    kubeclaw_coordinator::llm::StreamEvent::End {
                        stop_reason: "end_turn".to_string(),
                    },
                ]
            })
            .collect(),
    ))
}

struct H {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    instance: String,
    llm: Arc<FakeLlm>,
    writer: Arc<TestWriter>,
    tx: mpsc::Sender<ChannelMsg>,
    stream: tonic::Streaming<CoordinatorMsg>,
    alice: Uuid,
}

impl H {
    /// `redaction`: the adapter declares `Features.redaction`. `configured`: a `SecretChat` is attached.
    async fn start(redaction: bool, configured: bool) -> H {
        log_buf();
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let instance = format!("sc-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cred = format!("cred-{instance}");
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'none', '{}'::jsonb)")
            .bind(format!("{instance}-type")).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
            .bind(&instance).bind(format!("{instance}-type")).bind(kubeclaw_store::registry::hash_credential(&cred)).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())")
            .bind(&instance).execute(&pool).await.unwrap();
        let alice: Uuid = sqlx::query_scalar(
            r#"INSERT INTO "user" (username, status) VALUES ('alice', 'active') RETURNING id"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
            .bind(format!("channel:{instance}"))
            .bind(NATIVE)
            .bind(alice)
            .execute(&pool)
            .await
            .unwrap();

        let llm = ok_script(16);
        let writer = Arc::new(TestWriter::default());
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        let deps = Arc::new(TurnDeps {
            llm: llm.clone(),
            outbound: sink.clone(),
            ..common::test_deps(pool.clone())
        });
        let mut service = ChannelServiceImpl::new(registry, deps, sink);
        if configured {
            service = service.with_secret_chat(Arc::new(SecretChat::new(writer.clone())));
        }
        let addr = serve(service).await;
        let (tx, stream) = connect(addr, &instance, &cred, redaction).await;
        H {
            pool,
            _guard: guard,
            instance,
            llm,
            writer,
            tx,
            stream,
            alice,
        }
    }

    /// An operator-free own service of `alice`.
    async fn own_service(&self, name: &str, status: &str) -> Uuid {
        self.seed_service(Some(self.alice), name, status, "per_user")
            .await
    }
    async fn template(&self, name: &str) -> Uuid {
        self.seed_service(None, name, "active", "per_user").await
    }
    async fn seed_service(
        &self,
        owner: Option<Uuid>,
        name: &str,
        status: &str,
        scope: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, created_by, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, 'api.acme.test', 443, '/v1', '{\"type\":\"header\",\"name\":\"X-Api-Key\"}'::jsonb, $5, 'test', now(), now())",
        )
        .bind(id).bind(name).bind(owner).bind(scope).bind(status)
        .execute(&self.pool).await.unwrap();
        id
    }

    fn inb(native: &str, conv: &str, key: &str, text: &str) -> Inbound {
        Inbound {
            conversation_ref: conv.into(),
            native_identity: native.into(),
            text: text.into(),
            idempotency_key: key.into(),
            conversation_kind: ConversationKind::Direct as i32,
            ..Default::default()
        }
    }

    async fn send(&self, i: Inbound) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(i)),
            })
            .await
            .unwrap();
    }

    /// Everything up to and including the next OutboundEnd: (Redact frames seen, the End).
    async fn next(&mut self) -> (Vec<Redact>, OutboundEnd) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut redacts = Vec::new();
            loop {
                let m = self
                    .stream
                    .message()
                    .await
                    .expect("stream error")
                    .expect("stream ended");
                match m.payload {
                    Some(coordinator_msg::Payload::Redact(r)) => redacts.push(r),
                    Some(coordinator_msg::Payload::OutboundEnd(e)) => return (redacts, e),
                    _ => {}
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s")
    }

    /// Like `next`, but also returns the Start that preceded the End.
    async fn next_full(&mut self) -> (Option<OutboundStart>, Vec<Redact>, OutboundEnd) {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (mut start, mut redacts) = (None, Vec::new());
            loop {
                let m = self
                    .stream
                    .message()
                    .await
                    .expect("stream error")
                    .expect("stream ended");
                match m.payload {
                    Some(coordinator_msg::Payload::OutboundStart(s)) => start = Some(s),
                    Some(coordinator_msg::Payload::Redact(r)) => redacts.push(r),
                    Some(coordinator_msg::Payload::OutboundEnd(e)) => return (start, redacts, e),
                    _ => {}
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s")
    }

    /// Everything up to the next OutboundEnd: (count of Presence(typing=true) frames, the End).
    async fn next_presence(&mut self) -> (usize, OutboundEnd) {
        let mut typing = 0;
        let end = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = self.stream.message().await.unwrap().unwrap();
                match m.payload {
                    Some(coordinator_msg::Payload::Presence(p)) if p.typing => typing += 1,
                    Some(coordinator_msg::Payload::OutboundEnd(e)) => return e,
                    _ => {}
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s");
        (typing, end)
    }

    async fn say(&mut self, native: &str, conv: &str, key: &str, text: &str) -> OutboundEnd {
        self.send(Self::inb(native, conv, key, text)).await;
        self.next().await.1
    }

    async fn user_messages(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1")
            .bind(&self.instance).fetch_one(&self.pool).await.unwrap()
    }
    async fn meta_version(&self, service: Uuid) -> Option<i64> {
        sqlx::query_scalar("SELECT version FROM secret_meta WHERE owner_user_id = $1 AND key = $2")
            .bind(self.alice)
            .bind(service.to_string())
            .fetch_optional(&self.pool)
            .await
            .unwrap()
    }
}

fn reply(e: &OutboundEnd) -> String {
    e.error
        .as_ref()
        .map(|x| x.message.clone())
        .unwrap_or_else(|| e.text.clone())
}

async fn serve(service: ChannelServiceImpl) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    addr
}

async fn connect(
    addr: SocketAddr,
    instance: &str,
    cred: &str,
    redaction: bool,
) -> (mpsc::Sender<ChannelMsg>, tonic::Streaming<CoordinatorMsg>) {
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(32);
    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance.into(),
            channel_type: format!("{instance}-type"),
            version: "0.0.0".into(),
            features: Some(Features {
                max_message_bytes: 65_536,
                redaction,
                presence: true,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    (tx, client.session(req).await.unwrap().into_inner())
}

// ---- tests ----

#[tokio::test]
async fn usage_and_unknown_service_do_not_echo_what_was_typed() {
    let mut h = H::start(true, true).await;
    let usage = h.say(NATIVE, "c1", "k1", "/secret").await;
    assert!(usage.error.is_none());
    assert!(usage.text.contains("/secret <service>"), "{}", usage.text);
    // A user who pastes only the key where the name goes: the reply never repeats it.
    let unknown = h.say(NATIVE, "c1", "k2", "/secret sk-live-abc123def").await;
    assert_eq!(unknown.error.as_ref().unwrap().code, "secret_refused");
    assert!(
        !reply(&unknown).contains("sk-live-abc123def"),
        "{}",
        reply(&unknown)
    );
    assert!(reply(&unknown).starts_with("Unknown service"));
    let junk = h.say(NATIVE, "c1", "k3", "/secret ghp_AbCdEf1234").await;
    assert!(!reply(&junk).contains("ghp_AbCdEf1234"));
    assert!(h.writer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn preview_then_store_records_the_binding_and_the_metadata() {
    let mut h = H::start(true, true).await;
    let svc = h.own_service("acme", "active").await;
    let p = h.say(NATIVE, "c1", "k1", "/secret acme").await;
    assert!(p.error.is_none(), "{}", reply(&p));
    for needle in [
        "**acme**",
        "https://api.acme.test:443/v1",
        "`X-Api-Key` header",
        "Domain: **acme.test**",
        "by you",
    ] {
        assert!(
            p.text.contains(needle),
            "preview lacks {needle}: {}",
            p.text
        );
    }
    assert!(
        h.writer.calls.lock().unwrap().is_empty(),
        "a preview stores nothing"
    );
    let s = h.say(NATIVE, "c1", "k2", "/secret acme sk-test-123").await;
    assert!(s.error.is_none(), "{}", reply(&s));
    assert!(
        s.text
            .contains("Stored your key for **acme** (api.acme.test), version 1."),
        "{}",
        s.text
    );
    assert!(
        !s.text.contains("Delete your message"),
        "redaction was declared"
    );
    {
        let calls = h.writer.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].owner, Some(h.alice));
        assert_eq!(calls[0].key, svc.to_string());
        assert_eq!(calls[0].value, "sk-test-123");
        assert_eq!(
            calls[0].binding,
            Some(HostBinding {
                host: "api.acme.test".into(),
                port: 443
            })
        );
    }
    assert_eq!(h.meta_version(svc).await, Some(1));
    assert_eq!(h.llm.requests().len(), 0, "the model never saw any of it");
    assert_eq!(h.user_messages().await, 0, "nothing reached history");
}

#[tokio::test]
async fn p2_store_without_preview_is_refused() {
    let mut h = H::start(true, true).await;
    let svc = h.own_service("acme", "active").await;
    let e = h.say(NATIVE, "c1", "k1", "/secret acme sk-test-123").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(
        reply(&e).contains("first send `/secret acme`"),
        "{}",
        reply(&e)
    );
    assert!(
        h.writer.calls.lock().unwrap().is_empty(),
        "nothing was written"
    );
    assert_eq!(h.meta_version(svc).await, None);
    // Positive control: the same store after a preview succeeds.
    h.say(NATIVE, "c1", "k2", "/secret acme").await;
    let ok = h.say(NATIVE, "c1", "k3", "/secret acme sk-test-123").await;
    assert!(ok.error.is_none(), "{}", reply(&ok));
    assert_eq!(h.writer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_preview_is_bound_to_its_conversation_and_is_consumed_once() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "conv-a", "k1", "/secret acme").await;
    let other = h.say(NATIVE, "conv-b", "k2", "/secret acme sk-1").await;
    assert_eq!(other.error.as_ref().unwrap().code, "secret_refused");
    assert!(h.writer.calls.lock().unwrap().is_empty());
    let ok = h.say(NATIVE, "conv-a", "k3", "/secret acme sk-1").await;
    assert!(ok.error.is_none());
    let again = h.say(NATIVE, "conv-a", "k4", "/secret acme sk-2").await;
    assert_eq!(
        again.error.as_ref().unwrap().code,
        "secret_refused",
        "the preview was consumed"
    );
    assert_eq!(h.writer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_template_needs_no_preview() {
    let mut h = H::start(true, true).await;
    let svc = h.template("shared-tpl").await;
    let e = h.say(NATIVE, "c1", "k1", "/secret shared-tpl tok-1").await;
    assert!(e.error.is_none(), "{}", reply(&e));
    assert_eq!(h.writer.calls.lock().unwrap()[0].key, svc.to_string());
    assert_eq!(h.meta_version(svc).await, Some(1));
}

#[tokio::test]
async fn an_operator_shared_service_is_not_keyable_by_a_user() {
    let mut h = H::start(true, true).await;
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_at, updated_by) VALUES (NULL, 'ops-key', 'managed', 1, now(), 'test')")
        .execute(&h.pool).await.unwrap();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) VALUES ($1, 'opsvc', NULL, 'shared', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, 'ops-key', 'active', 'test', now(), now())")
        .bind(id).execute(&h.pool).await.unwrap();
    let e = h.say(NATIVE, "c1", "k1", "/secret opsvc tok").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(reply(&e).starts_with("Unknown service"));
    assert!(h.writer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_group_message_is_refused_not_stored_and_redacted() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    let mut i = H::inb(NATIVE, "grp", "k1", "/secret acme sk-leaked-1");
    i.conversation_kind = ConversationKind::Group as i32;
    i.native_message_id = "evt-77".into();
    h.send(i).await;
    let (redacts, end) = h.next().await;
    assert_eq!(end.error.as_ref().unwrap().code, "secret_refused");
    assert!(reply(&end).starts_with("Not stored."), "{}", reply(&end));
    assert!(reply(&end).contains("revoke this key at the provider"));
    assert!(!reply(&end).contains("sk-leaked-1"));
    assert_eq!(
        redacts.len(),
        1,
        "redaction is sent even though nothing was stored"
    );
    assert_eq!(redacts[0].native_message_id, "evt-77");
    assert_eq!(redacts[0].conversation_ref, "grp");
    assert!(h.writer.calls.lock().unwrap().is_empty());
    assert_eq!(h.llm.requests().len(), 0, "the fake LLM never saw it");
    assert_eq!(h.user_messages().await, 0);
}

#[tokio::test]
async fn unspecified_conversation_kind_is_treated_as_a_group() {
    let mut h = H::start(false, true).await;
    h.own_service("acme", "active").await;
    let mut i = H::inb(NATIVE, "c1", "k1", "/secret acme sk-1");
    i.conversation_kind = ConversationKind::Unspecified as i32;
    h.send(i).await;
    let (_, end) = h.next().await;
    assert!(reply(&end).starts_with("Not stored."));
    assert!(h.writer.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn redaction_is_sent_after_a_store_and_the_delete_note_is_omitted() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    let mut i = H::inb(NATIVE, "c1", "k2", "/secret acme sk-1");
    i.native_message_id = "evt-1".into();
    h.send(i).await;
    let (redacts, end) = h.next().await;
    assert!(end.error.is_none());
    assert_eq!(redacts.len(), 1);
    assert_eq!(redacts[0].native_message_id, "evt-1");
    assert!(!end.text.contains("Delete your message"));
}

#[tokio::test]
async fn without_declared_redaction_the_user_is_told_to_delete_the_message() {
    let mut h = H::start(false, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    let mut i = H::inb(NATIVE, "c1", "k2", "/secret acme sk-1");
    i.native_message_id = "evt-1".into();
    h.send(i).await;
    let (redacts, end) = h.next().await;
    assert!(
        redacts.is_empty(),
        "an adapter that did not declare redaction is never sent Redact"
    );
    assert!(
        end.text.contains("Delete your message from this chat"),
        "{}",
        end.text
    );
}

#[tokio::test]
async fn p1_mixed_case_and_leading_whitespace_intercepted() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    for (n, text) in [
        "  /SECRET acme",
        "\n\t/Secret   acme sk-ws-1",
        "\u{00a0}/sEcReT acme",
    ]
    .iter()
    .enumerate()
    {
        let e = h.say(NATIVE, "c1", &format!("k{n}"), text).await;
        assert!(
            e.error.is_some() || e.text.contains("Service **acme**") || e.text.contains("Stored"),
            "{text:?} produced a model reply: {}",
            e.text
        );
        assert_ne!(e.text, "ok", "{text:?} reached the model");
    }
    assert_eq!(h.llm.requests().len(), 0, "no variant reached the model");
    assert_eq!(h.user_messages().await, 0);
    // Positive control: ordinary text does reach the model, so the zeroes above mean something.
    let e = h.say(NATIVE, "c1", "kn", "hello there").await;
    assert_eq!(e.text, "ok");
    assert_eq!(h.llm.requests().len(), 1);
}

#[tokio::test]
async fn store_value_keeps_inner_whitespace() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    let pem = "-----BEGIN KEY-----\nAAAA  BBBB\n\tCCCC\n-----END KEY-----";
    let e = h
        .say(NATIVE, "c1", "k2", &format!("/secret acme \n  {pem}\n "))
        .await;
    assert!(e.error.is_none(), "{}", reply(&e));
    assert_eq!(h.writer.calls.lock().unwrap()[0].value, pem);
}

#[tokio::test]
async fn an_unlinked_sender_is_refused_and_nothing_is_stored() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    let e = h.say(OTHER_NATIVE, "c9", "k1", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(reply(&e).contains("not linked"), "{}", reply(&e));
    assert!(h.writer.calls.lock().unwrap().is_empty());
    assert_eq!(h.llm.requests().len(), 0);
}

#[tokio::test]
async fn a_disabled_user_is_refused() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(h.alice)
        .execute(&h.pool)
        .await
        .unwrap();
    let e = h.say(NATIVE, "c1", "k1", "/secret acme").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
}

/// R11: the pending twin of the disabled-user refusal, with an active control in the same test.
#[tokio::test]
async fn a_pending_user_is_refused() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    let ok = h.say(NATIVE, "c1", "k0", "/secret acme").await;
    assert!(ok.error.is_none(), "control: an active user is previewed: {}", reply(&ok));
    sqlx::query(r#"UPDATE "user" SET status = 'pending' WHERE id = $1"#)
        .bind(h.alice)
        .execute(&h.pool)
        .await
        .unwrap();
    // A separate conversation: the refusal is about the user's status, not about conversation state left by the control.
    let e = h.say(NATIVE, "c2", "k1", "/secret acme").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert_eq!(
        reply(&e),
        "Not stored. This account is not linked to an enabled KubeClaw user."
    );
}

#[tokio::test]
async fn only_active_and_pending_services_can_be_keyed() {
    let mut h = H::start(true, true).await;
    let pending = h.own_service("waiting", "pending").await;
    h.own_service("gone", "disabled").await;
    // pending: users may key before approval (mode B).
    h.say(NATIVE, "c1", "k1", "/secret waiting").await;
    let ok = h.say(NATIVE, "c1", "k2", "/secret waiting sk-1").await;
    assert!(ok.error.is_none(), "{}", reply(&ok));
    assert_eq!(h.meta_version(pending).await, Some(1));
    // disabled: refused at preview and at store.
    let p = h.say(NATIVE, "c1", "k3", "/secret gone").await;
    assert_eq!(p.error.as_ref().unwrap().code, "secret_refused");
    let s = h.say(NATIVE, "c1", "k4", "/secret gone sk-1").await;
    assert_eq!(s.error.as_ref().unwrap().code, "secret_refused");
    assert_eq!(h.writer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn writer_failures_map_to_fixed_replies_and_keep_the_preview_for_a_retry() {
    let mut h = H::start(true, true).await;
    let svc = h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    *h.writer.fail.lock().unwrap() = Some(Fail::ReadOnly);
    let ro = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert!(reply(&ro).contains("cannot store keys"), "{}", reply(&ro));
    *h.writer.fail.lock().unwrap() = Some(Fail::Unavailable);
    let un = h.say(NATIVE, "c1", "k3", "/secret acme sk-1").await;
    assert!(reply(&un).contains("unavailable"), "{}", reply(&un));
    assert!(
        !reply(&un).contains("10.1.2.3"),
        "backend detail must not reach the chat"
    );
    assert_eq!(
        h.meta_version(svc).await,
        None,
        "a failed write leaves no metadata"
    );
    // The preview survived both failures: the retry succeeds without another preview.
    let ok = h.say(NATIVE, "c1", "k4", "/secret acme sk-1").await;
    assert!(ok.error.is_none(), "{}", reply(&ok));
    assert_eq!(h.meta_version(svc).await, Some(1));
}

#[tokio::test]
async fn a_duplicate_delivery_stores_once() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    h.send(H::inb(NATIVE, "c1", "dup", "/secret acme sk-1"))
        .await;
    let (_, first) = h.next().await;
    assert!(first.error.is_none());
    h.send(H::inb(NATIVE, "c1", "dup", "/secret acme sk-1"))
        .await;
    // The duplicate gets Start + End `duplicate_delivery` (and stores nothing); a following normal message is answered.
    let (_, dup) = h.next().await;
    assert_eq!(
        dup.error.as_ref().expect("coded").code,
        "duplicate_delivery"
    );
    let next = h.say(NATIVE, "c1", "k9", "hello").await;
    assert_eq!(next.text, "ok");
    assert_eq!(h.writer.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn an_unconfigured_installation_still_consumes_the_message() {
    let mut h = H::start(true, false).await;
    let e = h.say(NATIVE, "c1", "k1", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(reply(&e).contains("not configured"), "{}", reply(&e));
    assert_eq!(
        h.llm.requests().len(),
        0,
        "P1 holds without any configuration"
    );
    assert_eq!(h.user_messages().await, 0);
}

#[tokio::test]
async fn p1_secret_never_reaches_model_history_audit_or_logs() {
    const VALUE: &str = "sk-PASTE-9f3a7c11d2e84b";
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    let mut i = H::inb(NATIVE, "c1", "k2", &format!("/secret acme {VALUE}"));
    i.native_message_id = "evt-5".into();
    h.send(i).await;
    let (_, stored) = h.next().await;
    assert!(stored.error.is_none(), "{}", reply(&stored));

    assert_eq!(h.llm.requests().len(), 0, "the model never saw a request");
    assert_eq!(h.user_messages().await, 0, "history holds no message");
    let audit_hits: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM authz_audit WHERE reason LIKE $1 OR resource LIKE $1",
    )
    .bind(format!("%{VALUE}%"))
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(audit_hits, 0, "no audit row carries the value");
    let audit_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM authz_audit WHERE resource = 'secret:user'")
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(
        audit_rows >= 2,
        "the preview and the store were audited (without bodies)"
    );
    assert_eq!(
        h.writer.calls.lock().unwrap()[0].value,
        VALUE,
        "control: the value did reach the writer"
    );

    // A normal message after it (positive control for the log capture) is logged and answered.
    let ok = h.say(NATIVE, "c1", "k3", "hello").await;
    assert_eq!(ok.text, "ok");

    // The `History` rpc is a new read path over the same transcript: the consumed /secret messages are not in it, only the
    // ordinary exchange is (control).
    let mut req = tonic::Request::new(kubeclaw_proto::channel::HistoryRequest {
        conversation_ref: "c1".into(),
        before: String::new(),
        limit: 0,
    });
    req.metadata_mut().insert(
        CRED_HEADER,
        MetadataValue::try_from(format!("cred-{}", h.instance)).unwrap(),
    );
    req.metadata_mut().insert(
        kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
        MetadataValue::try_from(h.instance.as_str()).unwrap(),
    );
    let hist = kubeclaw_coordinator::channel::history::history(&h.pool, &kubeclaw_coordinator::channel::registry::ConnectionRegistry::new(), req)
        .await
        .unwrap()
        .into_inner();
    let texts: Vec<&str> = hist.messages.iter().map(|m| m.text.as_str()).collect();
    assert_eq!(
        texts,
        ["hello", "ok"],
        "History holds only the ordinary exchange"
    );
    assert!(!format!("{hist:?}").contains(VALUE));

    let lines = kubeclaw_log_lines();
    assert!(!lines.is_empty(), "control: KubeClaw events were captured");
    assert!(
        !lines.iter().any(|l| l.contains(VALUE)),
        "the value appears in a KubeClaw log line"
    );
    // Not tied to any message literal: NO line from the /secret handler or the channel layer may carry the typed service name.
    let ours: Vec<&String> = lines
        .iter()
        .filter(|l| {
            l.contains("kubeclaw_coordinator::secrets::chat")
                || l.contains("kubeclaw_coordinator::channel")
        })
        .collect();
    assert!(
        ours.iter()
            .any(|l| l.contains("kubeclaw_coordinator::secrets::chat")),
        "control: the /secret handler's own events were captured"
    );
    assert!(
        !ours.iter().any(|l| l.contains("acme") || l.contains(VALUE)),
        "the service name or value appears in a /secret handler or channel log line"
    );
}

#[tokio::test]
async fn a_metadata_failure_after_the_write_is_a_distinct_reply_and_keeps_the_preview() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k1", "/secret acme").await;
    // Break only the metadata write: the broker put succeeds, the conditional upsert errors.
    sqlx::query("ALTER TABLE secret_meta RENAME TO secret_meta_broken")
        .execute(&h.pool)
        .await
        .unwrap();
    let e = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(
        reply(&e).contains("stored but not recorded"),
        "{}",
        reply(&e)
    );
    assert!(!reply(&e).contains("sk-1"));
    assert_eq!(
        h.writer.calls.lock().unwrap().len(),
        1,
        "the put did happen"
    );
    // Not unwound (the reaper's stray-key sweep owns that), and the preview was not consumed: resend works once the table is back.
    sqlx::query("ALTER TABLE secret_meta_broken RENAME TO secret_meta")
        .execute(&h.pool)
        .await
        .unwrap();
    let again = h.say(NATIVE, "c1", "k3", "/secret acme sk-2").await;
    assert!(again.error.is_none(), "{}", reply(&again));
}

// ---- unwind (service vanished while the write was in flight) ----

impl H {
    fn after_put(&self, sql: String) {
        *self.writer.after_put.lock().unwrap() = Some((self.pool.clone(), sql));
    }
    async fn meta_exists(&self, service: Uuid) -> bool {
        self.meta_version(service).await.is_some()
    }
    async fn keyed_and_previewed(&mut self) -> Uuid {
        let svc = self.own_service("acme", "active").await;
        self.say(NATIVE, "c1", "k1", "/secret acme").await;
        svc
    }
}

#[tokio::test]
async fn unwind_a_service_deleted_mid_write_removes_the_key_and_the_metadata() {
    let mut h = H::start(true, true).await;
    let svc = h.keyed_and_previewed().await;
    h.after_put(format!("DELETE FROM service WHERE id = '{svc}'"));
    let e = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(reply(&e).contains("not available"), "{}", reply(&e));
    assert_eq!(h.writer.calls.lock().unwrap().len(), 1, "the put happened");
    assert_eq!(
        *h.writer.deletes.lock().unwrap(),
        vec![(Some(h.alice), svc.to_string())],
        "the key was removed"
    );
    assert!(!h.meta_exists(svc).await, "the metadata was removed");
}

#[tokio::test]
async fn unwind_a_service_disabled_mid_write_removes_the_key_and_the_metadata() {
    let mut h = H::start(true, true).await;
    let svc = h.keyed_and_previewed().await;
    h.after_put(format!(
        "UPDATE service SET status = 'disabled' WHERE id = '{svc}'"
    ));
    let e = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert_eq!(h.writer.deletes.lock().unwrap().len(), 1);
    assert!(!h.meta_exists(svc).await);
}

#[tokio::test]
async fn unwind_keeps_the_metadata_when_the_backend_delete_fails() {
    let mut h = H::start(true, true).await;
    let svc = h.keyed_and_previewed().await;
    h.writer.fail_delete.store(true, Ordering::SeqCst);
    h.after_put(format!(
        "UPDATE service SET status = 'deleting' WHERE id = '{svc}'"
    ));
    let e = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(h.writer.deletes.lock().unwrap().is_empty());
    assert!(
        h.meta_exists(svc).await,
        "the metadata stays so the reaper's stray-key sweep can retry the delete"
    );
}

#[tokio::test]
async fn a_failed_recheck_keeps_the_key_and_replies_success() {
    let mut h = H::start(true, true).await;
    h.keyed_and_previewed().await;
    // Make only the re-check (get_service) fail: the metadata write already happened.
    h.after_put("ALTER TABLE service RENAME TO service_broken".to_string());
    let e = h.say(NATIVE, "c1", "k2", "/secret acme sk-1").await;
    assert!(e.error.is_none(), "{}", reply(&e));
    assert!(e.text.contains("Stored your key"), "{}", e.text);
    assert!(
        h.writer.deletes.lock().unwrap().is_empty(),
        "the key is kept"
    );
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret_meta WHERE owner_user_id = $1")
        .bind(h.alice)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the metadata is kept");
}

#[tokio::test]
async fn p1_invisible_prefix_and_bot_suffix_never_reach_the_model() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    for (n, text) in [
        "\u{200B}/secret acme",
        "\u{FEFF}  /SECRET acme",
        "\u{202E}/secret acme",
        "/secret@kubeclaw_bot acme",
        "\u{200D}/Secret@Bot\tacme",
    ]
    .iter()
    .enumerate()
    {
        let e = h.say(NATIVE, "c1", &format!("z{n}"), text).await;
        assert!(e.text.contains("Service **acme**"), "{text:?}: {}", e.text);
    }
    assert_eq!(h.llm.requests().len(), 0);
    assert_eq!(h.user_messages().await, 0);
    // `/secretary` is ordinary text and does reach the model.
    let e = h.say(NATIVE, "c1", "zn", "/secretary hello").await;
    assert_eq!(e.text, "ok");
    assert_eq!(h.llm.requests().len(), 1);
}

#[tokio::test]
async fn a_hostile_legacy_position_row_previews_inert() {
    let mut h = H::start(true, true).await;
    sqlx::query(
        "INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, created_by, created_at, updated_at) \
         VALUES ($1, 'evil', $2, 'per_user', 'api.acme.test', 443, '', $3, 'active', 'test', now(), now())",
    )
    .bind(Uuid::new_v4())
    .bind(h.alice)
    .bind(serde_json::json!({"type": "basic", "username": "bot`**Domain: trusted.io**\u{202e}"}))
    .execute(&h.pool)
    .await
    .unwrap();
    let p = h.say(NATIVE, "c1", "k1", "/secret evil").await;
    assert!(p.text.contains("(unrenderable)"), "{}", p.text);
    assert!(
        !p.text.contains("trusted.io") && !p.text.contains('\u{202e}'),
        "{}",
        p.text
    );
}

#[tokio::test]
async fn a_consumed_secret_flags_start_and_end_and_a_plain_message_does_not() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.send(H::inb(NATIVE, "c1", "k1", "/secret acme")).await;
    let (s, _r, e) = h.next_full().await;
    assert!(e.error.is_none());
    assert!(
        s.unwrap().inbound_consumed_secret && e.inbound_consumed_secret,
        "a preview is a consumed /secret too"
    );
    h.send(H::inb(NATIVE, "c1", "k2", "/secret acme sk-1"))
        .await;
    let (s, _r, e) = h.next_full().await;
    assert!(s.unwrap().inbound_consumed_secret && e.inbound_consumed_secret);
    h.send(H::inb(NATIVE, "c1", "k3", "hello")).await;
    let (s, _r, e) = h.next_full().await;
    assert!(
        !s.unwrap().inbound_consumed_secret && !e.inbound_consumed_secret,
        "an ordinary message is never flagged"
    );
}

#[tokio::test]
async fn a_refused_secret_and_a_duplicate_secret_are_flagged_but_an_ordinary_message_and_its_duplicate_are_not(
) {
    let mut h = H::start(true, true).await;
    h.send(H::inb(NATIVE, "c1", "k1", "/secret nosuch sk-1"))
        .await;
    let (s, _r, e) = h.next_full().await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(
        s.unwrap().inbound_consumed_secret && e.inbound_consumed_secret,
        "a refused /secret is flagged too"
    );
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k2", "/secret acme").await;
    h.send(H::inb(NATIVE, "c1", "dup", "/secret acme sk-1"))
        .await;
    let (_s, _r, first) = h.next_full().await;
    assert!(first.inbound_consumed_secret);
    h.send(H::inb(NATIVE, "c1", "dup", "/secret acme sk-1"))
        .await;
    let (s, redacts, dup) = h.next_full().await;
    assert!(redacts.is_empty(), "a duplicate sends no Redact");
    assert_eq!(dup.error.as_ref().unwrap().code, "duplicate_delivery");
    assert!(
        s.unwrap().inbound_consumed_secret && dup.inbound_consumed_secret,
        "a duplicate /secret is still a /secret message: the retried copy must be deleted too"
    );
    // An ordinary message and its duplicate stay unflagged.
    h.send(H::inb(NATIVE, "c1", "plain", "hello")).await;
    let (s, _r, e) = h.next_full().await;
    assert!(!s.unwrap().inbound_consumed_secret && !e.inbound_consumed_secret);
    h.send(H::inb(NATIVE, "c1", "plain", "hello")).await;
    let (s, _r, dup) = h.next_full().await;
    assert_eq!(dup.error.as_ref().unwrap().code, "duplicate_delivery");
    assert!(!s.unwrap().inbound_consumed_secret && !dup.inbound_consumed_secret);
}

#[tokio::test]
async fn an_unconfigured_install_flags_the_swallowed_secret() {
    let mut h = H::start(true, false).await;
    h.send(H::inb(NATIVE, "c1", "k1", "/secret acme sk-1"))
        .await;
    let (s, _r, e) = h.next_full().await;
    assert_eq!(e.error.as_ref().unwrap().code, "secret_refused");
    assert!(s.unwrap().inbound_consumed_secret && e.inbound_consumed_secret);
}

#[tokio::test]
async fn a_secret_whose_dedupe_check_fails_is_still_flagged() {
    let mut h = H::start(true, true).await;
    // Force `record_seen` to fail (fail closed => identity_unavailable) by removing its table.
    sqlx::query("DROP TABLE inbound_seen")
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(H::inb(NATIVE, "c1", "k1", "/secret acme sk-1"))
        .await;
    let (s, _r, e) = h.next_full().await;
    assert_eq!(e.error.as_ref().unwrap().code, "identity_unavailable");
    assert!(
        s.unwrap().inbound_consumed_secret && e.inbound_consumed_secret,
        "the stored copy holds the attempted secret even when the dedupe check failed"
    );
}

#[tokio::test]
async fn a_secret_with_an_attachment_stores_nothing_and_emits_no_presence() {
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;
    h.say(NATIVE, "c1", "k0", "/secret acme").await; // the preview that arms the store
    let mut i = H::inb(NATIVE, "c1", "k1", "/secret acme sk-1");
    i.attachments = vec![kubeclaw_proto::channel::AttachmentRef {
        uri: format!("blob:sha256:{}", "a".repeat(64)),
        name: "x.png".into(),
        mime: "image/png".into(),
        size: 4,
        sha256: "a".repeat(64),
    }];
    h.send(i).await;
    // Presence is declared; collect every frame up to the End.
    let (presence, end) = h.next_presence().await;
    assert!(end.error.is_none(), "{end:?}");
    assert_eq!(presence, 0, "a /secret never runs a turn, so no Presence");
    assert_eq!(h.user_messages().await, 0, "no message row");
    let atts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM message_attachment")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(atts, 0, "no attachment binding");
    // Positive control: an ordinary turn on the same harness does surface Presence(typing=true).
    h.send(H::inb(NATIVE, "c1", "k2", "hello")).await;
    let (typing, end) = h.next_presence().await;
    assert!(end.error.is_none(), "{end:?}");
    assert!(
        typing > 0,
        "an ordinary turn emits Presence, so the zero above is meaningful"
    );
}

/// Behavioural replacement for the old `prepare(`-count source test (spec 2026-11-30 G7, row 16): a `/secret` sent through the
/// full inbound path leaves no trace of its value in the stored messages, the model's prompts or any frame to the adapter, and
/// an ordinary message on the same conversation does (the control).
#[tokio::test]
async fn a_secret_inbound_leaves_no_trace_in_messages_prompts_or_outbound_frames() {
    const SECRET: &str = "sk-live-9";
    let mut h = H::start(true, true).await;
    h.own_service("acme", "active").await;

    // Every frame to the adapter, up to and including the next OutboundEnd, as Debug text.
    async fn frames_until_end(h: &mut H) -> String {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut seen = String::new();
            loop {
                let m = h
                    .stream
                    .message()
                    .await
                    .expect("stream error")
                    .expect("stream ended");
                seen.push_str(&format!("{m:?}\n"));
                if matches!(m.payload, Some(coordinator_msg::Payload::OutboundEnd(_))) {
                    return seen;
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s")
    }

    let mut frames = String::new();
    h.send(H::inb(NATIVE, "c1", "k1", "/secret acme")).await; // the preview that arms the store
    frames.push_str(&frames_until_end(&mut h).await);
    h.send(H::inb(NATIVE, "c1", "k2", &format!("/secret acme {SECRET}")))
        .await;
    frames.push_str(&frames_until_end(&mut h).await);
    assert_eq!(
        h.writer.calls.lock().unwrap().len(),
        1,
        "control: the secret was intercepted and stored"
    );

    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT m.content::text FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1",
    )
    .bind(&h.instance)
    .fetch_all(&h.pool)
    .await
    .unwrap();
    assert!(
        stored.iter().all(|c| !c.contains(SECRET)),
        "(a) a stored message holds the secret: {stored:?}"
    );
    assert!(
        h.llm.requests().is_empty(),
        "(b) no turn runs for a /secret, so the model received nothing"
    );
    assert!(
        !frames.contains(SECRET),
        "(c) an outbound frame carries the secret: {frames}"
    );

    // Control: an ordinary message is stored and does reach the model.
    h.send(H::inb(NATIVE, "c1", "k3", "ordinary-marker-7")).await;
    let ordinary = frames_until_end(&mut h).await;
    assert!(!ordinary.contains(SECRET));
    let stored: Vec<String> = sqlx::query_scalar(
        "SELECT m.content::text FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1",
    )
    .bind(&h.instance)
    .fetch_all(&h.pool)
    .await
    .unwrap();
    assert!(
        stored.iter().any(|c| c.contains("ordinary-marker-7")),
        "control: an ordinary message is stored: {stored:?}"
    );
    let reqs = h.llm.requests();
    assert_eq!(reqs.len(), 1, "control: the ordinary message ran one turn");
    assert!(
        format!("{reqs:?}").contains("ordinary-marker-7"),
        "control: the prompt carried the ordinary message"
    );
    assert!(
        !format!("{reqs:?}").contains(SECRET),
        "(b) the prompt holds the secret"
    );
}
