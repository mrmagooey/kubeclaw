//! Conformance test (Task 5, per `docs/specs/2026-09-26-v2-irc-channel.md`):
//! drives the real, built `kubeclaw-channel-irc` binary against
//! `conformance/channel`'s own generic `run_channel_suite_with` harness -- the
//! same one `channel-http`/`channel-web`/`channel-matrix` are checked
//! against -- through a fake broker+Ergo standing in for the tunnel and IRC
//! server sides.
//!
//! Driven through the harness's trigger API (`run_channel_suite_with`): the harness asks for each
//! message in turn, this test makes the fake Ergo deliver the matching IRC line, and the run ends as
//! soon as every check (8 for scheme `none`) is decided.
//!
//! - `FirstMessage` (message A) triggers the harness's forced mid-turn disconnect (check 5,
//!   `reconnect_after_drop`): the harness replies with only `OutboundStart` and then closes the
//!   stream, simulating a coordinator crash. This adapter's gRPC link reconnects almost immediately
//!   (`MIN_BACKOFF`, 500ms). The IRC side is entirely unaffected: it's a separate connection.
//! - `ResendForcedDrop` re-delivers message A with the SAME `@msgid` (the adapter's idempotency key),
//!   which is what decides check 4 (`idempotency_dedup`: the cut-off message must come back, with its
//!   key, exactly once).
//! - `SecondMessage` (message B) is a fresh key; its round trip (Inbound in, `OutboundStart`+
//!   `OutboundEnd` back, a real `PRIVMSG` reply) is what decides check 3
//!   (`feature_negotiation_honoured`).
//! - `Oversize` is declined (`false`): IRC caps a line at 512 bytes, so this adapter's 4096-byte limit
//!   can never be exercised through a real server and `max_message_bytes_respected` stays undecided.
//! - Checks 1 and 2 (`register_first`, `native_identity_unnamespaced`) are passively satisfied by how
//!   this adapter already registers and maps Inbound fields (Tasks 1/4/5).

#[path = "support/mod.rs"]
mod support;

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use kubeclaw_conformance_channel::{run_channel_suite_with, Scheme, TriggerStep};
use tokio::net::TcpListener;
use tokio::process::Command;

#[tokio::test(flavor = "multi_thread")]
async fn channel_irc_conforms_to_the_shared_protocol_suite() {
    let adapter_bin = support::channel_irc_binary();

    let ergo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ergo_addr = ergo_listener.local_addr().unwrap();

    let harness_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let harness_addr = harness_listener.local_addr().unwrap();
    let (ready_tx, ready_rx) = tokio::sync::watch::channel(false);
    let ergo_conn: Arc<tokio::sync::Mutex<Option<support::FakeErgoConn>>> = Arc::default();
    let replies: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let (trigger_ergo, trigger_replies) = (ergo_conn.clone(), replies.clone());
    let suite = tokio::spawn(run_channel_suite_with(
        harness_listener,
        Scheme::None,
        move |step| {
            let ergo = trigger_ergo.clone();
            let replies = trigger_replies.clone();
            let mut ready = ready_rx.clone();
            async move {
                ready.wait_for(|r| *r).await.unwrap();
                let mut guard = ergo.lock().await;
                let ergo = guard.as_mut().expect("ergo connection set before ready");
                match step {
                    // Message A -- cut off by the harness (check 5); the resend re-delivers the SAME
                    // msgid, i.e. the same idempotency key (check 4).
                    TriggerStep::FirstMessage | TriggerStep::ResendForcedDrop => {
                        ergo.write_line(
                            "@msgid=conf-a;account=alice :alice!a@h PRIVMSG #kubeclaw :kubeclaw: message A",
                        )
                        .await;
                        true
                    }
                    // Message B -- a fresh idempotency key, delivered after the gRPC link has had
                    // time to reconnect and re-register. The harness echoes "echo: <text>" back
                    // for it (its own reply logic, not this adapter's); A's resend is echoed too.
                    TriggerStep::SecondMessage => {
                        ergo.write_line(
                            "@msgid=conf-b :nobody!n@h PRIVMSG #kubeclaw :kubeclaw: message B",
                        )
                        .await;
                        for _ in 0..6 {
                            let line = tokio::time::timeout(
                                Duration::from_secs(5),
                                ergo.read_line_handling_pings(),
                            )
                            .await
                            .expect("a reply line for message B within 5s");
                            let done = line.contains("echo: message B");
                            replies.lock().unwrap().push(line);
                            if done {
                                break;
                            }
                        }
                        true
                    }
                    // Not offered: an IRC line is capped at 512 bytes by the protocol itself, so a
                    // message over this adapter's 4096-byte limit can never arrive from a real server
                    // and the adapter enforces nothing of its own (the fake Ergo here would happily
                    // hand it one, and the adapter would forward it). Saying `false` keeps
                    // `max_message_bytes_respected` honestly undecided instead of faking a pass.
                    TriggerStep::Oversize { .. } => false,
                }
            }
        },
    ));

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

    let mut ergo = support::FakeErgoConn::accept_with_connect(&ergo_listener, &tls).await;
    ergo.complete_registration(&["#kubeclaw"]).await;
    *ergo_conn.lock().await = Some(ergo);
    ready_tx.send(true).unwrap();

    let report = suite
        .await
        .expect("run_channel_suite_with panicked")
        .expect("run_channel_suite_with returned an error");

    let _ = adapter.kill().await;

    assert!(
        replies
            .lock()
            .unwrap()
            .iter()
            .any(|l| l == "PRIVMSG #kubeclaw :echo: message B"),
        "message B's reply must reach IRC: {:?}",
        replies.lock().unwrap()
    );
    assert!(
        report.failed.is_empty(),
        "shared conformance suite findings: {:#?}",
        report.failed
    );
    // Everything else is decided; the one open check is the one this adapter's transport cannot exercise.
    assert_eq!(
        report
            .undecided
            .iter()
            .map(|f| f.check.as_str())
            .collect::<Vec<_>>(),
        ["max_message_bytes_respected"],
        "{report:#?}"
    );
}
