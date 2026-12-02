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
    net::SocketAddr,
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use kubeclaw_conformance_channel::{
    run_channel_suite_with, Scheme, TriggerStep, HARNESS_ATTACHMENT_SHA256,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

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
    // `cargo build` above wrote into CARGO_TARGET_DIR when it is set (CI jobs and scripts/ci.sh may relocate it).
    if let Some(dir) = std::env::var_os("CARGO_TARGET_DIR") {
        path = PathBuf::from(dir);
    } else {
        path.push("target");
    }
    path.push("debug/kubeclaw-channel-http");
    assert!(
        path.exists(),
        "expected reference adapter binary at {path:?}; did the package name change?"
    );
    path
}

/// Reads the reference adapter's stdout up to its startup
/// contract (`reference/channel-http/src/main.rs`: `KUBECLAW_HTTP_BOUND=<addr>`,
/// printed once, before it starts serving) -- to learn the real address it
/// bound. The adapter is spawned with `KUBECLAW_HTTP_BIND=127.0.0.1:0` so the
/// OS assigns the port; a child process has no other way to report it back
/// across the process boundary with no bind/close/rebind-by-number race.
/// Bounded by a timeout so a silently-broken adapter fails this test with a
/// clear message instead of hanging the suite forever.
async fn read_bound_addr(adapter: &mut Child) -> SocketAddr {
    let stdout = adapter.stdout.take().expect("adapter stdout was piped");
    let mut lines = BufReader::new(stdout).lines();
    // The adapter's tracing output also goes to stdout, so a log line can come before the
    // announcement under load: skip lines until it.
    let addr = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let line = lines
                .next_line()
                .await
                .expect("reading reference adapter stdout failed")
                .expect("reference adapter stdout closed before printing its bound address");
            if let Some(addr) = line.strip_prefix("KUBECLAW_HTTP_BOUND=") {
                break addr.to_string();
            }
        }
    })
    .await
    .expect("reference adapter printed no KUBECLAW_HTTP_BOUND line within 5s");
    addr.trim()
        .parse()
        .unwrap_or_else(|e| panic!("adapter reported an unparseable bound address {addr:?}: {e}"))
}

/// Parses an HTTP body in the exact SSE shape Task 13's adapter emits: each
/// event is a single `data: <json>` line followed by a blank line, nothing
/// else. Panics on anything that doesn't match, since a malformed event is
/// itself a conformance defect this test should surface, not swallow.
fn parse_sse_events(body: &str) -> Vec<serde_json::Value> {
    body.split("\n\n")
        .map(str::trim)
        .filter(|chunk| !chunk.is_empty())
        .map(|chunk| {
            // A named event (`event: tool_activity`) carries its name on a line before the data.
            let chunk = chunk.split_once('\n').filter(|(l, _)| l.starts_with("event:")).map_or(chunk, |(_, r)| r);
            let json = chunk
                .strip_prefix("data: ")
                .unwrap_or_else(|| panic!("SSE line missing 'data: ' prefix: {chunk:?}"));
            serde_json::from_str(json)
                .unwrap_or_else(|e| panic!("SSE event body is not valid JSON: {chunk:?}: {e}"))
        })
        .collect()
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

/// What the trigger observed from the adapter's own HTTP surface; asserted after the suite returns
/// (a panic inside the harness's driver task would be lost).
#[derive(Default)]
struct Seen {
    turn2_status: Option<reqwest::StatusCode>,
    turn2_body: Option<String>,
    dup_statuses: Vec<reqwest::StatusCode>,
    oversize_status: Option<reqwest::StatusCode>,
    cancel_status: Option<reqwest::StatusCode>,
    cancel_json: Option<serde_json::Value>,
}

/// Runs the full conformance suite against one freshly spawned instance of
/// the reference adapter, configured with the given
/// `KUBECLAW_CHANNEL_DECLARE_STREAMING` value. Called once per value from the
/// two `#[tokio::test]` functions below so both feature-negotiation branches
/// of check 3 run against a real adapter process, each on its own ephemeral
/// ports.
async fn run_reference_adapter_conformance(
    declare_streaming: &str,
    declare_rich: &str,
    declare_tool_events: &str,
    declare_reply_mode: &str,
    declare_tool_activity: &str,
    declare_thinking: &str,
) {
    let adapter_bin = reference_adapter_binary();

    // Bound once, here, and handed straight to the suite -- never closed
    // and rebound by a discovered port number, so a concurrently running
    // suite can never steal it in between.
    let harness_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port for the fake coordinator");
    let harness_addr = harness_listener
        .local_addr()
        .expect("listener has a local addr");

    let cred_dir = tempfile::tempdir().expect("tempdir");
    let cred_path = cred_dir.path().join("credential");
    std::fs::write(&cred_path, "conformance-test-credential").unwrap();

    let suite_started = Instant::now();
    let seen: Arc<Mutex<Seen>> = Arc::default();
    let (port_tx, port_rx) = tokio::sync::watch::channel(None::<u16>);
    let trigger_client = reqwest::Client::new();
    let trigger_seen = seen.clone();
    let suite = tokio::spawn(run_channel_suite_with(
        harness_listener,
        Scheme::None,
        move |step| {
            let client = trigger_client.clone();
            let seen = trigger_seen.clone();
            let mut port_rx = port_rx.clone();
            async move {
                let port = (*port_rx
                    .wait_for(Option::is_some)
                    .await
                    .expect("adapter port published"))
                .expect("port set");
                let url = |path: &str| format!("http://127.0.0.1:{port}{path}");
                match step {
                    // The first message is cut off on purpose by the harness; the response is discarded.
                    TriggerStep::FirstMessage => {
                        let _ = client
                            .post(url("/message"))
                            .json(&serde_json::json!({
                                "user": "U-drop", "conversation": "C-drop",
                                "text": "trigger the mid-turn drop", "idempotency_key": "drop-1",
                            }))
                            .timeout(Duration::from_secs(2))
                            .send()
                            .await;
                        true
                    }
                    // The HTTP adapter has no outbox of its own: the caller's retry of the same
                    // request IS the resend, and it must carry the same idempotency_key.
                    TriggerStep::ResendForcedDrop => {
                        let _ = client
                            .post(url("/message"))
                            .json(&serde_json::json!({
                                "user": "U-drop", "conversation": "C-drop",
                                "text": "trigger the mid-turn drop", "idempotency_key": "drop-1",
                            }))
                            .timeout(Duration::from_secs(5))
                            .send()
                            .await;
                        true
                    }
                    TriggerStep::SecondMessage => {
                        // Turn 2: exercises native_identity namespacing (check 2) and feature
                        // negotiation (check 3) on the now-reconnected, stable connection.
                        //
                        // The harness's own `feature_negotiation_honoured` check only proves it
                        // could still send its reply on the gRPC stream -- it says nothing about
                        // whether the adapter actually received, parsed, or rendered any of it.
                        // So the real HTTP response body is captured here and its exact rendered
                        // shape asserted below, for both feature-negotiation branches.
                        let resp = client
                            .post(url("/message"))
                            .json(&serde_json::json!({
                                "user": "U123", "conversation": "C1",
                                "text": "hello", "idempotency_key": "k1",
                            }))
                            .timeout(Duration::from_secs(5))
                            .send()
                            .await
                            .expect("turn 2 request");
                        let status = resp.status();
                        let body = resp.text().await.expect("turn 2 response body");
                        {
                            let mut s = seen.lock().unwrap();
                            s.turn2_status = Some(status);
                            s.turn2_body = Some(body);
                        }
                        // Turns 3 and 4: the identical idempotency_key sent twice in a row must
                        // reach the coordinator as a single Inbound (check 4).
                        let dup_body = serde_json::json!({
                            "user": "U124", "conversation": "C2",
                            "text": "dup", "idempotency_key": "dup-1",
                        });
                        for _ in 0..2 {
                            let resp = client
                                .post(url("/message"))
                                .json(&dup_body)
                                .timeout(Duration::from_secs(5))
                                .send()
                                .await
                                .expect("duplicate-key request");
                            seen.lock().unwrap().dup_statuses.push(resp.status());
                        }
                        // Turn 6 (G5a): `POST /cancel` makes the adapter send a CANCEL. The fake
                        // coordinator answers like a coordinator with nothing to cancel, and the
                        // adapter must report exactly that.
                        let resp = client
                            .post(url("/cancel"))
                            .json(&serde_json::json!({"user": "U126", "conversation": "C4"}))
                            .timeout(Duration::from_secs(15))
                            .send()
                            .await
                            .expect("cancel request");
                        let status = resp.status();
                        let json = resp.json().await.ok();
                        let mut s = seen.lock().unwrap();
                        s.cancel_status = Some(status);
                        s.cancel_json = json;
                        true
                    }
                    // Turn 5: an over-long body must be rejected by the adapter itself (HTTP 413)
                    // and must never reach the coordinator as an Inbound (check 6).
                    TriggerStep::Oversize { min_bytes } => {
                        let resp = client
                            .post(url("/message"))
                            .json(&serde_json::json!({
                                "user": "U125", "conversation": "C3",
                                "text": "x".repeat(min_bytes), "idempotency_key": "big-1",
                            }))
                            .timeout(Duration::from_secs(5))
                            .send()
                            .await
                            .expect("oversized request");
                        let status = resp.status();
                        seen.lock().unwrap().oversize_status = Some(status);
                        status == reqwest::StatusCode::PAYLOAD_TOO_LARGE
                    }
                }
            }
        },
    ));

    // The adapter binds its own ephemeral port (KUBECLAW_HTTP_BIND=...:0)
    // and reports the real address on stdout -- the only way a *child
    // process* can hand back a port it bound itself with no
    // bind/close/rebind-by-number race (see read_bound_addr).
    let mut adapter = Command::new(&adapter_bin)
        .env(
            "KUBECLAW_COORDINATOR_ADDR",
            format!("http://{harness_addr}"),
        )
        .env("KUBECLAW_CHANNEL_INSTANCE_ID", "http-local")
        .env("KUBECLAW_CHANNEL_CREDENTIAL_FILE", &cred_path)
        .env("KUBECLAW_HTTP_BIND", "127.0.0.1:0")
        // Required by the adapter since attachments (A12); the conformance
        // suite sends no attachments, so nothing ever dials this address.
        .env("KUBECLAW_BLOB_BASE_URL", "http://127.0.0.1:1")
        .env("KUBECLAW_CHANNEL_DECLARE_STREAMING", declare_streaming)
        .env("KUBECLAW_CHANNEL_DECLARE_ATTACHMENTS", declare_rich)
        .env("KUBECLAW_CHANNEL_DECLARE_CONSULTED_LINKS", declare_rich)
        .env("KUBECLAW_CHANNEL_DECLARE_TOOL_EVENTS", declare_tool_events)
        .env("KUBECLAW_CHANNEL_DECLARE_REPLY_MODE", declare_reply_mode)
        .env("KUBECLAW_CHANNEL_DECLARE_TOOL_ACTIVITY", declare_tool_activity)
        .env("KUBECLAW_CHANNEL_DECLARE_THINKING", declare_thinking)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn reference adapter");

    let http_addr = read_bound_addr(&mut adapter).await;
    let health_url = format!("http://{http_addr}/healthz");
    wait_for_healthy(&reqwest::Client::new(), &health_url).await;
    port_tx.send(Some(http_addr.port())).unwrap();

    let report = suite
        .await
        .expect("run_channel_suite_with panicked")
        .expect("run_channel_suite_with returned an error");
    let elapsed = suite_started.elapsed();
    let _ = adapter.kill().await;

    // The trigger-driven run returns as soon as every check is decided: well under the old fixed
    // 30 s window.
    assert!(
        elapsed < Duration::from_secs(15),
        "the run must finish as soon as every check is decided, took {elapsed:?}"
    );

    let seen = seen.lock().unwrap();
    assert!(
        seen.turn2_status.expect("turn 2 ran").is_success(),
        "turn 2 should succeed: {:?}",
        seen.turn2_status
    );
    let body = seen.turn2_body.clone().expect("turn 2 response body");
    let all_events = parse_sse_events(&body);
    // `tool_activity` frames (the adapter renders them as their own SSE event, carrying a `phase`) are not part of the reply.
    let activity: Vec<_> = all_events.iter().filter(|e| e.get("phase").is_some()).cloned().collect();
    // `thinking` frames carry a `model_call`; likewise not part of the reply.
    let thinking: Vec<_> = all_events.iter().filter(|e| e.get("model_call").is_some()).cloned().collect();
    let events: Vec<_> =
        all_events.iter().filter(|e| e.get("phase").is_none() && e.get("model_call").is_none()).cloned().collect();
    if declare_thinking.is_empty() {
        assert!(thinking.is_empty(), "nothing declared, no thinking rendered: {thinking:#?}");
    } else {
        assert_eq!(thinking.len(), 2, "a text frame and a redacted frame rendered: {thinking:#?}");
        assert_eq!(thinking[0]["text"], kubeclaw_conformance_channel::HARNESS_THINKING_TEXT, "text is data, verbatim");
        assert_eq!(thinking[0]["redacted"], false);
        assert_eq!(thinking[1]["redacted"], true);
        assert!(
            report.passed.iter().any(|p| p == kubeclaw_conformance_channel::THINKING_NEGOTIATION),
            "the advisory passes: {report:#?}"
        );
    }
    // A FINAL/SUMMARY declaration gets no chunks even from a streaming adapter.
    let end_only = declare_reply_mode == "final" || declare_reply_mode == "summary";
    let streaming = declare_streaming == "true" && !end_only;
    if declare_tool_activity.is_empty() {
        assert!(activity.is_empty(), "nothing declared, no activity rendered: {activity:#?}");
    } else {
        assert_eq!(activity.len(), 2, "STARTED and FINISHED rendered: {activity:#?}");
        assert_eq!(activity[0]["phase"], "started");
        assert_eq!(activity[1]["phase"], "finished");
        assert_eq!(activity[0]["tool"], "harness_tool");
        assert_eq!(
            activity[0].get("arguments_json").is_some(),
            declare_tool_activity == "detail",
            "arguments only at detail: {activity:#?}"
        );
        assert!(
            report.passed.iter().any(|p| p == kubeclaw_conformance_channel::TOOL_ACTIVITY_NEGOTIATION),
            "the advisory passes: {report:#?}"
        );
    }
    if end_only {
        assert!(
            report.passed.iter().any(|p| p == kubeclaw_conformance_channel::REPLY_MODE_NEGOTIATION),
            "the advisory passes: {report:#?}"
        );
    }
    assert!(
        report.warnings.iter().all(|w| w.check != kubeclaw_conformance_channel::TOOL_ACTIVITY_NEGOTIATION
            && w.check != kubeclaw_conformance_channel::THINKING_NEGOTIATION
            && w.check != kubeclaw_conformance_channel::REPLY_MODE_NEGOTIATION),
        "no advisory warning: {report:#?}"
    );
    const EXPECTED_FINAL_TEXT: &str = "echo: hello";
    if streaming {
        let (done, deltas) = events
            .split_last()
            .unwrap_or_else(|| panic!("turn 2 (streaming:true) produced no SSE events at all"));
        assert!(
            !deltas.is_empty(),
            "turn 2 declared streaming:true but rendered zero delta events \
             before the done event: {events:#?}"
        );
        let mut concatenated = String::new();
        for delta_event in deltas {
            assert!(
                delta_event.get("done").is_none(),
                "a delta event must not also carry done: {delta_event:#?}"
            );
            let delta = delta_event["delta"].as_str().unwrap_or_else(|| {
                panic!("delta event missing string 'delta' field: {delta_event:#?}")
            });
            concatenated.push_str(delta);
        }
        assert_eq!(
            done["done"], true,
            "final event must be done:true: {done:#?}"
        );
        assert_eq!(
            done["text"], EXPECTED_FINAL_TEXT,
            "unexpected final rendered text: {done:#?}"
        );
        assert_eq!(
            concatenated, EXPECTED_FINAL_TEXT,
            "concatenated deltas {concatenated:?} must equal the final text \
             {EXPECTED_FINAL_TEXT:?}"
        );
    } else {
        assert_eq!(
            events.len(),
            1,
            "turn 2 declared streaming:false, which must render exactly one \
             event (no deltas) from a bare OutboundEnd, got: {events:#?}"
        );
        let done = &events[0];
        assert!(
            done.get("delta").is_none(),
            "a streaming:false adapter must never emit a delta event: {done:#?}"
        );
        assert_eq!(
            done["done"], true,
            "the sole event must be done:true: {done:#?}"
        );
        assert_eq!(
            done["text"], EXPECTED_FINAL_TEXT,
            "unexpected final rendered text: {done:#?}"
        );
    }

    let done_event = events.last().expect("turn 2 produced a done event");
    if declare_rich == "true" {
        assert_eq!(
            done_event["attachments"].as_array().map(Vec::len),
            Some(1),
            "a declared attachments feature must render the harness's attachment: {done_event:#?}"
        );
        assert_eq!(done_event["attachments"][0]["mime"], "image/png");
        assert_eq!(
            done_event["attachments"][0]["sha256"],
            HARNESS_ATTACHMENT_SHA256
        );
        assert_eq!(
            done_event["consulted_links"][0]["uri"],
            "https://example.com/source"
        );
        assert_eq!(done_event["consulted_links"][0]["title"], "Example source");
    } else {
        // The old-adapter case: nothing declared, nothing sent, nothing rendered.
        assert!(
            done_event.get("attachments").is_none() && done_event.get("consulted_links").is_none(),
            "an adapter that declared neither feature rendered rich fields: {done_event:#?}"
        );
    }

    if declare_tool_events == "true" {
        let f = done_event["tool_failures"].as_array().expect("a declared tool_events feature must render the harness's failures");
        assert_eq!(f.len(), 2, "{done_event:#?}");
        assert_eq!(f[0], serde_json::json!({"tool": "harness_tool", "code": "tool_error", "message": "the tool reported an error"}));
        assert_eq!(f[1]["code"], "future_code", "an unknown code is passed through verbatim");
        assert!(!f[1]["message"].as_str().unwrap_or_default().is_empty());
        assert!(
            report.passed.iter().any(|p| p == kubeclaw_conformance_channel::TOOL_EVENTS_NEGOTIATION),
            "the advisory passes when the reply was delivered: {report:#?}"
        );
        assert!(
            !report.warnings.iter().any(|w| w.check == kubeclaw_conformance_channel::TOOL_EVENTS_NEGOTIATION),
            "no advisory warning when the reply was delivered: {report:#?}"
        );
    } else {
        assert!(done_event.get("tool_failures").is_none(), "not declared: nothing rendered");
        assert!(
            !report.passed.iter().any(|p| p == kubeclaw_conformance_channel::TOOL_EVENTS_NEGOTIATION)
                && !report.warnings.iter().any(|w| w.check == kubeclaw_conformance_channel::TOOL_EVENTS_NEGOTIATION),
            "the advisory is absent when the feature is not declared"
        );
    }

    assert!(
        seen.dup_statuses.len() == 2 && seen.dup_statuses.iter().all(|s| s.is_success()),
        "{:?}",
        seen.dup_statuses
    );
    assert_eq!(
        seen.oversize_status,
        Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert!(seen.cancel_status.expect("cancel ran").is_success());
    let v = seen.cancel_json.clone().expect("cancel reply is JSON");
    assert_eq!(
        v["cancelled"], false,
        "the harness answered nothing_to_cancel: {v}"
    );
    assert!(
        v["error"]
            .as_str()
            .unwrap_or_default()
            .contains("nothing_to_cancel"),
        "the adapter must surface the coordinator's coded error: {v}"
    );

    assert!(
        report.failed.is_empty() && report.undecided.is_empty(),
        "conformance findings (KUBECLAW_CHANNEL_DECLARE_STREAMING={declare_streaming}): failed={:#?} undecided={:#?}",
        report.failed,
        report.undecided
    );
    assert!(
        report
            .passed
            .iter()
            .any(|p| p == kubeclaw_conformance_channel::CANCEL_CONTROL),
        "the adapter's CANCEL must have been observed and judged well-formed: {report:#?}"
    );
    for check in [
        "idempotency_dedup",
        "max_message_bytes_respected",
        "reconnect_after_drop",
    ] {
        assert!(
            report.passed.iter().any(|p| p == check),
            "{check} must pass: {report:#?}"
        );
    }
}

/// Check 3, streaming half: the adapter declares `streaming: true`, so the
/// fake coordinator answers with `OutboundStart` -> N x `OutboundChunk` ->
/// `OutboundEnd`.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_true() {
    run_reference_adapter_conformance("true", "true", "false", "", "", "").await;
}

/// Check 3, non-streaming half: the adapter declares `streaming: false`, so
/// the fake coordinator answers with a bare `OutboundEnd` and no preceding
/// `OutboundStart`/`OutboundChunk`. The adapter must still render a correct
/// final message from that single message.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_false() {
    run_reference_adapter_conformance("false", "true", "false", "", "", "").await;
}

/// The old-adapter case: neither rich feature declared. The harness must send
/// none (`rich_extras_for`), and the adapter must render none.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_the_rich_features_undeclared() {
    run_reference_adapter_conformance("true", "false", "false", "", "", "").await;
}

/// The typed-tool-failures vehicle: the adapter declares `tool_events`, the harness's reply End carries two failures (one
/// with an unknown code), the adapter renders them verbatim and the advisory passes.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_tool_events_declared() {
    run_reference_adapter_conformance("true", "true", "true", "", "", "").await;
}

/// The channel-output vehicle: the adapter declares `final` and `status` tool activity; the harness sends STARTED/FINISHED frames and a
/// chunk-less End, the adapter renders the frames as their own events and the End alone as the reply, and both advisories pass.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_final_reply_and_status_activity_declared() {
    run_reference_adapter_conformance("true", "true", "false", "final", "status", "").await;
}

/// As above with `summary` and `detail`.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_summary_reply_and_detail_activity_declared() {
    run_reference_adapter_conformance("true", "true", "false", "summary", "detail", "").await;
}

/// The thinking vehicle: the adapter declares `stream`; the harness sends a text and a redacted `ThinkingDelta` before the reply, the
/// adapter renders them as their own `thinking` events (the text as data) and the advisory passes.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_thinking_declared() {
    run_reference_adapter_conformance("true", "true", "false", "", "", "stream").await;
}
