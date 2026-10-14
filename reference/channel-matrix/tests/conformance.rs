//! Conformance test (spec `docs/specs/2026-09-23-v2-m2d-matrix.md` §8): drives
//! the real, built `kubeclaw-channel-matrix` binary against a wiremock server
//! standing in for the broker + Matrix homeserver.
//!
//! Two tiers, per fix round 1's controller ruling:
//!
//! - `channel_matrix_conforms_to_the_shared_protocol_suite` drives
//!   `conformance/channel`'s own generic `run_channel_suite_on` harness --
//!   the same one `channel-http` (via
//!   `conformance/channel/tests/reference_adapter.rs`), `channel-irc` and
//!   `channel-web` (each via their own `tests/conformance.rs`) are each
//!   independently checked against -- and asserts `report.failed.is_empty()`
//!   across all 7 checks. This only
//!   became possible once `conformance/channel`'s
//!   `native_identity_unnamespaced` check was narrowed (fix round 1, item
//!   2) to reject only a pre-applied `channel:` prefix rather than any `:`
//!   or `/`; before that, a Matrix mxid (`@user:server`) would fail this
//!   check for every conforming adapter, for reasons that had nothing to
//!   do with conformance.
//! - `channel_matrix_maps_fields_and_routes_replies_by_turn_id` is a small
//!   purpose-built fake coordinator covering what the shared suite
//!   structurally cannot, even now that `conformance/channel`'s own harness
//!   sends a real `OutboundStart` before every `OutboundEnd` (fix round 3,
//!   item 3 -- matching the real coordinator's unconditional
//!   `RegistryOutboundSink::send_start`, `crates/coordinator/src/channel/
//!   sink.rs`): field-by-field `Inbound` mapping (spec §5 --
//!   `conversation_ref`, `native_identity`, `text`, `idempotency_key`,
//!   `signed_payload`, `ts`; the shared suite's `native_identity_unnamespaced`
//!   check only asserts the *absence* of a pre-applied `channel:` prefix,
//!   nothing about the other fields), and the concrete `txn = turn_id`
//!   `PUT` path this adapter actually sends (M9), including that a
//!   redelivered `OutboundEnd` lands on the exact same path. The shared
//!   suite's `feature_negotiation_honoured` check proves only that its own
//!   send into the gRPC stream succeeded -- by design it never looks at an
//!   adapter's own HTTP/broker surface (see that check's doc comment in
//!   `conformance/channel/src/lib.rs`), so it cannot prove either of these
//!   on its own. This second test remains for exactly that reason, not
//!   because the shared harness still mishandles `OutboundStart`.
//!
//! Modelled on `conformance/channel/tests/reference_adapter.rs`'s pattern of
//! building the binary explicitly (`CARGO_BIN_EXE_*` only covers binaries
//! owned by the *current* package) and spawning it as a child process.

use std::{path::PathBuf, pin::Pin, process::Stdio, time::Duration};

use kubeclaw_conformance_channel::run_channel_suite_on;
use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload,
    channel_service_server::{ChannelService, ChannelServiceServer},
    coordinator_msg::Payload as CoordinatorPayload,
    ChannelMsg, CoordinatorMsg, Inbound, OutboundEnd, OutboundStart, Redact, Register,
};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tonic::{transport::Server, Request, Response, Status, Streaming};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request as WireRequest, Respond, ResponseTemplate};

/// The turn_id the fake coordinator always uses -- also, per spec M9, the
/// `txn` the adapter must PUT with.
const TURN_ID: &str = "turn-conformance-1";
const ROOM_ID: &str = "!room:server";
const EVENT_ID: &str = "$abc123";
const SENDER: &str = "@alice:kubeclaw.example";
const BOT_USER_ID: &str = "@bot:kubeclaw.example";
const SERVER_NAME: &str = "kubeclaw.example";
const MESSAGE_BODY: &str = "hello bot";
const ORIGIN_SERVER_TS: i64 = 1_700_000_000_000;
const REPLY_TEXT: &str = "hi back";

fn channel_matrix_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-matrix"])
        .status()
        .expect("failed to invoke `cargo build -p kubeclaw-channel-matrix`");
    assert!(status.success(), "building channel-matrix failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // reference/
    path.pop(); // workspace root
    path.push("target/debug/kubeclaw-channel-matrix");
    assert!(
        path.exists(),
        "expected channel-matrix binary at {path:?}; did the package name change?"
    );
    path
}

/// A minimal purpose-built fake coordinator: captures the first `Register`
/// and first `Inbound` it sees onto the given oneshot channels, then
/// replies with `OutboundEnd{turn_id: TURN_ID, text: REPLY_TEXT}` -- twice,
/// simulating a redelivery -- and holds the connection open briefly so the
/// adapter doesn't treat the eventual close as a drop needing reconnect
/// mid-assertions.
struct FakeCoordinator {
    register_tx: Mutex<Option<oneshot::Sender<Register>>>,
    inbound_tx: Mutex<Option<oneshot::Sender<Inbound>>>,
}

type SessionStream = Pin<Box<dyn Stream<Item = Result<CoordinatorMsg, Status>> + Send + 'static>>;

#[tonic::async_trait]
impl ChannelService for FakeCoordinator {
    type SessionStream = SessionStream;

    async fn history(
        &self,
        _request: tonic::Request<kubeclaw_proto::channel::HistoryRequest>,
    ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "History is not part of this fake",
        ))
    }

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let mut inbound_stream = request.into_inner();
        let register_tx = self.register_tx.lock().await.take();
        let inbound_tx = self.inbound_tx.lock().await.take();

        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let register = match inbound_stream.message().await {
                Ok(Some(ChannelMsg {
                    payload: Some(ChannelPayload::Register(r)),
                })) => r,
                other => {
                    panic!("expected Register as the first message, got {other:?}");
                }
            };
            if let Some(rt) = register_tx {
                let _ = rt.send(register);
            }

            loop {
                match inbound_stream.message().await {
                    Ok(Some(ChannelMsg {
                        payload: Some(ChannelPayload::Inbound(inb)),
                    })) => {
                        if let Some(it) = inbound_tx {
                            let _ = it.send(inb);
                        }
                        break;
                    }
                    Ok(Some(_)) => continue,
                    _ => return,
                }
            }

            // The real coordinator sends OutboundStart unconditionally,
            // before every turn's End, regardless of the declared
            // `streaming` feature (`crates/coordinator/src/channel/sink.rs`
            // `send_start`) -- this adapter's `TurnRooms` relies on that to
            // learn a turn's room (fix round 1, item 1), so this fixture
            // sends it too.
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundStart(OutboundStart {
                        turn_id: TURN_ID.to_string(),
                        conversation_ref: ROOM_ID.to_string(),
                        ..Default::default()
                    })),
                }))
                .await;

            let end = OutboundEnd {
                turn_id: TURN_ID.to_string(),
                text: REPLY_TEXT.to_string(),
                attachments: vec![],
                error: None,
                ..Default::default()
            };
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundEnd(end.clone())),
                }))
                .await;

            // Redelivery: the identical OutboundEnd again, simulating
            // gRPC at-least-once delivery re-sending the same message.
            //
            // This sleep genuinely can't be made event-driven: it isn't
            // waiting on any condition this fixture (the *server* side)
            // could observe -- it exists purely to create temporal
            // separation between the two sends, so the test's own
            // `wait_for_broker_put_count(..., 1)` checkpoint has a real
            // chance to observe "exactly one PUT" before the redelivery's
            // PUT lands too. Removing it risks both PUTs already being
            // recorded by the time the test takes its first look, which
            // would make that checkpoint pass vacuously (or flake) instead
            // of actually distinguishing "one" from "two".
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundEnd(end)),
                }))
                .await;

            // Keeps this connection (and `tx`, which backs the response
            // stream) alive past the test's own assertion window, so the
            // adapter doesn't see a clean close and start an unwanted
            // reconnect while the test is still asserting. Not a wait on
            // any condition -- the test kills the adapter process directly
            // once its assertions finish, well before this elapses, so its
            // exact length is not on this test's critical path.
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

async fn wait_for<T>(rx: oneshot::Receiver<T>, what: &str) -> T {
    tokio::time::timeout(Duration::from_secs(10), rx)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
        .unwrap_or_else(|_| panic!("{what} channel dropped before sending"))
}

/// Polls `condition` (checked repeatedly, roughly every 20ms) until it
/// returns `Some(value)` or `deadline` elapses -- event-driven in place of
/// a fixed sleep, so a test using this finishes as soon as the awaited
/// state is actually reached instead of always waiting out a worst-case
/// guess.
async fn wait_until<T, F, Fut>(deadline: Duration, what: &str, mut condition: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    tokio::time::timeout(deadline, async {
        loop {
            if let Some(v) = condition().await {
                return v;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out after {deadline:?} waiting for {what}"))
}

async fn wait_for_broker_put_count(
    broker: &MockServer,
    deadline: Duration,
    what: &str,
    n: usize,
) -> Vec<WireRequest> {
    wait_until(deadline, what, || async {
        let reqs = broker.received_requests().await.unwrap();
        let puts: Vec<_> = reqs.into_iter().filter(|r| r.method == "PUT").collect();
        (puts.len() >= n).then_some(puts)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_matrix_maps_fields_and_routes_replies_by_turn_id() {
    let adapter_bin = channel_matrix_binary();

    // ---- broker + homeserver stand-in ----
    let broker = MockServer::start().await;

    // The adapter now verifies its own identity (fix round 3, item 2) before
    // the sync loop ever starts -- with no mock here it would hang retrying
    // whoami forever and never reach Register.
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/account/whoami"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"user_id": BOT_USER_ID})),
        )
        .mount(&broker)
        .await;

    let initial_sync_body = serde_json::json!({
        "next_batch": "s1",
        "rooms": {
            "join": {
                ROOM_ID: {
                    "state": { "events": [] },
                    "timeline": {
                        "events": [{
                            "event_id": EVENT_ID,
                            "sender": SENDER,
                            "origin_server_ts": ORIGIN_SERVER_TS,
                            "type": "m.room.message",
                            "content": { "msgtype": "m.text", "body": MESSAGE_BODY },
                        }]
                    }
                }
            }
        }
    });
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/sync"))
        .and(query_param("timeout", "0"))
        .respond_with(ResponseTemplate::new(200).set_body_json(&initial_sync_body))
        .mount(&broker)
        .await;

    // Steady-state long-poll: no new events, ever -- this test only needs
    // the one initial message. Matched separately from the initial sync by
    // its distinct timeout value.
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/sync"))
        .and(query_param("timeout", "30000"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"next_batch": "s1", "rooms": {}})),
        )
        .mount(&broker)
        .await;

    // The reply send -- records every call for the assertions below.
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"event_id": "$sent"})),
        )
        .mount(&broker)
        .await;

    // ---- fake coordinator ----
    let (register_tx, register_rx) = oneshot::channel();
    let (inbound_tx, inbound_rx) = oneshot::channel();
    let coordinator = FakeCoordinator {
        register_tx: Mutex::new(Some(register_tx)),
        inbound_tx: Mutex::new(Some(inbound_tx)),
    };

    // Bound once, here, and served directly from this same listener (never
    // closed and rebound by a discovered port number) -- matches
    // conformance/channel's own `run_channel_suite_on` pattern, and removes
    // the bind-then-rebind race a `bind-to-learn-the-port, then
    // Server::serve(addr)` approach would have, so there is no "is it
    // listening yet" window to sleep through at all.
    let coordinator_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let coordinator_addr = coordinator_listener
        .local_addr()
        .expect("listener has a local addr");
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(coordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                coordinator_listener,
            )),
    );

    // ---- the adapter under test ----
    let cred_dir = tempfile::tempdir().expect("tempdir");
    let credential_path = cred_dir.path().join("credential");
    std::fs::write(&credential_path, "conformance-test-credential").unwrap();
    let broker_token_path = cred_dir.path().join("broker-token");
    std::fs::write(&broker_token_path, "conformance-broker-token").unwrap();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "matrix-conformance")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &credential_path)
        .env(
            "KUBECLAW_BROKER_MATRIX_URL",
            format!("{}/matrix-client", broker.uri()),
        )
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("MATRIX_BOT_USER_ID", BOT_USER_ID)
        .env("MATRIX_SERVER_NAME", SERVER_NAME)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn channel-matrix adapter");

    // ---- check 1: Register first ----
    let register = wait_for(register_rx, "Register").await;
    assert_eq!(register.channel_type, "matrix");
    let features = register.features.expect("Register.features must be set");
    assert!(!features.streaming, "spec §5: streaming: false");
    assert!(!features.threads, "spec M8: threads: false");
    assert!(!features.attachments, "spec §2: attachments: false");
    assert!(
        features.redaction,
        "secret-backends spec §5.3: the adapter declares redaction"
    );

    // ---- check 2: Inbound fields as mapped (spec §5) ----
    let inbound = wait_for(inbound_rx, "Inbound").await;
    assert_eq!(inbound.conversation_ref, ROOM_ID);
    assert_eq!(inbound.native_identity, SENDER);
    assert_eq!(inbound.text, MESSAGE_BODY);
    assert_eq!(inbound.idempotency_key, EVENT_ID);
    assert_eq!(inbound.signed_payload, EVENT_ID.as_bytes().to_vec());
    assert_eq!(inbound.ts, ORIGIN_SERVER_TS);
    assert_eq!(
        inbound.native_message_id, EVENT_ID,
        "the coordinator needs the event id back to redact"
    );

    // ---- check 3 & 4: exactly one PUT with txn = turn_id, and a
    // redelivered End resolves to the same txn ----
    let expected_send_path = format!(
        "/matrix-client{}",
        kubeclaw_channel_matrix::send_path(ROOM_ID, TURN_ID).unwrap()
    );

    // Wait for the first PUT to land.
    let first_puts =
        wait_for_broker_put_count(&broker, Duration::from_secs(5), "the first reply's PUT", 1)
            .await;
    assert_eq!(
        first_puts.len(),
        1,
        "the first reply must produce exactly one PUT"
    );

    // Wait for the redelivered OutboundEnd (sent ~500ms after the first, by
    // FakeCoordinator) to produce its own PUT. This adapter has no local
    // idempotency cache for outbound sends -- it relies on the homeserver's
    // own txn-based dedup (M9), so a redelivered End deterministically
    // produces a second, real PUT call; waiting for a *count* is exact,
    // not a guess at how long "processing" might take.
    let puts = wait_for_broker_put_count(
        &broker,
        Duration::from_secs(5),
        "the redelivered reply's second PUT",
        2,
    )
    .await;
    assert_eq!(
        puts.len(),
        2,
        "the redelivered End must produce exactly one more PUT, not zero and not more than one"
    );
    for put in &puts {
        assert_eq!(
            put.url.path(),
            expected_send_path,
            "every PUT -- including any from the redelivered End -- must use \
             txn = turn_id, landing on the exact same send path: {:?}",
            put.url
        );
        let body: serde_json::Value = serde_json::from_slice(&put.body).unwrap();
        assert_eq!(body["msgtype"], "m.text");
        assert_eq!(body["body"], REPLY_TEXT);
    }

    let _ = adapter.kill().await;
}

/// Feeds `/sync` two distinct real messages, spaced out in wall-clock time,
/// and nothing else -- everything the shared suite's 7 checks need:
///
/// - Call 1 (always the adapter's very first `/sync`, whatever its
///   `timeout` query param) returns message A. This is also the harness's
///   own `IDEMPOTENCY_DEDUP`/`RECONNECT_AFTER_DROP` trigger: `handle_inbound`
///   force-drops the connection after the very first `Inbound` any session
///   ever sees, replying with `OutboundStart` only, no `OutboundEnd` --
///   this adapter has no way to know that turn was never really finished
///   and does not (cannot) resend it, so neither check is decided by
///   message A alone.
/// - Once at least [`SECOND_MESSAGE_DELAY`] has elapsed (comfortably past
///   the adapter's reconnect/re-register, which is a fixed ~500ms backoff),
///   the next call delivers message B, exactly once. This is a fresh,
///   never-before-seen `idempotency_key`, which is what actually decides
///   `IDEMPOTENCY_DEDUP` (first sight of a new key -> pass), and its
///   surrounding round trip is what decides `RECONNECT_AFTER_DROP` (the
///   adapter must have reconnected and re-registered by the time this
///   message's Inbound arrives, or there is no live connection to receive
///   it on).
/// - Every other call returns an empty, no-op sync response.
struct TwoMessagesThenEmpty {
    start: std::time::Instant,
    first_call_done: std::sync::atomic::AtomicBool,
    second_delivered: std::sync::atomic::AtomicBool,
}

// This wall-clock gate genuinely can't be made event-driven: it stands in
// for "the adapter has reconnected and re-registered", a fact about the
// *adapter's* internal gRPC connection state that this `Respond` impl --
// which only ever sees `/sync` HTTP requests against the broker, a
// completely different connection -- has no way to observe or poll for.
// `run_channel_suite_on`'s own report isn't available until the whole 30s
// session ends, so there's no mid-session signal to wait on either. 1500ms
// is comfortably above the adapter's fixed ~500ms reconnect backoff
// (`MIN_BACKOFF` in `src/main.rs`), which is the only other source of
// truth for "how long is enough" available here.
const SECOND_MESSAGE_DELAY: Duration = Duration::from_millis(1500);

impl Respond for TwoMessagesThenEmpty {
    fn respond(&self, _request: &WireRequest) -> ResponseTemplate {
        use std::sync::atomic::Ordering;

        if !self.first_call_done.swap(true, Ordering::SeqCst) {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "next_batch": "s1",
                "rooms": {
                    "join": {
                        "!shared-suite-room-a:server": {
                            "state": { "events": [] },
                            "timeline": {
                                "events": [{
                                    "event_id": "$shared-a",
                                    "sender": SENDER,
                                    "origin_server_ts": ORIGIN_SERVER_TS,
                                    "type": "m.room.message",
                                    "content": { "msgtype": "m.text", "body": "message A" },
                                }]
                            }
                        }
                    }
                }
            }));
        }

        if self.start.elapsed() >= SECOND_MESSAGE_DELAY
            && !self.second_delivered.swap(true, Ordering::SeqCst)
        {
            return ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "next_batch": "s1",
                "rooms": {
                    "join": {
                        "!shared-suite-room-b:server": {
                            "state": { "events": [] },
                            "timeline": {
                                "events": [{
                                    "event_id": "$shared-b",
                                    "sender": SENDER,
                                    "origin_server_ts": ORIGIN_SERVER_TS,
                                    "type": "m.room.message",
                                    "content": { "msgtype": "m.text", "body": "message B" },
                                }]
                            }
                        }
                    }
                }
            }));
        }

        ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"next_batch": "s1", "rooms": {}}))
    }
}

/// Drives `conformance/channel`'s own generic protocol suite against the
/// real, built adapter -- see this file's module doc comment for why this
/// is possible now (item 2's `native_identity_unnamespaced` narrowing) and
/// what it does and doesn't cover.
#[tokio::test(flavor = "multi_thread")]
async fn channel_matrix_conforms_to_the_shared_protocol_suite() {
    let adapter_bin = channel_matrix_binary();

    let broker = MockServer::start().await;
    // Same reasoning as the other test above: the adapter's startup identity
    // check (fix round 3, item 2) needs a whoami mock or it never reaches
    // Register at all.
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/account/whoami"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"user_id": BOT_USER_ID})),
        )
        .mount(&broker)
        .await;
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/sync"))
        .respond_with(TwoMessagesThenEmpty {
            start: std::time::Instant::now(),
            first_call_done: std::sync::atomic::AtomicBool::new(false),
            second_delivered: std::sync::atomic::AtomicBool::new(false),
        })
        .mount(&broker)
        .await;
    // No invites in this fixture, so /join is never called; /send (PUT)
    // may or may not be called (the shared harness's simulated non-streaming
    // reply carries no preceding OutboundStart, so this adapter's own
    // TurnRooms has nothing to route to -- see the module doc comment) --
    // mounted regardless so a call that does happen gets a clean 200
    // rather than an unmatched-request panic.
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"event_id": "$sent"})),
        )
        .mount(&broker)
        .await;

    // Bound once, here, and handed straight to the suite -- never closed
    // and rebound by a discovered port number (matches
    // conformance/channel/tests/reference_adapter.rs's own convention).
    let harness_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let harness_addr = harness_listener
        .local_addr()
        .expect("listener has a local addr");
    let suite = tokio::spawn(run_channel_suite_on(harness_listener));

    let cred_dir = tempfile::tempdir().expect("tempdir");
    let credential_path = cred_dir.path().join("credential");
    std::fs::write(&credential_path, "conformance-test-credential").unwrap();
    let broker_token_path = cred_dir.path().join("broker-token");
    std::fs::write(&broker_token_path, "conformance-broker-token").unwrap();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "matrix-shared-suite")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &credential_path)
        .env(
            "KUBECLAW_BROKER_MATRIX_URL",
            format!("{}/matrix-client", broker.uri()),
        )
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("MATRIX_BOT_USER_ID", BOT_USER_ID)
        .env("MATRIX_SERVER_NAME", SERVER_NAME)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn channel-matrix adapter");

    // run_channel_suite_on always runs its full fixed ~30s session window
    // regardless of how quickly its checks are decided.
    let report = suite
        .await
        .expect("run_channel_suite_on panicked")
        .expect("run_channel_suite_on returned an error");

    let _ = adapter.kill().await;

    assert!(
        report.failed.is_empty(),
        "shared conformance suite findings: {:#?}",
        report.failed
    );
}

/// A coordinator that, after `Register`, asks the adapter to redact one event, and holds the stream open.
struct RedactCoordinator {
    register_tx: Mutex<Option<oneshot::Sender<Register>>>,
}

#[tonic::async_trait]
impl ChannelService for RedactCoordinator {
    type SessionStream = SessionStream;

    async fn history(
        &self,
        _request: tonic::Request<kubeclaw_proto::channel::HistoryRequest>,
    ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "History is not part of this fake",
        ))
    }

    async fn session(
        &self,
        request: Request<Streaming<ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let mut inbound_stream = request.into_inner();
        let register_tx = self.register_tx.lock().await.take();
        let (tx, rx) = mpsc::channel(16);
        tokio::spawn(async move {
            let register = match inbound_stream.message().await {
                Ok(Some(ChannelMsg {
                    payload: Some(ChannelPayload::Register(r)),
                })) => r,
                other => panic!("expected Register as the first message, got {other:?}"),
            };
            if let Some(rt) = register_tx {
                let _ = rt.send(register);
            }
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::Redact(Redact {
                        conversation_ref: ROOM_ID.to_string(),
                        native_message_id: EVENT_ID.to_string(),
                    })),
                }))
                .await;
            // keep the stream open past the assertion window (the test kills the adapter itself)
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn channel_matrix_redacts_the_event_the_coordinator_names() {
    let adapter_bin = channel_matrix_binary();
    let broker = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/account/whoami"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"user_id": BOT_USER_ID})),
        )
        .mount(&broker)
        .await;
    Mock::given(method("GET"))
        .and(path("/matrix-client/_matrix/client/v3/sync"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"next_batch": "s1", "rooms": {}})),
        )
        .mount(&broker)
        .await;
    Mock::given(method("PUT"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"event_id": "$redaction"})),
        )
        .mount(&broker)
        .await;

    let (register_tx, register_rx) = oneshot::channel();
    let coordinator = RedactCoordinator {
        register_tx: Mutex::new(Some(register_tx)),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let coordinator_addr = listener.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(coordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );

    let dir = tempfile::tempdir().unwrap();
    let credential_path = dir.path().join("credential");
    std::fs::write(&credential_path, "conformance-test-credential").unwrap();
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&broker_token_path, "conformance-broker-token").unwrap();
    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "matrix-conformance")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &credential_path)
        .env(
            "KUBECLAW_BROKER_MATRIX_URL",
            format!("{}/matrix-client", broker.uri()),
        )
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("MATRIX_BOT_USER_ID", BOT_USER_ID)
        .env("MATRIX_SERVER_NAME", SERVER_NAME)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn channel-matrix adapter");

    let register = wait_for(register_rx, "Register").await;
    assert!(register.features.expect("features").redaction);

    let expected_path = format!(
        "/matrix-client{}",
        kubeclaw_channel_matrix::redact_path(
            ROOM_ID,
            EVENT_ID,
            &kubeclaw_channel_matrix::redaction_txn_id(EVENT_ID)
        )
        .unwrap()
    );
    let puts =
        wait_for_broker_put_count(&broker, Duration::from_secs(10), "the redaction PUT", 1).await;
    assert_eq!(puts.len(), 1, "one Redact produces exactly one PUT");
    assert_eq!(puts[0].url.path(), expected_path);
    assert_eq!(
        puts[0]
            .headers
            .get("x-kubeclaw-token")
            .map(|v| v.to_str().unwrap()),
        Some("conformance-broker-token")
    );
    let _ = adapter.kill().await;
}
