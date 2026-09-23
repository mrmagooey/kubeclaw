//! Proves check 2 (`native_identity_unnamespaced`) is a permanent guard
//! against v1's spoofable-identity bug, not a property verified once by hand
//! (sabotaging the real reference adapter, observing the Finding, then
//! reverting) and left otherwise unenforced. Runs the deliberately
//! non-conforming `nonconforming-identity-stub` fixture -- which speaks only
//! the gRPC wire protocol, no HTTP surface at all, since this check needs
//! none -- against the real harness and asserts the exact Finding comes
//! back.

use std::{path::PathBuf, process::Stdio, time::Duration};

use kubeclaw_conformance_channel::{run_channel_suite_on, NATIVE_IDENTITY};
use tokio::process::Command;

fn stub_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args([
            "build",
            "-p",
            "kubeclaw-conformance-channel",
            "--bin",
            "nonconforming-identity-stub",
        ])
        .status()
        .expect("failed to invoke `cargo build` for the non-conforming stub");
    assert!(status.success(), "building the non-conforming stub failed");

    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.pop(); // conformance/
    path.pop(); // workspace root
    path.push("target/debug/nonconforming-identity-stub");
    assert!(
        path.exists(),
        "expected stub binary at {path:?}; did the bin name change?"
    );
    path
}

#[tokio::test(flavor = "multi_thread")]
async fn nonconforming_native_identity_is_reported() {
    let stub_bin = stub_binary();
    // Bound once, here, and handed straight to the suite -- never closed
    // and rebound by a discovered port number, so a concurrently running
    // suite can never steal it in between.
    let harness_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let harness_addr = harness_listener
        .local_addr()
        .expect("listener has a local addr");

    let suite = tokio::spawn(run_channel_suite_on(harness_listener));

    // Give the harness a moment to bind before the stub dials it. The
    // harness's own SESSION_TIMEOUT dominates this test's runtime regardless
    // (run_channel_suite_on always runs its full fixed window), so this is not
    // a race against a tight deadline.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let mut stub = Command::new(&stub_bin)
        .arg(format!("http://{harness_addr}"))
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn non-conforming stub");

    let report = suite
        .await
        .expect("run_channel_suite_on panicked")
        .expect("run_channel_suite_on returned an error");

    let _ = stub.kill().await;

    let finding = report
        .failed
        .iter()
        .find(|f| f.check == NATIVE_IDENTITY)
        .unwrap_or_else(|| {
            panic!(
                "expected a {NATIVE_IDENTITY:?} Finding from the non-conforming stub, got: \
                 passed={:#?} failed={:#?}",
                report.passed, report.failed
            )
        });
    assert!(
        finding.detail.contains("channel:U1"),
        "Finding detail should name the offending namespaced value: {finding:#?}"
    );
}
