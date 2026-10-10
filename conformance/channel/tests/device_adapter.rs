//! Integration: the reference DEVICE vehicle against this crate's fake coordinator. Task 9 extends it with the three optional
//! G7 checks. No e2e tier applies here (the real coordinator is exercised by e2e/tests/device_identity.rs).
use kubeclaw_conformance_channel::{run_channel_suite_on, ConformanceReport};
use std::{net::SocketAddr, path::PathBuf, time::Duration};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;

/// Builds the vehicle explicitly (`CARGO_BIN_EXE_*` is only set for the current package's binaries) and returns its path.
fn reference_adapter_binary() -> PathBuf {
    let status = std::process::Command::new(env!("CARGO"))
        .args(["build", "-p", "kubeclaw-channel-device"])
        .status()
        .expect("failed to invoke `cargo build -p kubeclaw-channel-device`");
    assert!(status.success(), "building the device vehicle failed");
    // `CARGO_TARGET_DIR` first (a set target dir moves the binary), else <workspace>/target.
    let mut path = match std::env::var_os("CARGO_TARGET_DIR") {
        Some(d) => PathBuf::from(d),
        None => {
            let mut root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            root.pop(); // conformance/
            root.pop(); // workspace root
            root.join("target")
        }
    };
    path.push("debug/kubeclaw-channel-device");
    assert!(path.exists(), "expected the vehicle binary at {path:?}");
    path
}

/// The vehicle prints `KUBECLAW_HTTP_BOUND=<addr>` once, before serving (the same contract as reference/channel-http).
async fn read_bound_addr(adapter: &mut Child) -> SocketAddr {
    let stdout = adapter.stdout.take().expect("adapter stdout was piped");
    let mut lines = BufReader::new(stdout).lines();
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("the vehicle printed no KUBECLAW_HTTP_BOUND line within 5s")
        .expect("reading the vehicle's stdout failed")
        .expect("the vehicle's stdout closed before it printed its bound address");
    line.strip_prefix("KUBECLAW_HTTP_BOUND=")
        .unwrap_or_else(|| panic!("expected KUBECLAW_HTTP_BOUND=<addr>, got {line:?}"))
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("unparseable bound address in {line:?}: {e}"))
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
    panic!("the vehicle never became healthy at {url}");
}

async fn run_vehicle(sloppy: bool) -> ConformanceReport {
    let bin = reference_adapter_binary();
    let harness = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let harness_addr = harness.local_addr().unwrap();
    let cred_dir = tempfile::tempdir().unwrap();
    let cred = cred_dir.path().join("credential");
    std::fs::write(&cred, "conformance-test-credential").unwrap();
    let suite = tokio::spawn(run_channel_suite_on(harness));
    let mut adapter = tokio::process::Command::new(&bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "device-local")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred)
        .env("KUBECLAW_HTTP_BIND", "127.0.0.1:0")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the device vehicle");
    let http = read_bound_addr(&mut adapter).await;
    let client = reqwest::Client::new();
    wait_for_healthy(&client, &format!("http://{http}/healthz")).await;
    let post = |body: serde_json::Value| {
        let client = client.clone();
        async move {
            client
                .post(format!("http://{http}/inbound"))
                .json(&body)
                .timeout(Duration::from_secs(5))
                .send()
                .await
        }
    };
    // Turn 1 triggers the fake coordinator's forced mid-turn drop (reconnect check); the response is discarded.
    let _ = post(body(
        sloppy,
        "0b1c2d3e-0000-4000-8000-000000000001",
        "C-drop",
        "drop",
        "drop-1",
        false,
    ))
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    wait_for_healthy(&client, &format!("http://{http}/healthz")).await;
    let ok = post(body(
        sloppy,
        "0b1c2d3e-0000-4000-8000-000000000001",
        "C1",
        "hello",
        "k1",
        true,
    ))
    .await
    .unwrap();
    assert!(ok.status().is_success());
    for _ in 0..2 {
        // identical key twice: the vehicle sends ONE Inbound (idempotency_dedup)
        let r = post(body(
            sloppy,
            "0b1c2d3e-0000-4000-8000-000000000002",
            "C2",
            "dup",
            "dup-1",
            false,
        ))
        .await
        .unwrap();
        assert!(r.status().is_success());
    }
    let big = post(body(
        sloppy,
        "0b1c2d3e-0000-4000-8000-000000000003",
        "C3",
        &"x".repeat(70_000),
        "big-1",
        false,
    ))
    .await
    .unwrap();
    assert_eq!(big.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);
    // The reply reached the vehicle's ring (positive control that the link works end to end).
    let replies: serde_json::Value = client
        .get(format!("http://{http}/replies"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        replies["replies"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["text"] == "echo: hello"),
        "{replies}"
    );
    let report = suite.await.unwrap().unwrap();
    assert!(report.failed.is_empty(), "{report:#?}");
    report
}

/// A compliant adapter sends an account id, `kind: direct` and (on one message) a fingerprint; a sloppy one sends only a phone number.
fn body(
    sloppy: bool,
    id: &str,
    conv: &str,
    text: &str,
    mid: &str,
    fingerprint: bool,
) -> serde_json::Value {
    if sloppy {
        return serde_json::json!({"native_identity": "+15551234567", "conversation_ref": conv, "text": text, "message_id": mid});
    }
    let mut v = serde_json::json!({"native_identity": id, "conversation_ref": conv, "text": text, "message_id": mid, "kind": "direct"});
    if fingerprint {
        v["fingerprint"] = "ab:cd".into();
    }
    v
}

#[tokio::test]
async fn the_device_vehicle_passes_the_core_conformance_checks() {
    let report = run_vehicle(false).await;
    for check in [
        "register_first",
        "native_identity_unnamespaced",
        "idempotency_dedup",
        "reconnect_after_drop",
        "max_message_bytes_respected",
        "missing_credential_rejected",
        "native_identity_is_stable_account_id",
        "attested_fingerprint_present",
        "conversation_kind_set",
    ] {
        assert!(
            report.passed.iter().any(|p| p == check),
            "{check} must pass; report: {report:#?}"
        );
    }
    assert!(report.failed.is_empty(), "{report:#?}");
    assert!(
        report.warnings.is_empty(),
        "a compliant adapter draws no advisory: {report:#?}"
    );
}

#[tokio::test]
async fn a_sloppy_device_adapter_draws_exactly_three_warnings_and_still_conforms() {
    let report = run_vehicle(true).await;
    assert!(report.failed.is_empty(), "{report:#?}");
    assert_eq!(
        report
            .warnings
            .iter()
            .map(|w| w.check.as_str())
            .collect::<Vec<_>>(),
        [
            "native_identity_is_stable_account_id",
            "attested_fingerprint_present",
            "conversation_kind_set"
        ],
        "{report:#?}"
    );
}
