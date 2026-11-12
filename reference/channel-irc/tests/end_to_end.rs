//! Integration test (Task 5): drives the real, built `kubeclaw-channel-irc`
//! binary against a fake IRC server (bare TCP behind the CONNECT-tunnel
//! framing, playing Ergo's part) and a fake in-process coordinator (gRPC),
//! proving:
//!
//! - a `PING` mid-registration gets a `PONG` before the handshake
//!   completes (I9 / Task 2's controller ruling);
//! - a tagged, addressed channel message arrives at the coordinator with
//!   `native_identity` = the SASL account (I6/I7/I10);
//! - an untagged one arrives with an empty `native_identity` -- the spec
//!   §3 integration line (I6, trimmed 2026-09-26: forwarded regardless of
//!   the account tag, never suppressed);
//! - an `OutboundEnd` produces a `PRIVMSG` back to the right target;
//! - an `OutboundEnd` carrying an error posts the fixed `IRC_ERROR_TEXT`
//!   instead of its own detail, in a channel exactly like a normal reply
//!   (no suppression, I6 spec delta);
//! - the 60s keepalive (I9) is injectable and short in tests
//!   (`KUBECLAW_IRC_PING_INTERVAL_SECS`).
//!
//! Modelled on `reference/channel-matrix/tests/conformance.rs`'s pattern of
//! building the real binary and spawning it as a child process. `Registration`
//! is exercised for real (Task 2), and the CONNECT/TLS transport is real
//! too: the fake Ergo presents an `rcgen` self-signed certificate (see
//! `tests/support/mod.rs`'s `TestTlsIdentity`) and the adapter is pointed at
//! its CA via `KUBECLAW_IRC_CA_FILE` -- I3 ("certificate verification is
//! never disabled") holds in this test exactly as it does in production.

#[path = "support/mod.rs"]
mod support;

use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_proto::channel::{
    channel_msg::Payload as ChannelPayload,
    channel_service_server::{ChannelService, ChannelServiceServer},
    coordinator_msg::Payload as CoordinatorPayload,
    ChannelMsg, CoordinatorMsg, Error as ProtoError, Inbound, OutboundEnd, OutboundStart,
};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Server, Request, Response, Status, Streaming};

fn wrap(payload: CoordinatorPayload) -> CoordinatorMsg {
    CoordinatorMsg {
        payload: Some(payload),
    }
}

/// A fake coordinator that forwards every `Inbound` it sees onto
/// `inbound_tx`, and separately forwards whatever the test pushes onto
/// `reply_rx` back down the same gRPC stream -- lets the test script the
/// coordinator's replies dynamically, based on what it actually received,
/// rather than a fixed canned script.
struct FakeCoordinator {
    inbound_tx: mpsc::Sender<Inbound>,
    reply_rx: Mutex<Option<mpsc::Receiver<CoordinatorMsg>>>,
}

#[tonic::async_trait]
impl ChannelService for FakeCoordinator {
    type SessionStream = ReceiverStream<Result<CoordinatorMsg, Status>>;

    async fn delete_conversation(
        &self,
        _request: tonic::Request<kubeclaw_proto::channel::DeleteConversationRequest>,
    ) -> Result<tonic::Response<kubeclaw_proto::channel::DeleteConversationResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented("DeleteConversation is not part of this fake"))
    }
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
        let (tx, rx) = mpsc::channel(16);
        let inbound_tx = self.inbound_tx.clone();
        let mut reply_rx = self
            .reply_rx
            .lock()
            .await
            .take()
            .expect("this test drives exactly one session");

        tokio::spawn(async move {
            let read_task = async {
                while let Ok(Some(msg)) = inbound_stream.message().await {
                    if let Some(ChannelPayload::Inbound(inb)) = msg.payload {
                        if inbound_tx.send(inb).await.is_err() {
                            break;
                        }
                    }
                }
            };
            let forward_task = async {
                while let Some(reply) = reply_rx.recv().await {
                    if tx.send(Ok(reply)).await.is_err() {
                        break;
                    }
                }
            };
            tokio::join!(read_task, forward_task);
        });

        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

const IRC_ERROR_TEXT: &str = "Sorry, something went wrong processing that message.";

#[tokio::test(flavor = "multi_thread")]
async fn ping_mid_registration_addressed_messages_and_replies() {
    let adapter_bin = support::channel_irc_binary();

    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();

    let (inbound_tx, mut inbound_rx) = mpsc::channel::<Inbound>(8);
    let (reply_tx, reply_rx) = mpsc::channel::<CoordinatorMsg>(8);
    let coordinator = FakeCoordinator {
        inbound_tx,
        reply_rx: Mutex::new(Some(reply_rx)),
    };
    let coordinator_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator_addr = coordinator_listener.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(coordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                coordinator_listener,
            )),
    );

    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("cred");
    let irc_pass_path = dir.path().join("irc-pass");
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&cred_path, "cred-token").unwrap();
    std::fs::write(&irc_pass_path, "hunter2").unwrap();
    std::fs::write(&broker_token_path, "tunnel-tok").unwrap();

    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-test")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", tls.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        // Test-only timing seam (see tests/support/mod.rs's doc comment):
        // the keepalive must fire fast enough for a test to observe it (I9).
        // TLS itself is real -- see `tls` above.
        .env("KUBECLAW_IRC_PING_INTERVAL_SECS", "2")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;

    // ---- scenario: PING mid-registration gets a PONG before the 001 ----
    // The three initial lines (CAP LS/NICK/USER) are sent synchronously by
    // the adapter before it ever reads anything back from us, so they must
    // be drained first -- only then is a PING from us genuinely "mid-
    // registration" (state AwaitingCapLs, well before the 001 welcome).
    ergo.read_initial_registration_lines().await;
    ergo.expect_ping_answered_immediately("mid-reg-1").await;

    ergo.finish_registration(&["#kubeclaw"]).await;

    // ---- scenario: a tagged addressed channel message carries the
    // account as native_identity ----
    ergo.write_line(
        "@msgid=e2e-1;account=alice :alice!a@h PRIVMSG #kubeclaw :kubeclaw: hello tagged",
    )
    .await;
    let inbound1 = tokio::time::timeout(Duration::from_secs(10), inbound_rx.recv())
        .await
        .expect("timed out waiting for the tagged Inbound")
        .expect("inbound channel closed early");
    assert_eq!(inbound1.conversation_ref, "chan:#kubeclaw");
    assert_eq!(inbound1.native_identity, "alice");
    assert_eq!(inbound1.text, "hello tagged");
    assert_eq!(inbound1.idempotency_key, "e2e-1");

    reply_tx
        .send(wrap(CoordinatorPayload::OutboundStart(OutboundStart {
            turn_id: "turn-1".to_string(),
            conversation_ref: inbound1.conversation_ref.clone(),
            ..Default::default()
        })))
        .await
        .unwrap();
    reply_tx
        .send(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
            turn_id: "turn-1".to_string(),
            text: "hello back".to_string(),
            attachments: vec![],
            error: None,
            ..Default::default()
        })))
        .await
        .unwrap();

    // ---- scenario: OutboundEnd produces a PRIVMSG back to the right target ----
    let reply1 = ergo.read_line_handling_pings().await;
    assert_eq!(reply1, "PRIVMSG #kubeclaw :hello back");

    // ---- scenario: an untagged addressed message carries an empty
    // native_identity -- forwarded regardless, not suppressed (I6 delta) ----
    ergo.write_line("@msgid=e2e-2 :bob!b@h PRIVMSG #kubeclaw :kubeclaw: hello untagged")
        .await;
    let inbound2 = tokio::time::timeout(Duration::from_secs(10), inbound_rx.recv())
        .await
        .expect("timed out waiting for the untagged Inbound")
        .expect("inbound channel closed early");
    assert_eq!(inbound2.conversation_ref, "chan:#kubeclaw");
    assert_eq!(
        inbound2.native_identity, "",
        "no account tag => empty native_identity"
    );
    assert_eq!(inbound2.text, "hello untagged");
    assert_eq!(inbound2.idempotency_key, "e2e-2");

    reply_tx
        .send(wrap(CoordinatorPayload::OutboundStart(OutboundStart {
            turn_id: "turn-2".to_string(),
            conversation_ref: inbound2.conversation_ref.clone(),
            ..Default::default()
        })))
        .await
        .unwrap();
    reply_tx
        .send(wrap(CoordinatorPayload::OutboundEnd(OutboundEnd {
            turn_id: "turn-2".to_string(),
            text: "irrelevant, never sent".to_string(),
            attachments: vec![],
            error: Some(ProtoError {
                code: "boom".to_string(),
                message: "stack trace or secret-shaped detail".to_string(),
            }),
            ..Default::default()
        })))
        .await
        .unwrap();

    // ---- scenario: an OutboundEnd with an error in a channel posts
    // IRC_ERROR_TEXT, exactly like a normal reply (no suppression) ----
    let reply2 = ergo.read_line_handling_pings().await;
    assert_eq!(reply2, format!("PRIVMSG #kubeclaw :{IRC_ERROR_TEXT}"));

    // ---- scenario: the keepalive is injectable and short -- with a 2s
    // interval, the adapter's own PING must arrive well within this
    // test's patience, proving KUBECLAW_IRC_PING_INTERVAL_SECS actually
    // took effect rather than the real 60s default ----
    let keepalive = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let line = ergo.read_line().await;
            if line.starts_with("PING") {
                return line;
            }
        }
    })
    .await
    .expect("timed out waiting for the adapter's own keepalive PING");
    ergo.write_line(&keepalive.replacen("PING", "PONG", 1))
        .await;

    let _ = adapter.kill().await;
}

/// A fake broker that always answers the CONNECT request with `403
/// Forbidden`, counting how many connections it ever accepts.
async fn fake_403_broker(listener: TcpListener, connections_seen: Arc<AtomicUsize>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        connections_seen.fetch_add(1, Ordering::SeqCst);
        tokio::spawn(async move {
            let mut buf = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                if sock.read_exact(&mut byte).await.is_err() {
                    return;
                }
                buf.push(byte[0]);
                if buf.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            let _ = sock.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
        });
    }
}

/// I15: a CONNECT 403 (the token itself is bad) logs the one distinct,
/// actionable message and backs off at the slow, capped
/// [`kubeclaw_channel_irc::TOKEN_REJECTED_BACKOFF`] rate (5 minutes) --
/// never a tight loop. The positive control for this (a 200 that
/// proceeds all the way through registration and message exchange) is
/// `ping_mid_registration_addressed_messages_and_replies` above; this test
/// differs only in the broker's response to CONNECT.
#[tokio::test(flavor = "multi_thread")]
async fn a_403_tunnel_rejection_logs_the_remint_message_and_backs_off_slowly() {
    let adapter_bin = support::channel_irc_binary();

    let broker_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let broker_addr = broker_listener.local_addr().unwrap();
    let connections_seen = Arc::new(AtomicUsize::new(0));
    tokio::spawn(fake_403_broker(broker_listener, connections_seen.clone()));

    // A minimal coordinator: accepts sessions and does nothing further --
    // this test is entirely about the IRC-side tunnel connect, not the
    // gRPC link, but the adapter still needs somewhere to Register.
    let coordinator_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator_addr = coordinator_listener.local_addr().unwrap();
    struct NoopCoordinator;
    #[tonic::async_trait]
    impl ChannelService for NoopCoordinator {
        type SessionStream = ReceiverStream<Result<CoordinatorMsg, Status>>;

        async fn delete_conversation(
            &self,
            _request: tonic::Request<kubeclaw_proto::channel::DeleteConversationRequest>,
        ) -> Result<tonic::Response<kubeclaw_proto::channel::DeleteConversationResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("DeleteConversation is not part of this fake"))
        }
        async fn history(
            &self,
            _request: tonic::Request<kubeclaw_proto::channel::HistoryRequest>,
        ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented(
                "History is not part of this fake",
            ))
        }
        async fn session(
            &self,
            _request: Request<Streaming<ChannelMsg>>,
        ) -> Result<Response<Self::SessionStream>, Status> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(Response::new(ReceiverStream::new(rx)))
        }
    }
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(NoopCoordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                coordinator_listener,
            )),
    );

    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("cred");
    let irc_pass_path = dir.path().join("irc-pass");
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&cred_path, "cred-token").unwrap();
    std::fs::write(&irc_pass_path, "hunter2").unwrap();
    std::fs::write(&broker_token_path, "a-rejected-token").unwrap();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-403-test")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", broker_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("KUBECLAW_IRC_TARGET", "irc-ergo.example:6697")
        .env("KUBECLAW_IRC_SERVER_NAME", "irc-ergo.example")
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        // No TLS setup needed here: the fake broker denies the CONNECT
        // itself (403), so the adapter never gets far enough to call
        // `wrap_tls` at all.
        // tracing_subscriber::fmt::init()'s default writer is stdout, not
        // stderr -- this is the log capture, not a debugging stream.
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    // Comfortably long enough to observe a hot loop if there were one
    // (many connections in a few seconds), but nowhere near
    // TOKEN_REJECTED_BACKOFF's real 5 minutes.
    tokio::time::sleep(Duration::from_secs(3)).await;

    let _ = adapter.start_kill();
    let output = adapter
        .wait_with_output()
        .await
        .expect("waiting for the adapter to exit");
    let log_text = String::from_utf8_lossy(&output.stdout);

    assert!(
        log_text.contains("tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"),
        "expected the distinct I15 rejection message in the adapter's log, got:\n{log_text}"
    );
    assert_eq!(
        connections_seen.load(Ordering::SeqCst),
        1,
        "a 403 must back off at the slow, capped rate -- not retry in a tight loop"
    );
}

/// I3 positive control: "certificate verification is never disabled".
/// A fake Ergo presents a certificate signed by a CA the adapter was never
/// told to trust -- `KUBECLAW_IRC_CA_FILE` points at a completely
/// unrelated identity's CA. `AUTHENTICATE` (SASL) only happens over the
/// encrypted channel *after* a successful TLS handshake, so a handshake
/// that fails on the client's own certificate verification is itself the
/// proof the adapter never reached (and could never have reached)
/// `AUTHENTICATE` -- there is no plaintext fallback to fall through to.
/// This also proves the adapter treats the failure as a connection
/// failure (backs off and retries) rather than silently succeeding.
#[tokio::test(flavor = "multi_thread")]
async fn an_untrusted_cert_fails_the_handshake_and_the_adapter_never_reaches_authenticate() {
    let adapter_bin = support::channel_irc_binary();

    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();

    let coordinator_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let coordinator_addr = coordinator_listener.local_addr().unwrap();
    struct NoopCoordinator;
    #[tonic::async_trait]
    impl ChannelService for NoopCoordinator {
        type SessionStream = ReceiverStream<Result<CoordinatorMsg, Status>>;

        async fn delete_conversation(
            &self,
            _request: tonic::Request<kubeclaw_proto::channel::DeleteConversationRequest>,
        ) -> Result<tonic::Response<kubeclaw_proto::channel::DeleteConversationResponse>, tonic::Status> {
            Err(tonic::Status::unimplemented("DeleteConversation is not part of this fake"))
        }
        async fn history(
            &self,
            _request: tonic::Request<kubeclaw_proto::channel::HistoryRequest>,
        ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status>
        {
            Err(tonic::Status::unimplemented(
                "History is not part of this fake",
            ))
        }
        async fn session(
            &self,
            _request: Request<Streaming<ChannelMsg>>,
        ) -> Result<Response<Self::SessionStream>, Status> {
            let (_tx, rx) = mpsc::channel(1);
            Ok(Response::new(ReceiverStream::new(rx)))
        }
    }
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(NoopCoordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                coordinator_listener,
            )),
    );

    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("cred");
    let irc_pass_path = dir.path().join("irc-pass");
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&cred_path, "cred-token").unwrap();
    std::fs::write(&irc_pass_path, "hunter2").unwrap();
    std::fs::write(&broker_token_path, "tunnel-tok").unwrap();

    // The fake Ergo will present THIS identity's certificate...
    let served = support::TestTlsIdentity::generate();
    // ...but the adapter is told to trust a completely different,
    // unrelated CA -- one that never signed `served`'s certificate.
    let trusted = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-untrusted-cert-test")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", trusted.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    // Accept the CONNECT exactly like FakeErgoConn does, but drive the TLS
    // handshake with `served`'s identity directly rather than going through
    // FakeErgoConn: a real IRC exchange never happens on this connection --
    // the handshake itself must fail first.
    let (mut sock, _) = tokio::time::timeout(Duration::from_secs(10), ergo_listener.accept())
        .await
        .expect("timed out waiting for the adapter's CONNECT")
        .expect("accepting the adapter's connection");
    support::consume_connect_and_reply_ok(&mut sock).await;

    let handshake = served.try_accept(sock).await;
    assert!(
        handshake.is_err(),
        "expected the adapter's client-side certificate verification to abort the handshake \
         against a cert signed by an untrusted CA, got a successful handshake instead"
    );

    // The adapter must treat this as an ordinary connection failure and
    // retry -- not hang, and not silently treat the aborted handshake as
    // success -- proving a second CONNECT attempt arrives.
    let reconnected = tokio::time::timeout(Duration::from_secs(5), ergo_listener.accept())
        .await
        .is_ok();
    assert!(
        reconnected,
        "expected the adapter to back off and retry after a failed TLS handshake, \
         not hang or silently proceed"
    );

    let _ = adapter.kill().await;
}
