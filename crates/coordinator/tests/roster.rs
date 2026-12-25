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

    /// Reports, then waits until the report has been applied: a roster frame holds its ordering slot while it is applied, so an Inbound sent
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
        oidc: None,
        admin_oidc_audience: None,
        reserved_oidc_issuers: Vec::new(),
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

/// E16: the first message of a new group conversation, then its roster, on the same session with no wait in between: the
/// report is ordered behind the Inbound's conversation row, so it is stored (`ok`), never dropped as `no_conversation`.
#[tokio::test]
async fn roster_right_after_the_first_inbound_is_stored() {
    let mut h = H::start(true).await;
    h.link(ALICE, "alice").await;
    let before = outcome_count("ok");
    for round in 0..5 {
        let conv = format!("fresh-{round}");
        h.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(Inbound {
                    conversation_ref: conv.clone(),
                    native_identity: ALICE.into(),
                    text: "hi".into(),
                    idempotency_key: format!("k-{conv}"),
                    conversation_kind: ConversationKind::Group as i32,
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        h.report(&conv, &[ALICE]).await;
        // A barrier Inbound sits behind the report in the session's order, so its End means the report was applied.
        h.barrier += 1;
        let key = format!("barrier-{}", h.barrier);
        h.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(Inbound {
                    conversation_ref: "barrier".into(),
                    native_identity: ALICE.into(),
                    text: "hi".into(),
                    idempotency_key: key,
                    conversation_kind: ConversationKind::Group as i32,
                    ..Default::default()
                })),
            })
            .await
            .unwrap();
        h.end().await;
        h.end().await;
        assert_eq!(h.rows(&conv).await, 1, "round {round}: the roster must be stored");
        assert!(h.stamped(&conv).await);
    }
    assert!(outcome_count("ok") >= before + 5);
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

// ------------------------------------------------------------------------------------------------ roster-backed activity members

use common::activity_world::{get_as, open_entry, tool_pair, url, world_with, world_with_source, Sse, AW};
use common::approvals_world::{batch, decide, finish, start, CHAN as ACTIVITY_CHAN};
use common::done;
use kubeclaw_coordinator::activity::roster::{handle_report, RosterMembers};
use serde_json::json;

const BOB_NATIVE: &str = "bob-native";
const HOUR: Duration = Duration::from_secs(3600);

/// The activity world over `RosterMembers`: the instance is `adapter_attested` with `group_policy = members`, bob is linked to
/// `BOB_NATIVE`, and the group conversation `g1` exists.
async fn rworld(max_age: Duration, keepalive: Duration, script: Vec<Vec<kubeclaw_coordinator::llm::StreamEvent>>) -> (AW, Uuid) {
    let aw = world_with_source(
        script,
        |pool| Arc::new(RosterMembers::new(pool.clone(), max_age)),
        move |s| s.with_approval_keepalive(keepalive),
    )
    .await;
    let conv = prepare(&aw).await;
    (aw, conv)
}

/// Makes the instance `adapter_attested` with `group_policy = members`, links bob to `BOB_NATIVE`, and creates the group `g1`.
async fn prepare(aw: &AW) -> Uuid {
    sqlx::query("UPDATE channel_manifest SET verification = 'adapter_attested' WHERE type = 'test-channel'")
        .execute(&aw.w.pool)
        .await
        .unwrap();
    sqlx::query("UPDATE channel_instance SET group_policy = 'members' WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{ACTIVITY_CHAN}"))
        .bind(BOB_NATIVE)
        .bind(aw.bob.0)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    group_conversation(aw, "g1").await
}

async fn group_conversation(aw: &AW, conversation_ref: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO conversation (channel_instance_id, conversation_ref, kind) VALUES ($1, $2, 2) RETURNING id",
    )
    .bind(ACTIVITY_CHAN)
    .bind(conversation_ref)
    .fetch_one(&aw.w.pool)
    .await
    .unwrap()
}

/// A roster report for `conversation_ref` through the real handler (store write, then the hub notification).
async fn report_roster(aw: &AW, conversation_ref: &str, natives: &[&str]) {
    let outcome = handle_report(
        &aw.w.pool,
        &aw.hub,
        ACTIVITY_CHAN,
        true,
        ConversationRoster {
            conversation_ref: conversation_ref.into(),
            native_identities: natives.iter().map(|s| s.to_string()).collect(),
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.as_str(), "ok");
}

async fn age_roster(aw: &AW, conv: Uuid, secs: i64) {
    sqlx::query("UPDATE conversation SET roster_reported_at = now() - make_interval(secs => $2) WHERE id = $1")
        .bind(conv)
        .bind(secs as f64)
        .execute(&aw.w.pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn member_source_returns_fresh_member_conversations() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let other = group_conversation(&aw, "g2").await;
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    report_roster(&aw, "g2", &["stranger"]).await;
    let src = RosterMembers::new(aw.w.pool.clone(), Duration::from_secs(1800));
    use kubeclaw_coordinator::activity::access::MemberSource;
    assert_eq!(src.members_of(aw.bob).await.unwrap(), [conv].into_iter().collect());
    assert!(src.members_of(aw.w.alice).await.unwrap().is_empty());
    assert_ne!(conv, other);
}

#[tokio::test]
async fn stale_roster_grants_nothing() {
    use kubeclaw_coordinator::activity::access::MemberSource;
    let (aw, conv) = rworld(Duration::from_secs(300), HOUR, vec![]).await;
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let short = RosterMembers::new(aw.w.pool.clone(), Duration::from_secs(300));
    let long = RosterMembers::new(aw.w.pool.clone(), Duration::from_secs(1800));
    assert_eq!(short.members_of(aw.bob).await.unwrap().len(), 1);
    // 600 s old: stale for 300 s, fresh for 1800 s.
    age_roster(&aw, conv, 600).await;
    assert!(short.members_of(aw.bob).await.unwrap().is_empty());
    assert_eq!(long.members_of(aw.bob).await.unwrap().len(), 1);
    age_roster(&aw, conv, 3600).await;
    assert!(long.members_of(aw.bob).await.unwrap().is_empty());
}

#[tokio::test]
async fn member_source_requires_members_policy_and_attestation() {
    use kubeclaw_coordinator::activity::access::MemberSource;
    let (aw, _conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let src = RosterMembers::new(aw.w.pool.clone(), Duration::from_secs(1800));
    assert_eq!(src.members_of(aw.bob).await.unwrap().len(), 1);
    sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    assert!(src.members_of(aw.bob).await.unwrap().is_empty());
    sqlx::query("UPDATE channel_instance SET group_policy = 'members' WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    assert_eq!(src.members_of(aw.bob).await.unwrap().len(), 1);
    sqlx::query("UPDATE channel_manifest SET verification = 'oidc_jwt' WHERE type = 'test-channel'")
        .execute(&aw.w.pool)
        .await
        .unwrap();
    assert!(src.members_of(aw.bob).await.unwrap().is_empty());
}

#[tokio::test]
async fn member_level_end_to_end_in_process() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let carol = common::insert_user(&aw.w.pool, "carol").await;
    common::approvals_world::seed_password(&aw.w.pool, carol).await;
    let carol_token = common::http_login(aw.w.addr, "carol", common::approvals_world::PASSWORD).await;
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    tool_pair(&t, "c1", json!({"x": 1}));
    let _off = open_entry(&aw, "t2", aw.w.alice, conv, true, false);
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let (status, v) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["turn"]["level"], "status");
    let events = v["events"].as_array().unwrap();
    assert!(!events.is_empty());
    for e in events {
        assert!(e.get("arguments_json").is_none() && e.get("approval_id").is_none(), "{e}");
    }
    assert_eq!(get_as(&aw, &carol_token, "/v1/activity/turns/t1").await.0, 404);
    // members_allowed off: bob sees nothing of t2 whatever the roster says.
    assert_eq!(get_as(&aw, &aw.bob_token, "/v1/activity/turns/t2").await.0, 404);
    // A report without bob removes the access; a report with bob restores it.
    report_roster(&aw, "g1", &["stranger"]).await;
    assert_eq!(get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await.0, 404);
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    assert_eq!(get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await.0, 200);
    assert_eq!(get_as(&aw, &aw.bob_token, "/v1/activity/turns/t2").await.0, 404);
}

#[tokio::test]
async fn member_sees_buffered_turn_started_before_joining() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    tool_pair(&t, "c1", json!({}));
    assert_eq!(get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await.0, 404);
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let (status, v) = get_as(&aw, &aw.bob_token, "/v1/activity/turns/t1").await;
    assert_eq!(status, 200);
    let kinds: Vec<&str> = v["events"].as_array().unwrap().iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["turn.started", "tool.started", "tool.finished"]);
}

#[tokio::test]
async fn member_sees_pending_approval_tool_name_but_no_id() {
    // The gated turn runs first on the plain instance; it becomes an attested group afterwards.
    let aw = world_with_source(
        vec![batch("c1"), done()],
        |pool| Arc::new(RosterMembers::new(pool.clone(), Duration::from_secs(1800))),
        |s| s,
    )
    .await;
    sqlx::query("UPDATE channel_instance SET output = $2 WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .bind(json!({"activity_detail": false, "activity_members": true}))
        .execute(&aw.w.pool)
        .await
        .unwrap();
    let (run, id, sha) = start(&aw.w, "c1").await;
    // The real turn's conversation becomes a group whose roster has bob.
    prepare(&aw).await;
    sqlx::query("UPDATE conversation SET kind = 2 WHERE channel_instance_id = $1 AND conversation_ref = 'c1'")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    report_roster(&aw, "c1", &[BOB_NATIVE]).await;
    let (_, list) = get_as(&aw, &aw.bob_token, "/v1/activity/turns").await;
    let turn_id = list["items"][0]["id"].as_str().expect("bob sees the turn").to_string();
    let (status, v) = get_as(&aw, &aw.bob_token, &format!("/v1/activity/turns/{turn_id}")).await;
    assert_eq!(status, 200);
    let pending = v["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "approval.created")
        .expect("approval.created");
    assert!(pending["approval"]["tool"].is_string(), "{pending}");
    assert!(pending.get("approval_id").is_none() && pending["approval"].get("id").is_none(), "{pending}");
    assert_eq!(decide(&aw.w, id, "approve", &sha).await.0, 200);
    finish(&aw.w, run).await;
}

fn is_snapshot_with(frame: &common::activity_world::Frame, turn_ids: &[&str]) -> bool {
    let ids: Vec<&str> = frame.data["items"]
        .as_array()
        .map(|a| a.iter().map(|i| i["id"].as_str().unwrap()).collect())
        .unwrap_or_default();
    frame.name == "snapshot" && ids == turn_ids
}

#[tokio::test]
async fn stream_reloads_on_roster_changed() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    assert!(is_snapshot_with(&sse.next().await, &[]));
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    assert!(is_snapshot_with(&sse.next().await, &["t1"]));
    // The keepalive is an hour: only the reload can have granted this.
    tool_pair(&t, "c1", json!({}));
    assert_eq!(sse.next().await.name, "tool.started");
    assert_eq!(sse.next().await.name, "tool.finished");
}

#[tokio::test]
async fn stream_resnapshots_when_membership_changes() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    assert!(is_snapshot_with(&sse.next().await, &["t1"]));
    report_roster(&aw, "g1", &["stranger"]).await;
    assert!(is_snapshot_with(&sse.next().await, &[]));
    tool_pair(&t, "c1", json!({}));
    assert!(sse.try_next(Duration::from_millis(500)).await.is_none(), "no further events of the turn");
}

#[tokio::test]
async fn stream_reloads_at_keepalive_without_a_broadcast() {
    let (aw, conv) = rworld(Duration::from_secs(1800), Duration::from_secs(1), vec![]).await;
    let _t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    assert!(is_snapshot_with(&sse.next().await, &[]));
    // Changed behind the hub's back: no notification.
    kubeclaw_store::roster::replace_roster(&aw.w.pool, ACTIVITY_CHAN, "g1", &[aw.bob.0]).await.unwrap();
    let frame = sse.try_next(Duration::from_secs(10)).await.expect("a snapshot at the keepalive");
    assert!(is_snapshot_with(&frame, &["t1"]));
}

#[tokio::test]
async fn member_source_error_keeps_previous_set_empty() {
    use std::sync::atomic::Ordering;
    let aw = world_with(None, vec![], |s| s.with_approval_keepalive(HOUR)).await;
    let conv = Uuid::new_v4();
    let t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    aw.members.set(aw.bob, &[conv]);
    aw.members.fail.store(true, Ordering::SeqCst);
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    assert!(is_snapshot_with(&sse.next().await, &[]));
    // A failing reload is an empty set: nothing changes, nothing is granted, and the stream stays open.
    aw.hub.notify_roster_changed(conv);
    tool_pair(&t, "c1", json!({}));
    assert!(sse.try_next(Duration::from_millis(500)).await.is_none());
    // The stream is alive: once the source answers, the next change reloads.
    aw.members.fail.store(false, Ordering::SeqCst);
    aw.hub.notify_roster_changed(conv);
    assert!(is_snapshot_with(&sse.next().await, &["t1"]));
    // And an error later drops the access again (fail closed).
    aw.members.fail.store(true, Ordering::SeqCst);
    aw.hub.notify_roster_changed(conv);
    assert!(is_snapshot_with(&sse.next().await, &[]));
}

#[tokio::test]
async fn conversation_erase_notifies_roster_changed() {
    let (aw, conv) = rworld(Duration::from_secs(1800), HOUR, vec![]).await;
    let _t = open_entry(&aw, "t1", aw.w.alice, conv, true, true);
    report_roster(&aw, "g1", &[BOB_NATIVE]).await;
    let mut rx = aw.hub.subscribe_roster();
    let mut sse = Sse::open(&aw, &aw.bob_token, "", None).await.unwrap();
    assert!(is_snapshot_with(&sse.next().await, &["t1"]));

    // Through the channel RPC.
    let cred = "erase-cred";
    sqlx::query("UPDATE channel_instance SET credential_ref = $2 WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .bind(kubeclaw_store::registry::hash_credential(cred))
        .execute(&aw.w.pool)
        .await
        .unwrap();
    let mut req = Request::new(kubeclaw_proto::channel::DeleteConversationRequest {
        conversation_ref: "g1".into(),
    });
    req.metadata_mut().insert(
        kubeclaw_coordinator::channel::history::INSTANCE_HEADER,
        MetadataValue::try_from(ACTIVITY_CHAN).unwrap(),
    );
    req.metadata_mut().insert(CRED_HEADER, MetadataValue::try_from(cred).unwrap());
    kubeclaw_coordinator::channel::delete::delete_conversation(&aw.w.deps, Duration::from_secs(5), req)
        .await
        .unwrap();
    assert_eq!(tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap(), conv);
    // Bob's open stream drops the turn at once (the keepalive is an hour away).
    assert!(is_snapshot_with(&sse.next().await, &[]));

    // Through the admin route.
    let conv2 = group_conversation(&aw, "g2").await;
    let _t2 = open_entry(&aw, "t2", aw.w.alice, conv2, true, true);
    report_roster(&aw, "g2", &[BOB_NATIVE]).await;
    assert!(is_snapshot_with(&sse.next().await, &["t2"]));
    common::grant_role(&aw.w.pool, "user", &aw.admin.0.to_string(), "admin", "admin:conversations").await;
    let resp = aw
        .w
        .http
        .delete(url(&aw, &format!("/admin/conversations/{conv2}")))
        .bearer_auth(&aw.admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 204);
    let mut seen = Vec::new();
    while let Ok(Ok(id)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
        seen.push(id);
    }
    assert!(seen.contains(&conv2), "{seen:?}");
    assert!(is_snapshot_with(&sse.next().await, &[]));
}

// Direct `handle_report` coverage: the RETURNED outcome, which parallel tests cannot disturb (unlike the process-wide counters).
use kubeclaw_coordinator::activity::roster::RosterOutcome;

async fn direct(aw: &AW, declared: bool, conversation_ref: &str, natives: &[String]) -> RosterOutcome {
    handle_report(
        &aw.w.pool,
        &aw.hub,
        ACTIVITY_CHAN,
        declared,
        ConversationRoster {
            conversation_ref: conversation_ref.into(),
            native_identities: natives.to_vec(),
        },
    )
    .await
    .unwrap()
}

fn natives(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[tokio::test]
async fn direct_outcome_ok() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    assert_eq!(direct(&aw, true, "g1", &natives(&[BOB_NATIVE])).await, RosterOutcome::Ok);
}

#[tokio::test]
async fn direct_outcome_not_declared() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    assert_eq!(
        direct(&aw, false, "g1", &natives(&[BOB_NATIVE])).await,
        RosterOutcome::NotDeclared
    );
}

#[tokio::test]
async fn direct_outcome_not_attested() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    assert_eq!(
        direct(&aw, true, "g1", &natives(&[BOB_NATIVE])).await,
        RosterOutcome::NotAttested
    );
}

#[tokio::test]
async fn direct_outcome_not_group() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    sqlx::query("INSERT INTO conversation (channel_instance_id, conversation_ref, kind) VALUES ($1, 'd1', 1)")
        .bind(ACTIVITY_CHAN)
        .execute(&aw.w.pool)
        .await
        .unwrap();
    assert_eq!(
        direct(&aw, true, "d1", &natives(&[BOB_NATIVE])).await,
        RosterOutcome::NotGroup
    );
}

#[tokio::test]
async fn direct_outcome_no_conversation() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    assert_eq!(
        direct(&aw, true, "ghost", &natives(&[BOB_NATIVE])).await,
        RosterOutcome::NoConversation
    );
}

#[tokio::test]
async fn direct_outcome_too_large() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    let ids: Vec<String> = (0..1025).map(|i| format!("id{i}")).collect();
    assert_eq!(direct(&aw, true, "g1", &ids).await, RosterOutcome::TooLarge);
}

#[tokio::test]
async fn direct_outcome_invalid() {
    let (aw, _) = rworld(HOUR, HOUR, vec![]).await;
    assert_eq!(
        direct(&aw, true, "g1", &natives(&[BOB_NATIVE, &"x".repeat(257)])).await,
        RosterOutcome::Invalid
    );
}
