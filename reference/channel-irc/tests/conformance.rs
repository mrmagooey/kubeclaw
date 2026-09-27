//! Conformance test (Task 5, per `docs/specs/2026-09-26-v2-irc-channel.md`):
//! drives the real, built `kubeclaw-channel-irc` binary against
//! `conformance/channel`'s own generic `run_channel_suite_on` harness -- the
//! same one `channel-http`/`channel-web`/`channel-matrix` are checked
//! against -- through a fake broker+Ergo standing in for the tunnel and IRC
//! server sides.
//!
//! Modelled on `reference/channel-matrix/tests/conformance.rs`'s
//! `channel_matrix_conforms_to_the_shared_protocol_suite`: two real, distinct
//! addressed messages, spaced apart in time, is everything the shared
//! suite's 7 checks need.
//!
//! - Message A triggers the harness's forced mid-turn disconnect (check 5,
//!   `reconnect_after_drop`): the harness replies with only `OutboundStart`
//!   and then closes the stream, simulating a coordinator crash. This
//!   adapter's gRPC link (`run_channel_link`/`connect_once`) sees a clean
//!   stream close and reconnects almost immediately (`MIN_BACKOFF`, 500ms) --
//!   comfortably inside the harness's 5s reconnect budget. The IRC side is
//!   entirely unaffected: it's a separate connection, and Inbound A already
//!   queued onto the bounded `inbox_tx` channel before the gRPC link ever
//!   saw it, exactly like `channel-matrix`'s `sync_loop` decoupling.
//! - Message B, sent once the reconnect has had time to complete, is a
//!   fresh, never-before-seen `idempotency_key` -- what actually decides
//!   check 4 (`idempotency_dedup`: first sight of a new key, with no
//!   intervening drop for THAT key, passes) -- and its round trip (Inbound
//!   in, `OutboundStart`+`OutboundEnd` back, a real `PRIVMSG` reply) is what
//!   decides check 3 (`feature_negotiation_honoured`).
//! - Checks 1, 2 and 6 (`register_first`, `native_identity_unnamespaced`,
//!   `max_message_bytes_respected`) are passively satisfied by how this
//!   adapter already registers and maps Inbound fields (Tasks 1/4/5).
//! - Check 7 (`missing_credential_rejected`) is a self-check the harness
//!   runs against its own listener and does not depend on the adapter at
//!   all.

#[path = "support/mod.rs"]
mod support;

use std::process::Stdio;
use std::time::Duration;

use kubeclaw_conformance_channel::run_channel_suite_on;
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::Instant;

/// Comfortably above the adapter's own gRPC reconnect backoff
/// (`MIN_BACKOFF`, 500ms in `src/main.rs`) -- the only source of truth
/// available here for "how long is enough" (same reasoning as
/// channel-matrix's `SECOND_MESSAGE_DELAY`).
const SECOND_MESSAGE_DELAY: Duration = Duration::from_secs(2);

/// `conformance/channel`'s own `SESSION_TIMEOUT` is 30s and is not a public
/// constant; this just needs to outlast it comfortably so the IRC
/// connection this test holds open doesn't close before the suite's own
/// fixed session window ends.
const HOLD_CONNECTION_FOR: Duration = Duration::from_secs(33);

#[tokio::test(flavor = "multi_thread")]
async fn channel_irc_conforms_to_the_shared_protocol_suite() {
    let adapter_bin = support::channel_irc_binary();

    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();

    let harness_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let harness_addr = harness_listener.local_addr().unwrap();
    let suite = tokio::spawn(run_channel_suite_on(harness_listener));

    let dir = tempfile::tempdir().unwrap();
    let cred_path = dir.path().join("cred");
    let irc_pass_path = dir.path().join("irc-pass");
    let broker_token_path = dir.path().join("broker-token");
    std::fs::write(&cred_path, "conformance-test-credential").unwrap();
    std::fs::write(&irc_pass_path, "hunter2").unwrap();
    std::fs::write(&broker_token_path, "conformance-tunnel-token").unwrap();

    let tls = support::TestTlsIdentity::generate();

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "irc-conformance")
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
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("failed to spawn kubeclaw-channel-irc");

    let start = Instant::now();
    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;

    // Message A -- triggers the harness's forced mid-turn drop (check 5).
    ergo.write_line(
        "@msgid=conf-a;account=alice :alice!a@h PRIVMSG #kubeclaw :kubeclaw: message A",
    )
    .await;

    tokio::time::sleep(SECOND_MESSAGE_DELAY).await;

    // Message B -- a fresh idempotency key, delivered after the gRPC link
    // has had time to reconnect and re-register.
    ergo.write_line("@msgid=conf-b :nobody!n@h PRIVMSG #kubeclaw :kubeclaw: message B")
        .await;

    // The harness echoes "echo: <text>" back for message B's turn (its own
    // reply logic, not this adapter's) -- message A's turn never gets an
    // OutboundEnd at all (only the forced-drop OutboundStart), so this is
    // the one and only PRIVMSG reply this test expects.
    let reply = ergo.read_line_handling_pings().await;
    assert_eq!(reply, "PRIVMSG #kubeclaw :echo: message B");

    let elapsed = start.elapsed();
    if elapsed < HOLD_CONNECTION_FOR {
        tokio::time::sleep(HOLD_CONNECTION_FOR - elapsed).await;
    }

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
