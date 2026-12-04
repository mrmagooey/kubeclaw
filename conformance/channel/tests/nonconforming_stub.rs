//! Proves check 2 (`native_identity_unnamespaced`) is a permanent guard
//! against v1's spoofable-identity bug, not a property verified once by hand
//! (sabotaging the real reference adapter, observing the Finding, then
//! reverting) and left otherwise unenforced. Runs the deliberately
//! non-conforming `nonconforming-identity-stub` fixture -- which speaks only
//! the gRPC wire protocol, no HTTP surface at all, since this check needs
//! none -- against the real harness and asserts the exact Finding comes
//! back.

use std::{path::PathBuf, process::Stdio, time::Duration};

use kubeclaw_conformance_channel::{
    run_channel_suite_with, Scheme, CANCEL_CONTROL, NATIVE_IDENTITY, RETRACTION_WELL_FORMED,
};
use tokio::process::Command;

/// Runs the real harness against the stub in `mode` (None = the default message violation).
async fn run_stub(mode: Option<&str>) -> kubeclaw_conformance_channel::ConformanceReport {
    let stub_bin = stub_binary();
    let harness_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let harness_addr = harness_listener
        .local_addr()
        .expect("listener has a local addr");
    let suite = tokio::spawn(run_channel_suite_with(
        harness_listener,
        Scheme::None,
        // The stub sends its own messages; there is nothing for the harness to trigger.
        |_step| async { false },
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut cmd = Command::new(&stub_bin);
    cmd.arg(format!("http://{harness_addr}"));
    if let Some(m) = mode {
        cmd.arg(m);
    }
    let mut stub = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn non-conforming stub");
    let report = suite
        .await
        .expect("run_channel_suite_with panicked")
        .expect("run_channel_suite_with returned an error");
    let _ = stub.kill().await;
    report
}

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
    // `cargo build` above wrote into CARGO_TARGET_DIR when it is set (CI jobs and scripts/ci.sh may relocate it).
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        path = PathBuf::from(dir);
    } else {
        path.push("target");
    }
    path.push("debug/nonconforming-identity-stub");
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

    let suite = tokio::spawn(run_channel_suite_with(
        harness_listener,
        Scheme::None,
        // The stub sends its own messages; there is nothing for the harness to trigger.
        |_step| async { false },
    ));

    // Give the harness a moment to bind before the stub dials it. The stub never
    // reconnects, so the run ends when the harness gives up waiting for the
    // re-Register (a few seconds), not after a fixed window.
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
        .expect("run_channel_suite_with panicked")
        .expect("run_channel_suite_with returned an error");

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

/// G5a: a malformed CANCEL end to end (real harness, real gRPC): an attachment on a CANCEL fails
/// `cancel_control_wellformed`, and the identity-prefix rule is applied to a control inbound too.
#[tokio::test(flavor = "multi_thread")]
async fn a_malformed_cancel_and_a_prefixed_cancel_identity_are_reported() {
    let report = run_stub(Some("malformed-cancel")).await;
    let cancel = report
        .failed
        .iter()
        .find(|f| f.check == CANCEL_CONTROL)
        .unwrap_or_else(|| panic!("expected a {CANCEL_CONTROL:?} Finding: {report:#?}"));
    assert!(
        cancel.detail.contains("attachment"),
        "the Finding names the violation: {cancel:#?}"
    );
    let identity = report
        .failed
        .iter()
        .find(|f| f.check == NATIVE_IDENTITY)
        .unwrap_or_else(|| {
            panic!("a CANCEL with a pre-namespaced identity must fail check 2: {report:#?}")
        });
    assert!(identity.detail.contains("channel:U1"), "{identity:#?}");
}

/// The retraction advisory end to end (real harness, real gRPC): a stub that retracts with an empty id without declaring the
/// feature earns a WARNING, and the run is not made non-conformant by it.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_and_undeclared_retraction_warns_but_never_fails() {
    let report = run_stub(Some("bad-retraction")).await;
    let w = report
        .warnings
        .iter()
        .find(|f| f.check == RETRACTION_WELL_FORMED)
        .unwrap_or_else(|| panic!("expected a {RETRACTION_WELL_FORMED:?} warning: {report:#?}"));
    assert!(w.detail.contains("empty native_message_id") && w.detail.contains("Features.retractions"), "{w:#?}");
    assert!(report.failed.iter().all(|f| f.check != RETRACTION_WELL_FORMED), "a warning, never a failure: {report:#?}");
}
