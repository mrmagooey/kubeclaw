//! Conversation roster reports (docs/specs/2026-11-27-v2-activity.md section 10): an in-process ChannelService over a real
//! Postgres, driven by raw gRPC frames like `device_identity.rs`.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, ConversationKind, ConversationRoster, CoordinatorMsg,
    Features, Inbound, OutboundEnd, Register, Registered,
};
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

mod common;

const ALICE: &str = "alice-id";

struct H {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    instance: String,
    deps: Arc<TurnDeps>,
    tx: mpsc::Sender<ChannelMsg>,
    stream: tonic::Streaming<CoordinatorMsg>,
    registered: Registered,
    barrier: u32,
}

impl H {
    /// A `adapter_attested` / `members` instance with one session registered with `roster`.
    async fn start(roster: bool) -> H {
        Self::start_with("adapter_attested", "members", roster).await
    }

    async fn start_with(verification: &str, policy: &str, roster: bool) -> H {
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let instance = format!("ros-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cred = format!("cred-{instance}");
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)")
            .bind(format!("{instance}-type")).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).bind(verification).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref, group_policy) VALUES ($1, $2, '{}'::jsonb, $3, $4)")
            .bind(&instance).bind(format!("{instance}-type")).bind(kubeclaw_store::registry::hash_credential(&cred)).bind(policy).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())")
            .bind(&instance).execute(&pool).await.unwrap();
        let llm = Arc::new(FakeLlm::scripted(
            (0..8)
                .map(|_| {
                    vec![
                        kubeclaw_coordinator::llm::StreamEvent::TextDelta("ok".to_string()),
                        kubeclaw_coordinator::llm::StreamEvent::End {
                            stop_reason: "end_turn".to_string(),
                        },
                    ]
                })
                .collect(),
        ));
        let (deps, addr) = spawn(pool.clone(), llm).await;
        let (tx, stream, registered) = connect(addr, &instance, &cred, roster).await;
        H {
            pool,
            _guard: guard,
            instance,
            deps,
            tx,
            stream,
            registered,
            barrier: 0,
        }
    }

    fn provider(&self) -> String {
        format!("channel:{}", self.instance)
    }

    async fn link(&self, native: &str, username: &str) -> Uuid {
        let id: Uuid = sqlx::query_scalar(
            r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
        )
        .bind(username)
        .fetch_one(&self.pool)
        .await
        .unwrap();
        sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
            .bind(self.provider())
            .bind(native)
            .bind(id)
            .execute(&self.pool)
            .await
            .unwrap();
        id
    }

    async fn inbound(&mut self, conv: &str, kind: ConversationKind, key: &str) {
        let end = self.inbound_end(conv, kind, key).await;
        assert!(end.error.is_none(), "{end:?}");
    }

    async fn inbound_end(&mut self, conv: &str, kind: ConversationKind, key: &str) -> OutboundEnd {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(Inbound {
                    conversation_ref: conv.into(),
                    native_identity: ALICE.into(),
                    text: "hi".into(),
                    idempotency_key: key.into(),
                    conversation_kind: kind as i32,
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        self.end().await
    }

    /// Creates the group conversation the way production does: its first Inbound.
    async fn group(&mut self, conv: &str) {
        self.inbound(conv, ConversationKind::Group, &format!("k-{conv}"))
            .await;
    }

    async fn report(&self, conv: &str, ids: &[&str]) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::ConversationRoster(
                    ConversationRoster {
                        conversation_ref: conv.into(),
                        native_identities: ids.iter().map(|s| s.to_string()).collect(),
                    },
                )),
            })
            .await
            .unwrap();
    }

    /// Reports, then waits until the report has been applied: the read loop applies a roster frame inline, so an Inbound sent
    /// after it is answered only once the report is done. The outcome counter is process-wide (other tests move it too), so it
    /// is asserted as "moved by at least one".
    async fn report_counted(&mut self, conv: &str, ids: &[&str], outcome: &str) {
        let before = outcome_count(outcome);
        self.report(conv, ids).await;
        self.barrier += 1;
        let key = format!("barrier-{}", self.barrier);
        // Its own outcome (an error under a `dm_only` policy) does not matter: only that the report before it is done.
        self.inbound_end("barrier", ConversationKind::Group, &key).await;
        assert!(
            outcome_count(outcome) > before,
            "outcome {outcome} was not counted"
        );
    }

    async fn end(&mut self) -> OutboundEnd {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = self
                    .stream
                    .message()
                    .await
                    .expect("stream must not error")
                    .expect("stream must not end");
                if let Some(coordinator_msg::Payload::OutboundEnd(e)) = m.payload {
                    return e;
                }
            }
        })
        .await
        .expect("no OutboundEnd within 10 s")
    }

    async fn rows(&self, conv: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM conversation_member m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2")
            .bind(&self.instance).bind(conv).fetch_one(&self.pool).await.unwrap()
    }

    async fn stamped(&self, conv: &str) -> bool {
        sqlx::query_scalar("SELECT roster_reported_at IS NOT NULL FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2")
            .bind(&self.instance).bind(conv).fetch_one(&self.pool).await.unwrap()
    }

    async fn conversation_id(&self, conv: &str) -> Uuid {
        sqlx::query_scalar(
            "SELECT id FROM conversation WHERE channel_instance_id = $1 AND conversation_ref = $2",
        )
        .bind(&self.instance)
        .bind(conv)
        .fetch_one(&self.pool)
        .await
        .unwrap()
    }

    async fn conversations(&self) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM conversation WHERE channel_instance_id = $1")
            .bind(&self.instance)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }
}

/// The process-wide `kubeclaw_roster_reports_total{outcome}` value.
fn outcome_count(outcome: &str) -> u64 {
    let needle = format!("kubeclaw_roster_reports_total{{outcome=\"{outcome}\"}} ");
    kubeclaw_coordinator::metrics::render_all()
        .lines()
        .find_map(|l| l.strip_prefix(&needle))
        .unwrap_or_else(|| panic!("no series for {outcome}"))
        .trim()
        .parse()
        .unwrap()
}

async fn spawn(
    pool: PgPool,
    llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
) -> (Arc<TurnDeps>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        services: Default::default(),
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
        oidc: None,
        admin_oidc_audience: None,
        matrix: None,
        signed_webhook: None,
        health: kubeclaw_coordinator::capability::health::CapabilityHealth::disabled(),
    });
    let service = ChannelServiceImpl::new(registry, deps.clone(), sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (deps, addr)
}

async fn connect(
    addr: SocketAddr,
    instance: &str,
    cred: &str,
    roster: bool,
) -> (
    mpsc::Sender<ChannelMsg>,
    tonic::Streaming<CoordinatorMsg>,
    Registered,
) {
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
                roster,
                ..Default::default()
            }),
        })),
    })
    .await
    .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    let mut stream = client.session(req).await.unwrap().into_inner();
    let first = stream.message().await.unwrap().expect("Registered");
    let Some(coordinator_msg::Payload::Registered(r)) = first.payload else {
        panic!("expected Registered, got {first:?}");
    };
    (tx, stream, r)
}

#[tokio::test]
async fn outcome_ok_stores_rows_and_broadcasts() {
    let mut h = H::start(true).await;
    let alice = h.link(ALICE, "alice").await;
    h.group("g1").await;
    assert!(!h.stamped("g1").await);
    let mut rx = h.deps.turn_control.activity().subscribe_roster();
    h.report_counted("g1", &[ALICE, "stranger"], "ok").await;
    assert_eq!(h.rows("g1").await, 1);
    assert!(h.stamped("g1").await);
    let member: Uuid = sqlx::query_scalar("SELECT principal FROM conversation_member")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(member, alice);
    let cid = h.conversation_id("g1").await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap(),
        cid
    );
}

#[tokio::test]
async fn outcome_not_declared() {
    let mut h = H::start(false).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    let mut rx = h.deps.turn_control.activity().subscribe_roster();
    h.report_counted("g1", &[ALICE], "not_declared").await;
    assert_eq!(h.rows("g1").await, 0);
    assert!(!h.stamped("g1").await);
    assert!(rx.try_recv().is_err());
}

#[tokio::test]
async fn outcome_not_attested() {
    // Verification `none`: the group conversation is created by an Inbound that this scheme still accepts.
    let mut h = H::start_with("none", "members", true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    h.report_counted("g1", &[ALICE], "not_attested").await;
    assert_eq!(h.rows("g1").await, 0);
    // Attested manifest but a dm_only policy (switched after the conversation exists).
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1")
        .bind(&h.instance)
        .execute(&h.pool)
        .await
        .unwrap();
    h.report_counted("g1", &[ALICE], "not_attested").await;
    assert_eq!(h.rows("g1").await, 0);
}

#[tokio::test]
async fn outcome_not_group() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.inbound("d1", ConversationKind::Direct, "kd").await;
    h.report_counted("d1", &[ALICE], "not_group").await;
    assert_eq!(h.rows("d1").await, 0);
    assert!(!h.stamped("d1").await);
}

#[tokio::test]
async fn outcome_no_conversation() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("barrier").await;
    let before = h.conversations().await;
    h.report_counted("ghost", &[ALICE], "no_conversation").await;
    h.report_counted("", &[ALICE], "no_conversation").await;
    assert_eq!(h.conversations().await, before, "a report never creates a conversation");
}

#[tokio::test]
async fn outcome_too_large() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    let ids: Vec<String> = (0..1025).map(|i| format!("id{i}")).collect();
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    h.report_counted("g1", &refs, "too_large").await;
    assert_eq!(h.rows("g1").await, 0);
}

#[tokio::test]
async fn outcome_invalid() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    h.report_counted("g1", &[ALICE], "ok").await;
    assert_eq!(h.rows("g1").await, 1);
    let long = "x".repeat(257);
    h.report_counted("g1", &[ALICE, &long], "invalid").await;
    assert_eq!(h.rows("g1").await, 1, "rows from the earlier report survive");
}

#[tokio::test]
async fn unresolved_and_anonymous_identities_are_dropped() {
    let mut h = H::start(true).await;
    h.group("g1").await;
    // Bound to the anonymous principal directly.
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, 'anon-id', $2)")
        .bind(h.provider())
        .bind(kubeclaw_store::ANONYMOUS_PRINCIPAL)
        .execute(&h.pool)
        .await
        .unwrap();
    h.report_counted("g1", &["anon-id", "nobody"], "ok").await;
    assert_eq!(h.rows("g1").await, 0);
    assert!(h.stamped("g1").await);
}

#[tokio::test]
async fn second_report_replaces_the_first() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.link("bob-id", "bob").await;
    h.group("g1").await;
    let mut rx = h.deps.turn_control.activity().subscribe_roster();
    h.report_counted("g1", &[ALICE, "bob-id"], "ok").await;
    assert_eq!(h.rows("g1").await, 2);
    h.report_counted("g1", &["bob-id"], "ok").await;
    assert_eq!(h.rows("g1").await, 1);
    let bob: Uuid = sqlx::query_scalar("SELECT principal FROM conversation_member")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let expect: Uuid = sqlx::query_scalar(r#"SELECT id FROM "user" WHERE username = 'bob'"#)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(bob, expect);
    assert!(rx.recv().await.is_ok());
    assert!(rx.recv().await.is_ok(), "the second report broadcasts again");
}

#[tokio::test]
async fn a_bad_roster_frame_does_not_end_the_session() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    h.report_counted("g1", &["a\0b"], "invalid").await;
    h.inbound("g1", ConversationKind::Group, "k-after").await;
}

#[tokio::test]
async fn registered_echoes_the_roster_declaration() {
    for declared in [true, false] {
        let h = H::start(declared).await;
        assert_eq!(h.registered.effective_features.unwrap().roster, declared);
    }
}

#[tokio::test]
async fn policy_switched_after_register_is_not_attested() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    h.group("g1").await;
    sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1")
        .bind(&h.instance)
        .execute(&h.pool)
        .await
        .unwrap();
    h.report_counted("g1", &[ALICE], "not_attested").await;
    assert_eq!(h.rows("g1").await, 0);
}
