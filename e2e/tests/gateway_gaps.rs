// e2e/tests/gateway_gaps.rs
//
// C10 (docs/specs/2026-12-10-v2-gateway-gaps.md, section 4): fixture-less e2e for the gateway gaps that a cluster can show.
//
// D1: an LLM proxy call that is in flight when its turn is cancelled ends promptly. A turn calls `capability-echo`'s `chat`
// tool, which posts to the gateway's `/v1/chat/completions` with the call's own turn-mode delegation; the message carries
// `DELAY_MS:20000`, so `reference/fake-llm` sleeps before it answers. The turn is cancelled during the delay. The gateway must end the
// nested call at once, not 20 s later. In the cluster the call is counted `client_closed` (the capability dropped its request first) or
// `turn_ended` (the gateway's own signal won); the two race, so this test accepts either and proves promptness (the turn's end, the
// counter and the in-flight gauge). That `turn_ended` itself is the outcome of a cancelled in-flight call is pinned by the
// integration test `gateway_pipeline`, which also covers the mid-stream cut (fake-llm cannot stall mid-stream).
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;

use support::*;

const USER: &str = "gw-gaps-user";
/// The channel-native identity the fixture links to `USER` (fixed by `seed-e2e-fixture`).
const NATIVE_USER: &str = "e2e-user";
const CHANNEL: &str = "http-e2e-gw-gaps";
const ECHO_ENDPOINT: &str = "http://capability-echo.kubeclaw-e2e.svc.cluster.local:8080/mcp";
/// How long fake-llm holds the nested chat call.
const HOLD_MS: u64 = 20_000;

/// One port-forward to fake-llm, kept for every poll of the test.
struct FakeLlm(PortForward);

impl FakeLlm {
    fn start() -> Result<Self> {
        Ok(FakeLlm(PortForward::start("fake-llm", 8080)?))
    }

    fn call_list(&self) -> Result<Vec<Value>> {
        let v: Value = reqwest::blocking::get(format!(
            "http://127.0.0.1:{}/debug/calls",
            self.0.local_port
        ))
        .context("GET /debug/calls")?
        .json()?;
        v["calls"]
            .as_array()
            .cloned()
            .context("fake-llm /debug/calls has no calls array")
    }

    /// How many `/v1/chat/completions` calls fake-llm has recorded.
    fn chat_calls(&self) -> Result<usize> {
        Ok(self
            .call_list()?
            .iter()
            .filter(|c| c["path"].as_str() == Some("/v1/chat/completions"))
            .count())
    }
}

/// One port-forward to the coordinator's metrics listener, kept for every scrape of the test.
struct CoordinatorMetrics(PortForward);

impl CoordinatorMetrics {
    fn start() -> Result<Self> {
        Ok(CoordinatorMetrics(PortForward::start_target(
            NAMESPACE,
            "deploy/coordinator",
            9004,
        )?))
    }

    fn scrape(&self) -> Result<String> {
        let resp = reqwest::blocking::Client::new()
            .get(format!("http://127.0.0.1:{}/metrics", self.0.local_port))
            .timeout(Duration::from_secs(15))
            .send()
            .context("GET the coordinator /metrics")?;
        ensure!(
            resp.status().is_success(),
            "coordinator /metrics answered {}",
            resp.status()
        );
        Ok(resp.text()?)
    }
}

/// Cancels the conversation's turn when the test leaves early after starting the background turn, so a failed run does not leave a
/// 20 s held turn behind. `disarm` once the test has cancelled it itself.
struct CancelOnDrop<'a> {
    adapter: &'a ChannelHttpProcess,
    conversation: String,
    armed: bool,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.adapter.cancel(NATIVE_USER, &self.conversation);
        }
    }
}

fn metric_sample(body: &str, series: &str) -> f64 {
    body.lines()
        .find_map(|l| l.strip_prefix(series).and_then(|r| r.strip_prefix(' ')))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0.0)
}

const LLM_IN_FLIGHT: &str = r#"kubeclaw_gateway_in_flight{pool="llm"}"#;

fn chat_request_series(outcome: &str) -> String {
    format!(r#"kubeclaw_gateway_requests_total{{route="chat",outcome="{outcome}"}}"#)
}

#[test]
fn a_chat_call_in_flight_when_its_turn_is_cancelled_ends_promptly() -> Result<()> {
    let _ring = shared_ring();
    let env = kubectl(&[
        "-n",
        NAMESPACE,
        "get",
        "deployment/coordinator",
        "-o",
        "jsonpath={.spec.template.spec.containers[0].env[*].name}",
    ])?;
    if !env
        .split_whitespace()
        .any(|n| n == "KUBECLAW_GATEWAY_CHAT_UPSTREAM")
    {
        bail!("the coordinator has no KUBECLAW_GATEWAY_CHAT_UPSTREAM: this cluster predates the chat overlay (env names seen: {env})");
    }
    if wait_for_deployment("capability-echo", Duration::from_secs(120)) != RolloutOutcome::Ready {
        bail!("HARNESS_BROKEN: deployment/capability-echo never became Ready");
    }
    let credential = seed_e2e_fixture_with_capability_and(
        CHANNEL,
        USER,
        &["capability:echo", "llm:chat"],
        &[("echo", ECHO_ENDPOINT, &[])],
        &["--capability-uses", r#"echo:{"chat":true}"#],
    )?;
    let credential_file = write_temp_credential("gw-gaps", &credential);
    let binary = channel_http_binary()?;
    let coord_pf = PortForward::start("coordinator", 9000)?;
    let adapter = ChannelHttpProcess::start(
        &binary,
        &format!("http://127.0.0.1:{}", coord_pf.local_port),
        CHANNEL,
        &credential_file,
    )?;

    let conv = unique("gw-gaps-conv");
    // The parent's own message must not carry the literal directive (it would hold the PARENT's model call): `M` is JSON for `M`,
    // so the tool's `prompt` decodes to `DELAY_MS:20000 hold`, which is the nested call's last user message.
    let text = format!(r#"CALL_TOOL:echo__chat:{{"prompt":"DELAY_\u004dS:{HOLD_MS} hold"}}"#);
    ensure!(
        !text.contains("DELAY_MS"),
        "the parent's message must not carry the literal directive"
    );

    let llm = FakeLlm::start()?;
    let coord_metrics = CoordinatorMetrics::start()?;
    let chat_before = llm.chat_calls()?;
    let metrics_before = coord_metrics.scrape()?;
    let ended_before = metric_sample(&metrics_before, &chat_request_series("turn_ended"));
    let closed_before = metric_sample(&metrics_before, &chat_request_series("client_closed"));

    let in_flight_before = metric_sample(&metrics_before, LLM_IN_FLIGHT);

    let turn = adapter.say_in_background(NATIVE_USER, &conv, &text, &unique("k-gw-gaps"));
    let mut cancel_guard = CancelOnDrop {
        adapter: &adapter,
        conversation: conv.clone(),
        armed: true,
    };
    // The nested call is in flight once fake-llm has recorded it (it records on arrival and then sleeps).
    wait_until(
        "the nested /v1/chat/completions call reaching fake-llm",
        Duration::from_secs(90),
        Duration::from_millis(300),
        || Ok((llm.chat_calls()? > chat_before).then_some(())),
        || format!("chat calls {:?} (before {chat_before})", llm.chat_calls()),
    )?;
    let nested_started = Instant::now();
    // Positive control: while the call is held, the gateway has it in flight.
    let during = wait_until(
        "the llm in-flight gauge counting the held call",
        Duration::from_secs(10),
        Duration::from_millis(300),
        || {
            let n = metric_sample(&coord_metrics.scrape()?, LLM_IN_FLIGHT);
            Ok((n > in_flight_before).then_some(n))
        },
        || format!("{LLM_IN_FLIGHT} baseline {in_flight_before}"),
    )?;
    let reply = adapter.cancel(NATIVE_USER, &conv)?;
    cancel_guard.armed = false;
    if reply["cancelled"] != true {
        let body = turn
            .join()
            .map_err(|_| anyhow::anyhow!("the message thread panicked"))?;
        bail!("the owner's cancel is acked: {reply}; the turn had already ended with {body:?} after {:?}", nested_started.elapsed());
    }

    let body = turn
        .join()
        .map_err(|_| anyhow::anyhow!("the message thread panicked"))??;
    let turn_took = nested_started.elapsed();
    ensure!(
        body.contains("turn_cancelled"),
        "the turn ends cancelled: {body}"
    );
    ensure!(
        turn_took < Duration::from_millis(HOLD_MS - 8_000),
        "the turn ended {turn_took:?} after the nested call started; the hold is {HOLD_MS} ms"
    );

    // The nested call is gone from the gateway long before the hold expires: it is counted `turn_ended` (the gateway's own end signal won)
    // or `client_closed` (capability-echo dropped its request when the coordinator dropped the dial; the gateway's request future is
    // then dropped before its own signal fires). The two race, so either is accepted here; the mid-call `turn_ended` is pinned by the
    // integration test `gateway_pipeline`. The in-flight gauge returning to its baseline is the outcome-independent proof.
    let ended = chat_request_series("turn_ended");
    let closed = chat_request_series("client_closed");
    let (observed_ended, observed_closed) = wait_until(
        "the gateway counting the chat call as turn_ended or client_closed",
        Duration::from_secs(10),
        Duration::from_millis(300),
        || {
            let body = coord_metrics.scrape()?;
            let (e, c) = (metric_sample(&body, &ended), metric_sample(&body, &closed));
            Ok((e > ended_before || c > closed_before).then_some((e, c)))
        },
        || format!("{ended} before {ended_before}; {closed} before {closed_before}"),
    )?;
    let total = nested_started.elapsed();
    let settled = wait_until(
        "the llm in-flight gauge returning to its baseline",
        Duration::from_secs(10),
        Duration::from_millis(300),
        || {
            Ok(
                (metric_sample(&coord_metrics.scrape()?, LLM_IN_FLIGHT) <= in_flight_before)
                    .then_some(()),
            )
        },
        || format!("{LLM_IN_FLIGHT} baseline {in_flight_before}"),
    );
    settled?;
    ensure!(
        total < Duration::from_millis(HOLD_MS - 5_000),
        "the nested call was counted only after {total:?}"
    );
    eprintln!(
        "D1 observed: the turn ended {turn_took:?} after the nested call started; turn_ended {ended_before} -> {observed_ended}, client_closed {closed_before} -> {observed_closed} after {total:?}; in flight during the hold {during}, baseline {in_flight_before}"
    );
    Ok(())
}
