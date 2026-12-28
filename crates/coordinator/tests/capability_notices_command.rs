//! The `/notices` chat command over a real `ChannelService` and Postgres: grants, revokes, the list, the refusals and the
//! guarantees that the text never becomes a turn, a history row or a log line.
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::capability_notice as cn;
use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, ConversationKind, CoordinatorMsg, Features, Inbound,
    OutboundEnd, Register,
};
use kubeclaw_store::{notice_grant, PrincipalId};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

mod common;

const NATIVE: &str = "alice-native";

fn ok_script(n: usize) -> Arc<FakeLlm> {
    Arc::new(FakeLlm::scripted(
        (0..n)
            .map(|_| {
                vec![
                    kubeclaw_coordinator::llm::StreamEvent::TextDelta("model-reply".to_string()),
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
    tx: mpsc::Sender<ChannelMsg>,
    stream: tonic::Streaming<CoordinatorMsg>,
    alice: Uuid,
}

async fn insert_capability(pool: &PgPool, name: &str, notices: bool) {
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks, uses) VALUES ($1, $2, $3, '{}', '{}', $4)")
        .bind(name)
        .bind(format!("registry.example/{name}@sha256:{}", "0".repeat(64)))
        .bind(format!("http://{name}:8080/mcp"))
        .bind(serde_json::json!({ "notices": notices }))
        .execute(pool)
        .await
        .unwrap();
}

/// `grant_both`, and the resource also widens the trust-cap role of an unverified or attested channel (their ceilings otherwise deny it).
async fn allow(pool: &PgPool, alice: Uuid, instance: &str, resource: &str) {
    common::grant_both(pool, &PrincipalId(alice), instance, resource).await;
    for role in ["unverified-ceiling", "attested-ceiling"] {
        sqlx::query("INSERT INTO role_permission (role_id, verb, resource) SELECT id, 'invoke', $2 FROM role WHERE name = $1 ON CONFLICT DO NOTHING")
            .bind(role)
            .bind(resource)
            .execute(pool)
            .await
            .unwrap();
    }
}

impl H {
    async fn start() -> H {
        Self::start_with("none").await
    }

    /// `echo` and `other` declare `uses.notices`; `plain` does not. Alice may invoke `echo`, `plain` and the 25 `bulk*` ones, not `other`.
    async fn start_with(verification: &str) -> H {
        let _ = log_buf();
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let instance = format!("nc-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cred = format!("cred-{instance}");
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)")
            .bind(format!("{instance}-type")).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).bind(verification).execute(&pool).await.unwrap();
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
        kubeclaw_test_support::fixtures::grant_role(&pool, "user", &alice.to_string(), "tool:*")
            .await;
        insert_capability(&pool, "echo", true).await;
        insert_capability(&pool, "other", true).await;
        insert_capability(&pool, "plain", false).await;
        for name in ["echo", "plain"] {
            allow(&pool, alice, &instance, &format!("capability:{name}")).await;
        }
        for i in 0..25 {
            let name = format!("bulk{i:02}");
            insert_capability(&pool, &name, true).await;
            allow(&pool, alice, &instance, &format!("capability:{name}")).await;
        }

        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        let deps = Arc::new(TurnDeps {
            llm: ok_script(16),
            outbound: sink.clone(),
            ..common::test_deps(pool.clone())
        });
        let service = ChannelServiceImpl::new(registry, deps, sink);
        let addr = serve(service).await;
        let (tx, stream) = connect(addr, &instance, &cred).await;
        H {
            pool,
            _guard: guard,
            instance,
            tx,
            stream,
            alice,
        }
    }

    async fn say_as(
        &mut self,
        native: &str,
        kind: ConversationKind,
        conv: &str,
        key: &str,
        text: &str,
    ) -> OutboundEnd {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(Inbound {
                    conversation_ref: conv.into(),
                    native_identity: native.into(),
                    text: text.into(),
                    idempotency_key: key.into(),
                    conversation_kind: kind as i32,
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = self
                    .stream
                    .message()
                    .await
                    .expect("stream error")
                    .expect("stream ended");
                if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                    return e;
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s")
    }

    async fn dm(&mut self, conv: &str, key: &str, text: &str) -> OutboundEnd {
        self.say_as(NATIVE, ConversationKind::Direct, conv, key, text)
            .await
    }

    /// A sender with no linked identity: the anonymous principal.
    async fn stranger(&mut self, key: &str, text: &str) -> OutboundEnd {
        self.say_as("stranger-native", ConversationKind::Direct, "c9", key, text)
            .await
    }

    async fn group(&mut self, conv: &str, key: &str, text: &str) -> OutboundEnd {
        self.say_as(NATIVE, ConversationKind::Group, conv, key, text)
            .await
    }

    async fn rows(&self) -> Vec<(String, String, String)> {
        sqlx::query_as("SELECT capability, channel_instance, conversation_ref FROM notice_grant WHERE principal = $1 ORDER BY capability")
            .bind(self.alice).fetch_all(&self.pool).await.unwrap()
    }

    async fn audit(&self) -> Vec<(String, String, String, String, Option<String>)> {
        sqlx::query_as("SELECT resource, verb, verdict, reason, via FROM authz_audit WHERE principal = $1 AND resource LIKE 'notice-grant:%' ORDER BY id")
            .bind(self.alice).fetch_all(&self.pool).await.unwrap()
    }

    /// Every `authz_audit` row of alice not written by the grant store: a scope check through `authorize` would leave one.
    async fn other_audit_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource NOT LIKE 'notice-grant:%'")
            .bind(self.alice).fetch_one(&self.pool).await.unwrap()
    }

    async fn all_audit_count(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource LIKE 'notice-grant:%'")
            .bind(self.alice).fetch_one(&self.pool).await.unwrap()
    }
}

fn reply(e: &OutboundEnd) -> String {
    e.error
        .as_ref()
        .map(|x| x.message.clone())
        .unwrap_or_else(|| e.text.clone())
}
fn code(e: &OutboundEnd) -> Option<String> {
    e.error.as_ref().map(|x| x.code.clone())
}

fn refused(e: &OutboundEnd, text: &str) {
    assert_eq!(
        code(e).as_deref(),
        Some(cn::NOTICE_REFUSED_CODE),
        "{}",
        reply(e)
    );
    assert_eq!(reply(e), text);
}

fn on_text(template: &str, cap: &str, date: &str) -> String {
    template.replace("{cap}", cap).replace("{date}", date)
}

async fn expiry_of(h: &H, cap: &str) -> String {
    let at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT expires_at FROM notice_grant WHERE principal = $1 AND capability = $2",
    )
    .bind(h.alice)
    .bind(cap)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    cn::expiry_date(at)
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

// ---- log capture (one global subscriber) ----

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

// ---- tests ----

#[tokio::test]
async fn on_in_a_direct_conversation_grants_and_replies_with_the_fixed_text() {
    let mut h = H::start().await;
    let e = h.dm("c1", "k1", "/notices on Echo").await;
    assert_eq!(code(&e), None, "{}", reply(&e));
    let date = expiry_of(&h, "echo").await;
    assert_eq!(reply(&e), on_text(cn::ON_NEW, "echo", &date));
    assert_eq!(
        h.rows().await,
        vec![("echo".to_string(), h.instance.clone(), "c1".to_string())]
    );
    // 90 days from the database clock.
    let days: f64 = sqlx::query_scalar(
        "SELECT (extract(epoch FROM (expires_at - created_at)) / 86400)::float8 FROM notice_grant",
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert!((days - 90.0).abs() < 0.01, "{days}");
}

#[tokio::test]
async fn the_scope_check_writes_no_audit_row_for_a_grant_or_a_refusal() {
    let mut h = H::start().await;
    let before = h.other_audit_count().await;
    assert_eq!(code(&h.dm("c1", "k1", "/notices on echo").await), None);
    refused(
        &h.dm("c1", "k2", "/notices on other").await,
        cn::REFUSED_NAME,
    );
    assert_eq!(
        h.other_audit_count().await,
        before,
        "evaluate is non-auditing"
    );
    assert_eq!(h.audit().await.len(), 1, "only the grant row");
}

#[tokio::test]
async fn on_again_in_the_same_conversation_renews() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    let e = h.dm("c1", "k2", "/notices on echo").await;
    let date = expiry_of(&h, "echo").await;
    assert_eq!(reply(&e), on_text(cn::ON_RENEWED, "echo", &date));
    assert_eq!(h.rows().await.len(), 1);
}

#[tokio::test]
async fn on_in_another_conversation_moves_and_says_so() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    let e = h.dm("c2", "k2", "/notices on echo").await;
    let date = expiry_of(&h, "echo").await;
    assert_eq!(reply(&e), on_text(cn::ON_MOVED, "echo", &date));
    assert_eq!(
        h.rows().await,
        vec![("echo".to_string(), h.instance.clone(), "c2".to_string())]
    );
}

#[tokio::test]
async fn on_is_refused_in_a_group_the_list_is_refused_in_a_group_and_off_works_there() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    let before = h.all_audit_count().await;
    // A group is not a direct conversation: `/notices` is still consumed here (unlike /forget-me) and refused with its own text.
    refused(
        &h.group("g1", "k2", "/notices on echo").await,
        cn::REFUSED_ON_NOT_DIRECT,
    );
    refused(
        &h.group("g1", "k3", "/notices").await,
        cn::REFUSED_LIST_NOT_DIRECT,
    );
    assert_eq!(h.rows().await.len(), 1, "the refusals changed nothing");
    assert_eq!(h.all_audit_count().await, before);
    let e = h.group("g1", "k4", "/notices off echo").await;
    assert_eq!(code(&e), None, "{}", reply(&e));
    assert_eq!(reply(&e), on_text(cn::OFF_ONE, "echo", ""));
    assert!(h.rows().await.is_empty(), "off works from a group");
}

#[tokio::test]
async fn on_is_refused_for_an_unknown_name_a_capability_without_the_flag_and_a_user_out_of_scope_with_one_text(
) {
    let mut h = H::start().await;
    // unknown, declared nothing (`plain`), and out of scope (`other`: alice has no invoke grant).
    for (i, name) in ["nosuch", "plain", "other"].iter().enumerate() {
        let e = h
            .dm("c1", &format!("k{i}"), &format!("/notices on {name}"))
            .await;
        refused(&e, cn::REFUSED_NAME);
    }
    assert!(h.rows().await.is_empty());
    assert_eq!(h.audit().await.len(), 0, "a refusal writes no audit row");
    // Control: the in-scope declared capability works with the same sender.
    assert_eq!(code(&h.dm("c1", "k9", "/notices on echo").await), None);
}

#[tokio::test]
async fn on_all_is_refused() {
    let mut h = H::start().await;
    insert_capability(&h.pool, "all", true).await;
    allow(&h.pool, h.alice, &h.instance, "capability:all").await;
    refused(&h.dm("c1", "k1", "/notices on all").await, cn::REFUSED_NAME);
    refused(&h.dm("c1", "k2", "/notices on ALL").await, cn::REFUSED_NAME);
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn weak_channels_need_a_linked_identity_for_on_and_list_and_never_for_off() {
    for verification in ["none", "adapter_attested"] {
        let mut h = H::start_with(verification).await;
        // A sender with no linked identity is the anonymous principal.
        refused(
            &h.stranger("a", "/notices on echo").await,
            cn::REFUSED_UNVERIFIED,
        );
        refused(&h.stranger("b", "/notices").await, cn::REFUSED_UNVERIFIED);
        let e = h.stranger("c", "/notices off echo").await;
        assert_eq!(code(&e), None, "{}", reply(&e));
        assert_eq!(reply(&e), on_text(cn::OFF_ONE, "echo", ""));
        let e = h.stranger("d", "/notices off all").await;
        assert_eq!(reply(&e), cn::OFF_ALL);
        assert!(h.rows().await.is_empty());
        // Control: the linked user passes.
        assert_eq!(
            code(&h.dm("c1", "k1", "/notices on echo").await),
            None,
            "{verification}"
        );
    }
}

#[tokio::test]
async fn off_and_off_all_reply_the_same_with_and_without_a_row() {
    let mut h = H::start().await;
    let a = h.dm("c1", "k1", "/notices off echo").await;
    assert_eq!(reply(&a), on_text(cn::OFF_ONE, "echo", ""));
    let b = h.dm("c1", "k2", "/notices off all").await;
    assert_eq!(reply(&b), cn::OFF_ALL);
    assert_eq!(h.all_audit_count().await, 0, "no row, no audit row");
    h.dm("c1", "k3", "/notices on echo").await;
    h.dm("c1", "k4", "/notices on bulk00").await;
    let a2 = h.dm("c1", "k5", "/notices off echo").await;
    assert_eq!((reply(&a2), code(&a2)), (reply(&a), code(&a)));
    let b2 = h.dm("c1", "k6", "/notices off all").await;
    assert_eq!((reply(&b2), code(&b2)), (reply(&b), code(&b)));
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn off_works_from_a_conversation_other_than_the_destination() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    h.dm("c2", "k2", "/notices off echo").await;
    assert!(h.rows().await.is_empty());
    h.dm("c1", "k3", "/notices on echo").await;
    h.dm("c1", "k4", "/notices on bulk01").await;
    h.dm("c2", "k5", "/notices off all").await;
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn list_shows_expiry_and_here_or_elsewhere_and_hides_expired() {
    let mut h = H::start().await;
    assert_eq!(reply(&h.dm("c1", "k0", "/notices").await), cn::LIST_NONE);
    h.dm("c1", "k1", "/notices on bulk00").await;
    h.dm("c2", "k2", "/notices on bulk01").await;
    h.dm("c1", "k3", "/notices on bulk02").await;
    sqlx::query("UPDATE notice_grant SET created_at = now() - interval '2 days', expires_at = now() - interval '1 second' WHERE capability = 'bulk02'")
        .execute(&h.pool).await.unwrap();
    let d0 = expiry_of(&h, "bulk00").await;
    let d1 = expiry_of(&h, "bulk01").await;
    let e = h.dm("c1", "k4", "/notices").await;
    assert_eq!(code(&e), None);
    let want = format!(
        "{}\n{}\n{}",
        cn::LIST_HEAD,
        on_text(cn::LIST_LINE_HERE, "bulk00", &d0),
        on_text(cn::LIST_LINE_ELSEWHERE, "bulk01", &d1)
    );
    assert_eq!(reply(&e), want, "expired bulk02 is hidden");
    // The cap: 21 active rows give 20 lines and the remainder count (expired rows are not counted).
    for i in 3..22 {
        h.dm("c1", &format!("m{i}"), &format!("/notices on bulk{i:02}"))
            .await;
    }
    let e = h.dm("c1", "k5", "/notices").await;
    let r = reply(&e);
    assert_eq!(r.lines().count(), 22, "{r}");
    assert!(
        r.ends_with("...and 1 more. Send /notices off all to turn every notice off."),
        "{r}"
    );
}

#[tokio::test]
async fn a_disabled_user_is_not_intercepted_and_a_failed_grant_read_is_identity_unavailable() {
    let mut h = H::start().await;
    // A failing grant table: the command is still consumed and answers identity_unavailable, never the model.
    sqlx::query("ALTER TABLE notice_grant RENAME TO notice_grant_gone")
        .execute(&h.pool)
        .await
        .unwrap();
    for (i, text) in ["/notices on echo", "/notices", "/notices off echo"]
        .iter()
        .enumerate()
    {
        let e = h.dm("c1", &format!("f{i}"), text).await;
        assert_eq!(
            code(&e).as_deref(),
            Some("identity_unavailable"),
            "{text}: {}",
            reply(&e)
        );
    }
    sqlx::query("ALTER TABLE notice_grant_gone RENAME TO notice_grant")
        .execute(&h.pool)
        .await
        .unwrap();
    // A disabled user's message takes the ordinary path: it is not answered by the command.
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(h.alice)
        .execute(&h.pool)
        .await
        .unwrap();
    let e = h.dm("c1", "d1", "/notices on echo").await;
    assert_ne!(
        code(&e).as_deref(),
        Some(cn::NOTICE_REFUSED_CODE),
        "{}",
        reply(&e)
    );
    assert!(!reply(&e).contains("Notices from echo"), "{}", reply(&e));
    assert!(h.rows().await.is_empty());
}

/// The status read cannot be made to fail alone (principal resolution reads the same table first), so the handler is driven with
/// an attempt that carries the failure, as `intercept` builds it.
#[tokio::test]
async fn a_failed_status_read_answers_identity_unavailable_and_changes_nothing() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    let deps = common::test_deps(h.pool.clone());
    for command in [
        cn::Command::Off("echo".into()),
        cn::Command::OffAll,
        cn::Command::List,
        cn::Command::On("bulk00".into()),
    ] {
        let attempt = cn::NoticesAttempt::new(
            PrincipalId(h.alice),
            Some(NATIVE.into()),
            true,
            true,
            None,
            command.clone(),
        )
        .with_status_failed();
        assert_eq!(
            cn::handle(&deps, &h.instance, "c1", &attempt).await,
            cn::NoticesReply::Unavailable,
            "{command:?}"
        );
    }
    assert_eq!(h.rows().await.len(), 1, "nothing was revoked or granted");
}

#[tokio::test]
async fn the_command_is_never_a_turn_never_in_history_never_logged() {
    let mut h = H::start().await;
    h.dm("c1", "k0", "hello there").await;
    let turns_before: i64 = sqlx::query_scalar("SELECT count(*) FROM turn")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    h.dm("c1", "k1", "/notices on echo").await;
    h.dm("c1", "k2", "/notices on zzqmarkername").await;
    h.dm("c1", "k3", "/notices").await;
    h.dm("c1", "k4", "/notices off zzqmarkername").await;
    h.dm("c1", "k5", "/notices bogus zzqmarkertail").await;
    let turns_after: i64 = sqlx::query_scalar("SELECT count(*) FROM turn")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(turns_before, turns_after, "no turn row");
    let stored: String = sqlx::query_scalar("SELECT coalesce(string_agg(m.content::text, E'\\n'), '') FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1")
        .bind(&h.instance).fetch_one(&h.pool).await.unwrap();
    assert!(
        stored.contains("hello there"),
        "control: ordinary messages are stored"
    );
    assert!(!stored.to_lowercase().contains("notices"), "{stored}");
    let log = all_log();
    for needle in ["zzqmarker", "/notices"] {
        let hits: Vec<&str> = log.lines().filter(|l| l.contains(needle)).collect();
        assert!(
            hits.is_empty(),
            "the command text reached the log: {hits:?}"
        );
    }
}

#[tokio::test]
async fn a_duplicate_delivery_is_answered_once() {
    let mut h = H::start().await;
    let first = h.dm("c1", "k1", "/notices on echo").await;
    assert_eq!(code(&first), None);
    let second = h.dm("c1", "k1", "/notices on echo").await;
    assert_eq!(code(&second).as_deref(), Some("duplicate_delivery"));
    assert_eq!(h.audit().await.len(), 1, "the duplicate granted nothing");
}

#[tokio::test]
async fn audit_rows_are_written_in_the_transaction_with_via_self() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    h.dm("c2", "k2", "/notices on echo").await;
    h.dm("c2", "k3", "/notices off echo").await;
    h.dm("c2", "k4", "/notices off echo").await;
    let want = |reason: &str| {
        (
            "notice-grant:echo".to_string(),
            "invoke".to_string(),
            "allow".to_string(),
            reason.to_string(),
            Some("self".to_string()),
        )
    };
    assert_eq!(
        h.audit().await,
        vec![
            want("notice_granted"),
            want("notice_granted"),
            want("notice_revoked")
        ],
        "two grants, one revoke; the second off found no row"
    );
}

#[tokio::test]
async fn two_conversations_turning_on_at_once_leave_one_row() {
    let mut h = H::start().await;
    let (pool, alice, instance) = (h.pool.clone(), h.alice, h.instance.clone());
    let mut set = tokio::task::JoinSet::new();
    for i in 0..8 {
        let (pool, instance) = (pool.clone(), instance.clone());
        set.spawn(async move {
            notice_grant::grant(&pool, alice, "echo", &instance, &format!("c{i}"))
                .await
                .unwrap()
        });
    }
    while let Some(r) = set.join_next().await {
        r.unwrap();
    }
    assert_eq!(h.rows().await.len(), 1);
    // And through the command from two conversations: still one row, and each reply is a grant text.
    let a = h.dm("ca", "ka", "/notices on echo").await;
    let b = h.dm("cb", "kb", "/notices on echo").await;
    assert_eq!(code(&a), None);
    assert_eq!(code(&b), None);
    assert_eq!(h.rows().await.len(), 1);
}

#[tokio::test]
async fn a_refused_on_leaves_no_row_and_no_audit_row() {
    let mut h = H::start().await;
    refused(
        &h.group("g1", "k1", "/notices on echo").await,
        cn::REFUSED_ON_NOT_DIRECT,
    );
    refused(
        &h.dm("c1", "k2", "/notices on plain").await,
        cn::REFUSED_NAME,
    );
    refused(
        &h.dm("c1", "k3", "/notices on other").await,
        cn::REFUSED_NAME,
    );
    refused(
        &h.dm("c1", "k4", "/notices on nosuch").await,
        cn::REFUSED_NAME,
    );
    refused(&h.dm("c1", "k5", "/notices on all").await, cn::REFUSED_NAME);
    let e = h.stranger("k6", "/notices on echo").await;
    refused(&e, cn::REFUSED_UNVERIFIED);
    assert!(h.rows().await.is_empty());
    assert_eq!(h.audit().await.len(), 0);
    // A bad tail is answered with the usage text and changes nothing either.
    let e = h.dm("c1", "k7", "/notices on echo please").await;
    assert_eq!(reply(&e), cn::USAGE);
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn lookalikes_are_ordinary_messages() {
    let mut h = H::start().await;
    for (i, text) in ["/noticesfoo", "/notices-on echo", "hello /notices on echo"]
        .iter()
        .enumerate()
    {
        let e = h.dm("c1", &format!("l{i}"), text).await;
        assert_eq!(reply(&e), "model-reply", "{text}");
    }
    assert!(h.rows().await.is_empty());
}

#[tokio::test]
async fn queued_direct_rows_are_not_touched_by_the_command() {
    let mut h = H::start().await;
    h.dm("c1", "k1", "/notices on echo").await;
    sqlx::query("INSERT INTO hook_notice (principal, capability, channel_instance, conversation_ref, hook, text, dedupe_key) VALUES ($1, 'echo', $2, 'c1', 'direct', 'echo: hi', 'direct:echo:x:1')")
        .bind(h.alice).bind(&h.instance).execute(&h.pool).await.unwrap();
    h.dm("c1", "k2", "/notices off echo").await;
    h.dm("c1", "k3", "/notices on echo").await;
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM hook_notice WHERE hook = 'direct'")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(n, 1, "the worker, not the command, deletes queued rows");
}

/// `/notices on` is consumed before the model, so nothing else creates the conversation: the command itself must leave the row the
/// route and the worker need, with the kind the adapter claimed, and a refused `on` must leave none.
#[tokio::test]
async fn on_as_the_first_message_creates_the_conversation_and_a_refused_on_creates_none() {
    let mut h = H::start().await;
    let count = |h: &H, conv: &'static str| {
        let pool = h.pool.clone();
        let instance = h.instance.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
                .bind(instance)
                .bind(conv)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(
        count(&h, "fresh").await,
        0,
        "precondition: the harness created no conversation"
    );
    let e = h.dm("fresh", "k1", "/notices on echo").await;
    assert_eq!(code(&e), None, "{}", reply(&e));
    assert_eq!(
        count(&h, "fresh").await,
        1,
        "the grant's conversation exists"
    );
    let kind: Option<i32> = sqlx::query_scalar("SELECT kind::int4 FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = 'fresh'")
        .bind(&h.instance)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(kind, Some(1), "recorded as direct");
    let mut conn = h.pool.acquire().await.unwrap();
    let dest = notice_grant::active_destination(&mut conn, h.alice, "echo")
        .await
        .unwrap();
    assert_eq!(
        dest,
        Some((h.instance.clone(), "fresh".to_string())),
        "the grant is active"
    );
    assert!(
        kubeclaw_store::conversation::load_conversation(&h.pool, &h.instance, "fresh")
            .await
            .unwrap()
            .is_some(),
        "the destination check of the route finds the conversation"
    );

    // refusals create nothing: an unknown name, and a group conversation
    refused(
        &h.dm("refused-name", "k2", "/notices on zzunknown").await,
        cn::REFUSED_NAME,
    );
    refused(
        &h.group("refused-group", "k3", "/notices on echo").await,
        cn::REFUSED_ON_NOT_DIRECT,
    );
    assert_eq!(count(&h, "refused-name").await, 0);
    assert_eq!(count(&h, "refused-group").await, 0);
}
