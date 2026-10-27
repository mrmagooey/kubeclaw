// e2e/tests/tool_argument_validation.rs
//
// Issue #102: the coordinator checks the model's tool arguments against the tool's declared schema before dispatch.
// capability-echo lists `echo` with inputSchema {"text": string, required}; the scripted fake LLM
// (`CALL_TOOL:<tool>:<json>`) issues one call whose `text` is a number and one valid call. The capability's own logs
// are the evidence of what reached it; the turn's final text carries the tool_result the model received, because the
// fake LLM replies "tool result received: <tool_result text>" to a tool_result (see e2e/tests/attachments.rs).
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
        adopt_or_bring_up().map(|(ring, _)| ring)
            .expect("failed to seed the shared signing key and bring up broker + coordinator")
    })
}

/// `tools/call` requests for `echo` that capability-echo logged for `principal` (ANSI stripped, quotes dropped so
/// `tool="echo"` and `tool=echo` both match; `--tail=-1` because the default tail is 10 lines).
fn echo_tool_calls(principal: &str) -> Result<usize> {
    let logs = kubectl(&[
        "-n",
        NAMESPACE,
        "logs",
        "deployment/capability-echo",
        "--tail=-1",
    ])?;
    Ok(strip_ansi_codes(&logs)
        .lines()
        .map(|l| l.replace('"', ""))
        .filter(|l| {
            let toks: Vec<&str> = l.split_whitespace().collect();
            toks.contains(&"method=tools/call")
                && toks.contains(&"tool=echo")
                && l.contains(principal)
        })
        .count())
}

fn say(
    addr: &str,
    conversation: &str,
    key: &str,
    text: &str,
) -> Result<serde_json::Value> {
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
    let body = resp.text().context("reading SSE body")?;
    parse_sse_events(&body)
        .into_iter()
        .last()
        .with_context(|| format!("no SSE events: {body}"))
}

#[test]
fn a_capability_call_with_wrongly_typed_arguments_is_refused_before_dispatch() -> Result<()> {
    let _ring = broker_and_coordinator();
    if wait_for_deployment("capability-echo", Duration::from_secs(90)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    let credential = seed_e2e_fixture_with_capability(
        "http-e2e-argval",
        "argval-user",
        &["capability:echo"],
        &[("echo", CAPABILITY_ENDPOINT, &[])],
    )?;
    let principal = psql_scalar("SELECT id FROM \"user\" WHERE username = 'argval-user'")?;
    if principal.is_empty() {
        bail!("no user row for argval-user - a seed-e2e-fixture problem, not a test result");
    }
    let credential_file = std::env::temp_dir().join(format!(
        "kubeclaw-e2e-argval-credential-{}",
        std::process::id()
    ));
    std::fs::File::create(&credential_file)?.write_all(credential.as_bytes())?;

    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let coordinator_addr = format!("http://127.0.0.1:{}", coord_pf.local_port);
    let adapter = ChannelHttpProcess::start(
        &binary,
        &coordinator_addr,
        "http-e2e-argval",
        &credential_file,
    )?;

    // The refused call: `text` must be a string.
    let before = echo_tool_calls(&principal)?;
    let refused = say(
        &adapter.http_addr,
        "conv-argval",
        "turn-argval-bad",
        "CALL_TOOL:echo__echo:{\"text\":12345}",
    )?;
    let text = refused["text"].as_str().unwrap_or_default();
    assert!(
        text.contains("do not match its input schema"),
        "the model must receive the validation error as the tool_result: {refused:?}"
    );
    assert_eq!(
        echo_tool_calls(&principal)?,
        before,
        "capability-echo must not have received a tools/call for the refused call"
    );

    // Positive control, same test: a valid call reaches the capability, so the log probe above can see a call.
    let ok = say(
        &adapter.http_addr,
        "conv-argval",
        "turn-argval-good",
        "CALL_TOOL:echo__echo:{\"text\":\"valid\"}",
    )?;
    assert!(
        ok["text"].as_str().unwrap_or_default().contains("valid"),
        "control: a schema-valid call must run: {ok:?}"
    );
    assert_eq!(
        echo_tool_calls(&principal)?,
        before + 1,
        "control: the valid call must show in capability-echo's logs"
    );
    Ok(())
}
