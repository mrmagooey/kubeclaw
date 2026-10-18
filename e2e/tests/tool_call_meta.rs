// e2e/tests/tool_call_meta.rs
//
// Issues #95 / #116 (docs/specs/2026-10-17-v2-tool-call-meta.md): the coordinator sends request `_meta` on every
// capability `tools/call` (turn id, tool-use id, max response bytes), and when a result carries
// `_meta["kubeclaw/truncated"]` the model sees a truncation marker. capability-echo's `echo_meta` tool returns the
// `_meta` it received as JSON, and with `{"truncate": N}` reports N omitted bytes. The fake LLM echoes the tool result
// into the terminal reply.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` with e2e/manifests/capability-echo.yaml applied, and must run
// with `--test-threads=1` (see e2e/tests/capability.rs).
mod support;

use std::io::Write;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use kubeclaw_broker::KeyRing;

use support::*;

const CAPABILITY_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";

fn broker_and_coordinator() -> &'static KeyRing {
    static KEYRING: OnceLock<KeyRing> = OnceLock::new();
    KEYRING.get_or_init(|| {
        bring_up_broker_and_coordinator()
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

fn write_credential_file(name: &str, credential: &str) -> std::path::PathBuf {
    let path = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-meta-credential-{name}-{}",
        std::process::id()
    ));
    let mut f = std::fs::File::create(&path).expect("failed to create credential temp file");
    f.write_all(credential.as_bytes())
        .expect("failed to write channel credential to temp file");
    path
}

/// Posts one message and returns the terminal SSE event.
fn say(addr: &str, conversation: &str, key: &str, text: &str) -> Result<serde_json::Value> {
    let resp = reqwest::blocking::Client::new()
        .post(format!("http://{addr}/message"))
        .json(&serde_json::json!({
            "user": "e2e-user",
            "conversation": conversation,
            "text": text,
            "idempotency_key": key
        }))
        .timeout(Duration::from_secs(60))
        .send()
        .context("POST /message failed")?;
    assert!(resp.status().is_success(), "channel-http returned {}", resp.status());
    let body = resp.text().context("reading SSE body")?;
    parse_sse_events(&body)
        .into_iter()
        .last()
        .with_context(|| format!("no SSE events: {body}"))
}

/// Seeds a fixture and starts the http adapter; the returned guards keep the port-forward and process alive.
fn start_adapter(
    instance: &str,
    user: &str,
) -> Result<(ChannelHttpProcess, PortForward)> {
    if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    let credential = seed_e2e_fixture_with_capability(
        instance,
        user,
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let credential_file = write_credential_file(instance, &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(&binary, &coordinator_addr, instance, &credential_file)?;
    Ok((adapter, coord_pf))
}

#[test]
fn capability_receives_request_meta() -> Result<()> {
    let _ring = broker_and_coordinator();
    ensure_control_plane()?;
    let (adapter, _pf) = start_adapter("http-e2e-meta", "meta-user")?;

    let done = say(
        &adapter.http_addr,
        "conv-meta-1",
        "turn-meta-1",
        "CALL_TOOL:echo__echo_meta:{}",
    )?;
    let text = done["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no 'text' field in the terminal SSE event: {done:?}"));
    assert!(text.contains("kubeclaw/turn_id"), "request _meta lacks the turn id: {done:?}");
    assert!(text.contains("kubeclaw/tool_use_id"), "request _meta lacks the tool-use id: {done:?}");

    // The echoed JSON object is embedded in the fake LLM's reply: take first `{` to last `}`.
    let (start, end) = (text.find('{'), text.rfind('}'));
    let (Some(start), Some(end)) = (start, end) else {
        panic!("no JSON object in the reply: {done:?}");
    };
    let meta: serde_json::Value = serde_json::from_str(&text[start..=end])
        .with_context(|| format!("echoed _meta is not valid JSON: {text}"))?;
    let max = meta["kubeclaw/max_response_bytes"]
        .as_u64()
        .unwrap_or_else(|| panic!("kubeclaw/max_response_bytes is not a number: {meta}"));
    assert!(
        max > 0 && max <= 1_048_576,
        "kubeclaw/max_response_bytes must be in (0, 1048576], got {max}"
    );
    Ok(())
}

#[test]
fn capability_truncation_marker_reaches_the_model() -> Result<()> {
    let _ring = broker_and_coordinator();
    ensure_control_plane()?;
    let (adapter, _pf) = start_adapter("http-e2e-meta-trunc", "meta-trunc-user")?;

    let done = say(
        &adapter.http_addr,
        "conv-meta-2",
        "turn-meta-2",
        "CALL_TOOL:echo__echo_meta:{\"truncate\":123}",
    )?;
    let text = done["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("[output truncated by the capability: 123 bytes omitted]"),
        "the truncation marker must reach the model: {done:?}"
    );
    Ok(())
}
