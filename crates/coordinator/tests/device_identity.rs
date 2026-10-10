//! G7 coordinator-level tests (docs/specs/2026-10-09-v2-device-bound-identity.md): an in-process ChannelService over a real
//! Postgres, driven by raw gRPC frames exactly like `channel_service.rs`. Tasks 3, 5, 6, 7 append here.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::{
    ChannelServiceImpl, IDENTITY_NEEDS_RELINK_CODE, NOTHING_TO_CANCEL_CODE, SETUP_FAILED_CODE,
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
        live_turns: Default::default(),
        turn_control: Default::default(),
        oidc: None,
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
            channel_type: "device".into(),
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
        Some(SETUP_FAILED_CODE)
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
    h.expect_silence(Duration::from_millis(800)).await;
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
            Some(SETUP_FAILED_CODE.to_string()),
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
