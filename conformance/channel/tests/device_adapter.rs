//! Integration: the reference DEVICE vehicle against this crate's fake coordinator. Task 9 extends it with the three optional
//! G7 checks. No e2e tier applies here (the real coordinator is exercised by e2e/tests/device_identity.rs).
use kubeclaw_conformance_channel::{
    run_channel_suite_with, ConformanceReport, Scheme, TriggerStep,
};
use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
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
    let (port_tx, port_rx) = tokio::sync::watch::channel(None::<u16>);
    let statuses: Arc<Mutex<Vec<(&'static str, reqwest::StatusCode)>>> = Arc::default();
    let client = reqwest::Client::new();
    let (trigger_client, trigger_statuses) = (client.clone(), statuses.clone());
    let started = Instant::now();
    let suite = tokio::spawn(run_channel_suite_with(
        harness,
        Scheme::AdapterAttested,
        move |step| {
            let client = trigger_client.clone();
            let statuses = trigger_statuses.clone();
            let mut port_rx = port_rx.clone();
            async move {
                let port = (*port_rx.wait_for(Option::is_some).await.unwrap()).unwrap();
                let post = |mut body: serde_json::Value, redeliver: bool| {
                    let client = client.clone();
                    async move {
                        if redeliver {
                            body["redeliver"] = true.into();
                        }
                        client
                            .post(format!("http://127.0.0.1:{port}/inbound"))
                            .json(&body)
                            .timeout(Duration::from_secs(5))
                            .send()
                            .await
                            .unwrap()
                    }
                };
                let id1 = "0b1c2d3e-0000-4000-8000-000000000001";
                match step {
                    // The first message is cut off on purpose; this vehicle has no outbox, so the
                    // caller's `redeliver` retry (same message_id) is the resend.
                    TriggerStep::FirstMessage => {
                        post(body(sloppy, id1, "C-drop", "drop", "drop-1", false), false).await;
                        true
                    }
                    TriggerStep::ResendForcedDrop => {
                        post(body(sloppy, id1, "C-drop", "drop", "drop-1", false), true).await;
                        true
                    }
                    TriggerStep::SecondMessage => {
                        let ok = post(body(sloppy, id1, "C1", "hello", "k1", true), false).await;
                        statuses.lock().unwrap().push(("hello", ok.status()));
                        for _ in 0..2 {
                            // identical key twice: the vehicle sends ONE Inbound (idempotency_dedup)
                            let r = post(
                                body(
                                    sloppy,
                                    "0b1c2d3e-0000-4000-8000-000000000002",
                                    "C2",
                                    "dup",
                                    "dup-1",
                                    false,
                                ),
                                false,
                            )
                            .await;
                            statuses.lock().unwrap().push(("dup", r.status()));
                        }
                        true
                    }
                    TriggerStep::Oversize { min_bytes } => {
                        let big = post(
                            body(
                                sloppy,
                                "0b1c2d3e-0000-4000-8000-000000000003",
                                "C3",
                                &"x".repeat(min_bytes),
                                "big-1",
                                false,
                            ),
                            false,
                        )
                        .await;
                        statuses.lock().unwrap().push(("big", big.status()));
                        big.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE
                    }
                }
            }
        },
    ));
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
    wait_for_healthy(&client, &format!("http://{http}/healthz")).await;
    port_tx.send(Some(http.port())).unwrap();
    let report = suite.await.unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "must return as soon as every check is decided, took {:?}",
        started.elapsed()
    );
    {
        let st = statuses.lock().unwrap();
        assert!(
            st.iter()
                .filter(|(k, _)| *k != "big")
                .all(|(_, s)| s.is_success()),
            "{st:?}"
        );
        assert!(
            st.iter()
                .any(|(k, s)| *k == "big" && *s == reqwest::StatusCode::PAYLOAD_TOO_LARGE),
            "{st:?}"
        );
    }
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
    assert!(
        report.failed.is_empty() && report.undecided.is_empty(),
        "{report:#?}"
    );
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
        "feature_negotiation_honoured",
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
