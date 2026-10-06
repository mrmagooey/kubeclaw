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

use std::{net::SocketAddr, path::PathBuf, process::Stdio, time::Duration};

use kubeclaw_conformance_channel::{run_channel_suite_on, HARNESS_ATTACHMENT_SHA256};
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
    path.push("target/debug/kubeclaw-channel-http");
    assert!(
        path.exists(),
        "expected reference adapter binary at {path:?}; did the package name change?"
    );
    path
}

/// Reads the reference adapter's first stdout line -- its own new startup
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
    let line = tokio::time::timeout(Duration::from_secs(5), lines.next_line())
        .await
        .expect("reference adapter printed no KUBECLAW_HTTP_BOUND line within 5s")
        .expect("reading reference adapter stdout failed")
        .expect("reference adapter stdout closed before printing its bound address");
    let addr = line
        .strip_prefix("KUBECLAW_HTTP_BOUND=")
        .unwrap_or_else(|| panic!("expected adapter's first stdout line to be KUBECLAW_HTTP_BOUND=<addr>, got {line:?}"));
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

/// Runs the full conformance suite against one freshly spawned instance of
/// the reference adapter, configured with the given
/// `KUBECLAW_CHANNEL_DECLARE_STREAMING` value. Called once per value from the
/// two `#[tokio::test]` functions below so both feature-negotiation branches
/// of check 3 run against a real adapter process, each on its own ephemeral
/// ports.
async fn run_reference_adapter_conformance(declare_streaming: &str, declare_rich: &str) {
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

    let suite = tokio::spawn(run_channel_suite_on(harness_listener));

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
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn reference adapter");

    let http_addr = read_bound_addr(&mut adapter).await;
    let http_port = http_addr.port();

    let client = reqwest::Client::new();
    let health_url = format!("http://{http_addr}/healthz");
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
    //
    // The harness's own `feature_negotiation_honoured` check only proves it
    // could still send its reply on the gRPC stream -- it says nothing about
    // whether the adapter actually received, parsed, or rendered any of it
    // (an adapter that silently drops every OutboundChunk would still pass
    // that check). So this test reads and parses the real HTTP response
    // body -- something only this test can do, since it alone knows this
    // adapter's concrete HTTP contract -- and asserts its exact rendered
    // shape against Task 13's contract for both feature-negotiation
    // branches: `streaming: true` must render one-or-more `delta` events
    // whose concatenation equals the final text, followed by exactly one
    // `done` event; `streaming: false` must render *only* the `done` event,
    // with no `delta` events at all (that absence is exactly the half of
    // check 3 that would otherwise never be distinguished from "the adapter
    // never tried").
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
    let body = resp.text().await.expect("turn 2 response body");
    let events = parse_sse_events(&body);
    let streaming = declare_streaming == "true";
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

    // Turn 6 (G5a): `POST /cancel` makes the adapter send a CANCEL. The fake coordinator answers
    // like a coordinator with nothing to cancel, and the adapter must report exactly that.
    let resp = client
        .post(format!("http://127.0.0.1:{http_port}/cancel"))
        .json(&serde_json::json!({"user": "U126", "conversation": "C4"}))
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .expect("cancel request");
    assert!(
        resp.status().is_success(),
        "cancel should be answered: {}",
        resp.status()
    );
    let v: serde_json::Value = resp.json().await.expect("cancel reply is JSON");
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

    let _ = adapter.kill().await;

    let report = suite
        .await
        .expect("run_channel_suite_on panicked")
        .expect("run_channel_suite_on returned an error");

    assert!(
        report.failed.is_empty(),
        "conformance findings (KUBECLAW_CHANNEL_DECLARE_STREAMING={declare_streaming}): {:#?}",
        report.failed
    );
    assert!(
        report
            .passed
            .iter()
            .any(|p| p == kubeclaw_conformance_channel::CANCEL_CONTROL),
        "the adapter's CANCEL must have been observed and judged well-formed: {report:#?}"
    );
}

/// Check 3, streaming half: the adapter declares `streaming: true`, so the
/// fake coordinator answers with `OutboundStart` -> N x `OutboundChunk` ->
/// `OutboundEnd`.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_true() {
    run_reference_adapter_conformance("true", "true").await;
}

/// Check 3, non-streaming half: the adapter declares `streaming: false`, so
/// the fake coordinator answers with a bare `OutboundEnd` and no preceding
/// `OutboundStart`/`OutboundChunk`. The adapter must still render a correct
/// final message from that single message.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_streaming_false() {
    run_reference_adapter_conformance("false", "true").await;
}

/// The old-adapter case: neither rich feature declared. The harness must send
/// none (`rich_extras_for`), and the adapter must render none.
#[tokio::test(flavor = "multi_thread")]
async fn reference_http_adapter_conforms_with_the_rich_features_undeclared() {
    run_reference_adapter_conformance("true", "false").await;
}
