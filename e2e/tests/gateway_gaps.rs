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
// D8 (C11): a capability's `/v1/messages` call that carries a `web_search_20250305` tool is refused 400 `invalid_request_error`
// before it reaches the upstream, and fake-llm records no new `/v1/messages` call; the same call without the tool succeeds.
//
// Requires a cluster from `cd e2e && ./cluster-up.sh` and `--test-threads=1`.
mod support;

use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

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

// ---------- D8: provider server tools are refused on /v1/messages ----------

const SUMMARISE_ENDPOINT: &str =
    "http://capability-summarise.kubeclaw-e2e.svc.cluster.local:8080/mcp";
const D8_MODEL: &str = "claude-3-5-sonnet-fake";
/// The `system` text of every D8 call of this file: what its fake-llm call count is filtered on.
const D8_MARKER: &str = "gateway-gaps-d8-marker";

/// Registers `summarise` declaring `uses.llm`, grants `svc:summarise` `llm:messages`, refills its buckets and mints its service token.
fn summarise_service_token() -> Result<String> {
    let _ring = shared_ring();
    let pg_pf = PortForward::start("postgres", 5432)?;
    let database_url = format!(
        "postgres://kubeclaw:kubeclaw-e2e-password@127.0.0.1:{}/kubeclaw",
        pg_pf.local_port
    );
    let (username, password) = ("gw-gaps-admin", "correct-horse-battery-gaps-e2e");
    seed_local_admin_if_missing(&database_url, username, password)
        .context("seeding the gateway-gaps admin")?;
    let admin_pf = PortForward::start("coordinator", 9002)?;
    let addr = format!("http://127.0.0.1:{}", admin_pf.local_port);
    let binary = admin_cli_binary()?;
    let (ok, token, stderr) = run_admin_cli(
        &binary,
        &addr,
        &["login", "--username", username, "--password-stdin"],
        Some(&format!("{password}\n")),
    )?;
    ensure!(ok, "kubeclaw-admin login failed: {stderr}");
    let cli = |args: &[&str]| -> Result<(bool, String, String)> {
        let mut full: Vec<&str> = args.to_vec();
        full.extend(["--token", &token]);
        run_admin_cli(&binary, &addr, &full, None)
    };
    let must = |args: &[&str]| -> Result<String> {
        let (ok, out, stderr) = cli(args)?;
        ensure!(ok, "kubeclaw-admin {args:?} failed: {stderr}");
        Ok(out)
    };
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let manifest = dir.join(format!("kubeclaw-e2e-gaps-manifest-{pid}"));
    let role = dir.join(format!("kubeclaw-e2e-gaps-role-{pid}"));
    let out = dir.join(format!("kubeclaw-e2e-gaps-token-{pid}"));
    for f in [&manifest, &role, &out] {
        let _ = std::fs::remove_file(f);
    }
    let dig = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    std::fs::write(
        &manifest,
        json!({
            "name": "summarise", "image": format!("ghcr.io/kubeclaw/summarise@sha256:{dig}"),
            "endpoint": SUMMARISE_ENDPOINT, "credentials": [], "hooks": [], "uses": {"llm": true}
        })
        .to_string(),
    )?;
    std::fs::write(
        &role,
        json!({"permissions": [{"verb": "invoke", "resource": "llm:messages"}]}).to_string(),
    )?;
    let result = (|| -> Result<String> {
        must(&[
            "registry",
            "put",
            "capability",
            "--file",
            manifest.to_str().unwrap(),
        ])?;
        must(&[
            "role",
            "put",
            "gw-gaps-svc-llm",
            "--file",
            role.to_str().unwrap(),
        ])?;
        // A previous failed run may have left svc:summarise disabled; enable fails only before the principal exists.
        let _ = cli(&["user", "enable", "svc:summarise"]);
        must(&[
            "capability",
            "service-token",
            "mint",
            "summarise",
            "--credential-out",
            out.to_str().unwrap(),
        ])?;
        let tag = psql_scalar(
            "UPDATE quota_bucket SET tokens = capacity, updated_at = now() \
             WHERE principal = (SELECT id FROM \"user\" WHERE username = 'svc:summarise')",
        )?;
        let refilled: u64 = tag
            .strip_prefix("UPDATE ")
            .and_then(|n| n.parse().ok())
            .with_context(|| format!("unexpected psql tag for the bucket refill: {tag:?}"))?;
        ensure!(
            refilled >= 1,
            "the mint ensures svc:summarise's buckets, so the refill must hit at least one row (psql tag {tag:?})"
        );
        // `binding create` is create-only; an "already bound" failure on a re-run is fine.
        let _ = cli(&[
            "binding",
            "create",
            "--role",
            "gw-gaps-svc-llm",
            "--subject-kind",
            "user",
            "--subject",
            "svc:summarise",
        ]);
        Ok(std::fs::read_to_string(&out)
            .context("reading the service token")?
            .trim()
            .to_string())
    })();
    for f in [&manifest, &role, &out] {
        let _ = std::fs::remove_file(f);
    }
    result
}

fn messages_post(token: &str, body: &Value) -> Result<(u16, Value)> {
    let pf = PortForward::start("broker", 8443)?;
    let resp = reqwest::blocking::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/kubeclaw-gateway/v1/messages",
            pf.local_port
        ))
        .header("x-api-key", token)
        .json(body)
        .timeout(Duration::from_secs(30))
        .send()
        .context("POST /v1/messages through the broker's kubeclaw-gateway route")?;
    let status = resp.status().as_u16();
    Ok((status, resp.json::<Value>().unwrap_or(Value::Null)))
}

/// How many `/v1/messages` calls fake-llm has recorded that carry `marker` as their `system` text (fake-llm records `system` verbatim
/// and not the messages), so a call of another test or of the cluster itself never moves the count.
fn messages_calls(llm: &FakeLlm, marker: &str) -> Result<usize> {
    Ok(llm
        .call_list()?
        .iter()
        .filter(|c| {
            c["path"].as_str() == Some("/v1/messages") && c["system"].as_str() == Some(marker)
        })
        .count())
}

#[test]
fn a_web_search_tool_on_a_capability_messages_call_is_refused_and_never_reaches_the_upstream(
) -> Result<()> {
    if wait_for_deployment("capability-summarise", Duration::from_secs(120))
        != RolloutOutcome::Ready
    {
        bail!("HARNESS_BROKEN: deployment/capability-summarise never became Ready");
    }
    let token = summarise_service_token()?;
    let llm = FakeLlm::start()?;
    let plain = json!({"model": D8_MODEL, "max_tokens": 16, "system": D8_MARKER, "messages": [{"role": "user", "content": "d8 hello"}]});

    // Positive control: the same call without the tool succeeds and reaches fake-llm.
    let before = messages_calls(&llm, D8_MARKER)?;
    let (status, v) = messages_post(&token, &plain)?;
    ensure!(
        status == 200,
        "control call without the tool: HTTP {status} {v}"
    );
    let after_control = messages_calls(&llm, D8_MARKER)?;
    ensure!(
        after_control == before + 1,
        "control: fake-llm records exactly one /v1/messages call ({before} -> {after_control})"
    );

    // With a provider-executed tool: refused 400, nothing recorded upstream.
    let mut with_tool = plain.clone();
    with_tool["tools"] =
        json!([{"type": "web_search_20250305", "name": "web_search", "max_uses": 1}]);
    let (status, v) = messages_post(&token, &with_tool)?;
    ensure!(
        status == 400,
        "a web_search_20250305 tool is refused 400, got {status}: {v}"
    );
    ensure!(
        v["error"]["type"].as_str() == Some("invalid_request_error"),
        "the refusal is an invalid_request_error: {v}"
    );
    let after_refused = messages_calls(&llm, D8_MARKER)?;
    ensure!(
        after_refused == after_control,
        "fake-llm recorded a call for the refused request ({after_control} -> {after_refused})"
    );

    // A user-defined tool (no type) is still allowed.
    let mut custom = plain.clone();
    custom["tools"] =
        json!([{"name": "lookup", "description": "d", "input_schema": {"type": "object"}}]);
    let (status, v) = messages_post(&token, &custom)?;
    ensure!(
        status == 200,
        "a user-defined tool is allowed: HTTP {status} {v}"
    );
    Ok(())
}
