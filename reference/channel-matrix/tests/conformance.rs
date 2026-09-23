//! Conformance test (spec `docs/specs/2026-09-23-v2-m2d-matrix.md` §8): drives
//! the real, built `kubeclaw-channel-matrix` binary against a wiremock server
//! standing in for the broker + Matrix homeserver, and a small purpose-built
//! fake coordinator (not `conformance/channel`'s generic
//! `run_channel_suite_on`: that harness's `native_identity_unnamespaced`
//! check rejects any identity containing `:`, which every Matrix mxid
//! does -- it was written for channels like `channel-http`/`channel-web`
//! whose native ids are plain usernames, not `@user:server`; applying it
//! here would fail every real Matrix adapter for reasons that have nothing
//! to do with conformance).
//!
//! Modelled on `conformance/channel/tests/reference_adapter.rs`'s pattern of
//! building the binary explicitly (`CARGO_BIN_EXE_*` only covers binaries
//! owned by the *current* package) and spawning it as a child process.
//!
//! Asserts exactly what Task 6's brief calls for:
//! 1. Register arrives first, declaring `channel_type: "matrix"` and
//!    `streaming/threads/attachments: false`.
//! 2. The `Inbound` built from the mocked `/sync` message maps every field
//!    per spec §5.
//! 3. The coordinator's reply produces exactly one `PUT` to `send_path`
//!    with `txn = turn_id`.
//! 4. A redelivered `OutboundEnd` (same `turn_id`) lands on that same `txn`
//!    -- never a different one.

use std::{path::PathBuf, pin::Pin, process::Stdio, time::Duration};

use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload,
    channel_service_server::{ChannelService, ChannelServiceServer},
    coordinator_msg::Payload as CoordinatorPayload,
    ChannelMsg, CoordinatorMsg, Inbound, OutboundEnd, Register,
};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio_stream::{wrappers::ReceiverStream, Stream};
use tonic::{transport::Server, Request, Response, Status, Streaming};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

            let end = OutboundEnd {
                turn_id: TURN_ID.to_string(),
                text: REPLY_TEXT.to_string(),
                attachments: vec![],
                error: None,
            };
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundEnd(end.clone())),
                }))
                .await;

            // Redelivery: the identical OutboundEnd again, simulating
            // gRPC at-least-once delivery re-sending the same message.
            tokio::time::sleep(Duration::from_millis(500)).await;
            let _ = tx
                .send(Ok(CoordinatorMsg {
                    payload: Some(CoordinatorPayload::OutboundEnd(end)),
                }))
                .await;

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

#[tokio::test(flavor = "multi_thread")]
async fn channel_matrix_conforms() {
    let adapter_bin = channel_matrix_binary();

    // ---- broker + homeserver stand-in ----
    let broker = MockServer::start().await;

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

    // ponytail: bind-then-immediately-drop to learn a free port, then let
    // tonic bind it again by address. A single-test harness with nothing
    // else racing for ports; a suite that ran many of these concurrently
    // would need the pre-bound-listener pattern conformance/channel uses.
    let coordinator_addr = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        listener.local_addr().expect("listener has a local addr")
    };
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(coordinator))
            .serve(coordinator_addr),
    );
    // Give the coordinator's listener a moment to actually be up before the
    // adapter dials it.
    tokio::time::sleep(Duration::from_millis(200)).await;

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

    // ---- check 2: Inbound fields as mapped (spec §5) ----
    let inbound = wait_for(inbound_rx, "Inbound").await;
    assert_eq!(inbound.conversation_ref, ROOM_ID);
    assert_eq!(inbound.native_identity, SENDER);
    assert_eq!(inbound.text, MESSAGE_BODY);
    assert_eq!(inbound.idempotency_key, EVENT_ID);
    assert_eq!(inbound.signed_payload, EVENT_ID.as_bytes().to_vec());
    assert_eq!(inbound.ts, ORIGIN_SERVER_TS);

    // ---- check 3 & 4: exactly one PUT with txn = turn_id, and a
    // redelivered End resolves to the same txn ----
    let expected_send_path = format!(
        "/matrix-client{}",
        kubeclaw_channel_matrix::send_path(ROOM_ID, TURN_ID)
    );

    // Wait for the first PUT to land.
    let first_put_seen = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let reqs = broker.received_requests().await.unwrap();
            let puts: Vec<_> = reqs.iter().filter(|r| r.method == "PUT").collect();
            if !puts.is_empty() {
                return puts.len();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no PUT to the send endpoint within 5s");
    assert_eq!(
        first_put_seen, 1,
        "the first reply must produce exactly one PUT"
    );

    // Give the redelivered OutboundEnd (sent ~500ms after the first, by
    // FakeCoordinator) time to be processed.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let reqs = broker.received_requests().await.unwrap();
    let puts: Vec<_> = reqs.iter().filter(|r| r.method == "PUT").collect();
    assert!(
        !puts.is_empty(),
        "expected at least the first PUT to still be recorded"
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
