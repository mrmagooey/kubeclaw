//! Integration test: run the Task 13 reference HTTP channel adapter against
//! this crate's fake coordinator and assert it conforms to the §6.1 protocol.
//!
//! No e2e tier applies here (spec §12): in M1 there is no coordinator turn
//! loop for a channel adapter to sit behind, so the only real counterpart
//! this contract is ever exercised against is this harness. Integration-level
//! coverage against the real Task 13 process is the complete M1 story.
//!
//! The suite runs twice against two separately spawned adapter processes —
//! once with `KUBECLAW_CHANNEL_DECLARE_STREAMING=true`, once with `=false` —
//! on distinct ephemeral ports, so both halves of check 3 (feature
//! negotiation) are exercised against a real adapter rather than only the
//! streaming half.

use std::{
    net::{SocketAddr, TcpListener},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};

use kubeclaw_conformance_channel::run_channel_suite;
use tokio::process::Command;

/// Builds the real Task 13 binary explicitly (rather than relying on
/// `CARGO_BIN_EXE_<name>`, which Cargo only sets for binaries owned by the
/// *current* package, not other workspace members) and returns its path.
fn reference_adapter_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-http"])
        .status()
        .expect("failed to invoke `cargo build -p kubeclaw-channel-http`");
    assert!(status.success(), "building the reference adapter failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // conformance/
    path.pop(); // workspace root
    path.push("target/debug/kubeclaw-channel-http");
    assert!(
        path.exists(),
        "expected reference adapter binary at {path:?}; did the package name change?"
    );
    path
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .unwrap()
        .port()
}

async fn wait_for_healthy(client: &reqwest::Client, url: &str) {
    for _ in 0..50 {
        if let Ok(r) = client
            .get(url)
            .timeout(Duration::from_millis(500))
            .send()
            .await
        {
            if r.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("reference adapter never became healthy at {url}");
}

/// Runs the full conformance suite against one freshly spawned instance of
/// the reference adapter, configured with the given
/// `KUBECLAW_CHANNEL_DECLARE_STREAMING` value. Called once per value from the
/// two `#[tokio::test]` functions below so both feature-negotiation branches
/// of check 3 run against a real adapter process, each on its own ephemeral
/// ports.
async fn run_reference_adapter_conformance(declare_streaming: &str) {
    let adapter_bin = reference_adapter_binary();

    let harness_addr: SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    let http_port = free_port();

    let cred_dir = tempfile::tempdir().expect("tempdir");
    let cred_path = cred_dir.path().join("credential");
    std::fs::write(&cred_path, "conformance-test-credential").unwrap();

    let suite = tokio::spawn(run_channel_suite(harness_addr));

    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "http-local")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred_path)
        .env("KUBECLAW_HTTP_BIND", format!("127.0.0.1:{http_port}"))
        .env("KUBECLAW_CHANNEL_DECLARE_STREAMING", declare_streaming)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn reference adapter");

    let client = reqwest::Client::new();
    let health_url = format!("http://127.0.0.1:{http_port}/healthz");
    wait_for_healthy(&client, &health_url).await;

    // Turn 1: fire-and-forget. The fake coordinator deliberately drops the
    // gRPC stream mid-turn (after OutboundStart, before OutboundEnd) on the
    // very first Inbound it ever sees, to exercise check 5 (reconnect).
    // Check 5 only requires the adapter to reconnect and re-register, not
    // that this particular turn ever completes, so the response is discarded.
    let _ = client
        .post(format!("http://127.0.0.1:{http_port}/message"))
        .json(&serde_json::json!({
            "user": "U-drop", "conversation": "C-drop",
            "text": "trigger the mid-turn drop", "idempotency_key": "drop-1",
        }))
        .timeout(Duration::from_secs(2))
        .send()
        .await;

    // Give the adapter time to notice the drop and reconnect/re-register.
    tokio::time::sleep(Duration::from_secs(2)).await;
    wait_for_healthy(&client, &health_url).await;

    // Turn 2: exercises native_identity namespacing (check 2) and feature
    // negotiation (check 3) on the now-reconnected, stable connection.
    let resp = client
        .post(format!("http://127.0.0.1:{http_port}/message"))
        .json(&serde_json::json!({
            "user": "U123", "conversation": "C1",
            "text": "hello", "idempotency_key": "k1",
        }))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("turn 2 request");
    assert!(
        resp.status().is_success(),
        "turn 2 should succeed: {}",
        resp.status()
    );

    // Turns 3 and 4: the identical idempotency_key sent twice in a row must
    // reach the coordinator as a single Inbound (check 4).
    let dup_body = serde_json::json!({
        "user": "U124", "conversation": "C2",
        "text": "dup", "idempotency_key": "dup-1",
    });
    for _ in 0..2 {
        let resp = client
            .post(format!("http://127.0.0.1:{http_port}/message"))
            .json(&dup_body)
            .timeout(Duration::from_secs(5))
            .send()
            .await
            .expect("duplicate-key request");
        assert!(resp.status().is_success());
    }

    // Turn 5: an over-long body must be rejected by the adapter itself
    // (HTTP 413) and must never reach the coordinator as an Inbound
    // (check 6).
    let oversized = "x".repeat(70_000);
    let resp = client
        .post(format!("http://127.0.0.1:{http_port}/message"))
        .json(&serde_json::json!({
            "user": "U125", "conversation": "C3",
            "text": oversized, "idempotency_key": "big-1",
        }))
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .expect("oversized request");
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    let _ = adapter.kill().await;

    let report = suite
        .await
        .expect("run_channel_suite panicked")
        .expect("run_channel_suite returned an error");

    assert!(
        report.failed.is_empty(),
        "conformance findings (KUBECLAW_CHANNEL_DECLARE_STREAMING={declare_streaming}): {:#?}",
        report.failed
    );
}

/// Check 3, streaming half: the adapter declares `streaming: true`, so the
/// fake coordinator answers with `OutboundStart` -> N x `OutboundChunk` ->
/// `OutboundEnd`.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_true() {
    run_reference_adapter_conformance("true").await;
}

/// Check 3, non-streaming half: the adapter declares `streaming: false`, so
/// the fake coordinator answers with a bare `OutboundEnd` and no preceding
/// `OutboundStart`/`OutboundChunk`. The adapter must still render a correct
/// final message from that single message.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_false() {
    run_reference_adapter_conformance("false").await;
}
