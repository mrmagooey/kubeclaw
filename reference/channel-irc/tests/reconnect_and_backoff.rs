//! Follow-up integration tests (coordinator review, post-Task-5): pins the
//! two timing-shaped behaviours the original Task 5 test suite only
//! covered indirectly.
//!
//! - **Dead-connection reconnect (I9).** `irc_connection_once`'s
//!   dead-connection bound (`idle_bound`) is now an independent, injectable
//!   parameter (`main.rs`), not merely derived from the ping interval
//!   internally where a test could never pin it directly. With
//!   `KUBECLAW_IRC_PING_INTERVAL_SECS` set small, the *default* relationship
//!   (`idle_bound = 3 * ping_interval`, documented on `irc_connection_once`)
//!   still holds, so this also proves that relationship rather than just
//!   the mechanism in isolation.
//! - **Token-rejected backoff (I15).** `irc_backoff_step`'s
//!   `token_rejected_backoff` is now a parameter (`main.rs`), threaded from
//!   a new `KUBECLAW_IRC_TOKEN_REJECTED_BACKOFF_MS` env var, so a test can
//!   pin it to e.g. 300ms and assert the retry gap deterministically
//!   instead of only bounding a fixed observation window and counting
//!   connections.

#[path = "support/mod.rs"]
mod support;

use std::net::SocketAddr;
use std::process::Stdio;
use std::time::Duration;

use kubeclaw_proto::channel::{
    channel_service_server::{ChannelService, ChannelServiceServer},
    CoordinatorMsg,
};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{transport::Server, Request, Response, Status, Streaming};

/// A coordinator that accepts sessions and does nothing further -- every
/// test in this file is about the IRC-side tunnel connection, not the gRPC
/// link, but the adapter still needs somewhere to Register.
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
    ) -> Result<tonic::Response<kubeclaw_proto::channel::HistoryResponse>, tonic::Status> {
        Err(tonic::Status::unimplemented(
            "History is not part of this fake",
        ))
    }
    async fn session(
        &self,
        _request: Request<Streaming<kubeclaw_proto::channel::ChannelMsg>>,
    ) -> Result<Response<Self::SessionStream>, Status> {
        let (_tx, rx) = mpsc::channel(1);
        Ok(Response::new(ReceiverStream::new(rx)))
    }
}

async fn spawn_noop_coordinator() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(
        Server::builder()
            .add_service(ChannelServiceServer::new(NoopCoordinator))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    addr
}

struct TempSecrets {
    _dir: tempfile::TempDir,
    cred_path: std::path::PathBuf,
    irc_pass_path: std::path::PathBuf,
    broker_token_path: std::path::PathBuf,
}

fn write_temp_secrets() -> TempSecrets {
    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("cred");
    let irc_pass_path = dir.path().join("irc-pass");
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&cred_path, "cred-token").unwrap();
    std::fs::write(&irc_pass_path, "hunter2").unwrap();
    std::fs::write(&broker_token_path, "tunnel-tok").unwrap();
    TempSecrets {
        _dir: dir,
        cred_path,
        irc_pass_path,
        broker_token_path,
    }
}

/// Waits up to `within` for a second connection to land on `listener`.
/// Returns whether one arrived in time.
async fn second_connection_arrives_within(listener: &TcpListener, within: Duration) -> bool {
    tokio::time::timeout(within, listener.accept())
        .await
        .is_ok()
}

// ---------- dead-connection reconnect (I9) ----------

const PING_INTERVAL_SECS: u64 = 1;
/// The default relationship documented on `irc_connection_once`:
/// `idle_bound = 3 * ping_interval`. Not set explicitly via
/// `KUBECLAW_IRC_DEAD_CONNECTION_SECS` in these two tests -- letting it
/// derive from `PING_INTERVAL_SECS` is what proves the *default*
/// relationship holds, not just the override mechanism.
const EXPECTED_IDLE_BOUND: Duration = Duration::from_secs(3 * PING_INTERVAL_SECS);
/// Comfortably past `EXPECTED_IDLE_BOUND` plus the ~500ms `MIN_BACKOFF`
/// reconnect delay, without being so long the test drags.
const RECONNECT_WINDOW: Duration = Duration::from_secs(6);

#[tokio::test(flavor = "multi_thread")]
async fn a_silently_dead_connection_triggers_a_reconnect_within_about_3x_the_ping_interval() {
    let adapter_bin = support::channel_irc_binary();
    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();
    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-dead-conn-test")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", tls.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        .env(
            "KUBECLAW_IRC_PING_INTERVAL_SECS",
            PING_INTERVAL_SECS.to_string(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    // The first connection completes registration, then this test simply
    // stops reading or writing on it -- it holds `ergo` in scope (the
    // socket stays open, never closed) but never sends another byte, not
    // even a reply to the adapter's own keepalive PING. This is exactly
    // the scenario `irc_connection_once`'s doc comment describes as
    // indistinguishable from a live-but-idle connection by any single read.
    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;

    let reconnected = second_connection_arrives_within(&ergo_listener, RECONNECT_WINDOW).await;

    let _ = adapter.kill().await;

    assert!(
        reconnected,
        "expected a second CONNECT attempt within {RECONNECT_WINDOW:?} \
         (idle_bound defaults to {EXPECTED_IDLE_BOUND:?} plus a ~500ms reconnect delay) \
         once the fake Ergo went silent"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn active_traffic_control_the_same_connection_survives_the_same_window() {
    // Positive control for the test above: an otherwise-identical setup,
    // differing only in that the fake Ergo keeps sending its own PING
    // every 500ms (well under EXPECTED_IDLE_BOUND) -- the adapter answers
    // each one (I9: PING is always answered), which is itself an inbound
    // line and so keeps resetting the idle timer. No reconnect must happen.
    let adapter_bin = support::channel_irc_binary();
    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();
    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-dead-conn-control")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", tls.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        .env(
            "KUBECLAW_IRC_PING_INTERVAL_SECS",
            PING_INTERVAL_SECS.to_string(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;

    let keepalive_task = tokio::spawn(async move {
        loop {
            ergo.write_line("PING :ergo-keepalive").await;
            // Reads the adapter's PONG (or transparently answers/counts
            // any of the adapter's own keepalive PINGs interleaved with
            // it -- either way, every read here is itself fresh inbound
            // traffic that resets the idle timer).
            let _ = ergo.read_line_handling_pings().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let reconnected = second_connection_arrives_within(&ergo_listener, RECONNECT_WINDOW).await;
    keepalive_task.abort();
    let _ = adapter.kill().await;

    assert!(
        !reconnected,
        "a connection that keeps exchanging traffic must not be treated as dead \
         within the same {RECONNECT_WINDOW:?} window the silent-connection test uses"
    );
}

// ---------- deterministic token-rejected backoff (I15) ----------

/// A fake broker that always answers CONNECT with a fixed status, counting
/// how many connections it accepts and recording each acceptance's
/// `Instant` so the test can measure the gap between attempts directly.
async fn fake_status_broker(
    listener: TcpListener,
    status_line: &'static [u8],
    accepted_at: std::sync::Arc<tokio::sync::Mutex<Vec<tokio::time::Instant>>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        accepted_at.lock().await.push(tokio::time::Instant::now());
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
            let _ = sock.write_all(status_line).await;
        });
    }
}

struct BackoffProbe {
    accepted_at: std::sync::Arc<tokio::sync::Mutex<Vec<tokio::time::Instant>>>,
}

impl BackoffProbe {
    async fn gap_between_first_two_connections(&self, wait_for_second: Duration) -> Duration {
        let deadline = tokio::time::Instant::now() + wait_for_second;
        loop {
            {
                let seen = self.accepted_at.lock().await;
                if seen.len() >= 2 {
                    return seen[1] - seen[0];
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for a second CONNECT attempt"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

async fn spawn_status_broker(status_line: &'static [u8]) -> (SocketAddr, BackoffProbe) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted_at = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    tokio::spawn(fake_status_broker(
        listener,
        status_line,
        accepted_at.clone(),
    ));
    (addr, BackoffProbe { accepted_at })
}

/// Injected via `KUBECLAW_IRC_TOKEN_REJECTED_BACKOFF_MS` -- far below the
/// real 5 minutes, but comfortably ABOVE `MIN_BACKOFF` (500ms in
/// `main.rs`), which is what an ordinary (non-auth) failure's very first
/// retry uses. That ordering has to hold or the "distinct slow path"
/// relationship this test proves would be backwards.
const INJECTED_TOKEN_REJECTED_BACKOFF: Duration = Duration::from_millis(1500);

#[tokio::test(flavor = "multi_thread")]
async fn a_403_waits_at_least_the_injected_token_rejected_backoff_before_retrying() {
    let adapter_bin = support::channel_irc_binary();
    let (broker_addr, probe) = spawn_status_broker(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-403-deterministic")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", broker_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", "irc-ergo.example:6697")
        .env("KUBECLAW_IRC_SERVER_NAME", "irc-ergo.example")
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        // No TLS setup needed: the fake broker denies the CONNECT itself
        // (403), so the adapter never gets far enough to call `wrap_tls`.
        .env(
            "KUBECLAW_IRC_TOKEN_REJECTED_BACKOFF_MS",
            INJECTED_TOKEN_REJECTED_BACKOFF.as_millis().to_string(),
        )
        // tracing_subscriber::fmt::init()'s default writer is stdout.
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let gap = probe
        .gap_between_first_two_connections(INJECTED_TOKEN_REJECTED_BACKOFF * 5)
        .await;

    let _ = adapter.start_kill();
    let output = adapter
        .wait_with_output()
        .await
        .expect("waiting for the adapter to exit");
    let log_text = String::from_utf8_lossy(&output.stdout);

    assert!(
        gap >= INJECTED_TOKEN_REJECTED_BACKOFF,
        "a 401/403 must wait at least the injected token-rejected backoff \
         ({INJECTED_TOKEN_REJECTED_BACKOFF:?}) before retrying; measured gap was {gap:?}"
    );
    assert!(
        log_text.contains("tunnel token rejected — re-mint with kubeclaw-admin channel-token mint"),
        "expected the distinct I15 rejection message in the adapter's log, got:\n{log_text}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_502_control_retries_sooner_than_the_401_403_path_does() {
    // Positive control for the test above: an ordinary (non-auth) CONNECT
    // failure uses MIN_BACKOFF (500ms) for its very first retry, not the
    // token-rejected cadence -- proving 401/403 really is a distinct,
    // slower path rather than every failure just happening to be slow.
    let adapter_bin = support::channel_irc_binary();
    let (broker_addr, probe) = spawn_status_broker(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-502-control")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", broker_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", "irc-ergo.example:6697")
        .env("KUBECLAW_IRC_SERVER_NAME", "irc-ergo.example")
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        // No TLS setup needed: the fake broker denies the CONNECT itself
        // (502), so the adapter never gets far enough to call `wrap_tls`.
        .env(
            "KUBECLAW_IRC_TOKEN_REJECTED_BACKOFF_MS",
            INJECTED_TOKEN_REJECTED_BACKOFF.as_millis().to_string(),
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let gap = probe
        .gap_between_first_two_connections(INJECTED_TOKEN_REJECTED_BACKOFF * 5)
        .await;

    let _ = adapter.kill().await;

    assert!(
        gap < INJECTED_TOKEN_REJECTED_BACKOFF,
        "a 502 (not a token rejection) must retry sooner than the injected \
         token-rejected backoff ({INJECTED_TOKEN_REJECTED_BACKOFF:?}) -- it should use the \
         ordinary ~500ms MIN_BACKOFF instead; measured gap was {gap:?}"
    );
}

// ---------- bounded line reader (fix round 1): a newline-less flood must
// disconnect and reconnect, never buffer forever ----------

/// Comfortably larger than `MAX_IRC_LINE_LEN` (8191 in `main.rs`), so the
/// reader's cap is exceeded partway through, not right at the boundary.
const FLOOD_BYTES: usize = 64 * 1024;
/// Bounded generously above the time to send/receive 64 KiB plus one
/// MIN_BACKOFF (~500ms) reconnect delay -- if the reader really did buffer
/// forever instead of erroring promptly, this test would time out rather
/// than hang indefinitely, which is itself part of the proof.
const FLOOD_RECONNECT_WINDOW: Duration = Duration::from_secs(10);

#[tokio::test(flavor = "multi_thread")]
async fn a_newline_less_flood_disconnects_and_reconnects_instead_of_hanging() {
    let adapter_bin = support::channel_irc_binary();
    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();
    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-flood-test")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", tls.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;

    // 64 KiB of 'x', deliberately with no '\n' anywhere -- exactly the
    // shape that used to grow `BufReader::lines()`'s String without limit.
    ergo.write_raw(&vec![b'x'; FLOOD_BYTES]).await;

    let reconnected =
        second_connection_arrives_within(&ergo_listener, FLOOD_RECONNECT_WINDOW).await;

    let _ = adapter.kill().await;

    assert!(
        reconnected,
        "expected the adapter to disconnect and reconnect within {FLOOD_RECONNECT_WINDOW:?} \
         after a newline-less flood exceeding MAX_IRC_LINE_LEN, not hang forever buffering it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_normal_length_line_after_registration_is_processed_without_reconnecting() {
    // Positive control for the flood test above: an otherwise-identical
    // setup, differing only in that the fake Ergo sends one ordinary,
    // well-formed line instead of a newline-less flood. The connection
    // must survive it (no second CONNECT attempt) and must still be alive
    // afterward (proved by a direct PING/PONG round trip, not merely the
    // absence of a reconnect within the window).
    let adapter_bin = support::channel_irc_binary();
    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();
    let coordinator_addr = spawn_noop_coordinator().await;
    let secrets = write_temp_secrets();
    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{coordinator_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-flood-control")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &secrets.cred_path)
        .env("KUBECLAW_BROKER_CONNECT_ADDR", ergo_addr.to_string())
        .env("KUBECLAW_BROKER_TOKEN_FILE", &secrets.broker_token_path)
        .env("KUBECLAW_IRC_TARGET", ergo_addr.to_string())
        .env("KUBECLAW_IRC_SERVER_NAME", "ergo.test")
        .env("KUBECLAW_IRC_CA_FILE", tls.ca_path())
        .env("KUBECLAW_IRC_NICK", "kubeclaw")
        .env("KUBECLAW_IRC_ACCOUNT", "kubeclaw")
        .env("KUBECLAW_IRC_PASSWORD_FILE", &secrets.irc_pass_path)
        .env("KUBECLAW_IRC_CHANNELS", "#kubeclaw")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;

    ergo.write_line("@msgid=cap-ctrl;account=alice :alice!a@h PRIVMSG #kubeclaw :kubeclaw: hello")
        .await;

    let reconnected =
        second_connection_arrives_within(&ergo_listener, FLOOD_RECONNECT_WINDOW).await;
    assert!(
        !reconnected,
        "an ordinary line must not be mistaken for a reader-cap violation"
    );

    // The connection must still be functioning, not merely "not yet
    // reconnected" -- a genuine hang would also show no second connection
    // within this window.
    ergo.expect_ping_answered_immediately("flood-control-liveness")
        .await;

    let _ = adapter.kill().await;
}
