use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_coordinator::channel::auth::CRED_HEADER;
use kubeclaw_coordinator::channel::ChannelServiceImpl;
use kubeclaw_coordinator::turn::TurnDeps;
use kubeclaw_coordinator::{
    ConnectionRegistry, FakeJobRunner, FakeLlm, RegistryOutboundSink, RouteOutcome,
};
use kubeclaw_proto::channel::channel_service_client::ChannelServiceClient;
use kubeclaw_proto::channel::channel_service_server::ChannelServiceServer;
use kubeclaw_proto::channel::{
    channel_msg, coordinator_msg, ChannelMsg, Features, Inbound, OutboundEnd, Register,
};
use sqlx::PgPool;
use testcontainers_modules::{postgres::Postgres, testcontainers::runners::AsyncRunner};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::metadata::MetadataValue;
use tonic::transport::Server;
use tonic::Request;

async fn test_pool() -> (
    PgPool,
    testcontainers_modules::testcontainers::ContainerAsync<Postgres>,
) {
    let container = Postgres::default()
        .start()
        .await
        .expect("start postgres container");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("mapped port");
    let url = format!("postgres://postgres:postgres@127.0.0.1:{port}/postgres");
    let pool = PgPool::connect(&url)
        .await
        .expect("connect to test postgres");
    kubeclaw_store::run_migrations(&pool)
        .await
        .expect("run migrations");
    (pool, container)
}

/// Inserts a `channel_instance` with the given credential, so `Register`
/// under that instance id succeeds `auth::verify_channel_credential`.
async fn insert_channel(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verified_identity, features) \
         VALUES ($1, $2, 'brokered', false, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref, ceiling_role_id) \
         VALUES ($1, $2, '{}'::jsonb, $3, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .bind(credential)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// `insert_channel`, but with the manifest's `verified_identity` set to
/// `true` -- a channel that demands its end-user identity claims be
/// cryptographically verified.
async fn insert_channel_requiring_verified_identity(pool: &PgPool, id: &str, credential: &str) {
    let ty = format!("{id}-type");
    sqlx::query(
        "INSERT INTO channel_manifest (type, image, credential_mode, verified_identity, features) \
         VALUES ($1, $2, 'brokered', true, '{}'::jsonb)",
    )
    .bind(&ty)
    .bind(format!("registry.example/chan@sha256:{}", "0".repeat(64)))
    .execute(pool)
    .await
    .expect("insert channel_manifest");
    sqlx::query(
        "INSERT INTO channel_instance (id, type, config, credential_ref, ceiling_role_id) \
         VALUES ($1, $2, '{}'::jsonb, $3, NULL)",
    )
    .bind(id)
    .bind(&ty)
    .bind(credential)
    .execute(pool)
    .await
    .expect("insert channel_instance");
}

/// Links a channel-native identity to a fresh, fully-granted principal:
/// `resolve_principal` will find it, and every tool named in `tool_names`
/// is both granted to the user and ceilinged in by the channel instance
/// (mirroring `crates/store/src/lib.rs::resolve_principal`'s and
/// `kubeclaw-policy`'s `SqlPolicyEngine` grant/ceiling intersection).
async fn link_identity_with_grants(
    pool: &PgPool,
    channel_instance_id: &str,
    native_identity: &str,
    tool_names: &[&str],
) -> uuid::Uuid {
    let user_id = uuid::Uuid::new_v4();
    sqlx::query(r#"INSERT INTO "user" (id, username, status) VALUES ($1, $2, 'active')"#)
        .bind(user_id)
        .bind(format!("user-{user_id}"))
        .execute(pool)
        .await
        .expect("insert user");
    sqlx::query("INSERT INTO identity (provider, subject, user_id) VALUES ($1, $2, $3)")
        .bind(format!("channel:{channel_instance_id}"))
        .bind(native_identity)
        .bind(user_id)
        .execute(pool)
        .await
        .expect("insert identity");
    for tool_name in tool_names {
        let role_id = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO role (id, name) VALUES ($1, $2)")
            .bind(role_id)
            .bind(format!("test-role-{role_id}"))
            .execute(pool)
            .await
            .expect("insert role");
        sqlx::query(
            "INSERT INTO role_permission (role_id, verb, resource) VALUES ($1, 'invoke', $2)",
        )
        .bind(role_id)
        .bind(format!("tool:{tool_name}"))
        .execute(pool)
        .await
        .expect("insert role_permission");
        for (subject_kind, subject_id) in [
            ("user", user_id.to_string()),
            ("channel_instance", channel_instance_id.to_string()),
        ] {
            sqlx::query(
                "INSERT INTO role_binding (role_id, subject_kind, subject_id) VALUES ($1, $2, $3)",
            )
            .bind(role_id)
            .bind(subject_kind)
            .bind(subject_id)
            .execute(pool)
            .await
            .expect("insert role_binding");
        }
    }
    user_id
}

/// Starts a real coordinator gRPC server on an ephemeral port it binds
/// itself, wired with a real `TurnDeps` (real Postgres, a scripted
/// `FakeLlm`, a canned `FakeJobRunner`) so `Inbound` frames drive a real
/// `run_turn`, not just registration/routing. Returns the
/// `ConnectionRegistry` for white-box assertions and the bound
/// `SocketAddr` for the caller to dial.
///
/// The listener is bound here, once, on `127.0.0.1:0` and served directly
/// via `serve_with_incoming` -- it is never closed and re-bound by a
/// discovered port number, so two suites started at the same instant can
/// never race each other for the same port the way hardcoded literals
/// (or a bind-then-close-then-rebind `free_port()` helper) would. The
/// listener is already accepting connections before this function
/// returns, so callers need no separate "wait for the port" step.
///
/// Generic over `LlmProvider`, not hardcoded to `FakeLlm`: every existing
/// call site passes a `FakeLlm` and keeps compiling unchanged, but Task
/// 10's panic-recovery test below needs a provider that panics instead of
/// answering, which `FakeLlm` cannot do.
async fn spawn_server<L: kubeclaw_coordinator::LlmProvider + 'static>(
    pool: PgPool,
    llm: L,
    canned_jobs: HashMap<String, kubeclaw_coordinator::JobResult>,
) -> (Arc<ConnectionRegistry>, SocketAddr) {
    let registry = Arc::new(ConnectionRegistry::new());
    let sink = Arc::new(RegistryOutboundSink::new(registry.clone()));
    let deps = Arc::new(TurnDeps {
        pool: pool.clone(),
        policy: Arc::new(kubeclaw_policy::SqlPolicyEngine::new(pool)),
        llm: Arc::new(llm),
        jobs: Arc::new(FakeJobRunner::new(canned_jobs)),
        outbound: sink.clone(),
        builtins: vec![],
        capabilities: Arc::new(kubeclaw_coordinator::FakeCapability::new(
            vec![],
            HashMap::new(),
        )),
        keyring: None,
        capability_token_ttl: std::time::Duration::from_secs(60),
        model: "test-model".to_string(),
        history_cap: 100,
    });
    let service = ChannelServiceImpl::new(registry.clone(), deps, sink);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind an ephemeral loopback port");
    let addr = listener
        .local_addr()
        .expect("bound listener has a local addr");
    tokio::spawn(async move {
        Server::builder()
            .add_service(ChannelServiceServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    (registry, addr)
}

/// Provisions a channel-level `llm_turn` quota bucket, generously funded,
/// for `channel_instance_id`. Needed for any test that drives a real turn
/// for the ANONYMOUS principal: `check_and_consume` (M2b Task 6) fails
/// closed for anonymous specifically when neither its own principal bucket
/// nor the channel's bucket exists, precisely because nothing provisions
/// one for the single shared identity representing every unauthenticated
/// stranger. A named, linked principal never needs this -- it stays
/// unrestricted with no bucket at all, per `quota.rs`'s documented default.
async fn insert_channel_llm_turn_bucket(pool: &PgPool, channel_instance_id: &str) {
    sqlx::query(
        "INSERT INTO quota_bucket (principal, channel_instance_id, kind, tokens, capacity, refill_per_second, updated_at) \
         VALUES (NULL, $1, 'llm_turn', 100.0, 100.0, 1.0, now())",
    )
    .bind(channel_instance_id)
    .execute(pool)
    .await
    .expect("insert channel llm_turn quota_bucket");
}

fn register_msg(instance_id: &str) -> ChannelMsg {
    register_msg_with_streaming(instance_id, false)
}

/// `register_msg` with the negotiated `streaming` flag chosen by the caller.
///
/// Worth knowing when reading these tests: `register_msg` declares
/// `streaming: false`, and has since M1 — so every test here registers a
/// NON-streaming channel. Until the sink learned to honour that
/// (`RegistryOutboundSink::send_chunk`), chunks were routed to all of them
/// regardless, which is exactly the defect architecture §6.1 describes.
fn register_msg_with_streaming(instance_id: &str, streaming: bool) -> ChannelMsg {
    ChannelMsg {
        payload: Some(channel_msg::Payload::Register(Register {
            instance_id: instance_id.to_string(),
            channel_type: "test".to_string(),
            version: "0.0.0".to_string(),
            features: Some(Features {
                streaming,
                attachments: false,
                threads: false,
                reactions: false,
                max_message_bytes: 65_536,
            }),
        })),
    }
}

#[tokio::test]
async fn session_without_credential_metadata_is_rejected() {
    let (pool, _container) = test_pool().await;
    let (_registry, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("connect to coordinator");
    let (_tx, rx) = mpsc::channel(1);
    // Deliberately no `x-kubeclaw-channel-credential` metadata on this
    // request. A real adapter always sets it (architecture spec
    // §6.1/§4.5); this models a connection that skipped it, by bug or by
    // an attacker probing the endpoint directly.
    let result = client.session(ReceiverStream::new(rx)).await;

    let status = result.expect_err("a Session call with no credential metadata must be rejected");
    assert_eq!(status.code(), tonic::Code::Unauthenticated);
}

#[tokio::test]
async fn a_credential_that_does_not_match_the_instance_is_rejected_but_the_right_one_is_not() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-cred", "the-real-credential").await;
    let (registry, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new()).await;

    // Negative: wrong credential for an instance that DOES exist.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-cred")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut().insert(
            CRED_HEADER,
            MetadataValue::try_from("wrong-credential").unwrap(),
        );
        // The RPC itself still returns Ok (the stream is opened before the
        // first frame is even read) -- rejection shows up as the
        // connection never being attached to the registry at all.
        let _resp = client.session(req).await.unwrap();
        drop(tx);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        registry.route_end(
            "chan-cred",
            OutboundEnd {
                turn_id: "t".to_string(),
                text: "x".to_string(),
                attachments: vec![],
                error: None,
            },
        ),
        RouteOutcome::UnknownInstance,
        "a wrong credential must never result in the instance being attached"
    );

    // Positive control: the SAME instance, presenting the credential it was
    // actually seeded with, does attach -- proving the negative result
    // above is really about credential mismatch, not e.g. registry.rs
    // rejecting "chan-cred" for some unrelated reason.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-cred")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut().insert(
            CRED_HEADER,
            MetadataValue::try_from("the-real-credential").unwrap(),
        );
        let _resp = client.session(req).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            registry.route_end(
                "chan-cred",
                OutboundEnd {
                    turn_id: "t2".to_string(),
                    text: "x".to_string(),
                    attachments: vec![],
                    error: None,
                },
            ),
            RouteOutcome::Delivered,
            "the correct credential must attach the instance"
        );
        drop(tx);
    }
}

#[tokio::test]
async fn reconnect_redelivers_a_buffered_turn_end_exactly_once() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-1", "cred").await;
    let (registry, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new()).await;

    // First connection registers "chan-1" then is dropped without the
    // coordinator ever managing to deliver a turn result.
    {
        let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
            .await
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        tx.send(register_msg("chan-1")).await.unwrap();
        let mut req = Request::new(ReceiverStream::new(rx));
        req.metadata_mut()
            .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
        let _resp = client.session(req).await.unwrap();
        // Dropping `tx` at the end of this scope closes the request stream,
        // which the server observes as the connection ending.
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    // While "chan-1" has no live connection, something routes a turn result
    // to it -- e.g. a schedule firing (M2a §6.3) with nobody listening yet.
    let outcome = registry.route_end(
        "chan-1",
        OutboundEnd {
            turn_id: "turn-42".to_string(),
            text: "the fare dropped".to_string(),
            attachments: vec![],
            error: None,
        },
    );
    assert_eq!(outcome, RouteOutcome::Buffered);

    // Reconnect under the same instance_id and confirm the buffered result
    // arrives, deduplicated by turn_id -- exactly the architecture spec
    // §7.2 contract this test is named for.
    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(4);
    tx.send(register_msg("chan-1")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound = client.session(req).await.unwrap().into_inner();

    let delivered = tokio::time::timeout(Duration::from_secs(5), inbound.message())
        .await
        .expect("must not time out")
        .expect("stream must not error")
        .expect("the buffered turn result must be redelivered");
    match delivered.payload {
        Some(coordinator_msg::Payload::OutboundEnd(e)) => assert_eq!(e.turn_id, "turn-42"),
        other => panic!("expected OutboundEnd, got {other:?}"),
    }
    drop(tx);
}

#[tokio::test]
async fn an_inbound_message_drives_a_real_turn_and_the_reply_is_delivered_back() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-turn", "cred").await;
    link_identity_with_grants(&pool, "chan-turn", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello ".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-turn")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    // Drain messages until OutboundEnd -- the coordinator may or may not
    // send OutboundStart/OutboundChunk first depending on timing, but the
    // terminal message is always OutboundEnd (architecture §7.2).
    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("must receive OutboundEnd within 10s");

    assert_eq!(end.text, "hello alice");
    assert!(end.error.is_none(), "a normal reply must carry no error");

    // Positive control: the turn really went through this connection's
    // registry (not some other, unrelated delivery path) -- a second
    // delivery of the identical turn_id is deduplicated, which is only
    // possible if the first one was actually recorded as delivered.
    assert_eq!(
        registry.route_end(
            "chan-turn",
            OutboundEnd {
                turn_id: end.turn_id.clone(),
                text: "replay".to_string(),
                attachments: vec![],
                error: None,
            },
        ),
        RouteOutcome::Deduped
    );
    drop(tx);
}

/// M2b Task 6 (architecture §4.2, §7 step 3) closes the gap this test used
/// to encode: an unlinked identity no longer gets refused, it falls back
/// to the built-in anonymous principal and the turn runs normally --
/// "a conversation and zero tools" (proven by `anonymous.rs`'s dedicated
/// tests), not silence and not a rejection either. Renamed and rewritten
/// from `an_inbound_message_from_an_unlinked_identity_is_denied_not_silently_dropped`,
/// which asserted the now-closed rejection.
#[tokio::test]
async fn an_inbound_message_from_an_unlinked_identity_falls_back_to_anonymous_not_silently_dropped()
{
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-noid", "cred").await;
    // Deliberately no identity linked for "ghost" on this channel instance.
    // Anonymous quota fails closed with no bucket (Task 6) -- provision the
    // channel's own bucket so this test proves the FALLBACK succeeds, not
    // that it trades one denial (unlinked identity) for another (quota).
    insert_channel_llm_turn_bucket(&pool, "chan-noid").await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello anonymous".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-noid")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "ghost".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("an unlinked identity must still get a terminal reply, not silence");

    assert!(
        end.error.is_none(),
        "an unlinked identity must fall back to anonymous and complete the turn, not error: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello anonymous",
        "the control must show the turn actually ran to completion for the anonymous principal"
    );

    // This is not "every turn is silently accepted now": a channel
    // demanding verified identity is still refused outright, even for this
    // same kind of unlinked identity -- see
    // `a_channel_demanding_verified_identity_is_refused_because_verification_is_unimplemented`
    // below, which still passes unmodified. The `end.text` equality above
    // is this test's own positive control: it proves the turn actually ran
    // to completion for the anonymous principal, not merely that no error
    // was set.
    let _ = registry; // keep the registry alive for the duration of the test
    drop(tx);
}

/// An `LlmProvider` that panics instead of answering -- the only way to
/// exercise Task 10's `handle_inbound` panic-recovery fix without an
/// actual bug in `run_turn`'s own call graph. `FakeLlm` (used by every
/// other test in this file) has no way to do this, which is why
/// `spawn_server` above was made generic rather than adding a panic mode
/// to `FakeLlm` itself -- this is test-only behavior with exactly one
/// caller.
struct PanickingLlm;

#[async_trait::async_trait]
impl kubeclaw_coordinator::LlmProvider for PanickingLlm {
    async fn complete(
        &self,
        _req: kubeclaw_coordinator::llm::CompletionRequest,
    ) -> anyhow::Result<kubeclaw_coordinator::llm::CompletionStream> {
        panic!("PanickingLlm: injected panic for Task 10's handle_inbound recovery test");
    }
}

/// Task 10 fix 2b (regression): before this fix, a panic inside
/// `handle_inbound` after `sink.bind_turn` -- here, triggered by the LLM
/// call `run_turn_body` makes mid-turn -- left the adapter with no
/// `OutboundEnd` at all: it would wait on `inbound_stream.message()`
/// forever, which is exactly the "silent drop" this codebase's design
/// forbids. `handle_inbound`'s `catch_unwind` plus its `bound` flag must
/// now release the adapter itself with a terminal error.
///
/// Without the fix, this test would hang until the `tokio::time::timeout`
/// below elapses and then fail with "must receive a terminal message
/// instead of hanging" -- a real failure, not a test that cannot fail.
#[tokio::test]
async fn a_panicking_turn_still_delivers_a_terminal_message_instead_of_hanging() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-panic", "cred").await;
    link_identity_with_grants(&pool, "chan-panic", "alice-native", &[]).await;

    let (registry, addr) = spawn_server(pool, PanickingLlm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-panic")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("a panicking turn must receive a terminal message instead of hanging");

    assert!(
        end.error.is_some(),
        "a panic recovered mid-turn must surface as a turn error, not a normal reply"
    );
    let _ = registry; // keep the registry alive for the duration of the test
    drop(tx);
}

/// The fail-closed guard for unimplemented signature verification
/// (architecture spec §7 step 2; M2a accepted risk, deferred to M2c).
///
/// A channel whose manifest sets `verified_identity = true` is asserting
/// "trust my claim about which user this is, I have signed it". The
/// coordinator cannot check that signature -- `signed_payload` is verified
/// nowhere -- so it must refuse the turn rather than silently trust an
/// unverified claim. Before the guard existed, `verified_identity` was read
/// by nothing at all, so an operator who set it got exactly no verification
/// while believing identities were checked.
#[tokio::test]
async fn a_channel_demanding_verified_identity_is_refused_because_verification_is_unimplemented() {
    let (pool, _container) = test_pool().await;
    insert_channel_requiring_verified_identity(&pool, "chan-verified", "cred").await;
    // The identity IS linked and fully resolvable -- so a refusal here can
    // only come from the verified_identity guard, never from a failed
    // identity lookup.
    link_identity_with_grants(&pool, "chan-verified", "alice-native", &[]).await;

    let (registry, addr) = spawn_server(pool, FakeLlm::scripted(vec![]), HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-verified")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            // Even a non-empty signed_payload must not help: nothing
            // verifies it, which is the entire point of the guard.
            signed_payload: vec![1, 2, 3],
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("a refused turn must still receive a terminal message instead of hanging");

    let err = end
        .error
        .expect("a channel demanding verified identity must be refused, not answered");
    assert!(
        err.message.contains("verified identity"),
        "the refusal should name the reason: {err:?}"
    );
    assert!(
        end.text.is_empty(),
        "the turn must never have run -- any reply text means the guard let it through: {:?}",
        end.text
    );
    let _ = registry;
    drop(tx);
}

/// Positive control for the test above, and the reason it cannot pass
/// vacuously: an otherwise-identical channel with `verified_identity =
/// false` must still complete a turn normally. Without this, the refusal
/// test would also pass if the coordinator had simply stopped processing
/// every inbound message.
#[tokio::test]
async fn a_channel_not_demanding_verified_identity_still_completes_a_turn() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-unverified", "cred").await;
    link_identity_with_grants(&pool, "chan-unverified", "alice-native", &[]).await;

    // A real scripted reply, so this control proves the turn RAN to
    // completion -- an empty script errors out, which would make the
    // control fail for a reason unrelated to the guard under test.
    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hello alice".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg("chan-unverified")).await.unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    let end = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            if let Some(coordinator_msg::Payload::OutboundEnd(e)) = msg.payload {
                return e;
            }
        }
    })
    .await
    .expect("an ordinary channel must complete its turn");

    assert!(
        end.error.is_none(),
        "a channel that does not demand verified identity must not be refused: {:?}",
        end.error
    );
    assert_eq!(
        end.text, "hello alice",
        "the control must show the turn ran to completion, not merely that it wasn't refused"
    );
    let _ = registry;
    drop(tx);
}

/// Architecture §6.1: a channel declaring `streaming: false` receives one
/// buffered `OutboundEnd`, not a stream of deltas each adapter has to
/// discard itself.
///
/// This was dead until M2b: `ConnectionRegistry` recorded what every
/// channel negotiated and `features()` had no production caller at all, so
/// the declaration was collected and ignored.
#[tokio::test]
async fn a_non_streaming_channel_receives_no_chunks_only_a_final_end() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-nostream", "cred").await;
    link_identity_with_grants(&pool, "chan-nostream", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hel".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("lo".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg_with_streaming("chan-nostream", false))
        .await
        .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    let (saw_chunk, end) = tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_chunk = false;
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            match msg.payload {
                Some(coordinator_msg::Payload::OutboundChunk(_)) => saw_chunk = true,
                Some(coordinator_msg::Payload::OutboundEnd(e)) => return (saw_chunk, e),
                _ => {}
            }
        }
    })
    .await
    .expect("a non-streaming channel must still receive its terminal message");

    assert!(
        !saw_chunk,
        "a channel that declared streaming:false must receive no OutboundChunk"
    );
    assert_eq!(
        end.text, "hello",
        "the full text must arrive in the OutboundEnd instead: {end:?}"
    );
    let _ = registry;
    drop(tx);
}

/// Positive control for the test above. Without it, that assertion would
/// also pass if chunks had stopped being sent to EVERY channel -- which is
/// the more likely way to break this, since the suppression lives in one
/// shared code path.
#[tokio::test]
async fn a_streaming_channel_still_receives_its_chunks() {
    let (pool, _container) = test_pool().await;
    insert_channel(&pool, "chan-stream", "cred").await;
    link_identity_with_grants(&pool, "chan-stream", "alice-native", &[]).await;

    let llm = FakeLlm::scripted(vec![vec![
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("hel".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::TextDelta("lo".to_string()),
        kubeclaw_coordinator::llm::StreamEvent::End {
            stop_reason: "end_turn".to_string(),
        },
    ]]);
    let (registry, addr) = spawn_server(pool, llm, HashMap::new()).await;

    let mut client = ChannelServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let (tx, rx) = mpsc::channel(8);
    tx.send(register_msg_with_streaming("chan-stream", true))
        .await
        .unwrap();
    let mut req = Request::new(ReceiverStream::new(rx));
    req.metadata_mut()
        .insert(CRED_HEADER, MetadataValue::try_from("cred").unwrap());
    let mut inbound_stream = client.session(req).await.unwrap().into_inner();

    tx.send(ChannelMsg {
        payload: Some(channel_msg::Payload::Inbound(Inbound {
            conversation_ref: "conv-1".to_string(),
            native_identity: "alice-native".to_string(),
            text: "hi there".to_string(),
            attachments: vec![],
            reply_to: String::new(),
            idempotency_key: "k1".to_string(),
            ts: 0,
            signed_payload: vec![],
        })),
    })
    .await
    .unwrap();

    let saw_chunk = tokio::time::timeout(Duration::from_secs(10), async {
        let mut saw_chunk = false;
        loop {
            let msg = inbound_stream
                .message()
                .await
                .expect("stream must not error")
                .expect("stream must not end before OutboundEnd");
            match msg.payload {
                Some(coordinator_msg::Payload::OutboundChunk(_)) => saw_chunk = true,
                Some(coordinator_msg::Payload::OutboundEnd(_)) => return saw_chunk,
                _ => {}
            }
        }
    })
    .await
    .expect("turn must complete");

    assert!(
        saw_chunk,
        "a channel that declared streaming:true must still receive its chunks"
    );
    let _ = registry;
    drop(tx);
}
