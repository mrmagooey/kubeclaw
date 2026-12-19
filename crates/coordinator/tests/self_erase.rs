//! User self-erasure by `/forget-me` over a real `ChannelService` and Postgres (docs/specs/2026-12-01-v2-data-governance.md part C).
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::principal_erase::{erase_principal, EraseActor, EraseDeps};
use kubeclaw_coordinator::secrets::writer::{SecretWriteError, SecretWriter};
use kubeclaw_coordinator::self_erase::{self, SelfErase};
use kubeclaw_coordinator::turn::control::TurnControl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{ConnectionRegistry, FakeLlm, RegistryOutboundSink};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, ConversationKind, CoordinatorMsg, Features, Inbound,
    OutboundEnd, Register,
};
use kubeclaw_store::PrincipalId;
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

/// The metric is process-global: tests that assert its deltas run one at a time.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A secret writer double whose `delete` can be made to fail.
#[derive(Default)]
struct TestWriter {
    deletes: Mutex<Vec<(Option<Uuid>, String)>>,
    fail_delete: AtomicBool,
}
#[async_trait::async_trait]
impl SecretWriter for TestWriter {
    async fn put(
        &self,
        _owner: Option<Uuid>,
        _key: &str,
        _value: Zeroizing<String>,
        _binding: Option<kubeclaw_broker::secrets::HostBinding>,
    ) -> Result<u64, SecretWriteError> {
        Ok(1)
    }
    async fn delete(&self, owner: Option<Uuid>, key: &str) -> Result<(), SecretWriteError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(SecretWriteError::Unavailable("delete down".into()));
        }
        self.deletes.lock().unwrap().push((owner, key.to_string()));
        Ok(())
    }
}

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

#[derive(Clone, Copy)]
enum Wiring {
    /// `with_self_erase` is not called.
    Unwired,
    Disabled,
    Enabled,
}

struct H {
    pool: PgPool,
    _guard: kubeclaw_test_support::Guard,
    _serial: tokio::sync::MutexGuard<'static, ()>,
    instance: String,
    writer: Arc<TestWriter>,
    turns: Arc<TurnControl>,
    tx: mpsc::Sender<ChannelMsg>,
    stream: tonic::Streaming<CoordinatorMsg>,
    alice: Uuid,
}

impl H {
    async fn start(wiring: Wiring) -> H {
        Self::start_with(wiring, "none").await
    }

    async fn start_with(wiring: Wiring, verification: &str) -> H {
        let serial = SERIAL.lock().await;
        let (pool, guard) = kubeclaw_test_support::fresh_db().await;
        let instance = format!("se-{}", &Uuid::new_v4().simple().to_string()[..8]);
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
        // alice may talk to the model (the anonymous principal may not matter here).
        kubeclaw_test_support::fixtures::grant_role(&pool, "user", &alice.to_string(), "tool:*")
            .await;

        let writer = Arc::new(TestWriter::default());
        let registry = Arc::new(ConnectionRegistry::new());
        let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
        let turns: Arc<TurnControl> = Default::default();
        let deps = Arc::new(TurnDeps {
            llm: ok_script(16),
            outbound: sink.clone(),
            turn_control: turns.clone(),
            ..common::test_deps(pool.clone())
        });
        let mut service = ChannelServiceImpl::new(registry, deps, sink);
        match wiring {
            Wiring::Unwired => {}
            Wiring::Disabled => {
                service = service.with_self_erase(SelfErase {
                    writer: writer.clone(),
                    enabled: false,
                })
            }
            Wiring::Enabled => {
                service = service.with_self_erase(SelfErase {
                    writer: writer.clone(),
                    enabled: true,
                })
            }
        }
        let addr = serve(service).await;
        let (tx, stream) = connect(addr, &instance, &cred).await;
        H {
            pool,
            _guard: guard,
            _serial: serial,
            instance,
            writer,
            turns,
            tx,
            stream,
            alice,
        }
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

    async fn next(&mut self) -> OutboundEnd {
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

    async fn say(&mut self, native: &str, conv: &str, key: &str, text: &str) -> OutboundEnd {
        self.send(Self::inb(native, conv, key, text)).await;
        self.next().await
    }

    async fn say_in(
        &mut self,
        kind: ConversationKind,
        conv: &str,
        key: &str,
        text: &str,
    ) -> OutboundEnd {
        let mut i = Self::inb(NATIVE, conv, key, text);
        i.conversation_kind = kind as i32;
        self.send(i).await;
        self.next().await
    }

    async fn stored_contents(&self) -> Vec<String> {
        sqlx::query_scalar("SELECT m.content::text FROM message m JOIN conversation c ON c.id = m.conversation_id WHERE c.channel_instance_id = $1")
            .bind(&self.instance).fetch_all(&self.pool).await.unwrap()
    }

    async fn pending(&self, conv: &str) -> bool {
        kubeclaw_store::self_erase::pending(&self.pool, self.alice, &self.instance, conv)
            .await
            .unwrap()
    }

    async fn audit_rows(&self) -> Vec<(String, String, String, Option<String>)> {
        sqlx::query_as("SELECT resource, verdict, reason, via FROM authz_audit WHERE principal = $1 AND resource = $2 ORDER BY id")
            .bind(self.alice).bind(format!("user:{}", self.alice)).fetch_all(&self.pool).await.unwrap()
    }

    async fn status(&self) -> (String, bool) {
        sqlx::query_as(r#"SELECT status, erased_at IS NOT NULL FROM "user" WHERE id = $1"#)
            .bind(self.alice)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn wait_erased(&self) {
        for _ in 0..200 {
            if self.status().await.1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the user was not erased within 10 s");
    }

    async fn seed_service(&self, name: &str) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, created_by, created_at, updated_at) VALUES ($1, $2, $3, 'per_user', 'api.acme.test', 443, '/v1', '{\"type\":\"header\",\"name\":\"X-Api-Key\"}'::jsonb, 'active', 'test', now(), now())")
            .bind(id).bind(name).bind(self.alice).execute(&self.pool).await.unwrap();
        sqlx::query("INSERT INTO secret_meta (owner_user_id, key, mode, version, updated_by) VALUES ($1, $2, 'managed', 1, 'test')")
            .bind(self.alice).bind(id.to_string()).execute(&self.pool).await.unwrap();
        id
    }

    async fn count(&self, sql: &str) -> i64 {
        sqlx::query_scalar(sql)
            .bind(self.alice)
            .fetch_one(&self.pool)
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
fn code(e: &OutboundEnd) -> Option<String> {
    e.error.as_ref().map(|x| x.code.clone())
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

fn refused(e: &OutboundEnd, text: &str) {
    assert_eq!(
        code(e).as_deref(),
        Some("self_erase_refused"),
        "{}",
        reply(e)
    );
    assert_eq!(reply(e), text);
}

// ---- refusals ----

#[tokio::test]
async fn disabled_by_default_is_refused_with_the_disabled_text_and_nothing_is_recorded() {
    for wiring in [Wiring::Unwired, Wiring::Disabled] {
        let mut h = H::start(wiring).await;
        let before = self_erase::total("refused");
        let e = h.say(NATIVE, "c1", "k1", "/forget-me").await;
        refused(&e, self_erase::REFUSED_DISABLED);
        assert!(!h.pending("c1").await);
        assert_eq!(self_erase::total("refused"), before + 1);
        // The command never reached the model or the history.
        assert!(h.stored_contents().await.is_empty());
        let rows = h.audit_rows().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(
            (rows[0].1.as_str(), rows[0].3.as_deref()),
            ("deny", Some("self"))
        );
        assert!(rows[0].2.starts_with("self-erase refused"), "{rows:?}");
    }
}

#[tokio::test]
async fn forget_me_in_a_group_conversation_is_not_intercepted_and_triggers_nothing() {
    let mut h = H::start(Wiring::Enabled).await;
    let before = (self_erase::total("requested"), self_erase::total("refused"));
    for (i, text) in ["/forget-me", "/forget-me@otherbot", "/FORGET-ME"]
        .into_iter()
        .enumerate()
    {
        let e = h
            .say_in(ConversationKind::Group, "g1", &format!("k{i}"), text)
            .await;
        assert_eq!(
            reply(&e),
            "model-reply",
            "{text}: an ordinary message, answered by the model"
        );
        assert_ne!(code(&e).as_deref(), Some("self_erase_refused"));
    }
    assert!(!h.pending("g1").await);
    assert_eq!(
        before,
        (self_erase::total("requested"), self_erase::total("refused"))
    );
    assert!(h.audit_rows().await.is_empty(), "nothing audited");
    assert_eq!(h.status().await, ("active".to_string(), false));
}

#[tokio::test]
async fn a_direct_forget_me_with_a_broken_pending_lookup_never_reaches_the_model() {
    let mut h = H::start(Wiring::Enabled).await;
    // `/forget-me` first (the pending table still works), then break the lookup the confirmation needs.
    let e = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    assert_eq!(e.text, self_erase::REQUEST_PROMPT);
    sqlx::query("ALTER TABLE self_erase_request RENAME TO self_erase_request_gone")
        .execute(&h.pool)
        .await
        .unwrap();
    let e = h.say(NATIVE, "c1", "k2", "ERASE ME").await;
    assert_eq!(
        code(&e).as_deref(),
        Some("identity_unavailable"),
        "{}",
        reply(&e)
    );
    // The request path with the same broken table: the handler maps the failure, the model is not asked.
    let e = h.say(NATIVE, "c1", "k3", "/forget-me").await;
    assert_eq!(
        code(&e).as_deref(),
        Some("identity_unavailable"),
        "{}",
        reply(&e)
    );
    let stored = h.stored_contents().await.join("\n").to_lowercase();
    assert!(
        !stored.contains("erase me") && !stored.contains("forget-me"),
        "{stored}"
    );
    assert_eq!(h.status().await, ("active".to_string(), false));
}

#[tokio::test]
async fn eligibility_refuses_a_service_principal_and_a_weak_sender_less_attempt_distinctly() {
    let h = H::start(Wiring::Enabled).await;
    let deps = common::test_deps(h.pool.clone());
    let cfg = SelfErase {
        writer: h.writer.clone(),
        enabled: true,
    };
    let attempt = |p: Uuid, weak: bool, sender: Option<&str>| self_erase::SelfEraseAttempt {
        principal: PrincipalId(p),
        weak_sender: sender.map(str::to_string),
        weak,
        direct: true,
        idem: None,
    };
    let unverified = |r: Result<Result<(), self_erase::Refusal>, anyhow::Error>| match r.unwrap() {
        Err(r) => r,
        Ok(()) => panic!("expected a refusal"),
    };

    // A service principal is not human, whatever the scheme.
    let svc: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status, kind) VALUES ('svc:bot', 'active', 'service') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let r =
        unverified(self_erase::eligibility(&deps, Some(&cfg), &attempt(svc, false, None)).await);
    assert_eq!(
        (r.check, r.text),
        (
            "identity not verified well enough",
            self_erase::REFUSED_UNVERIFIED
        )
    );

    // A human on a weak scheme without a verified sender: refused, with the same text but its own path (a human is not anonymous).
    let r =
        unverified(self_erase::eligibility(&deps, Some(&cfg), &attempt(h.alice, true, None)).await);
    assert_eq!(r.text, self_erase::REFUSED_UNVERIFIED);
    // The anonymous principal is refused too, and the same human with a sender passes, so the weak_sender rule is what refused alice.
    let r = unverified(
        self_erase::eligibility(
            &deps,
            Some(&cfg),
            &attempt(kubeclaw_store::ANONYMOUS_PRINCIPAL, true, Some("x")),
        )
        .await,
    );
    assert_eq!(r.text, self_erase::REFUSED_UNVERIFIED);
    assert!(
        self_erase::eligibility(&deps, Some(&cfg), &attempt(h.alice, true, Some(NATIVE)))
            .await
            .unwrap()
            .is_ok()
    );
    // A strong scheme (not weak) needs no sender.
    assert!(
        self_erase::eligibility(&deps, Some(&cfg), &attempt(h.alice, false, None))
            .await
            .unwrap()
            .is_ok()
    );
}

#[tokio::test]
async fn self_erase_erases_the_direct_conversation_without_an_owner_and_leaves_others() {
    let mut h = H::start(Wiring::Enabled).await;
    // alice's direct conversation (no owner_principal: a device vehicle), a second direct one, a group she spoke in, and bob's direct.
    h.say(NATIVE, "d1", "k0", "hello there").await;
    h.say(NATIVE, "d2", "k1", "hello again").await;
    h.say_in(ConversationKind::Group, "g1", "k2", "in the group")
        .await;
    let bob: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('bob', 'active') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, 'bob-native', $2)")
        .bind(format!("channel:{}", h.instance))
        .bind(bob)
        .execute(&h.pool)
        .await
        .unwrap();
    kubeclaw_test_support::fixtures::grant_role(&h.pool, "user", &bob.to_string(), "tool:*").await;
    h.say("bob-native", "b1", "k3", "bob here").await;
    assert_eq!(
        h.count("SELECT count(*) FROM conversation WHERE owner_principal = $1")
            .await,
        0,
        "no owner on this vehicle"
    );
    h.say(NATIVE, "d1", "k4", "/forget-me").await;
    let e = h.say(NATIVE, "d1", "k5", "ERASE ME").await;
    assert_eq!(e.text, self_erase::ERASING);
    h.wait_erased().await;
    let left: Vec<String> = sqlx::query_scalar("SELECT conversation_ref FROM conversation WHERE channel_instance_id = $1 ORDER BY conversation_ref")
        .bind(&h.instance)
        .fetch_all(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        left,
        vec!["b1".to_string(), "g1".to_string()],
        "d1 and d2 erased; the group and bob's direct stay"
    );
}

#[tokio::test]
async fn an_unlinked_weak_sender_is_refused_and_not_audited() {
    let mut h = H::start(Wiring::Enabled).await;
    let before = h.count("SELECT count(*) FROM authz_audit WHERE resource LIKE 'user:%' AND $1::uuid IS NOT NULL").await;
    let e = h.say("stranger-native", "c9", "k1", "/forget-me").await;
    refused(&e, self_erase::REFUSED_UNVERIFIED);
    let after = h.count("SELECT count(*) FROM authz_audit WHERE resource LIKE 'user:%' AND $1::uuid IS NOT NULL").await;
    assert_eq!(before, after, "the anonymous principal is not audited");
}

#[tokio::test]
async fn an_administrator_is_refused_at_the_request_and_at_the_confirmation() {
    let mut h = H::start(Wiring::Enabled).await;
    kubeclaw_test_support::fixtures::grant_role_verb(
        &h.pool,
        "user",
        &h.alice.to_string(),
        "admin",
        "admin:users",
    )
    .await;
    let e = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    refused(&e, self_erase::REFUSED_ADMIN);
    assert!(!h.pending("c1").await);

    // The same check runs again at the confirmation: a pending row left by an earlier (non-admin) request is consumed and refused.
    kubeclaw_store::self_erase::upsert(&h.pool, h.alice, &h.instance, "c2", 120)
        .await
        .unwrap();
    let e = h.say(NATIVE, "c2", "k2", "ERASE ME").await;
    refused(&e, self_erase::REFUSED_ADMIN);
    assert!(!h.pending("c2").await, "consumed");
    assert_eq!(h.status().await, ("active".to_string(), false));
}

// ---- the flow ----

#[tokio::test]
async fn request_then_confirm_erases_the_account_and_refuses_later_messages() {
    let mut h = H::start(Wiring::Enabled).await;
    let cap_name = "life-cap";
    sqlx::query("INSERT INTO capability_manifest (name, image, endpoint, credentials, hooks) VALUES ($1, $2, 'http://x.invalid', '{}'::text[], $3)")
        .bind(cap_name).bind(format!("registry.example/{cap_name}@sha256:{}", "0".repeat(64)))
        .bind(vec!["kubeclaw/on_principal_erased".to_string()]).execute(&h.pool).await.unwrap();
    // An ordinary message first: creates alice's owned conversation (and a stored reply).
    let hello = h.say(NATIVE, "c1", "k0", "hello there").await;
    assert_eq!(reply(&hello), "model-reply");
    let service = h.seed_service("acme").await;
    sqlx::query("UPDATE conversation SET owner_principal = $1")
        .bind(h.alice)
        .execute(&h.pool)
        .await
        .unwrap();
    assert_eq!(
        h.count("SELECT count(*) FROM conversation WHERE owner_principal = $1")
            .await,
        1
    );
    // The model's stated reasons (governance spec 2): an audit row of the policy path and an approval row of another conversation.
    sqlx::query("INSERT INTO authz_audit (principal, verb, resource, verdict, reason, rationale, created_at) VALUES ($1, 'invoke', 'tool:t', 'allow', 'ok', 'quotes alice', now())")
        .bind(h.alice).execute(&h.pool).await.unwrap();
    sqlx::query(
        "INSERT INTO approval_request (id, principal, turn_id, channel_instance, conversation_ref, tool, source, reasons, arguments_sha256, state, expires_at, decided_at, rationale) \
         VALUES (gen_random_uuid(), $1, 't-else', 'c1', 'elsewhere', 'tool', '{}'::jsonb, '[]'::jsonb, 'x', 'approved', now() + interval '1 hour', now(), 'about alice')",
    )
    .bind(h.alice).execute(&h.pool).await.unwrap();
    let (requested, erased) = (self_erase::total("requested"), self_erase::total("erased"));

    let e = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    assert!(e.error.is_none(), "{}", reply(&e));
    assert_eq!(e.text, self_erase::REQUEST_PROMPT);
    assert!(e
        .text
        .ends_with("Reply ERASE ME within 2 minutes to confirm."));
    assert!(h.pending("c1").await);
    assert_eq!(self_erase::total("requested"), requested + 1);
    assert_eq!(
        h.status().await,
        ("active".to_string(), false),
        "nothing erased by the request"
    );

    let e = h.say(NATIVE, "c1", "k2", "erase me").await;
    assert!(e.error.is_none(), "{}", reply(&e));
    assert_eq!(e.text, self_erase::ERASING);
    assert!(!h.pending("c1").await, "consumed");
    h.wait_erased().await;
    assert_eq!(h.status().await, ("disabled".to_string(), true));

    // Owned conversations, services and secrets, per-principal rows: gone.
    assert_eq!(
        h.count("SELECT count(*) FROM conversation WHERE owner_principal = $1")
            .await,
        0
    );
    assert_eq!(
        h.count("SELECT count(*) FROM service WHERE owner_user_id = $1")
            .await,
        0
    );
    assert_eq!(
        h.count("SELECT count(*) FROM secret_meta WHERE owner_user_id = $1")
            .await,
        0
    );
    assert_eq!(h.count("SELECT count(*) FROM role_binding WHERE subject_kind = 'user' AND subject_id = $1::text").await, 0);
    assert!(h
        .writer
        .deletes
        .lock()
        .unwrap()
        .iter()
        .any(|(o, k)| *o == Some(h.alice) && *k == service.to_string()));
    // The lifecycle hook was enqueued for the erase.
    assert_eq!(h.count("SELECT count(*) FROM principal_lifecycle_outbox WHERE principal = $1 AND event = 'erased'").await, 1);
    assert!(
        h.stored_contents().await.is_empty(),
        "the conversation is gone"
    );

    // Audit rows: every one `via` 'self', with the user as principal.
    let rows = h.audit_rows().await;
    let reasons: Vec<&str> = rows.iter().map(|r| r.2.as_str()).collect();
    assert!(
        reasons.contains(&"self-erase requested") && reasons.contains(&"self-erase confirmed"),
        "{reasons:?}"
    );
    assert!(
        rows.iter().all(|r| r.3.as_deref() == Some("self")),
        "{rows:?}"
    );
    assert!(
        rows.len() >= 3,
        "requested, confirmed, and the erase's own row: {rows:?}"
    );
    let conv_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND resource LIKE 'conversation:%' AND via = 'self'")
        .bind(h.alice).fetch_one(&h.pool).await.unwrap();
    assert_eq!(conv_rows, 1);
    assert_eq!(self_erase::total("erased"), erased + 1);
    assert_eq!(
        h.count("SELECT (SELECT count(*) FROM authz_audit WHERE principal = $1 AND rationale IS NOT NULL) + (SELECT count(*) FROM approval_request WHERE principal = $1 AND rationale IS NOT NULL)").await,
        0,
        "the self-erase scrubbed the model rationale of the user's audit and approval rows"
    );

    // Later messages from the identity are refused; `/forget-me` is refused as a disabled user, not answered.
    let later = h.say(NATIVE, "c1", "k3", "are you there").await;
    assert!(later.error.is_some(), "{}", reply(&later));
    assert_ne!(reply(&later), "model-reply");
    assert_eq!(code(&later).as_deref(), Some("turn_error"));
    assert_eq!(
        reply(&later),
        "not permitted: this identity has no access on this channel"
    );
    let again = h.say(NATIVE, "c1", "k4", "/forget-me").await;
    assert!(again.error.is_some(), "{}", reply(&again));
    assert_ne!(
        code(&again).as_deref(),
        Some("self_erase_refused"),
        "refused as a disabled user, not as self-erasure"
    );
    assert_ne!(reply(&again), self_erase::REQUEST_PROMPT);
    assert!(!h.pending("c1").await);
}

#[tokio::test]
async fn the_commands_never_enter_the_history() {
    let mut h = H::start(Wiring::Enabled).await;
    h.say(NATIVE, "c1", "k0", "hello there").await;
    h.say(NATIVE, "c1", "k1", "/forget-me").await;
    // A pending row is not consumed by an unrelated message.
    h.say(NATIVE, "c1", "k2", "and another thing").await;
    let stored = h.stored_contents().await.join("\n").to_lowercase();
    assert!(
        !stored.contains("forget-me") && !stored.contains("erase me"),
        "{stored}"
    );
    assert!(stored.contains("hello there") && stored.contains("and another thing"));
}

#[tokio::test]
async fn a_confirmation_without_a_pending_row_is_an_ordinary_message() {
    let mut h = H::start(Wiring::Enabled).await;
    let e = h.say(NATIVE, "c1", "k1", "ERASE ME").await;
    assert_eq!(reply(&e), "model-reply");
    assert!(
        h.stored_contents()
            .await
            .iter()
            .any(|c| c.contains("ERASE ME")),
        "it went to the model and the history"
    );
    assert_eq!(h.status().await, ("active".to_string(), false));
}

#[tokio::test]
async fn an_expired_pending_row_does_not_confirm_and_the_text_goes_to_the_model() {
    let mut h = H::start(Wiring::Enabled).await;
    let e = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    assert_eq!(e.text, self_erase::REQUEST_PROMPT);
    sqlx::query("UPDATE self_erase_request SET expires_at = now() - interval '1 second'")
        .execute(&h.pool)
        .await
        .unwrap();
    let e = h.say(NATIVE, "c1", "k2", "ERASE ME").await;
    assert_eq!(reply(&e), "model-reply", "an expired row is no pending row");
    assert_eq!(h.status().await, ("active".to_string(), false));
    // The pruner's store call removes the dead row.
    assert_eq!(kubeclaw_store::self_erase::prune(&h.pool).await.unwrap(), 1);
}

#[tokio::test]
async fn a_confirmation_in_another_conversation_does_not_confirm() {
    let mut h = H::start(Wiring::Enabled).await;
    h.say(NATIVE, "c1", "k1", "/forget-me").await;
    let e = h.say(NATIVE, "c2", "k2", "ERASE ME").await;
    assert_eq!(reply(&e), "model-reply");
    assert!(h.pending("c1").await, "the pending row of c1 is untouched");
    assert_eq!(h.status().await, ("active".to_string(), false));
    // A group conversation never confirms either (direct only), even with a row there.
    kubeclaw_store::self_erase::upsert(&h.pool, h.alice, &h.instance, "g1", 120)
        .await
        .unwrap();
    let e = h
        .say_in(ConversationKind::Group, "g1", "k3", "ERASE ME")
        .await;
    assert_ne!(reply(&e), self_erase::ERASING);
    assert_eq!(h.status().await, ("active".to_string(), false));
}

#[tokio::test]
async fn a_duplicate_delivery_is_answered_once() {
    let mut h = H::start(Wiring::Enabled).await;
    let first = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    assert_eq!(first.text, self_erase::REQUEST_PROMPT);
    let second = h.say(NATIVE, "c1", "k1", "/forget-me").await;
    assert_eq!(code(&second).as_deref(), Some("duplicate_delivery"));
}

#[tokio::test]
async fn a_failed_erase_counts_failed_and_the_admin_erase_finishes_it() {
    let mut h = H::start(Wiring::Enabled).await;
    h.say(NATIVE, "c1", "k0", "hello there").await;
    h.seed_service("acme").await;
    h.writer.fail_delete.store(true, Ordering::SeqCst);
    let failed = self_erase::total("failed");
    h.say(NATIVE, "c1", "k1", "/forget-me").await;
    let e = h.say(NATIVE, "c1", "k2", "ERASE ME").await;
    assert_eq!(
        e.text,
        self_erase::ERASING,
        "the user is told before the erase runs"
    );
    for _ in 0..200 {
        if self_erase::total("failed") > failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(self_erase::total("failed"), failed + 1);
    assert_eq!(
        h.status().await,
        ("disabled".to_string(), false),
        "disabled, not erased"
    );

    // Operators can find the incomplete erase: an audit row `self-erase failed`, via self, principal = the user.
    let failed_rows: i64 = h
        .count("SELECT count(*) FROM authz_audit WHERE principal = $1 AND via = 'self' AND reason = 'self-erase failed' AND resource LIKE 'user:%'")
        .await;
    assert_eq!(failed_rows, 1);

    // The operator's erase (the shared function, admin actor) completes it.
    h.writer.fail_delete.store(false, Ordering::SeqCst);
    let operator: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('op', 'active') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let deps = EraseDeps {
        pool: h.pool.clone(),
        turns: h.turns.clone(),
        jobs: None,
        secret_writer: h.writer.clone(),
        busy_wait: Duration::from_secs(1),
        request_conversation: None,
    };
    let r = erase_principal(
        &deps,
        PrincipalId(h.alice),
        EraseActor::Admin(PrincipalId(operator)),
    )
    .await
    .unwrap();
    assert!(r.services_removed >= 1 || r.conversations_erased >= 1);
    assert_eq!(h.status().await, ("disabled".to_string(), true));
    let admin_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND via = 'admin' AND resource LIKE 'user:%'")
        .bind(operator).fetch_one(&h.pool).await.unwrap();
    assert!(admin_rows >= 1, "the admin actor's rows say 'admin'");
}

#[tokio::test]
async fn the_startup_pass_finishes_a_confirmed_but_interrupted_self_erase() {
    let h = H::start(Wiring::Enabled).await;
    h.seed_service("acme").await;
    // The state a restart between the confirmation and the end of the erase leaves: the marker, a disabled account, data still there.
    kubeclaw_store::audit::insert_audit(
        &h.pool,
        h.alice,
        "admin",
        &format!("user:{}", h.alice),
        "allow",
        "self-erase confirmed",
        Some("self"),
    )
    .await
    .unwrap();
    kubeclaw_store::rbac::set_user_status_as(&h.pool, "alice", false, Some(h.alice))
        .await
        .unwrap();
    // A second disabled user with no marker (an operator's disable) and an enabled one with a marker are left alone.
    let bob: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('bob', 'disabled') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    let carol: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('carol', 'active') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    kubeclaw_store::audit::insert_audit(
        &h.pool,
        carol,
        "admin",
        &format!("user:{carol}"),
        "allow",
        "self-erase confirmed",
        Some("self"),
    )
    .await
    .unwrap();
    assert_eq!(h.status().await, ("disabled".to_string(), false));
    assert_eq!(
        kubeclaw_store::self_erase::unfinished(&h.pool, 10)
            .await
            .unwrap(),
        vec![h.alice]
    );

    let deps = TurnDeps {
        turn_control: h.turns.clone(),
        ..common::test_deps(h.pool.clone())
    };
    let _serial = ();
    let erased = self_erase::total("erased");
    assert_eq!(
        self_erase::resume_interrupted(&deps, h.writer.clone(), &|| false).await,
        1
    );
    assert_eq!(h.status().await, ("disabled".to_string(), true), "erased");
    assert_eq!(self_erase::total("erased"), erased + 1);
    assert_eq!(
        h.count("SELECT count(*) FROM service WHERE owner_user_id = $1")
            .await,
        0
    );
    assert!(kubeclaw_store::self_erase::unfinished(&h.pool, 10)
        .await
        .unwrap()
        .is_empty());
    let (b_status, b_erased): (String, bool) =
        sqlx::query_as(r#"SELECT status, erased_at IS NOT NULL FROM "user" WHERE id = $1"#)
            .bind(bob)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert_eq!((b_status.as_str(), b_erased), ("disabled", false));
    // A second pass finds nothing.
    assert_eq!(
        self_erase::resume_interrupted(&deps, h.writer.clone(), &|| false).await,
        0
    );

    // A failing resume is counted, audited and logged for the next start.
    let dave: Uuid = sqlx::query_scalar(
        r#"INSERT INTO "user" (username, status) VALUES ('dave', 'active') RETURNING id"#,
    )
    .fetch_one(&h.pool)
    .await
    .unwrap();
    kubeclaw_store::audit::insert_audit(
        &h.pool,
        dave,
        "admin",
        &format!("user:{dave}"),
        "allow",
        "self-erase confirmed",
        Some("self"),
    )
    .await
    .unwrap();
    kubeclaw_store::rbac::set_user_status_as(&h.pool, "dave", false, Some(dave))
        .await
        .unwrap();
    sqlx::query("INSERT INTO service (id, name, owner_user_id, scope, host, port, path_prefix, position, status, created_by, created_at, updated_at) VALUES (gen_random_uuid(), 'dsvc', $1, 'per_user', 'api.acme.test', 443, '/v1', '{\"type\":\"header\",\"name\":\"X-Api-Key\"}'::jsonb, 'active', 'test', now(), now())")
        .bind(dave).execute(&h.pool).await.unwrap();
    h.writer.fail_delete.store(true, Ordering::SeqCst);
    let failed = self_erase::total("failed");
    assert_eq!(
        self_erase::resume_interrupted(&deps, h.writer.clone(), &|| false).await,
        0
    );
    assert_eq!(self_erase::total("failed"), failed + 1);
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM authz_audit WHERE principal = $1 AND via = 'self' AND reason = 'self-erase failed'").bind(dave).fetch_one(&h.pool).await.unwrap();
    assert_eq!(rows, 1);
}

/// A user re-enabled after the confirmation keeps their data: the single-user re-check and the guard in `erase_principal` both refuse, and
/// a stop signal ends the pass before any erase.
#[tokio::test]
async fn a_user_re_enabled_before_the_resume_is_not_erased_and_the_pass_stops_on_shutdown() {
    let h = H::start(Wiring::Enabled).await;
    h.seed_service("acme").await;
    kubeclaw_store::audit::insert_audit(
        &h.pool,
        h.alice,
        "admin",
        &format!("user:{}", h.alice),
        "allow",
        "self-erase confirmed",
        Some("self"),
    )
    .await
    .unwrap();
    kubeclaw_store::rbac::set_user_status_as(&h.pool, "alice", false, Some(h.alice))
        .await
        .unwrap();
    assert!(kubeclaw_store::self_erase::is_unfinished(&h.pool, h.alice)
        .await
        .unwrap());
    let deps = TurnDeps {
        turn_control: h.turns.clone(),
        ..common::test_deps(h.pool.clone())
    };
    // Shutdown before the first user: nothing is erased.
    assert_eq!(
        self_erase::resume_interrupted(&deps, h.writer.clone(), &|| true).await,
        0
    );
    assert_eq!(h.status().await, ("disabled".to_string(), false));
    // An operator re-enables the account (the listing/erase window): the re-check says no.
    kubeclaw_store::rbac::set_user_status_as(&h.pool, "alice", true, None)
        .await
        .unwrap();
    assert!(!kubeclaw_store::self_erase::is_unfinished(&h.pool, h.alice)
        .await
        .unwrap());
    assert_eq!(
        self_erase::resume_interrupted(&deps, h.writer.clone(), &|| false).await,
        0
    );
    // The erase itself refuses an enabled user before touching anything (the window between the re-check and the first step).
    let edeps = EraseDeps {
        pool: h.pool.clone(),
        turns: h.turns.clone(),
        jobs: None,
        secret_writer: h.writer.clone(),
        busy_wait: Duration::from_secs(1),
        request_conversation: None,
    };
    let r = erase_principal(
        &edeps,
        PrincipalId(h.alice),
        EraseActor::SelfErase(PrincipalId(h.alice)),
    )
    .await;
    assert!(
        matches!(
            r,
            Err(kubeclaw_coordinator::principal_erase::EraseError::NotDisabled)
        ),
        "{r:?}"
    );
    assert_eq!(h.status().await, ("active".to_string(), false));
    assert_eq!(
        h.count("SELECT count(*) FROM service WHERE owner_user_id = $1")
            .await,
        1,
        "the data is untouched"
    );
}

#[tokio::test]
async fn the_self_erase_family_is_exposed_at_zero() {
    let mut out = String::new();
    kubeclaw_coordinator::metrics::render_all()
        .split('\n')
        .for_each(|l| out.push_str(l));
    for o in ["requested", "refused", "erased", "failed"] {
        assert!(
            out.contains(&format!("kubeclaw_self_erase_total{{outcome=\"{o}\"}}")),
            "{o}"
        );
    }
}

/// HA-D7: a replica that is no longer the leader does not resume erases (the stop condition includes the gate).
#[tokio::test]
async fn a_demoted_replica_does_not_resume_an_interrupted_erase() {
    use kubeclaw_broker::shutdown::Shutdown;
    use kubeclaw_coordinator::leader::LeaderGate;
    let h = H::start(Wiring::Enabled).await;
    h.seed_service("acme").await;
    kubeclaw_store::audit::insert_audit(
        &h.pool,
        h.alice,
        "admin",
        &format!("user:{}", h.alice),
        "allow",
        "self-erase confirmed",
        Some("self"),
    )
    .await
    .unwrap();
    kubeclaw_store::rbac::set_user_status_as(&h.pool, "alice", false, Some(h.alice))
        .await
        .unwrap();
    let deps = TurnDeps {
        turn_control: h.turns.clone(),
        ..common::test_deps(h.pool.clone())
    };
    let (_trigger, stop) = Shutdown::channel();
    assert_eq!(
        self_erase::resume_while_leader(&deps, h.writer.clone(), &LeaderGate::follower(), &stop)
            .await,
        0
    );
    assert_eq!(
        h.status().await,
        ("disabled".to_string(), false),
        "a follower erased nothing"
    );
    assert_eq!(
        self_erase::resume_while_leader(&deps, h.writer.clone(), &LeaderGate::always(), &stop)
            .await,
        1
    );
    assert_eq!(
        h.status().await,
        ("disabled".to_string(), true),
        "the leader finished it"
    );
}
