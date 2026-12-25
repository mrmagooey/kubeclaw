//! G7 coordinator-level tests (docs/specs/2026-10-09-v2-device-bound-identity.md): an in-process ChannelService over a real
//! Postgres, driven by raw gRPC frames exactly like `channel_service.rs`. Tasks 3, 5, 6, 7 append here.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{
    ChannelServiceImpl, IDENTITY_NEEDS_RELINK_CODE, NOTHING_TO_CANCEL_CODE,
};
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, ConversationKind, CoordinatorMsg, Features,
    IdentityEvent, IdentityEventKind, Inbound, OutboundEnd, Register,
};
use kubeclaw_test_support::fixtures::widen_attested_ceiling;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;
use uuid::Uuid;

mod common;

pub const ACI_A: &str = "0b1c2d3e-0000-4000-8000-00000000000a";
pub const ACI_B: &str = "0b1c2d3e-0000-4000-8000-00000000000b";

pub fn ok_script(n: usize) -> Arc<FakeLlm> {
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

pub struct H {
    pub pool: PgPool,
    pub _guard: kubeclaw_test_support::Guard,
    /// UNIQUE per harness: the identity-event limiter is a process-global keyed by instance id (Ruling 3), and the tests of this
    /// binary run in parallel threads of one process.
    pub instance: String,
    pub cred: String,
    pub llm: Option<Arc<FakeLlm>>,
    pub deps: Arc<TurnDeps>,
    pub addr: SocketAddr,
    pub tx: mpsc::Sender<ChannelMsg>,
    pub stream: tonic::Streaming<CoordinatorMsg>,
}

impl H {
    /// A channel instance (unique id) of a type with `verification`, a funded anonymous quota bucket, a scripted FakeLlm (32 turns),
    /// a running ChannelService and one registered session.
    pub async fn start(verification: &str) -> H {
        let llm = ok_script(32);
        Self::start_with(verification, llm.clone(), Some(llm)).await
    }

    /// `start` with any LLM (e.g. `common::gated()` to hold a turn open and queue the next message behind it).
    pub async fn start_with(
        verification: &str,
        llm: Arc<dyn kubeclaw_coordinator::LlmProvider>,
        fake: Option<Arc<FakeLlm>>,
    ) -> H {
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let instance = format!("dev-{}", &Uuid::new_v4().simple().to_string()[..8]);
        let cred = format!("cred-{instance}");
        sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', $3, '{}'::jsonb)")
            .bind(format!("{instance}-type")).bind(format!("registry.example/chan@sha256:{}", "0".repeat(64))).bind(verification).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, $3)")
            .bind(&instance).bind(format!("{instance}-type")).bind(kubeclaw_store::registry::hash_credential(&cred)).execute(&pool).await.unwrap();
        sqlx::query("INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())")
            .bind(&instance).execute(&pool).await.unwrap();
        let (deps, addr) = spawn(pool.clone(), llm).await;
        let (tx, stream) = connect(addr, &instance, &cred).await;
        H {
            pool,
            _guard: guard,
            instance,
            cred,
            llm: fake,
            deps,
            addr,
            tx,
            stream,
        }
    }

    pub fn provider(&self) -> String {
        format!("channel:{}", self.instance)
    }

    pub async fn link(&self, native: &str, username: &str) -> Uuid {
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

    /// Registers `tool` (if new) and grants it to `user` AND the instance ceiling (both halves of the intersection).
    pub async fn grant_tool(&self, user: Uuid, tool: &str) {
        sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) VALUES ($1, $2, 'g7 probe', '{}'::jsonb, '{}', '{}'::jsonb, 30, false) ON CONFLICT (name) DO NOTHING")
            .bind(tool).bind(format!("registry.example/{tool}@sha256:{}", "0".repeat(64))).execute(&self.pool).await.unwrap();
        let role = Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
            .bind(role)
            .bind(format!("g7-{role}"))
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role)
        .bind(format!("tool:{tool}"))
        .execute(&self.pool)
        .await
        .unwrap();
        for (kind, subject) in [
            ("user", user.to_string()),
            ("channel_instance", self.instance.clone()),
        ] {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(role)
            .bind(kind)
            .bind(subject)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    /// Grants an arbitrary resource (`credential:..`) to `user` AND the instance ceiling.
    pub async fn grant_tool_resource(&self, user: Uuid, resource: &str) {
        let role = Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
            .bind(role)
            .bind(format!("g7r-{role}"))
            .execute(&self.pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role)
        .bind(resource)
        .execute(&self.pool)
        .await
        .unwrap();
        for (kind, subject) in [
            ("user", user.to_string()),
            ("channel_instance", self.instance.clone()),
        ] {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(role)
            .bind(kind)
            .bind(subject)
            .execute(&self.pool)
            .await
            .unwrap();
        }
    }

    pub fn inb(native: &str, conv: &str, key: &str, text: &str) -> Inbound {
        Inbound {
            conversation_ref: conv.into(),
            native_identity: native.into(),
            text: text.into(),
            idempotency_key: key.into(),
            conversation_kind: ConversationKind::Direct as i32,
            ..Default::default()
        }
    }

    pub async fn send(&self, i: Inbound) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::Inbound(i)),
            })
            .await
            .unwrap();
    }

    pub async fn send_event(&self, native: &str, kind: i32, fp: &str) {
        self.tx
            .send(ChannelMsg {
                payload: Some(channel_msg::Payload::IdentityEvent(IdentityEvent {
                    native_identity: native.into(),
                    kind,
                    fingerprint: fp.into(),
                })),
            })
            .await
            .unwrap();
    }

    /// The next terminal message, 10 s hang guard.
    pub async fn end(&mut self) -> OutboundEnd {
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

    /// A replay the coordinator drops is answered with Start (origin REPLY) + End `duplicate_delivery` on its turn, and
    /// nothing more: no turn ran, no other reply.
    pub async fn expect_duplicate(&mut self, d: Duration) {
        let start = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let m = self
                    .stream
                    .message()
                    .await
                    .expect("stream must not error")
                    .expect("stream must not end");
                if let Some(coordinator_msg::Payload::OutboundStart(s)) = m.payload {
                    return s;
                }
            }
        })
        .await
        .expect("no OutboundStart for the replay within 10 s");
        assert_eq!(
            start.origin,
            kubeclaw_proto::channel::OutboundOrigin::OriginReply as i32
        );
        let end = self.end().await;
        assert_eq!(end.turn_id, start.turn_id);
        assert_eq!(end.error.expect("coded").code, "duplicate_delivery");
        self.expect_silence(d).await;
    }

    /// Proves ABSENCE: nothing at all (no Start, no End) arrives within `d`. Callers pair it with a positive control.
    pub async fn expect_silence(&mut self, d: Duration) {
        match tokio::time::timeout(d, self.stream.message()).await {
            Err(_elapsed) => {}
            Ok(Ok(Some(m))) => panic!("expected silence, got {m:?}"),
            Ok(Ok(None)) => panic!("expected silence, but the stream closed"),
            Ok(Err(e)) => panic!("expected silence, but the stream errored: {e}"),
        }
    }

    /// Tool names the `n`-th LLM request offered the model (FakeLlm harnesses only).
    pub fn tools_in_request(&self, n: usize) -> Vec<String> {
        self.llm.as_ref().expect("a FakeLlm harness").requests()[n]
            .tools
            .iter()
            .map(|t| t.name.clone())
            .collect()
    }

    pub async fn user_messages(&self, conv: &str) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1 AND c.conversation_ref = $2 AND m.role = 'user'")
            .bind(&self.instance).bind(conv).fetch_one(&self.pool).await.unwrap()
    }

    pub async fn audit_reasons(&self, resource: &str) -> Vec<String> {
        sqlx::query_scalar("SELECT reason FROM authz_audit WHERE resource = $1 ORDER BY id")
            .bind(resource)
            .fetch_all(&self.pool)
            .await
            .unwrap()
    }

    /// `(fingerprint, needs_relink)` of the identity row, or `None`.
    pub async fn identity_state(&self, native: &str) -> Option<(Option<String>, bool)> {
        sqlx::query_as(
            "SELECT fingerprint, needs_relink FROM identity WHERE provider = $1 AND subject = $2",
        )
        .bind(self.provider())
        .bind(native)
        .fetch_optional(&self.pool)
        .await
        .unwrap()
    }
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
    let mut stream = client.session(req).await.unwrap().into_inner();
    // A good Register is answered with `Registered` first; consume it so callers see only turn frames.
    let first = stream.message().await.unwrap().expect("Registered");
    assert!(matches!(
        first.payload,
        Some(coordinator_msg::Payload::Registered(_))
    ));
    (tx, stream)
}

/// An unlinked sender on an attested instance is ANONYMOUS (no tools); a linked one resolves to its principal (tools). The
/// anonymous probe is the absence; the linked probe, in the same test, is its positive control.
#[tokio::test]
async fn an_unlinked_sender_on_an_attested_instance_is_anonymous_and_a_linked_one_resolves() {
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    h.send(H::inb(ACI_A, "c-linked", "k1", "hi")).await;
    assert!(h.end().await.error.is_none());
    h.send(H::inb(ACI_B, "c-ghost", "k2", "hi")).await;
    assert!(
        h.end().await.error.is_none(),
        "an unlinked sender still gets a conversation (anonymous), not a refusal"
    );
    assert!(
        h.tools_in_request(0).iter().any(|t| t == "probe_tool"),
        "linked sender: tool visible"
    );
    assert!(
        !h.tools_in_request(1).iter().any(|t| t == "probe_tool"),
        "unlinked sender is anonymous: no tools"
    );
}

/// A signed_payload on an attested channel is rejected outright ("never guess a scheme"), exactly like none.
#[tokio::test]
async fn a_signed_payload_on_an_attested_channel_is_rejected_and_the_same_message_without_one_completes(
) {
    let mut h = H::start("adapter_attested").await;
    let mut bad = H::inb(ACI_A, "c1", "k1", "hi");
    bad.signed_payload = b"jwt".to_vec();
    h.send(bad).await;
    let e = h.end().await;
    assert_eq!(
        e.error.as_ref().map(|x| x.code.as_str()),
        Some("identity_invalid")
    );
    assert!(e
        .error
        .unwrap()
        .message
        .contains("does not accept signed payloads"));
    h.send(H::inb(ACI_A, "c1", "k2", "hi")).await;
    assert!(
        h.end().await.error.is_none(),
        "control: the same message with no signed_payload completes"
    );
}

/// CANCEL is honoured on adapter_attested: the answer is `nothing_to_cancel` (a real cancel path), never `cancel_not_supported`.
#[tokio::test]
async fn cancel_is_honoured_on_an_attested_channel() {
    let mut h = H::start("adapter_attested").await;
    let mut c = H::inb(ACI_A, "c1", "cancel-1", "");
    c.control = kubeclaw_proto::channel::Control::Cancel as i32;
    h.send(c).await;
    assert_eq!(
        h.end().await.error.map(|e| e.code),
        Some(NOTHING_TO_CANCEL_CODE.to_string())
    );
}

/// The adapter's idempotency key dedupes (one turn); a different key is processed (positive control).
#[tokio::test]
async fn a_duplicate_delivery_on_an_attested_channel_starts_exactly_one_turn() {
    let mut h = H::start("adapter_attested").await;
    h.send(H::inb(ACI_A, "c-dup", "same", "hi")).await;
    assert!(h.end().await.error.is_none());
    h.send(H::inb(ACI_A, "c-dup", "same", "hi")).await;
    h.expect_duplicate(Duration::from_millis(800)).await;
    assert_eq!(
        h.user_messages("c-dup").await,
        1,
        "the duplicate started no second turn"
    );
    h.send(H::inb(ACI_A, "c-dup", "other", "hi again")).await;
    assert!(h.end().await.error.is_none());
    assert_eq!(
        h.user_messages("c-dup").await,
        2,
        "control: a new key is processed"
    );
}

fn with_fp(mut i: Inbound, fp: &str) -> Inbound {
    i.attested_fingerprint = fp.into();
    i
}

/// Marker-flush for IDENTITY EVENTS ONLY: events are applied inline in frame order, so once the marker's flag shows up every earlier
/// EVENT has been processed. It proves NOTHING about an earlier Inbound (Inbound frames are `tokio::spawn`ed): never use it for an
/// absence assertion about a message.
async fn settle(h: &H) {
    let marker = format!("marker-{}", Uuid::new_v4());
    h.link(&marker, &marker).await;
    h.send_event(&marker, IdentityEventKind::KeyChanged as i32, "")
        .await;
    for _ in 0..50 {
        if matches!(h.identity_state(&marker).await, Some((_, true))) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the marker event was never applied");
}

async fn eventually<F: std::future::Future<Output = bool>>(what: &str, mut f: impl FnMut() -> F) {
    for _ in 0..100 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("never happened: {what}");
}

#[tokio::test]
async fn a_legacy_row_pins_the_first_fingerprint_it_sees_and_audits_it() {
    let mut h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    assert_eq!(h.identity_state(ACI_A).await, Some((None, false)));
    h.send(with_fp(H::inb(ACI_A, "c1", "k1", "hi"), "fp-1"))
        .await;
    assert!(h.end().await.error.is_none());
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("fp-1".into()), false))
    );
    let tofu = format!("tofu_pinned;instance={}", h.instance);
    assert_eq!(h.audit_reasons("identity:key").await, vec![tofu.clone()]);
    // Equal fingerprint: no change and no second audit row (positive control for the differing case below).
    h.send(with_fp(H::inb(ACI_A, "c1", "k2", "hi"), "fp-1"))
        .await;
    assert!(h.end().await.error.is_none());
    assert_eq!(h.audit_reasons("identity:key").await, vec![tofu]);
}

#[tokio::test]
async fn a_differing_fingerprint_makes_that_message_and_every_later_one_anonymous() {
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    sqlx::query("UPDATE identity SET fingerprint = 'fp-A' WHERE subject = $1")
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    h.send(with_fp(H::inb(ACI_A, "c1", "k1", "hi"), "fp-A"))
        .await;
    assert!(h.end().await.error.is_none());
    assert!(
        h.tools_in_request(0).iter().any(|t| t == "probe_tool"),
        "control: the matching fingerprint keeps the principal"
    );
    h.send(with_fp(H::inb(ACI_A, "c1", "k2", "hi"), "fp-B"))
        .await;
    assert!(h.end().await.error.is_none(), "anonymous, not refused");
    assert!(
        !h.tools_in_request(1).iter().any(|t| t == "probe_tool"),
        "the mismatching message is anonymous"
    );
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("fp-A".into()), true)),
        "flagged; the OLD fingerprint is kept"
    );
    h.send(with_fp(H::inb(ACI_A, "c1", "k3", "hi"), "fp-A"))
        .await;
    assert!(h.end().await.error.is_none());
    assert!(
        !h.tools_in_request(2).iter().any(|t| t == "probe_tool"),
        "every later message from the identity is anonymous until re-linked"
    );
    assert!(h
        .audit_reasons("identity:key")
        .await
        .contains(&"needs_relink_set;via=fingerprint".to_string()));
}

#[tokio::test]
async fn an_empty_fingerprint_on_a_pinned_row_is_processed_unprotected() {
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    sqlx::query("UPDATE identity SET fingerprint = 'fp-A' WHERE subject = $1")
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    h.send(H::inb(ACI_A, "c1", "k1", "hi")).await; // no fingerprint asserted
    assert!(h.end().await.error.is_none());
    assert!(
        h.tools_in_request(0).iter().any(|t| t == "probe_tool"),
        "the adapter asserted nothing to compare: processed unprotected"
    );
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("fp-A".into()), false)),
        "and nothing changed"
    );
}

#[tokio::test]
async fn an_over_long_or_malformed_fingerprint_is_refused_not_truncated() {
    let mut h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    for (n, bad) in [
        ("257", "a".repeat(257)),
        ("nul", "a\0b".to_string()),
        ("ctl", "a\u{1}b".to_string()),
    ] {
        h.send(with_fp(
            H::inb(ACI_A, "c1", &format!("bad-{n}"), "hi"),
            &bad,
        ))
        .await;
        assert_eq!(
            h.end().await.error.map(|e| e.code),
            Some("identity_invalid".to_string()),
            "{n}"
        );
        assert_eq!(
            h.identity_state(ACI_A).await,
            Some((None, false)),
            "{n}: nothing was pinned, truncated or otherwise stored"
        );
    }
    h.send(with_fp(
        H::inb(ACI_A, "c1", "ok-256", "hi"),
        &"a".repeat(256),
    ))
    .await; // control: exactly at the bound
    assert!(h.end().await.error.is_none());
    assert_eq!(
        h.identity_state(ACI_A).await.unwrap().0.map(|f| f.len()),
        Some(256),
        "stored in full"
    );
}

#[tokio::test]
async fn a_key_changed_event_flags_the_linked_row_and_the_next_message_is_anonymous() {
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    h.send(H::inb(ACI_A, "c1", "k1", "hi")).await;
    assert!(h.end().await.error.is_none());
    assert!(
        h.tools_in_request(0).iter().any(|t| t == "probe_tool"),
        "control: linked before the event"
    );
    h.send_event(ACI_A, IdentityEventKind::KeyChanged as i32, "the-new-key")
        .await;
    eventually("the row is flagged", || async {
        matches!(h.identity_state(ACI_A).await, Some((_, true)))
    })
    .await;
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((None, true)),
        "the event's fingerprint is NOT stored (a re-link pins the trusted one)"
    );
    h.send(H::inb(ACI_A, "c1", "k2", "hi")).await;
    assert!(h.end().await.error.is_none());
    assert!(!h.tools_in_request(1).iter().any(|t| t == "probe_tool"));
    let want = vec![
        format!("key_changed;instance={};linked=1", h.instance),
        "needs_relink_set;via=event".to_string(),
    ];
    assert_eq!(h.audit_reasons("identity:key").await, want);
}

#[tokio::test]
async fn device_events_and_events_for_unlinked_identities_audit_without_changing_state() {
    let h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    h.send_event(ACI_A, IdentityEventKind::DeviceAdded as i32, "")
        .await;
    h.send_event(ACI_A, IdentityEventKind::DeviceRemoved as i32, "")
        .await;
    h.send_event(ACI_B, IdentityEventKind::KeyChanged as i32, "x")
        .await; // unlinked
    settle(&h).await;
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((None, false)),
        "devices fold into the account id: audited only"
    );
    assert_eq!(
        h.identity_state(ACI_B).await,
        None,
        "an event for an unlinked identity creates nothing"
    );
    let key = h.audit_reasons("identity:key").await;
    for want in [
        format!("device_added;instance={};linked=1", h.instance),
        format!("device_removed;instance={};linked=1", h.instance),
        format!("key_changed;instance={};linked=0", h.instance),
    ] {
        assert!(key.contains(&want), "{want} missing from {key:?}");
    }
}

#[tokio::test]
async fn an_unknown_identity_event_kind_changes_nothing_and_is_audited() {
    let h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    for raw in [0, 9, -1] {
        h.send_event(ACI_A, raw, "").await;
    }
    settle(&h).await;
    assert_eq!(h.identity_state(ACI_A).await, Some((None, false)));
    let denied: Vec<(String, String)> = sqlx::query_as("SELECT verdict, reason FROM authz_audit WHERE resource = 'identity:key' AND reason LIKE 'unknown_kind%'")
        .fetch_all(&h.pool).await.unwrap();
    assert_eq!(denied.len(), 3);
    assert!(denied
        .iter()
        .all(|(v, r)| v == "deny" && *r == format!("unknown_kind;instance={}", h.instance)));
    // Positive control: a KNOWN kind in the same session is applied.
    h.send_event(ACI_A, IdentityEventKind::KeyChanged as i32, "")
        .await;
    eventually("known kind applied", || async {
        matches!(h.identity_state(ACI_A).await, Some((_, true)))
    })
    .await;
}

#[tokio::test]
async fn identity_events_on_a_strong_scheme_instance_are_refused() {
    let strong = H::start("oidc_jwt").await;
    strong.link(ACI_A, "alice").await;
    strong
        .send_event(ACI_A, IdentityEventKind::KeyChanged as i32, "")
        .await;
    let weak = H::start("adapter_attested").await;
    weak.link(ACI_A, "alice").await;
    weak.send_event(ACI_A, IdentityEventKind::KeyChanged as i32, "")
        .await;
    eventually("the attested control is flagged", || async {
        matches!(weak.identity_state(ACI_A).await, Some((_, true)))
    })
    .await;
    settle_after_control(&strong).await;
    assert_eq!(
        strong.identity_state(ACI_A).await,
        Some((None, false)),
        "no state change on a strong scheme"
    );
    assert_eq!(
        strong.audit_reasons("identity:key").await,
        vec!["scheme_not_supported".to_string()]
    );
}

/// On a strong scheme a marker event is itself refused, so flush by waiting for the refusal row (it is written in order).
async fn settle_after_control(h: &H) {
    eventually("the refusal row", || async {
        !h.audit_reasons("identity:key").await.is_empty()
    })
    .await;
}

#[tokio::test]
async fn the_thirty_first_event_in_a_minute_is_ignored_with_one_audit_row() {
    let h = H::start("adapter_attested").await;
    for i in 0..40 {
        h.send_event(
            &format!("aci-flood-{i}"),
            IdentityEventKind::KeyChanged as i32,
            "",
        )
        .await;
    }
    eventually("30 applied and one limiter row", || async {
        let r = h.audit_reasons("identity:key").await;
        r.iter().filter(|x| x.starts_with("key_changed")).count() == 30
            && r.iter().filter(|x| *x == "event_rate_limited").count() == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let r = h.audit_reasons("identity:key").await;
    assert_eq!(
        r.iter().filter(|x| x.starts_with("key_changed")).count(),
        30,
        "events 31..40 are dropped"
    );
    assert_eq!(
        r.iter().filter(|x| *x == "event_rate_limited").count(),
        1,
        "ONE audit row per window, not one per dropped event"
    );
}

#[tokio::test]
async fn a_queued_message_whose_owner_turned_needs_relink_ends_coded_and_releases_the_slot() {
    use kubeclaw_coordinator::turn::control::TurnState;
    let (llm, mut started, release) = common::gated();
    let mut h = H::start_with("adapter_attested", llm, None).await;
    h.link(ACI_A, "alice").await;
    h.link(ACI_B, "bob").await;
    h.send(H::inb(ACI_A, "conv-q", "m1", "first")).await;
    assert_eq!(started.recv().await, Some(1), "m1 is running");
    h.send(H::inb(ACI_A, "conv-q", "m2", "second")).await;
    eventually("m2 is queued behind m1", || async {
        h.deps
            .turn_control
            .snapshot()
            .iter()
            .any(|t| t.state == TurnState::Queued)
    })
    .await;
    h.send_event(ACI_A, IdentityEventKind::KeyChanged as i32, "")
        .await;
    eventually("flagged while m2 waits", || async {
        matches!(h.identity_state(ACI_A).await, Some((_, true)))
    })
    .await;
    release.add_permits(1);
    let first = h.end().await;
    assert!(
        first.error.is_none(),
        "the RUNNING turn is not interrupted (risk 237): {first:?}"
    );
    let second = h.end().await;
    assert_eq!(
        second.error.as_ref().map(|e| e.code.as_str()),
        Some(IDENTITY_NEEDS_RELINK_CODE),
        "{second:?}"
    );
    assert!(
        started.try_recv().is_err(),
        "the queued message never reached the LLM"
    );
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM inbound_seen")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(seen, 1, "only m1's key remains: m2's queued key was released (#171)");
    // The slot was released: another identity's message in the SAME conversation runs.
    release.add_permits(1);
    h.send(H::inb(ACI_B, "conv-q", "m3", "third")).await;
    assert!(h.end().await.error.is_none(), "the slot is free");
}

/// Exhausts the per-instance limiter with 30 events for unlinked ids and waits until all are applied.
async fn exhaust_limiter(h: &H) {
    for i in 0..30 {
        h.send_event(
            &format!("aci-exhaust-{i}"),
            IdentityEventKind::KeyChanged as i32,
            "",
        )
        .await;
    }
    eventually("30 events applied", || async {
        h.audit_reasons("identity:key")
            .await
            .iter()
            .filter(|x| x.starts_with("key_changed"))
            .count()
            == 30
    })
    .await;
}

#[tokio::test]
async fn a_mismatch_with_the_limiter_exhausted_is_anonymous_and_not_persisted_but_persists_when_admitted(
) {
    // Positive control: limiter not exhausted -> the flag is persisted.
    let mut c = H::start("adapter_attested").await;
    let carol = c.link(ACI_A, "carol").await;
    sqlx::query("UPDATE identity SET fingerprint = 'fp-A' WHERE subject = $1")
        .bind(ACI_A)
        .execute(&c.pool)
        .await
        .unwrap();
    c.grant_tool(carol, "probe_tool").await;
    widen_attested_ceiling(&c.pool, "tool:probe_tool").await;
    c.send(with_fp(H::inb(ACI_A, "c1", "k1", "hi"), "fp-B"))
        .await;
    assert!(c.end().await.error.is_none());
    assert!(!c.tools_in_request(0).iter().any(|t| t == "probe_tool"));
    assert_eq!(
        c.identity_state(ACI_A).await,
        Some((Some("fp-A".into()), true)),
        "control: admitted -> flag persisted"
    );

    // Exhausted: still anonymous (never the linked principal), flag not persisted.
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    sqlx::query("UPDATE identity SET fingerprint = 'fp-A' WHERE subject = $1")
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    exhaust_limiter(&h).await;
    h.send(with_fp(H::inb(ACI_A, "c1", "k1", "hi"), "fp-B"))
        .await;
    assert!(h.end().await.error.is_none());
    assert!(
        !h.tools_in_request(0).iter().any(|t| t == "probe_tool"),
        "a limiter-declined mismatch is still anonymous"
    );
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("fp-A".into()), false)),
        "the flag was not persisted"
    );
}

#[tokio::test]
async fn a_row_flagged_before_the_fingerprint_check_is_anonymous_not_unprotected() {
    // The store-level race window (flag lands between resolve and lock) is covered in the store test; here the end state: a flagged
    // row never serves its linked principal, with a matching fingerprint too.
    let mut h = H::start("adapter_attested").await;
    let alice = h.link(ACI_A, "alice").await;
    h.grant_tool(alice, "probe_tool").await;
    widen_attested_ceiling(&h.pool, "tool:probe_tool").await;
    sqlx::query("UPDATE identity SET fingerprint = 'fp-A', needs_relink = true WHERE subject = $1")
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(with_fp(H::inb(ACI_A, "c1", "k1", "hi"), "fp-A"))
        .await;
    assert!(h.end().await.error.is_none());
    assert!(!h.tools_in_request(0).iter().any(|t| t == "probe_tool"));
}

use kubeclaw_coordinator::channel::{LINK_CODE_BURNED_CODE, LINK_CODE_REFUSED_CODE};
use kubeclaw_store::link_code;

async fn requester(h: &H, name: &str) -> Uuid {
    sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ($1, 'active') RETURNING id"#,
    )
    .bind(name)
    .fetch_one(&h.pool)
    .await
    .unwrap()
}
/// Issue a code for `target` exactly as the tool does (DB level), returning the DISPLAY form the user would type.
async fn code_for(h: &H, req: Uuid, target: &str) -> String {
    link_code::display_code(
        &link_code::issue(&h.pool, &h.instance, target, req, "web-e2e")
            .await
            .unwrap()
            .unwrap(),
    )
}
/// Grants `identity:link` to the requester through a role (no channel ceiling: step 1/2 re-check with channel None).
async fn may_link(h: &H, req: Uuid) {
    kubeclaw_test_support::fixtures::grant_role(&h.pool, "user", &req.to_string(), "identity:link")
        .await;
}
fn dm(native: &str, conv: &str, key: &str, text: &str) -> Inbound {
    H::inb(native, conv, key, text)
}

#[tokio::test]
async fn the_full_two_step_redemption_links_the_device_and_the_text_never_reaches_the_transcript_or_the_model(
) {
    for scheme in ["adapter_attested", "none"] {
        // every weak scheme
        let mut h = H::start(scheme).await;
        let req = requester(&h, "alice").await;
        may_link(&h, req).await;
        let code = code_for(&h, req, ACI_A).await;
        h.send(with_fp(
            dm(ACI_A, "dm-1", "m1", &format!("  {code}  ")),
            "fp-dev",
        ))
        .await;
        let prompt = h.end().await;
        assert!(prompt.error.is_none(), "{scheme}: {prompt:?}");
        assert_eq!(
            prompt.text,
            "This will link this device to account alice. Reply YES within 2 minutes to confirm."
        );
        assert!(
            !prompt.text.contains(&code[5..]),
            "the reply never echoes the code"
        );
        assert!(
            h.identity_state(ACI_A).await.is_none(),
            "nothing is linked before YES"
        );
        h.send(with_fp(dm(ACI_A, "dm-1", "m2", "yes"), "fp-dev"))
            .await;
        assert_eq!(h.end().await.text, "This account is now linked.");
        assert_eq!(
            h.identity_state(ACI_A).await,
            Some((Some("fp-dev".into()), false)),
            "linked, fingerprint pinned from the confirming Inbound"
        );
        // Neither message reached the transcript, the model or any audit row.
        assert_eq!(
            h.user_messages("dm-1").await,
            0,
            "{scheme}: the redemption text is absent from the history"
        );
        assert!(
            h.llm.as_ref().unwrap().requests().is_empty(),
            "{scheme}: the model never saw it"
        );
        let all: Vec<String> =
            sqlx::query_scalar("SELECT resource || ' ' || reason FROM authz_audit")
                .fetch_all(&h.pool)
                .await
                .unwrap();
        assert!(
            all.iter().all(|r| !r.contains(&code[5..])),
            "no audit row carries the code: {all:?}"
        );
        assert!(
            all.iter()
                .any(|r| r.contains("redeemed;") && r.contains("fingerprint=pinned;refresh=0")),
            "{all:?}"
        );
        // The next ordinary message is a normal turn from the now-linked principal (positive control that YES stopped being special).
        h.send(dm(ACI_A, "dm-1", "m3", "yes")).await;
        assert_eq!(h.end().await.text, "ok");
    }
}

#[tokio::test]
async fn a_shape_matching_junk_message_gets_no_reply_and_consumes_no_attempt() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    // Right shape, wrong code; right code, WRONG SENDER: both silent, both consume nothing.
    h.send(dm(ACI_A, "dm-1", "j1", "LINK-0000-0000-0000")).await;
    h.send(dm(ACI_B, "dm-2", "j2", &code)).await;
    h.expect_silence(Duration::from_millis(800)).await;
    let attempts: i16 = sqlx::query_scalar("SELECT attempts FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    // Positive control: the right sender with the right code still gets the prompt (the junk burned nothing).
    h.send(dm(ACI_A, "dm-1", "j3", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
}

#[tokio::test]
async fn a_matched_code_in_a_group_is_burned_before_any_prompt() {
    for kind in [
        ConversationKind::Group as i32,
        ConversationKind::Unspecified as i32,
        42,
    ] {
        let mut h = H::start("adapter_attested").await;
        let req = requester(&h, "alice").await;
        may_link(&h, req).await;
        let code = code_for(&h, req, ACI_A).await;
        let mut m = dm(ACI_A, "grp", "g1", &code);
        m.conversation_kind = kind;
        h.send(m).await;
        let e = h.end().await;
        assert_eq!(
            e.error.map(|x| x.code),
            Some(LINK_CODE_BURNED_CODE.to_string()),
            "kind {kind}"
        );
        h.send(dm(ACI_A, "dm-1", "g2", &code)).await;
        h.expect_silence(Duration::from_millis(500)).await; // burned: a later DM matches nothing => silent
    }
}

#[tokio::test]
async fn yes_without_a_pending_confirmation_is_ordinary_text_and_the_wrong_conversation_cannot_confirm(
) {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    h.send(dm(ACI_A, "dm-1", "y0", "YES")).await;
    assert_eq!(
        h.end().await.text,
        "ok",
        "YES with nothing pending reaches the model like any text"
    );
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "y1", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    h.send(dm(ACI_A, "dm-OTHER", "y2", "yes")).await; // another conversation: ordinary text, links nothing
    assert_eq!(h.end().await.text, "ok");
    assert!(h.identity_state(ACI_A).await.is_none());
    h.send(dm(ACI_A, "dm-1", "y3", "yes")).await; // control: the right conversation links
    assert_eq!(h.end().await.text, "This account is now linked.");
}

#[tokio::test]
async fn redelivery_of_the_code_and_of_yes_produces_no_second_reply() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "same-code", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    h.send(dm(ACI_A, "dm-1", "same-code", &code)).await; // at-least-once redelivery, same idempotency key
    h.expect_duplicate(Duration::from_millis(600)).await;
    h.send(dm(ACI_A, "dm-1", "same-yes", "YES")).await;
    assert_eq!(h.end().await.text, "This account is now linked.");
    h.send(dm(ACI_A, "dm-1", "same-yes", "YES")).await;
    h.expect_duplicate(Duration::from_millis(600)).await; // no spurious link_code_refused after a success
    assert_eq!(link_count(&h).await, 1);
}

async fn link_count(h: &H) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM identity WHERE provider = $1")
        .bind(h.provider())
        .fetch_one(&h.pool)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_already_linked_target_a_disabled_requester_and_a_missing_grant_are_refused_generically()
{
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    h.link(ACI_B, "bob").await; // ACI_B is already linked to someone
    let code = code_for(&h, req, ACI_B).await;
    h.send(dm(ACI_B, "dm-b", "r1", &code)).await;
    let e = h.end().await;
    assert_eq!(
        e.error.map(|x| x.code),
        Some(LINK_CODE_REFUSED_CODE.to_string()),
        "refused and burned BEFORE any prompt"
    );
    // A requester who lost identity:link between request and redemption.
    let carol = requester(&h, "carol").await; // never granted identity:link
    let code = code_for(&h, carol, ACI_A).await;
    h.send(dm(ACI_A, "dm-a", "r2", &code)).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(LINK_CODE_REFUSED_CODE.to_string()),
        "step 1 re-checks identity:link with channel None"
    );
    assert!(h.identity_state(ACI_A).await.is_none());
    // Control: an eligible requester links the same identity.
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-a", "r3", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = $1"#)
        .bind(req)
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(dm(ACI_A, "dm-a", "r4", "yes")).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(LINK_CODE_REFUSED_CODE.to_string()),
        "step 2 re-checks the requester"
    );
    assert!(
        h.identity_state(ACI_A).await.is_none(),
        "a disabled requester cannot have a code redeemed"
    );
}

#[tokio::test]
async fn a_flagged_identity_owned_by_the_requester_is_refreshed_by_redemption() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id, fingerprint, needs_relink) VALUES ($1, $2, $3, 'old', true)")
        .bind(h.provider()).bind(ACI_A).bind(req).execute(&h.pool).await.unwrap();
    let code = code_for(&h, req, ACI_A).await;
    h.send(with_fp(dm(ACI_A, "dm-1", "f1", &code), "new")).await;
    assert!(h.end().await.text.starts_with("This will link"));
    h.send(with_fp(dm(ACI_A, "dm-1", "f2", "YES"), "new")).await;
    assert_eq!(h.end().await.text, "This account is now linked.");
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("new".into()), false))
    );
    assert_eq!(
        link_count(&h).await,
        1,
        "refreshed in place, not duplicated"
    );
}

/// M8: a linked owner whose key changed (pinned fingerprint, then a mismatching one) is flagged by the fingerprint
/// check and then re-linked by redeeming a code: prompt, YES, needs_relink cleared, the new fingerprint pinned.
#[tokio::test]
async fn a_key_changed_owner_redeems_a_code_and_is_refreshed_with_the_new_fingerprint() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id, fingerprint, needs_relink) VALUES ($1, $2, $3, 'old', false)")
        .bind(h.provider()).bind(ACI_A).bind(req).execute(&h.pool).await.unwrap();
    let code = code_for(&h, req, ACI_A).await;
    // The code message itself carries the mismatching fingerprint: flagged first, then the redemption path runs.
    h.send(with_fp(dm(ACI_A, "dm-1", "k1", &code), "new")).await;
    assert!(h.end().await.text.starts_with("This will link"));
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("old".into()), true)),
        "flagged by the fingerprint check, old pin kept until confirmation"
    );
    h.send(with_fp(dm(ACI_A, "dm-1", "k2", "YES"), "new")).await;
    assert_eq!(h.end().await.text, "This account is now linked.");
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("new".into()), false))
    );
    assert_eq!(link_count(&h).await, 1, "refresh=1, not a second link");
}

/// M3: step 2 requires a DIRECT conversation; a non-DIRECT YES never confirms (and the pending prompt survives).
#[tokio::test]
async fn a_yes_from_a_non_direct_conversation_never_confirms() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "n1", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    let mut g = dm(ACI_A, "dm-1", "n2", "YES");
    g.conversation_kind = ConversationKind::Group as i32;
    h.send(g).await;
    h.expect_silence(Duration::from_millis(800)).await;
    assert!(
        h.identity_state(ACI_A).await.is_none(),
        "a group YES must not link"
    );
    h.send(dm(ACI_A, "dm-1", "n3", "YES")).await; // control: the DIRECT YES links
    assert_eq!(h.end().await.text, "This account is now linked.");
}

#[tokio::test]
async fn an_adapter_that_never_sends_conversation_kind_cannot_redeem_on_none_either() {
    let mut h = H::start("none").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    let mut m = dm(ACI_A, "dm-1", "u1", &code);
    m.conversation_kind = 0; // an un-upgraded adapter
    h.send(m).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(LINK_CODE_BURNED_CODE.to_string())
    );
}

use kubeclaw_coordinator::identity_link::LinkDeviceBuiltin;
use kubeclaw_coordinator::turn::tools::{BuiltinTool, CallMeta};

async fn call_tool(
    h: &H,
    channel_instance: &str,
    principal: Uuid,
    args: serde_json::Value,
) -> anyhow::Result<serde_json::Value> {
    let mut ctx = common::turn_ctx(
        &h.pool,
        kubeclaw_store::PrincipalId(principal),
        channel_instance,
        "web-conv",
    )
    .await;
    // The tool itself refuses anything but a direct inbound turn; the approval is the turn loop's.
    ctx.origin = kubeclaw_coordinator::secrets::resolve::TurnOrigin::direct();
    LinkDeviceBuiltin::new(h.pool.clone(), h.deps.policy.clone())
        .call(&ctx, args, CallMeta { group_size: 1 })
        .await
}
const REFUSAL: &str = "this device identity cannot be linked";

async fn strong_channel(h: &H, id: &str) {
    sqlx::query("INSERT INTO channel_manifest (type, image, credential_mode, verification, features) VALUES ($1, $2, 'brokered', 'oidc_jwt', '{}'::jsonb)")
        .bind(format!("{id}-type")).bind(format!("registry.example/web@sha256:{}", "0".repeat(64))).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO channel_instance (id, type, config, credential_ref) VALUES ($1, $2, '{}'::jsonb, NULL)")
        .bind(id).bind(format!("{id}-type")).execute(&h.pool).await.unwrap();
}

/// A user holding `identity:link` on the user AND on the strong channel's ceiling (the request tool applies the CALLING channel's ceiling).
async fn eligible_requester(h: &H, name: &str, strong: &str) -> Uuid {
    let u = requester(h, name).await;
    kubeclaw_test_support::fixtures::grant_role(&h.pool, "user", &u.to_string(), "identity:link")
        .await;
    kubeclaw_test_support::fixtures::grant_role(
        &h.pool,
        "channel_instance",
        strong,
        "identity:link",
    )
    .await;
    u
}

fn args(weak: &str, native: &str) -> serde_json::Value {
    serde_json::json!({"channel_instance": weak, "native_identity": native})
}

#[tokio::test]
async fn link_device_refuses_a_malformed_declared_identity() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    let weak = h.instance.clone();
    for (label, a) in [
        ("pre-namespaced", args(&weak, "channel:x/y")),
        ("unknown instance", args("no-such-instance", ACI_A)),
        ("strong target instance", args("web-1", ACI_A)),
    ] {
        let e = call_tool(&h, "web-1", req, a).await.expect_err(label);
        assert_eq!(
            e.to_string(),
            REFUSAL,
            "{label}: one generic message for every refusal"
        );
    }
    // A value the approval card could not show as it is is refused before the generic checks, with its own text.
    for (label, native) in [("empty", String::new()), ("257 chars", "a".repeat(257)), ("control character", "a\nb".to_string())] {
        let e = call_tool(&h, "web-1", req, args(&weak, &native)).await.expect_err(label);
        assert_eq!(e.to_string(), kubeclaw_coordinator::identity_link::IDENTITY_NOT_PLAIN_REFUSAL, "{label}");
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no refusal issued a code");
    // Positive control: a well-formed declaration is issued a code shaped LINK-XXXX-XXXX-XXXX, the identity is echoed, one row exists.
    let ok = call_tool(&h, "web-1", req, args(&weak, ACI_A))
        .await
        .expect("a valid request is accepted");
    let code = ok["code"].as_str().unwrap();
    assert!(
        kubeclaw_store::link_code::normalise_code(code).is_some(),
        "{code}"
    );
    assert_eq!(ok["native_identity"], ACI_A);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
    // The audit row names the instance and a truncated hash, never the code.
    let audit = h.audit_reasons("identity:link").await;
    assert!(
        audit
            .iter()
            .any(|r| r.starts_with(&format!("code_issued;instance={weak};target_hash="))),
        "{audit:?}"
    );
    assert!(audit.iter().all(|r| !r.contains(&code[5..])), "{audit:?}");
}

#[tokio::test]
async fn link_device_refuses_an_already_linked_identity_with_the_same_message_as_a_malformed_one() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    h.link(ACI_B, "bob").await; // ACI_B is already linked to someone else
    let linked = call_tool(&h, "web-1", req, args(&h.instance, ACI_B))
        .await
        .expect_err("already linked");
    let malformed = call_tool(&h, "web-1", req, args(&h.instance, "channel:x/y"))
        .await
        .expect_err("malformed");
    assert_eq!(
        linked.to_string(),
        malformed.to_string(),
        "byte-identical: no link-state oracle"
    );
    assert_eq!(linked.to_string(), REFUSAL);
    // Positive control: a free identity is issued a code.
    assert!(call_tool(&h, "web-1", req, args(&h.instance, ACI_A))
        .await
        .is_ok());
}

#[tokio::test]
async fn link_device_refuses_the_fourth_live_code_and_the_sixth_in_an_hour() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    for i in 0..3 {
        call_tool(
            &h,
            "web-1",
            req,
            args(&h.instance, &format!("aci-live-{i}")),
        )
        .await
        .expect("under the live cap");
    }
    let fourth = call_tool(&h, "web-1", req, args(&h.instance, "aci-live-3"))
        .await
        .expect_err("fourth live code");
    assert_eq!(
        fourth.to_string(),
        "too many link codes; wait and try again"
    );
    // Free the live cap (control: it clears), spend the hourly budget (5 retained rows), and the sixth is refused with the same text.
    sqlx::query("UPDATE link_code SET used_at = now()")
        .execute(&h.pool)
        .await
        .unwrap();
    for i in 0..2 {
        call_tool(
            &h,
            "web-1",
            req,
            args(&h.instance, &format!("aci-hour-{i}")),
        )
        .await
        .expect("still within 5 per hour");
    }
    sqlx::query("UPDATE link_code SET used_at = now()")
        .execute(&h.pool)
        .await
        .unwrap();
    let sixth = call_tool(&h, "web-1", req, args(&h.instance, "aci-hour-9"))
        .await
        .expect_err("sixth in the hour");
    assert_eq!(sixth.to_string(), "too many link codes; wait and try again");
}

async fn audit_count(h: &H, reason_prefix: &str) -> usize {
    h.audit_reasons("identity:link")
        .await
        .iter()
        .filter(|r| r.starts_with(reason_prefix))
        .count()
}

#[tokio::test]
async fn link_device_is_refused_on_a_weak_channel() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    kubeclaw_test_support::fixtures::grant_role(
        &h.pool,
        "channel_instance",
        &h.instance,
        "identity:link",
    )
    .await;
    let weak = h.instance.clone();
    call_tool(&h, &weak, req, args(&weak, ACI_A))
        .await
        .expect_err("the calling channel is itself weak");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0, "no code issued from a weak channel");
    assert_eq!(audit_count(&h, "request_refused;weak_channel").await, 1);
    call_tool(&h, "web-1", req, args(&weak, ACI_A))
        .await
        .expect("control: the same request from the strong channel succeeds");
}

#[tokio::test]
async fn link_device_requires_the_identity_link_grant() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = requester(&h, "rita").await; // no identity:link
    call_tool(&h, "web-1", req, args(&h.instance, ACI_A))
        .await
        .expect_err("no grant");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(audit_count(&h, "request_refused;not_permitted").await, 1);
    // Held by the user but NOT by the calling channel's ceiling: still refused.
    kubeclaw_test_support::fixtures::grant_role(&h.pool, "user", &req.to_string(), "identity:link")
        .await;
    call_tool(&h, "web-1", req, args(&h.instance, ACI_A))
        .await
        .expect_err("the calling channel's ceiling applies");
    kubeclaw_test_support::fixtures::grant_role(
        &h.pool,
        "channel_instance",
        "web-1",
        "identity:link",
    )
    .await;
    call_tool(&h, "web-1", req, args(&h.instance, ACI_A))
        .await
        .expect("control: both halves granted");
}

#[tokio::test]
async fn link_device_may_refresh_the_requesters_own_flagged_identity_but_not_anothers() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    let other = h.link(ACI_B, "bob").await;
    sqlx::query("UPDATE identity SET needs_relink = true WHERE subject = $1")
        .bind(ACI_B)
        .execute(&h.pool)
        .await
        .unwrap();
    call_tool(&h, "web-1", req, args(&h.instance, ACI_B))
        .await
        .expect_err("someone else's flagged row is not refreshable");
    sqlx::query("UPDATE identity SET user_id = $1 WHERE subject = $2")
        .bind(req)
        .bind(ACI_B)
        .execute(&h.pool)
        .await
        .unwrap();
    call_tool(&h, "web-1", req, args(&h.instance, ACI_B))
        .await
        .expect("the requester's own flagged row is refreshable");
    let _ = other;
}

/// The hash itself binds the declared target (not only the `target_native_identity` column): a row that names ACI_B but holds the hash
/// computed for ACI_A does not redeem for ACI_B, even with the right code text.
#[tokio::test]
async fn the_stored_hash_binds_the_declared_target_independently_of_the_row_column() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    sqlx::query("UPDATE link_code SET target_native_identity = $1")
        .bind(ACI_B)
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(dm(ACI_B, "dm-b", "hb1", &code)).await;
    h.expect_silence(Duration::from_millis(800)).await;
    // Control: restore the column and the true target redeems.
    sqlx::query("UPDATE link_code SET target_native_identity = $1")
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(dm(ACI_A, "dm-a", "hb2", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
}

async fn audit_rows(h: &H, resource: &str) -> Vec<(Option<Uuid>, String)> {
    sqlx::query_as("SELECT principal, reason FROM authz_audit WHERE resource = $1 ORDER BY id")
        .bind(resource)
        .fetch_all(&h.pool)
        .await
        .unwrap()
}

fn has(rows: &[(Option<Uuid>, String)], who: Option<Uuid>, prefix: &str) -> bool {
    rows.iter()
        .any(|(p, r)| r.starts_with(prefix) && (who.is_none() || *p == who))
}

#[tokio::test]
async fn the_refresh_clear_is_audited_on_identity_key_and_every_outcome_has_its_audit_string() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let inst = h.instance.clone();
    // Prompt + refresh redemption (flagged row owned by the requester).
    sqlx::query("INSERT INTO identity (provider, subject, user_id, fingerprint, needs_relink) VALUES ($1, $2, $3, 'old', true)")
        .bind(h.provider()).bind(ACI_A).bind(req).execute(&h.pool).await.unwrap();
    let code = code_for(&h, req, ACI_A).await;
    h.send(with_fp(dm(ACI_A, "dm-1", "a1", &code), "new")).await;
    h.end().await;
    h.send(with_fp(dm(ACI_A, "dm-1", "a2", "YES"), "new")).await;
    h.end().await;
    let link = audit_rows(&h, "identity:link").await;
    let target = kubeclaw_store::link_code::target_hash8(ACI_A);
    assert!(
        has(
            &link,
            Some(req),
            &format!("consent_prompted;instance={inst};target_hash={target}")
        ),
        "{link:?}"
    );
    assert!(
        has(
            &link,
            Some(req),
            &format!("redeemed;instance={inst};fingerprint=pinned;refresh=1")
        ),
        "{link:?}"
    );
    assert!(
        !link
            .iter()
            .any(|(_, r)| r.starts_with("needs_relink_cleared")),
        "the clear is not on identity:link: {link:?}"
    );
    let key = audit_rows(&h, "identity:key").await;
    assert!(
        has(
            &key,
            Some(req),
            &format!("needs_relink_cleared;via=code;instance={inst}")
        ),
        "{key:?}"
    );
    // Burned in a group.
    let code = code_for(&h, req, ACI_B).await;
    let mut m = dm(ACI_B, "grp", "g1", &code);
    m.conversation_kind = ConversationKind::Group as i32;
    h.send(m).await;
    h.end().await;
    // Burned already-linked (someone else owns ACI_B now).
    let other = requester(&h, "bob").await;
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(h.provider())
        .bind(ACI_B)
        .bind(other)
        .execute(&h.pool)
        .await
        .unwrap();
    let code = code_for(&h, req, ACI_B).await;
    h.send(dm(ACI_B, "dm-b", "b1", &code)).await;
    h.end().await;
    // Ineligible requester at step 1.
    let carol = requester(&h, "carol").await;
    let code = code_for(&h, carol, "aci-c").await;
    h.send(dm("aci-c", "dm-c", "c1", &code)).await;
    h.end().await;
    let link = audit_rows(&h, "identity:link").await;
    assert!(has(&link, Some(req), "burned;reason=group"), "{link:?}");
    assert!(
        has(&link, Some(req), "burned;reason=already_linked"),
        "{link:?}"
    );
    assert!(
        has(
            &link,
            Some(carol),
            &format!("redemption_refused;instance={inst}")
        ),
        "{link:?}"
    );
}

/// A trigger on `inbound_seen` (written in the sequenced section, after prepare saw the prompt fresh) ages the pending code by 5 minutes:
/// the YES was intercepted, but by the time it is confirmed the window has lapsed.
#[tokio::test]
async fn a_yes_that_lapses_between_interception_and_confirmation_is_silent_audited_once_with_the_requester_and_burns_the_code(
) {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "l1", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    sqlx::raw_sql(
        "CREATE FUNCTION age_pending() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
           UPDATE link_code SET matched_at = matched_at - interval '300 seconds' WHERE matched_at IS NOT NULL AND used_at IS NULL; RETURN NULL; END $$; \
         CREATE TRIGGER age_pending AFTER INSERT ON inbound_seen FOR EACH ROW EXECUTE FUNCTION age_pending();",
    )
    .execute(&h.pool).await.unwrap();
    h.send(dm(ACI_A, "dm-1", "l2", "YES")).await;
    h.expect_silence(Duration::from_millis(1000)).await;
    assert!(
        h.identity_state(ACI_A).await.is_none(),
        "a lapsed consent links nothing"
    );
    let used: bool = sqlx::query_scalar("SELECT used_at IS NOT NULL FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(used, "the lapsed code is burned");
    let link = audit_rows(&h, "identity:link").await;
    let n = link
        .iter()
        .filter(|(p, r)| {
            *p == Some(req) && r.starts_with(&format!("consent_lapsed;instance={}", h.instance))
        })
        .count();
    assert_eq!(n, 1, "{link:?}");
}

#[tokio::test]
async fn two_concurrent_yes_messages_link_once_and_reply_once() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "k1", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    h.send(dm(ACI_A, "dm-1", "k2", "YES")).await;
    h.send(dm(ACI_A, "dm-1", "k3", "YES")).await;
    // Timing-tolerant: the second YES is silent (intercepted, lost the race) or an ordinary turn (its prepare ran after the first commit).
    let mut texts = vec![h.end().await.text];
    while let Ok(e) = tokio::time::timeout(Duration::from_millis(1500), h.end()).await {
        texts.push(e.text);
    }
    assert_eq!(
        texts
            .iter()
            .filter(|t| *t == "This account is now linked.")
            .count(),
        1,
        "{texts:?}"
    );
    assert!(
        texts
            .iter()
            .all(|t| t == "This account is now linked." || t == "ok"),
        "{texts:?}"
    );
    assert_eq!(link_count(&h).await, 1);
    let link = audit_rows(&h, "identity:link").await;
    assert!(
        !link.iter().any(|(_, r)| r.starts_with("consent_lapsed")),
        "the losing YES is not a lapse: {link:?}"
    );
}

#[tokio::test]
async fn a_requester_who_lost_the_grant_or_a_target_linked_meanwhile_is_refused_at_step_two_and_the_code_is_burned(
) {
    for scenario in ["grant_revoked", "target_linked_meanwhile"] {
        let mut h = H::start("adapter_attested").await;
        let req = requester(&h, "alice").await;
        may_link(&h, req).await;
        let code = code_for(&h, req, ACI_A).await;
        h.send(dm(ACI_A, "dm-1", "s1", &code)).await;
        assert!(
            h.end().await.text.starts_with("This will link"),
            "{scenario}"
        );
        if scenario == "grant_revoked" {
            sqlx::query("DELETE FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1")
                .bind(req.to_string())
                .execute(&h.pool)
                .await
                .unwrap();
        } else {
            let other = requester(&h, "bob").await;
            sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
                .bind(h.provider())
                .bind(ACI_A)
                .bind(other)
                .execute(&h.pool)
                .await
                .unwrap();
        }
        h.send(dm(ACI_A, "dm-1", "s2", "YES")).await;
        assert_eq!(
            h.end().await.error.map(|x| x.code),
            Some(LINK_CODE_REFUSED_CODE.to_string()),
            "{scenario}"
        );
        if scenario == "grant_revoked" {
            assert!(h.identity_state(ACI_A).await.is_none(), "nothing linked");
        }
        let used: bool = sqlx::query_scalar("SELECT used_at IS NOT NULL FROM link_code")
            .fetch_one(&h.pool)
            .await
            .unwrap();
        assert!(used, "{scenario}: no lingering matched code");
        // Nothing pending any more: YES is ordinary text.
        h.send(dm(ACI_A, "dm-1", "s3", "YES")).await;
        assert_eq!(h.end().await.text, "ok", "{scenario}");
    }
    // Positive control: with the grant intact the same flow links.
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "p1", &code)).await;
    h.end().await;
    h.send(dm(ACI_A, "dm-1", "p2", "YES")).await;
    assert_eq!(h.end().await.text, "This account is now linked.");
}

#[tokio::test]
async fn the_cap_refusal_is_the_same_for_a_linked_and_an_unlinked_target() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    h.link(ACI_B, "bob").await;
    // Control: under the cap a linked target gets the generic refusal.
    assert_eq!(
        call_tool(&h, "web-1", req, args(&h.instance, ACI_B))
            .await
            .unwrap_err()
            .to_string(),
        REFUSAL
    );
    for i in 0..3 {
        call_tool(&h, "web-1", req, args(&h.instance, &format!("aci-cap-{i}")))
            .await
            .unwrap();
    }
    let linked = call_tool(&h, "web-1", req, args(&h.instance, ACI_B))
        .await
        .unwrap_err()
        .to_string();
    let free = call_tool(&h, "web-1", req, args(&h.instance, "aci-free"))
        .await
        .unwrap_err()
        .to_string();
    assert_eq!(linked, "too many link codes; wait and try again");
    assert_eq!(
        linked, free,
        "at the cap, linked and unlinked are indistinguishable"
    );
}

#[tokio::test]
async fn link_device_refuses_a_service_principal() {
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, kind) VALUES ('svc:bot', 'service') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    kubeclaw_test_support::fixtures::grant_role(&h.pool, "user", &svc.to_string(), "identity:link")
        .await;
    kubeclaw_test_support::fixtures::grant_role(
        &h.pool,
        "channel_instance",
        "web-1",
        "identity:link",
    )
    .await;
    let e = call_tool(&h, "web-1", svc, args(&h.instance, ACI_A))
        .await
        .unwrap_err();
    assert_eq!(e.to_string(), "not permitted");
    assert!(e.downcast_ref::<kubeclaw_coordinator::turn::tools::ToolError>().is_some(), "marked user-facing");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(rows, 0);
    assert_eq!(audit_count(&h, "request_refused;not_permitted").await, 1);
}

#[tokio::test]
async fn the_sweep_audits_consent_lapsed_once_per_unanswered_prompt() {
    let mut h = H::start("adapter_attested").await;
    let req = requester(&h, "alice").await;
    may_link(&h, req).await;
    let code = code_for(&h, req, ACI_A).await;
    h.send(dm(ACI_A, "dm-1", "w1", &code)).await;
    assert!(h.end().await.text.starts_with("This will link"));
    let count = |h: &H| {
        let pool = h.pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT count(*) FROM authz_audit WHERE resource = 'identity:link' AND reason LIKE 'consent_lapsed;%'")
                .fetch_one(&pool).await.unwrap()
        }
    };
    assert_eq!(
        kubeclaw_coordinator::identity_link::sweep_lapsed(&h.pool)
            .await
            .unwrap(),
        0,
        "a fresh prompt is not lapsed"
    );
    sqlx::query("UPDATE link_code SET matched_at = now() - interval '121 seconds'")
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        kubeclaw_coordinator::identity_link::sweep_lapsed(&h.pool)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        kubeclaw_coordinator::identity_link::sweep_lapsed(&h.pool)
            .await
            .unwrap(),
        0,
        "once per code"
    );
    let rows = audit_rows(&h, "identity:link").await;
    assert!(
        has(
            &rows,
            Some(req),
            &format!("consent_lapsed;instance={}", h.instance)
        ),
        "{rows:?}"
    );
    assert_eq!(count(&h).await, 1);
}

use kubeclaw_coordinator::channel::GROUP_TOOLS_DISABLED_CODE;

#[tokio::test]
async fn a_group_message_on_an_attested_instance_ends_group_tools_disabled_before_any_quota_or_dedupe_effect(
) {
    let mut h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    sqlx::query("DELETE FROM quota_bucket")
        .execute(&h.pool)
        .await
        .unwrap();
    for kind in [
        ConversationKind::Group as i32,
        ConversationKind::Unspecified as i32,
        7,
        -1,
    ] {
        let mut m = H::inb(ACI_A, "grp", &format!("g{kind}"), "hi");
        m.conversation_kind = kind;
        h.send(m).await;
        let e = h.end().await;
        assert_eq!(
            e.error.map(|x| x.code),
            Some(GROUP_TOOLS_DISABLED_CODE.to_string()),
            "kind {kind}"
        );
    }
    assert_eq!(h.user_messages("grp").await, 0, "no turn ran");
    // Accepted effect (ruling 15): the gate runs after verify_inbound, so a fingerprinted group message still pins the sender's key.
    let mut with_key = H::inb(ACI_A, "grp", "g-fp", "hi");
    with_key.conversation_kind = ConversationKind::Group as i32;
    with_key.attested_fingerprint = "fp-from-group".into();
    h.send(with_key).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(GROUP_TOOLS_DISABLED_CODE.to_string())
    );
    assert_eq!(
        h.identity_state(ACI_A).await,
        Some((Some("fp-from-group".into()), false)),
        "ruling 15"
    );
    let seen: i64 = sqlx::query_scalar("SELECT count(*) FROM inbound_seen")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(seen, 0, "no dedupe row: the refusal precedes record_seen");
    // Positive control: the same sender, the same instance, DIRECT proceeds (a linked principal needs no bucket).
    h.send(H::inb(ACI_A, "dm", "d1", "hi")).await;
    assert!(h.end().await.error.is_none());
}

#[tokio::test]
async fn a_cancel_in_a_group_is_refused_and_none_instances_are_unaffected() {
    let mut h = H::start("adapter_attested").await;
    let mut c = H::inb(ACI_A, "grp", "c1", "");
    c.control = kubeclaw_proto::channel::Control::Cancel as i32;
    c.conversation_kind = ConversationKind::Group as i32;
    h.send(c).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(GROUP_TOOLS_DISABLED_CODE.to_string())
    );
    let mut none = H::start("none").await;
    let mut m = H::inb(ACI_A, "grp", "n1", "hi");
    m.conversation_kind = ConversationKind::Group as i32;
    none.send(m).await;
    assert!(
        none.end().await.error.is_none(),
        "a none instance's group message is processed exactly as before"
    );
}

/// Spec 5.1, admit -> turn: a DIRECT Inbound makes a DIRECT turn. The harness's `ServiceContext` has no broker origin, so a
/// per-user service that PASSES the DIRECT gate fails later with "not available" (it cannot be pointed at), while a non-DIRECT turn
/// would be refused earlier with "needs a direct conversation": the message tells the two apart. (An attested channel refuses
/// non-DIRECT conversations before admit, so the negative half of the wiring is the pure `origin_for_conversation_kind` unit test and
/// the scheduler / dispatch tests in `service_dispatch.rs`.)
#[tokio::test]
async fn a_direct_inbound_reaches_the_turn_as_a_direct_origin() {
    use kubeclaw_coordinator::llm::StreamEvent;
    let call = vec![
        StreamEvent::ToolCall {
            id: "c1".into(),
            name: "crm_lookup".into(),
            arguments: serde_json::json!({}),
        },
        StreamEvent::End {
            stop_reason: "tool_use".into(),
        },
    ];
    let end = vec![
        StreamEvent::TextDelta("done".into()),
        StreamEvent::End {
            stop_reason: "end_turn".into(),
        },
    ];
    let llm = Arc::new(FakeLlm::scripted(vec![call, end]));
    let mut h = H::start_with("adapter_attested", llm.clone(), Some(llm.clone())).await;
    let alice = h.link(ACI_A, "alice").await;
    sqlx::query("INSERT INTO tool_manifest (name, image, description, args_json_schema, credentials, resources, timeout_seconds, needs_workspace) VALUES ('crm_lookup', $1, 'd', '{}'::jsonb, '{crm}', '{}'::jsonb, 30, false)")
        .bind(format!("registry.example/crm_lookup@sha256:{}", "0".repeat(64)))
        .execute(&h.pool).await.unwrap();
    let tmpl = Uuid::new_v4();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, shared_secret, status, created_by, created_at, updated_at) VALUES ($1, 'crm', NULL, 'per_user', 'api.acme.test', 443, '', '{\"type\":\"bearer\"}'::jsonb, NULL, 'active', 'test', now(), now())")
        .bind(tmpl).execute(&h.pool).await.unwrap();
    sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, external_ref, version, updated_at, updated_by) VALUES ($1, $2, 'managed', NULL, 1, now(), 'test')")
        .bind(alice).bind(tmpl.to_string()).execute(&h.pool).await.unwrap();
    h.grant_tool(alice, "crm_lookup").await;
    h.grant_tool_resource(alice, "credential:crm").await;
    widen_attested_ceiling(&h.pool, "tool:crm_lookup").await;
    widen_attested_ceiling(&h.pool, "credential:crm").await;

    h.send(H::inb(ACI_A, "c-direct", "k1", "look it up")).await;
    assert!(h.end().await.error.is_none());
    let reqs = llm.requests();
    let result = reqs[1]
        .messages
        .iter()
        .flat_map(|m| m.content.as_array().into_iter().flatten())
        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == "c1")
        .expect("the tool result reached the model")["content"]
        .to_string();
    assert!(
        result.contains("crm is not available") && !result.contains("needs a direct conversation"),
        "a DIRECT inbound passed the DIRECT gate: {result}"
    );
}

/// S1.0: a disabled attested principal is refused and the model never runs.
#[tokio::test]
async fn a_disabled_attested_principal_is_refused() {
    let mut h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    h.send(H::inb(ACI_A, "c1", "k1", "hi")).await;
    assert!(h.end().await.error.is_none(), "control: a linked, active sender is served");
    let after_control = h.llm.as_ref().expect("a FakeLlm harness").requests().len();
    sqlx::query(r#"UPDATE "user" SET status = 'disabled' WHERE id = (SELECT user_id FROM identity WHERE subject = $1)"#)
        .bind(ACI_A)
        .execute(&h.pool)
        .await
        .unwrap();
    h.send(H::inb(ACI_A, "c1", "k2", "hi again")).await;
    let end = h.end().await;
    let refusal = end.error.as_ref().expect("a disabled principal must be refused");
    assert_eq!(refusal.code, "turn_error", "run_turn_body's PrincipalDisabled refusal code");
    assert_eq!(refusal.message, kubeclaw_coordinator::quota::ANONYMOUS_DENIED_MESSAGE);
    assert!(end.text.is_empty(), "the model must not have run");
    assert_eq!(
        h.llm.as_ref().unwrap().requests().len(),
        after_control,
        "the model saw nothing beyond the control turn"
    );
}

async fn set_group_policy(h: &H, policy: &str) {
    sqlx::query("UPDATE channel_instance SET group_policy = $2 WHERE id = $1")
        .bind(&h.instance)
        .bind(policy)
        .execute(&h.pool)
        .await
        .unwrap();
}

fn grp(native: &str, conv: &str, key: &str, text: &str) -> Inbound {
    let mut m = H::inb(native, conv, key, text);
    m.conversation_kind = ConversationKind::Group as i32;
    m
}

#[tokio::test]
async fn members_policy_admits_group_turns_with_each_senders_own_tools() {
    // Four group turns in one conversation, each = a tool call then a closing text (2 LLM requests per turn):
    // A->alice_tool, A->bob_tool, B->bob_tool, B->alice_tool.
    let mut script = Vec::new();
    for (id, tool) in [
        ("ca1", "alice_tool"),
        ("ca2", "bob_tool"),
        ("cb1", "bob_tool"),
        ("cb2", "alice_tool"),
    ] {
        script.push(common::tool_call(id, tool, serde_json::json!({})));
        script.push(common::done());
    }
    let llm = Arc::new(FakeLlm::scripted(script));
    let mut h = H::start_with("adapter_attested", llm.clone(), Some(llm.clone())).await;
    set_group_policy(&h, "members").await;
    let alice = h.link(ACI_A, "alice").await;
    let bob = h.link(ACI_B, "bob").await;
    h.grant_tool(alice, "alice_tool").await;
    h.grant_tool(bob, "bob_tool").await;
    widen_attested_ceiling(&h.pool, "tool:alice_tool").await;
    widen_attested_ceiling(&h.pool, "tool:bob_tool").await;
    for (native, key) in [(ACI_A, "a1"), (ACI_A, "a2"), (ACI_B, "b1"), (ACI_B, "b2")] {
        h.send(grp(native, "grp", key, "hi")).await;
        assert!(h.end().await.error.is_none());
    }
    let (t0, t4) = (h.tools_in_request(0), h.tools_in_request(4));
    assert!(t0.iter().any(|t| t == "alice_tool"), "{t0:?}");
    assert!(!t0.iter().any(|t| t == "bob_tool"), "{t0:?}");
    assert!(t4.iter().any(|t| t == "bob_tool"), "{t4:?}");
    assert!(!t4.iter().any(|t| t == "alice_tool"), "{t4:?}");
    assert_eq!(h.user_messages("grp").await, 4);
    // Call-time: the result answering each call is in the follow-up request (1, 3, 5, 7).
    let reqs = llm.requests();
    let unknown = |req: usize, id: &str, tool: &str| {
        common::result_text(&reqs[req], id).contains(&format!("unknown tool {tool}"))
    };
    assert!(!unknown(1, "ca1", "alice_tool"), "A's own tool dispatches for A");
    assert!(unknown(3, "ca2", "bob_tool"), "B's tool is unknown to A");
    assert!(!unknown(5, "cb1", "bob_tool"), "B's own tool dispatches for B");
    assert!(unknown(7, "cb2", "alice_tool"), "A's tool is unknown to B");
}

#[tokio::test]
async fn dm_only_default_still_refuses_a_group_message() {
    let mut h = H::start("adapter_attested").await;
    h.link(ACI_A, "alice").await;
    h.send(grp(ACI_A, "grp", "g1", "hi")).await;
    assert_eq!(
        h.end().await.error.map(|x| x.code),
        Some(GROUP_TOOLS_DISABLED_CODE.to_string())
    );
}

#[tokio::test]
async fn members_policy_still_refuses_unspecified_and_unknown_kinds() {
    let mut h = H::start("adapter_attested").await;
    set_group_policy(&h, "members").await;
    h.link(ACI_A, "alice").await;
    for kind in [ConversationKind::Unspecified as i32, 99] {
        let mut m = H::inb(ACI_A, "grp", &format!("k{kind}"), "hi");
        m.conversation_kind = kind;
        h.send(m).await;
        assert_eq!(
            h.end().await.error.map(|x| x.code),
            Some(GROUP_TOOLS_DISABLED_CODE.to_string()),
            "kind {kind}"
        );
    }
    assert_eq!(h.user_messages("grp").await, 0);
}

#[tokio::test]
async fn members_policy_honours_a_cancel_from_a_group() {
    let mut h = H::start("adapter_attested").await;
    set_group_policy(&h, "members").await;
    let mut c = grp(ACI_A, "grp", "cancel-1", "");
    c.control = kubeclaw_proto::channel::Control::Cancel as i32;
    h.send(c).await;
    assert_eq!(
        h.end().await.error.map(|e| e.code),
        Some(NOTHING_TO_CANCEL_CODE.to_string())
    );
}

#[tokio::test]
async fn a_queued_group_message_ends_coded_when_the_policy_flips_back_before_the_slot_frees() {
    use kubeclaw_coordinator::turn::control::TurnState;
    let (llm, mut started, release) = common::gated();
    let mut h = H::start_with("adapter_attested", llm, None).await;
    set_group_policy(&h, "members").await;
    h.link(ACI_A, "alice").await;
    h.send(grp(ACI_A, "conv-q", "m1", "first")).await;
    assert_eq!(started.recv().await, Some(1), "m1 is running");
    h.send(grp(ACI_A, "conv-q", "m2", "second")).await;
    eventually("m2 is queued behind m1", || async {
        h.deps
            .turn_control
            .snapshot()
            .iter()
            .any(|t| t.state == TurnState::Queued)
    })
    .await;
    set_group_policy(&h, "dm_only").await;
    release.add_permits(1);
    assert!(h.end().await.error.is_none(), "the running turn completes");
    let second = h.end().await;
    assert_eq!(
        second.error.as_ref().map(|e| e.code.as_str()),
        Some(GROUP_TOOLS_DISABLED_CODE),
        "{second:?}"
    );
    assert!(started.try_recv().is_err(), "m2 never reached the LLM");
    release.add_permits(1);
    h.send(H::inb(ACI_A, "conv-q", "m3", "third")).await;
    assert!(h.end().await.error.is_none(), "the slot is free");
}

#[tokio::test]
async fn a_queued_group_message_runs_when_the_type_stops_being_attested_before_the_slot_frees() {
    use kubeclaw_coordinator::turn::control::TurnState;
    let (llm, mut started, release) = common::gated();
    let mut h = H::start_with("adapter_attested", llm, None).await;
    set_group_policy(&h, "members").await;
    h.link(ACI_A, "alice").await;
    h.send(grp(ACI_A, "conv-q", "m1", "first")).await;
    assert_eq!(started.recv().await, Some(1), "m1 is running");
    h.send(grp(ACI_A, "conv-q", "m2", "second")).await;
    eventually("m2 is queued behind m1", || async {
        h.deps
            .turn_control
            .snapshot()
            .iter()
            .any(|t| t.state == TurnState::Queued)
    })
    .await;
    // dm_only AND none together: m2 can only run because a non-attested scheme skips the group gate at dequeue.
    let flipped = sqlx::query("UPDATE channel_instance SET group_policy = 'dm_only' WHERE id = $1")
        .bind(&h.instance)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(flipped.rows_affected(), 1);
    let flipped = sqlx::query("UPDATE channel_manifest SET verification = 'none' WHERE type = $1")
        .bind(format!("{}-type", h.instance))
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(flipped.rows_affected(), 1);
    release.add_permits(2);
    assert!(h.end().await.error.is_none());
    let second = h.end().await;
    assert!(second.error.is_none(), "{second:?}");
    assert_eq!(started.recv().await, Some(2), "m2 reached the LLM");
}

#[tokio::test]
async fn link_device_itself_refuses_a_scheduled_turn_and_a_conversation_that_is_not_direct() {
    use kubeclaw_coordinator::turn::TurnKind;
    let h = H::start("adapter_attested").await;
    strong_channel(&h, "web-1").await;
    let req = eligible_requester(&h, "rita", "web-1").await;
    let tool = LinkDeviceBuiltin::new(h.pool.clone(), h.deps.policy.clone());
    let base = common::turn_ctx(&h.pool, kubeclaw_store::PrincipalId(req), "web-1", "web-conv").await;
    let mut scheduled = base;
    scheduled.origin = kubeclaw_coordinator::secrets::resolve::TurnOrigin::direct();
    scheduled.kind = TurnKind::Scheduled;
    let e = tool.call(&scheduled, args(&h.instance, ACI_A), CallMeta { group_size: 1 }).await.expect_err("scheduled");
    assert_eq!(e.to_string(), kubeclaw_coordinator::identity_link::TURN_KIND_REFUSAL);
    scheduled.kind = TurnKind::Inbound;
    scheduled.origin = Default::default();
    let e = tool.call(&scheduled, args(&h.instance, ACI_A), CallMeta { group_size: 1 }).await.expect_err("not direct");
    assert_eq!(e.to_string(), kubeclaw_coordinator::identity_link::NOT_DIRECT_REFUSAL);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM link_code").fetch_one(&h.pool).await.unwrap();
    assert_eq!(rows, 0);
    assert_eq!(audit_count(&h, "request_refused;turn_kind").await, 1);
    assert_eq!(audit_count(&h, "request_refused;not_direct").await, 1);
}

#[tokio::test]
async fn link_device_is_offered_only_on_a_direct_inbound_turn_no_capability_started() {
    use kubeclaw_coordinator::turn::TurnKind;
    let h = H::start("adapter_attested").await;
    let tool = LinkDeviceBuiltin::new(h.pool.clone(), h.deps.policy.clone());
    let req = requester(&h, "rita").await;
    let mut ctx = common::turn_ctx(&h.pool, kubeclaw_store::PrincipalId(req), &h.instance, "web-conv").await;
    assert!(!tool.offered_in(&ctx), "not direct");
    ctx.origin = kubeclaw_coordinator::secrets::resolve::TurnOrigin::direct();
    assert!(tool.offered_in(&ctx));
    ctx.started_via = Some(std::sync::Arc::from("capability:x"));
    assert!(!tool.offered_in(&ctx), "capability-started");
    ctx.started_via = None;
    for kind in [TurnKind::Scheduled, TurnKind::TaskResult] {
        ctx.kind = kind;
        assert!(!tool.offered_in(&ctx), "{kind:?}");
    }
}
